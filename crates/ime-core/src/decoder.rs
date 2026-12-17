//! Beam search pinyin-to-Chinese decoder over a `Model` and `PinyinDag`.

use std::collections::HashSet;

use crate::model::{ContextState, LexEntry, Model, EOS_ID, NONE_ID};
use crate::pinyin::{
    add_fuzzy_edges, add_typo_edges, build_dag, build_dag_with_abbrev, is_standard_pinyin_prefix,
    pack_abbrev_tail, pack_exact, pack_initials, syllable_matches_digraph, syllable_str,
    typo_correction_applicable, AltEdge, AltKind, DagEdgeKind, FuzzyRules, PinyinDag, SpanPron,
    SYLLABLES,
};
use crate::reranker::Reranker;
use crate::user_dict::{ActiveKeyMatch, UserMemory};

const SINGLE_ABBREV_EOS_SCALE: f32 = 0.28;
const SINGLE_EXACT_EOS_SCALE: f32 = 0.58;
const SINGLE_ABBREV_JOIN_PENALTY: f32 = 2.5;
const SINGLE_ABBREV_UNIGRAM_WEIGHT: f32 = 0.55;
const MULTI_ABBREV_NEURAL_EOS_SCALE: f32 = 0.41;
/// Single characters kept per fuzzy / typo syllable span (exact syllables keep
/// `max_span_exact_char`): a penalized alternative only wins with a common character.
const ALT_SPAN_CHAR_KEEP: usize = 8;
const WHOLE_SYLLABLE_ALT_SCALE: f32 = 2.0;
const ALT_REPEAT_SCALE: f32 = 0.25;

/// Penalty of a fuzzy / typo syllable used as a single character. One fuzzy syllable is weak
/// evidence (`si` read as 是 beside 四月 in `dousiyue`), so it pays `WHOLE_SYLLABLE_ALT_SCALE`
/// times its penalty; typo syllables have no exact competitor and keep theirs.
fn single_char_alt_penalty(alt: &AltEdge) -> f32 {
    match alt.kind {
        AltKind::Fuzzy => alt.penalty * WHOLE_SYLLABLE_ALT_SCALE,
        AltKind::Typo => alt.penalty,
    }
}

/// Penalty of a word reading several alternative syllables: the costliest one in full, the
/// others at `ALT_REPEAT_SCALE`, since a speaker who merges n/l merges it throughout the word
/// (`liulai` -> 牛奶). Exact spans (`0, 0`) stay at exactly `0.0`.
fn repeated_alt_penalty(sum: f32, max: f32) -> f32 {
    max + ALT_REPEAT_SCALE * (sum - max)
}

#[derive(Debug, Clone, Copy)]
pub struct DecoderConfig {
    pub beam_width: usize,
    pub max_per_state: usize,
    pub max_span_exact_char: usize,
    pub max_span_abbrev_char: usize,
    pub max_span_word: usize,
    pub eos_weight: f32,
    pub short_nocontext_eos_weight: f32,
    pub reading_weight: f32,
    pub word_penalty: f32,
    pub abbrev_penalty: f32,
    pub neural_weight: f32,
    pub neural_eos_weight: f32,
    pub rerank_top_k: usize,
    /// Fuzzy-pinyin equivalences to accept (empty = exact pinyin only).
    pub fuzzy_rules: FuzzyRules,
    pub typo_correction_enabled: bool,
    pub cs_ai_boost: bool,
    /// Score penalty (natural log) per fuzzy rule applied to a syllable. Large enough that typed
    /// exact pinyin keeps the top slot (the `precedence` gate holds from about 6.5 with the
    /// reranker on), so a fuzzy reading wins only when the exact one reads as nonsense.
    pub fuzzy_penalty: f32,
    /// Score penalty per typo correction (higher than `abbrev_penalty`, so a correction does not
    /// beat a genuine abbreviation).
    pub typo_penalty: f32,
}

