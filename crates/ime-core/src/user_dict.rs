//! Zero-dependency guarded incremental user learning and anti-pollution memory.
//!
//! Design principles:
//! - Strict gating (G1-G5): single characters, abbreviations, pronunciation mismatches,
//!   protected function-word slot substitutions, and already-top-1 base predictions are never inflated.
//! - Confirm-before-promote: new preferences stay in staging until confirmed cleanly
//!   (`min_confirm_count`, raised by recent `undo()` strikes). A strike's weight halves every
//!   `undo_strike_half_life` steps, and all strikes are forgiven once the word is confirmed past
//!   the raised bar.
//! - Self-healing & time decay: selecting the base prediction decays conflicting user overrides,
//!   and unused boosts decay smoothly with a configurable step half-life.
//! - Exact rollback + negative feedback: `LearnDelta` restores every mutation from `commit()`
//!   while subtracting `undo_demote_step` and adding an undo strike.

use std::collections::HashMap;
use std::fs::File;
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::model::{is_hanzi, Model, FIRST_REAL_WORD_ID, NONE_ID};
use crate::pinyin::{build_dag, pack_exact, syllable_id, syllable_str, DagEdgeKind, SyllableId};

pub const USER_DICT_MAGIC: &str = "# IMEUSR01";

/// Once its count is gone, an entry is dropped when its undo strikes weigh less than this.
const FADED_STRIKE_WEIGHT: f32 = 0.05;

/// A staged new word is not offered for one-key confirmation while its strikes weigh this much.
const STAGED_STRIKE_WEIGHT: f32 = 0.5;

/// Source of process-unique dictionary epochs (see [`LearnDelta`]).
static NEXT_DICT_EPOCH: AtomicU64 = AtomicU64::new(1);

fn next_dict_epoch() -> u64 {
    NEXT_DICT_EPOCH.fetch_add(1, Ordering::Relaxed)
}

pub(crate) const PROTECTED_FUNCTION_WORDS: &[&str] = &[
    "的", "得", "地", "了", "着", "过", "吗", "呢", "吧", "啊", "呀", "啦", "嘛", "哦", "么",
];

const PROTECTED_FUNCTION_SYLLABLES: &[&str] = &[
    "de", "le", "zhe", "guo", "ma", "ne", "ba", "a", "ya", "la", "o", "me",
];

const COMPOSE_STOP_CHARS: &[char] = &[
    '我', '你', '他', '她', '它', '这', '那', '是', '不', '在', '有', '就', '也', '都', '和', '与',
    '把', '被', '让', '给',
];

#[inline]
pub(crate) fn is_protected_function_char(ch: char) -> bool {
    let mut buf = [0u8; 4];
    let s: &str = ch.encode_utf8(&mut buf);
    PROTECTED_FUNCTION_WORDS.contains(&s)
}

/// True only when `(ch, syl)` is an actual protected function-word reading (e.g. `地/de`,
/// `了/le`, `着/zhe`), avoiding false positives on content-word homographs like `地/di`
/// (`质地`/`时之笛`), `了/liao` (`了解`), or `着/zhao` (`着火`).
#[inline]
fn is_protected_function_reading(ch: char, syl: SyllableId) -> bool {
    match (ch, syllable_str(syl)) {
        ('的' | '得' | '地', "de")
        | ('了', "le")
        | ('着', "zhe")
        | ('过', "guo")
        | ('吗' | '嘛', "ma")
        | ('呢', "ne")
        | ('吧', "ba")
        | ('啊', "a")
        | ('呀', "ya")
        | ('啦', "la")
        | ('哦', "o")
        | ('么', "me") => true,
        _ => false,
    }
}

#[inline]
fn is_protected_function_syllable(syl: SyllableId) -> bool {
    PROTECTED_FUNCTION_SYLLABLES.contains(&syllable_str(syl))
}

#[derive(Debug, Clone, Copy)]
pub struct LearnConfig {
    pub enabled: bool,
    pub min_confirm_count: f32,
    pub min_bigram_confirm: f32,
    pub min_english_confirm: f32,
    pub vocab_base_boost: f32,
    pub vocab_log_slope: f32,
    pub max_vocab_boost: f32,
    pub oov_base_boost: f32,
    pub oov_log_slope: f32,
    pub max_oov_boost: f32,
    pub bigram_base_boost: f32,
    pub bigram_log_slope: f32,
    pub max_bigram_boost: f32,
    pub decay_half_life: f32,
    pub undo_demote_step: f32,
    pub undo_strike_penalty: f32,
    /// Steps after the latest undo for the strikes' weight (raised confirmation bar, hidden
    /// staged suggestion) to halve.
    pub undo_strike_half_life: f32,
    pub max_words: usize,
    pub max_bigrams: usize,
    pub max_english_words: usize,
}

impl Default for LearnConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            min_confirm_count: 1.5,
            min_bigram_confirm: 1.5,
            min_english_confirm: 1.5,
            vocab_base_boost: 4.5,
            vocab_log_slope: 1.0,
            max_vocab_boost: 7.0,
            oov_base_boost: 5.0,
            oov_log_slope: 1.0,
            max_oov_boost: 7.5,
            bigram_base_boost: 1.2,
            bigram_log_slope: 0.6,
            max_bigram_boost: 2.5,
            decay_half_life: 8000.0,
            undo_demote_step: 1.5,
            undo_strike_penalty: 1.0,
            undo_strike_half_life: 2000.0,
            max_words: 8192,
            max_bigrams: 16384,
            max_english_words: 2048,
        }
    }
}

#[derive(Debug, Clone)]
pub struct UserWordEntry {
    pub word: String,
    pub packed_key: u64,
    pub syllables: Vec<SyllableId>,
    pub is_oov: bool,
    pub model_word_id: Option<u32>,
    pub count: f32,
    pub last_step: u64,
    pub undo_strikes: u32,
    /// Step of the latest undo strike (strikes fade from there).
    pub strike_step: u64,
}

#[derive(Debug, Clone)]
pub struct UserBigramEntry {
    pub prev_word: String,
    pub word: String,
    pub prev_word_id: Option<u32>,
    pub count: f32,
    pub last_step: u64,
}

#[derive(Debug, Clone)]
pub struct UserEnglishEntry {
    pub word: String,
    pub lower: String,
    pub count: f32,
    pub last_step: u64,
    pub undo_strikes: u32,
    /// Step of the latest undo strike (strikes fade from there).
    pub strike_step: u64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct UserStats {
    pub total_steps: u64,
    pub active_vocab_words: usize,
    pub active_oov_words: usize,
    pub active_english_words: usize,
    pub staged_words: usize,
    pub active_bigrams: usize,
}

#[derive(Debug, Clone)]
pub struct ActiveKeyMatch {
    pub word: String,
    pub model_word_id: Option<u32>,
    pub boost: f32,
    pub is_oov: bool,
}

#[derive(Debug, Clone)]
pub struct WordChange {
    pub key: (u64, String),
    pub prev_entry: Option<UserWordEntry>,
    pub syllables: Vec<SyllableId>,
    pub is_oov: bool,
    pub model_word_id: Option<u32>,
    pub eligible_non_base: bool,
}

#[derive(Debug, Clone)]
pub struct EnglishChange {
    pub lower: String,
    pub prev_entry: Option<UserEnglishEntry>,
}

#[derive(Debug, Clone, Default)]
pub struct LearnDelta {
    pub prev_step: u64,
    pub word_change: Option<WordChange>,
    pub self_heal_change: Option<((u64, String), Option<UserWordEntry>)>,
    pub bigram_change: Option<((u32, String), Option<UserBigramEntry>)>,
    pub flushed_compose_change: Option<((u64, String), Option<UserWordEntry>)>,
    pub english_change: Option<EnglishChange>,
    pub prev_compose_run: Vec<(String, String)>,
    /// Epoch of the memory the commit was recorded in; `None` when it recorded nothing (learning
    /// off or paused). `undo_commit` ignores deltas from another epoch, so undoing after `clear`,
    /// `forget_word`, `import_from` or a reload never brings removed entries back.
    origin: Option<u64>,
}

#[derive(Debug, Clone)]
pub struct UserMemory {
    config: LearnConfig,
    step: u64,
    words: HashMap<(u64, String), UserWordEntry>,
    by_key: HashMap<u64, Vec<String>>,
    bigrams: HashMap<u32, Vec<UserBigramEntry>>,
    bigram_total: usize,
    english_words: HashMap<String, UserEnglishEntry>,
    compose_run: Vec<(String, String)>,
    /// Keep using learned entries but record nothing new (`set_recording_paused`).
    recording_paused: bool,
    /// Changes whenever entries are removed or replaced outside of learning (see [`LearnDelta`]).
    epoch: u64,
}

/// What kind of learned entry a [`UserWordView`] describes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum UserWordKind {
    /// A dictionary word the user picks often (boosted model word).
    Phrase,
    /// A word the user composed that the model does not know.
    NewWord,
    /// A learned English word.
    English,
}

impl UserWordKind {
    /// Stable wire id: `phrase`, `new_word`, `english`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Phrase => "phrase",
            Self::NewWord => "new_word",
            Self::English => "english",
        }
    }
}

/// Read-only view of one learned entry for dictionary-management UIs.
#[derive(Debug, Clone, PartialEq)]
pub struct UserWordView {
    pub kind: UserWordKind,
    pub text: String,
    /// Space-separated syllables (`ce lve`) for Chinese entries; empty for English.
    pub pinyin: String,
    /// Decayed usage count.
    pub count: f32,
    /// Whether the entry currently affects ranking (confirmed and not decayed away).
    pub active: bool,
    /// Learning step of the last use (larger = more recent).
    pub last_step: u64,
}

/// Outcome of [`UserMemory::import_from`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ImportReport {
    /// Entries that did not exist before.
    pub added: usize,
    /// Entries merged into an existing one.
    pub merged: usize,
    /// Lines that could not be used (malformed, unknown reading, ...).
    pub skipped: usize,
}

impl Default for UserMemory {
    fn default() -> Self {
        Self::new(LearnConfig::default())
    }
}

impl UserMemory {
    pub fn new(config: LearnConfig) -> Self {
        Self {
            config,
            step: 0,
            words: HashMap::new(),
            by_key: HashMap::new(),
            bigrams: HashMap::new(),
            bigram_total: 0,
            english_words: HashMap::new(),
            compose_run: Vec::new(),
            recording_paused: false,
            epoch: next_dict_epoch(),
        }
    }

    pub fn config(&self) -> LearnConfig {
        self.config
    }

    pub fn set_config(&mut self, config: LearnConfig) {
        self.config = config;
    }

    pub fn set_enabled(&mut self, enabled: bool) {
        self.config.enabled = enabled;
    }

    /// Pauses recording: learned entries keep affecting ranking, but `record_commit` and
    /// `flush_compose_run` change nothing (privacy mode, "暂停学习").
    pub fn set_recording_paused(&mut self, paused: bool) {
        self.recording_paused = paused;
        if paused {
            self.compose_run.clear();
        }
    }

    pub fn recording_paused(&self) -> bool {
        self.recording_paused
    }

    /// All learned words and English words (not bigrams), most recently used first (ties: higher
    /// count, then text). Staged entries are included with `active == false`; entries whose count
    /// is gone (only an undo strike is left) are not. `active` describes the entry itself and does
    /// not look at the global learning switch.
    pub fn list_words(&self) -> Vec<UserWordView> {
        let mut rows = Vec::with_capacity(self.words.len() + self.english_words.len());
        for entry in self.words.values() {
            if entry.count <= 0.0 {
                continue;
            }
            let pinyin: Vec<&str> = entry.syllables.iter().map(|&id| syllable_str(id)).collect();
            rows.push(UserWordView {
                kind: if entry.is_oov {
                    UserWordKind::NewWord
                } else {
                    UserWordKind::Phrase
                },
                text: entry.word.clone(),
                pinyin: pinyin.join(" "),
                count: self.decayed_count(entry.count, entry.last_step),
                active: self.word_boost(entry) > 0.0,
                last_step: entry.last_step,
            });
        }
        for entry in self.english_words.values() {
            if entry.count <= 0.0 {
                continue;
            }
            let count = self.decayed_count(entry.count, entry.last_step);
            rows.push(UserWordView {
                kind: UserWordKind::English,
                text: entry.word.clone(),
                pinyin: String::new(),
                count,
                active: count >= self.effective_english_threshold(entry),
                last_step: entry.last_step,
            });
        }
        rows.sort_by(|a, b| {
            b.last_step
                .cmp(&a.last_step)
                .then_with(|| b.count.total_cmp(&a.count))
                .then_with(|| a.text.cmp(&b.text))
                .then_with(|| a.pinyin.cmp(&b.pinyin))
        });
        rows
    }

    /// Forgets every entry whose text equals `text` (all readings; English matched
    /// case-insensitively), including undo strikes, and the bigrams that use it as the previous
    /// or the next word. Returns the number of removed entries. The word can be learned again.
    pub fn forget_word(&mut self, text: &str) -> usize {
        let text = text.trim();
        if text.is_empty() {
            return 0;
        }
        let word_keys: Vec<(u64, String)> =
            self.words.keys().filter(|key| key.1 == text).cloned().collect();
        for key in &word_keys {
            self.remove_word_entry(key);
        }
        let mut removed = word_keys.len();
        if self.english_words.remove(&text.to_ascii_lowercase()).is_some() {
            removed += 1;
        }
        let mut removed_bigrams = 0usize;
        self.bigrams.retain(|_, bucket| {
            let before = bucket.len();
            bucket.retain(|e| {
                !e.prev_word.eq_ignore_ascii_case(text) && !e.word.eq_ignore_ascii_case(text)
            });
            removed_bigrams += before - bucket.len();
            !bucket.is_empty()
        });
        self.bigram_total = self.bigram_total.saturating_sub(removed_bigrams);
        removed += removed_bigrams;
        if removed > 0 {
            // A pending run could assemble the word again, and pending undos must not restore it.
            self.compose_run.clear();
            self.epoch = next_dict_epoch();
        }
        removed
    }

    /// Writes the dictionary to `path` in the `save` format (re-importable with `import_from`).
    pub fn export_to(&self, path: &Path) -> io::Result<()> {
        self.save(path)
    }

