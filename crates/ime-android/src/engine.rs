//! Platform-neutral mobile IME controller wrapping `ime-core` + `ime-ipc::session`.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use ime_core::decoder::{
    decode_rich_with_user, decode_with_user, predict_next_words, CandidateKind, DecoderConfig,
};
use ime_core::quick::{
    is_v_mode, quick_candidates, CustomPhrases, LocalDateTime, QuickCandidate, QuickOptions,
};
use ime_core::user_dict::{
    is_learnable_english, LearnConfig, LearnDelta, UserMemory, UserWordView,
};
use ime_core::{FuzzyRules, Model, Reranker};
use ime_ipc::english::suggest_english_candidates_with_learned;
use ime_ipc::protocol::{WireCandidate, WireCandidateKind};
use ime_ipc::session::{InputMode, KeyAction, KeyEvent, KeyModifiers, SessionController};
use serde::{Deserialize, Serialize};

const MAX_MOBILE_CANDIDATES: usize = 120;
/// Next-word suggestions offered after a commit.
const MAX_PREDICTIONS: usize = 8;
/// Characters of text before the caret handed to next-word prediction.
const PREDICTION_CONTEXT_CHARS: usize = 32;

#[derive(Debug, Clone, Serialize)]
pub struct ActionPayload {
    pub action: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub commit_text: Option<String>,
    pub undo_previous: bool,
    pub composing: bool,
    pub mode: &'static str,
    pub inline_preedit: String,
    pub panel_preedit: String,
    pub candidates: Vec<String>,
    pub single_char_mode: bool,
    pub latency_ms: f32,
    /// Next-word suggestions after a commit (empty otherwise).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub predictions: Vec<String>,
    /// Set when the engine failed internally; the action is then a plain `pass_through`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl ActionPayload {
    /// Neutral answer when no engine is loaded or a call failed: the host handles the key.
    pub fn pass_through(mode: &'static str, error: Option<String>) -> Self {
        Self {
            action: "pass_through",
            commit_text: None,
            undo_previous: false,
            composing: false,
            mode,
            inline_preedit: String::new(),
            panel_preedit: String::new(),
            candidates: Vec::new(),
            single_char_mode: false,
            latency_ms: 0.0,
            predictions: Vec::new(),
            error,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct InitPayload {
    pub ok: bool,
    pub load_ms: f32,
    pub reranker_loaded: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct StatsPayload {
    pub ready: bool,
    pub reranker_loaded: bool,
    pub use_reranker: bool,
    pub learning_enabled: bool,
    pub recording_paused: bool,
    pub cs_ai_boost: bool,
    pub total_steps: u64,
    pub active_vocab_words: usize,
    pub active_oov_words: usize,
    pub active_english_words: usize,
    pub staged_words: usize,
    pub active_bigrams: usize,
    pub last_latency_ms: f32,
    pub custom_phrases: usize,
    /// Why the saved dictionary could not be loaded cleanly (it was set aside), if so.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user_dict_warning: Option<String>,
}

impl StatsPayload {
    /// Stats reported before the engine is loaded.
    pub fn not_ready() -> Self {
        Self {
            use_reranker: true,
            learning_enabled: true,
            ..Self::default()
        }
    }
}

/// Settings pushed from the app as JSON (`nativeApplySettings`); missing fields keep defaults.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(default)]
pub struct EngineSettings {
    pub use_reranker: bool,
    /// "使用已学词": learned words affect ranking at all.
    pub learning_enabled: bool,
    /// "暂停记录新词" (also forced in private fields): keep using learned words, record nothing.
    pub learning_paused: bool,
    pub cs_ai_boost: bool,
    pub chinese_punct: bool,
    /// Fuzzy-pinyin rule ids (`ime_core::FuzzyRules::IDS`); unknown ids are ignored.
    pub fuzzy_rules: Vec<String>,
    pub typo_correction: bool,
    /// Built-in quick candidates (`rq` / `sj` / `xq`, `v` + digits).
    pub quick_input: bool,
    /// Candidates from the user's custom phrases.
    pub custom_phrases: bool,
    /// Next-word suggestions after a commit.
    pub predict_next: bool,
    /// Local time zone offset from UTC in minutes, for quick date / time candidates.
    pub tz_offset_minutes: i32,
}

impl Default for EngineSettings {
    fn default() -> Self {
        Self {
            use_reranker: true,
            learning_enabled: true,
            learning_paused: false,
            cs_ai_boost: false,
            chinese_punct: true,
            fuzzy_rules: Vec::new(),
            typo_correction: false,
            quick_input: true,
            custom_phrases: true,
            predict_next: true,
            tz_offset_minutes: 0,
        }
    }
}

/// One learned entry for the dictionary-management screen.
#[derive(Debug, Clone, Serialize)]
pub struct UserWordItem {
    pub text: String,
    pub pinyin: String,
    /// `phrase`, `new_word` or `english` (`UserWordKind::as_str`).
    pub kind: &'static str,
    pub count: f32,
    pub active: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct UserWordsPayload {
    /// Entries matching the query, before paging.
    pub total: usize,
    pub items: Vec<UserWordItem>,
}

/// Result of a dictionary-management operation (clear / export / import).
#[derive(Debug, Clone, Default, Serialize)]
pub struct DictOpPayload {
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// `unsupported` when this engine build cannot do it yet, `not_ready` before the model loads.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_kind: Option<&'static str>,
    /// Where `clear` copied the old dictionary.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub backup: Option<String>,
    pub added: usize,
    pub merged: usize,
    pub skipped: usize,
}

impl DictOpPayload {
    pub fn success() -> Self {
        Self {
            ok: true,
            ..Self::default()
        }
    }

    pub fn failure(err: &io::Error) -> Self {
        Self {
            ok: false,
            error: Some(err.to_string()),
            error_kind: (err.kind() == io::ErrorKind::Unsupported).then_some("unsupported"),
            ..Self::default()
        }
    }

    pub fn not_ready() -> Self {
        Self {
            ok: false,
            error: Some("engine not loaded".to_owned()),
            error_kind: Some("not_ready"),
            ..Self::default()
        }
    }
}

/// A copy of the user dictionary, written without holding the engine lock.
pub struct SaveJob {
    memory: UserMemory,
    path: PathBuf,
}

impl SaveJob {
    pub fn write(&self) -> io::Result<()> {
        write_dict_file(&self.memory, &self.path)
    }
}

pub enum SaveState {
    /// Nothing changed since the last save.
    Clean,
    /// Changed, but the file must not be written this session (it could not be set aside).
    Unsaveable,
    Job(Box<SaveJob>),
}

pub struct MobileEngine {
    model: Arc<Model>,
    reranker: Option<Arc<Reranker>>,
    user: UserMemory,
    user_dict_path: Option<PathBuf>,
    user_dirty: bool,
    user_dict_warning: Option<String>,
    session: SessionController,
    decoder_cfg: DecoderConfig,
    use_reranker: bool,
    last_keys: String,
    last_base_top1: Option<String>,
    last_current_top1: Option<String>,
    last_delta: Option<LearnDelta>,
    last_latency_ms: f32,
    /// Set when a keystroke updated the composition but its decode was deferred (another letter
    /// was already queued). Anything that reads candidates refreshes them first.
    candidates_stale: bool,
    phrases: CustomPhrases,
    quick_opts: QuickOptions,
    tz_offset_minutes: i32,
    predict_next: bool,
    /// Quick candidates in the current list: committing one of them is never learned.
    quick_texts: Vec<String>,
}

impl MobileEngine {
    pub fn load(
        model_path: &Path,
        reranker_path: Option<&Path>,
        user_dict_path: Option<&Path>,
    ) -> Result<(Self, f32), String> {
        let started = Instant::now();
        let model = Model::load(model_path)
            .map_err(|e| format!("failed to load model {}: {e}", model_path.display()))?;
        let model = Arc::new(model);

        let reranker = match reranker_path {
            Some(p) if p.is_file() => match Reranker::load(p) {
                Ok(r) => Some(Arc::new(r)),
                Err(_) => None,
            },
            _ => None,
        };

        let learn_cfg = LearnConfig::default();
        // Never start empty over an unreadable dict and later overwrite it: `load_or_recover`
        // moves or copies a corrupt file aside first, and forbids saving when it has to stay put.
        let (user, user_dict_path, user_dirty, warning) = match user_dict_path {
            Some(p) => {
                let loaded = UserMemory::load_or_recover(p, &model, learn_cfg);
                // A partially readable dict is rewritten as clean UTF-8 at the next save.
                let needs_rewrite = loaded.warning.is_some() && loaded.can_save;
                let save_path = loaded.can_save.then(|| p.to_path_buf());
                (loaded.memory, save_path, needs_rewrite, loaded.warning)
            }
            None => (UserMemory::new(learn_cfg), None, false, None),
        };

        let mut engine = Self::assemble(model, reranker, user);
        engine.user_dict_path = user_dict_path;
        engine.user_dirty = user_dirty;
        engine.user_dict_warning = warning;
        let load_ms = started.elapsed().as_secs_f32() * 1000.0;
        Ok((engine, load_ms))
    }

    pub fn from_parts(model: Arc<Model>, reranker: Option<Arc<Reranker>>) -> Self {
        Self::assemble(model, reranker, UserMemory::new(LearnConfig::default()))
    }

    fn assemble(model: Arc<Model>, reranker: Option<Arc<Reranker>>, user: UserMemory) -> Self {
        let mut session = SessionController::new();
        session.set_page_size(9);
        session.set_shift_toggle_enabled(false);
        session.set_initial_upper_english(false);
        let defaults = EngineSettings::default();
        Self {
            model,
            reranker,
            user,
            user_dict_path: None,
            user_dirty: false,
            user_dict_warning: None,
            session,
            decoder_cfg: DecoderConfig::default(),
            use_reranker: true,
            last_keys: String::new(),
            last_base_top1: None,
            last_current_top1: None,
            last_delta: None,
            last_latency_ms: 0.0,
            candidates_stale: false,
            phrases: CustomPhrases::default(),
            quick_opts: QuickOptions {
                builtin: defaults.quick_input,
                phrases: defaults.custom_phrases,
            },
            tz_offset_minutes: defaults.tz_offset_minutes,
            predict_next: defaults.predict_next,
            quick_texts: Vec::new(),
        }
    }

    pub fn has_reranker(&self) -> bool {
        self.reranker.is_some()
    }

    pub fn set_settings(
        &mut self,
        use_reranker: bool,
        learning_enabled: bool,
        cs_ai_boost: bool,
        chinese_punct: bool,
    ) {
        self.use_reranker = use_reranker;
        self.user.set_enabled(learning_enabled);
        self.decoder_cfg.cs_ai_boost = cs_ai_boost;
        self.session.set_chinese_punct(chinese_punct);
    }

    pub fn apply_settings(&mut self, s: &EngineSettings) {
        self.use_reranker = s.use_reranker;
        self.user.set_enabled(s.learning_enabled);
        if self.user.recording_paused() != s.learning_paused {
            self.user.set_recording_paused(s.learning_paused);
        }
        self.decoder_cfg.cs_ai_boost = s.cs_ai_boost;
        self.decoder_cfg.fuzzy_rules =
            FuzzyRules::from_ids(s.fuzzy_rules.iter().map(String::as_str));
        self.decoder_cfg.typo_correction_enabled = s.typo_correction;
        self.session.set_chinese_punct(s.chinese_punct);
        self.quick_opts = QuickOptions {
            builtin: s.quick_input,
            phrases: s.custom_phrases,
        };
        self.predict_next = s.predict_next;
        self.tz_offset_minutes = s.tz_offset_minutes.clamp(-14 * 60, 14 * 60);
    }

    /// (Re)loads the custom phrases file (a missing file is an empty set); returns the entry count.
    pub fn load_custom_phrases(&mut self, path: &Path) -> io::Result<usize> {
        let phrases = CustomPhrases::load(path)?;
        let count = phrases.len();
        self.phrases = phrases;
        Ok(count)
    }

    /// Re-decode if a deferred keystroke left the candidate list behind the composition.
    fn ensure_fresh(&mut self, context_before: &str) {
        if self.candidates_stale {
            self.candidates_stale = false;
            if self.session.is_composing() {
                if self.session.is_english_composing() {
                    self.refresh_english_candidates_with_user();
                } else {
                    self.refresh_candidates(context_before);
                }
            }
        } else if self.session.is_english_composing() {
            self.refresh_english_candidates_with_user();
        }
    }

    fn refresh_english_candidates_with_user(&mut self) {
        if self.session.take_english_suggest_needed() {
            let keys = self.session.keys().to_owned();
            let learned = self.user.suggest_english_words(&keys, 15);
            let cands = suggest_english_candidates_with_learned(&keys, &learned, 15);
            if !cands.is_empty() {
                self.session.set_candidates(cands);
            }
        }
    }

    pub fn set_mode(&mut self, is_chinese: bool, context_before: &str) -> ActionPayload {
        self.ensure_fresh(context_before);
        let target = if is_chinese {
            InputMode::Chinese
        } else {
            InputMode::English
        };
        if self.session.mode() == target {
            return self.snapshot("consumed", None, false, 0.0);
        }
        // If switching from Chinese to English while composing, commit raw letters cleanly.
        if !is_chinese && self.session.is_composing() {
            let raw = self.session.commit_raw_for_passthrough();
            self.session.set_mode(target);
            self.clear_last_convert();
            return self.snapshot("commit", raw, false, 0.0);
        }
        self.session.set_mode(target);
        if is_chinese && self.session.is_composing() {
            let ms = self.refresh_candidates(context_before);
            return self.snapshot("update", None, false, ms);
        }
        self.snapshot("consumed", None, false, 0.0)
    }

    pub fn handle_char(
        &mut self,
        ch: char,
        is_upper: bool,
        context_before: &str,
    ) -> ActionPayload {
        self.handle_char_ext(ch, is_upper, context_before, true)
    }

    /// `decode = false` defers candidate generation (the caller already has another letter
    /// queued); the composition and inline preedit are still updated.
    pub fn handle_char_ext(
        &mut self,
        ch: char,
        is_upper: bool,
        context_before: &str,
        decode: bool,
    ) -> ActionPayload {
        // Plain letters only extend the keys; anything else may commit, so it needs fresh candidates.
        if !(ch.is_ascii_lowercase() && !is_upper) {
            self.ensure_fresh(context_before);
        }
        let event = if is_upper && ch.is_ascii_alphabetic() {
            KeyEvent::UpperChar(ch.to_ascii_uppercase())
        } else if ch.is_ascii_alphabetic() {
            KeyEvent::Char(ch.to_ascii_lowercase())
        } else {
            KeyEvent::Char(ch)
        };
        let mods = KeyModifiers {
            shift: is_upper,
            ..KeyModifiers::default()
        };
        let prev_char = context_before.chars().last();
        let action = self
            .session
            .handle_key_with_context(event, mods, prev_char);
        self.finish_action_ext(action, context_before, decode)
    }

    pub fn handle_special_key(&mut self, key_kind: i32, context_before: &str) -> ActionPayload {
        self.ensure_fresh(context_before);
        let event = match key_kind {
            0 => KeyEvent::Backspace,
            1 => KeyEvent::Space,
            2 => KeyEvent::Enter,
            3 => KeyEvent::Escape,
            4 => KeyEvent::Char('\''),
            5 => KeyEvent::Tab,
            _ => KeyEvent::Other,
        };
        let prev_char = context_before.chars().last();
        let action = self
            .session
            .handle_key_with_context(event, KeyModifiers::default(), prev_char);
        self.finish_action(action, context_before)
    }

    pub fn pick_candidate(&mut self, index: usize, context_before: &str) -> ActionPayload {
        self.ensure_fresh(context_before);
        let action = self.session.pick_candidate(index);
        self.finish_action(action, context_before)
    }

    pub fn commit_raw(&mut self) -> ActionPayload {
        if let Some(raw) = self.session.commit_raw_for_passthrough() {
            self.clear_last_convert();
            self.snapshot("commit", Some(raw), false, 0.0)
        } else {
            self.snapshot("consumed", None, false, 0.0)
        }
    }

    pub fn commit_with_suffix(&mut self, suffix: &str, context_before: &str) -> ActionPayload {
        self.ensure_fresh(context_before);
        if !self.session.is_composing() {
            self.last_delta = None;
            return self.snapshot("commit", Some(suffix.to_owned()), false, 0.0);
        }
        // Pick the best full candidate if available, else commit raw composing text + suffix.
        let action = if !self.session.all_candidates().is_empty() {
            self.session.handle_key_with_context(
                KeyEvent::Space,
                KeyModifiers::default(),
                context_before.chars().last(),
            )
        } else {
            let had_locked = self.session.has_locked();
            let raw = self.session.commit_raw_for_passthrough().unwrap_or_default();
            let (learn_keys, learn_text) = if !had_locked && is_learnable_english(&raw) {
                (Some(raw.clone()), Some(raw.clone()))
            } else {
                (None, None)
            };
            KeyAction::Commit {
                text: raw,
                learn_keys,
                learn_text,
            }
        };
        match action {
            KeyAction::Commit {
                mut text,
                learn_keys,
                learn_text,
            } => {
                self.learn_from_commit(learn_keys, learn_text, context_before);
                self.clear_last_convert();
                text.push_str(suffix);
                self.commit_payload(context_before, text)
            }
            _ => {
                let mut raw = self.session.commit_raw_for_passthrough().unwrap_or_default();
                raw.push_str(suffix);
                self.clear_last_convert();
                self.commit_payload(context_before, raw)
            }
        }
    }

    /// A digit typed while composing: `v` + digits keeps composing (quick input) when the session
    /// takes the digit as input; otherwise the best candidate is committed, followed by the digit.
    pub fn handle_digit(&mut self, digit: char, context_before: &str) -> ActionPayload {
        self.ensure_fresh(context_before);
        if let Some(d) = digit.to_digit(10) {
            if self.session.is_composing() && !self.session.has_locked() {
                let extended = format!("{}{digit}", self.session.keys());
                if is_v_mode(&extended) {
                    // Try it on a copy: keep the result only if the digit really became input.
                    let mut trial = self.session.clone();
                    let action = trial.handle_key_with_context(
                        KeyEvent::Digit(d as u8),
                        KeyModifiers::default(),
                        context_before.chars().last(),
                    );
                    if trial.keys() == extended {
                        self.session = trial;
                        return self.finish_action(action, context_before);
                    }
                }
            }
        }
        self.commit_with_suffix(&digit.to_string(), context_before)
    }

    /// The current state, for redrawing a recreated keyboard (rotation, restarted input).
    pub fn current_state(&mut self, context_before: &str) -> ActionPayload {
        self.ensure_fresh(context_before);
        let action = if self.session.is_composing() {
            "update"
        } else {
            "consumed"
        };
        self.snapshot(action, None, false, 0.0)
    }

    /// Next-word suggestions for the text before the caret (most likely first).
    pub fn predict_next(&self, context: &str, limit: usize) -> Vec<String> {
        if !self.predict_next || limit == 0 {
            return Vec::new();
        }
        let context = tail_chars(context, PREDICTION_CONTEXT_CHARS);
        if context.trim().is_empty() {
            return Vec::new();
        }
        let user = self.user.config().enabled.then_some(&self.user);
        let mut words = predict_next_words(&self.model, context, user, limit);
        words.retain(|w| !w.trim().is_empty());
        words.dedup();
        words.truncate(limit);
        words
    }

    /// Learned words whose text or pinyin contains `query` (case-insensitive), most recent first.
    pub fn list_user_words(&self, query: &str, offset: usize, limit: usize) -> UserWordsPayload {
        let matches = filter_user_words(self.user.list_words(), query);
        UserWordsPayload {
            total: matches.len(),
            items: matches
                .into_iter()
                .skip(offset)
                .take(limit)
                .map(|w| UserWordItem {
                    kind: w.kind.as_str(),
                    text: w.text,
                    pinyin: w.pinyin,
                    count: w.count,
                    active: w.active,
                })
                .collect(),
        }
    }

    /// Forgets every learned entry with this text; returns how many were removed.
    pub fn forget_user_word(&mut self, text: &str) -> usize {
        let text = text.trim();
        if text.is_empty() {
            return 0;
        }
        let removed = self.user.forget_word(text);
        if removed > 0 {
            self.user_dirty = true;
            self.last_delta = None;
        }
        removed
    }

    /// Copies the saved dictionary to a timestamped backup next to it, then forgets everything
    /// learned and saves the empty dictionary right away.
    pub fn clear_user_dict(&mut self) -> DictOpPayload {
        let mut backup = None;
        if let Some(path) = self.user_dict_path.clone() {
            // Write pending changes first so the backup holds everything learned so far.
            if self.user_dirty {
                if let Err(err) = self.write_user_dict(&path) {
                    return DictOpPayload::failure(&err);
                }
            }
            if path.is_file() {
                let dest = backup_path(&path);
                if let Err(err) = std::fs::copy(&path, &dest) {
                    return DictOpPayload::failure(&err);
                }
                backup = Some(dest.display().to_string());
            }
        }
        self.user.clear();
        self.last_delta = None;
        self.user_dirty = true;
        if let Some(path) = self.user_dict_path.clone() {
            if let Err(err) = self.write_user_dict(&path) {
                return DictOpPayload::failure(&err);
            }
        }
        DictOpPayload {
            backup,
            ..DictOpPayload::success()
        }
    }

    pub fn export_user_dict(&self, path: &Path) -> DictOpPayload {
        match self.user.export_to(path) {
            Ok(()) => DictOpPayload::success(),
            Err(err) => DictOpPayload::failure(&err),
        }
    }

    pub fn import_user_dict(&mut self, path: &Path) -> DictOpPayload {
        match self.user.import_from(path, &self.model) {
            Ok(report) => {
                if report.added + report.merged > 0 {
                    self.user_dirty = true;
                }
                DictOpPayload {
                    added: report.added,
                    merged: report.merged,
                    skipped: report.skipped,
                    ..DictOpPayload::success()
                }
            }
            Err(err) => DictOpPayload::failure(&err),
        }
    }

    /// Takes a copy of the changed dictionary to write outside the engine lock. The engine counts
    /// as saved from here on; call [`Self::mark_user_dirty`] if the write fails.
    pub fn take_save_job(&mut self) -> SaveState {
        if !self.user_dirty {
            return SaveState::Clean;
        }
        let Some(path) = self.user_dict_path.clone() else {
            return SaveState::Unsaveable;
        };
        self.user_dirty = false;
        SaveState::Job(Box::new(SaveJob {
            memory: self.user.clone(),
            path,
        }))
    }

    pub fn mark_user_dirty(&mut self) {
        self.user_dirty = true;
    }

    fn write_user_dict(&mut self, path: &Path) -> io::Result<()> {
        write_dict_file(&self.user, path)?;
        self.user_dirty = false;
        Ok(())
    }

    pub fn reset_session(&mut self) {
        self.candidates_stale = false;
        self.session.on_focus_change();
        self.user.flush_compose_run(&self.model);
        self.clear_last_convert();
        self.last_delta = None;
    }

    /// Saves right away, on the calling thread, if anything changed.
    pub fn save_user_dict(&mut self) -> bool {
        if !self.user_dirty {
            return true;
        }
        let Some(path) = self.user_dict_path.clone() else {
            return false;
        };
        self.write_user_dict(&path).is_ok()
    }

    pub fn stats(&self) -> StatsPayload {
        let st = self.user.stats();
        StatsPayload {
            ready: true,
            reranker_loaded: self.reranker.is_some(),
            use_reranker: self.use_reranker,
            learning_enabled: self.user.config().enabled,
            recording_paused: self.user.recording_paused(),
            cs_ai_boost: self.decoder_cfg.cs_ai_boost,
            total_steps: st.total_steps,
            active_vocab_words: st.active_vocab_words,
            active_oov_words: st.active_oov_words,
            active_english_words: st.active_english_words,
            staged_words: st.staged_words,
            active_bigrams: st.active_bigrams,
            last_latency_ms: self.last_latency_ms,
            custom_phrases: self.phrases.len(),
            user_dict_warning: self.user_dict_warning.clone(),
        }
    }

    fn clear_last_convert(&mut self) {
        self.last_keys.clear();
        self.last_base_top1 = None;
        self.last_current_top1 = None;
        self.quick_texts.clear();
    }

    /// Records learning for a commit, unless it has nothing to learn or picked a quick candidate.
    fn learn_from_commit(
        &mut self,
        learn_keys: Option<String>,
        learn_text: Option<String>,
        context_before: &str,
    ) {
        match (learn_keys, learn_text) {
            (Some(keys), Some(text)) if !self.quick_texts.contains(&text) => {
                self.record_learning(&keys, &text, context_before);
            }
            _ => self.last_delta = None,
        }
    }

    /// A `commit` answer, with next-word suggestions once the composition is finished.
    fn commit_payload(&self, context_before: &str, text: String) -> ActionPayload {
        let predictions = self.predictions_after_commit(context_before, &text);
        let mut payload = self.snapshot("commit", Some(text), false, 0.0);
        payload.predictions = predictions;
        payload
    }

    fn predictions_after_commit(&self, context_before: &str, committed: &str) -> Vec<String> {
        if !self.predict_next || self.session.is_composing() {
            return Vec::new();
        }
        // Only Chinese text is continued; English words, digits and punctuation get nothing.
        if !committed.chars().last().is_some_and(is_cjk_char) {
            return Vec::new();
        }
        let mut context = String::with_capacity(context_before.len() + committed.len());
        context.push_str(context_before);
        context.push_str(committed);
        self.predict_next(&context, MAX_PREDICTIONS)
    }

    fn local_now(&self) -> LocalDateTime {
        let secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        local_date_time(secs + i64::from(self.tz_offset_minutes) * 60)
    }

    fn finish_action(&mut self, action: KeyAction, context_before: &str) -> ActionPayload {
        self.finish_action_ext(action, context_before, true)
    }

    fn finish_action_ext(
        &mut self,
        action: KeyAction,
        context_before: &str,
        decode: bool,
    ) -> ActionPayload {
        match action {
            KeyAction::PassThrough => self.snapshot("pass_through", None, false, 0.0),
            KeyAction::PassThroughAndUndo => {
                if let Some(delta) = self.last_delta.take() {
                    self.user.undo_commit(delta);
                    self.user_dirty = true;
                }
                self.snapshot("pass_through", None, true, 0.0)
            }
            KeyAction::ConsumedNoChange => self.snapshot("consumed", None, false, 0.0),
            KeyAction::UpdateComposition { need_convert } => {
                let ms = if need_convert && decode {
                    self.candidates_stale = false;
                    self.refresh_candidates(context_before)
                } else if !need_convert && decode {
                    self.candidates_stale = false;
                    self.refresh_english_candidates_with_user();
                    0.0
                } else {
                    self.candidates_stale = true;
                    0.0
                };
                self.snapshot("update", None, false, ms)
            }
            KeyAction::Commit {
                text,
                learn_keys,
                learn_text,
            } => {
                self.learn_from_commit(learn_keys, learn_text, context_before);
                self.clear_last_convert();
                self.commit_payload(context_before, text)
            }
            KeyAction::CancelComposition => {
                self.clear_last_convert();
                self.snapshot("cancel", None, false, 0.0)
            }
        }
    }

    fn refresh_candidates(&mut self, context_before: &str) -> f32 {
        let keys = self.session.keys().to_owned();
        if keys.is_empty() {
            self.session.set_candidates(Vec::new());
            self.clear_last_convert();
            return 0.0;
        }
        let started = Instant::now();
        // `v` + digits is quick input only: the decoder has nothing for it.
        let (items, base_top1, segmented_preedit, first_char_offset, first_syllable_len) =
            if is_v_mode(&keys) {
                (Vec::new(), None, None, None, 0)
            } else {
                let effective_context = if self.session.has_locked() {
                    format!("{}{}", context_before, self.session.locked_text())
                } else {
                    context_before.to_owned()
                };
                let active_reranker = if self.use_reranker {
                    self.reranker.as_deref()
                } else {
                    None
                };
                let outcome = decode_rich_with_user(
                    &self.model,
                    active_reranker,
                    Some(&self.user),
                    &keys,
                    &effective_context,
                    MAX_MOBILE_CANDIDATES,
                    &self.decoder_cfg,
                );
                let items: Vec<WireCandidate> = outcome
                    .items
                    .into_iter()
                    .map(|it| WireCandidate {
                        text: it.text,
                        consumed_len: it.consumed_len,
                        kind: match it.kind {
                            CandidateKind::Full => WireCandidateKind::Full,
                            CandidateKind::PrefixWord => WireCandidateKind::PrefixWord,
                            CandidateKind::PrefixChar => WireCandidateKind::PrefixChar,
                        },
                    })
                    .collect();
                (
                    items,
                    outcome.base_top1,
                    Some(outcome.segmented_preedit),
                    outcome.first_char_offset,
                    outcome.first_syllable_len,
                )
            };

        self.last_base_top1 = base_top1;
        self.last_current_top1 = items.first().map(|c| c.text.clone());
        // Quick candidates (date / time, `v` numerals, custom phrases) stand for the whole input,
        // so they are offered only while nothing is locked.
        let quick =
            if self.session.has_locked() || !(self.quick_opts.builtin || self.quick_opts.phrases) {
                Vec::new()
            } else {
                quick_candidates(&keys, &self.local_now(), &self.phrases, self.quick_opts)
            };
        let (items, first_char_offset, quick_texts) =
            merge_quick_candidates(items, quick, keys.len(), first_char_offset);
        self.quick_texts = quick_texts;
        self.last_keys = keys;
        let latency_ms = started.elapsed().as_secs_f32() * 1000.0;
        self.last_latency_ms = latency_ms;

        self.session.set_rich_candidates(
            items,
            segmented_preedit,
            first_char_offset,
            first_syllable_len,
        );
        latency_ms
    }

    fn record_learning(&mut self, keys: &str, text: &str, context_before: &str) {
        let (base_top1, cur_top1) = if text.is_ascii() {
            self.last_base_top1 = None;
            self.last_current_top1 = None;
            (None, None)
        } else if self.last_keys == keys && !keys.is_empty() {
            (self.last_base_top1.take(), self.last_current_top1.take())
        } else if !keys.is_empty() {
            let active_reranker = if self.use_reranker {
                self.reranker.as_deref()
            } else {
                None
            };
            let outcome = decode_with_user(
                &self.model,
                active_reranker,
                Some(&self.user),
                keys,
                context_before,
                10,
                &self.decoder_cfg,
            );
            (outcome.base_top1, outcome.candidates.first().cloned())
        } else {
            (None, None)
        };

        let delta = self.user.record_commit(
            &self.model,
            keys,
            text,
            context_before,
            base_top1.as_deref(),
            cur_top1.as_deref(),
        );
        self.last_delta = Some(delta);
        self.user_dirty = true;
    }

    fn snapshot(
        &self,
        action: &'static str,
        commit_text: Option<String>,
        undo_previous: bool,
        latency_ms: f32,
    ) -> ActionPayload {
        let mode = match self.session.mode() {
            InputMode::Chinese => "zh",
            InputMode::English => "en",
        };
        ActionPayload {
            action,
            commit_text,
            undo_previous,
            composing: self.session.is_composing(),
            mode,
            inline_preedit: self.session.inline_preedit(),
            panel_preedit: self.session.panel_preedit(),
            candidates: self.session.all_candidates().to_vec(),
            single_char_mode: self.session.is_single_char_mode(),
            latency_ms,
            predictions: Vec::new(),
            error: None,
        }
    }
}

/// Writes `memory` to a temporary file next to `path`, then renames it over `path`.
fn write_dict_file(memory: &UserMemory, path: &Path) -> io::Result<()> {
    let tmp = path.with_extension("tsv.tmp");
    memory.save(&tmp)?;
    std::fs::rename(&tmp, path)
}

/// `<file name>.backup-<unix seconds>` next to `path`.
fn backup_path(path: &Path) -> PathBuf {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let mut name = path
        .file_name()
        .map(|n| n.to_os_string())
        .unwrap_or_default();
    name.push(format!(".backup-{secs}"));
    path.with_file_name(name)
}

/// Inserts quick candidates at their positions (in position order), skipping texts the list
/// already has. Returns the merged list, the shifted single-character offset and the texts that
/// were inserted.
fn merge_quick_candidates(
    mut items: Vec<WireCandidate>,
    mut quick: Vec<QuickCandidate>,
    keys_len: usize,
    mut first_char_offset: Option<usize>,
) -> (Vec<WireCandidate>, Option<usize>, Vec<String>) {
    quick.sort_by_key(|q| q.position);
    let mut inserted = Vec::new();
    for q in quick {
        if q.text.is_empty() || items.iter().any(|c| c.text == q.text) {
            continue;
        }
        let pos = q.position.min(items.len());
        if let Some(off) = first_char_offset.as_mut() {
            if pos <= *off {
                *off += 1;
            }
        }
        items.insert(
            pos,
            WireCandidate {
                text: q.text.clone(),
                consumed_len: keys_len,
                kind: WireCandidateKind::Full,
            },
        );
        inserted.push(q.text);
    }
    (items, first_char_offset, inserted)
}

/// Entries whose text or pinyin contains `query` (case-insensitive; pinyin also without spaces).
fn filter_user_words(words: Vec<UserWordView>, query: &str) -> Vec<UserWordView> {
    let query = query.trim().to_lowercase();
    if query.is_empty() {
        return words;
    }
    let compact: String = query.chars().filter(|c| !c.is_whitespace()).collect();
    words
        .into_iter()
        .filter(|w| {
            w.text.to_lowercase().contains(&query)
                || w.pinyin.contains(&query)
                || w.pinyin.replace(' ', "").contains(&compact)
        })
        .collect()
}

/// The last `max_chars` characters of `text`.
fn tail_chars(text: &str, max_chars: usize) -> &str {
    if max_chars == 0 {
        return "";
    }
    match text.char_indices().rev().nth(max_chars - 1) {
        Some((idx, _)) => &text[idx..],
        None => text,
    }
}

fn is_cjk_char(c: char) -> bool {
    matches!(
        c,
        '\u{3400}'..='\u{4DBF}'
            | '\u{4E00}'..='\u{9FFF}'
            | '\u{F900}'..='\u{FAFF}'
            | '\u{20000}'..='\u{2FA1F}'
    )
}

/// Calendar date and time `secs` seconds after 1970-01-01 00:00 (already shifted to local time).
pub fn local_date_time(secs: i64) -> LocalDateTime {
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    // Howard Hinnant's `civil_from_days`.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    LocalDateTime {
        year: year as i32,
        month: month as u8,
        day: day as u8,
        hour: (rem / 3_600) as u8,
        minute: (rem % 3_600 / 60) as u8,
        second: (rem % 60) as u8,
        // 1970-01-01 was a Thursday.
        weekday: (days + 4).rem_euclid(7) as u8,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn deferred_decode_commits_like_immediate_decode() {
        let model_path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..")
            .join("models")
            .join("ime_model.bin");
        if !model_path.is_file() {
            return;
        }
        let model = Arc::new(ime_core::Model::load(&model_path).expect("load model"));
        let rr_path = model_path.with_file_name("reranker.bin");
        let reranker = rr_path
            .is_file()
            .then(|| Arc::new(ime_core::Reranker::load(&rr_path).expect("load reranker")));

        for keys in ["ceshi", "jialichuang", "womenyaojiangdaode"] {
            let mut eager = MobileEngine::from_parts(model.clone(), reranker.clone());
            let mut lazy = MobileEngine::from_parts(model.clone(), reranker.clone());
            let mut last_eager = None;
            for (i, ch) in keys.chars().enumerate() {
                last_eager = Some(eager.handle_char(ch, false, ""));
                // Every letter but the last defers its decode, as when keys are queued.
                let lazy_res = lazy.handle_char_ext(ch, false, "", i + 1 == keys.len());
                assert_eq!(lazy_res.inline_preedit, last_eager.as_ref().unwrap().inline_preedit);
            }
            assert_eq!(lazy.snapshot("update", None, false, 0.0).candidates, last_eager.unwrap().candidates);

            // Deferred all the way, then space: the commit must still use fresh candidates.
            let mut lazy_all = MobileEngine::from_parts(model.clone(), reranker.clone());
            for ch in keys.chars() {
                lazy_all.handle_char_ext(ch, false, "", false);
            }
            let a = eager.handle_special_key(1, "");
            let b = lazy_all.handle_special_key(1, "");
            assert_eq!(a.action, "commit", "keys={keys}");
            assert_eq!(a.commit_text, b.commit_text, "keys={keys}");
        }
    }

    #[test]
    fn mobile_engine_types_locks_and_commits_with_real_model_if_present() {
        let model_path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..")
            .join("models")
            .join("ime_model.bin");
        if !model_path.is_file() {
            return;
        }
        let reranker_path = model_path.with_file_name("reranker.bin");
        let (mut eng, load_ms) =
            MobileEngine::load(&model_path, Some(&reranker_path), None).expect("load model");
        assert!(load_ms >= 0.0);

        let mut last = eng.handle_char('c', false, "");
        for ch in "eshi".chars() {
            last = eng.handle_char(ch, false, "");
        }
        assert_eq!(last.action, "update");
        assert_eq!(last.panel_preedit, "ce'shi");
        assert!(last.candidates.iter().any(|c| c == "测试"));

        // Find single-char `测` and tap it to lock first segment, then tap `试`.
        let ce_idx = last
            .candidates
            .iter()
            .position(|c| c == "测")
            .expect("prefix char 测 should appear");
        let locked = eng.pick_candidate(ce_idx, "");
        assert_eq!(locked.action, "update");
        assert_eq!(locked.inline_preedit, "测shi");
        assert_eq!(locked.panel_preedit, "测 shi");

        let shi_idx = locked
            .candidates
            .iter()
            .position(|c| c == "试")
            .expect("试 should appear for remaining shi");
        let committed = eng.pick_candidate(shi_idx, "");
        assert_eq!(committed.action, "commit");
        assert_eq!(committed.commit_text.as_deref(), Some("测试"));
        assert!(!committed.composing);
    }

    #[test]
    fn mobile_engine_learns_and_predicts_long_english_and_identifiers() {
        let model_path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..")
            .join("models")
            .join("ime_model.bin");
        if !model_path.is_file() {
            return;
        }
        let model = Arc::new(ime_core::Model::load(&model_path).expect("load model"));
        let mut eng = MobileEngine::from_parts(model, None);

        // 1. Type `antigravity` twice (Chinese mode non-pinyin -> Space commits raw and learns).
        for _ in 0..2 {
            for ch in "antigravity".chars() {
                eng.handle_char(ch, false, "");
            }
            let c = eng.handle_special_key(1, "");
            assert_eq!(c.action, "commit");
            assert_eq!(c.commit_text.as_deref(), Some("antigravity"));
        }
        assert_eq!(eng.stats().active_english_words, 1);

        // 3rd time:
        // - valid Chinese abbrev prefix `antig` (`an'ti'g`) keeps Chinese #1 and surfaces `antigravity` in top 3.
        // - non-pinyin prefix `antigrav` (`v` is unreachable as Chinese) surfaces `antigravity` directly at #1.
        let mut pred = eng.handle_char('a', false, "");
        for ch in "ntig".chars() {
            pred = eng.handle_char(ch, false, "");
        }
        assert!(
            pred.candidates.iter().take(3).any(|c| c == "antigravity"),
            "expected antigravity in top 3 for 'antig', got {:?}",
            pred.candidates
        );
        for ch in "rav".chars() {
            pred = eng.handle_char(ch, false, "");
        }
        assert_eq!(
            pred.candidates.first().map(String::as_str),
            Some("antigravity"),
            "got {:?}",
            pred.candidates
        );
        let picked = eng.handle_special_key(1, "");
        assert_eq!(picked.commit_text.as_deref(), Some("antigravity"));

        // 2. Identifier `user_dict` via `_` connector (English composing path).
        for _ in 0..2 {
            for ch in "user_dict".chars() {
                eng.handle_char(ch, false, "");
            }
            let c = eng.handle_special_key(1, "");
            assert_eq!(c.commit_text.as_deref(), Some("user_dict"));
        }
        let mut id_pred = eng.handle_char('u', false, "");
        for ch in "ser_".chars() {
            id_pred = eng.handle_char(ch, false, "");
        }
        assert_eq!(
            id_pred.candidates.first().map(String::as_str),
            Some("user_")
        );
        assert_eq!(
            id_pred.candidates.get(1).map(String::as_str),
            Some("user_dict")
        );
    }

    #[test]
    fn single_char_view_lists_single_characters_only_with_real_model_if_present() {
        let Some(model_path) = test_model_path() else {
            return;
        };
        let model = Arc::new(ime_core::Model::load(&model_path).expect("load model"));
        let mut engine = MobileEngine::from_parts(model, None);
        engine.handle_char('z', false, "");
        let full = engine.handle_char('c', false, "");
        assert!(!full.single_char_mode);
        // The words of `zc` beyond the head follow the single characters of `z`.
        assert_eq!(full.candidates.len(), MAX_MOBILE_CANDIDATES);
        assert!(full.candidates.last().is_some_and(|c| c.chars().count() == 2));

        let chars = engine.handle_special_key(5, "");
        assert!(chars.single_char_mode);
        assert!(!chars.candidates.is_empty());
        assert!(
            chars.candidates.iter().all(|c| c.chars().count() == 1),
            "{:?}",
            chars.candidates
        );

        let back = engine.handle_special_key(5, "");
        assert!(!back.single_char_mode);
        assert_eq!(back.candidates, full.candidates);
    }

    fn test_model_path() -> Option<PathBuf> {
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..")
            .join("models")
            .join("ime_model.bin");
        path.is_file().then_some(path)
    }

    #[test]
    fn local_date_time_converts_unix_seconds() {
        let epoch = local_date_time(0);
        assert_eq!(
            (epoch.year, epoch.month, epoch.day, epoch.weekday),
            (1970, 1, 1, 4)
        );
        let t = local_date_time(20_796 * 86_400 + 14 * 3_600 + 5 * 60 + 9);
        assert_eq!((t.year, t.month, t.day), (2026, 12, 9));
        assert_eq!((t.hour, t.minute, t.second, t.weekday), (14, 5, 9, 3));
        let leap = local_date_time(19_782 * 86_400);
        assert_eq!(
            (leap.year, leap.month, leap.day, leap.weekday),
            (2024, 2, 29, 4)
        );
        let before = local_date_time(-1);
        assert_eq!((before.year, before.month, before.day), (1969, 12, 31));
        assert_eq!(
            (before.hour, before.minute, before.second, before.weekday),
            (23, 59, 59, 3)
        );
    }

    #[test]
    fn quick_candidates_are_inserted_by_position_without_duplicates() {
        let cand = |text: &str| WireCandidate {
            text: text.to_owned(),
            consumed_len: 2,
            kind: WireCandidateKind::Full,
        };
        let quick = |text: &str, position: usize| QuickCandidate {
            text: text.to_owned(),
            position,
        };
        let items = vec![cand("日期"), cand("如期"), cand("日")];
        let extra = vec![
            quick("2026年12月9日", 1),
            quick("2026-12-09", 0),
            quick("日期", 3),
            quick("末尾", 99),
        ];
        let (merged, offset, inserted) = merge_quick_candidates(items, extra, 2, Some(2));
        let texts: Vec<&str> = merged.iter().map(|c| c.text.as_str()).collect();
        assert_eq!(
            texts,
            ["2026-12-09", "2026年12月9日", "日期", "如期", "日", "末尾"]
        );
        assert_eq!(offset, Some(4));
        assert_eq!(inserted, ["2026-12-09", "2026年12月9日", "末尾"]);
        assert!(merged.iter().all(|c| c.consumed_len == 2));
    }

    #[test]
    fn user_word_filter_matches_text_and_pinyin() {
        let word = |text: &str, pinyin: &str| UserWordView {
            kind: ime_core::UserWordKind::Phrase,
            text: text.to_owned(),
            pinyin: pinyin.to_owned(),
            count: 2.0,
            active: true,
            last_step: 1,
        };
        let words = vec![
            word("策略", "ce lve"),
            word("Antigravity", ""),
            word("测试", "ce shi"),
        ];
        let names = |q: &str| -> Vec<String> {
            filter_user_words(words.clone(), q)
                .into_iter()
                .map(|w| w.text)
                .collect()
        };
        assert_eq!(names(""), ["策略", "Antigravity", "测试"]);
        assert_eq!(names(" celve "), ["策略"]);
        assert_eq!(names("ce"), ["策略", "测试"]);
        assert_eq!(names("ANTI"), ["Antigravity"]);
        assert_eq!(names("测"), ["测试"]);
    }

    #[test]
    fn engine_settings_json_keeps_defaults_for_missing_fields() {
        let s: EngineSettings = serde_json::from_str("{}").unwrap();
        assert_eq!(s, EngineSettings::default());
        let s: EngineSettings = serde_json::from_str(
            r#"{"fuzzy_rules":["z_zh","bogus"],"tz_offset_minutes":480,"predict_next":false}"#,
        )
        .unwrap();
        assert_eq!(s.fuzzy_rules, ["z_zh", "bogus"]);
        assert_eq!(s.tz_offset_minutes, 480);
        assert!(!s.predict_next);
        assert!(s.quick_input);
        let rules = FuzzyRules::from_ids(s.fuzzy_rules.iter().map(String::as_str));
        assert!(rules.contains("z_zh"));
        assert_eq!(rules.ids().count(), 1);
    }

    #[test]
    fn tail_chars_counts_characters() {
        assert_eq!(tail_chars("你好世界", 2), "世界");
        assert_eq!(tail_chars("ab", 5), "ab");
        assert_eq!(tail_chars("ab", 0), "");
    }

    #[test]
    fn digits_while_composing_are_never_lost() {
        let Some(model_path) = test_model_path() else {
            return;
        };
        let model = Arc::new(ime_core::Model::load(&model_path).expect("load model"));
        let mut eng = MobileEngine::from_parts(model, None);
        for ch in "nihao".chars() {
            eng.handle_char(ch, false, "");
        }
        let res = eng.handle_digit('2', "");
        assert_eq!(res.action, "commit");
        assert!(
            res.commit_text.as_deref().unwrap_or("").ends_with('2'),
            "{res:?}"
        );
        assert!(!res.composing);

        // `v` + digit either keeps composing (quick-input numerals) or commits with the digit.
        eng.handle_char('v', false, "");
        let res = eng.handle_digit('2', "");
        match res.action {
            "update" => assert!(res.inline_preedit.ends_with('2'), "{res:?}"),
            "commit" => assert!(
                res.commit_text.as_deref().unwrap_or("").ends_with('2'),
                "{res:?}"
            ),
            other => panic!("unexpected action {other}: {res:?}"),
        }

        // Not composing: the digit is committed as is.
        eng.reset_session();
        let res = eng.handle_digit('7', "");
        assert_eq!(res.commit_text.as_deref(), Some("7"));

        eng.apply_settings(&EngineSettings {
            learning_paused: true,
            ..EngineSettings::default()
        });
        assert!(eng.stats().recording_paused);
    }

    #[test]
    fn save_job_and_clear_keep_the_dictionary_safe() {
        let Some(model_path) = test_model_path() else {
            return;
        };
        let dir = std::env::temp_dir().join(format!("pyn-android-save-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let dict = dir.join("user_dict.tsv");
        let (mut eng, _) =
            MobileEngine::load(&model_path, None, Some(dict.as_path())).expect("load");
        assert!(matches!(eng.take_save_job(), SaveState::Clean));

        for _ in 0..2 {
            for ch in "antigravity".chars() {
                eng.handle_char(ch, false, "");
            }
            assert_eq!(eng.handle_special_key(1, "").action, "commit");
        }
        let SaveState::Job(job) = eng.take_save_job() else {
            panic!("expected a save job after learning");
        };
        assert!(matches!(eng.take_save_job(), SaveState::Clean));
        job.write().expect("write dictionary");
        assert!(dict.is_file());

        let cleared = eng.clear_user_dict();
        assert!(cleared.ok, "{:?}", cleared.error);
        let backup = PathBuf::from(cleared.backup.expect("backup path"));
        assert!(backup.is_file());
        assert_eq!(eng.stats().active_english_words, 0);
        assert!(matches!(eng.take_save_job(), SaveState::Clean));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
