//! Platform-independent pinyin conversion engine.
//!
//! Driven through the five operations exposed by the evaluation protocol (`docs/eval-protocol.md`):
//! reset, set context, convert, commit, and undo.

pub mod decoder;
pub mod domain;
pub mod model;
pub mod pinyin;
pub mod quick;
pub mod reranker;
pub mod slim;
pub mod user_dict;

use std::path::Path;
use std::sync::Arc;

pub use decoder::{CandidateItem, CandidateKind, DecoderConfig, RichDecodeOutcome};
pub use model::Model;
pub use pinyin::FuzzyRules;
pub use quick::{
    is_v_mode, quick_candidates, CustomPhrases, LocalDateTime, QuickCandidate, QuickOptions,
};
pub use reranker::Reranker;
pub use user_dict::{
    is_learnable_english, ImportReport, LearnConfig, UserDictLoad, UserMemory, UserStats,
    UserWordKind, UserWordView,
};

/// A piece of the text before the caret.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContextSegment {
    pub text: String,
    /// What the user typed to produce `text`; `None` for text the engine did
    /// not produce, such as punctuation or text read from the application.
    pub keys: Option<String>,
}

/// The conversion engine.
#[derive(Debug, Default)]
pub struct Engine {
    context: Vec<ContextSegment>,
    commit_deltas: Vec<Option<user_dict::LearnDelta>>,
    last_keys: String,
    last_base_top1: Option<String>,
    last_current_top1: Option<String>,
    model: Option<Arc<Model>>,
    reranker: Option<Arc<Reranker>>,
    user_memory: UserMemory,
    config: DecoderConfig,
}

impl Engine {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_model(model: Arc<Model>) -> Self {
        Self {
            context: Vec::new(),
            commit_deltas: Vec::new(),
            last_keys: String::new(),
            last_base_top1: None,
            last_current_top1: None,
            model: Some(model),
            reranker: None,
            user_memory: UserMemory::default(),
            config: DecoderConfig::default(),
        }
    }

    pub fn load_model(path: &Path) -> std::io::Result<Self> {
        let model = Arc::new(Model::load(path)?);
        Ok(Self::with_model(model))
    }

    pub fn set_reranker(&mut self, reranker: Option<Arc<Reranker>>) {
        self.reranker = reranker;
    }

    pub fn load_reranker(&mut self, path: &Path) -> std::io::Result<()> {
        let reranker = Arc::new(Reranker::load(path)?);
        self.reranker = Some(reranker);
        Ok(())
    }

    pub fn set_config(&mut self, config: DecoderConfig) {
        self.config = config;
    }

    pub fn set_learn_config(&mut self, config: LearnConfig) {
        self.user_memory.set_config(config);
    }

    pub fn learn_config(&self) -> LearnConfig {
        self.user_memory.config()
    }

    pub fn set_learning_enabled(&mut self, enabled: bool) {
        self.user_memory.set_enabled(enabled);
    }

    pub fn user_stats(&self) -> UserStats {
        self.user_memory.stats()
    }

    pub fn active_user_words(&self) -> Vec<(String, f32, bool)> {
        self.user_memory.active_words_summary()
    }

    pub fn active_english_words(&self) -> Vec<(String, f32)> {
        self.user_memory.active_english_words_summary()
    }

    pub fn suggest_english(&self, raw_keys: &str, limit: usize) -> Vec<String> {
        self.user_memory.suggest_english_words(raw_keys, limit)
    }