    /// Merges a file written by `save` / `export_to` into this memory.
    ///
    /// - Reading is as tolerant as `load`: BOM, CRLF; lines that are not UTF-8, malformed or not
    ///   usable with this model (unknown reading, guarded word, ...) count as `skipped`. A missing
    ///   file or a wrong header is an error and changes nothing.
    /// - Ages are kept: each entry's last use is moved from the file's `step=` clock onto ours
    ///   (an age older than our whole history is folded into the count), so imported entries
    ///   decay as they would have in the source. An empty memory adopts the file's clock, which
    ///   makes export + import exact.
    /// - An existing entry keeps the larger of the two decayed counts, stamped with the more
    ///   recent last use, and the heavier undo strikes: importing the same file twice changes
    ///   nothing, and history both dictionaries share is not counted twice.
    /// - `added` / `merged` count what `list_words` shows (words and English words); bigrams and
    ///   strike-only entries are merged silently. Capacity limits apply as for learning: imported
    ///   words that are evicted right away count as `skipped`.
    pub fn import_from(&mut self, path: &Path, model: &Model) -> io::Result<ImportReport> {
        let data = std::fs::read(path)?;
        let (file_step, raw_lines) = split_dict_file(&data)?;
        let mut report = ImportReport::default();
        let mut lines = Vec::new();
        for raw in raw_lines {
            let Ok(line) = std::str::from_utf8(raw) else {
                report.skipped += 1;
                continue;
            };
            match parse_dict_line(line, model) {
                DictLine::Ignored => {}
                DictLine::Invalid => report.skipped += 1,
                parsed => lines.push(parsed),
            }
        }
        if lines.is_empty() {
            return Ok(report);
        }

        // A missing or stale `step=` falls back to the newest entry of the file.
        let newest = lines.iter().map(DictLine::newest_step).max().unwrap_or(0);
        let file_now = file_step.unwrap_or(0).max(newest);
        if self.is_empty() {
            self.step = self.step.max(file_now);
        }
        let now = self.step;
        let half_life = self.config.decay_half_life;
        let strike_half_life = self.config.undo_strike_half_life;

        let mut added_words: Vec<(u64, String)> = Vec::new();
        let mut merged_words: Vec<(u64, String)> = Vec::new();
        let mut added_english: Vec<String> = Vec::new();
        let mut merged_english: Vec<String> = Vec::new();
        for line in lines {
            match line {
                DictLine::Word(mut entry) => {
                    (entry.count, entry.last_step) =
                        rebase_count(entry.count, entry.last_step, file_now, now, half_life);
                    (entry.undo_strikes, entry.strike_step) = rebase_strikes(
                        entry.undo_strikes,
                        entry.strike_step,
                        file_now,
                        now,
                        strike_half_life,
                    );
                    let key = (entry.packed_key, entry.word.clone());
                    let visible = entry.count > 0.0;
                    let was_visible = if let Some(local) = self.words.get_mut(&key) {
                        let was_visible = local.count > 0.0;
                        (local.count, local.last_step) = merge_count(
                            (local.count, local.last_step),
                            (entry.count, entry.last_step),
                            now,
                            half_life,
                        );
                        (local.undo_strikes, local.strike_step) = merge_strikes(
                            (local.undo_strikes, local.strike_step),
                            (entry.undo_strikes, entry.strike_step),
                            now,
                            strike_half_life,
                        );
                        was_visible
                    } else {
                        self.insert_word_entry(key.clone(), entry);
                        false
                    };
                    if visible && was_visible {
                        report.merged += 1;
                        merged_words.push(key);
                    } else if visible {
                        report.added += 1;
                        added_words.push(key);
                    }
                }
                DictLine::English(mut entry) => {
                    (entry.count, entry.last_step) =
                        rebase_count(entry.count, entry.last_step, file_now, now, half_life);
                    (entry.undo_strikes, entry.strike_step) = rebase_strikes(
                        entry.undo_strikes,
                        entry.strike_step,
                        file_now,
                        now,
                        strike_half_life,
                    );
                    let key = entry.lower.clone();
                    let visible = entry.count > 0.0;
                    let was_visible = if let Some(local) = self.english_words.get_mut(&key) {
                        let was_visible = local.count > 0.0;
                        (local.count, local.last_step) = merge_count(
                            (local.count, local.last_step),
                            (entry.count, entry.last_step),
                            now,
                            half_life,
                        );
                        (local.undo_strikes, local.strike_step) = merge_strikes(
                            (local.undo_strikes, local.strike_step),
                            (entry.undo_strikes, entry.strike_step),
                            now,
                            strike_half_life,
                        );
                        // Same casing rule as learning: a spelling with capitals wins.
                        if entry.word.bytes().any(|b| b.is_ascii_uppercase())
                            && !local.word.bytes().any(|b| b.is_ascii_uppercase())
                        {
                            local.word = entry.word;
                        }
                        was_visible
                    } else {
                        self.english_words.insert(key.clone(), entry);
                        false
                    };
                    if visible && was_visible {
                        report.merged += 1;
                        merged_english.push(key);
                    } else if visible {
                        report.added += 1;
                        added_english.push(key);
                    }
                }
                DictLine::Bigram(prev_id, mut entry) => {
                    (entry.count, entry.last_step) =
                        rebase_count(entry.count, entry.last_step, file_now, now, half_life);
                    let local = self
                        .bigrams
                        .get_mut(&prev_id)
                        .and_then(|bucket| bucket.iter_mut().find(|e| e.word == entry.word));
                    if let Some(local) = local {
                        (local.count, local.last_step) = merge_count(
                            (local.count, local.last_step),
                            (entry.count, entry.last_step),
                            now,
                            half_life,
                        );
                    } else {
                        self.insert_bigram_entry(prev_id, entry);
                    }
                }
                DictLine::Ignored | DictLine::Invalid => {}
            }
        }

        self.evict_words_if_needed();
        self.evict_bigrams_if_needed();
        self.evict_english_if_needed();
        let lost_added = added_words.iter().filter(|k| !self.words.contains_key(*k)).count()
            + added_english.iter().filter(|k| !self.english_words.contains_key(*k)).count();
        let lost_merged = merged_words.iter().filter(|k| !self.words.contains_key(*k)).count()
            + merged_english.iter().filter(|k| !self.english_words.contains_key(*k)).count();
        report.added -= lost_added;
        report.merged -= lost_merged;
        report.skipped += lost_added + lost_merged;
        // Pending undos were recorded against the old contents.
        self.epoch = next_dict_epoch();
        Ok(report)
    }

    pub fn is_empty(&self) -> bool {
        self.words.is_empty() && self.bigrams.is_empty() && self.english_words.is_empty()
    }

    pub fn clear(&mut self) {
        self.step = 0;
        self.words.clear();
        self.by_key.clear();
        self.bigrams.clear();
        self.bigram_total = 0;
        self.english_words.clear();
        self.compose_run.clear();
        self.epoch = next_dict_epoch();
    }

    #[inline]
    fn decayed_count(&self, count: f32, last_step: u64) -> f32 {
        decayed_count(count, last_step, self.step, self.config.decay_half_life)
    }

    #[inline]
    fn effective_threshold(&self, entry: &UserWordEntry) -> f32 {
        confirm_threshold(
            self.config.min_confirm_count,
            &self.config,
            entry.undo_strikes,
            entry.strike_step,
            self.step,
        )
    }

    #[inline]
    fn effective_english_threshold(&self, entry: &UserEnglishEntry) -> f32 {
        confirm_threshold(
            self.config.min_english_confirm,
            &self.config,
            entry.undo_strikes,
            entry.strike_step,
            self.step,
        )
    }

    #[inline]
    fn strike_weight(&self, strikes: u32, strike_step: u64) -> f32 {
        strike_weight(strikes, strike_step, self.step, self.config.undo_strike_half_life)
    }

    fn word_boost(&self, entry: &UserWordEntry) -> f32 {
        let eff = self.decayed_count(entry.count, entry.last_step);
        let thresh = self.effective_threshold(entry);
        if eff < thresh {
            return 0.0;
        }
        if entry.is_oov {
            (self.config.oov_base_boost + self.config.oov_log_slope * (eff - thresh + 1.0).ln())
                .min(self.config.max_oov_boost)
        } else {
            (self.config.vocab_base_boost
                + self.config.vocab_log_slope * (eff - thresh + 1.0).ln())
            .min(self.config.max_vocab_boost)
        }
    }

    fn bigram_boost(&self, entry: &UserBigramEntry) -> f32 {
        let eff = self.decayed_count(entry.count, entry.last_step);
        if eff < self.config.min_bigram_confirm {
            return 0.0;
        }
        (self.config.bigram_base_boost
            + self.config.bigram_log_slope * (eff - self.config.min_bigram_confirm + 1.0).ln())
        .min(self.config.max_bigram_boost)
    }

    pub fn active_entries_for_key(&self, packed_key: u64) -> Vec<ActiveKeyMatch> {
        if !self.config.enabled || self.words.is_empty() {
            return Vec::new();
        }
        let Some(word_list) = self.by_key.get(&packed_key) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for w in word_list {
            if let Some(entry) = self.words.get(&(packed_key, w.clone())) {
                let boost = self.word_boost(entry);
                if boost > 0.0 {
                    out.push(ActiveKeyMatch {
                        word: entry.word.clone(),
                        model_word_id: entry.model_word_id,
                        boost,
                        is_oov: entry.is_oov,
                    });
                }
            }
        }
        out
    }

    /// Returns staged (once-seen) OOV words for an exact full-input key so the decoder can
    /// surface them as non-top-1 (#2) candidates for one-key confirmation. Words with undo
    /// strikes are left out until the strikes have mostly faded.
    pub fn staged_oov_for_key(&self, packed_key: u64) -> Vec<String> {
        if !self.config.enabled || self.words.is_empty() {
            return Vec::new();
        }
        let Some(word_list) = self.by_key.get(&packed_key) else {
            return Vec::new();
        };
        let mut staged: Vec<(f32, u64, String)> = Vec::new();
        for w in word_list {
            if let Some(entry) = self.words.get(&(packed_key, w.clone())) {
                if !entry.is_oov
                    || self.strike_weight(entry.undo_strikes, entry.strike_step)
                        >= STAGED_STRIKE_WEIGHT
                {
                    continue;
                }
                let eff = self.decayed_count(entry.count, entry.last_step);
                let thresh = self.effective_threshold(entry);
                if eff >= 0.75 && eff < thresh {
                    staged.push((eff, entry.last_step, entry.word.clone()));
                }
            }
        }
        staged.sort_by(|a, b| {
            b.0.total_cmp(&a.0)
                .then_with(|| b.1.cmp(&a.1))
                .then_with(|| a.2.cmp(&b.2))
        });
        staged.into_iter().map(|(_, _, w)| w).collect()
    }

    pub fn active_bigram_boost(&self, prev_h2: u32, word: &str) -> f32 {
        if !self.config.enabled
            || self.bigrams.is_empty()
            || prev_h2 == NONE_ID
            || prev_h2 < FIRST_REAL_WORD_ID
        {
            return 0.0;
        }
        let Some(entries) = self.bigrams.get(&prev_h2) else {
            return 0.0;
        };
        for e in entries {
            if e.word == word {
                return self.bigram_boost(e);
            }
        }
        0.0
    }

    pub fn stats(&self) -> UserStats {
        let mut stats = UserStats {
            total_steps: self.step,
            ..UserStats::default()
        };
        for entry in self.words.values() {
            let boost = self.word_boost(entry);
            if boost > 0.0 {
                if entry.is_oov {
                    stats.active_oov_words += 1;
                } else {
                    stats.active_vocab_words += 1;
                }
            } else if entry.count > 0.0 {
                stats.staged_words += 1;
            }
        }
        for entry in self.english_words.values() {
            let eff = self.decayed_count(entry.count, entry.last_step);
            if eff >= self.effective_english_threshold(entry) {
                stats.active_english_words += 1;
            } else if entry.count > 0.0 {
                stats.staged_words += 1;
            }
        }
        for bucket in self.bigrams.values() {
            for e in bucket {
                if self.bigram_boost(e) > 0.0 {
                    stats.active_bigrams += 1;
                }
            }
        }
        stats
    }

    pub fn active_words_summary(&self) -> Vec<(String, f32, bool)> {
        if !self.config.enabled {
            return Vec::new();
        }
        let mut rows: Vec<(String, f32, bool)> = self
            .words
            .values()
            .filter_map(|e| {
                let b = self.word_boost(e);
                if b > 0.0 {
                    Some((e.word.clone(), b, e.is_oov))
                } else {
                    None
                }
            })
            .collect();
        rows.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        rows
    }

    pub fn active_english_words_summary(&self) -> Vec<(String, f32)> {
        if !self.config.enabled {
            return Vec::new();
        }
        let mut rows: Vec<(String, f32)> = self
            .english_words
            .values()
            .filter_map(|e| {
                let eff = self.decayed_count(e.count, e.last_step);
                if eff >= self.effective_english_threshold(e) {
                    Some((e.word.clone(), eff))
                } else {
                    None
                }
            })
            .collect();
        rows.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        rows
    }

    pub fn suggest_english_words(&self, raw_keys: &str, max_results: usize) -> Vec<String> {
        if !self.config.enabled
            || self.english_words.is_empty()
            || raw_keys.len() < 2
            || max_results == 0
            || !raw_keys.bytes().all(is_english_token_byte)
        {
            return Vec::new();
        }

        let bytes = raw_keys.as_bytes();
        let has_internal_upper = bytes[1..].iter().any(|b| b.is_ascii_uppercase());
        let has_lower = bytes.iter().any(|b| b.is_ascii_lowercase());
        let case_sensitive = has_internal_upper && has_lower;
        let lower_keys = raw_keys.to_ascii_lowercase();

        let mut scored: Vec<(bool, f32, u64, String)> = Vec::new();
        for entry in self.english_words.values() {
            let eff = self.decayed_count(entry.count, entry.last_step);
            if eff < self.effective_english_threshold(entry) {
                continue;
            }
            let matched = if case_sensitive {
                entry.word.starts_with(raw_keys)
            } else {
                entry.lower.starts_with(&lower_keys)
            };
            if !matched {
                continue;
            }
            let exact_lower = entry.lower == lower_keys;
            let styled = apply_learned_case_style(&entry.word, raw_keys);
            scored.push((exact_lower, eff, entry.last_step, styled));
        }

        scored.sort_by(|a, b| {
            b.0.cmp(&a.0)
                .then_with(|| b.1.total_cmp(&a.1))
                .then_with(|| b.2.cmp(&a.2))
                .then_with(|| a.3.len().cmp(&b.3.len()))
                .then_with(|| a.3.cmp(&b.3))
        });

        let mut out = Vec::with_capacity(max_results.min(scored.len()));
        for (_, _, _, word) in scored {
            if !out.contains(&word) {
                out.push(word);
                if out.len() >= max_results {
                    break;
                }
            }
        }
        out
    }

