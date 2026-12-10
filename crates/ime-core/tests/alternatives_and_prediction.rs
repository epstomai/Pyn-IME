//! Fuzzy pinyin, typo correction and next-word prediction on the real model
//! (`models/ime_model.bin` + `models/reranker.bin`). Skipped when the models are absent.

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::OnceLock;
use std::time::Instant;

use ime_core::decoder::{
    decode_rich_with_user, decode_with_user, predict_next_words, DecoderConfig,
};
use ime_core::{FuzzyRules, LearnConfig, Model, Reranker, UserMemory};

struct Models {
    model: Model,
    reranker: Reranker,
}

fn models() -> Option<&'static Models> {
    static MODELS: OnceLock<Option<Models>> = OnceLock::new();
    MODELS
        .get_or_init(|| {
            let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../models");
            let (model, reranker) = (dir.join("ime_model.bin"), dir.join("reranker.bin"));
            if !model.is_file() || !reranker.is_file() {
                return None;
            }
            Some(Models {
                model: Model::load(&model).expect("load model"),
                reranker: Reranker::load(&reranker).expect("load reranker"),
            })
        })
        .as_ref()
}

fn config(fuzzy_rules: FuzzyRules, typo_correction_enabled: bool) -> DecoderConfig {
    DecoderConfig {
        fuzzy_rules,
        typo_correction_enabled,
        ..DecoderConfig::default()
    }
}

fn candidates(m: &Models, keys: &str, cfg: &DecoderConfig) -> Vec<String> {
    decode_with_user(&m.model, Some(&m.reranker), None, keys, "", 10, cfg).candidates
}

fn top1(m: &Models, keys: &str, cfg: &DecoderConfig) -> String {
    candidates(m, keys, cfg)
        .into_iter()
        .next()
        .unwrap_or_default()
}

fn top1_rich(m: &Models, keys: &str, cfg: &DecoderConfig) -> String {
    decode_rich_with_user(&m.model, Some(&m.reranker), None, keys, "", 10, cfg)
        .items
        .into_iter()
        .next()
        .map(|c| c.text)
        .unwrap_or_default()
}

fn is_hanzi(text: &str) -> bool {
    !text.is_empty() && text.chars().all(|c| ('\u{4e00}'..='\u{9fff}').contains(&c))
}

#[test]
fn fuzzy_pinyin_reads_confused_syllables() {
    let Some(m) = models() else { return };
    let off = DecoderConfig::default();
    let on = config(FuzzyRules::ALL, false);
    for (keys, want) in [
        ("zongguo", "中国"),
        ("zidao", "知道"),
        ("sijian", "时间"),
        ("mintian", "明天"),
        ("banmang", "帮忙"),
        ("funan", "湖南"),
        ("lenao", "热闹"),
        ("piaolian", "漂亮"),
        ("shuanfang", "双方"),
    ] {
        assert_ne!(top1(m, keys, &off), want, "fuzzy off: {keys}");
        assert_eq!(top1(m, keys, &on), want, "plain: {keys}");
        assert_eq!(top1_rich(m, keys, &on), want, "rich: {keys}");
    }
    // Only the enabled rules apply.
    let z_zh = config(FuzzyRules::from_ids(["z_zh"]), false);
    assert_eq!(top1(m, "zongguo", &z_zh), "中国");
    assert_ne!(top1(m, "mintian", &z_zh), "明天");
    // The rich decoder shows the typed keys, segmented.
    let rich = decode_rich_with_user(&m.model, Some(&m.reranker), None, "zongguo", "", 10, &on);
    assert_eq!(rich.segmented_preedit, "zong'guo");
}

#[test]
fn fuzzy_pinyin_keeps_exact_pinyin_first() {
    let Some(m) = models() else { return };
    let off = DecoderConfig::default();
    let on = config(FuzzyRules::ALL, false);
    for keys in [
        "zhongguo", "zisi", "zhishi", "sishi", "shishi", "hujian", "fujian", "lvren", "nvren",
        "zhonghe", "zonghe", "renmin", "renming", "si", "shi", "zhai", "zai", "lan", "nan",
    ] {
        assert_eq!(top1(m, keys, &on), top1(m, keys, &off), "{keys}");
        assert_eq!(
            top1_rich(m, keys, &on),
            top1_rich(m, keys, &off),
            "rich {keys}"
        );
    }
}