impl Default for DecoderConfig {
    fn default() -> Self {
        Self {
            beam_width: 48,
            max_per_state: 2,
            max_span_exact_char: 24,
            max_span_abbrev_char: 24,
            max_span_word: 12,
            eos_weight: 0.85,
            short_nocontext_eos_weight: 0.85,
            reading_weight: 1.0,
            word_penalty: 0.15,
            abbrev_penalty: 6.0,
            neural_weight: 0.45,
            neural_eos_weight: 0.85,
            rerank_top_k: 10,
            fuzzy_rules: FuzzyRules::NONE,
            typo_correction_enabled: false,
            cs_ai_boost: false,
            fuzzy_penalty: 6.5,
            typo_penalty: 10.0,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct DecodeOutcome {
    pub candidates: Vec<String>,
    pub base_top1: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CandidateKind {
    #[default]
    Full,
    PrefixWord,
    PrefixChar,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CandidateItem {
    pub text: String,
    pub consumed_len: usize,
    pub kind: CandidateKind,
}

#[derive(Debug, Clone, Default)]
pub struct RichDecodeOutcome {
    pub items: Vec<CandidateItem>,
    pub full_candidates: Vec<String>,
    pub base_top1: Option<String>,
    pub segmented_preedit: String,
    pub first_char_offset: Option<usize>,
    pub first_syllable_len: usize,
}

#[derive(Debug, Clone, Copy)]
enum SpanWord {
    Model(u32),
    UserOov(usize),
}

#[derive(Debug, Clone, Copy)]
struct SpanEdge {
    start: usize,
    word: SpanWord,
    reading_logp: f32,
    abbrev_count: u8,
    pron: SpanPron,
    user_boost: f32,
    domain_boost: f32,
    /// Fuzzy / typo penalty of the alternative syllables in the span (0 for exact pinyin).
    penalty: f32,
}

#[derive(Debug, Clone, Copy)]
struct BackNode {
    parent: u32,
    word: SpanWord,
    start: u16,
    end: u16,
    pron: SpanPron,
}

#[derive(Debug, Clone, Copy)]
struct Hypothesis {
    lm_score: f32,
    acoustic_score: f32,
    user_score: f32,
    has_oov: bool,
    h2: u32,
    tri_start: u32,
    tri_end: u32,
    bg_bow: f32,
    node_idx: u32,
}

impl Hypothesis {
    #[inline]
    fn total_score(&self) -> f32 {
        self.lm_score + self.acoustic_score + self.user_score
    }
}

#[derive(Debug, Clone, Copy)]
struct RawHyp {
    lm_score: f32,
    acoustic_score: f32,
    user_score: f32,
    has_oov: bool,
    h1: u32,
    h2: u32,
    parent_node: u32,
    word: SpanWord,
    span_start: u16,
    span_end: u16,
    pron: SpanPron,
    /// Position in the raw list, assigned by `prune_beam`: the final tie-break that lets unstable
    /// sorts reproduce the former stable-sort order exactly.
    seq: u32,
}

impl RawHyp {
    #[inline]
    fn total_score(&self) -> f32 {
        self.lm_score + self.acoustic_score + self.user_score
    }
}

fn materialize_chain(
    nodes: &[BackNode],
    mut cur: u32,
    tail_word: Option<SpanWord>,
    model: &Model,
    oov_pool: &[String],
    rev_buf: &mut Vec<SpanWord>,
    out: &mut String,
) {
    rev_buf.clear();
    if let Some(w) = tail_word {
        rev_buf.push(w);
    }
    while cur != u32::MAX {
        let node = nodes[cur as usize];
        rev_buf.push(node.word);
        cur = node.parent;
    }
    out.clear();
    for &w in rev_buf.iter().rev() {
        let s = match w {
            SpanWord::Model(id) => model.word_str(id),
            SpanWord::UserOov(idx) => oov_pool[idx].as_str(),
        };
        out.push_str(s);
    }
}

struct BeamScratch {
    kept_raw: Vec<RawHyp>,
    rev_buf: Vec<SpanWord>,
    text_slots: Vec<String>,
    cmp_buf: String,
}

impl BeamScratch {
    fn new(dag_len: usize, beam_width: usize, max_per_state: usize) -> Self {
        Self {
            kept_raw: Vec::with_capacity(beam_width * 4),
            rev_buf: Vec::with_capacity(dag_len + 2),
            text_slots: (0..max_per_state.saturating_sub(1).max(1))
                .map(|_| String::with_capacity(32))
                .collect(),
            cmp_buf: String::with_capacity(32),
        }
    }
}

struct ScoredCandidate {
    text: String,
    lm_score: f32,
    acoustic_score: f32,
    user_score: f32,
    has_oov: bool,
}

/// The pinyin DAG of `keys` plus the fuzzy-pinyin / typo-correction alternatives `cfg` enables.
/// Without them this is exactly `build_dag`.
fn build_decode_dag(keys: &str, cfg: &DecoderConfig) -> PinyinDag {
    let mut dag = build_dag(keys);
    add_alternatives(&mut dag, keys, cfg);
    dag
}

fn add_alternatives(dag: &mut PinyinDag, keys: &str, cfg: &DecoderConfig) {
    if dag.len == 0 {
        return;
    }
    if !cfg.fuzzy_rules.is_empty() {
        add_fuzzy_edges(dag, keys, cfg.fuzzy_rules, cfg.fuzzy_penalty);
    }
    if cfg.typo_correction_enabled && typo_correction_applicable(keys) {
        add_typo_edges(dag, keys, cfg.typo_penalty);
    }
}

/// Exact single-syllable lexicon entries for the alternatives spanning the whole input, with
/// their pronunciation and penalty. A syllable typed on its own gives no context to outweigh an
/// alternative, so its penalty is scaled by `WHOLE_SYLLABLE_ALT_SCALE`: the exact characters stay
/// first and the alternatives follow.
fn whole_input_alt_sources<'m>(
    model: &'m Model,
    dag: &PinyinDag,
) -> Vec<(&'m [LexEntry], SpanPron, f32)> {
    let mut out = Vec::new();
    for alt in dag.alts_from(0).iter().filter(|a| a.end == dag.len) {
        if let Some(key) = pack_exact(&[alt.syl]) {
            let mut syls = [0; 6];
            syls[0] = alt.syl;
            out.push((
                model.exact.lookup(key),
                SpanPron::Exact { len: 1, syls },
                single_char_alt_penalty(alt),
            ));
        }
    }
    out
}

fn effective_eos_weight(dag: &PinyinDag, has_context: bool, cfg: &DecoderConfig) -> f32 {
    if has_context || (cfg.short_nocontext_eos_weight - cfg.eos_weight).abs() < 1e-6 {
        return cfg.eos_weight;
    }
    let mut dist = vec![usize::MAX; dag.len + 1];
    dist[0] = 0;
    for i in 0..dag.len {
        let d = dist[i];
        if d == usize::MAX {
            continue;
        }
        let next_d = d + 1;
        for edge in &dag.edges_from[i] {
            if next_d < dist[edge.end] {
                dist[edge.end] = next_d;
            }
        }
    }
    if dist[dag.len] <= 3 {
        cfg.short_nocontext_eos_weight
    } else {
        cfg.eos_weight
    }
}

pub fn decode(
    model: &Model,
    keys: &str,
    context_text: &str,
    limit: usize,
    cfg: &DecoderConfig,
) -> Vec<String> {
    decode_with_user(model, None, None, keys, context_text, limit, cfg).candidates
}

pub fn decode_with_reranker(
    model: &Model,
    reranker: Option<&Reranker>,
    keys: &str,
    context_text: &str,
    limit: usize,
    cfg: &DecoderConfig,
) -> Vec<String> {
    decode_with_user(model, reranker, None, keys, context_text, limit, cfg).candidates
}

/// Lone characters never offered as a next word: particles, interjections and bound forms that
/// mean nothing on their own after a commit.
const PREDICT_SKIP_CHARS: &str = "的地得了着过吗呢吧啊呀啦嘛哦么呃嗯哈哎唉噢呗咯哟喽嘞哇嘿哼呵之其所";
/// Natural-log probability below which a continuation is not worth showing.
const PREDICT_MIN_LOGP: f32 = -8.5;
/// Show only continuations within this distance of the best one.
const PREDICT_MAX_SPREAD: f32 = 4.0;
/// Multi-character words are preferred over equally likely single characters.
const PREDICT_SINGLE_CHAR_COST: f32 = 0.7;

/// Next-word suggestions after a commit, before the user types anything (most likely first).
/// `context` is the text before the caret; `user` adds learned continuations when present.
/// Returns at most `limit` words, or nothing when there is no confident continuation.
///
/// Reads the trigram / bigram continuations of the last context words straight from the model
/// (Kneser-Ney back-off: `p(w | h1 h2)` from the trigram list, else back-off weight + bigram),
/// adds the user's learned bigram boost, and keeps Chinese words only: no punctuation, `<eos>`,
/// Latin or digits, no lone particles / interjections, no repeat of the last word. Nothing is
/// predicted at the start of a sentence or after punctuation.
pub fn predict_next_words(
    model: &Model,
    context: &str,
    user: Option<&UserMemory>,
    limit: usize,
) -> Vec<String> {
    if limit == 0 {
        return Vec::new();
    }
    let ctx = model.context_state(context);
    let (h1, h2) = (ctx.h1, ctx.h2);
    if !ctx.has_context || h2 == NONE_ID || h2 < crate::model::FIRST_REAL_WORD_ID {
        return Vec::new();
    }
    let user = user.filter(|u| !u.is_empty() && u.config().enabled);
    // Pre-select by probability alone (cheap), then filter the survivors by text.
    let want = (limit * 6).max(24);

    let mut scored: Vec<(f32, u32)> = Vec::with_capacity(want * 2);
    let (tri_start, tri_end, bg_bow) = model.trigram_meta(h1, h2);
    let tri_words = &model.trigram_w3[tri_start as usize..tri_end as usize];
    let tri_logps = &model.trigram_logp[tri_start as usize..tri_end as usize];
    top_by_score(
        tri_words.iter().copied().zip(tri_logps.iter().copied()),
        want,
        &mut scored,
    );
    if let (Some(&bg_start), Some(&bg_end)) = (
        model.bigram_offsets.get(h2 as usize),
        model.bigram_offsets.get(h2 as usize + 1),
    ) {
        let (bg_start, bg_end) = (bg_start as usize, bg_end as usize);
        let bg_words = &model.bigram_w2[bg_start..bg_end];
        let bg_logps = &model.bigram_logp[bg_start..bg_end];
        // Words with a trigram keep the trigram estimate; the rest back off.
        top_by_score(
            bg_words
                .iter()
                .copied()
                .zip(bg_logps.iter().map(|&lp| bg_bow + lp))
                .filter(|&(w, _)| tri_words.binary_search(&w).is_err()),
            want,
            &mut scored,
        );
    }

    let last_word = model.word_str(h2);
    let mut out: Vec<(f32, u32, &str)> = Vec::with_capacity(scored.len());
    for (logp, w) in scored {
        if w < crate::model::FIRST_REAL_WORD_ID || out.iter().any(|x| x.1 == w) {
            continue;
        }
        let word = model.word_str(w);
        let mut chars = word.chars();
        let Some(first) = chars.next() else {
            continue;
        };
        let single = chars.clone().next().is_none();
        let meaningless_char =
            single && (PREDICT_SKIP_CHARS.contains(first) || model.is_protected_function_word(w));
        if word == last_word || meaningless_char || !word.chars().all(crate::model::is_hanzi) {
            continue;
        }
        let boost = user.map_or(0.0, |u| u.active_bigram_boost(h2, word));
        let score = logp + boost - if single { PREDICT_SINGLE_CHAR_COST } else { 0.0 };
        out.push((score, w, word));
    }
    out.sort_by(|a, b| b.0.total_cmp(&a.0).then(a.1.cmp(&b.1)));
    let Some(&(best, _, _)) = out.first() else {
        return Vec::new();
    };
    if best < PREDICT_MIN_LOGP {
        return Vec::new();
    }
    out.into_iter()
        .take_while(|&(score, _, _)| score >= best - PREDICT_MAX_SPREAD)
        .take(limit)
        .map(|(_, _, word)| word.to_owned())
        .collect()
}

/// Appends the `keep` highest-scoring `(word, logp)` pairs of `items` to `out` as `(logp, word)`.
fn top_by_score(items: impl Iterator<Item = (u32, f32)>, keep: usize, out: &mut Vec<(f32, u32)>) {
    let base = out.len();
    for (w, logp) in items {
        if out.len() - base < keep {
            out.push((logp, w));
            if out.len() - base == keep {
                out[base..].sort_by(|a, b| b.0.total_cmp(&a.0));
            }
        } else if logp > out[out.len() - 1].0 {
            // Insert in order, dropping the current worst.
            let pos = base + out[base..].partition_point(|x| x.0 >= logp);
            out.pop();
            out.insert(pos, (logp, w));
        }
    }
}

pub fn decode_with_user(
    model: &Model,
    reranker: Option<&Reranker>,
    user: Option<&UserMemory>,
    keys: &str,
    context_text: &str,
    limit: usize,
    cfg: &DecoderConfig,
) -> DecodeOutcome {
    if limit == 0 || keys.is_empty() {
        return DecodeOutcome::default();
    }
    let active_user = user.filter(|u| !u.is_empty() && u.config().enabled);
    let dag = build_decode_dag(keys, cfg);
    if dag.len == 0 {
        return learned_english_plain_outcome(active_user, keys, limit).unwrap_or_default();
    }

    let ctx = model.context_state(context_text);
    let eff_eos = effective_eos_weight(&dag, ctx.has_context, cfg);

    // Fast path when the entire input is unambiguously one syllable or one single-letter abbrev.
    if let Some(mut outcome) =
        try_decode_single_unit(model, reranker, &dag, &ctx, context_text, eff_eos, limit, cfg)
    {
        inject_learned_english_plain(active_user, keys, limit, &mut outcome.candidates);
        return outcome;
    }

    let (spans_to, oov_pool) = collect_spans(model, &dag, active_user, cfg);
    if let Some(full_syl) = dag.edges_from[0].iter().find_map(|e| {
        if e.end == dag.len {
            if let DagEdgeKind::Exact(syl) = e.kind {
                return Some(syl);
            }
        }
        None
    }) {
        let mut outcome = decode_full_single_syllable_with_lex_words(
            model,
            reranker,
            &dag,
            &ctx,
            context_text,
            eff_eos,
            full_syl,
            &spans_to[dag.len],
            &oov_pool,
            active_user,
            limit,
            cfg,
        );
        apply_staged_oov_for_dag(&dag, active_user, limit, &mut outcome);
        inject_learned_english_plain(active_user, keys, limit, &mut outcome.candidates);
        return outcome;
    }

    let beam_res = run_beam_search(model, &dag, &ctx, active_user, &spans_to, &oov_pool, cfg);
    let finals = &beam_res.beams[dag.len];
    if finals.is_empty() {
        return learned_english_plain_outcome(active_user, keys, limit).unwrap_or_default();
    }
    let mut rev_buf = Vec::with_capacity(dag.len + 2);
    let scored = score_beam_candidates(
        model,
        &beam_res.nodes,
        &oov_pool,
        finals,
        eff_eos,
        &mut rev_buf,
    );
    let eff_neural_eos = if dag.exact_only {
        cfg.neural_eos_weight
    } else {
        cfg.neural_eos_weight * MULTI_ABBREV_NEURAL_EOS_SCALE
    };
    let mut outcome = finalize_candidates(reranker, context_text, scored, limit, eff_neural_eos, cfg);
    apply_staged_oov_for_dag(&dag, active_user, limit, &mut outcome);
    inject_learned_english_plain(active_user, keys, limit, &mut outcome.candidates);
    outcome
}

pub fn decode_rich_with_user(
    model: &Model,
    reranker: Option<&Reranker>,
    user: Option<&UserMemory>,
    keys: &str,
    context_text: &str,
    limit: usize,
    cfg: &DecoderConfig,
) -> RichDecodeOutcome {
    if limit == 0 || keys.is_empty() {
        return RichDecodeOutcome::default();
    }
    let active_user = user.filter(|u| !u.is_empty() && u.config().enabled);
    let dag = build_decode_dag(keys, cfg);
    if dag.len == 0 {
        return learned_english_rich_outcome(active_user, keys, limit).unwrap_or_default();
    }

    let ctx = model.context_state(context_text);
    let eff_eos = effective_eos_weight(&dag, ctx.has_context, cfg);

    // 1. Unambiguous single syllable or single-letter abbrev.
    if let Some(outcome) =
        try_decode_single_unit(model, reranker, &dag, &ctx, context_text, eff_eos, limit, cfg)
    {
        let mut full_candidates = outcome.candidates.clone();
        let mut items: Vec<CandidateItem> = outcome
            .candidates
            .into_iter()
            .map(|text| CandidateItem {
                text,
                consumed_len: keys.len(),
                kind: CandidateKind::Full,
            })
            .collect();
        let mut first_char_offset = Some(0);
        inject_learned_english_rich(
            active_user,
            keys,
            limit,
            &mut items,
            &mut full_candidates,
            &mut first_char_offset,
        );
        return RichDecodeOutcome {
            items,
            full_candidates,
            base_top1: outcome.base_top1,
            segmented_preedit: keys.to_owned(),
            first_char_offset,
            first_syllable_len: keys.len(),
        };
    }

    let (spans_to, oov_pool) = collect_spans(model, &dag, active_user, cfg);

    // 2. Single syllable that also allows secondary segmentation (e.g. jia, chuang, xiang, xian):
    // return ALL exact single-char readings + genuine multi-char lexicon/OOV words without 24-char truncation
    // or synthetic two-char joins (such as 急啊 / 除昂 / 西昂).
    if let Some(full_syl) = dag.edges_from[0].iter().find_map(|e| {
        if e.end == dag.len {
            if let DagEdgeKind::Exact(syl) = e.kind {
                return Some(syl);
            }
        }
        None
    }) {
        let mut outcome = decode_full_single_syllable_with_lex_words(
            model,
            reranker,
            &dag,
            &ctx,
            context_text,
            eff_eos,
            full_syl,
            &spans_to[dag.len],
            &oov_pool,
            active_user,
            limit,
            cfg,
        );
        apply_staged_oov_for_dag(&dag, active_user, limit, &mut outcome);
        let mut full_candidates = outcome.candidates.clone();
        let mut items: Vec<CandidateItem> = outcome
            .candidates
            .into_iter()
            .map(|text| CandidateItem {
                text,
                consumed_len: keys.len(),
                kind: CandidateKind::Full,
            })
            .collect();
        let mut first_char_offset = Some(0);
        inject_learned_english_rich(
            active_user,
            keys,
            limit,
            &mut items,
            &mut full_candidates,
            &mut first_char_offset,
        );
        return RichDecodeOutcome {
            items,
            full_candidates,
            base_top1: outcome.base_top1,
            segmented_preedit: keys.to_owned(),
            first_char_offset,
            first_syllable_len: keys.len(),
        };
    }

    // 3. Multi-syllable input: run Beam Search once and assemble 3-tier cascade.
    let mut dag = dag;
    let mut spans_to = spans_to;
    let mut oov_pool = oov_pool;
    let mut beam_res = run_beam_search(model, &dag, &ctx, active_user, &spans_to, &oov_pool, cfg);
    let mut rev_buf = Vec::with_capacity(dag.len + 2);

    // Rescue false exact splits caused by unjoined zero-initial syllables (e.g. `yuang` -> `yu+ang`
    // instead of `yuan+g`, or `yuangcheng` -> `yu+ang+cheng` instead of `yuan+g+cheng`).
    let mut exact_fallback_top1: Option<String> = None;
    if dag.exact_only
        && !beam_res.beams[dag.len].is_empty()
        && has_unjoined_zero_initial_syllable(&dag, &beam_res)
    {
        let mut alt_dag = build_dag_with_abbrev(keys);
        add_alternatives(&mut alt_dag, keys, cfg);
        let (alt_spans_to, alt_oov_pool) = collect_spans(model, &alt_dag, active_user, cfg);
        let alt_beam_res = run_beam_search(
            model,
            &alt_dag,
            &ctx,
            active_user,
            &alt_spans_to,
            &alt_oov_pool,
            cfg,
        );
        if !alt_beam_res.beams[alt_dag.len].is_empty()
            && best_path_has_multi_char_word(model, &alt_beam_res, alt_dag.len)
        {
            if let Some(best_exact) = beam_res.beams[dag.len]
                .iter()
                .max_by(|a, b| a.total_score().total_cmp(&b.total_score()))
            {
                let mut text = String::new();
                materialize_chain(
                    &beam_res.nodes,
                    best_exact.node_idx,
                    None,
                    model,
                    &oov_pool,
                    &mut rev_buf,
                    &mut text,
                );
                if !text.is_empty() {
                    exact_fallback_top1 = Some(text);
                }
            }
            dag = alt_dag;
            spans_to = alt_spans_to;
            oov_pool = alt_oov_pool;
            beam_res = alt_beam_res;
        }
    }

    let finals = &beam_res.beams[dag.len];
    if finals.is_empty() || is_likely_non_pinyin(model, &dag, &beam_res, &oov_pool, keys) {
        if let Some(eng_out) = learned_english_rich_outcome(active_user, keys, limit) {
            return eng_out;
        }
        return RichDecodeOutcome {
            items: Vec::new(),
            full_candidates: Vec::new(),
            base_top1: None,
            segmented_preedit: keys.to_owned(),
            first_char_offset: None,
            first_syllable_len: 0,
        };
    }

    let syl_bounds = extract_best_syllable_bounds(model, &dag, &beam_res);
    let seg_ends: Vec<usize> = syl_bounds.iter().map(|&(_, e)| e).collect();
    let segmented_preedit = format_segmented_preedit(keys, &dag, &seg_ends);
    let primary_first_end = syl_bounds
        .first()
        .map(|&(_, e)| e)
        .or_else(|| {
            dag.edges_from[0]
                .iter()
                .filter(|e| matches!(e.kind, DagEdgeKind::Exact(_)) || !dag.exact_only)
                .map(|e| e.end)
                .max()
        })
        .unwrap_or(1)
        .min(dag.len);
    let first_syllable_len = dag.raw_consumed_len(primary_first_end);

    let mut items: Vec<CandidateItem> = Vec::with_capacity(limit.min(64));
    let mut seen_items: HashSet<(String, usize)> = HashSet::new();

    // Tier 1: concise full-span candidates (keep up to 3 so multi-word #3 e.g. `原工程` surfaces on page 1),
    // while preserving up to `limit` full-span candidates for legacy pre-segment-locking clients.
    let mut base_top1 = None;
    let mut full_candidates: Vec<String> = Vec::new();
    let mut seen_full: HashSet<String> = HashSet::new();
    if !finals.is_empty() {
        let scored = score_beam_candidates(
            model,
            &beam_res.nodes,
            &oov_pool,
            finals,
            eff_eos,
            &mut rev_buf,
        );
        let full_want = limit.min(10).max(3);
        let eff_neural_eos = if dag.exact_only {
            cfg.neural_eos_weight
        } else {
            cfg.neural_eos_weight * MULTI_ABBREV_NEURAL_EOS_SCALE
        };
        let mut full_outcome = finalize_candidates(
            reranker,
            context_text,
            scored,
            full_want,
            eff_neural_eos,
            cfg,
        );
        let _had_staged = apply_staged_oov_for_dag(&dag, active_user, full_want, &mut full_outcome);
        base_top1 = full_outcome.base_top1;

        const MAX_FULL: usize = 3;
        for text in full_outcome.candidates {
            if full_candidates.len() < limit && seen_full.insert(text.clone()) {
                full_candidates.push(text.clone());
            }
            if items.len() < MAX_FULL
                && items.len() < limit
                && seen_items.insert((text.clone(), keys.len()))
            {
                items.push(CandidateItem {
                    text,
                    consumed_len: keys.len(),
                    kind: CandidateKind::Full,
                });
            }
        }
        if full_candidates.len() < limit || (items.len() < MAX_FULL && items.len() < limit) {
            if let Some(exact_top) = exact_fallback_top1 {
                if full_candidates.len() < limit && seen_full.insert(exact_top.clone()) {
                    full_candidates.push(exact_top.clone());
                }
                if items.len() < MAX_FULL
                    && items.len() < limit
                    && seen_items.insert((exact_top.clone(), keys.len()))
                {
                    items.push(CandidateItem {
                        text: exact_top,
                        consumed_len: keys.len(),
                        kind: CandidateKind::Full,
                    });
                }
            }
        }
    }

    // Tier 2: prefix words ordered longest-to-shortest. A prefix word is scored like a word that
    // reads the whole input, less what the keys it leaves cost (`rest_reading_costs`).
    const MAX_PREFIX_WORDS_TOTAL: usize = 8;
    let rest_costs = rest_reading_costs(&dag, cfg);
    let mut prefix_words: Vec<(f32, CandidateItem)> = Vec::new();
    let mut prefix_ends: Vec<(usize, usize)> = Vec::new();
    for (idx, &(_, end)) in syl_bounds.iter().enumerate() {
        let syl_count = idx + 1;
        if syl_count >= 2 && end > primary_first_end && end < dag.len {
            prefix_ends.push((end, syl_count));
        }
    }
    prefix_ends.sort_by(|a, b| b.0.cmp(&a.0));
    prefix_ends.dedup_by_key(|x| x.0);

    for (end, syl_count) in prefix_ends {
        if items.len() + prefix_words.len() >= limit
            || prefix_words.len() >= MAX_PREFIX_WORDS_TOTAL
        {
            break;
        }
        let consumed = dag.raw_consumed_len(end);
        if consumed == 0 || consumed >= keys.len() {
            continue;
        }
        let per_len_cap = if syl_count == 2 { 5 } else { 3 };
        let mut added_for_len = 0usize;

        let mut direct_scored: Vec<(f32, String)> = spans_to[end]
            .iter()
            .filter(|sp| sp.abbrev_count == 0)
            .filter_map(|sp| {
                let score = direct_span_score(model, &ctx, active_user, cfg, sp, &oov_pool)?;
                Some((score, span_word_text(model, &oov_pool, sp.word).to_owned()))
            })
            .collect();
        direct_scored.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
        for (score, text) in direct_scored {
            if items.len() + prefix_words.len() >= limit
                || prefix_words.len() >= MAX_PREFIX_WORDS_TOTAL
                || added_for_len >= per_len_cap
            {
                break;
            }
            if seen_items.insert((text.clone(), consumed)) {
                prefix_words.push((
                    score - rest_costs[end],
                    CandidateItem {
                        text,
                        consumed_len: consumed,
                        kind: CandidateKind::PrefixWord,
                    },
                ));
                added_for_len += 1;
            }
        }

        let crosses_explicit = (1..end).any(|p| {
            dag.explicit_boundary_before
                .get(p)
                .copied()
                .unwrap_or(false)
        });
        if added_for_len == 0
            && syl_count == 2
            && !crosses_explicit
            && !beam_res.beams[end].is_empty()
        {
            let mut beam_cands: Vec<(f32, String)> = beam_res.beams[end]
                .iter()
                .map(|hyp| {
                    let mut text = String::new();
                    materialize_chain(
                        &beam_res.nodes,
                        hyp.node_idx,
                        None,
                        model,
                        &oov_pool,
                        &mut rev_buf,
                        &mut text,
                    );
                    (hyp.total_score(), text)
                })
                .collect();
            beam_cands.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
            for (score, text) in beam_cands {
                if items.len() + prefix_words.len() >= limit
                    || prefix_words.len() >= MAX_PREFIX_WORDS_TOTAL
                    || added_for_len >= 2
                {
                    break;
                }
                if seen_items.insert((text.clone(), consumed)) {
                    prefix_words.push((
                        score - rest_costs[end],
                        CandidateItem {
                            text,
                            consumed_len: consumed,
                            kind: CandidateKind::PrefixWord,
                        },
                    ));
                    added_for_len += 1;
                }
            }
        }
    }

    // Tier 1b: the words that read as the whole input. Which three lead Tier 1 depends on the
    // text before the caret, so the others are listed too: the homophones of spelled pinyin
    // (`shishi` -> 实时, 时事) and the words an abbreviation stands for (`zc` -> 正常, 主持).
    // The best of them share the `MAX_HEAD_ITEMS` candidates ahead of the single characters with
    // Tier 1 and the prefix words, each list in its own order and the better score first, so that
    // a common prefix word (`bzd` -> 不知) is not buried under rare whole-input words. The rest
    // follow the single characters.
    let mut whole_words =
        whole_input_words(model, &dag, &ctx, active_user, cfg, &spans_to[dag.len], &oov_pool)
            .into_iter()
            .map(|(score, _, word)| (score, span_word_text(model, &oov_pool, word).to_owned()));
    let mut whole_left = MAX_HEAD_ITEMS
        .min(limit)
        .saturating_sub(items.len() + prefix_words.len());
    let mut prefix_words = prefix_words.into_iter().peekable();
    let mut next_whole: Option<(f32, String)> = None;
    while items.len() < limit {
        if next_whole.is_none() && whole_left > 0 {
            next_whole = whole_words
                .by_ref()
                .find(|(_, text)| !seen_items.contains(&(text.clone(), keys.len())));
            if next_whole.is_none() {
                whole_left = 0;
            }
        }
        let prefix_first = match (prefix_words.peek(), &next_whole) {
            (Some((prefix_score, _)), Some((whole_score, _))) => prefix_score >= whole_score,
            (Some(_), None) => true,
            (None, Some(_)) => false,
            (None, None) => break,
        };
        if prefix_first {
            items.extend(prefix_words.next().map(|(_, item)| item));
        } else if let Some((_, text)) = next_whole.take() {
            whole_left -= 1;
            push_whole_word(
                text,
                keys.len(),
                limit,
                &mut items,
                &mut seen_items,
                &mut full_candidates,
                &mut seen_full,
            );
        }
    }

    // Tier 3: full first-syllable single-character candidates (no 24-char truncation).
    let char_offset = items.len();
    let mut char_groups: Vec<(usize, Vec<ScoredCandidate>)> = Vec::new();
    let mut primary_cands: Vec<ScoredCandidate> = Vec::new();
    for edge in &dag.edges_from[0] {
        if edge.end == primary_first_end {
            collect_single_char_entries_for_edge(
                model,
                &ctx,
                edge.kind,
                cfg,
                None,
                &mut primary_cands,
            );
        }
    }
    for alt in dag.alts_from(0) {
        if alt.end == primary_first_end {
            collect_single_char_entries_for_edge(
                model,
                &ctx,
                DagEdgeKind::Exact(alt.syl),
                cfg,
                Some(single_char_alt_penalty(alt)),
                &mut primary_cands,
            );
        }
    }
    if !primary_cands.is_empty() {
        char_groups.push((first_syllable_len, primary_cands));
    }

    // Ambiguous alternative first syllables (e.g. `xi` when primary is `xian` in `xianren`).
    let mut alt_edges: Vec<(usize, DagEdgeKind)> = dag.edges_from[0]
        .iter()
        .filter(|e| {
            e.end != primary_first_end
                && e.end < dag.len
                && matches!(e.kind, DagEdgeKind::Exact(_))
                && !dag.edges_from[e.end].is_empty()
        })
        .map(|e| (e.end, e.kind))
        .collect();
    alt_edges.sort_by(|a, b| b.0.cmp(&a.0));
    for (alt_end, alt_kind) in alt_edges {
        let mut alt_cands = Vec::new();
        collect_single_char_entries_for_edge(model, &ctx, alt_kind, cfg, None, &mut alt_cands);
        if !alt_cands.is_empty() {
            char_groups.push((dag.raw_consumed_len(alt_end), alt_cands));
        }
    }

    for (consumed, mut group) in char_groups {
        if items.len() >= limit {
            break;
        }
        group.sort_by(|a, b| {
            (b.lm_score + b.acoustic_score + b.user_score)
                .total_cmp(&(a.lm_score + a.acoustic_score + a.user_score))
        });
        let mut seen_in_group = HashSet::new();
        for cand in group {
            if items.len() >= limit {
                break;
            }
            if !seen_in_group.insert(cand.text.clone()) {
                continue;
            }
            if seen_items.insert((cand.text.clone(), consumed)) {
                items.push(CandidateItem {
                    text: cand.text,
                    consumed_len: consumed,
                    kind: CandidateKind::PrefixChar,
                });
            }
        }
    }

    let mut first_char_offset = if char_offset < items.len() {
        Some(char_offset)
    } else {
        None
    };

    // The whole-input words beyond the head of Tier 1b, within reach by paging.
    for (_, text) in next_whole.into_iter().chain(whole_words) {
        if items.len() >= limit {
            break;
        }
        push_whole_word(
            text,
            keys.len(),
            limit,
            &mut items,
            &mut seen_items,
            &mut full_candidates,
            &mut seen_full,
        );
    }

    inject_learned_english_rich(
        active_user,
        keys,
        limit,
        &mut items,
        &mut full_candidates,
        &mut first_char_offset,
    );

    RichDecodeOutcome {
        items,
        full_candidates,
        base_top1,
        segmented_preedit,
        first_char_offset,
        first_syllable_len,
    }
}

/// The score in the current context of the multi-character word of `sp`, a span that starts the
/// input (`None` for any other span).
fn direct_span_score(
    model: &Model,
    ctx: &ContextState,
    user: Option<&UserMemory>,
    cfg: &DecoderConfig,
    sp: &SpanEdge,
    oov_pool: &[String],
) -> Option<f32> {
    if sp.start != 0 {
        return None;
    }
    let abbrev_penalty = sp.abbrev_count as f32 * cfg.abbrev_penalty;
    Some(match sp.word {
        SpanWord::Model(wid) => {
            let w = model.word_str(wid);
            if w.chars().count() < 2 {
                return None;
            }
            let lm = model.trigram_logp(ctx.h1, ctx.h2, wid);
            let bg_boost = user.map_or(0.0, |u| u.active_bigram_boost(ctx.h2, w));
            lm + cfg.reading_weight * sp.reading_logp + sp.domain_boost + sp.user_boost + bg_boost
                - sp.penalty
                - abbrev_penalty
        }
        SpanWord::UserOov(idx) => {
            let w = &oov_pool[idx];
            let lm = model.oov_transition_logp(ctx.h2);
            let bg_boost = user.map_or(0.0, |u| u.active_bigram_boost(ctx.h2, w));
            lm + sp.user_boost + bg_boost - sp.penalty - abbrev_penalty
        }
    })
}

fn span_word_text<'a>(model: &'a Model, oov_pool: &'a [String], word: SpanWord) -> &'a str {
    match word {
        SpanWord::Model(wid) => model.word_str(wid),
        SpanWord::UserOov(idx) => &oov_pool[idx],
    }
}

/// Candidates of the rich decoder ahead of its single characters: Tier 1, the prefix words and
/// the best whole-input words.
const MAX_HEAD_ITEMS: usize = 20;

/// What a prefix word pays, next to a word that reads the whole input, for each unit (syllable
/// or initial) of the keys it leaves: the rest takes another pick. About the language-model score
/// of a common next word, so a frequent prefix word outranks a rare whole-input word, not a
/// frequent one.
const PREFIX_REST_UNIT_COST: f32 = 3.0;

/// For each position, what the keys after it cost a candidate that stops there: for every unit
/// of their cheapest reading `PREFIX_REST_UNIT_COST`, plus the abbreviation penalty a word that
/// reads the whole input pays for the same unit.
fn rest_reading_costs(dag: &PinyinDag, cfg: &DecoderConfig) -> Vec<f32> {
    let mut costs = vec![f32::INFINITY; dag.len + 1];
    costs[dag.len] = 0.0;
    for pos in (0..dag.len).rev() {
        for edge in &dag.edges_from[pos] {
            let abbrev_penalty = match edge.kind {
                DagEdgeKind::Exact(_) => 0.0,
                DagEdgeKind::Abbrev(_) | DagEdgeKind::Abbrev2(_) => cfg.abbrev_penalty,
            };
            let cost = PREFIX_REST_UNIT_COST + abbrev_penalty + costs[edge.end];
            costs[pos] = costs[pos].min(cost);
        }
    }
    costs
}

/// Every lexicon word and learned user word that reads as the whole input, as (score in the
/// current context, lexicon frequency, word), best first by score, then by frequency. A word with
/// several readings appears once for each; the first is its best.
fn whole_input_words(
    model: &Model,
    dag: &PinyinDag,
    ctx: &ContextState,
    user: Option<&UserMemory>,
    cfg: &DecoderConfig,
    spans: &[SpanEdge],
    oov_pool: &[String],
) -> Vec<(f32, f32, SpanWord)> {
    let lexicon_freq = |entry: LexEntry| {
        model.unigram_logp.get(entry.word_id as usize).copied().unwrap_or(-20.0) + entry.reading_logp
    };
    let mut words: Vec<(f32, f32, SpanWord)> = Vec::new();
    // The spans of the beam search carry the learned words, the user and domain boosts and the
    // fuzzy / typo readings, but only `max_span_word` lexicon words for each reading.
    for sp in spans {
        let Some(score) = direct_span_score(model, ctx, user, cfg, sp, oov_pool) else {
            continue;
        };
        let freq = match sp.word {
            SpanWord::Model(word_id) => lexicon_freq(LexEntry {
                word_id,
                reading_logp: sp.reading_logp,
            }),
            SpanWord::UserOov(_) => model.user_oov_unigram_logp(),
        };
        words.push((score, freq, sp.word));
    }
    // The lexicon has the rest: all the words of every way to read the typed keys.
    for_each_whole_reading(dag, &mut |units| {
        let abbrev_units = units.iter().filter(|u| !matches!(u, DagEdgeKind::Exact(_))).count();
        let mut add = |entry: LexEntry| {
            let word = model.word_str(entry.word_id);
            let score = model.trigram_logp(ctx.h1, ctx.h2, entry.word_id)
                + cfg.reading_weight * entry.reading_logp
                + user.map_or(0.0, |u| u.active_bigram_boost(ctx.h2, word))
                - abbrev_units as f32 * cfg.abbrev_penalty;
            words.push((score, lexicon_freq(entry), SpanWord::Model(entry.word_id)));
        };
        if abbrev_units > 0 {
            model.for_each_mixed(units, |entry| {
                add(entry);
                true
            });
            return;
        }
        let mut syls = [0; 6];
        for (slot, unit) in syls.iter_mut().zip(units) {
            if let DagEdgeKind::Exact(syl) = *unit {
                *slot = syl;
            }
        }
        if let Some(key) = pack_exact(&syls[..units.len()]) {
            model.exact.lookup(key).iter().copied().for_each(&mut add);
        }
    });
    let word_order = |word: SpanWord| match word {
        SpanWord::Model(word_id) => (0, word_id as usize),
        SpanWord::UserOov(idx) => (1, idx),
    };
    words.sort_by(|a, b| {
        b.0.total_cmp(&a.0)
            .then_with(|| b.1.total_cmp(&a.1))
            .then_with(|| word_order(a.2).cmp(&word_order(b.2)))
    });
    words
}

/// Calls `visit` with every way to read the whole input as one word: 2..=6 units along the typed
/// (not fuzzy / typo) edges of `dag`. As in `collect_spans`, a reading with an abbreviated unit
/// does not cross an explicit separator; it has at most the four units `Model::for_each_mixed`
/// indexes.
fn for_each_whole_reading(dag: &PinyinDag, visit: &mut dyn FnMut(&[DagEdgeKind])) {
    const MAX_UNITS: usize = 6;
    const MAX_ABBREV_UNITS: usize = 4;
    /// Keys of the longest syllable (`zhuang`).
    const MAX_UNIT_KEYS: usize = 6;

    fn walk(
        dag: &PinyinDag,
        pos: usize,
        len: usize,
        units: &mut [DagEdgeKind; MAX_UNITS],
        abbreviated: bool,
        crossed_explicit_sep: bool,
        visit: &mut dyn FnMut(&[DagEdgeKind]),
    ) {
        let crossed = crossed_explicit_sep
            || (len >= 1 && dag.explicit_boundary_before.get(pos).copied().unwrap_or(false));
        for edge in &dag.edges_from[pos] {
            let abbreviated = abbreviated || !matches!(edge.kind, DagEdgeKind::Exact(_));
            let next_len = len + 1;
            if abbreviated && (crossed || next_len > MAX_ABBREV_UNITS) {
                continue;
            }
            units[len] = edge.kind;
            if edge.end == dag.len {
                if next_len >= 2 {
                    visit(&units[..next_len]);
                }
            } else if next_len < MAX_UNITS
                && dag.len - edge.end <= (MAX_UNITS - next_len) * MAX_UNIT_KEYS
            {
                walk(dag, edge.end, next_len, units, abbreviated, crossed, visit);
            }
        }
    }

    if dag.len > 0 {
        walk(dag, 0, 0, &mut [DagEdgeKind::Abbrev(0); MAX_UNITS], false, false, visit);
    }
}

/// Appends `text` as a candidate for the whole input unless it is listed already.
fn push_whole_word(
    text: String,
    keys_len: usize,
    limit: usize,
    items: &mut Vec<CandidateItem>,
    seen_items: &mut HashSet<(String, usize)>,
    full_candidates: &mut Vec<String>,
    seen_full: &mut HashSet<String>,
) {
    if !seen_items.insert((text.clone(), keys_len)) {
        return;
    }
    if full_candidates.len() < limit && seen_full.insert(text.clone()) {
        full_candidates.push(text.clone());
    }
    items.push(CandidateItem {
        text,
        consumed_len: keys_len,
        kind: CandidateKind::Full,
    });
}

fn learned_english_plain_outcome(
    active_user: Option<&UserMemory>,
    keys: &str,
    limit: usize,
) -> Option<DecodeOutcome> {
    if limit == 0 || keys.len() < 2 || keys.contains('\'') {
        return None;
    }
    let user_mem = active_user?;
    let mut learned = user_mem.suggest_english_words(keys, limit.min(8));
    if learned.is_empty() {
        return None;
    }
    if !learned.iter().any(|w| w == keys) && learned.len() < limit {
        learned.push(keys.to_owned());
    }
    learned.truncate(limit);
    Some(DecodeOutcome {
        candidates: learned,
        base_top1: None,
    })
}

fn learned_english_rich_outcome(
    active_user: Option<&UserMemory>,
    keys: &str,
    limit: usize,
) -> Option<RichDecodeOutcome> {
    let plain = learned_english_plain_outcome(active_user, keys, limit)?;
    let full_candidates = plain.candidates.clone();
    let items = plain
        .candidates
        .into_iter()
        .map(|text| CandidateItem {
            text,
            consumed_len: keys.len(),
            kind: CandidateKind::Full,
        })
        .collect();
    Some(RichDecodeOutcome {
        items,
        full_candidates,
        base_top1: None,
        segmented_preedit: keys.to_owned(),
        first_char_offset: None,
        first_syllable_len: 0,
    })
}

fn inject_learned_english_plain(
    active_user: Option<&UserMemory>,
    keys: &str,
    limit: usize,
    candidates: &mut Vec<String>,
) {
    if limit < 2 || keys.len() < 3 || keys.contains('\'') || candidates.is_empty() {
        return;
    }
    let Some(user_mem) = active_user else {
        return;
    };
    let learned = user_mem.suggest_english_words(keys, 2);
    if learned.is_empty() {
        return;
    }
    let mut insert_at = candidates.len().min(2);
    for w in learned {
        if candidates.iter().any(|c| c == &w) {
            continue;
        }
        candidates.insert(insert_at, w);
        insert_at += 1;
    }
    candidates.truncate(limit);
}

fn inject_learned_english_rich(
    active_user: Option<&UserMemory>,
    keys: &str,
    limit: usize,
    items: &mut Vec<CandidateItem>,
    full_candidates: &mut Vec<String>,
    first_char_offset: &mut Option<usize>,
) {
    if limit < 2 || keys.len() < 3 || keys.contains('\'') || items.is_empty() {
        return;
    }
    let Some(user_mem) = active_user else {
        return;
    };
    let learned = user_mem.suggest_english_words(keys, 2);
    if learned.is_empty() {
        return;
    }

    let full_count = items
        .iter()
        .take_while(|it| it.kind == CandidateKind::Full)
        .count();
    let mut item_insert_at = full_count.min(2);
    let mut full_insert_at = full_candidates.len().min(2);
    let mut inserted_items = 0usize;

    for w in learned {
        if !items.iter().any(|it| it.text == w) && items.len() < limit {
            items.insert(
                item_insert_at,
                CandidateItem {
                    text: w.clone(),
                    consumed_len: keys.len(),
                    kind: CandidateKind::Full,
                },
            );
            item_insert_at += 1;
            inserted_items += 1;
        }
        if !full_candidates.iter().any(|c| c == &w) && full_candidates.len() < limit {
            full_candidates.insert(full_insert_at, w);
            full_insert_at += 1;
        }
    }

    if inserted_items > 0 {
        let base_insert_pos = item_insert_at - inserted_items;
        if let Some(off) = first_char_offset.as_mut() {
            if base_insert_pos <= *off {
                *off += inserted_items;
            }
        }
    }
}

fn has_unjoined_zero_initial_syllable(dag: &PinyinDag, beam_res: &BeamSearchResult) -> bool {
    let Some(best_hyp) = beam_res.beams[dag.len]
        .iter()
        .max_by(|a, b| a.total_score().total_cmp(&b.total_score()))
    else {
        return false;
    };
    let mut cur = best_hyp.node_idx;
    while cur != u32::MAX {
        let node = &beam_res.nodes[cur as usize];
        if node.start > 0
            && !dag
                .explicit_boundary_before
                .get(node.start as usize)
                .copied()
                .unwrap_or(false)
        {
            if let SpanPron::Exact { len: 1, syls } = node.pron {
                if let Some(&first_b) = syllable_str(syls[0]).as_bytes().first() {
                    if matches!(first_b, b'a' | b'e' | b'o') {
                        return true;
                    }
                }
            }
        }
        cur = node.parent;
    }
    false
}

fn best_path_has_multi_char_word(
    model: &Model,
    beam_res: &BeamSearchResult,
    dag_len: usize,
) -> bool {
    let Some(best_hyp) = beam_res.beams[dag_len]
        .iter()
        .max_by(|a, b| a.total_score().total_cmp(&b.total_score()))
    else {
        return false;
    };
    let mut cur = best_hyp.node_idx;
    while cur != u32::MAX {
        let node = &beam_res.nodes[cur as usize];
        match node.word {
            SpanWord::Model(wid) => {
                if model.word_str(wid).chars().count() >= 2 {
                    return true;
                }
            }
            SpanWord::UserOov(_) => return true,
        }
        cur = node.parent;
    }
    false
}

/// Detects non-exact sequences that only parse via implausible abbrev + bare-vowel chains or
/// fragmented low-LM-score spans (such as English words `liltoon`, `nilotoon`, `python`), while
/// strictly preserving exact pinyin, apostrophe-separated input, and valid Chinese abbreviations.
fn is_likely_non_pinyin(
    model: &Model,
    dag: &PinyinDag,
    beam_res: &BeamSearchResult,
    oov_pool: &[String],
    keys: &str,
) -> bool {
    if dag.exact_only || dag.len <= 3 || keys.contains('\'') {
        return false;
    }
    let Some(best_hyp) = beam_res.beams[dag.len]
        .iter()
        .max_by(|a, b| a.total_score().total_cmp(&b.total_score()))
    else {
        return true;
    };

    let mut chain: Vec<&BackNode> = Vec::new();
    let mut cur = best_hyp.node_idx;
    while cur != u32::MAX {
        let node = &beam_res.nodes[cur as usize];
        chain.push(node);
        cur = node.parent;
    }
    chain.reverse();

    let mut total_chars = 0usize;
    let mut abbrev_span_count = 0usize;
    let mut weak_1char_count = 0usize;
    let mut units: Vec<DagEdgeKind> = Vec::with_capacity(dag.len);

    for node in chain {
        let span_chars = match node.word {
            SpanWord::Model(wid) => model.word_str(wid).chars().count(),
            SpanWord::UserOov(idx) => oov_pool[idx].chars().count(),
        };
        total_chars += span_chars;
        if !matches!(node.pron, SpanPron::Exact { .. }) {
            abbrev_span_count += 1;
        }
        if span_chars == 1 {
            let is_weak = match node.pron {
                SpanPron::AbbrevInit { len: 1, .. } => true,
                SpanPron::Exact { len: 1, syls } => {
                    matches!(syllable_str(syls[0]), "a" | "e" | "o" | "lo")
                }
                _ => false,
            };
            if is_weak {
                weak_1char_count += 1;
            }
        }
        match node.pron {
            SpanPron::Exact { len, syls } => {
                for &syl in &syls[..len as usize] {
                    units.push(DagEdgeKind::Exact(syl));
                }
            }
            SpanPron::AbbrevTail {
                prefix_len,
                prefix,
                last_letter,
            } => {
                for &syl in &prefix[..prefix_len as usize] {
                    units.push(DagEdgeKind::Exact(syl));
                }
                units.push(DagEdgeKind::Abbrev(last_letter));
            }
            SpanPron::AbbrevInit { len, letters } => {
                for &lt in &letters[..len as usize] {
                    units.push(DagEdgeKind::Abbrev(lt));
                }
            }
            SpanPron::Mixed { len, units: u } => {
                units.extend_from_slice(&u[..len as usize]);
            }
        }
    }

    let is_bare_o = |u: DagEdgeKind| match u {
        DagEdgeKind::Exact(s) => syllable_str(s) == "o",
        DagEdgeKind::Abbrev(lt) => lt + b'a' == b'o',
        DagEdgeKind::Abbrev2(_) => false,
    };
    let is_bare_vowel = |u: DagEdgeKind| {
        is_bare_o(u)
            || matches!(u, DagEdgeKind::Exact(s) if matches!(syllable_str(s), "a" | "e"))
    };
    let is_exact_normal = |u: DagEdgeKind| {
        matches!(u, DagEdgeKind::Exact(s) if {
            let ss = syllable_str(s);
            ss.len() >= 2 && ss != "lo"
        })
    };

    let mut abbrev_units = 0usize;
    let mut exact_normal_units = 0usize;
    let mut bare_vowel_units = 0usize;
    let mut bare_o_units = 0usize;
    let mut has_rare_lo = false;
    let mut has_digraph_abbrev = false;
    let mut abbrev_runs = 0usize;
    let mut in_abbrev_run = false;
    for &u in &units {
        if !matches!(u, DagEdgeKind::Exact(_)) {
            abbrev_units += 1;
            if matches!(u, DagEdgeKind::Abbrev2(_)) {
                has_digraph_abbrev = true;
            }
            if !in_abbrev_run {
                abbrev_runs += 1;
                in_abbrev_run = true;
            }
        } else {
            in_abbrev_run = false;
            if matches!(u, DagEdgeKind::Exact(s) if syllable_str(s) == "lo") {
                has_rare_lo = true;
            } else if is_exact_normal(u) {
                exact_normal_units += 1;
            }
        }
        if is_bare_vowel(u) {
            bare_vowel_units += 1;
            if is_bare_o(u) {
                bare_o_units += 1;
            }
        }
    }

    let mut has_consecutive_bare_vowels = false;
    let mut has_lo_or_fo_then_o = false;
    let mut has_abbrev_then_bare_vowel = false;
    for w in units.windows(2) {
        if is_bare_vowel(w[0]) && is_bare_vowel(w[1]) {
            has_consecutive_bare_vowels = true;
        }
        if let DagEdgeKind::Exact(s1) = w[0] {
            if matches!(syllable_str(s1), "lo" | "fo") && is_bare_o(w[1]) {
                has_lo_or_fo_then_o = true;
            }
        }
        if !matches!(w[0], DagEdgeKind::Exact(_)) && is_bare_vowel(w[1]) {
            has_abbrev_then_bare_vowel = true;
        }
    }

    if has_consecutive_bare_vowels || has_lo_or_fo_then_o {
        return true;
    }
    if is_standard_pinyin_prefix(keys) {
        return false;
    }
    if has_abbrev_then_bare_vowel || has_rare_lo {
        return true;
    }
    if exact_normal_units == 0 && bare_vowel_units >= 1 {
        return true;
    }
    let lm_per_char = best_hyp.lm_score / (total_chars.max(1) as f32);
    if exact_normal_units >= 1 && dag.len >= 5 {
        if bare_o_units >= 1 {
            return true;
        }
        if bare_vowel_units >= 1 && (abbrev_units >= 2 || weak_1char_count >= 1) {
            return true;
        }
        if !has_digraph_abbrev && abbrev_span_count >= 2 {
            if weak_1char_count >= 2 {
                return true;
            }
            if weak_1char_count >= 1
                && (abbrev_runs >= 2
                    || (exact_normal_units == 1 && abbrev_units >= 3)
                    || lm_per_char < -4.4)
            {
                return true;
            }
            if abbrev_span_count >= 3 && lm_per_char < -4.5 {
                return true;
            }
            if lm_per_char < -5.0 {
                return true;
            }
        }
        if weak_1char_count >= 2 && lm_per_char < -5.5 {
            return true;
        }
    }
    false
}

struct BeamSearchResult {
    beams: Vec<Vec<Hypothesis>>,
    nodes: Vec<BackNode>,
}

fn run_beam_search(
    model: &Model,
    dag: &PinyinDag,
    ctx: &ContextState,
    active_user: Option<&UserMemory>,
    spans_to: &[Vec<SpanEdge>],
    oov_pool: &[String],
    cfg: &DecoderConfig,
) -> BeamSearchResult {
    let mut beams: Vec<Vec<Hypothesis>> = vec![Vec::new(); dag.len + 1];
    let (init_tri_start, init_tri_end, init_bg_bow) = model.trigram_meta(ctx.h1, ctx.h2);
    beams[0].push(Hypothesis {
        lm_score: 0.0,
        acoustic_score: 0.0,
        user_score: 0.0,
        has_oov: false,
        h2: ctx.h2,
        tri_start: init_tri_start,
        tri_end: init_tri_end,
        bg_bow: init_bg_bow,
        node_idx: u32::MAX,
    });
    let mut nodes: Vec<BackNode> = Vec::with_capacity(dag.len * cfg.beam_width);
    let mut raw: Vec<RawHyp> = Vec::with_capacity(cfg.beam_width * 16);
    let mut scratch = BeamScratch::new(dag.len, cfg.beam_width, cfg.max_per_state);
    let mut joined_buf = String::with_capacity(24);

    for end in 1..=dag.len {
        let edges = &spans_to[end];
        if edges.is_empty() {
            continue;
        }
        raw.clear();
        for span in edges {
            let prev_hyps = &beams[span.start];
            match span.word {
                SpanWord::Model(word_id) => {
                    let word = model.word_str(word_id);
                    if word.is_empty() {
                        continue;
                    }
                    if !prev_hyps.is_empty() {
                        let local_acoustic = cfg.reading_weight * span.reading_logp
                            + span.domain_boost
                            - cfg.word_penalty
                            - (span.abbrev_count as f32) * cfg.abbrev_penalty
                            - span.penalty;
                        let word_uni = model
                            .unigram_logp
                            .get(word_id as usize)
                            .copied()
                            .unwrap_or(-20.0);
                        let mut last_h2 = u32::MAX;
                        let mut has_cached_bg = false;
                        let mut cached_bg_logp = 0.0_f32;
                        for prev in prev_hyps {
                            let lm_step = if let Some(tlp) =
                                model.trigram_lookup_range(prev.tri_start, prev.tri_end, word_id)
                            {
                                tlp
                            } else {
                                if !has_cached_bg || prev.h2 != last_h2 {
                                    last_h2 = prev.h2;
                                    cached_bg_logp =
                                        model.bigram_logp_known_uni(prev.h2, word_id, word_uni);
                                    has_cached_bg = true;
                                }
                                prev.bg_bow + cached_bg_logp
                            };
                            let bg_boost = if span.abbrev_count == 0 {
                                active_user.map_or(0.0, |u| u.active_bigram_boost(prev.h2, word))
                            } else {
                                0.0
                            };
                            raw.push(RawHyp {
                                lm_score: prev.lm_score + lm_step,
                                acoustic_score: prev.acoustic_score + local_acoustic,
                                user_score: prev.user_score + span.user_boost + bg_boost,
                                has_oov: prev.has_oov,
                                h1: prev.h2,
                                h2: word_id,
                                parent_node: prev.node_idx,
                                word: SpanWord::Model(word_id),
                                span_start: span.start as u16,
                                span_end: end as u16,
                                pron: span.pron,
                                seq: 0,
                            });
                        }
                    }

                    if span.start == 0 && !ctx.tail_joins.is_empty() {
                        let span_chars = word.chars().count();
                        for tail in &ctx.tail_joins {
                            if tail.tail_chars + span_chars > 6 {
                                continue;
                            }
                            joined_buf.clear();
                            joined_buf.push_str(&tail.tail_text);
                            joined_buf.push_str(word);
                            if let Some(joined_id) = model.word_id(&joined_buf) {
                                if let Some(joined_rp) =
                                    model.match_joined_reading(joined_id, tail.tail_chars, &span.pron)
                                {
                                    let lm_score =
                                        model.trigram_logp(tail.pre_h1, tail.pre_h2, joined_id)
                                            - tail.tail_lm_score;
                                    let joined_domain = if cfg.cs_ai_boost && span.abbrev_count == 0 {
                                        model.cs_ai_boost(joined_id)
                                    } else {
                                        0.0
                                    };
                                    let acoustic_score = cfg.reading_weight * joined_rp
                                        + joined_domain
                                        - cfg.word_penalty
                                        - (span.abbrev_count as f32) * cfg.abbrev_penalty
                                        - span.penalty;
                                    raw.push(RawHyp {
                                        lm_score,
                                        acoustic_score,
                                        user_score: 0.0,
                                        has_oov: false,
                                        h1: tail.pre_h2,
                                        h2: joined_id,
                                        parent_node: u32::MAX,
                                        word: SpanWord::Model(word_id),
                                        span_start: 0,
                                        span_end: end as u16,
                                        pron: span.pron,
                                        seq: 0,
                                    });
                                }
                            }
                        }
                    }
                }
                SpanWord::UserOov(oov_idx) => {
                    if prev_hyps.is_empty() {
                        continue;
                    }
                    let word = oov_pool[oov_idx].as_str();
                    let local_acoustic = -cfg.word_penalty - span.penalty;
                    for prev in prev_hyps {
                        let lm_step = model.oov_transition_logp(prev.h2);
                        let bg_boost =
                            active_user.map_or(0.0, |u| u.active_bigram_boost(prev.h2, word));
                        raw.push(RawHyp {
                            lm_score: prev.lm_score + lm_step,
                            acoustic_score: prev.acoustic_score + local_acoustic,
                            user_score: prev.user_score + span.user_boost + bg_boost,
                            has_oov: true,
                            h1: prev.h2,
                            h2: NONE_ID,
                            parent_node: prev.node_idx,
                            word: SpanWord::UserOov(oov_idx),
                            span_start: span.start as u16,
                            span_end: end as u16,
                            pron: span.pron,
                            seq: 0,
                        });
                    }
                }
            }
        }
        if raw.is_empty() {
            continue;
        }
        beams[end] = prune_beam(
            model,
            oov_pool,
            &mut nodes,
            &mut raw,
            &mut scratch,
            cfg.beam_width,
            cfg.max_per_state,
        );
    }

    BeamSearchResult { beams, nodes }
}

fn score_beam_candidates(
    model: &Model,
    nodes: &[BackNode],
    oov_pool: &[String],
    finals: &[Hypothesis],
    eff_eos: f32,
    rev_buf: &mut Vec<SpanWord>,
) -> Vec<ScoredCandidate> {
    let eos_uni = model
        .unigram_logp
        .get(EOS_ID as usize)
        .copied()
        .unwrap_or(-20.0);
    finals
        .iter()
        .map(|hyp| {
            let eos_term = if hyp.h2 == NONE_ID {
                0.0
            } else if let Some(tlp) = model.trigram_lookup_range(hyp.tri_start, hyp.tri_end, EOS_ID)
            {
                eff_eos * tlp
            } else {
                eff_eos * (hyp.bg_bow + model.bigram_logp_known_uni(hyp.h2, EOS_ID, eos_uni))
            };
            let mut text = String::new();
            materialize_chain(
                nodes,
                hyp.node_idx,
                None,
                model,
                oov_pool,
                rev_buf,
                &mut text,
            );
            ScoredCandidate {
                lm_score: hyp.lm_score + eos_term,
                acoustic_score: hyp.acoustic_score,
                user_score: hyp.user_score,
                has_oov: hyp.has_oov,
                text,
            }
        })
        .collect()
}

fn apply_staged_oov_for_dag(
    dag: &PinyinDag,
    active_user: Option<&UserMemory>,
    limit: usize,
    outcome: &mut DecodeOutcome,
) -> bool {
    if let Some(user_mem) = active_user {
        if limit >= 2 && !outcome.candidates.is_empty() && dag.exact_only {
            let staged = collect_staged_oovs_for_dag(dag, user_mem);
            if let Some(word) = staged.into_iter().next() {
                if outcome.candidates[0] != word {
                    outcome.candidates.retain(|c| c != &word);
                    outcome.candidates.insert(1, word);
                    if outcome.candidates.len() > limit {
                        outcome.candidates.truncate(limit);
                    }
                }
                return true;
            }
        }
    }
    false
}

/// Single characters read as the first-syllable unit `kind`. `alt_penalty` is set for a fuzzy /
/// typo syllable: its characters are penalized and never include protected function words.
fn collect_single_char_entries_for_edge(
    model: &Model,
    ctx: &ContextState,
    kind: DagEdgeKind,
    cfg: &DecoderConfig,
    alt_penalty: Option<f32>,
    out: &mut Vec<ScoredCandidate>,
) {
    let mut score_and_push = |entries: &[LexEntry], penalty: f32| {
        for entry in entries {
            let word = model.word_str(entry.word_id);
            if word.is_empty() {
                continue;
            }
            if alt_penalty.is_some() && model.is_protected_function_word(entry.word_id) {
                continue;
            }
            let uni = model
                .unigram_logp
                .get(entry.word_id as usize)
                .copied()
                .unwrap_or(-20.0);
            let lm_score = if ctx.has_context {
                0.65 * model.trigram_logp(ctx.h1, ctx.h2, entry.word_id) + 0.35 * uni
            } else {
                uni
            };
            let mut acoustic_score = cfg.reading_weight * entry.reading_logp - penalty;
            if let Some(alt) = alt_penalty {
                acoustic_score -= alt;
            }
            out.push(ScoredCandidate {
                text: word.to_owned(),
                lm_score,
                acoustic_score,
                user_score: 0.0,
                has_oov: false,
            });
        }
    };

    match kind {
        DagEdgeKind::Exact(syl) => {
            if let Some(key) = pack_exact(&[syl]) {
                score_and_push(model.exact.lookup(key), 0.0);
            }
        }
        DagEdgeKind::Abbrev(letter) => {
            score_and_push(model.initial_entries(letter), cfg.abbrev_penalty);
        }
        DagEdgeKind::Abbrev2(di) => {
            let mut best_by_word: std::collections::HashMap<u32, f32> =
                std::collections::HashMap::new();
            for (idx, _) in SYLLABLES.iter().enumerate() {
                let sid = (idx + 1) as u16;
                if !syllable_matches_digraph(sid, di) {
                    continue;
                }
                if let Some(key) = pack_exact(&[sid]) {
                    for entry in model.exact.lookup(key) {
                        best_by_word
                            .entry(entry.word_id)
                            .and_modify(|v| *v = v.max(entry.reading_logp))
                            .or_insert(entry.reading_logp);
                    }
                }
            }
            let deduped: Vec<LexEntry> = best_by_word
                .into_iter()
                .map(|(word_id, reading_logp)| LexEntry {
                    word_id,
                    reading_logp,
                })
                .collect();
            score_and_push(&deduped, cfg.abbrev_penalty);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn decode_full_single_syllable_with_lex_words(
    model: &Model,
    reranker: Option<&Reranker>,
    dag: &PinyinDag,
    ctx: &ContextState,
    context_text: &str,
    eff_eos: f32,
    full_syl: u16,
    end_spans: &[SpanEdge],
    oov_pool: &[String],
    active_user: Option<&UserMemory>,
    limit: usize,
    cfg: &DecoderConfig,
) -> DecodeOutcome {
    let entries = pack_exact(&[full_syl])
        .map(|k| model.exact.lookup(k))
        .unwrap_or(&[]);
    let unit_eos = eff_eos * SINGLE_EXACT_EOS_SCALE;
    let unit_neural_eos = cfg.neural_eos_weight * SINGLE_EXACT_EOS_SCALE;
    let mut one = [0; 6];
    one[0] = full_syl;
    let pron = SpanPron::Exact { len: 1, syls: one };
    let mut scored: Vec<ScoredCandidate> = Vec::with_capacity(entries.len() + 8);
    let mut joined_buf = String::with_capacity(24);

    // Fuzzy / typo readings of the whole syllable, penalized after the exact reading.
    let sources = std::iter::once((entries, pron, 0.0_f32, false)).chain(
        whole_input_alt_sources(model, dag)
            .into_iter()
            .map(|(alt_entries, alt_pron, penalty)| (alt_entries, alt_pron, penalty, true)),
    );
    for (entries, pron, penalty, is_alt) in sources {
        for entry in entries {
            let word = model.word_str(entry.word_id);
            if word.is_empty() || (is_alt && model.is_protected_function_word(entry.word_id)) {
                continue;
            }
            let mut best_lm = if !ctx.has_context {
                model
                    .unigram_logp
                    .get(entry.word_id as usize)
                    .copied()
                    .unwrap_or(-20.0)
            } else {
                model.trigram_logp(ctx.h1, ctx.h2, entry.word_id)
                    + unit_eos * model.trigram_logp(ctx.h2, entry.word_id, EOS_ID)
            };
            let mut best_ac = cfg.reading_weight * entry.reading_logp - penalty;
            let mut best_total = best_lm + best_ac;

            if ctx.has_context {
                for tail in &ctx.tail_joins {
                    if tail.tail_chars + 1 > 6 {
                        continue;
                    }
                    joined_buf.clear();
                    joined_buf.push_str(&tail.tail_text);
                    joined_buf.push_str(word);
                    if let Some(joined_id) = model.word_id(&joined_buf) {
                        if let Some(joined_rp) =
                            model.match_joined_reading(joined_id, tail.tail_chars, &pron)
                        {
                            let joined_lm =
                                (model.trigram_logp(tail.pre_h1, tail.pre_h2, joined_id)
                                    - tail.tail_lm_score)
                                    + unit_eos * model.trigram_logp(tail.pre_h2, joined_id, EOS_ID);
                            let joined_ac = cfg.reading_weight * joined_rp - penalty;
                            let joined_total = joined_lm + joined_ac;
                            if joined_total > best_total {
                                best_total = joined_total;
                                best_lm = joined_lm;
                                best_ac = joined_ac;
                            }
                        }
                    }
                }
            }
            scored.push(ScoredCandidate {
                text: word.to_owned(),
                lm_score: best_lm,
                acoustic_score: best_ac,
                user_score: 0.0,
                has_oov: false,
            });
        }
    }

    // Keep genuine multi-char lexicon / user OOV words covering 0..dag.len (e.g. `xian` -> `西安`),
    // while excluding synthetic multi-char beam paths like `急啊` / `除昂` / `西昂`.
    for sp in end_spans {
        if sp.start != 0 || sp.abbrev_count > 0 {
            continue;
        }
        match sp.word {
            SpanWord::Model(wid) => {
                let word = model.word_str(wid);
                if word.chars().count() < 2 {
                    continue;
                }
                let lm = if !ctx.has_context {
                    model.unigram_logp.get(wid as usize).copied().unwrap_or(-20.0)
                } else {
                    model.trigram_logp(ctx.h1, ctx.h2, wid)
                        + unit_eos * model.trigram_logp(ctx.h2, wid, EOS_ID)
                };
                let ac = cfg.reading_weight * sp.reading_logp + sp.domain_boost
                    - cfg.word_penalty
                    - sp.penalty;
                let bg_boost = if ctx.has_context {
                    active_user.map_or(0.0, |u| u.active_bigram_boost(ctx.h2, word))
                } else {
                    0.0
                };
                scored.push(ScoredCandidate {
                    text: word.to_owned(),
                    lm_score: lm,
                    acoustic_score: ac,
                    user_score: sp.user_boost + bg_boost,
                    has_oov: false,
                });
            }
            SpanWord::UserOov(idx) => {
                let word = &oov_pool[idx];
                let lm = if !ctx.has_context {
                    model.user_oov_unigram_logp()
                } else {
                    model.oov_transition_logp(ctx.h2)
                };
                let ac = -cfg.word_penalty - sp.penalty;
                let bg_boost = if ctx.has_context {
                    active_user.map_or(0.0, |u| u.active_bigram_boost(ctx.h2, word))
                } else {
                    0.0
                };
                scored.push(ScoredCandidate {
                    text: word.clone(),
                    lm_score: lm,
                    acoustic_score: ac,
                    user_score: sp.user_boost + bg_boost,
                    has_oov: true,
                });
            }
        }
    }

    let rr = if ctx.has_context { reranker } else { None };
    finalize_candidates(rr, context_text, scored, limit, unit_neural_eos, cfg)
}

fn extract_best_syllable_bounds(
    model: &Model,
    dag: &PinyinDag,
    beam_res: &BeamSearchResult,
) -> Vec<(usize, usize)> {
    let best_hyp = beam_res.beams[dag.len]
        .iter()
        .max_by(|a, b| a.total_score().total_cmp(&b.total_score()))
        .or_else(|| {
            (1..=dag.len)
                .rev()
                .find_map(|pos| {
                    beam_res.beams[pos]
                        .iter()
                        .max_by(|a, b| a.total_score().total_cmp(&b.total_score()))
                })
        });

    let mut span_chain: Vec<&BackNode> = Vec::new();
    if let Some(hyp) = best_hyp {
        let mut cur = hyp.node_idx;
        while cur != u32::MAX {
            let node = &beam_res.nodes[cur as usize];
            span_chain.push(node);
            cur = node.parent;
        }
        span_chain.reverse();
    }

    let mut syl_bounds = Vec::new();
    let mut covered_until = 0usize;
    for node in span_chain {
        let s = node.start as usize;
        let e = node.end as usize;
        split_span_into_syllables(model, dag, s, e, &node.pron, &mut syl_bounds);
        covered_until = e;
    }

    // If beam failed to reach the end (partial path), greedily fill the tail on the DAG.
    while covered_until < dag.len {
        let next_end = dag.edges_from[covered_until]
            .iter()
            .filter(|e| matches!(e.kind, DagEdgeKind::Exact(_)) || !dag.exact_only)
            .map(|e| e.end)
            .max()
            .unwrap_or((covered_until + 1).min(dag.len));
        syl_bounds.push((covered_until, next_end));
        covered_until = next_end;
    }
    syl_bounds
}

fn split_span_into_syllables(
    model: &Model,
    dag: &PinyinDag,
    span_start: usize,
    span_end: usize,
    pron: &SpanPron,
    out: &mut Vec<(usize, usize)>,
) {
    let expected_units: Vec<DagEdgeKind> = match *pron {
        SpanPron::Exact { len, syls } => (0..len as usize)
            .map(|i| DagEdgeKind::Exact(syls[i]))
            .collect(),
        SpanPron::AbbrevTail {
            prefix_len,
            prefix,
            last_letter,
        } => {
            let mut v: Vec<DagEdgeKind> = (0..prefix_len as usize)
                .map(|i| DagEdgeKind::Exact(prefix[i]))
                .collect();
            v.push(DagEdgeKind::Abbrev(last_letter));
            v
        }
        SpanPron::AbbrevInit { len, letters } => (0..len as usize)
            .map(|i| DagEdgeKind::Abbrev(letters[i]))
            .collect(),
        SpanPron::Mixed { len, units } => units[..len as usize].to_vec(),
    };

    if expected_units.len() <= 1 {
        out.push((span_start, span_end));
        return;
    }

    fn dfs_match(
        dag: &PinyinDag,
        pos: usize,
        span_end: usize,
        units: &[DagEdgeKind],
        idx: usize,
        acc: &mut Vec<(usize, usize)>,
    ) -> bool {
        if idx == units.len() {
            return pos == span_end;
        }
        if pos >= span_end {
            return false;
        }
        let target = units[idx];
        let alt_ends = dag
            .alts_from(pos)
            .iter()
            .filter(|alt| DagEdgeKind::Exact(alt.syl) == target)
            .map(|alt| alt.end);
        let ends = dag.edges_from[pos]
            .iter()
            .filter(|edge| edge.kind == target)
            .map(|edge| edge.end)
            .chain(alt_ends);
        for end in ends {
            if end <= span_end {
                acc.push((pos, end));
                if dfs_match(dag, end, span_end, units, idx + 1, acc) {
                    return true;
                }
                acc.pop();
            }
        }
        false
    }

    let _ = model;
    let mut matched = Vec::with_capacity(expected_units.len());
    if dfs_match(dag, span_start, span_end, &expected_units, 0, &mut matched) {
        out.extend(matched);
        return;
    }

    // Fallback: divide span greedily on exact/abbrev DAG edges.
    let mut pos = span_start;
    while pos < span_end {
        let next = dag.edges_from[pos]
            .iter()
            .filter(|e| e.end <= span_end && (matches!(e.kind, DagEdgeKind::Exact(_)) || !dag.exact_only))
            .map(|e| e.end)
            .max()
            .unwrap_or((pos + 1).min(span_end));
        out.push((pos, next));
        pos = next;
    }
}

fn format_segmented_preedit(keys: &str, dag: &PinyinDag, seg_ends: &[usize]) -> String {
    if dag.len == 0 || seg_ends.is_empty() {
        return keys.to_owned();
    }
    let mut out = String::with_capacity(keys.len() + seg_ends.len());
    let mut prev_norm = 0usize;
    for (idx, &end_norm) in seg_ends.iter().enumerate() {
        let end_norm = end_norm.min(dag.len);
        if end_norm <= prev_norm {
            continue;
        }
        if idx > 0 && !out.is_empty() {
            out.push('\'');
        }
        for pos in prev_norm..end_norm {
            let b_idx = dag.norm_byte_starts[pos];
            if let Some(&ch) = keys.as_bytes().get(b_idx) {
                out.push((ch as char).to_ascii_lowercase());
            }
        }
        prev_norm = end_norm;
    }
    if prev_norm < dag.len {
        if !out.is_empty() {
            out.push('\'');
        }
        for pos in prev_norm..dag.len {
            let b_idx = dag.norm_byte_starts[pos];
            if let Some(&ch) = keys.as_bytes().get(b_idx) {
                out.push((ch as char).to_ascii_lowercase());
            }
        }
    }
    out
}

fn collect_staged_oovs_for_dag(dag: &PinyinDag, user: &UserMemory) -> Vec<String> {
    fn dfs(
        dag: &PinyinDag,
        user: &UserMemory,
        pos: usize,
        len: usize,
        syls: &mut [u16; 6],
        out: &mut Vec<String>,
    ) {
        if pos == dag.len {
            if len >= 2 {
                if let Some(key) = pack_exact(&syls[..len]) {
                    for w in user.staged_oov_for_key(key) {
                        if !out.contains(&w) {
                            out.push(w);
                        }
                    }
                }
            }
            return;
        }
        if len >= 6 {
            return;
        }
        for edge in &dag.edges_from[pos] {
            if let DagEdgeKind::Exact(syl) = edge.kind {
                syls[len] = syl;
                dfs(dag, user, edge.end, len + 1, syls, out);
            }
        }
    }

    let mut out = Vec::new();
    let mut syls = [0u16; 6];
    dfs(dag, user, 0, 0, &mut syls, &mut out);
    out
}

#[allow(clippy::too_many_arguments)]
fn try_decode_single_unit(
    model: &Model,
    reranker: Option<&Reranker>,
    dag: &PinyinDag,
    ctx: &ContextState,
    context_text: &str,
    eff_eos: f32,
    limit: usize,
    cfg: &DecoderConfig,
) -> Option<DecodeOutcome> {
    let edges = &dag.edges_from[0];
    if edges.len() != 1 || edges[0].end != dag.len {
        return None;
    }
    let has_other = (1..dag.len).any(|pos| !dag.edges_from[pos].is_empty());
    if has_other {
        return None;
    }

    let (entries, pron): (&[LexEntry], SpanPron) = match edges[0].kind {
        DagEdgeKind::Exact(syl) => {
            let mut syls = [0; 6];
            syls[0] = syl;
            (
                pack_exact(&[syl])
                    .map(|k| model.exact.lookup(k))
                    .unwrap_or(&[]),
                SpanPron::Exact { len: 1, syls },
            )
        }
        DagEdgeKind::Abbrev(letter) => {
            let mut letters = [0; 6];
            letters[0] = letter;
            (
                model.initial_entries(letter),
                SpanPron::AbbrevInit { len: 1, letters },
            )
        }
        DagEdgeKind::Abbrev2(_) => return None,
    };
    // Fuzzy / typo readings of the whole syllable, penalized after the exact reading.
    let alt_sources = if matches!(edges[0].kind, DagEdgeKind::Exact(_)) {
        whole_input_alt_sources(model, dag)
    } else {
        Vec::new()
    };
    if entries.is_empty() && alt_sources.iter().all(|s| s.0.is_empty()) {
        return Some(DecodeOutcome::default());
    }

    // Without preceding Chinese context, rank single units (both single-letter shorthands like
    // `d` -> `的` and standalone single syllables like `li` -> `里`, `ge` -> `个`) by unigram prior
    // + reading probability instead of `<bos> X <eos>` standalone-sentence probability (which favors
    // surnames/sentence-ending words like `李`/`哥`/`对`/`酒`).
    let nocontext_single_unit = !ctx.has_context;
    let is_single_abbrev = matches!(edges[0].kind, DagEdgeKind::Abbrev(_));
    let (unit_eos, unit_neural_eos) = if is_single_abbrev {
        (
            eff_eos * SINGLE_ABBREV_EOS_SCALE,
            cfg.neural_eos_weight * SINGLE_ABBREV_EOS_SCALE,
        )
    } else {
        (
            eff_eos * SINGLE_EXACT_EOS_SCALE,
            cfg.neural_eos_weight * SINGLE_EXACT_EOS_SCALE,
        )
    };
    let abbrev_prior_weight = if !nocontext_single_unit && is_single_abbrev {
        SINGLE_ABBREV_UNIGRAM_WEIGHT
    } else {
        0.0
    };
    let join_penalty = if is_single_abbrev {
        SINGLE_ABBREV_JOIN_PENALTY
    } else {
        0.0
    };

    let mut joined_buf = String::with_capacity(24);
    let mut scored: Vec<ScoredCandidate> = Vec::with_capacity(entries.len());
    let sources = std::iter::once((entries, pron, 0.0_f32, false)).chain(
        alt_sources
            .into_iter()
            .map(|(alt_entries, alt_pron, penalty)| (alt_entries, alt_pron, penalty, true)),
    );
    for (entries, pron, penalty, is_alt) in sources {
        for entry in entries {
            let word = model.word_str(entry.word_id);
            if word.is_empty() || (is_alt && model.is_protected_function_word(entry.word_id)) {
                continue;
            }
            let abbrev_prior = if abbrev_prior_weight > 0.0 {
                abbrev_prior_weight
                    * model
                        .unigram_logp
                        .get(entry.word_id as usize)
                        .copied()
                        .unwrap_or(-20.0)
            } else {
                0.0
            };
            let mut best_lm = if nocontext_single_unit {
                model
                    .unigram_logp
                    .get(entry.word_id as usize)
                    .copied()
                    .unwrap_or(-20.0)
            } else {
                model.trigram_logp(ctx.h1, ctx.h2, entry.word_id)
                    + unit_eos * model.trigram_logp(ctx.h2, entry.word_id, EOS_ID)
            };
            let mut best_ac = cfg.reading_weight * entry.reading_logp + abbrev_prior - penalty;
            let mut best_total = best_lm + best_ac;

            if !nocontext_single_unit {
                for tail in &ctx.tail_joins {
                    if tail.tail_chars + 1 > 6 {
                        continue;
                    }
                    joined_buf.clear();
                    joined_buf.push_str(&tail.tail_text);
                    joined_buf.push_str(word);
                    if let Some(joined_id) = model.word_id(&joined_buf) {
                        if let Some(joined_rp) =
                            model.match_joined_reading(joined_id, tail.tail_chars, &pron)
                        {
                            let joined_lm = (model.trigram_logp(tail.pre_h1, tail.pre_h2, joined_id)
                                - tail.tail_lm_score)
                                + unit_eos * model.trigram_logp(tail.pre_h2, joined_id, EOS_ID);
                            let joined_ac =
                                cfg.reading_weight * joined_rp + abbrev_prior - join_penalty - penalty;
                            let joined_total = joined_lm + joined_ac;
                            if joined_total > best_total {
                                best_total = joined_total;
                                best_lm = joined_lm;
                                best_ac = joined_ac;
                            }
                        }
                    }
                }
            }
            scored.push(ScoredCandidate {
                text: word.to_owned(),
                lm_score: best_lm,
                acoustic_score: best_ac,
                user_score: 0.0,
                has_oov: false,
            });
        }
    }
    let rr = if nocontext_single_unit { None } else { reranker };
    Some(finalize_candidates(
        rr,
        context_text,
        scored,
        limit,
        unit_neural_eos,
        cfg,
    ))
}

fn finalize_candidates(
    reranker: Option<&Reranker>,
    context_text: &str,
    mut raw: Vec<ScoredCandidate>,
    limit: usize,
    neural_eos_weight: f32,
    cfg: &DecoderConfig,
) -> DecodeOutcome {
    raw.sort_by(|a, b| {
        (b.lm_score + b.acoustic_score + b.user_score)
            .total_cmp(&(a.lm_score + a.acoustic_score + a.user_score))
    });
    let has_any_user = raw.iter().any(|c| c.user_score > 0.0);
    let want = if reranker.is_some() {
        limit.max(cfg.rerank_top_k)
    } else if has_any_user {
        limit.max(2)
    } else {
        limit
    };
    let mut seen = HashSet::with_capacity(want * 2);
    let mut unique: Vec<ScoredCandidate> = Vec::with_capacity(want);
    for cand in raw {
        if seen.insert(cand.text.clone()) {
            unique.push(cand);
            if unique.len() >= want {
                break;
            }
        }
    }

    if let Some(rr) = reranker {
        if unique.len() > 1 && cfg.rerank_top_k > 1 && cfg.neural_weight > 0.0 {
            let k = cfg.rerank_top_k.min(unique.len());
            let texts: Vec<&str> = unique[..k].iter().map(|c| c.text.as_str()).collect();
            let neural_scores = rr.score_candidates(context_text, &texts, neural_eos_weight);
            let mut best_base: Option<(f32, usize)> = None;
            let mut rescored: Vec<(f32, usize)> = Vec::with_capacity(k);
            for i in 0..k {
                let base_s = (1.0 - cfg.neural_weight) * unique[i].lm_score
                    + cfg.neural_weight * neural_scores[i]
                    + unique[i].acoustic_score;
                if !unique[i].has_oov {
                    let better = match best_base {
                        None => true,
                        Some((bs, _)) => base_s > bs,
                    };
                    if better {
                        best_base = Some((base_s, i));
                    }
                }
                rescored.push((base_s + unique[i].user_score, i));
            }
            let base_top1 = best_base
                .map(|(_, idx)| unique[idx].text.clone())
                .or_else(|| unique[k..].iter().find(|c| !c.has_oov).map(|c| c.text.clone()))
                .or_else(|| unique.first().map(|c| c.text.clone()));

            rescored.sort_by(|a, b| b.0.total_cmp(&a.0));
            let mut out = Vec::with_capacity(limit.min(unique.len()));
            for (_, idx) in rescored {
                out.push(unique[idx].text.clone());
                if out.len() >= limit {
                    return DecodeOutcome {
                        candidates: out,
                        base_top1,
                    };
                }
            }
            for cand in &unique[k..] {
                out.push(cand.text.clone());
                if out.len() >= limit {
                    break;
                }
            }
            return DecodeOutcome {
                candidates: out,
                base_top1,
            };
        }
    }

    let base_top1 = unique
        .iter()
        .filter(|c| !c.has_oov)
        .max_by(|a, b| (a.lm_score + a.acoustic_score).total_cmp(&(b.lm_score + b.acoustic_score)))
        .or_else(|| unique.first())
        .map(|c| c.text.clone());
    let candidates = unique.into_iter().take(limit).map(|c| c.text).collect();
    DecodeOutcome {
        candidates,
        base_top1,
    }
}

fn collect_spans(
    model: &Model,
    dag: &PinyinDag,
    user: Option<&UserMemory>,
    cfg: &DecoderConfig,
) -> (Vec<Vec<SpanEdge>>, Vec<String>) {
    const MAX_EXACT_LEN: usize = 6;
    const MAX_ABBREV_INIT_LEN: usize = 6;
    const MAX_MIXED_LEN: usize = 4;

    let mut spans_to: Vec<Vec<SpanEdge>> = vec![Vec::new(); dag.len + 1];
    let mut oov_pool: Vec<String> = Vec::new();
    let mut mixed_buf: Vec<LexEntry> = Vec::with_capacity(cfg.max_span_word);

    /// Pushes the lexicon words (and learned user words) read exactly as `syls`.
    #[allow(clippy::too_many_arguments)]
    fn push_exact_words(
        model: &Model,
        user: Option<&UserMemory>,
        cfg: &DecoderConfig,
        start: usize,
        end: usize,
        syls: [u16; 6],
        len: usize,
        alt: bool,
        penalty: f32,
        spans_to: &mut [Vec<SpanEdge>],
        oov_pool: &mut Vec<String>,
    ) {
        let Some(key) = pack_exact(&syls[..len]) else {
            return;
        };
        let entries = model.exact.lookup(key);
        let user_matches = user
            .map(|u| u.active_entries_for_key(key))
            .unwrap_or_default();
        let pron = SpanPron::Exact {
            len: len as u8,
            syls,
        };
        push_spans(
            model,
            entries,
            &user_matches,
            cfg.max_span_word,
            start,
            end,
            0,
            pron,
            cfg.cs_ai_boost,
            alt,
            penalty,
            &mut spans_to[end],
        );
        for m in &user_matches {
            if m.is_oov && m.boost > 0.0 {
                let idx = oov_pool.len();
                oov_pool.push(m.word.clone());
                spans_to[end].push(SpanEdge {
                    start,
                    word: SpanWord::UserOov(idx),
                    reading_logp: 0.0,
                    abbrev_count: 0,
                    pron,
                    user_boost: m.boost,
                    domain_boost: 0.0,
                    penalty,
                });
            }
        }
    }

    /// Extends the unit sequence `units[..len]` (spanning `start..pos`) by every edge from `pos`.
    /// `alt_count` / `penalty` count the fuzzy / typo syllables in it: such sequences only form
    /// exact-syllable words or an exact prefix plus one trailing initial, and only grow while a
    /// lexicon reading still starts with them.
    #[allow(clippy::too_many_arguments)]
    fn dfs(
        model: &Model,
        dag: &PinyinDag,
        user: Option<&UserMemory>,
        cfg: &DecoderConfig,
        start: usize,
        pos: usize,
        len: usize,
        units: [DagEdgeKind; 6],
        abbrev_count: u8,
        has_abbrev2: bool,
        crossed_explicit_sep: bool,
        alt_count: u8,
        alt_sum: f32,
        alt_max: f32,
        mixed_buf: &mut Vec<LexEntry>,
        spans_to: &mut Vec<Vec<SpanEdge>>,
        oov_pool: &mut Vec<String>,
    ) {
        if pos >= dag.len {
            return;
        }
        let next_crossed = crossed_explicit_sep
            || (len >= 1
                && dag
                    .explicit_boundary_before
                    .get(pos)
                    .copied()
                    .unwrap_or(false));
        let has_alt = alt_count > 0;
        let penalty = repeated_alt_penalty(alt_sum, alt_max);
        for edge in &dag.edges_from[pos] {
            let is_single_abbrev = matches!(edge.kind, DagEdgeKind::Abbrev(_));
            if len >= MAX_MIXED_LEN
                && abbrev_count > 0
                && !(abbrev_count == len as u8 && !has_abbrev2 && is_single_abbrev)
            {
                continue;
            }
            let next_len = len + 1;
            let mut next_units = units;
            next_units[len] = edge.kind;
            let next_abbrev = abbrev_count + u8::from(!matches!(edge.kind, DagEdgeKind::Exact(_)));
            if next_crossed && next_abbrev > 0 {
                continue;
            }
            let next_has_abbrev2 = has_abbrev2 || matches!(edge.kind, DagEdgeKind::Abbrev2(_));

            if next_len == 1 {
                match edge.kind {
                    DagEdgeKind::Exact(syl) => {
                        if let Some(key) = pack_exact(&[syl]) {
                            let entries = model.exact.lookup(key);
                            let mut one = [0; 6];
                            one[0] = syl;
                            push_spans(
                                model,
                                entries,
                                &[],
                                cfg.max_span_exact_char,
                                start,
                                edge.end,
                                0,
                                SpanPron::Exact { len: 1, syls: one },
                                cfg.cs_ai_boost,
                                false,
                                penalty,
                                &mut spans_to[edge.end],
                            );
                        }
                    }
                    DagEdgeKind::Abbrev(letter) => {
                        let entries = model.initial_entries(letter);
                        let mut one = [0; 6];
                        one[0] = letter;
                        push_spans(
                            model,
                            entries,
                            &[],
                            cfg.max_span_abbrev_char,
                            start,
                            edge.end,
                            1,
                            SpanPron::AbbrevInit {
                                len: 1,
                                letters: one,
                            },
                            cfg.cs_ai_boost,
                            false,
                            penalty,
                            &mut spans_to[edge.end],
                        );
                    }
                    // Digraph initials (zh/ch/sh) only participate in multi-char word spans.
                    DagEdgeKind::Abbrev2(_) => {}
                }
                dfs(
                    model,
                    dag,
                    user,
                    cfg,
                    start,
                    edge.end,
                    next_len,
                    next_units,
                    next_abbrev,
                    next_has_abbrev2,
                    next_crossed,
                    alt_count,
                    alt_sum,
                    alt_max,
                    mixed_buf,
                    spans_to,
                    oov_pool,
                );
                continue;
            }

            if next_abbrev == 0 {
                let mut syls = [0; 6];
                for (i, u) in next_units[..next_len].iter().enumerate() {
                    if let DagEdgeKind::Exact(s) = *u {
                        syls[i] = s;
                    }
                }
                push_exact_words(
                    model, user, cfg, start, edge.end, syls, next_len, has_alt, penalty, spans_to,
                    oov_pool,
                );
                if next_len < MAX_EXACT_LEN
                    && (!has_alt || model.has_exact_continuation(&syls[..next_len]))
                {
                    dfs(
                        model,
                        dag,
                        user,
                        cfg,
                        start,
                        edge.end,
                        next_len,
                        next_units,
                        next_abbrev,
                        next_has_abbrev2,
                        next_crossed,
                        alt_count,
                        alt_sum,
                        alt_max,
                        mixed_buf,
                        spans_to,
                        oov_pool,
                    );
                }
            } else if next_abbrev == next_len as u8 && !next_has_abbrev2 {
                let mut letters = [0; 6];
                for (i, u) in next_units[..next_len].iter().enumerate() {
                    if let DagEdgeKind::Abbrev(lt) = *u {
                        letters[i] = lt;
                    }
                }
                if let Some(key) = pack_initials(&letters[..next_len]) {
                    let entries = model.abbrev_init.lookup(key);
                    push_spans(
                        model,
                        entries,
                        &[],
                        cfg.max_span_word,
                        start,
                        edge.end,
                        next_abbrev,
                        SpanPron::AbbrevInit {
                            len: next_len as u8,
                            letters,
                        },
                        cfg.cs_ai_boost,
                        false,
                        penalty,
                        &mut spans_to[edge.end],
                    );
                }
                if next_len < MAX_ABBREV_INIT_LEN {
                    dfs(
                        model,
                        dag,
                        user,
                        cfg,
                        start,
                        edge.end,
                        next_len,
                        next_units,
                        next_abbrev,
                        next_has_abbrev2,
                        next_crossed,
                        alt_count,
                        alt_sum,
                        alt_max,
                        mixed_buf,
                        spans_to,
                        oov_pool,
                    );
                }
            } else if next_abbrev == 1 && is_single_abbrev {
                if let DagEdgeKind::Abbrev(letter) = edge.kind {
                    let mut prefix = [0; 5];
                    for (i, u) in next_units[..len].iter().enumerate() {
                        if let DagEdgeKind::Exact(s) = *u {
                            prefix[i] = s;
                        }
                    }
                    if let Some(key) = pack_abbrev_tail(&prefix[..len], letter) {
                        let entries = model.abbrev_tail.lookup(key);
                        push_spans(
                            model,
                            entries,
                            &[],
                            cfg.max_span_word,
                            start,
                            edge.end,
                            1,
                            SpanPron::AbbrevTail {
                                prefix_len: len as u8,
                                prefix,
                                last_letter: letter,
                            },
                            cfg.cs_ai_boost,
                            has_alt,
                            penalty,
                            &mut spans_to[edge.end],
                        );
                    }
                }
                if next_len < MAX_MIXED_LEN && !has_alt {
                    dfs(
                        model,
                        dag,
                        user,
                        cfg,
                        start,
                        edge.end,
                        next_len,
                        next_units,
                        next_abbrev,
                        next_has_abbrev2,
                        next_crossed,
                        alt_count,
                        alt_sum,
                        alt_max,
                        mixed_buf,
                        spans_to,
                        oov_pool,
                    );
                }
            } else if next_len <= MAX_MIXED_LEN && !has_alt {
                model.lookup_mixed(&next_units[..next_len], cfg.max_span_word, mixed_buf);
                push_spans(
                    model,
                    mixed_buf,
                    &[],
                    cfg.max_span_word,
                    start,
                    edge.end,
                    next_abbrev,
                    SpanPron::Mixed {
                        len: next_len as u8,
                        units: next_units,
                    },
                    cfg.cs_ai_boost,
                    false,
                    penalty,
                    &mut spans_to[edge.end],
                );
                if next_len < MAX_MIXED_LEN {
                    dfs(
                        model,
                        dag,
                        user,
                        cfg,
                        start,
                        edge.end,
                        next_len,
                        next_units,
                        next_abbrev,
                        next_has_abbrev2,
                        next_crossed,
                        alt_count,
                        alt_sum,
                        alt_max,
                        mixed_buf,
                        spans_to,
                        oov_pool,
                    );
                }
            }
        }

        // Fuzzy / typo syllables only extend all-exact sequences.
        if abbrev_count > 0 || len >= MAX_EXACT_LEN {
            return;
        }
        for alt in dag.alts_from(pos) {
            let next_len = len + 1;
            let mut next_units = units;
            next_units[len] = DagEdgeKind::Exact(alt.syl);
            let next_sum = alt_sum + alt.penalty;
            let next_max = alt_max.max(alt.penalty);
            let next_penalty = repeated_alt_penalty(next_sum, next_max);
            let mut syls = [0; 6];
            for (i, u) in next_units[..next_len].iter().enumerate() {
                if let DagEdgeKind::Exact(s) = *u {
                    syls[i] = s;
                }
            }
            if next_len == 1 {
                if let Some(key) = pack_exact(&[alt.syl]) {
                    push_spans(
                        model,
                        model.exact.lookup(key),
                        &[],
                        ALT_SPAN_CHAR_KEEP,
                        start,
                        alt.end,
                        0,
                        SpanPron::Exact { len: 1, syls },
                        cfg.cs_ai_boost,
                        true,
                        single_char_alt_penalty(alt),
                        &mut spans_to[alt.end],
                    );
                }
            } else {
                push_exact_words(
                    model,
                    user,
                    cfg,
                    start,
                    alt.end,
                    syls,
                    next_len,
                    true,
                    next_penalty,
                    spans_to,
                    oov_pool,
                );
            }
            if next_len < MAX_EXACT_LEN && model.has_exact_continuation(&syls[..next_len]) {
                dfs(
                    model,
                    dag,
                    user,
                    cfg,
                    start,
                    alt.end,
                    next_len,
                    next_units,
                    0,
                    false,
                    next_crossed,
                    alt_count + 1,
                    next_sum,
                    next_max,
                    mixed_buf,
                    spans_to,
                    oov_pool,
                );
            }
        }
    }

    let init_units = [DagEdgeKind::Abbrev(0); 6];
    for start in 0..dag.len {
        dfs(
            model,
            dag,
            user,
            cfg,
            start,
            start,
            0,
            init_units,
            0,
            false,
            false,
            0,
            0.0,
            0.0,
            &mut mixed_buf,
            &mut spans_to,
            &mut oov_pool,
        );
    }
    (spans_to, oov_pool)
}

/// Pushes up to `max_keep` of `entries` (plus protected function words and user / domain boosted
/// words beyond that) as spans. `alt` marks fuzzy / typo spans: they never offer protected
/// function words, so an alternative reading cannot take a function-word slot.
#[allow(clippy::too_many_arguments)]
fn push_spans(
    model: &Model,
    entries: &[LexEntry],
    user_matches: &[ActiveKeyMatch],
    max_keep: usize,
    start: usize,
    end: usize,
    abbrev_count: u8,
    pron: SpanPron,
    cs_ai_boost_enabled: bool,
    alt: bool,
    penalty: f32,
    out: &mut Vec<SpanEdge>,
) {
    if entries.is_empty() {
        return;
    }
    let boost_for = |word_id: u32| -> f32 {
        for m in user_matches {
            if m.model_word_id == Some(word_id) {
                return m.boost;
            }
        }
        0.0
    };
    let domain_for = |word_id: u32| -> f32 {
        if cs_ai_boost_enabled && abbrev_count == 0 {
            model.cs_ai_boost(word_id)
        } else {
            0.0
        }
    };
    let head = max_keep.min(entries.len());
    for e in &entries[..head] {
        if alt && model.is_protected_function_word(e.word_id) {
            continue;
        }
        out.push(SpanEdge {
            start,
            word: SpanWord::Model(e.word_id),
            reading_logp: e.reading_logp,
            abbrev_count,
            pron,
            user_boost: boost_for(e.word_id),
            domain_boost: domain_for(e.word_id),
            penalty,
        });
    }
    let check_fn = end - start <= 6 && !alt;
    if check_fn || !user_matches.is_empty() || (cs_ai_boost_enabled && abbrev_count == 0) {
        for e in &entries[head..] {
            let user_boost = boost_for(e.word_id);
            let domain_boost = domain_for(e.word_id);
            let is_prot_fn = check_fn && model.is_protected_function_word(e.word_id);
            if user_boost > 0.0 || is_prot_fn || domain_boost > 0.0 {
                if alt && model.is_protected_function_word(e.word_id) {
                    continue;
                }
                out.push(SpanEdge {
                    start,
                    word: SpanWord::Model(e.word_id),
                    reading_logp: e.reading_logp,
                    abbrev_count,
                    pron,
                    user_boost,
                    domain_boost,
                    penalty,
                });
            }
        }
    }
}
fn prune_beam(
    model: &Model,
    oov_pool: &[String],
    nodes: &mut Vec<BackNode>,
    raw: &mut [RawHyp],
    scratch: &mut BeamScratch,
    beam_width: usize,
    max_per_state: usize,
) -> Vec<Hypothesis> {
    if max_per_state == 0 || beam_width == 0 || raw.is_empty() {
        return Vec::new();
    }

    // Group by (h1, h2) keeping up to `max_per_state` distinct texts per LM state. The original
    // position is the last key, so this unstable sort reproduces the former stable sort exactly
    // without its merge buffer.
    for (i, rh) in raw.iter_mut().enumerate() {
        rh.seq = i as u32;
    }
    raw.sort_unstable_by(|a, b| {
        (a.h1, a.h2)
            .cmp(&(b.h1, b.h2))
            .then_with(|| b.total_score().total_cmp(&a.total_score()))
            .then(a.seq.cmp(&b.seq))
    });

    scratch.kept_raw.clear();
    let mut cur_state: Option<(u32, u32)> = None;
    let mut state_count = 0usize;
    let mut group_first: Option<RawHyp> = None;
    let mut materialized_slots = 0usize;

    for &rh in raw.iter() {
        let state = (rh.h1, rh.h2);
        if cur_state != Some(state) {
            cur_state = Some(state);
            state_count = 1;
            group_first = Some(rh);
            materialized_slots = 0;
            scratch.kept_raw.push(rh);
            continue;
        }
        if state_count >= max_per_state {
            continue;
        }
        if materialized_slots == 0 {
            if scratch.text_slots.is_empty() {
                scratch.text_slots.push(String::with_capacity(32));
            }
            let first = group_first.unwrap();
            materialize_chain(
                nodes,
                first.parent_node,
                Some(first.word),
                model,
                oov_pool,
                &mut scratch.rev_buf,
                &mut scratch.text_slots[0],
            );
            materialized_slots = 1;
        }
        materialize_chain(
            nodes,
            rh.parent_node,
            Some(rh.word),
            model,
            oov_pool,
            &mut scratch.rev_buf,
            &mut scratch.cmp_buf,
        );
        if scratch.text_slots[..materialized_slots]
            .iter()
            .any(|t| t == &scratch.cmp_buf)
        {
            continue;
        }
        state_count += 1;
        scratch.kept_raw.push(rh);
        if state_count < max_per_state {
            if scratch.text_slots.len() <= materialized_slots {
                scratch.text_slots.push(String::with_capacity(32));
            }
            std::mem::swap(&mut scratch.text_slots[materialized_slots], &mut scratch.cmp_buf);
            materialized_slots += 1;
        }
    }

    // Best `beam_width` by score. `kept_raw` is ordered by (state, -score, seq), so for equal
    // scores (h1, h2, seq) reproduces the former stable sort; select first, then order only the
    // survivors.
    let by_score = |a: &RawHyp, b: &RawHyp| {
        b.total_score()
            .total_cmp(&a.total_score())
            .then((a.h1, a.h2, a.seq).cmp(&(b.h1, b.h2, b.seq)))
    };
    if scratch.kept_raw.len() > beam_width {
        scratch.kept_raw.select_nth_unstable_by(beam_width - 1, by_score);
        scratch.kept_raw.truncate(beam_width);
    }
    scratch.kept_raw.sort_unstable_by(by_score);

    let mut kept = Vec::with_capacity(scratch.kept_raw.len());
    for &rh in &scratch.kept_raw {
        let node_idx = nodes.len() as u32;
        nodes.push(BackNode {
            parent: rh.parent_node,
            word: rh.word,
            start: rh.span_start,
            end: rh.span_end,
            pron: rh.pron,
        });
        let (tri_start, tri_end, bg_bow) = model.trigram_meta(rh.h1, rh.h2);
        kept.push(Hypothesis {
            lm_score: rh.lm_score,
            acoustic_score: rh.acoustic_score,
            user_score: rh.user_score,
            has_oov: rh.has_oov,
            h2: rh.h2,
            tri_start,
            tri_end,
            bg_bow,
            node_idx,
        });
    }
    kept.sort_unstable_by_key(|h| h.h2);
    kept
}