    pub fn flush_compose_run(&mut self, model: &Model) {
        if !self.config.enabled || self.recording_paused || self.compose_run.len() < 2 {
            self.compose_run.clear();
            return;
        }
        let _ = self.try_stage_compose_run(model);
        self.compose_run.clear();
    }

    pub fn record_commit(
        &mut self,
        model: &Model,
        keys: &str,
        text: &str,
        context_before: &str,
        base_top1: Option<&str>,
        current_top1: Option<&str>,
    ) -> LearnDelta {
        if !self.config.enabled || self.recording_paused {
            return LearnDelta::default();
        }

        let prev_step = self.step;
        let prev_compose_run = self.compose_run.clone();
        self.step = self.step.saturating_add(1);

        let mut delta = LearnDelta {
            prev_step,
            prev_compose_run,
            origin: Some(self.epoch),
            ..LearnDelta::default()
        };

        // G5: track short 1..=2 char exact-pinyin commits for cross-commit OOV assembly.
        // Treat stop characters and protected function-word readings as flush boundaries so
        // adjacent words like `我`/`在`/`的`/`了` flush the preceding OOV phrase cleanly instead
        // of merging into it and causing rejection.
        let text_chars: Vec<char> = text.chars().collect();
        let is_compose_piece = (1..=2).contains(&text_chars.len())
            && text_chars.iter().all(|&c| is_hanzi(c))
            && !text_chars.iter().any(|&c| COMPOSE_STOP_CHARS.contains(&c))
            && !keys.is_empty()
            && !is_piece_protected_function(model, keys, &text_chars)
            && build_dag(keys).exact_only;

        if is_compose_piece {
            let cur_len: usize = self
                .compose_run
                .iter()
                .map(|(_, t)| t.chars().count())
                .sum();
            if cur_len + text_chars.len() <= 4 {
                self.compose_run.push((keys.to_owned(), text.to_owned()));
            } else {
                if self.compose_run.len() >= 2 {
                    delta.flushed_compose_change = self.try_stage_compose_run(model);
                }
                self.compose_run.clear();
                self.compose_run.push((keys.to_owned(), text.to_owned()));
            }
        } else {
            if self.compose_run.len() >= 2 {
                delta.flushed_compose_change = self.try_stage_compose_run(model);
            }
            self.compose_run.clear();
        }

        if text.is_ascii() {
            if is_learnable_english(text) {
                let lower = text.to_ascii_lowercase();
                let prev_entry = self.english_words.get(&lower).cloned();
                delta.english_change = Some(EnglishChange {
                    lower: lower.clone(),
                    prev_entry,
                });
                self.increment_english_entry(lower, text, 1.0);
                self.evict_english_if_needed();
            }
            return delta;
        }

        // G1: only learn multi-char (2..=6) pure-Hanzi phrases; single chars are frozen.
        if !(2..=6).contains(&text_chars.len()) || !text_chars.iter().all(|&c| is_hanzi(c)) {
            return delta;
        }

        // G2: strict exact-syllable phonetic alignment (rejects abbrev and non-matching text).
        let Some(syls) = align_exact_syllables(model, keys, text) else {
            return delta;
        };
        let Some(packed_key) = pack_exact(&syls) else {
            return delta;
        };

        // G3a: never override or substitute a protected function-word slot relative to base top-1,
        // checking the aligned syllable so content-word homographs like `地/di` do not false-trigger.
        if let Some(base) = base_top1 {
            if has_protected_function_mismatch(base, &text_chars, &syls) {
                return delta;
            }
        }

        // G3b: OOV phrases containing a protected function-word reading are rejected unconditionally.
        let model_word_id = model.word_id(text);
        let is_oov = model_word_id.is_none();
        if is_oov
            && text_chars
                .iter()
                .zip(syls.iter())
                .any(|(&c, &s)| is_protected_function_reading(c, s))
        {
            return delta;
        }

        // G4: mistake-driven update — if base top-1 already won cleanly, do not inflate boosts;
        // if an earlier learned entry wrongly beat base top-1, softly self-heal (decay) it.
        if base_top1 == Some(text) {
            if let Some(cur) = current_top1 {
                if cur != text {
                    let heal_key = (packed_key, cur.to_owned());
                    if self.words.contains_key(&heal_key) {
                        let prev = self.words.get(&heal_key).cloned();
                        delta.self_heal_change = Some((heal_key.clone(), prev));
                        let now_step = self.step;
                        let half_life = self.config.decay_half_life;
                        let remove_it = if let Some(entry) = self.words.get_mut(&heal_key) {
                            let cur_cnt = decayed_count(entry.count, entry.last_step, now_step, half_life);
                            entry.count = (cur_cnt - 0.75).max(0.0);
                            entry.last_step = now_step;
                            entry.count <= 0.0 && entry.undo_strikes == 0
                        } else {
                            false
                        };
                        if remove_it {
                            self.remove_word_entry(&heal_key);
                        }
                    }
                }
            }
            return delta;
        }

        let word_key = (packed_key, text.to_owned());
        let prev_entry = self.words.get(&word_key).cloned();
        delta.word_change = Some(WordChange {
            key: word_key.clone(),
            prev_entry,
            syllables: syls.clone(),
            is_oov,
            model_word_id,
            eligible_non_base: true,
        });

        self.increment_word_entry(word_key, syls, is_oov, model_word_id, 1.0);
        self.evict_words_if_needed();

        // Context-conditioned bigram for clean 2+ char non-function preceding words.
        let prev_ctx = model.context_state(context_before);
        if prev_ctx.has_context && prev_ctx.h2 >= FIRST_REAL_WORD_ID && prev_ctx.h2 != NONE_ID {
            let prev_str = model.word_str(prev_ctx.h2);
            if prev_str.chars().count() >= 2 && !prev_str.chars().any(is_protected_function_char) {
                let bg_key = (prev_ctx.h2, text.to_owned());
                let prev_bg = self.find_bigram_entry(prev_ctx.h2, text).cloned();
                delta.bigram_change = Some((bg_key, prev_bg));
                self.increment_bigram_entry(prev_ctx.h2, prev_str.to_owned(), text.to_owned(), 1.0);
                self.evict_bigrams_if_needed();
            }
        }

        delta
    }

    pub fn undo_commit(&mut self, delta: LearnDelta) {
        if !self.config.enabled || delta.origin != Some(self.epoch) {
            return;
        }

        self.step = delta.prev_step;
        self.compose_run = delta.prev_compose_run;

        if let Some((key, prev_opt)) = delta.flushed_compose_change {
            self.restore_word_entry(key, prev_opt);
        }
        if let Some((bg_key, prev_opt)) = delta.bigram_change {
            self.restore_bigram_entry(bg_key, prev_opt);
        }
        if let Some((key, prev_opt)) = delta.self_heal_change {
            self.restore_word_entry(key, prev_opt);
        }
        if let Some(ec) = delta.english_change {
            let lower = ec.lower;
            match ec.prev_entry {
                Some(prev) => {
                    self.english_words.insert(lower.clone(), prev);
                }
                None => {
                    self.english_words.remove(&lower);
                }
            }
            let now_step = self.step;
            let half_life = self.config.decay_half_life;
            let strike_half_life = self.config.undo_strike_half_life;
            let demote = self.config.undo_demote_step;
            if let Some(entry) = self.english_words.get_mut(&lower) {
                let cur = decayed_count(entry.count, entry.last_step, now_step, half_life);
                entry.count = (cur - demote).max(0.0);
                entry.last_step = now_step;
                add_strike(
                    &mut entry.undo_strikes,
                    &mut entry.strike_step,
                    now_step,
                    strike_half_life,
                );
            } else {
                // Reconstruct minimal strike entry; wait until another clean commit sets casing,
                // or store `lower` as placeholder with count=0.0 until cleanly committed again.
                self.english_words.insert(
                    lower.clone(),
                    UserEnglishEntry {
                        word: lower.clone(),
                        lower,
                        count: 0.0,
                        last_step: now_step,
                        undo_strikes: 1,
                        strike_step: now_step,
                    },
                );
            }
        }
        if let Some(wc) = delta.word_change {
            let key = wc.key;
            self.restore_word_entry(key.clone(), wc.prev_entry);
            if wc.eligible_non_base {
                let now_step = self.step;
                let half_life = self.config.decay_half_life;
                let strike_half_life = self.config.undo_strike_half_life;
                let demote = self.config.undo_demote_step;
                if let Some(entry) = self.words.get_mut(&key) {
                    let cur = decayed_count(entry.count, entry.last_step, now_step, half_life);
                    entry.count = (cur - demote).max(0.0);
                    entry.last_step = now_step;
                    add_strike(
                        &mut entry.undo_strikes,
                        &mut entry.strike_step,
                        now_step,
                        strike_half_life,
                    );
                } else {
                    let strike_entry = UserWordEntry {
                        word: key.1.clone(),
                        packed_key: key.0,
                        syllables: wc.syllables,
                        is_oov: wc.is_oov,
                        model_word_id: wc.model_word_id,
                        count: 0.0,
                        last_step: now_step,
                        undo_strikes: 1,
                        strike_step: now_step,
                    };
                    self.insert_word_entry(key, strike_entry);
                }
            }
        }
    }

    /// Writes the dictionary: a `# IMEUSR01<TAB>step=N` header, then tab-separated `W` (word,
    /// comma-separated syllables, count, last step, undo strikes[, strike step]), `B` (previous
    /// word, word, count, last step) and `E` (word, count, last step, undo strikes[, strike step])
    /// lines. The strike step is only written for entries with strikes.
    pub fn save(&self, path: &Path) -> io::Result<()> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        let file = File::create(path)?;
        let mut w = BufWriter::new(file);
        writeln!(w, "{USER_DICT_MAGIC}\tstep={}", self.step)?;

        let mut words: Vec<&UserWordEntry> = self.words.values().collect();
        words.sort_by(|a, b| {
            b.count
                .total_cmp(&a.count)
                .then_with(|| a.word.cmp(&b.word))
                .then_with(|| a.packed_key.cmp(&b.packed_key))
        });
        for entry in words {
            if entry.count <= 0.0
                && self.strike_weight(entry.undo_strikes, entry.strike_step) < FADED_STRIKE_WEIGHT
            {
                continue;
            }
            let syls: Vec<&str> = entry.syllables.iter().map(|&id| syllable_str(id)).collect();
            write!(
                w,
                "W\t{}\t{}\t{:.6}\t{}\t{}",
                entry.word,
                syls.join(","),
                entry.count,
                entry.last_step,
                entry.undo_strikes
            )?;
            if entry.undo_strikes > 0 {
                write!(w, "\t{}", entry.strike_step)?;
            }
            writeln!(w)?;
        }

        let mut bigrams: Vec<&UserBigramEntry> = self.bigrams.values().flatten().collect();
        bigrams.sort_by(|a, b| {
            b.count
                .total_cmp(&a.count)
                .then_with(|| a.prev_word.cmp(&b.prev_word))
                .then_with(|| a.word.cmp(&b.word))
        });
        for bg in bigrams {
            if bg.count <= 0.0 {
                continue;
            }
            writeln!(
                w,
                "B\t{}\t{}\t{:.6}\t{}",
                bg.prev_word, bg.word, bg.count, bg.last_step
            )?;
        }