#[test]
fn alternatives_leave_abbreviations_separators_and_partial_syllables_alone() {
    let Some(m) = models() else { return };
    let all = config(FuzzyRules::ALL, true);
    for (keys, want) in [
        ("bjdx", "北京大学"),
        ("zgrm", "中国人民"),
        ("rgzn", "人工智能"),
        ("zhongg", "中国"),
        ("mingtj", "明天见"),
        ("xiexn", "谢谢你"),
        ("beijingdx", "北京大学"),
        ("xi'an", "西安"),
        ("celue", "策略"),
        ("nuedai", "虐待"),
    ] {
        assert_eq!(top1(m, keys, &all), want, "plain: {keys}");
        assert_eq!(top1_rich(m, keys, &all), want, "rich: {keys}");
    }
}

#[test]
fn typo_correction_fixes_common_slips() {
    let Some(m) = models() else { return };
    let off = DecoderConfig::default();
    let typo = config(FuzzyRules::NONE, true);
    for (keys, want) in [
        ("zhognguo", "中国"),
        ("nihoa", "你好"),
        ("xeuxi", "学习"),
        ("gognzuo", "工作"),
        ("shoujo", "手机"),
        ("zhngguo", "中国"),
        ("pengyuo", "朋友"),
    ] {
        assert_ne!(top1(m, keys, &off), want, "typo off: {keys}");
        assert_eq!(top1(m, keys, &typo), want, "plain: {keys}");
        assert_eq!(top1_rich(m, keys, &typo), want, "rich: {keys}");
    }
    let rich = decode_rich_with_user(&m.model, Some(&m.reranker), None, "zhognguo", "", 10, &typo);
    assert_eq!(rich.segmented_preedit, "zhogn'guo");
    // Clean pinyin is never "corrected".
    for keys in ["zhongguo", "nihao", "women", "xiansheng", "daan", "fangan"] {
        assert_eq!(top1(m, keys, &typo), top1(m, keys, &off), "{keys}");
    }
    // English typed in the rich decoder is still recognised as such.
    for keys in ["python", "github", "chrome"] {
        assert!(!is_hanzi(&top1_rich(m, keys, &typo)), "{keys}");
    }
}

#[test]
fn predict_next_words_offers_clean_continuations_quickly() {
    let Some(m) = models() else { return };
    for ctx in ["今天天气", "我们一起", "谢谢", "中国", "机器学习", "我想"] {
        let words = predict_next_words(&m.model, ctx, None, 6);
        assert!(!words.is_empty() && words.len() <= 6, "{ctx}: {words:?}");
        let mut seen = HashSet::new();
        for w in &words {
            assert!(seen.insert(w.as_str()), "duplicate {w} after {ctx}");
            assert!(is_hanzi(w), "{w} after {ctx}");
            assert!(
                !(w.chars().count() == 1 && "的了吗呢吧啊着过".contains(w.as_str())),
                "{w}"
            );
        }
    }
    assert!(predict_next_words(&m.model, "中国", None, 8)
        .iter()
        .any(|w| w == "人民"));
    assert!(predict_next_words(&m.model, "", None, 6).is_empty());
    assert!(predict_next_words(&m.model, "你好。", None, 6).is_empty());
    assert!(predict_next_words(&m.model, "谢谢", None, 0).is_empty());
    if !cfg!(debug_assertions) {
        let started = Instant::now();
        for _ in 0..200 {
            predict_next_words(&m.model, "我的", None, 8);
        }
        let ms = started.elapsed().as_secs_f64() * 1000.0 / 200.0;
        assert!(ms < 3.0, "{ms:.3} ms per call");
    }
}

#[test]
fn predict_next_words_adds_learned_continuations() {
    let Some(m) = models() else { return };
    let ctx = "我们一起";
    let rank = |words: &[String]| words.iter().position(|w| w == "吃饭");
    let before = predict_next_words(&m.model, ctx, None, 8);
    let mut user = UserMemory::new(LearnConfig::default());
    for _ in 0..4 {
        user.record_commit(&m.model, "chifan", "吃饭", ctx, None, None);
    }
    let after = predict_next_words(&m.model, ctx, Some(&user), 8);
    let before_rank = rank(&before).unwrap_or(usize::MAX);
    let after_rank = rank(&after).unwrap_or(usize::MAX);
    assert!(
        after_rank <= 1 && after_rank < before_rank,
        "before {before:?}, after {after:?}"
    );
}