    pub fn load_user_dict(&mut self, path: &Path) -> std::io::Result<()> {
        let Some(ref model) = self.model else {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "cannot load user dict without base model",
            ));
        };
        let mem = UserMemory::load(path, model, self.user_memory.config())?;
        self.user_memory = mem;
        Ok(())
    }

    pub fn save_user_dict(&self, path: &Path) -> std::io::Result<()> {
        self.user_memory.save(path)
    }

    /// Forgets everything learned and clears the context.
    pub fn reset(&mut self) {
        self.context.clear();
        self.commit_deltas.clear();
        self.last_keys.clear();
        self.last_base_top1 = None;
        self.last_current_top1 = None;
        self.user_memory.clear();
    }

    /// Replaces the text before the caret. Not a learning event (beyond flushing completed runs).
    pub fn set_context(&mut self, segments: Vec<ContextSegment>) {
        if let Some(ref model) = self.model {
            self.user_memory.flush_compose_run(model);
        }
        self.commit_deltas = vec![None; segments.len()];
        self.context = segments;
        self.last_keys.clear();
        self.last_base_top1 = None;
        self.last_current_top1 = None;
    }

    pub fn context_text(&self) -> String {
        self.context.iter().map(|seg| seg.text.as_str()).collect()
    }

    /// Candidates for raw keystrokes, best first.
    pub fn convert(&mut self, keys: &str, limit: usize) -> Vec<String> {
        self.last_keys = keys.to_owned();
        let Some(ref model) = self.model else {
            self.last_base_top1 = None;
            self.last_current_top1 = None;
            return Vec::new();
        };
        let ctx = self.context_text();
        let outcome = decoder::decode_with_user(
            model,
            self.reranker.as_deref(),
            Some(&self.user_memory),
            keys,
            &ctx,
            limit,
            &self.config,
        );
        self.last_base_top1 = outcome.base_top1;
        self.last_current_top1 = outcome.candidates.first().cloned();
        outcome.candidates
    }

    /// The user picked `text` for the last converted keys; applies guarded incremental learning.
    pub fn commit(&mut self, text: &str) {
        let context_before = self.context_text();
        let keys = std::mem::take(&mut self.last_keys);
        let last_base = self.last_base_top1.take();
        let last_cur = self.last_current_top1.take();
        let delta = self.model.as_ref().map(|model| {
            self.user_memory.record_commit(
                model,
                &keys,
                text,
                &context_before,
                last_base.as_deref(),
                last_cur.as_deref(),
            )
        });
        self.commit_deltas.push(delta);
        self.context.push(ContextSegment {
            text: text.to_owned(),
            keys: Some(keys),
        });
    }

    /// The user deleted what was just committed. Returns whether there was a
    /// commit to take back.
    pub fn undo(&mut self) -> bool {
        match self.context.last() {
            Some(segment) if segment.keys.is_some() => {
                self.context.pop();
                if let Some(Some(delta)) = self.commit_deltas.pop() {
                    self.user_memory.undo_commit(delta);
                }
                true
            }
            _ => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{LexEntry, LexTable, BOS_ID, EOS_ID, PAUSE_ID};
    use crate::pinyin::{
        build_dag, pack_abbrev_tail, pack_exact, pack_initials, syllable_id, syllable_str,
        DagEdgeKind,
    };

    fn make_toy_model() -> Model {
        // Words: 0..12 original toy vocab, 13..25 Phase 2 boundary-join & wrapper test vocab.
        let words = [
            "<bos>", "<eos>", "<pause>", "的", "得", "地", "了", "乐", "西安", "先", "我", "吃过饭",
            "好的", "什", "么", "麽", "什么", "快", "快乐", "银", "行", "杏", "银行", "银杏",
            "沙漠", "雄狮",
        ];
        let mut word_offsets = Vec::with_capacity(words.len() + 1);
        let mut word_bytes = Vec::new();
        for w in &words {
            word_offsets.push(word_bytes.len() as u32);
            word_bytes.extend_from_slice(w.as_bytes());
        }
        word_offsets.push(word_bytes.len() as u32);

        let n = words.len();
        let mut unigram_logp = vec![-6.0_f32; n];
        unigram_logp[EOS_ID as usize] = -2.0;
        unigram_logp[PAUSE_ID as usize] = -2.5;
        unigram_logp[3] = -1.5; // 的
        unigram_logp[4] = -3.0; // 得
        unigram_logp[5] = -3.2; // 地
        unigram_logp[6] = -1.8; // 了
        unigram_logp[7] = -4.5; // 乐
        unigram_logp[8] = -4.0; // 西安
        unigram_logp[9] = -3.5; // 先
        unigram_logp[10] = -2.0; // 我
        unigram_logp[11] = -5.0; // 吃过饭
        unigram_logp[12] = -3.8; // 好的
        unigram_logp[13] = -7.0; // 什
        unigram_logp[14] = -6.5; // 么
        unigram_logp[15] = -6.0; // 麽 (deliberately higher standalone unigram than 么)
        unigram_logp[16] = -2.0; // 什么
        unigram_logp[17] = -4.5; // 快
        unigram_logp[18] = -2.0; // 快乐
        unigram_logp[19] = -5.0; // 银
        unigram_logp[20] = -3.0; // 行
        unigram_logp[21] = -5.5; // 杏
        unigram_logp[22] = -2.5; // 银行
        unigram_logp[23] = -3.5; // 银杏
        unigram_logp[24] = -4.0; // 沙漠
        unigram_logp[25] = -4.5; // 雄狮
        let unigram_bow = vec![-0.2_f32; n];

        let de_id = syllable_id("de").unwrap();
        let di_id = syllable_id("di").unwrap();
        let le_id = syllable_id("le").unwrap();
        let xi_id = syllable_id("xi").unwrap();
        let an_id = syllable_id("an").unwrap();
        let xian_id = syllable_id("xian").unwrap();
        let wo_id = syllable_id("wo").unwrap();
        let hao_id = syllable_id("hao").unwrap();
        let shi_id = syllable_id("shi").unwrap();
        let me_id = syllable_id("me").unwrap();
        let kuai_id = syllable_id("kuai").unwrap();
        let yin_id = syllable_id("yin").unwrap();
        let hang_id = syllable_id("hang").unwrap();
        let xing_id = syllable_id("xing").unwrap();
        let sha_id = syllable_id("sha").unwrap();
        let mo_id = syllable_id("mo").unwrap();
        let xiong_id = syllable_id("xiong").unwrap();

        let mut exact_pairs = vec![
            (pack_exact(&[de_id]).unwrap(), LexEntry { word_id: 3, reading_logp: -0.01 }),
            (pack_exact(&[de_id]).unwrap(), LexEntry { word_id: 4, reading_logp: -0.05 }),
            (pack_exact(&[de_id]).unwrap(), LexEntry { word_id: 5, reading_logp: -0.2 }),
            (pack_exact(&[di_id]).unwrap(), LexEntry { word_id: 5, reading_logp: -1.8 }),
            (pack_exact(&[di_id]).unwrap(), LexEntry { word_id: 3, reading_logp: -8.0 }),
            (pack_exact(&[le_id]).unwrap(), LexEntry { word_id: 6, reading_logp: -0.02 }),
            (pack_exact(&[le_id]).unwrap(), LexEntry { word_id: 7, reading_logp: -0.05 }),
            (pack_exact(&[wo_id]).unwrap(), LexEntry { word_id: 10, reading_logp: 0.0 }),
            (pack_exact(&[xian_id]).unwrap(), LexEntry { word_id: 9, reading_logp: 0.0 }),
            (pack_exact(&[xi_id, an_id]).unwrap(), LexEntry { word_id: 8, reading_logp: 0.0 }),
            (pack_exact(&[hao_id, de_id]).unwrap(), LexEntry { word_id: 12, reading_logp: 0.0 }),
            (pack_exact(&[shi_id]).unwrap(), LexEntry { word_id: 13, reading_logp: 0.0 }),
            (pack_exact(&[me_id]).unwrap(), LexEntry { word_id: 14, reading_logp: -0.5 }),
            (pack_exact(&[me_id]).unwrap(), LexEntry { word_id: 15, reading_logp: -0.1 }),
            (pack_exact(&[shi_id, me_id]).unwrap(), LexEntry { word_id: 16, reading_logp: 0.0 }),
            (pack_exact(&[kuai_id]).unwrap(), LexEntry { word_id: 17, reading_logp: 0.0 }),
            (pack_exact(&[kuai_id, le_id]).unwrap(), LexEntry { word_id: 18, reading_logp: 0.0 }),
            (pack_exact(&[yin_id]).unwrap(), LexEntry { word_id: 19, reading_logp: 0.0 }),
            (pack_exact(&[xing_id]).unwrap(), LexEntry { word_id: 20, reading_logp: -0.3 }),
            (pack_exact(&[hang_id]).unwrap(), LexEntry { word_id: 20, reading_logp: -1.2 }),
            (pack_exact(&[xing_id]).unwrap(), LexEntry { word_id: 21, reading_logp: -0.5 }),
            (pack_exact(&[yin_id, hang_id]).unwrap(), LexEntry { word_id: 22, reading_logp: 0.0 }),
            (pack_exact(&[yin_id, xing_id]).unwrap(), LexEntry { word_id: 23, reading_logp: 0.0 }),
            (pack_exact(&[sha_id, mo_id]).unwrap(), LexEntry { word_id: 24, reading_logp: 0.0 }),
            (pack_exact(&[xiong_id, shi_id]).unwrap(), LexEntry { word_id: 25, reading_logp: 0.0 }),
        ];
        let exact = build_lex_table(exact_pairs.drain(..));

        let mut initial_chars: [Vec<LexEntry>; 26] = std::array::from_fn(|_| Vec::new());
        initial_chars[(b'd' - b'a') as usize] = vec![
            LexEntry { word_id: 3, reading_logp: -0.01 },
            LexEntry { word_id: 4, reading_logp: -0.05 },
        ];
        initial_chars[(b'l' - b'a') as usize] = vec![
            LexEntry { word_id: 6, reading_logp: -0.02 },
            LexEntry { word_id: 7, reading_logp: -0.05 },
        ];

        let abbrev_tail = build_lex_table(
            [(
                pack_abbrev_tail(&[hao_id], b'd' - b'a').unwrap(),
                LexEntry { word_id: 12, reading_logp: 0.0 },
            )]
            .into_iter(),
        );
        let abbrev_init = build_lex_table(
            [(
                pack_initials(&[b'h' - b'a', b'd' - b'a']).unwrap(),
                LexEntry { word_id: 12, reading_logp: 0.0 },
            )]
            .into_iter(),
        );

        let mut bigram_offsets = vec![0u32; n + 1];
        let mut bigram_w2 = Vec::new();
        let mut bigram_logp = Vec::new();
        let mut bigram_bow = Vec::new();
        for w1 in 0..n {
            bigram_offsets[w1] = bigram_w2.len() as u32;
            match w1 {
                0 => {
                    // <bos> -> 快, 快乐, 银行, 银杏
                    bigram_w2.extend_from_slice(&[17, 18, 22, 23]);
                    bigram_logp.extend_from_slice(&[-5.0, -2.0, -1.5, -2.5]);
                    bigram_bow.extend_from_slice(&[-0.2, -0.1, -0.1, -0.1]);
                }
                6 => {
                    bigram_w2.push(EOS_ID);
                    bigram_logp.push(-0.3);
                    bigram_bow.push(-0.1);
                }
                11 => {
                    bigram_w2.extend_from_slice(&[6, 7]);
                    bigram_logp.extend_from_slice(&[-0.4, -8.0]);
                    bigram_bow.extend_from_slice(&[-0.1, -0.5]);
                }
                16 => {
                    bigram_w2.push(EOS_ID);
                    bigram_logp.push(-0.2);
                    bigram_bow.push(-0.1);
                }
                17 => {
                    bigram_w2.push(6);
                    bigram_logp.push(-1.5);
                    bigram_bow.push(-0.2);
                }
                18 => {
                    bigram_w2.push(EOS_ID);
                    bigram_logp.push(-0.1);
                    bigram_bow.push(-0.1);
                }
                19 => {
                    bigram_w2.extend_from_slice(&[20, 21]);
                    bigram_logp.extend_from_slice(&[-4.2, -4.0]);
                    bigram_bow.extend_from_slice(&[-0.2, -0.2]);
                }
                22 => {
                    bigram_w2.push(EOS_ID);
                    bigram_logp.push(-0.3);
                    bigram_bow.push(-0.1);
                }
                23 => {
                    bigram_w2.push(EOS_ID);
                    bigram_logp.push(-0.5);
                    bigram_bow.push(-0.1);
                }
                _ => {}
            }
        }
        bigram_offsets[n] = bigram_w2.len() as u32;

        // Trigram: (11=吃过饭, 6=了, 1=<eos>) -> -0.1
        let mut trigram_offsets = vec![0u32; bigram_w2.len() + 1];
        let mut trigram_w3 = Vec::new();
        let mut trigram_logp = Vec::new();
        for (bg_idx, &w2) in bigram_w2.iter().enumerate() {
            trigram_offsets[bg_idx] = trigram_w3.len() as u32;
            if bg_idx >= bigram_offsets[11] as usize
                && bg_idx < bigram_offsets[12] as usize
                && w2 == 6
            {
                trigram_w3.push(EOS_ID);
                trigram_logp.push(-0.1);
            }
        }
        trigram_offsets[bigram_w2.len()] = trigram_w3.len() as u32;

        Model::from_parts(
            word_offsets,
            word_bytes,
            unigram_logp,
            unigram_bow,
            exact,
            initial_chars,
            abbrev_tail,
            abbrev_init,
            bigram_offsets,
            bigram_w2,
            bigram_logp,
            bigram_bow,
            trigram_offsets,
            trigram_w3,
            trigram_logp,
        )
    }

    fn build_lex_table(iter: impl Iterator<Item = (u64, LexEntry)>) -> LexTable {
        let mut items: Vec<(u64, LexEntry)> = iter.collect();
        items.sort_by_key(|&(k, _)| k);
        let mut keys = Vec::new();
        let mut ranges = vec![0u32];
        let mut entries = Vec::new();
        for (k, e) in items {
            if keys.last().copied() != Some(k) {
                if !keys.is_empty() {
                    ranges.push(entries.len() as u32);
                }
                keys.push(k);
            }
            entries.push(e);
        }
        ranges.push(entries.len() as u32);
        LexTable {
            keys,
            ranges,
            entries,
        }
    }

    #[test]
    fn commit_extends_context_and_undo_takes_it_back() {
        let mut engine = Engine::new();
        engine.set_context(vec![ContextSegment {
            text: "下雨了，".into(),
            keys: None,
        }]);
        engine.convert("womenzouba", 5);
        engine.commit("我们走吧");
        assert_eq!(engine.context_text(), "下雨了，我们走吧");
        assert!(engine.undo());
        assert_eq!(engine.context_text(), "下雨了，");
        assert!(!engine.undo(), "text the engine did not produce is not undone");
    }

    #[test]
    fn reset_clears_context() {
        let mut engine = Engine::new();
        engine.convert("le", 5);
        engine.commit("了");
        engine.reset();
        assert_eq!(engine.context_text(), "");
    }

    #[test]
    fn pinyin_dag_preserves_ambiguity_and_enforces_exact_priority() {
        let xian = build_dag("xian");
        assert!(xian.exact_only);
        assert!(xian.edges_from[0].iter().any(|e| e.end == 4));
        assert!(xian.edges_from[0].iter().any(|e| e.end == 2));
        assert!(xian
            .edges_from
            .iter()
            .flatten()
            .all(|e| matches!(e.kind, DagEdgeKind::Exact(_))));

        let xi_an = build_dag("xi'an");
        assert!(xi_an.exact_only);
        assert!(!xi_an.edges_from[0].iter().any(|e| e.end == 4));
        assert!(xi_an.edges_from[0].iter().any(|e| e.end == 2));

        let lv = build_dag("lvnv");
        assert!(lv.exact_only);
        assert_eq!(lv.edges_from[0][0].kind, DagEdgeKind::Exact(syllable_id("lv").unwrap()));
        assert_eq!(lv.edges_from[2][0].kind, DagEdgeKind::Exact(syllable_id("nv").unwrap()));

        // Everyday spellings `lue` / `nue` alias the canonical `lve` / `nve` (策略, 虐待).
        assert_eq!(syllable_id("lue"), syllable_id("lve"));
        assert_eq!(syllable_id("nue"), syllable_id("nve"));
        assert_eq!(syllable_id("jue").map(syllable_str), Some("jue"));
        let celue = build_dag("celue");
        assert!(celue.exact_only);
        assert!(celue.edges_from[2]
            .iter()
            .any(|e| e.end == 5 && e.kind == DagEdgeKind::Exact(syllable_id("lve").unwrap())));
        let nuedai = build_dag("nuedai");
        assert!(nuedai.exact_only);
        assert!(nuedai.edges_from[0]
            .iter()
            .any(|e| e.end == 3 && e.kind == DagEdgeKind::Exact(syllable_id("nve").unwrap())));
        assert!(crate::pinyin::is_standard_pinyin_prefix("zhanlue"));

        let haod = build_dag("haod");
        assert!(!haod.exact_only);
        assert!(haod.edges_from[3]
            .iter()
            .any(|e| matches!(e.kind, DagEdgeKind::Abbrev(_))));
    }

    #[test]
    fn slim_prune_and_q8_roundtrip_keep_decoding() {
        let model = make_toy_model();

        // Generous budgets keep everything; zero trigram budget drops the only trigram.
        let (same, rep) = crate::slim::prune_model(&model, usize::MAX, usize::MAX, f64::INFINITY);
        assert_eq!(rep.bigrams_after, model.bigram_w2.len());
        assert_eq!(rep.trigrams_after, model.trigram_w3.len());
        assert_eq!(same.bigram_logp, model.bigram_logp);
        let (pruned, rep) = crate::slim::prune_model(&model, model.bigram_w2.len() - 2, 0, 1.0);
        assert_eq!(rep.trigrams_after, 0);
        assert_eq!(rep.bigrams_after, model.bigram_w2.len() - 2);
        assert_eq!(pruned.trigram_offsets.len(), pruned.bigram_w2.len() + 1);
        assert!(pruned.bigram_bow.iter().chain(&pruned.unigram_bow).all(|v| v.is_finite()));

        let tmp = std::env::temp_dir().join("ime_core_q8_roundtrip_test.bin");
        model.save_quantized(&tmp).unwrap();
        let loaded = Model::load(&tmp).unwrap();
        let _ = std::fs::remove_file(&tmp);
        assert_eq!(loaded.bigram_w2, model.bigram_w2);
        assert_eq!(loaded.trigram_w3, model.trigram_w3);
        for (a, b) in loaded.bigram_logp.iter().zip(&model.bigram_logp) {
            assert!((a - b).abs() < 0.05, "{a} vs {b}");
        }

        let mut full = Engine::with_model(Arc::new(model));
        let mut q8 = Engine::with_model(Arc::new(loaded));
        for keys in ["xian", "le", "haod", "kuaile"] {
            assert_eq!(full.convert(keys, 5), q8.convert(keys, 5), "keys={keys}");
        }
    }

    #[test]
    fn model_binary_roundtrip_and_decoding() {
        let model = make_toy_model();
        let tmp = std::env::temp_dir().join("ime_core_roundtrip_test.bin");
        model.save(&tmp).unwrap();
        let loaded = Arc::new(Model::load(&tmp).unwrap());
        let _ = std::fs::remove_file(&tmp);

        let mut engine = Engine::with_model(loaded.clone());
        // Ambiguous xian yields both 先 and 西安
        let cands = engine.convert("xian", 5);
        assert!(cands.contains(&"先".to_string()));
        assert!(cands.contains(&"西安".to_string()));

        // Context + EOS prefers 了 over 乐
        engine.set_context(vec![ContextSegment {
            text: "我吃过饭".into(),
            keys: Some("wochiguofan".into()),
        }]);
        let le_cands = engine.convert("le", 5);
        assert_eq!(le_cands.first().map(String::as_str), Some("了"));

        // Abbreviated tail haod -> 好的
        engine.set_context(Vec::new());
        assert_eq!(engine.convert("haod", 5).first().map(String::as_str), Some("好的"));

        // Polyphone reading_logp separates 地 (di) from 的 (de)
        assert_eq!(engine.convert("di", 5).first().map(String::as_str), Some("地"));

        // Zero-context single-letter shorthand ranks by unigram prior (`d` -> `的`, `l` -> `了`)
        // instead of `<bos> X <eos>` standalone sentence probability.
        assert_eq!(engine.convert("d", 5).first().map(String::as_str), Some("的"));
        assert_eq!(engine.convert("l", 5).first().map(String::as_str), Some("了"));

        // Punctuation resets or pauses cleanly
        assert_eq!(loaded.context_history("你好。"), (crate::model::NONE_ID, BOS_ID));
        assert_eq!(loaded.context_history("我，"), (10, PAUSE_ID));
    }

    #[test]
    fn cross_caret_word_join_and_polyphone_safety() {
        let model = Arc::new(make_toy_model());
        let mut engine = Engine::with_model(model.clone());

        // [什] + me -> 么 via joined "什么", beating higher unigram distractor "麽".
        engine.set_context(vec![ContextSegment {
            text: "什".into(),
            keys: None,
        }]);
        assert_eq!(engine.convert("me", 5).first().map(String::as_str), Some("么"));

        // [快] + le -> 乐 via joined "快乐", while [我吃过饭] + le -> 了.
        engine.set_context(vec![ContextSegment {
            text: "快".into(),
            keys: None,
        }]);
        assert_eq!(engine.convert("le", 5).first().map(String::as_str), Some("乐"));
        engine.set_context(vec![ContextSegment {
            text: "我吃过饭".into(),
            keys: None,
        }]);
        assert_eq!(engine.convert("le", 5).first().map(String::as_str), Some("了"));

        // Polyphone safety: [银] + xing must NOT merge into 银行 (yin hang) and picks 杏 via 银杏,
        // while [银] + hang picks 行 via 银行.
        engine.set_context(vec![ContextSegment {
            text: "银".into(),
            keys: None,
        }]);
        assert_eq!(engine.convert("xing", 5).first().map(String::as_str), Some("杏"));
        assert_eq!(engine.convert("hang", 5).first().map(String::as_str), Some("行"));
    }

    #[test]
    fn inline_wrapper_whitespace_and_priority_defaults() {
        let model = make_toy_model();

        // Sentence-end inside quotes still resets to BOS.
        let quote_end = model.context_state("“你好。”");
        assert_eq!((quote_end.h1, quote_end.h2), (crate::model::NONE_ID, BOS_ID));
        assert!(!quote_end.has_context);
        assert!(quote_end.tail_joins.is_empty());

        // Mid-sentence title/parentheses keeps preceding word history without cross-caret join.
        let title_ctx = model.context_state("我《雄狮》");
        assert!(title_ctx.has_context);
        assert!(title_ctx.tail_joins.is_empty());
        assert_eq!((title_ctx.h1, title_ctx.h2), (crate::model::NONE_ID, 25));

        // Leading title at start of text starts with BOS.
        let start_title = model.context_state("《雄狮》");
        assert!(start_title.has_context);
        assert_eq!((start_title.h1, start_title.h2), (BOS_ID, 25));

        // Trailing whitespace preserves LM context while disabling mid-word merge.
        let ws_ctx = model.context_state("什 ");
        assert!(ws_ctx.has_context);
        assert!(ws_ctx.tail_joins.is_empty());

        // Explicit priority config defaults: fuzzy and typo disabled so exact always wins.
        let cfg = DecoderConfig::default();
        assert!(cfg.fuzzy_rules.is_empty());
        assert!(!cfg.typo_correction_enabled);
    }

    #[test]
    fn engine_guarded_learning_oov_undo_and_pollution_immunity() {
        let model = Arc::new(make_toy_model());
        let mut engine = Engine::with_model(model.clone());
        assert!(engine.learn_config().enabled);

        // Baseline: "kuaixing" -> "快行" ("快杏" is OOV in toy model)
        assert_eq!(engine.convert("kuaixing", 5).first().map(String::as_str), Some("快行"));

        // 1st commit of OOV "快杏" stays in staging (does NOT flip #1 yet, but surfaces at #2 for 1-key confirm).
        engine.commit("快杏");
        assert_eq!(engine.user_stats().staged_words, 1);
        assert_eq!(engine.user_stats().active_oov_words, 0);
        engine.set_context(Vec::new());
        let staged_cands = engine.convert("kuaixing", 5);
        assert_eq!(staged_cands.first().map(String::as_str), Some("快行"));
        assert_eq!(staged_cands.get(1).map(String::as_str), Some("快杏"));

        // 2nd commit promotes OOV "快杏" to #1 standalone AND inside sentences.
        engine.commit("快杏");
        assert_eq!(engine.user_stats().active_oov_words, 1);
        engine.set_context(Vec::new());
        assert_eq!(engine.convert("kuaixing", 5).first().map(String::as_str), Some("快杏"));
        assert_eq!(engine.convert("wokuaixing", 5).first().map(String::as_str), Some("我快杏"));

        // Pollution attacks: single char "乐", abbrev "haod" / "d", and "快了" (protected slot)
        // must NOT corrupt [我吃过饭] + le -> 了 or kuaile -> 快乐.
        for _ in 0..3 {
            engine.set_context(Vec::new());
            engine.convert("le", 5);
            engine.commit("乐");
            engine.set_context(Vec::new());
            engine.convert("kuaile", 5);
            engine.commit("快了");
            engine.set_context(Vec::new());
            engine.convert("kuaile", 5);
            engine.commit("快乐");
        }
        engine.set_context(vec![ContextSegment {
            text: "我吃过饭".into(),
            keys: None,
        }]);
        assert_eq!(engine.convert("le", 5).first().map(String::as_str), Some("了"));
        engine.set_context(Vec::new());
        assert_eq!(engine.convert("kuaile", 5).first().map(String::as_str), Some("快乐"));

        // Undo demotes promoted "快杏" immediately back to "快行".
        engine.convert("kuaixing", 5);
        engine.commit("快杏");
        assert!(engine.undo());
        engine.set_context(Vec::new());
        assert_eq!(engine.convert("kuaixing", 5).first().map(String::as_str), Some("快行"));

        // Re-learn "快杏" (with 1 strike, requires 3 confirms), save & reload user dict.
        for _ in 0..3 {
            engine.set_context(Vec::new());
            engine.convert("kuaixing", 5);
            engine.commit("快杏");
        }
        engine.set_context(Vec::new());
        assert_eq!(engine.convert("kuaixing", 5).first().map(String::as_str), Some("快杏"));

        let tmp = std::env::temp_dir().join("ime_engine_user_dict_test.tsv");
        engine.save_user_dict(&tmp).unwrap();
        let mut engine2 = Engine::with_model(model);
        engine2.load_user_dict(&tmp).unwrap();
        let _ = std::fs::remove_file(&tmp);
        assert_eq!(engine2.convert("kuaixing", 5).first().map(String::as_str), Some("快杏"));
    }

    fn make_mixed_abbrev_toy_model() -> Model {
        let words = [
            "<bos>", "<eos>", "<pause>", "硬", "盘", "硬盘", "计", "算", "机", "计算机", "时",
            "间", "时间", "开", "始", "开始", "中", "华", "中华", "固", "态", "固态硬盘",
        ];
        let mut word_offsets = Vec::with_capacity(words.len() + 1);
        let mut word_bytes = Vec::new();
        for w in &words {
            word_offsets.push(word_bytes.len() as u32);
            word_bytes.extend_from_slice(w.as_bytes());
        }
        word_offsets.push(word_bytes.len() as u32);

        let n = words.len();
        let mut unigram_logp = vec![-8.0_f32; n];
        unigram_logp[EOS_ID as usize] = -2.0;
        unigram_logp[PAUSE_ID as usize] = -2.5;
        unigram_logp[3] = -5.5; // 硬
        unigram_logp[4] = -5.0; // 盘
        unigram_logp[5] = -2.0; // 硬盘
        unigram_logp[6] = -5.5; // 计
        unigram_logp[7] = -5.5; // 算
        unigram_logp[8] = -5.5; // 机
        unigram_logp[9] = -1.8; // 计算机
        unigram_logp[10] = -5.5; // 时
        unigram_logp[11] = -5.5; // 间
        unigram_logp[12] = -1.7; // 时间
        unigram_logp[13] = -5.5; // 开
        unigram_logp[14] = -5.5; // 始
        unigram_logp[15] = -1.7; // 开始
        unigram_logp[16] = -5.5; // 中
        unigram_logp[17] = -5.5; // 华
        unigram_logp[18] = -2.2; // 中华
        unigram_logp[19] = -5.5; // 固
        unigram_logp[20] = -5.5; // 态
        unigram_logp[21] = -2.5; // 固态硬盘
        let unigram_bow = vec![-0.2_f32; n];

        let ying = syllable_id("ying").unwrap();
        let pan = syllable_id("pan").unwrap();
        let ji = syllable_id("ji").unwrap();
        let suan = syllable_id("suan").unwrap();
        let shi = syllable_id("shi").unwrap();
        let jian = syllable_id("jian").unwrap();
        let kai = syllable_id("kai").unwrap();
        let zhong = syllable_id("zhong").unwrap();
        let hua = syllable_id("hua").unwrap();
        let gu = syllable_id("gu").unwrap();
        let tai = syllable_id("tai").unwrap();

        let exact = build_lex_table(
            vec![
                (pack_exact(&[ying]).unwrap(), LexEntry { word_id: 3, reading_logp: 0.0 }),
                (pack_exact(&[pan]).unwrap(), LexEntry { word_id: 4, reading_logp: 0.0 }),
                (pack_exact(&[ying, pan]).unwrap(), LexEntry { word_id: 5, reading_logp: 0.0 }),
                (pack_exact(&[ji]).unwrap(), LexEntry { word_id: 6, reading_logp: -0.2 }),
                (pack_exact(&[suan]).unwrap(), LexEntry { word_id: 7, reading_logp: 0.0 }),
                (pack_exact(&[ji]).unwrap(), LexEntry { word_id: 8, reading_logp: -0.5 }),
                (pack_exact(&[ji, suan, ji]).unwrap(), LexEntry { word_id: 9, reading_logp: 0.0 }),
                (pack_exact(&[shi]).unwrap(), LexEntry { word_id: 10, reading_logp: 0.0 }),
                (pack_exact(&[jian]).unwrap(), LexEntry { word_id: 11, reading_logp: 0.0 }),
                (pack_exact(&[shi, jian]).unwrap(), LexEntry { word_id: 12, reading_logp: 0.0 }),
                (pack_exact(&[kai]).unwrap(), LexEntry { word_id: 13, reading_logp: 0.0 }),
                (pack_exact(&[shi]).unwrap(), LexEntry { word_id: 14, reading_logp: -0.3 }),
                (pack_exact(&[kai, shi]).unwrap(), LexEntry { word_id: 15, reading_logp: 0.0 }),
                (pack_exact(&[zhong]).unwrap(), LexEntry { word_id: 16, reading_logp: 0.0 }),
                (pack_exact(&[hua]).unwrap(), LexEntry { word_id: 17, reading_logp: 0.0 }),
                (pack_exact(&[zhong, hua]).unwrap(), LexEntry { word_id: 18, reading_logp: 0.0 }),
                (pack_exact(&[gu]).unwrap(), LexEntry { word_id: 19, reading_logp: 0.0 }),
                (pack_exact(&[tai]).unwrap(), LexEntry { word_id: 20, reading_logp: 0.0 }),
                (
                    pack_exact(&[gu, tai, ying, pan]).unwrap(),
                    LexEntry { word_id: 21, reading_logp: 0.0 },
                ),
            ]
            .into_iter(),
        );

        let mut initial_chars: [Vec<LexEntry>; 26] = std::array::from_fn(|_| Vec::new());
        initial_chars[(b'y' - b'a') as usize] = vec![LexEntry { word_id: 3, reading_logp: 0.0 }];
        initial_chars[(b'j' - b'a') as usize] = vec![LexEntry { word_id: 6, reading_logp: 0.0 }];
        initial_chars[(b's' - b'a') as usize] = vec![LexEntry { word_id: 10, reading_logp: 0.0 }];
        initial_chars[(b'z' - b'a') as usize] = vec![LexEntry { word_id: 16, reading_logp: 0.0 }];
        initial_chars[(b'h' - b'a') as usize] = vec![LexEntry { word_id: 17, reading_logp: 0.0 }];

        let abbrev_tail = build_lex_table(
            [(
                pack_abbrev_tail(&[ying], b'p' - b'a').unwrap(),
                LexEntry { word_id: 5, reading_logp: 0.0 },
            )]
            .into_iter(),
        );
        let abbrev_init = build_lex_table(
            [
                (
                    pack_initials(&[b'y' - b'a', b'p' - b'a']).unwrap(),
                    LexEntry { word_id: 5, reading_logp: 0.0 },
                ),
                (
                    pack_initials(&[b'z' - b'a', b'h' - b'a']).unwrap(),
                    LexEntry { word_id: 18, reading_logp: 0.0 },
                ),
            ]
            .into_iter(),
        );

        let mut bigram_offsets = vec![0u32; n + 1];
        let mut bigram_w2 = Vec::new();
        let mut bigram_logp = Vec::new();
        let mut bigram_bow = Vec::new();
        for w1 in 0..n {
            bigram_offsets[w1] = bigram_w2.len() as u32;
            match w1 {
                0 => {
                    bigram_w2.extend_from_slice(&[5, 9, 12, 15, 18, 21]);
                    bigram_logp.extend_from_slice(&[-1.5, -1.2, -1.1, -1.1, -1.5, -1.5]);
                    bigram_bow.extend_from_slice(&[-0.1; 6]);
                }
                5 | 9 | 12 | 15 | 18 | 21 => {
                    bigram_w2.push(EOS_ID);
                    bigram_logp.push(-0.2);
                    bigram_bow.push(-0.1);
                }
                _ => {}
            }
        }
        bigram_offsets[n] = bigram_w2.len() as u32;
        let trigram_offsets = vec![0u32; bigram_w2.len() + 1];

        Model::from_parts(
            word_offsets,
            word_bytes,
            unigram_logp,
            unigram_bow,
            exact,
            initial_chars,
            abbrev_tail,
            abbrev_init,
            bigram_offsets,
            bigram_w2,
            bigram_logp,
            bigram_bow,
            trigram_offsets,
            Vec::new(),
            Vec::new(),
        )
    }

    #[test]
    fn mixed_front_abbrev_digraphs_and_cross_caret_join() {
        use crate::pinyin::DigraphInitial;

        let shjian = build_dag("shjian");
        assert!(!shjian.exact_only);
        assert!(shjian.edges_from[0]
            .iter()
            .any(|e| e.end == 2 && e.kind == DagEdgeKind::Abbrev2(DigraphInitial::Sh)));

        let z_h = build_dag("z'h");
        assert!(!z_h.exact_only);
        assert!(z_h.edges_from[0]
            .iter()
            .all(|e| !matches!(e.kind, DagEdgeKind::Abbrev2(_))));

        // Full pinyin remains strictly exact-only without Abbrev/Abbrev2 edges.
        for exact_input in ["xian", "yuan", "zhou", "shuo"] {
            let dag = build_dag(exact_input);
            assert!(dag.exact_only, "{exact_input} should remain exact_only");
            assert!(dag
                .edges_from
                .iter()
                .flatten()
                .all(|e| matches!(e.kind, DagEdgeKind::Exact(_))));
        }

        let model = Arc::new(make_mixed_abbrev_toy_model());
        let mut engine = Engine::with_model(model);

        // Front-abbr + back-full matches symmetrically with back-abbr.
        assert_eq!(engine.convert("ypan", 5).first().map(String::as_str), Some("硬盘"));
        assert_eq!(engine.convert("yingp", 5).first().map(String::as_str), Some("硬盘"));

        // 3-char mixed: [A, E, E], [E, A, E], [A, A, E]
        assert_eq!(engine.convert("jsuanji", 5).first().map(String::as_str), Some("计算机"));
        assert_eq!(engine.convert("jisji", 5).first().map(String::as_str), Some("计算机"));
        assert_eq!(engine.convert("jsji", 5).first().map(String::as_str), Some("计算机"));

        // Digraph initials zh/ch/sh in [A2, E] and [E, A2] without breaking standalone `zh`.
        assert_eq!(engine.convert("shjian", 5).first().map(String::as_str), Some("时间"));
        assert_eq!(engine.convert("kaish", 5).first().map(String::as_str), Some("开始"));
        assert_eq!(engine.convert("zh", 5).first().map(String::as_str), Some("中华"));

        // Cross-caret join with SpanPron::Mixed: [固态] + ypan -> 硬盘
        let mut alt_model = make_mixed_abbrev_toy_model();
        // Give standalone 硬盘 worse <bos> score so joined 固态硬盘 wins when context is 固态.
        let pan_id = alt_model.word_id("硬盘").unwrap();
        let pan_bg = alt_model.bigram_index(BOS_ID, pan_id).unwrap();
        alt_model.bigram_logp[pan_bg] = -9.0;
        let mut engine2 = Engine::with_model(Arc::new(alt_model));
        engine2.set_context(vec![ContextSegment {
            text: "固态".into(),
            keys: None,
        }]);
        assert_eq!(engine2.convert("ypan", 5).first().map(String::as_str), Some("硬盘"));
    }

    #[test]
    fn cs_ai_domain_boost_toggles_without_touching_general_or_function_words() {
        let words = [
            "<bos>", "<eos>", "<pause>", "这", "是", "我", "的", "携", "程", "协", "携程", "协程",
        ];
        let mut word_offsets = Vec::with_capacity(words.len() + 1);
        let mut word_bytes = Vec::new();
        for w in &words {
            word_offsets.push(word_bytes.len() as u32);
            word_bytes.extend_from_slice(w.as_bytes());
        }
        word_offsets.push(word_bytes.len() as u32);

        let n = words.len();
        let mut unigram_logp = vec![-8.0_f32; n];
        unigram_logp[EOS_ID as usize] = -2.0;
        unigram_logp[3] = -2.5; // 这
        unigram_logp[4] = -2.0; // 是
        unigram_logp[5] = -2.2; // 我
        unigram_logp[6] = -1.5; // 的
        unigram_logp[10] = -2.0; // 携程 (higher general prior)
        unigram_logp[11] = -3.4; // 协程 (lower general prior)
        let unigram_bow = vec![-0.2_f32; n];

        let zhe = syllable_id("zhe").unwrap();
        let shi = syllable_id("shi").unwrap();
        let wo = syllable_id("wo").unwrap();
        let de = syllable_id("de").unwrap();
        let xie = syllable_id("xie").unwrap();
        let cheng = syllable_id("cheng").unwrap();

        let exact = build_lex_table(
            vec![
                (pack_exact(&[zhe]).unwrap(), LexEntry { word_id: 3, reading_logp: 0.0 }),
                (pack_exact(&[shi]).unwrap(), LexEntry { word_id: 4, reading_logp: 0.0 }),
                (pack_exact(&[wo]).unwrap(), LexEntry { word_id: 5, reading_logp: 0.0 }),
                (pack_exact(&[de]).unwrap(), LexEntry { word_id: 6, reading_logp: 0.0 }),
                (pack_exact(&[xie]).unwrap(), LexEntry { word_id: 7, reading_logp: 0.0 }),
                (pack_exact(&[cheng]).unwrap(), LexEntry { word_id: 8, reading_logp: 0.0 }),
                (pack_exact(&[xie]).unwrap(), LexEntry { word_id: 9, reading_logp: 0.0 }),
                (pack_exact(&[xie, cheng]).unwrap(), LexEntry { word_id: 10, reading_logp: 0.0 }),
                (pack_exact(&[xie, cheng]).unwrap(), LexEntry { word_id: 11, reading_logp: 0.0 }),
            ]
            .into_iter(),
        );
        let initial_chars: [Vec<LexEntry>; 26] = std::array::from_fn(|_| Vec::new());
        let empty_lex = LexTable::default();
        let mut bigram_offsets = vec![0u32; n + 1];
        let mut bigram_w2 = Vec::new();
        let mut bigram_logp = Vec::new();
        let mut bigram_bow = Vec::new();
        for w1 in 0..n {
            bigram_offsets[w1] = bigram_w2.len() as u32;
            match w1 {
                0 => {
                    bigram_w2.extend_from_slice(&[3, 10, 11]);
                    bigram_logp.extend_from_slice(&[-1.5, -1.8, -3.2]);
                    bigram_bow.extend_from_slice(&[-0.1; 3]);
                }
                3 => {
                    bigram_w2.push(4);
                    bigram_logp.push(-1.2);
                    bigram_bow.push(-0.1);
                }
                4 => {
                    bigram_w2.push(5);
                    bigram_logp.push(-1.2);
                    bigram_bow.push(-0.1);
                }
                5 => {
                    bigram_w2.push(6);
                    bigram_logp.push(-1.0);
                    bigram_bow.push(-0.1);
                }
                6 | 10 | 11 => {
                    bigram_w2.push(EOS_ID);
                    bigram_logp.push(-0.2);
                    bigram_bow.push(-0.1);
                }
                _ => {}
            }
        }
        bigram_offsets[n] = bigram_w2.len() as u32;
        let trigram_offsets = vec![0u32; bigram_w2.len() + 1];

        let model = Arc::new(Model::from_parts(
            word_offsets,
            word_bytes,
            unigram_logp,
            unigram_bow,
            exact,
            initial_chars,
            empty_lex.clone(),
            empty_lex,
            bigram_offsets,
            bigram_w2,
            bigram_logp,
            bigram_bow,
            trigram_offsets,
            Vec::new(),
            Vec::new(),
        ));
        assert!(model.cs_ai_boost_count() >= 1);
        assert_eq!(model.cs_ai_boost(6), 0.0);
        assert!(model.cs_ai_boost(11) >= 2.0);

        let mut engine = Engine::with_model(model);
        // Default: general prior wins.
        assert_eq!(engine.convert("xiecheng", 5).first().map(String::as_str), Some("携程"));
        assert_eq!(engine.convert("zheshiwode", 5).first().map(String::as_str), Some("这是我的"));

        // Enabled CS/AI boost: domain term wins without disturbing general function words.
        let mut cfg = DecoderConfig::default();
        cfg.cs_ai_boost = true;
        engine.set_config(cfg);
        assert_eq!(engine.convert("xiecheng", 5).first().map(String::as_str), Some("协程"));
        assert_eq!(engine.convert("zheshiwode", 5).first().map(String::as_str), Some("这是我的"));
    }

    #[test]
    fn rich_cascade_decoding_single_syllable_truncation_and_segment_learning() {
        use crate::decoder::{decode_rich_with_user, CandidateKind};

        // 1. raw_consumed_len accurately maps normalized positions past apostrophes.
        let xi_an = build_dag("xi'an");
        assert_eq!(xi_an.len, 4);
        assert_eq!(xi_an.raw_len, 5);
        assert_eq!(xi_an.raw_consumed_len(0), 0);
        assert_eq!(xi_an.raw_consumed_len(2), 3); // "xi'"
        assert_eq!(xi_an.raw_consumed_len(4), 5);

        // 2. Build a toy model for 3-syllable cascade (`jialichuang` -> 嘉立创) + splittable single syllable (`jia`).
        let mut words = vec![
            "<bos>", "<eos>", "<pause>", "家", "假", "加", "嘉", "里", "力", "立", "床", "创",
            "家里", "嘉利", "立创", "西", "安", "西安", "急", "啊", "急啊",
        ];
        // Add 26 extra `jia` single-char homophones beyond `max_span_exact_char = 24`.
        let extra_jia: Vec<String> = (0..26)
            .map(|i| char::from_u32(0x4E00 + i).unwrap().to_string())
            .collect();
        for w in &extra_jia {
            words.push(w.as_str());
        }
        let mut word_offsets = Vec::with_capacity(words.len() + 1);
        let mut word_bytes = Vec::new();
        for w in &words {
            word_offsets.push(word_bytes.len() as u32);
            word_bytes.extend_from_slice(w.as_bytes());
        }
        word_offsets.push(word_bytes.len() as u32);

        let n = words.len();
        let mut unigram_logp = vec![-9.0_f32; n];
        unigram_logp[EOS_ID as usize] = -2.0;
        unigram_logp[PAUSE_ID as usize] = -2.5;
        unigram_logp[3] = -2.0; // 家
        unigram_logp[4] = -2.5; // 假
        unigram_logp[5] = -2.8; // 加
        unigram_logp[6] = -4.2; // 嘉
        unigram_logp[7] = -2.0; // 里
        unigram_logp[8] = -2.4; // 力
        unigram_logp[9] = -3.0; // 立
        unigram_logp[10] = -2.2; // 床
        unigram_logp[11] = -2.8; // 创
        unigram_logp[12] = -1.6; // 家里
        unigram_logp[13] = -3.2; // 嘉利
        unigram_logp[14] = -2.6; // 立创
        unigram_logp[15] = -3.0; // 西
        unigram_logp[16] = -3.2; // 安
        unigram_logp[17] = -2.2; // 西安
        unigram_logp[18] = -4.0; // 急
        unigram_logp[19] = -3.5; // 啊
        unigram_logp[20] = -6.0; // 急啊
        for i in 21..n {
            unigram_logp[i] = -7.0 - ((i - 21) as f32) * 0.05;
        }
        let unigram_bow = vec![-0.2_f32; n];

        let jia = syllable_id("jia").unwrap();
        let ji = syllable_id("ji").unwrap();
        let a = syllable_id("a").unwrap();
        let li = syllable_id("li").unwrap();
        let chuang = syllable_id("chuang").unwrap();
        let xi = syllable_id("xi").unwrap();
        let an = syllable_id("an").unwrap();
        let xian = syllable_id("xian").unwrap();

        let mut pairs = vec![
            (pack_exact(&[jia]).unwrap(), LexEntry { word_id: 3, reading_logp: 0.0 }),
            (pack_exact(&[jia]).unwrap(), LexEntry { word_id: 4, reading_logp: -0.05 }),
            (pack_exact(&[jia]).unwrap(), LexEntry { word_id: 5, reading_logp: -0.1 }),
            (pack_exact(&[jia]).unwrap(), LexEntry { word_id: 6, reading_logp: -0.2 }),
            (pack_exact(&[li]).unwrap(), LexEntry { word_id: 7, reading_logp: 0.0 }),
            (pack_exact(&[li]).unwrap(), LexEntry { word_id: 8, reading_logp: -0.1 }),
            (pack_exact(&[li]).unwrap(), LexEntry { word_id: 9, reading_logp: -0.15 }),
            (pack_exact(&[chuang]).unwrap(), LexEntry { word_id: 10, reading_logp: 0.0 }),
            (pack_exact(&[chuang]).unwrap(), LexEntry { word_id: 11, reading_logp: -0.1 }),
            (pack_exact(&[jia, li]).unwrap(), LexEntry { word_id: 12, reading_logp: 0.0 }),
            (pack_exact(&[jia, li]).unwrap(), LexEntry { word_id: 13, reading_logp: 0.0 }),
            (pack_exact(&[li, chuang]).unwrap(), LexEntry { word_id: 14, reading_logp: 0.0 }),
            (pack_exact(&[xi]).unwrap(), LexEntry { word_id: 15, reading_logp: 0.0 }),
            (pack_exact(&[an]).unwrap(), LexEntry { word_id: 16, reading_logp: 0.0 }),
            (pack_exact(&[xi, an]).unwrap(), LexEntry { word_id: 17, reading_logp: 0.0 }),
            (pack_exact(&[xian]).unwrap(), LexEntry { word_id: 17, reading_logp: -10.0 }), // unused
            (pack_exact(&[ji]).unwrap(), LexEntry { word_id: 18, reading_logp: 0.0 }),
            (pack_exact(&[a]).unwrap(), LexEntry { word_id: 19, reading_logp: 0.0 }),
            (pack_exact(&[ji, a]).unwrap(), LexEntry { word_id: 20, reading_logp: 0.0 }),
        ];
        // Remove the unused fake xian entry above and keep real xian single char + xi+an word.
        pairs.retain(|p| p.1.word_id != 17 || p.0 != pack_exact(&[xian]).unwrap());
        pairs.push((pack_exact(&[xian]).unwrap(), LexEntry { word_id: 15, reading_logp: -0.1 }));
        for i in 21..n {
            pairs.push((
                pack_exact(&[jia]).unwrap(),
                LexEntry {
                    word_id: i as u32,
                    reading_logp: -0.3 - ((i - 21) as f32) * 0.01,
                },
            ));
        }

        let exact = build_lex_table(pairs.into_iter());
        let initial_chars: [Vec<LexEntry>; 26] = std::array::from_fn(|_| Vec::new());
        let empty_lex = LexTable::default();

        let mut bigram_offsets = vec![0u32; n + 1];
        let mut bigram_w2 = Vec::new();
        let mut bigram_logp = Vec::new();
        let mut bigram_bow = Vec::new();
        for w1 in 0..n {
            bigram_offsets[w1] = bigram_w2.len() as u32;
            match w1 {
                0 => {
                    bigram_w2.extend_from_slice(&[12, 13, 17]);
                    bigram_logp.extend_from_slice(&[-1.2, -2.5, -1.5]);
                    bigram_bow.extend_from_slice(&[-0.1; 3]);
                }
                6 => {
                    // After 嘉, 立创 is stronger than 里床
                    bigram_w2.push(14);
                    bigram_logp.push(-1.0);
                    bigram_bow.push(-0.1);
                }
                10 | 11 | 14 | 17 => {
                    bigram_w2.push(EOS_ID);
                    bigram_logp.push(-0.2);
                    bigram_bow.push(-0.1);
                }
                12 => {
                    bigram_w2.extend_from_slice(&[10, 11]);
                    bigram_logp.extend_from_slice(&[-1.0, -1.5]);
                    bigram_bow.push(-0.1);
                    bigram_bow.push(-0.1);
                }
                _ => {}
            }
        }
        bigram_offsets[n] = bigram_w2.len() as u32;
        let trigram_offsets = vec![0u32; bigram_w2.len() + 1];

        let model = Arc::new(Model::from_parts(
            word_offsets,
            word_bytes,
            unigram_logp,
            unigram_bow,
            exact,
            initial_chars,
            empty_lex.clone(),
            empty_lex,
            bigram_offsets,
            bigram_w2,
            bigram_logp,
            bigram_bow,
            trigram_offsets,
            Vec::new(),
            Vec::new(),
        ));

        let cfg = DecoderConfig::default();

        // A. Single-syllable splittable `jia` returns ALL 30 single chars (>24) and keeps genuine lexicon word `急啊`?
        // Wait: `急啊` IS in exact([ji, a]), while synthetic `急`+`啊` isn't added twice; verify >24 single chars appear.
        let jia_out = decode_rich_with_user(&model, None, None, "jia", "", 200, &cfg);
        assert!(jia_out.items.len() >= 30, "expected >= 30 items for jia, got {}", jia_out.items.len());
        assert!(jia_out.items.iter().any(|it| it.text == "嘉"));
        assert_eq!(jia_out.full_candidates.len(), jia_out.items.len());
        assert!(jia_out.full_candidates.iter().any(|s| s == "嘉"));

        // `xian` keeps genuine lexicon word `西安` AND single char `西`.
        let xian_out = decode_rich_with_user(&model, None, None, "xian", "", 50, &cfg);
        assert!(xian_out.items.iter().any(|it| it.text == "西安"));
        assert!(xian_out.items.iter().any(|it| it.text == "西"));

        // B. `jialichuang` cascade: concise full (<=3), prefix words (`家里`/`嘉利`), then all `jia` single chars (`嘉`).
        let jlc_out = decode_rich_with_user(&model, None, None, "jialichuang", "", 250, &cfg);
        assert_eq!(jlc_out.segmented_preedit, "jia'li'chuang");
        assert_eq!(jlc_out.first_syllable_len, 3);
        let full_cnt = jlc_out.items.iter().filter(|it| it.kind == CandidateKind::Full).count();
        assert!(full_cnt <= 3);
        assert!(!jlc_out.full_candidates.is_empty());
        assert_eq!(
            jlc_out.full_candidates.first().map(String::as_str),
            jlc_out.items.first().map(|it| it.text.as_str())
        );
        assert!(
            jlc_out.full_candidates.iter().all(|s| s.chars().count() == 3),
            "legacy full_candidates must never leak partial prefixes: {:?}",
            jlc_out.full_candidates
        );
        let prefix_words: Vec<&str> = jlc_out
            .items
            .iter()
            .filter(|it| it.kind == CandidateKind::PrefixWord)
            .map(|it| it.text.as_str())
            .collect();
        assert!(prefix_words.contains(&"家里"));
        assert!(prefix_words.contains(&"嘉利"));
        let char_off = jlc_out.first_char_offset.expect("first_char_offset present");
        assert!(jlc_out.items[char_off..].iter().any(|it| it.text == "嘉" && it.consumed_len == 3));

        // C. Lock `嘉` -> decode `lichuang` with context `嘉` -> `立创` wins; commit ("jialichuang", "嘉立创") twice -> promotes to #1.
        let lc_out = decode_rich_with_user(&model, None, None, "lichuang", "嘉", 250, &cfg);
        assert_eq!(lc_out.items.first().map(|x| x.text.as_str()), Some("立创"));

        let mut engine = Engine::with_model(model);
        engine.convert("jialichuang", 50);
        engine.commit("嘉立创");
        let after_1 = engine.convert("jialichuang", 50);
        assert_eq!(after_1.get(1).map(String::as_str), Some("嘉立创"));
        engine.commit("嘉立创");
        let after_2 = engine.convert("jialichuang", 50);
        assert_eq!(after_2.first().map(String::as_str), Some("嘉立创"));
    }

    #[test]
    fn explicit_apostrophe_blocks_abbrev_cross_join_and_rescues_zero_initial_false_exact() {
        use crate::decoder::{decode_rich_with_user, CandidateKind};

        let words = [
            "<bos>", "<eos>", "<pause>", "原", "员", "告", "工", "称", "程", "与", "昂",
            "方", "案", "西", "安", "员工", "原告", "工程", "方案", "西安", "原工程", "员工称",
        ];
        let mut word_offsets = Vec::with_capacity(words.len() + 1);
        let mut word_bytes = Vec::new();
        for w in &words {
            word_offsets.push(word_bytes.len() as u32);
            word_bytes.extend_from_slice(w.as_bytes());
        }
        word_offsets.push(word_bytes.len() as u32);

        let n = words.len();
        let mut unigram_logp = vec![-7.0_f32; n];
        unigram_logp[EOS_ID as usize] = -2.0;
        unigram_logp[PAUSE_ID as usize] = -2.5;
        unigram_logp[3] = -2.5; // 原
        unigram_logp[4] = -3.0; // 员
        unigram_logp[5] = -3.5; // 告
        unigram_logp[6] = -3.0; // 工
        unigram_logp[7] = -3.2; // 称
        unigram_logp[8] = -3.4; // 程
        unigram_logp[9] = -2.6; // 与
        unigram_logp[10] = -5.5; // 昂
        unigram_logp[11] = -2.8; // 方
        unigram_logp[12] = -3.2; // 案
        unigram_logp[13] = -2.8; // 西
        unigram_logp[14] = -3.0; // 安
        unigram_logp[15] = -1.6; // 员工
        unigram_logp[16] = -1.8; // 原告
        unigram_logp[17] = -1.7; // 工程
        unigram_logp[18] = -1.5; // 方案
        unigram_logp[19] = -1.5; // 西安
        unigram_logp[20] = -4.0; // 原工程
        unigram_logp[21] = -3.0; // 员工称
        let unigram_bow = vec![-0.2_f32; n];

        let yuan = syllable_id("yuan").unwrap();
        let yu = syllable_id("yu").unwrap();
        let ang = syllable_id("ang").unwrap();
        let gong = syllable_id("gong").unwrap();
        let gao = syllable_id("gao").unwrap();
        let cheng = syllable_id("cheng").unwrap();
        let fang = syllable_id("fang").unwrap();
        let an = syllable_id("an").unwrap();
        let xi = syllable_id("xi").unwrap();

        let exact = build_lex_table(
            vec![
                (pack_exact(&[yuan]).unwrap(), LexEntry { word_id: 3, reading_logp: 0.0 }),
                (pack_exact(&[yuan]).unwrap(), LexEntry { word_id: 4, reading_logp: -0.1 }),
                (pack_exact(&[gao]).unwrap(), LexEntry { word_id: 5, reading_logp: 0.0 }),
                (pack_exact(&[gong]).unwrap(), LexEntry { word_id: 6, reading_logp: 0.0 }),
                (pack_exact(&[cheng]).unwrap(), LexEntry { word_id: 7, reading_logp: 0.0 }),
                (pack_exact(&[cheng]).unwrap(), LexEntry { word_id: 8, reading_logp: -0.1 }),
                (pack_exact(&[yu]).unwrap(), LexEntry { word_id: 9, reading_logp: 0.0 }),
                (pack_exact(&[ang]).unwrap(), LexEntry { word_id: 10, reading_logp: 0.0 }),
                (pack_exact(&[fang]).unwrap(), LexEntry { word_id: 11, reading_logp: 0.0 }),
                (pack_exact(&[an]).unwrap(), LexEntry { word_id: 12, reading_logp: 0.0 }),
                (pack_exact(&[xi]).unwrap(), LexEntry { word_id: 13, reading_logp: 0.0 }),
                (pack_exact(&[an]).unwrap(), LexEntry { word_id: 14, reading_logp: 0.0 }),
                (pack_exact(&[yuan, gong]).unwrap(), LexEntry { word_id: 15, reading_logp: 0.0 }),
                (pack_exact(&[yuan, gao]).unwrap(), LexEntry { word_id: 16, reading_logp: 0.0 }),
                (pack_exact(&[gong, cheng]).unwrap(), LexEntry { word_id: 17, reading_logp: 0.0 }),
                (pack_exact(&[fang, an]).unwrap(), LexEntry { word_id: 18, reading_logp: 0.0 }),
                (pack_exact(&[xi, an]).unwrap(), LexEntry { word_id: 19, reading_logp: 0.0 }),
            ]
            .into_iter(),
        );

        let mut initial_chars: [Vec<LexEntry>; 26] = std::array::from_fn(|_| Vec::new());
        initial_chars[(b'g' - b'a') as usize] = vec![
            LexEntry { word_id: 6, reading_logp: 0.0 },
            LexEntry { word_id: 5, reading_logp: -0.1 },
        ];
        initial_chars[(b'c' - b'a') as usize] = vec![
            LexEntry { word_id: 7, reading_logp: 0.0 },
            LexEntry { word_id: 8, reading_logp: -0.1 },
        ];

        let abbrev_tail = build_lex_table(
            vec![
                (pack_abbrev_tail(&[yuan], b'g' - b'a').unwrap(), LexEntry { word_id: 15, reading_logp: 0.0 }),
                (pack_abbrev_tail(&[yuan], b'g' - b'a').unwrap(), LexEntry { word_id: 16, reading_logp: -0.1 }),
            ]
            .into_iter(),
        );
        let abbrev_init = build_lex_table(
            vec![
                (pack_initials(&[b'g' - b'a', b'c' - b'a']).unwrap(), LexEntry { word_id: 17, reading_logp: 0.0 }),
            ]
            .into_iter(),
        );

        let mut bigram_offsets = vec![0u32; n + 1];
        let mut bigram_w2 = Vec::new();
        let mut bigram_logp = Vec::new();
        let mut bigram_bow = Vec::new();
        for w1 in 0..n {
            bigram_offsets[w1] = bigram_w2.len() as u32;
            match w1 {
                0 => {
                    bigram_w2.extend_from_slice(&[3, 15, 16, 18, 19]);
                    bigram_logp.extend_from_slice(&[-1.5, -1.0, -1.2, -1.0, -1.0]);
                    bigram_bow.extend_from_slice(&[-0.1; 5]);
                }
                3 => {
                    bigram_w2.push(17);
                    bigram_logp.push(-1.2);
                    bigram_bow.push(-0.1);
                }
                15 | 16 => {
                    bigram_w2.extend_from_slice(&[1, 7]);
                    bigram_logp.extend_from_slice(&[-0.2, -1.5]);
                    bigram_bow.extend_from_slice(&[-0.1, -0.1]);
                }
                7 | 10 | 17 | 18 | 19 => {
                    bigram_w2.push(EOS_ID);
                    bigram_logp.push(-0.2);
                    bigram_bow.push(-0.1);
                }
                _ => {}
            }
        }
        bigram_offsets[n] = bigram_w2.len() as u32;
        let trigram_offsets = vec![0u32; bigram_w2.len() + 1];

        let model = Model::from_parts(
            word_offsets,
            word_bytes,
            unigram_logp,
            unigram_bow,
            exact,
            initial_chars,
            abbrev_tail,
            abbrev_init,
            bigram_offsets,
            bigram_w2,
            bigram_logp,
            bigram_bow,
            trigram_offsets,
            Vec::new(),
            Vec::new(),
        );
        let cfg = DecoderConfig::default();

        // 1. `yuan'gc`: explicit `'` blocks abbrev span `yuan+g -> 员工/原告`, so `原工程` wins #1!
        let sep_out = decode_rich_with_user(&model, None, None, "yuan'gc", "", 50, &cfg);
        assert_eq!(sep_out.items.first().map(|x| x.text.as_str()), Some("原工程"));
        assert!(!sep_out.items.iter().any(|x| x.text == "员工" || x.text == "原告"));

        // Exact multi-char words with explicit `'` (`xi'an`, `fang'an`) still match cleanly.
        let xian_sep = decode_rich_with_user(&model, None, None, "xi'an", "", 20, &cfg);
        assert_eq!(xian_sep.items.first().map(|x| x.text.as_str()), Some("西安"));
        let fangan_out = decode_rich_with_user(&model, None, None, "fangan", "", 20, &cfg);
        assert_eq!(fangan_out.items.first().map(|x| x.text.as_str()), Some("方案"));

        // 2. `yuang`: rescues false exact split `yu+ang` (`与昂`) into mixed `yuan+g` (`员工`, `原告`).
        let yuang_out = decode_rich_with_user(&model, None, None, "yuang", "", 50, &cfg);
        assert_eq!(yuang_out.segmented_preedit, "yuan'g");
        assert_eq!(yuang_out.first_syllable_len, 4);
        assert_eq!(yuang_out.items.first().map(|x| x.text.as_str()), Some("员工"));
        assert!(yuang_out.items.iter().any(|x| x.text == "与昂" && x.kind == CandidateKind::Full));

        // Explicit `yu'ang` respects user separator and stays `与昂`.
        let yu_ang_out = decode_rich_with_user(&model, None, None, "yu'ang", "", 50, &cfg);
        assert_eq!(yu_ang_out.items.first().map(|x| x.text.as_str()), Some("与昂"));
    }

    #[test]
    fn rich_decode_suppresses_english_non_pinyin_without_hurting_chinese_abbrevs() {
        use crate::decoder::decode_rich_with_user;
        use crate::pinyin::is_standard_pinyin_prefix;

        // 1. Standard pinyin prefix checks (mid-typing Chinese prefixes pass; English patterns fail).
        for py_pref in [
            "zhong", "zho", "zhon", "kulo", "kulon", "wozhon", "guangdon", "yuangc", "haod",
        ] {
            assert!(
                is_standard_pinyin_prefix(py_pref),
                "expected '{py_pref}' to be a valid standard pinyin prefix"
            );
        }
        for non_py in [
            "lilto", "liltoon", "niloto", "nilotoon", "config", "github", "python", "local",
            "hello", "toon", "loop", "gjaq", "wlaq",
        ] {
            assert!(
                !is_standard_pinyin_prefix(non_py),
                "expected '{non_py}' NOT to be a standard pinyin prefix"
            );
        }

        // 2. Toy model containing syllables + initials capable of forcing English strings (`liltoon`,
        // `nilotoon`, `toon`) into nonsensical Chinese, alongside real Chinese abbrevs (`yuangc`,
        // `gc`, `haod`, `zho`, `zhon`).
        let words = [
            "<bos>", "<eos>", "<pause>",
            "立", "李", "老头", "天", "聊", "聊天", "哦", "你", "咯", "听",
            "原", "员", "告", "工", "称", "程", "原告", "工程", "原工程", "员工", "原告称",
            "好", "的", "好的", "中", "欧", "中欧", "呢", "从", "更", "与", "昂", "和",
        ];
        let mut word_offsets = Vec::with_capacity(words.len() + 1);
        let mut word_bytes = Vec::new();
        for w in &words {
            word_offsets.push(word_bytes.len() as u32);
            word_bytes.extend_from_slice(w.as_bytes());
        }
        word_offsets.push(word_bytes.len() as u32);

        let n = words.len();
        let mut unigram_logp = vec![-7.0_f32; n];
        unigram_logp[EOS_ID as usize] = -2.0;
        unigram_logp[PAUSE_ID as usize] = -2.5;
        unigram_logp[3] = -4.5; // 立
        unigram_logp[4] = -4.0; // 李
        unigram_logp[5] = -5.0; // 老头
        unigram_logp[6] = -3.8; // 天
        unigram_logp[7] = -5.0; // 聊
        unigram_logp[8] = -4.5; // 聊天
        unigram_logp[9] = -6.0; // 哦
        unigram_logp[10] = -2.2; // 你
        unigram_logp[11] = -6.5; // 咯
        unigram_logp[12] = -3.5; // 听
        unigram_logp[13] = -2.5; // 原
        unigram_logp[14] = -3.0; // 员
        unigram_logp[15] = -3.5; // 告
        unigram_logp[16] = -3.0; // 工
        unigram_logp[17] = -3.2; // 称
        unigram_logp[18] = -3.4; // 程
        unigram_logp[19] = -1.8; // 原告
        unigram_logp[20] = -1.7; // 工程
        unigram_logp[21] = -3.5; // 原工程
        unigram_logp[22] = -1.6; // 员工
        unigram_logp[23] = -2.2; // 原告称
        unigram_logp[24] = -2.2; // 好
        unigram_logp[25] = -1.5; // 的
        unigram_logp[26] = -1.5; // 好的
        unigram_logp[27] = -2.0; // 中
        unigram_logp[28] = -3.0; // 欧
        unigram_logp[29] = -2.5; // 中欧
        unigram_logp[30] = -3.5; // 呢
        unigram_logp[31] = -2.8; // 从
        unigram_logp[32] = -2.8; // 更
        unigram_logp[33] = -2.6; // 与
        unigram_logp[34] = -5.5; // 昂
        unigram_logp[35] = -2.0; // 和
        let unigram_bow = vec![-0.2_f32; n];

        let li = syllable_id("li").unwrap();
        let ni = syllable_id("ni").unwrap();
        let lo = syllable_id("lo").unwrap();
        let o = syllable_id("o").unwrap();
        let liao = syllable_id("liao").unwrap();
        let tian = syllable_id("tian").unwrap();
        let yuan = syllable_id("yuan").unwrap();
        let yu = syllable_id("yu").unwrap();
        let ang = syllable_id("ang").unwrap();
        let he = syllable_id("he").unwrap();
        let gong = syllable_id("gong").unwrap();
        let gao = syllable_id("gao").unwrap();
        let cheng = syllable_id("cheng").unwrap();
        let hao = syllable_id("hao").unwrap();
        let de = syllable_id("de").unwrap();
        let zhong = syllable_id("zhong").unwrap();
        let ou = syllable_id("ou").unwrap();
        let ne = syllable_id("ne").unwrap();
        let cong = syllable_id("cong").unwrap();
        let geng = syllable_id("geng").unwrap();

        let exact = build_lex_table(
            vec![
                (pack_exact(&[li]).unwrap(), LexEntry { word_id: 3, reading_logp: 0.0 }),
                (pack_exact(&[li]).unwrap(), LexEntry { word_id: 4, reading_logp: -0.1 }),
                (pack_exact(&[o]).unwrap(), LexEntry { word_id: 9, reading_logp: 0.0 }),
                (pack_exact(&[ni]).unwrap(), LexEntry { word_id: 10, reading_logp: 0.0 }),
                (pack_exact(&[lo]).unwrap(), LexEntry { word_id: 11, reading_logp: 0.0 }),
                (pack_exact(&[liao, tian]).unwrap(), LexEntry { word_id: 8, reading_logp: 0.0 }),
                (pack_exact(&[yuan]).unwrap(), LexEntry { word_id: 13, reading_logp: 0.0 }),
                (pack_exact(&[yuan]).unwrap(), LexEntry { word_id: 14, reading_logp: -0.1 }),
                (pack_exact(&[gao]).unwrap(), LexEntry { word_id: 15, reading_logp: 0.0 }),
                (pack_exact(&[gong]).unwrap(), LexEntry { word_id: 16, reading_logp: 0.0 }),
                (pack_exact(&[cheng]).unwrap(), LexEntry { word_id: 17, reading_logp: 0.0 }),
                (pack_exact(&[cheng]).unwrap(), LexEntry { word_id: 18, reading_logp: -0.1 }),
                (pack_exact(&[yuan, gao]).unwrap(), LexEntry { word_id: 19, reading_logp: 0.0 }),
                (pack_exact(&[gong, cheng]).unwrap(), LexEntry { word_id: 20, reading_logp: 0.0 }),
                (pack_exact(&[yuan, gong]).unwrap(), LexEntry { word_id: 22, reading_logp: 0.0 }),
                (pack_exact(&[yuan, gao, cheng]).unwrap(), LexEntry { word_id: 23, reading_logp: 0.0 }),
                (pack_exact(&[hao]).unwrap(), LexEntry { word_id: 24, reading_logp: 0.0 }),
                (pack_exact(&[de]).unwrap(), LexEntry { word_id: 25, reading_logp: 0.0 }),
                (pack_exact(&[hao, de]).unwrap(), LexEntry { word_id: 26, reading_logp: 0.0 }),
                (pack_exact(&[zhong]).unwrap(), LexEntry { word_id: 27, reading_logp: 0.0 }),
                (pack_exact(&[ou]).unwrap(), LexEntry { word_id: 28, reading_logp: 0.0 }),
                (pack_exact(&[zhong, ou]).unwrap(), LexEntry { word_id: 29, reading_logp: 0.0 }),
                (pack_exact(&[ne]).unwrap(), LexEntry { word_id: 30, reading_logp: 0.0 }),
                (pack_exact(&[cong]).unwrap(), LexEntry { word_id: 31, reading_logp: 0.0 }),
                (pack_exact(&[geng]).unwrap(), LexEntry { word_id: 32, reading_logp: 0.0 }),
                (pack_exact(&[yu]).unwrap(), LexEntry { word_id: 33, reading_logp: 0.0 }),
                (pack_exact(&[ang]).unwrap(), LexEntry { word_id: 34, reading_logp: 0.0 }),
                (pack_exact(&[he]).unwrap(), LexEntry { word_id: 35, reading_logp: 0.0 }),
            ]
            .into_iter(),
        );

        let mut initial_chars: [Vec<LexEntry>; 26] = std::array::from_fn(|_| Vec::new());
        initial_chars[(b'l' - b'a') as usize] = vec![
            LexEntry { word_id: 3, reading_logp: 0.0 },
            LexEntry { word_id: 7, reading_logp: -0.1 },
        ];
        initial_chars[(b't' - b'a') as usize] = vec![
            LexEntry { word_id: 6, reading_logp: 0.0 },
            LexEntry { word_id: 12, reading_logp: -0.1 },
        ];
        initial_chars[(b'n' - b'a') as usize] = vec![
            LexEntry { word_id: 10, reading_logp: 0.0 },
            LexEntry { word_id: 30, reading_logp: -0.2 },
        ];
        initial_chars[(b'g' - b'a') as usize] = vec![
            LexEntry { word_id: 32, reading_logp: 0.0 },
            LexEntry { word_id: 16, reading_logp: -0.1 },
        ];
        initial_chars[(b'c' - b'a') as usize] = vec![
            LexEntry { word_id: 31, reading_logp: 0.0 },
            LexEntry { word_id: 17, reading_logp: -0.1 },
        ];
        initial_chars[(b'z' - b'a') as usize] = vec![
            LexEntry { word_id: 27, reading_logp: 0.0 },
        ];
        initial_chars[(b'd' - b'a') as usize] = vec![
            LexEntry { word_id: 25, reading_logp: 0.0 },
        ];
        initial_chars[(b'h' - b'a') as usize] = vec![
            LexEntry { word_id: 35, reading_logp: 0.0 },
        ];

        let abbrev_tail = build_lex_table(
            vec![
                (pack_abbrev_tail(&[hao], b'd' - b'a').unwrap(), LexEntry { word_id: 26, reading_logp: 0.0 }),
                (pack_abbrev_tail(&[yuan], b'g' - b'a').unwrap(), LexEntry { word_id: 19, reading_logp: 0.0 }),
                (pack_abbrev_tail(&[yuan], b'g' - b'a').unwrap(), LexEntry { word_id: 22, reading_logp: -0.1 }),
            ]
            .into_iter(),
        );
        let abbrev_init = build_lex_table(
            vec![
                (pack_initials(&[b'g' - b'a', b'c' - b'a']).unwrap(), LexEntry { word_id: 20, reading_logp: 0.0 }),
                (pack_initials(&[b'l' - b'a', b't' - b'a']).unwrap(), LexEntry { word_id: 8, reading_logp: 0.0 }),
            ]
            .into_iter(),
        );

        let mut bigram_offsets = vec![0u32; n + 1];
        let mut bigram_w2 = Vec::new();
        let mut bigram_logp = Vec::new();
        let mut bigram_bow = Vec::new();
        for w1 in 0..n {
            bigram_offsets[w1] = bigram_w2.len() as u32;
            match w1 {
                0 => {
                    bigram_w2.extend_from_slice(&[13, 19, 20, 22, 26, 27, 29]);
                    bigram_logp.extend_from_slice(&[-1.5, -1.0, -1.0, -1.0, -1.0, -1.5, -1.5]);
                    bigram_bow.extend_from_slice(&[-0.1; 7]);
                }
                19 | 20 | 22 | 26 | 29 => {
                    bigram_w2.push(EOS_ID);
                    bigram_logp.push(-0.2);
                    bigram_bow.push(-0.1);
                }
                13 => {
                    bigram_w2.push(20);
                    bigram_logp.push(-1.2);
                    bigram_bow.push(-0.1);
                }
                _ => {}
            }
        }
        bigram_offsets[n] = bigram_w2.len() as u32;
        let trigram_offsets = vec![0u32; bigram_w2.len() + 1];

        let model = Model::from_parts(
            word_offsets,
            word_bytes,
            unigram_logp,
            unigram_bow,
            exact,
            initial_chars,
            abbrev_tail,
            abbrev_init,
            bigram_offsets,
            bigram_w2,
            bigram_logp,
            bigram_bow,
            trigram_offsets,
            Vec::new(),
            Vec::new(),
        );
        let cfg = DecoderConfig::default();

        // Unreachable strings (`config`, `git`, `github`) return empty items without leaking Tier 2/3 Chinese prefixes.
        for unr in ["config", "git", "github"] {
            let out = decode_rich_with_user(&model, None, None, unr, "", 250, &cfg);
            assert!(
                out.items.is_empty() && out.full_candidates.is_empty(),
                "expected unreachable '{unr}' to yield empty items, got {:?}",
                out.items
            );
            assert_eq!(out.segmented_preedit, unr);
        }

        // Implausible English abbrev+vowel/bare-o chains (`liltoon`, `nilotoon`, `lilto`, `niloto`,
        // `toon`, `code`) are suppressed completely.
        for eng in ["liltoon", "nilotoon", "lilto", "niloto", "toon", "code"] {
            let out = decode_rich_with_user(&model, None, None, eng, "", 250, &cfg);
            assert!(
                out.items.is_empty() && out.full_candidates.is_empty(),
                "expected English '{eng}' to yield empty items, got {:?}",
                out.items
            );
            assert_eq!(out.segmented_preedit, eng);
        }

        // Valid Chinese abbreviations, mixed inputs, apostrophe-separated inputs, and mid-typing prefixes
        // continue to produce normal Chinese candidates.
        let yuangc_out = decode_rich_with_user(&model, None, None, "yuangc", "", 50, &cfg);
        assert!(
            matches!(
                yuangc_out.items.first().map(|x| x.text.as_str()),
                Some("原告称" | "原工程")
            ),
            "unexpected yuangc top1: {:?}",
            yuangc_out.items
        );
        assert_eq!(
            decode_rich_with_user(&model, None, None, "yuan'gc", "", 50, &cfg)
                .items
                .first()
                .map(|x| x.text.as_str()),
            Some("原工程")
        );
        assert!(
            !decode_rich_with_user(&model, None, None, "yuang", "", 50, &cfg)
                .items
                .is_empty()
        );
        assert_eq!(
            decode_rich_with_user(&model, None, None, "gc", "", 50, &cfg)
                .items
                .first()
                .map(|x| x.text.as_str()),
            Some("工程")
        );
        assert_eq!(
            decode_rich_with_user(&model, None, None, "haod", "", 50, &cfg)
                .items
                .first()
                .map(|x| x.text.as_str()),
            Some("好的")
        );
        assert!(!decode_rich_with_user(&model, None, None, "zho", "", 50, &cfg)
            .items
            .is_empty());
        assert!(!decode_rich_with_user(&model, None, None, "zhon", "", 50, &cfg)
            .items
            .is_empty());
    }

    #[test]
    fn rich_decode_learns_frequent_long_english_and_predicts_without_hijacking_pinyin_top1() {
        use crate::decoder::decode_rich_with_user;

        let mut model = make_toy_model();
        let _ = &mut model;
        let cfg = DecoderConfig::default();
        let mut user = UserMemory::default();

        // 1. Before learning, non-pinyin `nilot` / `antig` stay empty (anti-pollution).
        assert!(decode_rich_with_user(&model, None, Some(&user), "nilot", "", 20, &cfg)
            .items
            .is_empty());

        // 2. Committing `NiloToon` once only stages it; committing twice promotes it.
        user.record_commit(&model, "NiloToon", "NiloToon", "", None, None);
        assert!(decode_rich_with_user(&model, None, Some(&user), "nilot", "", 20, &cfg)
            .items
            .is_empty());
        user.record_commit(&model, "NiloToon", "NiloToon", "", None, None);
        assert_eq!(user.stats().active_english_words, 1);

        // Non-pinyin prefix `nilot` now predicts `NiloToon` at #1 followed by raw `nilot`.
        let nilot_out = decode_rich_with_user(&model, None, Some(&user), "nilot", "", 20, &cfg);
        assert_eq!(
            nilot_out
                .items
                .iter()
                .map(|it| it.text.as_str())
                .collect::<Vec<_>>(),
            vec!["NiloToon", "nilot"]
        );

        // Unreachable / non-initial `vsco` (`vscode`) also predicts after 2 commits.
        user.record_commit(&model, "vscode", "vscode", "", None, None);
        user.record_commit(&model, "vscode", "vscode", "", None, None);
        let vsco_out = decode_rich_with_user(&model, None, Some(&user), "vsco", "", 20, &cfg);
        assert_eq!(
            vsco_out.items.first().map(|it| it.text.as_str()),
            Some("vscode")
        );

        // 3. Valid pinyin (`xian` vs learned `xianlong`):
        // Learn `xianlong` (an 8-char ASCII identifier starting with valid pinyin `xian`).
        let base_xian = decode_rich_with_user(&model, None, None, "xian", "", 20, &cfg);
        user.record_commit(&model, "xianlong", "xianlong", "", None, None);
        user.record_commit(&model, "xianlong", "xianlong", "", None, None);
        let xian_out = decode_rich_with_user(&model, None, Some(&user), "xian", "", 20, &cfg);
        assert_eq!(
            xian_out.items[0].text, base_xian.items[0].text,
            "Chinese top-1 must stay intact"
        );
        assert!(
            xian_out
                .items
                .iter()
                .take(3)
                .any(|it| it.text == "xianlong"),
            "learned long English should surface on page 1: {:?}",
            xian_out.items
        );

        // Multi-syllable valid pinyin `kuaile` + learned `kuaile_app`: Chinese #1 stays,
        // `first_char_offset` shifts accurately to point to the first PrefixChar!
        user.record_commit(&model, "kuaile_app", "kuaile_app", "", None, None);
        user.record_commit(&model, "kuaile_app", "kuaile_app", "", None, None);
        let kuaile_out = decode_rich_with_user(&model, None, Some(&user), "kuaile", "", 20, &cfg);
        assert_eq!(kuaile_out.items[0].text, "快乐");
        let eng_pos = kuaile_out
            .items
            .iter()
            .position(|it| it.text == "kuaile_app")
            .expect("kuaile_app should appear");
        assert!(eng_pos >= 1 && eng_pos <= 2, "got {eng_pos}: {:?}", kuaile_out.items);
        if let Some(off) = kuaile_out.first_char_offset {
            assert_eq!(kuaile_out.items[off].kind, CandidateKind::PrefixChar);
        }

        // 4. Undo removes/demotes learned English word immediately.
        let mut eng = Engine::with_model(Arc::new(model));
        eng.convert("antigravity", 10);
        eng.commit("antigravity");
        eng.convert("antigravity", 10);
        eng.commit("antigravity");
        assert!(eng.convert("antig", 10).contains(&"antigravity".to_owned()));
        assert!(eng.undo());
        assert!(!eng.convert("antig", 10).contains(&"antigravity".to_owned()));
    }

    /// Five two-character words that all abbreviate to `zc`, and two single characters under `z`.
    fn make_initials_toy_model() -> Model {
        let words = [
            "<bos>", "<eos>", "<pause>", "在", "这", "支持", "这次", "注册", "再次", "正常",
        ];
        let mut word_offsets = Vec::with_capacity(words.len() + 1);
        let mut word_bytes = Vec::new();
        for w in &words {
            word_offsets.push(word_bytes.len() as u32);
            word_bytes.extend_from_slice(w.as_bytes());
        }
        word_offsets.push(word_bytes.len() as u32);

        let n = words.len();
        let mut unigram_logp = vec![-8.0_f32; n];
        unigram_logp[EOS_ID as usize] = -2.0;
        unigram_logp[PAUSE_ID as usize] = -2.5;
        for (id, logp) in [(3, -2.5), (4, -2.8), (5, -3.0), (6, -3.2), (7, -3.4), (8, -3.6), (9, -4.0)] {
            unigram_logp[id] = logp;
        }
        let unigram_bow = vec![-0.2_f32; n];

        let syl = |s: &str| syllable_id(s).unwrap();
        let entry = |word_id: u32| LexEntry { word_id, reading_logp: 0.0 };
        let exact = build_lex_table(
            [
                (pack_exact(&[syl("zai")]).unwrap(), entry(3)),
                (pack_exact(&[syl("zhe")]).unwrap(), entry(4)),
                (pack_exact(&[syl("zhi"), syl("chi")]).unwrap(), entry(5)),
                (pack_exact(&[syl("zhe"), syl("ci")]).unwrap(), entry(6)),
                (pack_exact(&[syl("zhu"), syl("ce")]).unwrap(), entry(7)),
                (pack_exact(&[syl("zai"), syl("ci")]).unwrap(), entry(8)),
                (pack_exact(&[syl("zheng"), syl("chang")]).unwrap(), entry(9)),
            ]
            .into_iter(),
        );
        let mut initial_chars: [Vec<LexEntry>; 26] = std::array::from_fn(|_| Vec::new());
        initial_chars[(b'z' - b'a') as usize] = vec![entry(3), entry(4)];
        let zc = pack_initials(&[b'z' - b'a', b'c' - b'a']).unwrap();
        let abbrev_init = build_lex_table((5..=9).map(|id| (zc, entry(id))));

        Model::from_parts(
            word_offsets,
            word_bytes,
            unigram_logp,
            unigram_bow,
            exact,
            initial_chars,
            build_lex_table(std::iter::empty()),
            abbrev_init,
            vec![0u32; n + 1],
            Vec::new(),
            Vec::new(),
            Vec::new(),
            vec![0u32; 1],
            Vec::new(),
            Vec::new(),
        )
    }

    #[test]
    fn rich_abbreviation_keeps_every_whole_input_lexicon_word_reachable() {
        use crate::decoder::{decode_rich_with_user, CandidateKind};

        let model = make_initials_toy_model();
        let cfg = DecoderConfig::default();
        // `zc` abbreviates five lexicon words. Which of them lead depends on the text before the
        // caret, but none may be cut from the list by the concise three-candidate head.
        for context in ["", "支持", "这次", "正常"] {
            let out = decode_rich_with_user(&model, None, None, "zc", context, 50, &cfg);
            let full: Vec<&str> = out
                .items
                .iter()
                .take_while(|it| it.kind == CandidateKind::Full)
                .map(|it| it.text.as_str())
                .collect();
            for want in ["支持", "这次", "注册", "再次", "正常"] {
                assert!(full.contains(&want), "context {context:?}: {want} missing from {full:?}");
                assert!(
                    out.full_candidates.iter().any(|c| c == want),
                    "context {context:?}: {want} missing from {:?}",
                    out.full_candidates
                );
            }
            // The single characters of the first letter still follow the full-span words.
            assert_eq!(out.first_char_offset, Some(full.len()));
            let chars = &out.items[full.len()..];
            assert!(chars.iter().all(|it| it.kind == CandidateKind::PrefixChar && it.consumed_len == 1));
            assert!(chars.iter().any(|it| it.text == "在"));
        }
        // `limit` still bounds the list.
        assert_eq!(decode_rich_with_user(&model, None, None, "zc", "", 4, &cfg).items.len(), 4);
    }

    /// Twenty-five homophones read `zi ci`, most frequent first, of which the abbreviation table
    /// stores twelve under `zc` (as the trained model does), and two single characters read `zi`.
    fn make_whole_word_toy_model() -> (Model, Vec<String>) {
        let homophones: Vec<String> = (0..25u32)
            .map(|i| {
                let ch = |cp: u32| char::from_u32(cp).unwrap();
                format!("{}{}", ch(0x4E00 + 2 * i), ch(0x4E01 + 2 * i))
            })
            .collect();
        let mut words = vec!["<bos>", "<eos>", "<pause>", "子", "字"];
        words.extend(homophones.iter().map(String::as_str));
        let mut word_offsets = Vec::with_capacity(words.len() + 1);
        let mut word_bytes = Vec::new();
        for w in &words {
            word_offsets.push(word_bytes.len() as u32);
            word_bytes.extend_from_slice(w.as_bytes());
        }
        word_offsets.push(word_bytes.len() as u32);

        let n = words.len();
        let mut unigram_logp = vec![-8.0_f32; n];
        unigram_logp[EOS_ID as usize] = -2.0;
        unigram_logp[PAUSE_ID as usize] = -2.5;
        unigram_logp[3] = -2.5;
        unigram_logp[4] = -2.8;
        for i in 0..homophones.len() {
            unigram_logp[5 + i] = -3.0 - 0.1 * i as f32;
        }
        let unigram_bow = vec![-0.2_f32; n];

        let zi = syllable_id("zi").unwrap();
        let ci = syllable_id("ci").unwrap();
        let entry = |word_id: usize| LexEntry { word_id: word_id as u32, reading_logp: 0.0 };
        let zi_ci = pack_exact(&[zi, ci]).unwrap();
        let exact = build_lex_table(
            [(pack_exact(&[zi]).unwrap(), entry(3)), (pack_exact(&[zi]).unwrap(), entry(4))]
                .into_iter()
                .chain((0..homophones.len()).map(|i| (zi_ci, entry(5 + i)))),
        );
        let mut initial_chars: [Vec<LexEntry>; 26] = std::array::from_fn(|_| Vec::new());
        initial_chars[(b'z' - b'a') as usize] = vec![entry(3), entry(4)];
        let zc = pack_initials(&[b'z' - b'a', b'c' - b'a']).unwrap();
        let abbrev_init = build_lex_table((0..12).map(|i| (zc, entry(5 + i))));

        let model = Model::from_parts(
            word_offsets,
            word_bytes,
            unigram_logp,
            unigram_bow,
            exact,
            initial_chars,
            build_lex_table(std::iter::empty()),
            abbrev_init,
            vec![0u32; n + 1],
            Vec::new(),
            Vec::new(),
            Vec::new(),
            vec![0u32; 1],
            Vec::new(),
            Vec::new(),
        );
        (model, homophones)
    }

    #[test]
    fn rich_whole_input_words_fill_the_head_and_overflow_after_single_chars() {
        use crate::decoder::{decode_rich_with_user, CandidateKind};

        let (model, words) = make_whole_word_toy_model();
        let cfg = DecoderConfig::default();
        // Spelled homophones (`zici`) and the words of an abbreviation (`zc`) alike: twenty
        // whole-input words lead, the single characters follow, the other words come last.
        for keys in ["zici", "zc"] {
            let out = decode_rich_with_user(&model, None, None, keys, "", 250, &cfg);
            let texts: Vec<&str> = out.items.iter().map(|it| it.text.as_str()).collect();
            let off = out.first_char_offset.expect("single characters offered");
            assert_eq!(texts[..off], words[..20], "{keys}: head");
            let chars = out.items[off..]
                .iter()
                .take_while(|it| it.kind == CandidateKind::PrefixChar)
                .count();
            assert_eq!(texts[off..off + chars], ["子", "字"], "{keys}: single characters");
            assert_eq!(texts[off + chars..], words[20..], "{keys}: overflow");
            for (i, it) in out.items.iter().enumerate() {
                let is_char = (off..off + chars).contains(&i);
                assert_eq!(it.kind == CandidateKind::PrefixChar, is_char, "{keys}: {texts:?}");
                assert_eq!(it.consumed_len, if is_char { keys.len() / 2 } else { keys.len() });
            }
            assert_eq!(out.full_candidates, words, "{keys}: legacy full-span list");

            // `limit` still bounds the list.
            let short = decode_rich_with_user(&model, None, None, keys, "", 10, &cfg);
            assert_eq!(short.items.len(), 10, "{keys}");
        }

        // An input no single word reads as keeps the concise head of the cascade.
        let long = decode_rich_with_user(&model, None, None, "zicizici", "", 250, &cfg);
        let full = long.items.iter().filter(|it| it.kind == CandidateKind::Full).count();
        assert!((1..=3).contains(&full), "{:?}", long.items);
        assert!(long.items[..full].iter().all(|it| it.kind == CandidateKind::Full));
    }

    /// `bu zhi dao` read by five words of falling frequency, the prefix `bu zhi` by a common and
    /// a rare word, and one single character read `bu`.
    fn make_prefix_toy_model() -> Model {
        let words = [
            "<bos>", "<eos>", "<pause>", "布", "不知", "布置", "不知道", "步之道", "部制导",
            "捕之盗", "补至稻",
        ];
        let mut word_offsets = Vec::with_capacity(words.len() + 1);
        let mut word_bytes = Vec::new();
        for w in &words {
            word_offsets.push(word_bytes.len() as u32);
            word_bytes.extend_from_slice(w.as_bytes());
        }
        word_offsets.push(word_bytes.len() as u32);

        let n = words.len();
        let mut unigram_logp = vec![-8.0_f32; n];
        unigram_logp[EOS_ID as usize] = -2.0;
        unigram_logp[PAUSE_ID as usize] = -2.5;
        let freqs = [-4.0, -3.0, -8.0, -2.5, -4.0, -5.0, -9.5, -10.0];
        unigram_logp[3..].copy_from_slice(&freqs);
        let unigram_bow = vec![-0.2_f32; n];

        let [bu, zhi, dao] = ["bu", "zhi", "dao"].map(|s| syllable_id(s).unwrap());
        let entry = |word_id: u32| LexEntry { word_id, reading_logp: 0.0 };
        let exact = build_lex_table(
            [
                (pack_exact(&[bu]).unwrap(), entry(3)),
                (pack_exact(&[bu, zhi]).unwrap(), entry(4)),
                (pack_exact(&[bu, zhi]).unwrap(), entry(5)),
            ]
            .into_iter()
            .chain((6..=10).map(|id| (pack_exact(&[bu, zhi, dao]).unwrap(), entry(id)))),
        );

        Model::from_parts(
            word_offsets,
            word_bytes,
            unigram_logp,
            unigram_bow,
            exact,
            std::array::from_fn(|_| Vec::new()),
            build_lex_table(std::iter::empty()),
            build_lex_table(std::iter::empty()),
            vec![0u32; n + 1],
            Vec::new(),
            Vec::new(),
            Vec::new(),
            vec![0u32; 1],
            Vec::new(),
            Vec::new(),
        )
    }

    #[test]
    fn rich_head_orders_prefix_words_and_whole_input_words_by_score() {
        use crate::decoder::{decode_rich_with_user, CandidateKind};

        let model = make_prefix_toy_model();
        let out = decode_rich_with_user(
            &model,
            None,
            None,
            "buzhidao",
            "",
            250,
            &DecoderConfig::default(),
        );
        let listed: Vec<(&str, CandidateKind, usize)> = out
            .items
            .iter()
            .map(|it| (it.text.as_str(), it.kind, it.consumed_len))
            .collect();
        // The three best words stay first. After them the common prefix word 不知 leads the rare
        // whole-input words, which in turn lead the rare prefix word 布置: a prefix word pays
        // for the keys it leaves.
        assert_eq!(
            listed,
            [
                ("不知道", CandidateKind::Full, 8),
                ("步之道", CandidateKind::Full, 8),
                ("部制导", CandidateKind::Full, 8),
                ("不知", CandidateKind::PrefixWord, 5),
                ("捕之盗", CandidateKind::Full, 8),
                ("补至稻", CandidateKind::Full, 8),
                ("布置", CandidateKind::PrefixWord, 5),
                ("布", CandidateKind::PrefixChar, 2),
            ]
        );
        assert_eq!(out.first_char_offset, Some(7));
    }

    #[test]
    fn zero_context_single_syllable_ranks_by_unigram_prior() {
        let model = Arc::new(make_toy_model());
        let mut eng = Engine::with_model(model.clone());
        let cfg = DecoderConfig::default();

        // In toy model, `先` has higher unigram (-3.5) than `西安` (-4.0) even without <bos>->先 bigram.
        assert_eq!(eng.convert("xian", 5).first().map(String::as_str), Some("先"));
        let rich = decoder::decode_rich_with_user(&model, None, None, "xian", "", 5, &cfg);
        assert_eq!(rich.items.first().map(|c| c.text.as_str()), Some("先"));

        // With preceding Chinese context, single-letter abbrev still uses context (`我吃过饭` + `l` -> `了`).
        eng.set_context(vec![ContextSegment {
            text: "我吃过饭".into(),
            keys: None,
        }]);
        assert_eq!(eng.convert("l", 5).first().map(String::as_str), Some("了"));
    }

    #[test]
    fn regression_de_vs_deng_and_li_ranking_with_real_model() {
        let root = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("..").join("..");
        let model_path = root.join("models").join("ime_model.bin");
        let reranker_path = root.join("models").join("reranker.bin");
        if !model_path.is_file() || !reranker_path.is_file() {
            return;
        }
        let model = Arc::new(Model::load(&model_path).expect("load model"));
        let reranker = Arc::new(Reranker::load(&reranker_path).expect("load reranker"));
        let cfg = DecoderConfig::default();

        let top1_plain = |ctx: &str, keys: &str| -> Option<String> {
            decoder::decode_with_user(&model, Some(&reranker), None, keys, ctx, 5, &cfg)
                .candidates
                .into_iter()
                .next()
        };
        let top1_rich = |ctx: &str, keys: &str| -> Option<String> {
            decoder::decode_rich_with_user(&model, Some(&reranker), None, keys, ctx, 10, &cfg)
                .items
                .into_iter()
                .next()
                .map(|it| it.text)
        };

        for (ctx, keys, want) in [
            ("加入频道", "d", "的"),
            ("配置参数", "d", "的"),
            ("系统设置", "d", "的"),
            ("保存数据", "d", "的"),
            ("加入", "pindaod", "频道的"),
            ("我", "j", "就"),
            ("我", "s", "是"),
            ("不要混在general", "li", "里"),
            ("", "li", "里"),
            ("", "ge", "个"),
            ("", "jiu", "就"),
            ("", "liang", "两"),
            ("老", "li", "李"),
        ] {
            assert_eq!(
                top1_plain(ctx, keys).as_deref(),
                Some(want),
                "plain ctx={ctx:?} keys={keys:?}"
            );
            assert_eq!(
                top1_rich(ctx, keys).as_deref(),
                Some(want),
                "rich ctx={ctx:?} keys={keys:?}"
            );
        }
    }

    #[test]
    fn regression_single_char_context_le_and_de_ranking_with_real_model() {
        let root = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("..").join("..");
        let model_path = root.join("models").join("ime_model.bin");
        let reranker_path = root.join("models").join("reranker.bin");
        if !model_path.is_file() || !reranker_path.is_file() {
            return;
        }
        let model = Arc::new(Model::load(&model_path).expect("load model"));
        let reranker = Arc::new(Reranker::load(&reranker_path).expect("load reranker"));
        let cfg = DecoderConfig::default();

        let top1_plain = |ctx: &str, keys: &str| -> Option<String> {
            decoder::decode_with_user(&model, Some(&reranker), None, keys, ctx, 5, &cfg)
                .candidates
                .into_iter()
                .next()
        };
        let top1_rich = |ctx: &str, keys: &str| -> Option<String> {
            decoder::decode_rich_with_user(&model, Some(&reranker), None, keys, ctx, 10, &cfg)
                .items
                .into_iter()
                .next()
                .map(|it| it.text)
        };

        for (ctx, keys, want) in [
            ("修", "l", "了"),
            ("修", "le", "了"),
            ("我修", "l", "了"),
            ("把车修", "l", "了"),
            ("刚修", "l", "了"),
            ("修", "d", "的"),
            ("修", "de", "的"),
            ("正在修", "d", "的"),
            ("刚修", "d", "的"),
            ("改", "l", "了"),
            ("改", "d", "的"),
            ("关", "l", "了"),
            ("查", "l", "了"),
            ("把代码改", "l", "了"),
            ("我看", "d", "的"),
            ("刚开", "d", "的"),
            ("他发", "d", "的"),
            ("我学", "d", "的"),
            ("他写", "d", "的"),
            ("一", "g", "个"),
            ("这", "g", "个"),
            ("什", "m", "么"),
            ("没", "y", "有"),
            ("不", "s", "是"),
            ("就", "s", "是"),
            ("算", "l", "了"),
            ("没", "l", "了"),
            ("真", "d", "的"),
            ("我们走", "b", "吧"),
            ("你好", "m", "吗"),
            ("快", "le", "乐"),
            ("什", "me", "么"),
            ("银", "hang", "行"),
            ("银", "xing", "杏"),
        ] {
            assert_eq!(
                top1_plain(ctx, keys).as_deref(),
                Some(want),
                "plain ctx={ctx:?} keys={keys:?}"
            );
            assert_eq!(
                top1_rich(ctx, keys).as_deref(),
                Some(want),
                "rich ctx={ctx:?} keys={keys:?}"
            );
        }
    }

    #[test]
    fn toy_fuzzy_pinyin_reads_confused_syllables_only_when_enabled() {
        use crate::decoder::{decode_rich_with_user, decode_with_user};
        let model = make_toy_model();
        let exact = DecoderConfig::default();
        let fuzzy = DecoderConfig {
            fuzzy_rules: FuzzyRules::from_ids(["s_sh", "an_ang"]),
            ..DecoderConfig::default()
        };
        let top1 = |keys: &str, cfg: &DecoderConfig| {
            decode_with_user(&model, None, None, keys, "", 5, cfg)
                .candidates
                .into_iter()
                .next()
        };
        // `si` + `me` and `yin` + `han` read nothing exactly in the toy lexicon.
        assert_ne!(top1("sime", &exact).as_deref(), Some("什么"));
        assert_ne!(top1("yinhan", &exact).as_deref(), Some("银行"));
        assert_eq!(top1("sime", &fuzzy).as_deref(), Some("什么"));
        assert_eq!(top1("yinhan", &fuzzy).as_deref(), Some("银行"));
        // Exact pinyin keeps its readings.
        assert_eq!(top1("shime", &fuzzy).as_deref(), Some("什么"));
        assert_eq!(top1("xian", &fuzzy).as_deref(), Some("先"));
        assert_eq!(top1("yinhang", &fuzzy).as_deref(), Some("银行"));
        // Rules not enabled stay off.
        let other = DecoderConfig {
            fuzzy_rules: FuzzyRules::from_ids(["z_zh"]),
            ..DecoderConfig::default()
        };
        assert_ne!(top1("sime", &other).as_deref(), Some("什么"));

        // The rich decoder segments the typed keys and offers the fuzzy word first.
        let rich = decode_rich_with_user(&model, None, None, "sime", "", 10, &fuzzy);
        assert_eq!(rich.items.first().map(|c| c.text.as_str()), Some("什么"));
        assert_eq!(rich.segmented_preedit, "si'me");
    }

    #[test]
    fn toy_typo_correction_fixes_swapped_letters_only_when_enabled() {
        use crate::decoder::decode_with_user;
        let model = make_toy_model();
        let typo = DecoderConfig {
            typo_correction_enabled: true,
            ..DecoderConfig::default()
        };
        let top1 = |keys: &str, cfg: &DecoderConfig| {
            decode_with_user(&model, None, None, keys, "", 5, cfg)
                .candidates
                .into_iter()
                .next()
        };
        assert_ne!(top1("kauile", &DecoderConfig::default()).as_deref(), Some("快乐"));
        assert_eq!(top1("kauile", &typo).as_deref(), Some("快乐"));
        assert_eq!(top1("kuaile", &typo).as_deref(), Some("快乐"));
        assert_eq!(top1("yinhagn", &typo).as_deref(), Some("银行"));
    }

    #[test]
    fn toy_predict_next_words_reads_model_continuations() {
        use crate::decoder::predict_next_words;
        let model = make_toy_model();
        assert_eq!(predict_next_words(&model, "银", None, 5), ["杏", "行"]);
        assert_eq!(predict_next_words(&model, "银", None, 1), ["杏"]);
        assert!(predict_next_words(&model, "银", None, 0).is_empty());
        // No context, sentence end: nothing to continue.
        assert!(predict_next_words(&model, "", None, 5).is_empty());
        assert!(predict_next_words(&model, "银。", None, 5).is_empty());
        // `吃过饭` continues with the particle 了 (never offered alone) or an unlikely 乐.
        assert!(predict_next_words(&model, "吃过饭", None, 5).is_empty());
        // `银行` only ends a sentence.
        assert!(predict_next_words(&model, "银行", None, 5).is_empty());
    }
}