        let mut engs: Vec<&UserEnglishEntry> = self.english_words.values().collect();
        engs.sort_by(|a, b| {
            b.count
                .total_cmp(&a.count)
                .then_with(|| a.lower.cmp(&b.lower))
        });
        for e in engs {
            if e.count <= 0.0
                && self.strike_weight(e.undo_strikes, e.strike_step) < FADED_STRIKE_WEIGHT
            {
                continue;
            }
            write!(
                w,
                "E\t{}\t{:.6}\t{}\t{}",
                e.word, e.count, e.last_step, e.undo_strikes
            )?;
            if e.undo_strikes > 0 {
                write!(w, "\t{}", e.strike_step)?;
            }
            writeln!(w)?;
        }
        w.flush()?;
        // Make the data durable before callers atomically rename this file over the live dict.
        w.get_ref().sync_all()
    }

    /// Loads `path` for long-running use without ever silently discarding the user's data.
    ///
    /// A file whose content is unreadable (wrong header, lines re-encoded by an external editor)
    /// is moved or copied to `<file name>.corrupt-<unix seconds>` before an empty or partial
    /// memory is returned, so a later save cannot destroy the original. A file that cannot be
    /// opened right now (locked by another program, access denied) is left untouched and saving
    /// is disabled for this session, so the next start reads it again.
    pub fn load_or_recover(path: &Path, model: &Model, config: LearnConfig) -> UserDictLoad {
        if !path.exists() {
            return UserDictLoad {
                memory: Self::new(config),
                warning: None,
                can_save: true,
            };
        }
        match Self::load_counting(path, model, config) {
            Ok((memory, 0)) => UserDictLoad {
                memory,
                warning: None,
                can_save: true,
            },
            Ok((memory, bad_lines)) => match preserve_user_dict_copy(path, false) {
                Ok(copy) => UserDictLoad {
                    memory,
                    warning: Some(format!(
                        "skipped {bad_lines} unreadable line(s) in {}; original kept at {}",
                        path.display(),
                        copy.display()
                    )),
                    can_save: true,
                },
                Err(err) => UserDictLoad {
                    memory,
                    warning: Some(format!(
                        "skipped {bad_lines} unreadable line(s) in {} and could not back it up \
                         ({err}); not saving it this session",
                        path.display()
                    )),
                    can_save: false,
                },
            },
            Err(err) if err.kind() != io::ErrorKind::InvalidData => UserDictLoad {
                memory: Self::new(config),
                warning: Some(format!(
                    "could not open {} ({err}); left it untouched and not saving it this session",
                    path.display()
                )),
                can_save: false,
            },
            Err(err) => match preserve_user_dict_copy(path, true) {
                Ok(copy) => UserDictLoad {
                    memory: Self::new(config),
                    warning: Some(format!(
                        "could not read {} ({err}); moved it to {} and started empty",
                        path.display(),
                        copy.display()
                    )),
                    can_save: true,
                },
                Err(err2) => UserDictLoad {
                    memory: Self::new(config),
                    warning: Some(format!(
                        "could not read {} ({err}) nor move it aside ({err2}); \
                         not saving it this session",
                        path.display()
                    )),
                    can_save: false,
                },
            },
        }
    }

    pub fn load(path: &Path, model: &Model, config: LearnConfig) -> io::Result<Self> {
        Self::load_counting(path, model, config).map(|(mem, _)| mem)
    }

    /// Parses the dict, also returning how many lines were skipped because they are not valid
    /// UTF-8 (e.g. the file was re-saved as GBK by an external editor). A UTF-8 BOM is accepted.
    fn load_counting(path: &Path, model: &Model, config: LearnConfig) -> io::Result<(Self, usize)> {
        let data = std::fs::read(path)?;
        let (file_step, raw_lines) = split_dict_file(&data)?;
        let mut mem = Self::new(config);
        if let Some(step) = file_step {
            mem.step = step;
        }

        let mut bad_lines = 0usize;
        for raw in raw_lines {
            let Ok(line) = std::str::from_utf8(raw) else {
                bad_lines += 1;
                continue;
            };
            match parse_dict_line(line, model) {
                DictLine::Word(entry) => {
                    let key = (entry.packed_key, entry.word.clone());
                    mem.insert_word_entry(key, entry);
                }
                DictLine::Bigram(prev_id, entry) => mem.insert_bigram_entry(prev_id, entry),
                DictLine::English(entry) => {
                    mem.english_words.insert(entry.lower.clone(), entry);
                }
                DictLine::Ignored | DictLine::Invalid => {}
            }
        }
        mem.evict_words_if_needed();
        mem.evict_bigrams_if_needed();
        mem.evict_english_if_needed();
        Ok((mem, bad_lines))
    }

    fn try_stage_compose_run(&mut self, model: &Model) -> Option<((u64, String), Option<UserWordEntry>)> {
        if self.compose_run.len() < 2 {
            return None;
        }
        let mut joined_keys = String::new();
        let mut joined_text = String::new();
        for (k, t) in &self.compose_run {
            joined_keys.push_str(k);
            joined_text.push_str(t);
        }
        let chars: Vec<char> = joined_text.chars().collect();
        if !(2..=4).contains(&chars.len()) {
            return None;
        }
        if model.word_id(&joined_text).is_some() {
            return None;
        }
        if chars.iter().any(|&c| COMPOSE_STOP_CHARS.contains(&c)) {
            return None;
        }
        let syls = align_exact_syllables(model, &joined_keys, &joined_text)?;
        if chars
            .iter()
            .zip(syls.iter())
            .any(|(&c, &s)| is_protected_function_reading(c, s))
        {
            return None;
        }
        if is_protected_function_syllable(*syls.last()?) {
            return None;
        }
        let packed_key = pack_exact(&syls)?;
        let key = (packed_key, joined_text);
        let prev = self.words.get(&key).cloned();
        self.increment_word_entry(key.clone(), syls, true, None, 1.0);
        self.evict_words_if_needed();
        Some((key, prev))
    }

    fn increment_word_entry(
        &mut self,
        key: (u64, String),
        syllables: Vec<SyllableId>,
        is_oov: bool,
        model_word_id: Option<u32>,
        delta_count: f32,
    ) {
        let now_step = self.step;
        let half_life = self.config.decay_half_life;
        let config = self.config;
        if let Some(entry) = self.words.get_mut(&key) {
            let cur = decayed_count(entry.count, entry.last_step, now_step, half_life);
            entry.count = cur + delta_count;
            entry.last_step = now_step;
            // Confirmed past the raised bar: the user wants this word after all, so earlier undo
            // strikes are forgiven (undoing this very commit restores them, plus one).
            if entry.undo_strikes > 0
                && entry.count
                    >= confirm_threshold(
                        config.min_confirm_count,
                        &config,
                        entry.undo_strikes,
                        entry.strike_step,
                        now_step,
                    )
            {
                entry.undo_strikes = 0;
            }
            return;
        }
        let entry = UserWordEntry {
            word: key.1.clone(),
            packed_key: key.0,
            syllables,
            is_oov,
            model_word_id,
            count: delta_count,
            last_step: now_step,
            undo_strikes: 0,
            strike_step: 0,
        };
        self.insert_word_entry(key, entry);
    }

    fn insert_word_entry(&mut self, key: (u64, String), entry: UserWordEntry) {
        let packed_key = key.0;
        let word = key.1.clone();
        self.words.insert(key, entry);
        let bucket = self.by_key.entry(packed_key).or_default();
        if !bucket.iter().any(|w| w == &word) {
            bucket.push(word);
        }
    }

    fn remove_word_entry(&mut self, key: &(u64, String)) {
        if self.words.remove(key).is_some() {
            if let Some(bucket) = self.by_key.get_mut(&key.0) {
                bucket.retain(|w| w != &key.1);
                if bucket.is_empty() {
                    self.by_key.remove(&key.0);
                }
            }
        }
    }

    fn restore_word_entry(&mut self, key: (u64, String), prev_opt: Option<UserWordEntry>) {
        match prev_opt {
            Some(prev) => self.insert_word_entry(key, prev),
            None => self.remove_word_entry(&key),
        }
    }

    fn evict_words_if_needed(&mut self) {
        let max_words = self.config.max_words;
        if max_words == 0 {
            self.words.clear();
            self.by_key.clear();
            return;
        }
        while self.words.len() > max_words {
            let now_step = self.step;
            let half_life = self.config.decay_half_life;
            let victim = self
                .words
                .iter()
                .min_by(|a, b| {
                    let ca = decayed_count(a.1.count, a.1.last_step, now_step, half_life);
                    let cb = decayed_count(b.1.count, b.1.last_step, now_step, half_life);
                    ca.total_cmp(&cb)
                        .then_with(|| a.1.last_step.cmp(&b.1.last_step))
                })
                .map(|(k, _)| k.clone());
            if let Some(k) = victim {
                self.remove_word_entry(&k);
            } else {
                break;
            }
        }
    }

    fn find_bigram_entry(&self, prev_id: u32, word: &str) -> Option<&UserBigramEntry> {
        self.bigrams
            .get(&prev_id)
            .and_then(|v| v.iter().find(|e| e.word == word))
    }

    fn increment_bigram_entry(
        &mut self,
        prev_id: u32,
        prev_word: String,
        word: String,
        delta_count: f32,
    ) {
        let now_step = self.step;
        let half_life = self.config.decay_half_life;
        let bucket = self.bigrams.entry(prev_id).or_default();
        if let Some(entry) = bucket.iter_mut().find(|e| e.word == word) {
            let cur = decayed_count(entry.count, entry.last_step, now_step, half_life);
            entry.count = cur + delta_count;
            entry.last_step = now_step;
            return;
        }
        bucket.push(UserBigramEntry {
            prev_word,
            word,
            prev_word_id: Some(prev_id),
            count: delta_count,
            last_step: now_step,
        });
        self.bigram_total += 1;
    }

    fn insert_bigram_entry(&mut self, prev_id: u32, entry: UserBigramEntry) {
        let bucket = self.bigrams.entry(prev_id).or_default();
        if let Some(existing) = bucket.iter_mut().find(|e| e.word == entry.word) {
            *existing = entry;
        } else {
            bucket.push(entry);
            self.bigram_total += 1;
        }
    }

    fn remove_bigram_entry(&mut self, prev_id: u32, word: &str) {
        if let Some(bucket) = self.bigrams.get_mut(&prev_id) {
            let before = bucket.len();
            bucket.retain(|e| e.word != word);
            if bucket.len() < before {
                self.bigram_total = self.bigram_total.saturating_sub(before - bucket.len());
            }
            if bucket.is_empty() {
                self.bigrams.remove(&prev_id);
            }
        }
    }

    fn restore_bigram_entry(
        &mut self,
        key: (u32, String),
        prev_opt: Option<UserBigramEntry>,
    ) {
        match prev_opt {
            Some(prev) => self.insert_bigram_entry(key.0, prev),
            None => self.remove_bigram_entry(key.0, &key.1),
        }
    }

    fn evict_bigrams_if_needed(&mut self) {
        let max_bigrams = self.config.max_bigrams;
        if max_bigrams == 0 {
            self.bigrams.clear();
            self.bigram_total = 0;
            return;
        }
        while self.bigram_total > max_bigrams {
            let now_step = self.step;
            let half_life = self.config.decay_half_life;
            let mut best: Option<(u32, String, f32, u64)> = None;
            for (&prev_id, bucket) in &self.bigrams {
                for e in bucket {
                    let c = decayed_count(e.count, e.last_step, now_step, half_life);
                    let replace = match best {
                        None => true,
                        Some((_, _, bc, bs)) => {
                            c < bc || ((c - bc).abs() <= f32::EPSILON && e.last_step < bs)
                        }
                    };
                    if replace {
                        best = Some((prev_id, e.word.clone(), c, e.last_step));
                    }
                }
            }
            if let Some((prev_id, word, _, _)) = best {
                self.remove_bigram_entry(prev_id, &word);
            } else {
                break;
            }
        }
    }

    fn increment_english_entry(&mut self, lower: String, word: &str, delta_count: f32) {
        let now_step = self.step;
        let half_life = self.config.decay_half_life;
        let config = self.config;
        if let Some(entry) = self.english_words.get_mut(&lower) {
            let cur = decayed_count(entry.count, entry.last_step, now_step, half_life);
            entry.count = cur + delta_count;
            entry.last_step = now_step;
            let new_has_upper = word.bytes().any(|b| b.is_ascii_uppercase());
            let old_has_upper = entry.word.bytes().any(|b| b.is_ascii_uppercase());
            if new_has_upper || !old_has_upper {
                entry.word = word.to_owned();
            }
            // Confirmed past the raised bar: earlier undo strikes are forgiven.
            if entry.undo_strikes > 0
                && entry.count
                    >= confirm_threshold(
                        config.min_english_confirm,
                        &config,
                        entry.undo_strikes,
                        entry.strike_step,
                        now_step,
                    )
            {
                entry.undo_strikes = 0;
            }
            return;
        }
        self.english_words.insert(
            lower.clone(),
            UserEnglishEntry {
                word: word.to_owned(),
                lower,
                count: delta_count,
                last_step: now_step,
                undo_strikes: 0,
                strike_step: 0,
            },
        );
    }

    fn evict_english_if_needed(&mut self) {
        let max_english = self.config.max_english_words;
        if max_english == 0 {
            self.english_words.clear();
            return;
        }
        while self.english_words.len() > max_english {
            let now_step = self.step;
            let half_life = self.config.decay_half_life;
            let victim = self
                .english_words
                .iter()
                .min_by(|a, b| {
                    let ca = decayed_count(a.1.count, a.1.last_step, now_step, half_life);
                    let cb = decayed_count(b.1.count, b.1.last_step, now_step, half_life);
                    ca.total_cmp(&cb)
                        .then_with(|| a.1.last_step.cmp(&b.1.last_step))
                })
                .map(|(k, _)| k.clone());
            if let Some(k) = victim {
                self.english_words.remove(&k);
            } else {
                break;
            }
        }
    }
}

#[inline]
fn is_english_token_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.' | b'\'')
}

/// Result of [`UserMemory::load_or_recover`].
#[derive(Debug)]
pub struct UserDictLoad {
    pub memory: UserMemory,
    /// What went wrong with the existing file, if anything (for logs / UI).
    pub warning: Option<String>,
    /// `false` when an unreadable file could not be moved or copied aside: the caller must not
    /// save over it this session, or the user's learned data would be destroyed.
    pub can_save: bool,
}

/// Moves (`rename`, when `prefer_move`) or copies `path` to `<file name>.corrupt-<unix seconds>`.
fn preserve_user_dict_copy(path: &Path, prefer_move: bool) -> io::Result<PathBuf> {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let mut name = path.file_name().map(|n| n.to_os_string()).unwrap_or_default();
    name.push(format!(".corrupt-{secs}"));
    let dest = path.with_file_name(name);
    if prefer_move && std::fs::rename(path, &dest).is_ok() {
        return Ok(dest);
    }
    std::fs::copy(path, &dest)?;
    Ok(dest)
}

#[inline]
fn is_english_connector(b: u8) -> bool {
    matches!(b, b'_' | b'-' | b'.' | b'\'')
}

/// Guarded admissibility filter for long English words & identifiers (`5..=48` ASCII chars).
/// Rejects short words, whitespace/paths/URLs, hash-like digit soup, and repeated-key spam.
pub fn is_learnable_english(text: &str) -> bool {
    let bytes = text.as_bytes();
    if !(5..=48).contains(&bytes.len()) {
        return false;
    }
    let Some(&first) = bytes.first() else {
        return false;
    };
    let Some(&last) = bytes.last() else {
        return false;
    };
    if !first.is_ascii_alphabetic() || !last.is_ascii_alphanumeric() {
        return false;
    }
    let mut alpha_count = 0usize;
    let mut digit_count = 0usize;
    let mut unique_alpha_mask = 0u32;
    let mut prev_connector = false;
    for &b in bytes {
        if !is_english_token_byte(b) {
            return false;
        }
        let conn = is_english_connector(b);
        if conn && prev_connector {
            return false;
        }
        prev_connector = conn;
        if b.is_ascii_alphabetic() {
            alpha_count += 1;
            let bit = b.to_ascii_lowercase() - b'a';
            unique_alpha_mask |= 1u32 << bit;
        } else if b.is_ascii_digit() {
            digit_count += 1;
        }
    }
    alpha_count >= 4
        && digit_count <= 4
        && alpha_count * 2 >= bytes.len()
        && unique_alpha_mask.count_ones() >= 3
}

/// Formats a learned English word to match the user's current prefix casing while preserving
/// learned proper nouns, CamelCase, and uppercase identifiers.
pub fn apply_learned_case_style(stored_word: &str, raw_keys: &str) -> String {
    if stored_word.starts_with(raw_keys) {
        return stored_word.to_owned();
    }
    let raw_bytes = raw_keys.as_bytes();
    let alpha_count = raw_bytes.iter().filter(|b| b.is_ascii_alphabetic()).count();
    let any_lower = raw_bytes.iter().any(|b| b.is_ascii_lowercase());
    if alpha_count >= 2 && !any_lower {
        return stored_word.to_ascii_uppercase();
    }
    if stored_word.bytes().any(|b| b.is_ascii_uppercase()) {
        return stored_word.to_owned();
    }
    let title_case = raw_bytes.first().is_some_and(|b| b.is_ascii_uppercase())
        && raw_bytes[1..].iter().all(|b| !b.is_ascii_uppercase());
    if title_case {
        let mut s = String::with_capacity(stored_word.len());
        let mut chars = stored_word.chars();
        if let Some(first) = chars.next() {
            s.push(first.to_ascii_uppercase());
            s.push_str(chars.as_str());
        }
        return s;
    }
    stored_word.to_owned()
}

#[inline]
pub(crate) fn decayed_count(count: f32, last_step: u64, now_step: u64, half_life: f32) -> f32 {
    if count <= 0.0 {
        return 0.0;
    }
    let dt = now_step.saturating_sub(last_step) as f32;
    count * 0.5_f32.powf(dt / half_life.max(1.0))
}

/// Remaining weight of `strikes` undo strikes whose latest one happened at `strike_step`.
#[inline]
fn strike_weight(strikes: u32, strike_step: u64, now_step: u64, half_life: f32) -> f32 {
    if strikes == 0 {
        return 0.0;
    }
    decayed_count(strikes as f32, strike_step, now_step, half_life)
}

/// Confirmations an entry needs before it counts: `base`, raised by its remaining strike weight.
#[inline]
fn confirm_threshold(
    base: f32,
    config: &LearnConfig,
    strikes: u32,
    strike_step: u64,
    now_step: u64,
) -> f32 {
    let weight = strike_weight(strikes, strike_step, now_step, config.undo_strike_half_life);
    base + (weight * config.undo_strike_penalty).min(3.0)
}

/// Adds an undo strike on top of what is left of the earlier ones (rounded) and restarts their
/// fade at `now_step`.
fn add_strike(strikes: &mut u32, strike_step: &mut u64, now_step: u64, half_life: f32) {
    let left = strike_weight(*strikes, *strike_step, now_step, half_life).round() as u32;
    *strikes = left.saturating_add(1);
    *strike_step = now_step;
}

/// Moves `(count, step)` from an imported file's clock (`file_now`) onto ours (`now`), keeping
/// its age. An age beyond our whole history is folded into the count, so entries from a file
/// whose clock ran further still decay as they would have there.
fn rebase_count(count: f32, step: u64, file_now: u64, now: u64, half_life: f32) -> (f32, u64) {
    let age = file_now.saturating_sub(step);
    match now.checked_sub(age) {
        Some(step) => (count, step),
        None => (decayed_count(count, 0, age - now, half_life), 0),
    }
}

/// [`rebase_count`] for undo strikes (folded strikes are rounded).
fn rebase_strikes(strikes: u32, step: u64, file_now: u64, now: u64, half_life: f32) -> (u32, u64) {
    if strikes == 0 {
        return (0, 0);
    }
    let age = file_now.saturating_sub(step);
    match now.checked_sub(age) {
        Some(step) => (strikes, step),
        None => (strike_weight(strikes, 0, age - now, half_life).round() as u32, 0),
    }
}

/// Merges two `(count, last step)` pairs as of `now`: the larger decayed count wins, stamped
/// with the more recent last use. The maximum rather than the sum keeps an import idempotent and
/// does not count history that both dictionaries share twice.
fn merge_count(a: (f32, u64), b: (f32, u64), now: u64, half_life: f32) -> (f32, u64) {
    let va = decayed_count(a.0, a.1, now, half_life);
    let vb = decayed_count(b.0, b.1, now, half_life);
    let (win, other) = if vb > va { (b, a) } else { (a, b) };
    if win.1 >= other.1 {
        return win;
    }
    // The stronger entry is the older one: restate its current value from the newer step on.
    let dt = now.saturating_sub(other.1) as f32;
    (va.max(vb) / 0.5_f32.powf(dt / half_life.max(1.0)), other.1)
}

/// Keeps whichever undo strikes currently weigh more.
fn merge_strikes(a: (u32, u64), b: (u32, u64), now: u64, half_life: f32) -> (u32, u64) {
    if strike_weight(b.0, b.1, now, half_life) > strike_weight(a.0, a.1, now, half_life) {
        b
    } else {
        a
    }
}

/// One line of a user dictionary file.
enum DictLine {
    /// Blank line or `#` comment.
    Ignored,
    Word(UserWordEntry),
    Bigram(u32, UserBigramEntry),
    English(UserEnglishEntry),
    /// Malformed, or not usable with this model (unknown reading, guarded word, ...).
    Invalid,
}

impl DictLine {
    /// Latest step the line refers to.
    fn newest_step(&self) -> u64 {
        match self {
            Self::Word(e) if e.undo_strikes > 0 => e.last_step.max(e.strike_step),
            Self::Word(e) => e.last_step,
            Self::English(e) if e.undo_strikes > 0 => e.last_step.max(e.strike_step),
            Self::English(e) => e.last_step,
            Self::Bigram(_, e) => e.last_step,
            Self::Ignored | Self::Invalid => 0,
        }
    }
}

/// Checks the magic header (a UTF-8 BOM is accepted) and returns the `step=` it records together
/// with the remaining raw lines.
fn split_dict_file(data: &[u8]) -> io::Result<(Option<u64>, Vec<&[u8]>)> {
    let data = data.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(data);
    if data.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "empty user dict file",
        ));
    }
    let mut raw_lines = data.split(|&b| b == b'\n');
    let header = raw_lines
        .next()
        .and_then(|h| std::str::from_utf8(h).ok())
        .unwrap_or("")
        .trim_end_matches('\r');
    if !header.starts_with(USER_DICT_MAGIC) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid user dict magic header",
        ));
    }
    let step = header
        .split('\t')
        .skip(1)
        .filter_map(|part| part.strip_prefix("step=")?.parse::<u64>().ok())
        .last();
    Ok((step, raw_lines.collect()))
}

fn parse_dict_line(line: &str, model: &Model) -> DictLine {
    let line = line.trim();
    if line.is_empty() || line.starts_with('#') {
        return DictLine::Ignored;
    }
    let cols: Vec<&str> = line.split('\t').collect();
    let parsed = match cols[0] {
        "W" if cols.len() >= 6 => parse_word_line(&cols, model).map(DictLine::Word),
        "B" if cols.len() >= 5 => {
            parse_bigram_line(&cols, model).map(|(prev_id, entry)| DictLine::Bigram(prev_id, entry))
        }
        "E" if cols.len() >= 5 => parse_english_line(&cols).map(DictLine::English),
        _ => None,
    };
    parsed.unwrap_or(DictLine::Invalid)
}

/// A finite count, clamped at zero.
fn parse_count(col: &str) -> Option<f32> {
    let count = col.trim().parse::<f32>().ok()?;
    count.is_finite().then_some(count.max(0.0))
}

fn parse_step(col: &str) -> Option<u64> {
    col.trim().parse::<u64>().ok()
}

/// `W  word  syl,syl  count  last_step  undo_strikes  [strike_step]`
fn parse_word_line(cols: &[&str], model: &Model) -> Option<UserWordEntry> {
    let word = cols[1].trim();
    let syl_names: Vec<&str> = cols[2].split(',').filter(|s| !s.is_empty()).collect();
    let count = parse_count(cols[3])?;
    let last_step = parse_step(cols[4])?;
    let undo_strikes = cols[5].trim().parse::<u32>().ok()?;
    let strike_step = cols.get(6).copied().and_then(parse_step).unwrap_or(last_step);
    if count <= 0.0 && undo_strikes == 0 {
        return None;
    }
    let chars: Vec<char> = word.chars().collect();
    if !(2..=6).contains(&chars.len())
        || chars.len() != syl_names.len()
        || !chars.iter().all(|&c| is_hanzi(c))
    {
        return None;
    }
    let mut syls = Vec::with_capacity(syl_names.len());
    for (&ch, &name) in chars.iter().zip(syl_names.iter()) {
        let id = syllable_id(name)?;
        model.char_reading_logp(ch, id)?;
        syls.push(id);
    }
    let packed_key = pack_exact(&syls)?;
    let model_word_id = model.word_id(word);
    let is_oov = model_word_id.is_none();
    if is_oov
        && chars
            .iter()
            .zip(syls.iter())
            .any(|(&c, &s)| is_protected_function_reading(c, s))
    {
        return None;
    }
    Some(UserWordEntry {
        word: word.to_owned(),
        packed_key,
        syllables: syls,
        is_oov,
        model_word_id,
        count,
        last_step,
        undo_strikes,
        strike_step,
    })
}

/// `B  prev_word  word  count  last_step`
fn parse_bigram_line(cols: &[&str], model: &Model) -> Option<(u32, UserBigramEntry)> {
    let prev_word = cols[1].trim();
    let word = cols[2].trim();
    let count = parse_count(cols[3])?;
    let last_step = parse_step(cols[4])?;
    let prev_id = model.word_id(prev_word)?;
    if prev_id < FIRST_REAL_WORD_ID || count <= 0.0 || word.is_empty() {
        return None;
    }
    Some((
        prev_id,
        UserBigramEntry {
            prev_word: prev_word.to_owned(),
            word: word.to_owned(),
            prev_word_id: Some(prev_id),
            count,
            last_step,
        },
    ))
}

/// `E  word  count  last_step  undo_strikes  [strike_step]`
fn parse_english_line(cols: &[&str]) -> Option<UserEnglishEntry> {
    let word = cols[1].trim();
    if !is_learnable_english(word) {
        return None;
    }
    let count = parse_count(cols[2])?;
    let last_step = parse_step(cols[3])?;
    let undo_strikes = cols[4].trim().parse::<u32>().ok()?;
    let strike_step = cols.get(5).copied().and_then(parse_step).unwrap_or(last_step);
    if count <= 0.0 && undo_strikes == 0 {
        return None;
    }
    Some(UserEnglishEntry {
        word: word.to_owned(),
        lower: word.to_ascii_lowercase(),
        count,
        last_step,
        undo_strikes,
        strike_step,
    })
}

fn is_piece_protected_function(model: &Model, keys: &str, text_chars: &[char]) -> bool {
    if !text_chars.iter().any(|&c| is_protected_function_char(c)) {
        return false;
    }
    if text_chars.len() == 1 {
        if let Some(syl) = syllable_id(keys) {
            return is_protected_function_reading(text_chars[0], syl);
        }
        return false;
    }
    let text: String = text_chars.iter().collect();
    if let Some(syls) = align_exact_syllables(model, keys, &text) {
        return text_chars
            .iter()
            .zip(syls.iter())
            .any(|(&c, &s)| is_protected_function_reading(c, s));
    }
    false
}

fn has_protected_function_mismatch(
    base_top1: &str,
    text_chars: &[char],
    syls: &[SyllableId],
) -> bool {
    let base_chars: Vec<char> = base_top1.chars().collect();
    if base_chars.len() != text_chars.len() || syls.len() != text_chars.len() {
        return false;
    }
    base_chars
        .iter()
        .zip(text_chars.iter())
        .zip(syls.iter())
        .any(|((&bc, &tc), &syl)| {
            bc != tc
                && (is_protected_function_reading(bc, syl)
                    || is_protected_function_reading(tc, syl))
        })
}

/// Finds the highest-probability exact syllable sequence spelling `text` along `keys`.
/// Returns `None` if `keys` uses abbreviations or any character cannot be read as its aligned syllable.
pub fn align_exact_syllables(model: &Model, keys: &str, text: &str) -> Option<Vec<SyllableId>> {
    let dag = build_dag(keys);
    if dag.len == 0 || !dag.exact_only {
        return None;
    }
    let chars: Vec<char> = text.chars().collect();
    if !(2..=6).contains(&chars.len()) || !chars.iter().all(|&c| is_hanzi(c)) {
        return None;
    }

    struct Search<'a> {
        model: &'a Model,
        dag: &'a crate::pinyin::PinyinDag,
        chars: &'a [char],
        cur_syls: Vec<SyllableId>,
        best_score: f32,
        best_syls: Option<Vec<SyllableId>>,
    }

    impl<'a> Search<'a> {
        fn dfs(&mut self, pos: usize, char_idx: usize, score: f32) {
            let rem_chars = self.chars.len() - char_idx;
            let rem_keys = self.dag.len - pos;
            if rem_chars == 0 {
                if rem_keys == 0 && score > self.best_score {
                    self.best_score = score;
                    self.best_syls = Some(self.cur_syls.clone());
                }
                return;
            }
            if rem_keys < rem_chars || rem_keys > rem_chars * 6 {
                return;
            }
            let ch = self.chars[char_idx];
            for edge in &self.dag.edges_from[pos] {
                if let DagEdgeKind::Exact(syl) = edge.kind {
                    if let Some(rp) = self.model.char_reading_logp(ch, syl) {
                        self.cur_syls.push(syl);
                        self.dfs(edge.end, char_idx + 1, score + rp);
                        self.cur_syls.pop();
                    }
                }
            }
        }
    }

    let mut search = Search {
        model,
        dag: &dag,
        chars: &chars,
        cur_syls: Vec::with_capacity(chars.len()),
        best_score: f32::NEG_INFINITY,
        best_syls: None,
    };
    search.dfs(0, 0, 0.0);
    search.best_syls
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{LexEntry, LexTable, EOS_ID, PAUSE_ID};

    fn make_user_test_model() -> Model {
        let words = [
            "<bos>", "<eos>", "<pause>", "的", "得", "地", "了", "乐", "我", "说", "林", "子",
            "轩", "权", "力", "利", "权力", "权利", "快", "快乐", "快了", "我说了", "好", "好的",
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
        unigram_logp[16] = -3.0; // 权力
        unigram_logp[17] = -4.0; // 权利
        unigram_logp[19] = -2.5; // 快乐
        unigram_logp[20] = -4.0; // 快了
        unigram_logp[21] = -2.5; // 我说了
        let unigram_bow = vec![-0.5_f32; n];

        let mut exact_pairs = vec![
            (pack_exact(&[syllable_id("de").unwrap()]).unwrap(), LexEntry { word_id: 3, reading_logp: -0.01 }),
            (pack_exact(&[syllable_id("de").unwrap()]).unwrap(), LexEntry { word_id: 4, reading_logp: -0.05 }),
            (pack_exact(&[syllable_id("de").unwrap()]).unwrap(), LexEntry { word_id: 5, reading_logp: -0.2 }),
            (pack_exact(&[syllable_id("le").unwrap()]).unwrap(), LexEntry { word_id: 6, reading_logp: -0.01 }),
            (pack_exact(&[syllable_id("le").unwrap()]).unwrap(), LexEntry { word_id: 7, reading_logp: -0.05 }),
            (pack_exact(&[syllable_id("wo").unwrap()]).unwrap(), LexEntry { word_id: 8, reading_logp: 0.0 }),
            (pack_exact(&[syllable_id("shuo").unwrap()]).unwrap(), LexEntry { word_id: 9, reading_logp: 0.0 }),
            (pack_exact(&[syllable_id("lin").unwrap()]).unwrap(), LexEntry { word_id: 10, reading_logp: 0.0 }),
            (pack_exact(&[syllable_id("zi").unwrap()]).unwrap(), LexEntry { word_id: 11, reading_logp: 0.0 }),
            (pack_exact(&[syllable_id("xuan").unwrap()]).unwrap(), LexEntry { word_id: 12, reading_logp: 0.0 }),
            (pack_exact(&[syllable_id("quan").unwrap()]).unwrap(), LexEntry { word_id: 13, reading_logp: 0.0 }),
            (pack_exact(&[syllable_id("li").unwrap()]).unwrap(), LexEntry { word_id: 14, reading_logp: -0.02 }),
            (pack_exact(&[syllable_id("li").unwrap()]).unwrap(), LexEntry { word_id: 15, reading_logp: -0.05 }),
            (
                pack_exact(&[syllable_id("quan").unwrap(), syllable_id("li").unwrap()]).unwrap(),
                LexEntry { word_id: 16, reading_logp: 0.0 },
            ),
            (
                pack_exact(&[syllable_id("quan").unwrap(), syllable_id("li").unwrap()]).unwrap(),
                LexEntry { word_id: 17, reading_logp: 0.0 },
            ),
            (pack_exact(&[syllable_id("kuai").unwrap()]).unwrap(), LexEntry { word_id: 18, reading_logp: 0.0 }),
            (
                pack_exact(&[syllable_id("kuai").unwrap(), syllable_id("le").unwrap()]).unwrap(),
                LexEntry { word_id: 19, reading_logp: 0.0 },
            ),
            (
                pack_exact(&[syllable_id("kuai").unwrap(), syllable_id("le").unwrap()]).unwrap(),
                LexEntry { word_id: 20, reading_logp: -0.1 },
            ),
            (
                pack_exact(&[
                    syllable_id("wo").unwrap(),
                    syllable_id("shuo").unwrap(),
                    syllable_id("le").unwrap(),
                ])
                .unwrap(),
                LexEntry { word_id: 21, reading_logp: 0.0 },
            ),
            (pack_exact(&[syllable_id("hao").unwrap()]).unwrap(), LexEntry { word_id: 22, reading_logp: 0.0 }),
            (
                pack_exact(&[syllable_id("hao").unwrap(), syllable_id("de").unwrap()]).unwrap(),
                LexEntry { word_id: 23, reading_logp: 0.0 },
            ),
        ];
        exact_pairs.sort_by_key(|x| x.0);
        let mut keys = Vec::new();
        let mut ranges = vec![0u32];
        let mut entries = Vec::new();
        for (k, e) in exact_pairs {
            if keys.last().copied() != Some(k) {
                if !keys.is_empty() {
                    ranges.push(entries.len() as u32);
                }
                keys.push(k);
            }
            entries.push(e);
        }
        ranges.push(entries.len() as u32);
        let exact = LexTable {
            keys,
            ranges,
            entries,
        };
        let initial_chars: [Vec<LexEntry>; 26] = std::array::from_fn(|_| Vec::new());

        Model::from_parts(
            word_offsets,
            word_bytes,
            unigram_logp,
            unigram_bow,
            exact,
            initial_chars,
            LexTable::default(),
            LexTable::default(),
            vec![0u32; n + 1],
            Vec::new(),
            Vec::new(),
            Vec::new(),
            vec![0u32],
            Vec::new(),
            Vec::new(),
        )
    }

    #[test]
    fn guardrails_block_single_char_abbrev_and_function_word_mispicks() {
        let model = make_user_test_model();
        let mut mem = UserMemory::default();

        // G1: single chars are ignored completely.
        mem.record_commit(&model, "le", "乐", "", Some("了"), Some("了"));
        mem.record_commit(&model, "le", "乐", "", Some("了"), Some("了"));
        assert!(mem.is_empty());

        // G2: abbreviations are ignored completely.
        mem.record_commit(&model, "hd", "好得", "", Some("好的"), Some("好的"));
        mem.record_commit(&model, "hd", "好得", "", Some("好的"), Some("好的"));
        assert!(mem.is_empty());

        // G3a & G3b: function-word slot mismatch / OOV with protected function word is rejected.
        mem.record_commit(&model, "woshuole", "我说乐", "", Some("我说了"), Some("我说了"));
        mem.record_commit(&model, "woshuole", "我说乐", "", Some("我说了"), Some("我说了"));
        mem.record_commit(&model, "haode", "好得", "", Some("好的"), Some("好的"));
        mem.record_commit(&model, "haode", "好得", "", Some("好的"), Some("好的"));
        assert!(mem.is_empty());

        // G4: committing base_top1 when current_top1 already equals base_top1 never inflates counts.
        mem.record_commit(&model, "kuaile", "快乐", "", Some("快乐"), Some("快乐"));
        mem.record_commit(&model, "kuaile", "快乐", "", Some("快乐"), Some("快乐"));
        assert!(mem.is_empty());
    }

    #[test]
    fn staging_promotion_self_heal_and_undo_strikes() {
        let model = make_user_test_model();
        let mut mem = UserMemory::default();
        let quanli_key = pack_exact(&[
            syllable_id("quan").unwrap(),
            syllable_id("li").unwrap(),
        ])
        .unwrap();

        // Commit 1: staged only (boost == 0.0).
        let d1 = mem.record_commit(&model, "quanli", "权利", "", Some("权力"), Some("权力"));
        assert!(mem.active_entries_for_key(quanli_key).is_empty());
        assert_eq!(mem.stats().staged_words, 1);

        // Undo staged commit: reverts staging AND adds strike (threshold becomes 3.0).
        mem.undo_commit(d1);
        assert!(mem.active_entries_for_key(quanli_key).is_empty());

        // Takes 3 confirmations after strike before promotion.
        mem.record_commit(&model, "quanli", "权利", "", Some("权力"), Some("权力"));
        mem.record_commit(&model, "quanli", "权利", "", Some("权力"), Some("权力"));
        assert!(mem.active_entries_for_key(quanli_key).is_empty());
        let d3 = mem.record_commit(&model, "quanli", "权利", "", Some("权力"), Some("权力"));
        assert_eq!(mem.active_entries_for_key(quanli_key).len(), 1);
        assert!(mem.active_entries_for_key(quanli_key)[0].boost >= 2.5);

        // Undo the promoted commit: immediately drops below threshold!
        mem.undo_commit(d3);
        assert!(mem.active_entries_for_key(quanli_key).is_empty());

        // Re-promote, then pick base_top1 "权力" to self-heal down.
        for _ in 0..4 {
            mem.record_commit(&model, "quanli", "权利", "", Some("权力"), Some("权力"));
        }
        let before_heal = mem.active_entries_for_key(quanli_key)[0].boost;
        let d_heal = mem.record_commit(&model, "quanli", "权力", "", Some("权力"), Some("权利"));
        let after_heal = mem.active_entries_for_key(quanli_key);
        assert!(after_heal.is_empty() || after_heal[0].boost < before_heal);
        mem.undo_commit(d_heal);
    }

    #[test]
    fn content_homograph_di_not_blocked_and_compose_flushes_at_function_words() {
        let mut words = vec![
            "<bos>", "<eos>", "<pause>", "的", "地", "我", "林", "子", "轩", "时", "之", "笛",
            "是", "质",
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
        let unigram_bow = vec![-0.5_f32; n];
        let mut exact_pairs = vec![
            (pack_exact(&[syllable_id("de").unwrap()]).unwrap(), LexEntry { word_id: 3, reading_logp: 0.0 }),
            (pack_exact(&[syllable_id("de").unwrap()]).unwrap(), LexEntry { word_id: 4, reading_logp: -0.2 }),
            (pack_exact(&[syllable_id("di").unwrap()]).unwrap(), LexEntry { word_id: 4, reading_logp: -0.1 }),
            (pack_exact(&[syllable_id("wo").unwrap()]).unwrap(), LexEntry { word_id: 5, reading_logp: 0.0 }),
            (pack_exact(&[syllable_id("lin").unwrap()]).unwrap(), LexEntry { word_id: 6, reading_logp: 0.0 }),
            (pack_exact(&[syllable_id("zi").unwrap()]).unwrap(), LexEntry { word_id: 7, reading_logp: 0.0 }),
            (pack_exact(&[syllable_id("xuan").unwrap()]).unwrap(), LexEntry { word_id: 8, reading_logp: 0.0 }),
            (pack_exact(&[syllable_id("shi").unwrap()]).unwrap(), LexEntry { word_id: 9, reading_logp: 0.0 }),
            (pack_exact(&[syllable_id("zhi").unwrap()]).unwrap(), LexEntry { word_id: 10, reading_logp: 0.0 }),
            (pack_exact(&[syllable_id("di").unwrap()]).unwrap(), LexEntry { word_id: 11, reading_logp: -0.3 }),
            (pack_exact(&[syllable_id("shi").unwrap()]).unwrap(), LexEntry { word_id: 12, reading_logp: 0.0 }),
            (pack_exact(&[syllable_id("zhi").unwrap()]).unwrap(), LexEntry { word_id: 13, reading_logp: 0.0 }),
        ];
        exact_pairs.sort_by_key(|x| x.0);
        let mut keys = Vec::new();
        let mut ranges = vec![0u32];
        let mut entries = Vec::new();
        for (k, e) in exact_pairs {
            if keys.last().copied() != Some(k) {
                if !keys.is_empty() {
                    ranges.push(entries.len() as u32);
                }
                keys.push(k);
            }
            entries.push(e);
        }
        ranges.push(entries.len() as u32);
        let _ = &mut words;
        let model = Model::from_parts(
            word_offsets,
            word_bytes,
            unigram_logp,
            unigram_bow,
            LexTable { keys, ranges, entries },
            std::array::from_fn(|_| Vec::new()),
            LexTable::default(),
            LexTable::default(),
            vec![0u32; n + 1],
            Vec::new(),
            Vec::new(),
            Vec::new(),
            vec![0u32],
            Vec::new(),
            Vec::new(),
        );

        let mut mem = UserMemory::default();
        let szd_key = pack_exact(&[
            syllable_id("shi").unwrap(),
            syllable_id("zhi").unwrap(),
            syllable_id("di").unwrap(),
        ])
        .unwrap();

        // 1. G3a must NOT reject `时之笛` when `base_top1` is `是质地` (`地` is read `di`, not `de`).
        mem.record_commit(&model, "shizhidi", "时之笛", "", Some("是质地"), Some("是质地"));
        assert_eq!(mem.staged_oov_for_key(szd_key), vec!["时之笛".to_owned()]);
        mem.record_commit(&model, "shizhidi", "时之笛", "", Some("是质地"), Some("是质地"));
        let active = mem.active_entries_for_key(szd_key);
        assert_eq!(active.len(), 1);
        assert_eq!(active[0].word, "时之笛");
        assert!(active[0].boost >= 5.0);

        // 2. Stop/function words (`我` / `的`) flanking piece-by-piece typing flush `林子轩` cleanly.
        let lzx_key = pack_exact(&[
            syllable_id("lin").unwrap(),
            syllable_id("zi").unwrap(),
            syllable_id("xuan").unwrap(),
        ])
        .unwrap();
        for _ in 0..2 {
            mem.record_commit(&model, "wo", "我", "", Some("我"), Some("我"));
            mem.record_commit(&model, "lin", "林", "", Some("林"), Some("林"));
            mem.record_commit(&model, "zi", "子", "", Some("子"), Some("子"));
            mem.record_commit(&model, "xuan", "轩", "", Some("轩"), Some("轩"));
            mem.record_commit(&model, "de", "的", "", Some("的"), Some("的"));
        }
        let lzx_active = mem.active_entries_for_key(lzx_key);
        assert_eq!(lzx_active.len(), 1);
        assert_eq!(lzx_active[0].word, "林子轩");
    }

    #[test]
    fn cross_commit_oov_and_persistence_roundtrip() {
        let model = make_user_test_model();
        let mut mem = UserMemory::default();
        let lzx_key = pack_exact(&[
            syllable_id("lin").unwrap(),
            syllable_id("zi").unwrap(),
            syllable_id("xuan").unwrap(),
        ])
        .unwrap();

        for _ in 0..2 {
            mem.record_commit(&model, "lin", "林", "", Some("林"), Some("林"));
            mem.record_commit(&model, "zi", "子", "", Some("子"), Some("子"));
            mem.record_commit(&model, "xuan", "轩", "", Some("轩"), Some("轩"));
            mem.flush_compose_run(&model);
        }

        let active = mem.active_entries_for_key(lzx_key);
        assert_eq!(active.len(), 1);
        assert_eq!(active[0].word, "林子轩");
        assert!(active[0].is_oov);
        assert!(active[0].boost >= 3.0);

        let tmp = std::env::temp_dir().join("ime_user_dict_roundtrip_test.tsv");
        mem.save(&tmp).unwrap();
        let reloaded = UserMemory::load(&tmp, &model, LearnConfig::default()).unwrap();
        let _ = std::fs::remove_file(&tmp);

        let reloaded_active = reloaded.active_entries_for_key(lzx_key);
        assert_eq!(reloaded_active.len(), 1);
        assert_eq!(reloaded_active[0].word, "林子轩");
        assert!((reloaded_active[0].boost - active[0].boost).abs() < 1e-4);
    }

    #[test]
    fn load_or_recover_tolerates_bom_and_preserves_unreadable_files() {
        let model = make_user_test_model();
        let dir = std::env::temp_dir().join(format!("pyn_user_dict_recover_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        // Missing file: fresh memory, nothing to report.
        let missing = UserMemory::load_or_recover(&dir.join("none.tsv"), &model, LearnConfig::default());
        assert!(missing.can_save && missing.warning.is_none() && missing.memory.is_empty());

        // Re-saved with a UTF-8 BOM, CRLF line ends and one GBK-encoded line: the valid entries
        // load, and the untouched original is kept next to the dict.
        let path = dir.join("user_dict.tsv");
        let mut bytes = b"\xEF\xBB\xBF".to_vec();
        bytes.extend_from_slice(format!("{USER_DICT_MAGIC}\tstep=7\n").as_bytes());
        bytes.extend_from_slice(b"E\tkubernetes\t3.000000\t5\t0\r\n");
        bytes.extend_from_slice(b"E\tweixin\t3.000000\t5\t0\n");
        bytes.extend_from_slice(b"W\t\xC4\xE3\xBA\xC3\tni,hao\t3.0\t5\t0\n");
        std::fs::write(&path, &bytes).unwrap();
        let loaded = UserMemory::load_or_recover(&path, &model, LearnConfig::default());
        assert!(loaded.can_save);
        assert!(loaded.warning.as_deref().is_some_and(|w| w.contains("1 unreadable")));
        assert_eq!(loaded.memory.stats().active_english_words, 2);
        assert!(path.exists());
        let copies: Vec<std::path::PathBuf> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| p.to_string_lossy().contains("user_dict.tsv.corrupt-"))
            .collect();
        assert_eq!(copies.len(), 1);
        assert_eq!(std::fs::read(&copies[0]).unwrap(), bytes);

        // A file with a broken header is moved aside, never left in place to be overwritten.
        let broken = dir.join("broken.tsv");
        std::fs::write(&broken, b"not a pyn dict\n").unwrap();
        let loaded = UserMemory::load_or_recover(&broken, &model, LearnConfig::default());
        assert!(loaded.can_save);
        assert!(loaded.memory.is_empty());
        assert!(loaded.warning.is_some());
        assert!(!broken.exists());

        // A dict that cannot be opened right now (here: access denied on a directory) is left in
        // place and must not be saved over this session.
        let locked = dir.join("locked.tsv");
        std::fs::create_dir_all(&locked).unwrap();
        let loaded_locked = UserMemory::load_or_recover(&locked, &model, LearnConfig::default());
        assert!(!loaded_locked.can_save);
        assert!(loaded_locked.warning.is_some());
        assert!(locked.exists());

        // Saving and reloading a clean dict round-trips without warnings.
        let clean = dir.join("clean.tsv");
        loaded.memory.save(&clean).unwrap();
        let again = UserMemory::load_or_recover(&clean, &model, LearnConfig::default());
        assert!(again.warning.is_none() && again.can_save);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn long_english_guardrails_learning_case_undo_and_persistence() {
        let model = make_user_test_model();
        let mut mem = UserMemory::default();

        // Guardrails: short words, paths/URLs, hash/digits, repeated-letter spam are rejected.
        for bad in [
            "rust",
            "test",
            "12345",
            "http://a.cn",
            "src/main.rs",
            "a1b2c3d4e5",
            "aaaaa",
            "hahaha",
            "ababab",
            "user__dict",
            "user_",
            "_user_dict",
        ] {
            assert!(!is_learnable_english(bad), "expected {bad:?} to be rejected");
            mem.record_commit(&model, bad, bad, "", None, None);
            mem.record_commit(&model, bad, bad, "", None, None);
        }
        assert_eq!(mem.stats().active_english_words, 0);
        assert!(mem.is_empty());

        // Valid long English words and identifiers pass guardrails.
        for good in [
            "antigravity",
            "NiloToon",
            "Input_Engine",
            "README.md",
            "config.json",
            "Pyn-IME",
            "don't",
            "llama3",
        ] {
            assert!(is_learnable_english(good), "expected {good:?} to be learnable");
        }

        // 1st commit only stages (not active yet).
        let d1 = mem.record_commit(&model, "antig", "antigravity", "", None, None);
        assert_eq!(mem.stats().active_english_words, 0);
        assert_eq!(mem.stats().staged_words, 1);
        assert!(mem.suggest_english_words("antig", 5).is_empty());

        // Undo demotes & adds strike, raising threshold from 1.5 to 2.5.
        mem.undo_commit(d1);
        assert!(mem.suggest_english_words("antig", 5).is_empty());
        mem.record_commit(&model, "antig", "antigravity", "", None, None);
        mem.record_commit(&model, "antig", "antigravity", "", None, None);
        assert!(mem.suggest_english_words("antig", 5).is_empty());
        mem.record_commit(&model, "antig", "antigravity", "", None, None);
        assert_eq!(mem.suggest_english_words("antig", 5), vec!["antigravity"]);
        assert_eq!(mem.suggest_english_words("Antig", 5), vec!["Antigravity"]);
        assert_eq!(mem.suggest_english_words("ANTIG", 5), vec!["ANTIGRAVITY"]);

        // CamelCase & identifier casing preservation (`NiloToon`, `Input_Engine`, `README.md`).
        mem.record_commit(&model, "NiloToon", "NiloToon", "", None, None);
        mem.record_commit(&model, "nilotoon", "nilotoon", "", None, None);
        assert_eq!(mem.suggest_english_words("nilo", 5), vec!["NiloToon"]);
        assert_eq!(mem.suggest_english_words("NiloT", 5), vec!["NiloToon"]);
        // Case-sensitive internal uppercase query `InP` must NOT match `Input_Engine`.
        mem.record_commit(&model, "Input_Engine", "Input_Engine", "", None, None);
        mem.record_commit(&model, "Input_Engine", "Input_Engine", "", None, None);
        assert_eq!(mem.suggest_english_words("input_", 5), vec!["Input_Engine"]);
        assert_eq!(mem.suggest_english_words("Input_E", 5), vec!["Input_Engine"]);
        assert!(mem.suggest_english_words("InP", 5).is_empty());

        // Frequency ordering: more frequent `antigravity` beats `antimatter` on `anti`.
        mem.record_commit(&model, "antimatter", "antimatter", "", None, None);
        mem.record_commit(&model, "antimatter", "antimatter", "", None, None);
        assert_eq!(
            mem.suggest_english_words("anti", 5),
            vec!["antigravity", "antimatter"]
        );

        // Persistence roundtrip in `user_dict.tsv`.
        let tmp = std::env::temp_dir().join("ime_user_dict_english_roundtrip_test.tsv");
        mem.save(&tmp).unwrap();
        let reloaded = UserMemory::load(&tmp, &model, LearnConfig::default()).unwrap();
        let _ = std::fs::remove_file(&tmp);
        assert_eq!(
            reloaded.suggest_english_words("anti", 5),
            vec!["antigravity", "antimatter"]
        );
        assert_eq!(reloaded.suggest_english_words("nilo", 5), vec!["NiloToon"]);
        assert_eq!(
            reloaded.suggest_english_words("input_", 5),
            vec!["Input_Engine"]
        );
    }

    /// A tiny model: `words` in id order (the first three must be `<bos>`, `<eos>`, `<pause>`)
    /// and exact readings `(word, "syl syl")`.
    fn tiny_model(words: &[&str], readings: &[(&str, &str)]) -> Model {
        let mut word_offsets = Vec::with_capacity(words.len() + 1);
        let mut word_bytes = Vec::new();
        for w in words {
            word_offsets.push(word_bytes.len() as u32);
            word_bytes.extend_from_slice(w.as_bytes());
        }
        word_offsets.push(word_bytes.len() as u32);
        let n = words.len();
        let mut unigram_logp = vec![-6.0_f32; n];
        unigram_logp[EOS_ID as usize] = -2.0;
        unigram_logp[PAUSE_ID as usize] = -2.5;
        let unigram_bow = vec![-0.5_f32; n];
        let mut pairs: Vec<(u64, LexEntry)> = readings
            .iter()
            .map(|&(word, syls)| {
                let word_id = words.iter().position(|w| *w == word).expect("listed word") as u32;
                (key_of(syls), LexEntry { word_id, reading_logp: 0.0 })
            })
            .collect();
        pairs.sort_by_key(|p| p.0);
        let mut keys = Vec::new();
        let mut ranges = vec![0u32];
        let mut entries = Vec::new();
        for (k, e) in pairs {
            if keys.last().copied() != Some(k) {
                if !keys.is_empty() {
                    ranges.push(entries.len() as u32);
                }
                keys.push(k);
            }
            entries.push(e);
        }
        ranges.push(entries.len() as u32);
        Model::from_parts(
            word_offsets,
            word_bytes,
            unigram_logp,
            unigram_bow,
            LexTable { keys, ranges, entries },
            std::array::from_fn(|_| Vec::new()),
            LexTable::default(),
            LexTable::default(),
            vec![0u32; n + 1],
            Vec::new(),
            Vec::new(),
            Vec::new(),
            vec![0u32],
            Vec::new(),
            Vec::new(),
        )
    }

    fn key_of(syls: &str) -> u64 {
        let ids: Vec<SyllableId> = syls.split(' ').map(|s| syllable_id(s).expect("syllable")).collect();
        pack_exact(&ids).unwrap()
    }

    /// `重` reads `chong` and `zhong`, so the new word `重庆市` can be learned under two readings.
    fn dict_test_model() -> Model {
        tiny_model(
            &[
                "<bos>", "<eos>", "<pause>", "重", "庆", "市", "中", "国", "中国", "人", "民", "人民",
                "权", "力", "利", "权力", "权利",
            ],
            &[
                ("重", "chong"),
                ("重", "zhong"),
                ("庆", "qing"),
                ("市", "shi"),
                ("中", "zhong"),
                ("国", "guo"),
                ("中国", "zhong guo"),
                ("人", "ren"),
                ("民", "min"),
                ("人民", "ren min"),
                ("权", "quan"),
                ("力", "li"),
                ("利", "li"),
                ("权力", "quan li"),
                ("权利", "quan li"),
            ],
        )
    }

    fn scratch_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("pyn_user_dict_{name}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn assert_same_rows(a: &[UserWordView], b: &[UserWordView]) {
        assert_eq!(a.len(), b.len(), "{a:?}\nvs\n{b:?}");
        for (x, y) in a.iter().zip(b) {
            assert_eq!(
                (&x.text, &x.pinyin, x.kind, x.active, x.last_step),
                (&y.text, &y.pinyin, y.kind, y.active, y.last_step)
            );
            assert!((x.count - y.count).abs() < 1e-4, "{x:?} vs {y:?}");
        }
    }

    #[test]
    fn list_words_shows_words_and_english_most_recent_first() {
        let model = dict_test_model();
        let mut mem = UserMemory::default();
        assert!(mem.list_words().is_empty());

        // A staged dictionary word (`权利` over the base `权力`) with a bigram after `中国`; `ok`
        // is not learnable and ends the run of short pieces.
        mem.record_commit(&model, "quanli", "权利", "中国", Some("权力"), Some("权力"));
        mem.record_commit(&model, "ok", "ok", "", None, None);
        // A confirmed new word and a confirmed English word.
        for _ in 0..2 {
            mem.record_commit(&model, "chongqingshi", "重庆市", "", None, None);
        }
        for _ in 0..2 {
            mem.record_commit(&model, "Pyn-IME", "Pyn-IME", "", None, None);
        }
        // An undone pick leaves only a strike, which is not a learned word.
        let d = mem.record_commit(&model, "zhongqingshi", "重庆市", "", None, None);
        mem.undo_commit(d);
        assert_eq!(mem.bigram_total, 1);

        let rows = mem.list_words();
        let summary: Vec<(&str, &str, UserWordKind, bool)> = rows
            .iter()
            .map(|r| (r.text.as_str(), r.pinyin.as_str(), r.kind, r.active))
            .collect();
        assert_eq!(
            summary,
            vec![
                ("Pyn-IME", "", UserWordKind::English, true),
                ("重庆市", "chong qing shi", UserWordKind::NewWord, true),
                ("权利", "quan li", UserWordKind::Phrase, false),
            ]
        );
        assert!(rows.windows(2).all(|w| w[0].last_step > w[1].last_step));
        assert_eq!(rows[0].last_step, mem.step);
        assert!((rows[0].count - 2.0).abs() < 1e-3);
        assert!((rows[2].count - 1.0).abs() < 1e-3);
        assert_eq!(UserWordKind::NewWord.as_str(), "new_word");

        // `active` describes the entry, not the global switch.
        mem.set_enabled(false);
        assert_same_rows(&mem.list_words(), &rows);
    }

    #[test]
    fn forget_word_removes_every_reading_its_bigrams_and_english_and_allows_relearning() {
        let model = dict_test_model();
        let mut mem = UserMemory::default();
        let chong = key_of("chong qing shi");
        let zhong = key_of("zhong qing shi");
        let zhongguo = model.word_id("中国").unwrap();
        for _ in 0..2 {
            mem.record_commit(&model, "chongqingshi", "重庆市", "中国", None, None);
            mem.record_commit(&model, "zhongqingshi", "重庆市", "", None, None);
            mem.record_commit(&model, "renmin", "人民", "中国", None, None);
            mem.record_commit(&model, "Chongqing", "Chongqing", "", None, None);
        }
        assert_eq!(mem.active_entries_for_key(chong).len(), 1);
        assert_eq!(mem.active_entries_for_key(zhong).len(), 1);
        assert!(mem.active_bigram_boost(zhongguo, "重庆市") > 0.0);
        assert!(mem.active_bigram_boost(zhongguo, "人民") > 0.0);
        assert_eq!(mem.suggest_english_words("chong", 5), vec!["Chongqing"]);

        // Both readings and the bigram that ends in it; the English word is another entry.
        assert_eq!(mem.forget_word("重庆市"), 3);
        assert!(mem.active_entries_for_key(chong).is_empty());
        assert!(mem.active_entries_for_key(zhong).is_empty());
        assert!(mem.staged_oov_for_key(chong).is_empty());
        assert!(!mem.by_key.contains_key(&chong) && !mem.by_key.contains_key(&zhong));
        assert_eq!(mem.active_bigram_boost(zhongguo, "重庆市"), 0.0);
        assert!(mem.active_bigram_boost(zhongguo, "人民") > 0.0);
        assert_eq!(mem.bigram_total, 1);
        assert!(mem.list_words().iter().all(|r| r.text != "重庆市"));
        assert_eq!(mem.suggest_english_words("chong", 5), vec!["Chongqing"]);

        // English is matched case-insensitively; a previous word takes its bigrams along.
        assert_eq!(mem.forget_word("CHONGQING"), 1);
        assert!(mem.suggest_english_words("chong", 5).is_empty());
        assert_eq!(mem.forget_word("中国"), 1);
        assert_eq!(mem.active_bigram_boost(zhongguo, "人民"), 0.0);
        assert_eq!(mem.bigram_total, 0);
        assert!(mem.bigrams.is_empty());
        assert_eq!(mem.forget_word("重庆市"), 0);
        assert_eq!(mem.forget_word(" "), 0);
        assert_eq!(mem.list_words().len(), 1, "人民 stays");

        // Gone for good: an undo recorded before the forget does not bring it back, and the word
        // is learned again from scratch, without a strike.
        let d = mem.record_commit(&model, "chongqingshi", "重庆市", "", None, None);
        assert_eq!(mem.forget_word("重庆市"), 1);
        mem.undo_commit(d);
        assert!(mem.words.keys().all(|k| k.1 != "重庆市"));
        for _ in 0..2 {
            mem.record_commit(&model, "chongqingshi", "重庆市", "", None, None);
        }
        assert_eq!(mem.active_entries_for_key(chong).len(), 1);
        assert_eq!(mem.words[&(chong, "重庆市".to_owned())].undo_strikes, 0);
    }

    #[test]
    fn export_then_import_round_trips_exactly_and_is_idempotent() {
        let model = dict_test_model();
        let dir = scratch_dir("roundtrip");
        let path = dir.join("export.tsv");

        let mut src = UserMemory::default();
        for _ in 0..3 {
            src.record_commit(&model, "chongqingshi", "重庆市", "中国", None, None);
        }
        src.record_commit(&model, "quanli", "权利", "", Some("权力"), Some("权力"));
        src.record_commit(&model, "ok", "ok", "", None, None);
        for _ in 0..2 {
            src.record_commit(&model, "NiloToon", "NiloToon", "", None, None);
        }
        let d = src.record_commit(&model, "zhongqingshi", "重庆市", "", None, None);
        src.undo_commit(d);
        src.export_to(&path).unwrap();

        // Into an empty memory: the file's clock is adopted and everything comes back.
        let mut dst = UserMemory::default();
        let report = dst.import_from(&path, &model).unwrap();
        assert_eq!(report, ImportReport { added: 3, merged: 0, skipped: 0 });
        assert_eq!(dst.step, src.step);
        assert_same_rows(&dst.list_words(), &src.list_words());
        assert_eq!(dst.bigram_total, 1);
        let zhongguo = model.word_id("中国").unwrap();
        assert!(
            (dst.active_bigram_boost(zhongguo, "重庆市") - src.active_bigram_boost(zhongguo, "重庆市"))
                .abs()
                < 1e-4
        );
        // The strike-only entry (undone `zhong qing shi`) comes along silently.
        let struck = &dst.words[&(key_of("zhong qing shi"), "重庆市".to_owned())];
        assert_eq!((struck.undo_strikes, struck.count), (1, 0.0));

        // Importing the same file again changes nothing.
        let again = dst.import_from(&path, &model).unwrap();
        assert_eq!(again, ImportReport { added: 0, merged: 3, skipped: 0 });
        assert_same_rows(&dst.list_words(), &src.list_words());
        assert_eq!(dst.bigram_total, 1);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn import_rebases_ages_merges_counts_and_respects_capacity() {
        let model = dict_test_model();
        let dir = scratch_dir("rebase");
        let path = dir.join("other.tsv");
        // A dictionary from a device whose clock ran much further than ours.
        std::fs::write(
            &path,
            format!(
                "{USER_DICT_MAGIC}\tstep=100000\n\
                 W\t权利\tquan,li\t3.000000\t99990\t0\n\
                 W\t重庆市\tchong,qing,shi\t4.000000\t20000\t0\n\
                 E\tNiloToon\t2.000000\t100000\t0\n\
                 B\t中国\t重庆市\t2.000000\t99000\n"
            ),
        )
        .unwrap();
        let half_life = LearnConfig::default().decay_half_life;

        let mut mem = UserMemory::default();
        for _ in 0..50 {
            mem.record_commit(&model, "ok", "ok", "", None, None);
        }
        mem.record_commit(&model, "quanli", "权利", "", Some("权力"), Some("权力"));
        let now = mem.step;
        assert_eq!(now, 51);
        let report = mem.import_from(&path, &model).unwrap();
        assert_eq!(report, ImportReport { added: 2, merged: 1, skipped: 0 });
        assert_eq!(mem.step, now, "importing does not move our clock");

        let rows = mem.list_words();
        let row = |text: &str| rows.iter().find(|r| r.text == text).unwrap().clone();
        // Ten steps old there and here; the larger count wins, stamped with our newer use.
        let quanli = row("权利");
        assert_eq!(quanli.last_step, now);
        assert!((quanli.count - 3.0 * 0.5_f32.powf(10.0 / half_life)).abs() < 1e-3);
        assert!(quanli.active);
        // Older than our whole history: folded into the count, so it is as faded as there.
        let cq = row("重庆市");
        assert_eq!(cq.last_step, 0);
        assert!((cq.count - 4.0 * 0.5_f32.powf(80000.0 / half_life)).abs() < 1e-4);
        assert!(!cq.active);
        let nilo = row("NiloToon");
        assert_eq!((nilo.last_step, nilo.active), (now, true));
        let zhongguo = model.word_id("中国").unwrap();
        let bigram = mem.find_bigram_entry(zhongguo, "重庆市").unwrap();
        assert!(
            (decayed_count(bigram.count, bigram.last_step, now, half_life)
                - 2.0 * 0.5_f32.powf(1000.0 / half_life))
                .abs()
                < 1e-3
        );
        // Keeps decaying from here like any other entry.
        for _ in 0..8000 {
            mem.record_commit(&model, "ok", "ok", "", None, None);
        }
        let later = mem.list_words();
        let quanli_later = later.iter().find(|r| r.text == "权利").unwrap();
        assert!((quanli_later.count - quanli.count / 2.0).abs() < 1e-3);

        // Capacity: with room for two words the weakest import is evicted again and reported
        // as skipped.
        let mut small = UserMemory::new(LearnConfig {
            max_words: 2,
            ..LearnConfig::default()
        });
        small.record_commit(&model, "renmin", "人民", "", None, None);
        let report = small.import_from(&path, &model).unwrap();
        assert_eq!(report, ImportReport { added: 2, merged: 0, skipped: 1 });
        let texts: Vec<String> = small.list_words().into_iter().map(|r| r.text).collect();
        assert_eq!(small.words.len(), 2);
        assert!(texts.contains(&"人民".to_owned()) && texts.contains(&"权利".to_owned()));
        assert!(!texts.contains(&"重庆市".to_owned()));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn import_skips_bad_lines_and_rejects_unreadable_files() {
        let model = dict_test_model();
        let dir = scratch_dir("bad_import");
        let mut mem = UserMemory::default();
        mem.record_commit(&model, "renmin", "人民", "", None, None);
        let before = mem.list_words();

        // Missing file, not a dictionary, empty file: an error, and nothing changes.
        let err = mem.import_from(&dir.join("missing.tsv"), &model).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::NotFound);
        let not_dict = dir.join("not_dict.tsv");
        std::fs::write(&not_dict, "W\t权利\tquan,li\t3.0\t1\t0\n").unwrap();
        let err = mem.import_from(&not_dict, &model).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        let empty = dir.join("empty.tsv");
        std::fs::write(&empty, b"\xEF\xBB\xBF").unwrap();
        let err = mem.import_from(&empty, &model).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert_eq!(mem.list_words(), before);

        // BOM, CRLF, comments and blank lines are fine; every unusable line is counted.
        let path = dir.join("mixed.tsv");
        let mut bytes = b"\xEF\xBB\xBF".to_vec();
        bytes.extend_from_slice(format!("{USER_DICT_MAGIC}\tstep=10\r\n").as_bytes());
        for line in [
            "# exported by hand",
            "",
            "W\t权利\tquan,li\t2.000000\t9\t0",
            "E\tNiloToon\t2.000000\t10\t0",
            "W\t权利\tquan\t2.0\t9\t0",
            "W\t权利\tquan,xx\t2.0\t9\t0",
            "W\t权利\tquan,lie\t2.0\t9\t0",
            "W\t权利\tquan,li\tabc\t9\t0",
            "W\t权利\tquan,li\tinf\t9\t0",
            "W\t权利\tquan,li\t2.0\t9",
            "B\t不存在\t权利\t2.0\t9",
            "E\tab\t2.0\t9\t0",
            "X\twhatever",
        ] {
            bytes.extend_from_slice(line.as_bytes());
            bytes.extend_from_slice(b"\r\n");
        }
        // `权利` re-encoded as GBK by an external editor.
        bytes.extend_from_slice(b"W\t\xC8\xA8\xC0\xFB\tquan,li\t2.0\t9\t0\r\n");
        std::fs::write(&path, &bytes).unwrap();
        let report = mem.import_from(&path, &model).unwrap();
        assert_eq!(report, ImportReport { added: 2, merged: 0, skipped: 10 });
        let texts: Vec<String> = mem.list_words().into_iter().map(|r| r.text).collect();
        assert_eq!(texts.len(), 3);
        assert!(texts.contains(&"权利".to_owned()) && texts.contains(&"NiloToon".to_owned()));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn undo_strikes_fade_with_steps_and_are_forgiven_after_reconfirming() {
        let model = dict_test_model();
        let key = key_of("chong qing shi");
        let entry_of = |mem: &UserMemory| mem.words.get(&(key, "重庆市".to_owned())).cloned();
        let pick = |mem: &mut UserMemory| {
            mem.record_commit(&model, "chongqingshi", "重庆市", "", None, None)
        };
        let base = LearnConfig::default().min_confirm_count;

        // Mis-pick and undo at once, twice: the bar stays raised, so two more accidental picks
        // neither offer nor promote the word.
        let mut mem = UserMemory::default();
        for _ in 0..2 {
            let d = pick(&mut mem);
            mem.undo_commit(d);
        }
        assert_eq!(entry_of(&mem).unwrap().undo_strikes, 2);
        pick(&mut mem);
        assert!(mem.staged_oov_for_key(key).is_empty());
        pick(&mut mem);
        assert!(mem.active_entries_for_key(key).is_empty());

        // A fresh strike: two picks are not enough; the third, deliberate one promotes the word
        // and forgives the strike. Undoing that very pick restores it, plus one more.
        let mut mem = UserMemory::default();
        let d = pick(&mut mem);
        mem.undo_commit(d);
        pick(&mut mem);
        pick(&mut mem);
        assert!(mem.active_entries_for_key(key).is_empty());
        let d3 = pick(&mut mem);
        assert_eq!(mem.active_entries_for_key(key).len(), 1);
        assert_eq!(entry_of(&mem).unwrap().undo_strikes, 0);
        mem.undo_commit(d3);
        assert!(mem.active_entries_for_key(key).is_empty());
        assert_eq!(entry_of(&mem).unwrap().undo_strikes, 2);

        // A single strike followed by a lot of other typing fades: after two half-lives the bar
        // is almost back to normal, the word is offered again and two picks promote it.
        let mut mem = UserMemory::default();
        let d = pick(&mut mem);
        mem.undo_commit(d);
        let e = entry_of(&mem).unwrap();
        assert!((mem.effective_threshold(&e) - (base + 1.0)).abs() < 1e-3);
        for _ in 0..4000 {
            mem.record_commit(&model, "ok", "ok", "", None, None);
        }
        let e = entry_of(&mem).unwrap();
        assert!((mem.effective_threshold(&e) - (base + 0.25)).abs() < 1e-3);
        pick(&mut mem);
        assert_eq!(mem.staged_oov_for_key(key), vec!["重庆市".to_owned()]);
        pick(&mut mem);
        assert_eq!(mem.active_entries_for_key(key).len(), 1);
        assert_eq!(entry_of(&mem).unwrap().undo_strikes, 0);

        // The same holds for English words.
        let mut mem = UserMemory::default();
        let d = mem.record_commit(&model, "antig", "antigravity", "", None, None);
        mem.undo_commit(d);
        for _ in 0..4000 {
            mem.record_commit(&model, "ok", "ok", "", None, None);
        }
        for _ in 0..2 {
            mem.record_commit(&model, "antig", "antigravity", "", None, None);
        }
        assert_eq!(mem.suggest_english_words("antig", 5), vec!["antigravity"]);
        assert_eq!(mem.english_words["antigravity"].undo_strikes, 0);
    }

    #[test]
    fn strike_steps_persist_and_faded_strike_only_entries_are_dropped() {
        let model = dict_test_model();
        let dir = scratch_dir("strikes");
        let path = dir.join("user_dict.tsv");
        let key = (key_of("chong qing shi"), "重庆市".to_owned());

        let mut mem = UserMemory::default();
        for _ in 0..10 {
            mem.record_commit(&model, "ok", "ok", "", None, None);
        }
        let d = mem.record_commit(&model, "chongqingshi", "重庆市", "", None, None);
        mem.undo_commit(d);
        mem.record_commit(&model, "chongqingshi", "重庆市", "", None, None);
        mem.save(&path).unwrap();
        let reloaded = UserMemory::load(&path, &model, LearnConfig::default()).unwrap();
        let (a, b) = (&mem.words[&key], &reloaded.words[&key]);
        assert_eq!((b.undo_strikes, b.strike_step), (a.undo_strikes, a.strike_step));
        assert_eq!((b.undo_strikes, b.strike_step), (1, 10));

        // Older files have no strike column: strikes count from the last use.
        std::fs::write(
            &path,
            format!("{USER_DICT_MAGIC}\tstep=5000\nW\t重庆市\tchong,qing,shi\t1.000000\t1000\t1\n"),
        )
        .unwrap();
        let old = UserMemory::load(&path, &model, LearnConfig::default()).unwrap();
        let e = &old.words[&key];
        assert_eq!(e.strike_step, 1000);
        assert!((old.effective_threshold(e) - (LearnConfig::default().min_confirm_count + 0.25)).abs() < 1e-3);

        // A strike-only entry is kept while it matters and dropped once it has faded.
        let mut mem = UserMemory::default();
        let d = mem.record_commit(&model, "chongqingshi", "重庆市", "", None, None);
        mem.undo_commit(d);
        mem.save(&path).unwrap();
        assert!(std::fs::read_to_string(&path).unwrap().contains("重庆市"));
        for _ in 0..9000 {
            mem.record_commit(&model, "ok", "ok", "", None, None);
        }
        mem.save(&path).unwrap();
        assert!(!std::fs::read_to_string(&path).unwrap().contains("重庆市"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn undo_ignores_unrecorded_and_stale_deltas() {
        let model = dict_test_model();
        let mut mem = UserMemory::default();
        for _ in 0..3 {
            mem.record_commit(&model, "ok", "ok", "", None, None);
        }

        // Paused: nothing was recorded, so undo must not rewind the clock to zero.
        mem.set_recording_paused(true);
        let d = mem.record_commit(&model, "chongqingshi", "重庆市", "", None, None);
        mem.undo_commit(d);
        assert_eq!(mem.step, 3);
        assert!(mem.words.is_empty());
        mem.set_recording_paused(false);

        // Recorded before a clear: undo would resurrect a strike entry and the old clock.
        let d = mem.record_commit(&model, "chongqingshi", "重庆市", "", None, None);
        mem.clear();
        mem.undo_commit(d);
        assert_eq!(mem.step, 0);
        assert!(mem.is_empty());

        // Recorded in another memory (e.g. before the dictionary was reloaded).
        let mut other = UserMemory::default();
        let d = other.record_commit(&model, "chongqingshi", "重庆市", "", None, None);
        mem.undo_commit(d);
        assert!(mem.is_empty());
        assert_eq!(mem.step, 0);
    }
}
