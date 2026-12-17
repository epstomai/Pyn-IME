//! Pure-Rust IME composing and key-dispatch state machine shared by the TSF shell and tests.

use std::time::{Duration, Instant};

use crate::config::{ImeConfig, ShiftToggleKey};
use crate::english::{is_learnable_english, suggest_english_candidates};
use crate::protocol::{WireCandidate, WireCandidateKind};

const MAX_KEYS_LEN: usize = 64;

/// Physical Shift key behind a Shift press, when the host reports it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShiftSide {
    Left,
    Right,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputMode {
    Chinese,
    English,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct KeyModifiers {
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
    pub win: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyEvent {
    Char(char),
    UpperChar(char),
    RawChar(char),
    Backspace,
    Space,
    Enter,
    Escape,
    Digit(u8),
    Left,
    Right,
    Up,
    Down,
    PageUp,
    PageDown,
    Tab,
    ShiftDown,
    ShiftUp,
    Other,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeyAction {
    PassThrough,
    PassThroughAndUndo,
    ConsumedNoChange,
    UpdateComposition { need_convert: bool },
    Commit {
        text: String,
        learn_keys: Option<String>,
        learn_text: Option<String>,
    },
    CancelComposition,
}

#[derive(Debug, Clone)]
struct LockedSegment {
    text: String,
    raw_keys: String,
    /// Length of `keys` right after this segment was locked. Keys typed beyond it are newer than
    /// the lock, so Backspace deletes them before undoing the lock.
    keys_len_after: usize,
}

#[derive(Debug, Clone)]
pub struct SessionController {
    mode: InputMode,
    chinese_punct: bool,
    force_chinese_punct: bool,
    smart_english_punct: bool,
    underscore_halfwidth: bool,
    shift_toggle_enabled: bool,
    initial_upper_english: bool,
    page_size: usize,
    locked_segments: Vec<LockedSegment>,
    keys: String,
    candidates: Vec<String>,
    choices: Vec<WireCandidate>,
    segmented_preedit: String,
    first_char_offset: Option<usize>,
    first_syllable_len: usize,
    single_char_mode: bool,
    selected_before_tab: Option<usize>,
    selected: usize,
    just_committed_chinese: bool,
    english_suggest_dirty: bool,
    last_fallback_tail: Option<char>,
    shift_pending_tap: bool,
    shift_combo_used: bool,
    shift_toggle_key: ShiftToggleKey,
    /// Side of the Shift key behind the pending tap (`None` = not reported).
    shift_side: Option<ShiftSide>,
    /// When the pending Shift tap went down.
    shift_down_at: Option<Instant>,
    /// A Shift held longer than this is not a tap (`None` = no limit).
    shift_tap_max_hold: Option<Duration>,
    semicolon_quote_select: bool,
    comma_period_paging: bool,
    /// First index (within the active view) of every candidate page when the UI packs pages to
    /// fit the screen; `None` = fixed `page_size` pages.
    page_starts: Option<Vec<usize>>,
}

impl Default for SessionController {
    fn default() -> Self {
        Self::new()
    }
}

impl SessionController {
    pub fn new() -> Self {
        Self {
            mode: InputMode::Chinese,
            chinese_punct: true,
            force_chinese_punct: false,
            smart_english_punct: true,
            underscore_halfwidth: true,
            shift_toggle_enabled: true,
            initial_upper_english: true,
            page_size: 5,
            locked_segments: Vec::new(),
            keys: String::new(),
            candidates: Vec::new(),
            choices: Vec::new(),
            segmented_preedit: String::new(),
            first_char_offset: None,
            first_syllable_len: 0,
            single_char_mode: false,
            selected_before_tab: None,
            selected: 0,
            just_committed_chinese: false,
            english_suggest_dirty: false,
            last_fallback_tail: None,
            shift_pending_tap: false,
            shift_combo_used: false,
            shift_toggle_key: ShiftToggleKey::Both,
            shift_side: None,
            shift_down_at: None,
            shift_tap_max_hold: None,
            semicolon_quote_select: false,
            comma_period_paging: false,
            page_starts: None,
        }
    }

    pub fn set_page_size(&mut self, size: usize) {
        let size = size.clamp(3, 9);
        if size != self.page_size {
            self.page_starts = None;
        }
        self.page_size = size;
    }

    pub fn set_shift_toggle_enabled(&mut self, enabled: bool) {
        self.shift_toggle_enabled = enabled;
        if !enabled {
            self.shift_pending_tap = false;
            self.shift_combo_used = false;
        }
    }

    pub fn shift_toggle_enabled(&self) -> bool {
        self.shift_toggle_enabled
    }

    /// Which Shift key toggles Chinese/English. `Left` / `Right` need the side from
    /// [`Self::note_shift_side`]; a press whose side was never reported does not toggle then.
    pub fn set_shift_toggle_key(&mut self, key: ShiftToggleKey) {
        self.shift_toggle_key = key;
    }

    pub fn shift_toggle_key(&self) -> ShiftToggleKey {
        self.shift_toggle_key
    }

    /// A Shift held down longer than `max` is not a tap and does not toggle on release
    /// (`None`, the default, keeps every clean release a tap).
    pub fn set_shift_tap_max_hold(&mut self, max: Option<Duration>) {
        self.shift_tap_max_hold = max;
    }

    /// Records which Shift key is behind the pending tap (call after noting the `ShiftDown`).
    pub fn note_shift_side(&mut self, side: ShiftSide) {
        if self.shift_pending_tap {
            self.shift_side = Some(side);
        }
    }

    /// Something else happened while Shift was held (a mouse click or drag, ...): its release
    /// must not toggle Chinese/English.
    pub fn cancel_shift_tap(&mut self) {
        self.shift_pending_tap = false;
        self.shift_combo_used = true;
    }

    /// While composing Chinese, `;` / `'` pick the 2nd / 3rd candidate of the page (`'` then no
    /// longer separates syllables).
    pub fn set_semicolon_quote_select(&mut self, enabled: bool) {
        self.semicolon_quote_select = enabled;
    }

    pub fn semicolon_quote_select(&self) -> bool {
        self.semicolon_quote_select
    }

    /// While composing Chinese, `,` / `.` page the candidates instead of committing punctuation.
    pub fn set_comma_period_paging(&mut self, enabled: bool) {
        self.comma_period_paging = enabled;
    }

    pub fn comma_period_paging(&self) -> bool {
        self.comma_period_paging
    }

    pub fn set_initial_upper_english(&mut self, enabled: bool) {
        self.initial_upper_english = enabled;
    }

    pub fn initial_upper_english(&self) -> bool {
        self.initial_upper_english
    }

    pub fn set_smart_english_punct(&mut self, enabled: bool) {
        self.smart_english_punct = enabled;
    }

    pub fn smart_english_punct(&self) -> bool {
        self.smart_english_punct
    }

    pub fn set_underscore_halfwidth(&mut self, enabled: bool) {
        self.underscore_halfwidth = enabled;
    }

    pub fn underscore_halfwidth(&self) -> bool {
        self.underscore_halfwidth
    }

    pub fn apply_config(&mut self, cfg: &ImeConfig, prev: Option<&ImeConfig>) {
        self.set_page_size(cfg.page_size);
        self.set_shift_toggle_enabled(cfg.shift_toggle);
        self.set_initial_upper_english(cfg.initial_upper_english);
        self.set_smart_english_punct(cfg.smart_english_punct);
        self.set_underscore_halfwidth(cfg.underscore_halfwidth);
        self.set_shift_toggle_key(cfg.shift_toggle_key);
        self.set_semicolon_quote_select(cfg.semicolon_quote_select);
        self.set_comma_period_paging(cfg.comma_period_paging);
        if prev.is_none()
            || prev.is_some_and(|p| p.default_chinese_punct != cfg.default_chinese_punct)
        {
            self.set_chinese_punct(cfg.default_chinese_punct);
        }
    }

    pub fn mode(&self) -> InputMode {
        self.mode
    }

    pub fn set_mode(&mut self, mode: InputMode) {
        self.mode = mode;
        self.shift_pending_tap = false;
        self.shift_combo_used = false;
        if self.is_composing() && mode == InputMode::English {
            self.refresh_english_candidates();
        }
    }

    pub fn chinese_punct(&self) -> bool {
        self.chinese_punct
    }

    pub fn set_chinese_punct(&mut self, enabled: bool) {
        self.chinese_punct = enabled;
        if !enabled {
            self.force_chinese_punct = false;
        }
    }

    pub fn toggle_chinese_punct(&mut self) -> bool {
        self.chinese_punct = !self.chinese_punct;
        if !self.chinese_punct {
            self.force_chinese_punct = false;
        }
        self.chinese_punct
    }

    pub fn force_chinese_punct(&self) -> bool {
        self.force_chinese_punct
    }

    pub fn set_force_chinese_punct(&mut self, enabled: bool) {
        if enabled {
            self.force_chinese_punct = true;
            self.chinese_punct = true;
        } else {
            self.force_chinese_punct = false;
        }
    }

    pub fn toggle_force_chinese_punct(&mut self) -> bool {
        if !self.force_chinese_punct || !self.chinese_punct {
            self.force_chinese_punct = true;
            self.chinese_punct = true;
            true
        } else {
            self.force_chinese_punct = false;
            false
        }
    }

    pub fn is_composing(&self) -> bool {
        !self.keys.is_empty() || !self.locked_segments.is_empty()
    }

    /// `v` + digits (`v123`, `v3.14`): digits and one `.` are typed into the composition and the
    /// server offers number / quick candidates for it.
    pub fn is_v_mode(&self) -> bool {
        self.locked_segments.is_empty() && is_v_mode_keys(&self.keys)
    }

    pub fn is_english_composing(&self) -> bool {
        self.locked_segments.is_empty()
            && self.is_composing()
            && !is_v_mode_keys(&self.keys)
            && (self.mode == InputMode::English
                || self.keys.bytes().any(|b| {
                    b.is_ascii_uppercase() || matches!(b, b'_' | b'.' | b':' | b'/' | b'-')
                }))
    }

    pub fn has_locked(&self) -> bool {
        !self.locked_segments.is_empty()
    }

    pub fn locked_text(&self) -> String {
        let mut out = String::new();
        for seg in &self.locked_segments {
            out.push_str(&seg.text);
        }
        out
    }

    fn locked_raw_keys(&self) -> String {
        let mut out = String::new();
        for seg in &self.locked_segments {
            out.push_str(&seg.raw_keys);
        }
        out
    }

    fn locked_raw_len(&self) -> usize {
        self.locked_segments
            .iter()
            .map(|seg| seg.raw_keys.len())
            .sum()
    }

    pub fn inline_preedit(&self) -> String {
        let mut out = self.locked_text();
        out.push_str(&self.keys);
        out
    }

    pub fn panel_preedit(&self) -> String {
        if self.is_english_composing() {
            return self.keys.clone();
        }
        let rem = if !self.segmented_preedit.is_empty() {
            self.segmented_preedit.as_str()
        } else {
            self.keys.as_str()
        };
        if self.locked_segments.is_empty() {
            rem.to_owned()
        } else if rem.is_empty() {
            self.locked_text()
        } else {
            format!("{} {}", self.locked_text(), rem)
        }
    }

    pub fn is_single_char_mode(&self) -> bool {
        self.single_char_mode && self.active_view_start() > 0
    }

    pub fn keys(&self) -> &str {
        &self.keys
    }

    pub fn page_size(&self) -> usize {
        self.page_size
    }

    pub fn take_english_suggest_needed(&mut self) -> bool {
        let needed = self.english_suggest_dirty;
        self.english_suggest_dirty = false;
        needed
    }

    pub fn shift_pending_tap(&self) -> bool {
        self.shift_pending_tap
    }

    /// Recovers a clean solo Shift tap when the host app (e.g. Chromium/Electron)
    /// drops `OnTestKeyUp(VK_SHIFT)` before dispatching the next keydown.
    pub fn consume_dropped_shift_tap(
        &mut self,
        event: KeyEvent,
        mods: KeyModifiers,
    ) -> Option<KeyAction> {
        if mods.ctrl || mods.alt || mods.win {
            self.shift_pending_tap = false;
            return None;
        }
        if self.shift_pending_tap && !matches!(event, KeyEvent::ShiftDown | KeyEvent::ShiftUp) {
            if !mods.shift {
                // When the key-up was dropped the hold time is unknown, so it is not limited.
                let action = self.finish_shift_tap(false);
                if let KeyAction::Commit { ref text, .. } = action {
                    self.last_fallback_tail = text.chars().last();
                }
                return Some(action);
            }
            self.shift_pending_tap = false;
        }
        None
    }

    /// Whether a Backspace right now would ask the server to undo the last commit.
    pub fn undo_armed(&self) -> bool {
        self.just_committed_chinese
    }

    /// Drops the pending post-commit undo (the caret moved, the user clicked, ...).
    pub fn clear_pending_undo(&mut self) {
        self.just_committed_chinese = false;
    }

    pub fn should_undo_on_passthrough_key(&mut self, event: KeyEvent, mods: KeyModifiers) -> bool {
        if mods.ctrl || mods.alt || mods.win {
            self.just_committed_chinese = false;
            return false;
        }
        if matches!(event, KeyEvent::Backspace) && !self.is_composing() && self.just_committed_chinese
        {
            self.just_committed_chinese = false;
            return true;
        }
        if !matches!(event, KeyEvent::ShiftDown | KeyEvent::ShiftUp) {
            self.just_committed_chinese = false;
        }
        false
    }

    /// Updates pending Shift-tap tracking during `OnTestKeyDown` so combos like `Shift+A`
    /// or key-repeat `Shift` holds never toggle Chinese/English.
    pub fn note_test_key(&mut self, event: KeyEvent, mods: KeyModifiers) {
        self.note_test_key_with_repeat(event, mods, false);
    }

    pub fn note_test_key_with_repeat(&mut self, event: KeyEvent, mods: KeyModifiers, is_repeat: bool) {
        if mods.ctrl || mods.alt || mods.win {
            self.shift_pending_tap = false;
            self.shift_combo_used = mods.shift;
            return;
        }
        match event {
            KeyEvent::ShiftDown => {
                if !is_repeat {
                    self.shift_pending_tap = true;
                    self.shift_combo_used = false;
                    self.shift_down_at = Some(Instant::now());
                    self.shift_side = None;
                }
            }
            KeyEvent::ShiftUp => {}
            _ => {
                self.shift_pending_tap = false;
                self.shift_combo_used = mods.shift;
            }
        }
    }

    /// Handles a TSF `OnPreservedKey(VK_SHIFT, TF_MOD_ON_KEYUP)` release callback.
    /// Fires even if the host app skipped `OnTestKeyDown(VK_SHIFT)`, while rejecting any
    /// Shift release that participated in a key combo (`Shift+A`, `Shift+(`, `Ctrl+Shift`, etc.).
    pub fn take_preserved_shift_tap(&mut self) -> Option<KeyAction> {
        let combo = self.shift_combo_used;
        self.shift_combo_used = false;
        if combo || !self.shift_toggle_enabled || !self.shift_release_qualifies(true) {
            self.shift_pending_tap = false;
            self.shift_side = None;
            self.shift_down_at = None;
            return None;
        }
        self.shift_pending_tap = true;
        Some(self.handle_key(KeyEvent::ShiftUp, KeyModifiers::default()))
    }

    /// Non-mutating predicate for `ITfKeyEventSink::OnTestKeyDown`.
    pub fn should_consume(&self, event: KeyEvent, mods: KeyModifiers) -> bool {
        if mods.ctrl || mods.alt || mods.win {
            return false;
        }
        if matches!(event, KeyEvent::ShiftDown | KeyEvent::ShiftUp) {
            return false;
        }
        if self.is_composing() {
            return match event {
                KeyEvent::Char('a'..='z') if !mods.shift => true,
                KeyEvent::UpperChar('A'..='Z') => true,
                KeyEvent::RawChar(_) => true,
                KeyEvent::Char('\'' | '-' | '=' | '/') if !mods.shift => true,
                KeyEvent::Char(ch) if is_mapped_punct(ch) => true,
                KeyEvent::Backspace
                | KeyEvent::Space
                | KeyEvent::Enter
                | KeyEvent::Escape
                | KeyEvent::Left
                | KeyEvent::Right
                | KeyEvent::Up
                | KeyEvent::Down
                | KeyEvent::PageUp
                | KeyEvent::PageDown
                | KeyEvent::Tab => true,
                KeyEvent::Digit(_) => true,
                _ => false,
            };
        }
        if self.mode == InputMode::Chinese {
            match event {
                KeyEvent::Char('a'..='z') if !mods.shift => true,
                KeyEvent::UpperChar('A'..='Z') if self.initial_upper_english => true,
                KeyEvent::Char(ch) if self.chinese_punct && is_mapped_punct(ch) => true,
                KeyEvent::RawChar('[' | ']') if self.chinese_punct => true,
                _ => false,
            }
        } else {
            false
        }
    }

    pub fn needs_idle_punct_context(&self, event: KeyEvent, mods: KeyModifiers) -> bool {
        if self.is_composing()
            || self.mode != InputMode::Chinese
            || !self.chinese_punct
            || mods.ctrl
            || mods.alt
            || mods.win
        {
            return false;
        }
        // Chinese quotes open or close depending on the character before the caret.
        if matches!(event, KeyEvent::Char('"' | '\'')) {
            return true;
        }
        if self.force_chinese_punct || !self.smart_english_punct {
            return false;
        }
        match event {
            KeyEvent::Char('_') => !self.underscore_halfwidth,
            KeyEvent::Char(ch) => matches!(ch, '.' | ',' | ':' | '^' | '<' | '>'),
            KeyEvent::RawChar('[' | ']') => true,
            _ => false,
        }
    }

    pub fn note_passthrough_key(&mut self, event: KeyEvent, mods: KeyModifiers) {
        if mods.ctrl || mods.alt || mods.win {
            self.last_fallback_tail = None;
            return;
        }
        match event {
            KeyEvent::ShiftDown | KeyEvent::ShiftUp => {}
            KeyEvent::Digit(d) if d <= 9 => {
                self.last_fallback_tail = Some((b'0' + d) as char);
            }
            KeyEvent::Char(ch) | KeyEvent::UpperChar(ch) | KeyEvent::RawChar(ch) => {
                self.last_fallback_tail = Some(ch);
            }
            KeyEvent::Space => {
                self.last_fallback_tail = Some(' ');
            }
            _ => {
                self.last_fallback_tail = None;
            }
        }
    }

    pub fn handle_key(&mut self, event: KeyEvent, mods: KeyModifiers) -> KeyAction {
        self.handle_key_with_context(event, mods, None)
    }

    pub fn handle_key_with_context(
        &mut self,
        event: KeyEvent,
        mods: KeyModifiers,
        host_preceding_char: Option<char>,
    ) -> KeyAction {
        let action = self.handle_key_inner(event, mods, host_preceding_char);
        match action {
            KeyAction::Commit { ref text, .. } => self.last_fallback_tail = text.chars().last(),
            // Once the host deletes a character, the one before the caret is unknown.
            KeyAction::PassThrough | KeyAction::PassThroughAndUndo
                if matches!(event, KeyEvent::Backspace) =>
            {
                self.last_fallback_tail = None
            }
            _ => {}
        }
        action
    }

    fn handle_key_inner(
        &mut self,
        event: KeyEvent,
        mods: KeyModifiers,
        host_preceding_char: Option<char>,
    ) -> KeyAction {
        if mods.ctrl || mods.alt || mods.win {
            self.shift_pending_tap = false;
            self.shift_combo_used = mods.shift;
            self.just_committed_chinese = false;
            return KeyAction::PassThrough;
        }

        match event {
            KeyEvent::ShiftDown => {
                if !self.shift_pending_tap {
                    self.shift_down_at = Some(Instant::now());
                    self.shift_side = None;
                }
                self.shift_pending_tap = true;
                self.shift_combo_used = false;
                return KeyAction::PassThrough;
            }
            KeyEvent::ShiftUp => return self.finish_shift_tap(true),
            _ => {
                self.shift_pending_tap = false;
                self.shift_combo_used = mods.shift;
            }
        }

        if !self.is_composing() && matches!(event, KeyEvent::Backspace) && self.just_committed_chinese
        {
            self.just_committed_chinese = false;
            return KeyAction::PassThroughAndUndo;
        }
        if !matches!(event, KeyEvent::ShiftDown | KeyEvent::ShiftUp) {
            self.just_committed_chinese = false;
        }

        if !self.is_composing() {
            if self.mode == InputMode::English {
                return KeyAction::PassThrough;
            }
            return match event {
                KeyEvent::Char(ch @ 'a'..='z') if !mods.shift => {
                    self.keys.push(ch);
                    self.selected = 0;
                    KeyAction::UpdateComposition { need_convert: true }
                }
                KeyEvent::UpperChar(ch @ 'A'..='Z') if self.initial_upper_english => {
                    self.keys.push(ch);
                    self.refresh_english_candidates();
                    KeyAction::UpdateComposition {
                        need_convert: false,
                    }
                }
                KeyEvent::Char(ch) if self.chinese_punct && is_mapped_punct(ch) => {
                    let effective_prev = host_preceding_char.or(self.last_fallback_tail);
                    if self.should_emit_halfwidth_idle_punct(ch, effective_prev) {
                        KeyAction::Commit {
                            text: ch.to_string(),
                            learn_keys: None,
                            learn_text: None,
                        }
                    } else if let Some(mapped) = self.map_punct(ch, effective_prev) {
                        KeyAction::Commit {
                            text: mapped.to_owned(),
                            learn_keys: None,
                            learn_text: None,
                        }
                    } else {
                        KeyAction::PassThrough
                    }
                }
                KeyEvent::RawChar(ch @ ('[' | ']')) if self.chinese_punct => {
                    let effective_prev = host_preceding_char.or(self.last_fallback_tail);
                    if self.should_emit_halfwidth_idle_punct(ch, effective_prev) {
                        KeyAction::Commit {
                            text: ch.to_string(),
                            learn_keys: None,
                            learn_text: None,
                        }
                    } else if let Some(mapped) = self.map_punct(ch, effective_prev) {
                        KeyAction::Commit {
                            text: mapped.to_owned(),
                            learn_keys: None,
                            learn_text: None,
                        }
                    } else {
                        KeyAction::PassThrough
                    }
                }
                _ => KeyAction::PassThrough,
            };
        }

        // Composing state
        if let Some(action) = self.handle_v_mode_key(event) {
            return action;
        }
        match event {
            KeyEvent::Char(';') if self.semicolon_quote_select && !self.is_english_composing() => {
                self.select_on_page(1)
            }
            KeyEvent::Char('\'')
                if self.semicolon_quote_select && !mods.shift && !self.is_english_composing() =>
            {
                self.select_on_page(2)
            }
            KeyEvent::Char(',') if self.pages_with_comma_period() => self.page_up(),
            KeyEvent::Char('.') if self.pages_with_comma_period() => self.page_down(),
            KeyEvent::Char(ch @ 'a'..='z') if !mods.shift => {
                if self.locked_raw_len() + self.keys.len() < MAX_KEYS_LEN {
                    self.keys.push(ch);
                    self.exit_single_char_mode();
                    self.selected = 0;
                    if self.is_english_composing() {
                        self.refresh_english_candidates();
                        KeyAction::UpdateComposition {
                            need_convert: false,
                        }
                    } else {
                        KeyAction::UpdateComposition { need_convert: true }
                    }
                } else {
                    KeyAction::ConsumedNoChange
                }
            }
            KeyEvent::UpperChar(ch) => {
                if !self.locked_segments.is_empty() {
                    let mut text = self.take_composing_reset(false);
                    text.push(ch);
                    return KeyAction::Commit {
                        text,
                        learn_keys: None,
                        learn_text: None,
                    };
                }
                if self.keys.len() < MAX_KEYS_LEN {
                    self.keys.push(ch);
                    self.exit_single_char_mode();
                    self.refresh_english_candidates();
                    KeyAction::UpdateComposition {
                        need_convert: false,
                    }
                } else {
                    KeyAction::ConsumedNoChange
                }
            }
            KeyEvent::RawChar(ch @ ('[' | ']')) if !self.is_english_composing() => {
                if let Some(choice) = self.active_choice_at(self.selected) {
                    if !choice.text.is_ascii() {
                        let picked_char = if ch == '[' {
                            choice.text.chars().next()
                        } else {
                            choice.text.chars().last()
                        };
                        if let Some(c) = picked_char {
                            let consume = if ch == '[' {
                                if self.first_syllable_len > 0 {
                                    self.first_syllable_len.min(choice.consumed_len)
                                } else {
                                    choice.consumed_len
                                }
                            } else {
                                choice.consumed_len
                            };
                            let synthetic = WireCandidate {
                                text: c.to_string(),
                                consumed_len: consume,
                                kind: WireCandidateKind::PrefixChar,
                            };
                            return self.apply_choice(synthetic);
                        }
                    }
                }
                let had_locked = !self.locked_segments.is_empty();
                let raw = self.take_composing_reset(false);
                let (learn_keys, learn_text) = if !had_locked && is_learnable_english(&raw) {
                    (Some(raw.clone()), Some(raw.clone()))
                } else {
                    (None, None)
                };
                let mut text = raw;
                text.push(ch);
                KeyAction::Commit {
                    text,
                    learn_keys,
                    learn_text,
                }
            }
            KeyEvent::RawChar(ch) => {
                // `~` / `#` after pinyin are chat and topic marks (`好的~`, `#话题#`): keep the
                // conversion as mapped punctuation does. Other raw symbols (`@`, `` ` ``, `{}`, `$`)
                // still commit the typed letters, since they usually follow e-mail names, Markdown
                // code or source code where the letters were meant literally.
                if matches!(ch, '~' | '#') && !self.is_english_composing() {
                    if let Some(action) = self.commit_full_chinese_with_suffix(ch) {
                        return action;
                    }
                }
                let had_locked = !self.locked_segments.is_empty();
                let raw = self.take_composing_reset(false);
                let (learn_keys, learn_text) = if !had_locked && is_learnable_english(&raw) {
                    (Some(raw.clone()), Some(raw.clone()))
                } else {
                    (None, None)
                };
                let mut text = raw;
                text.push(ch);
                KeyAction::Commit {
                    text,
                    learn_keys,
                    learn_text,
                }
            }
            KeyEvent::Digit(0) => {
                let mut text = self.take_composing_reset(false);
                text.push('0');
                KeyAction::Commit {
                    text,
                    learn_keys: None,
                    learn_text: None,
                }
            }
            KeyEvent::Char('/') if !mods.shift => {
                if self.is_english_composing() && self.smart_english_punct {
                    if self.keys.len() < MAX_KEYS_LEN {
                        self.append_english_connector('/')
                    } else {
                        KeyAction::ConsumedNoChange
                    }
                } else {
                    let mut text = self.take_composing_reset(false);
                    text.push('/');
                    KeyAction::Commit {
                        text,
                        learn_keys: None,
                        learn_text: None,
                    }
                }
            }
            KeyEvent::Char('\'') if !mods.shift => {
                if self.is_english_composing() {
                    if self.keys.len() < MAX_KEYS_LEN {
                        self.keys.push('\'');
                        self.refresh_english_candidates();
                        KeyAction::UpdateComposition {
                            need_convert: false,
                        }
                    } else {
                        KeyAction::ConsumedNoChange
                    }
                } else if self.locked_raw_len() + self.keys.len() < MAX_KEYS_LEN
                    && !self.keys.ends_with('\'')
                    && !self.keys.is_empty()
                {
                    self.keys.push('\'');
                    self.exit_single_char_mode();
                    self.selected = 0;
                    KeyAction::UpdateComposition { need_convert: true }
                } else {
                    KeyAction::ConsumedNoChange
                }
            }
            KeyEvent::Backspace => {
                self.exit_single_char_mode();
                // Undo the most recent edit: keys typed after the last lock are deleted first, and
                // the lock itself is undone only once the keys are back to what it left behind.
                let undo_lock = self
                    .locked_segments
                    .last()
                    .is_some_and(|seg| self.keys.len() <= seg.keys_len_after);
                if undo_lock {
                    if let Some(last) = self.locked_segments.pop() {
                        self.keys = format!("{}{}", last.raw_keys, self.keys);
                        self.clear_candidates();
                        return KeyAction::UpdateComposition { need_convert: true };
                    }
                }
                self.keys.pop();
                if self.keys.is_empty() {
                    self.clear_candidates();
                    KeyAction::CancelComposition
                } else if self.is_english_composing() {
                    self.refresh_english_candidates();
                    KeyAction::UpdateComposition {
                        need_convert: false,
                    }
                } else {
                    self.selected = 0;
                    KeyAction::UpdateComposition { need_convert: true }
                }
            }
            KeyEvent::Escape => {
                self.reset_composing();
                KeyAction::CancelComposition
            }
            KeyEvent::Enter => {
                let had_locked = !self.locked_segments.is_empty();
                let raw = self.take_composing_reset(false);
                let (learn_keys, learn_text) = if !had_locked && is_learnable_english(&raw) {
                    self.just_committed_chinese = true;
                    (Some(raw.clone()), Some(raw.clone()))
                } else {
                    (None, None)
                };
                KeyAction::Commit {
                    text: raw,
                    learn_keys,
                    learn_text,
                }
            }
            KeyEvent::Space => {
                if let Some(choice) = self.active_choice_at(self.selected) {
                    self.apply_choice(choice)
                } else {
                    let had_locked = !self.locked_segments.is_empty();
                    let raw = self.take_composing_reset(false);
                    let (learn_keys, learn_text) = if !had_locked && is_learnable_english(&raw) {
                        self.just_committed_chinese = true;
                        (Some(raw.clone()), Some(raw.clone()))
                    } else {
                        (None, None)
                    };
                    KeyAction::Commit {
                        text: raw,
                        learn_keys,
                        learn_text,
                    }
                }
            }
            KeyEvent::Digit(d) if (1..=9).contains(&d) => {
                let d_usize = d as usize;
                let (_, page_start, page_end, _) = self.page_of(self.selected);
                let idx = page_start + (d_usize - 1);
                let ascii_only = self.ascii_only();
                // English / ASCII-only compositions keep digits as text (`Win32`, `Win10`, `Sha256`)
                // rather than using them as selection keys that swallow the digit; completions are
                // picked with Space / arrows / Tab instead. Only candidates shown on the current
                // page can be picked (a narrow screen may show fewer than `page_size`).
                let can_select = !ascii_only && d_usize <= self.page_size && idx < page_end;
                if can_select {
                    if let Some(choice) = self.active_choice_at(idx) {
                        return self.apply_choice(choice);
                    }
                }
                if ascii_only {
                    let had_locked = !self.locked_segments.is_empty();
                    let mut text = self.take_composing_reset(false);
                    text.push((b'0' + d) as char);
                    let (learn_keys, learn_text) = if !had_locked && is_learnable_english(&text) {
                        self.just_committed_chinese = true;
                        (Some(text.clone()), Some(text.clone()))
                    } else {
                        (None, None)
                    };
                    KeyAction::Commit {
                        text,
                        learn_keys,
                        learn_text,
                    }
                } else {
                    KeyAction::ConsumedNoChange
                }
            }
            KeyEvent::Up | KeyEvent::Left => {
                let view_len = self.active_view_len();
                if view_len > 0 {
                    self.selected = if self.selected == 0 {
                        view_len - 1
                    } else {
                        self.selected - 1
                    };
                }
                KeyAction::UpdateComposition {
                    need_convert: false,
                }
            }
            KeyEvent::Down | KeyEvent::Right => {
                let view_len = self.active_view_len();
                if view_len > 0 {
                    self.selected = (self.selected + 1) % view_len;
                }
                KeyAction::UpdateComposition {
                    need_convert: false,
                }
            }
            KeyEvent::Tab => {
                if !self.is_english_composing() {
                    if let Some(off) = self.first_char_offset {
                        if off > 0 && off < self.candidates.len() {
                            if !self.single_char_mode {
                                self.selected_before_tab = Some(self.selected);
                                self.single_char_mode = true;
                                self.selected = 0;
                            } else {
                                self.single_char_mode = false;
                                let prev = self.selected_before_tab.take().unwrap_or(0);
                                self.selected = prev.min(self.candidates.len().saturating_sub(1));
                            }
                            self.page_starts = None;
                            return KeyAction::UpdateComposition {
                                need_convert: false,
                            };
                        }
                    }
                }
                let view_len = self.active_view_len();
                if view_len > 0 {
                    self.selected = (self.selected + 1) % view_len;
                }
                KeyAction::UpdateComposition {
                    need_convert: false,
                }
            }
            KeyEvent::Char('-')
                if self.is_english_composing() && self.smart_english_punct && !mods.shift =>
            {
                if self.keys.len() < MAX_KEYS_LEN {
                    self.append_english_connector('-')
                } else {
                    KeyAction::ConsumedNoChange
                }
            }
            KeyEvent::PageUp | KeyEvent::Char('-') => self.page_up(),
            KeyEvent::PageDown | KeyEvent::Char('=') => self.page_down(),
            KeyEvent::Char(ch) if is_mapped_punct(ch) => {
                if self.is_english_composing() {
                    if !self.force_chinese_punct
                        && self.smart_english_punct
                        && matches!(ch, '_' | '.' | ':')
                    {
                        if self.keys.len() < MAX_KEYS_LEN {
                            return self.append_english_connector(ch);
                        }
                        return KeyAction::ConsumedNoChange;
                    }
                    let picked = self
                        .candidates
                        .get(self.selected)
                        .cloned()
                        .unwrap_or_else(|| self.keys.clone());
                    let raw_keys = self.keys.clone();
                    let _ = self.take_composing_reset(false);
                    let (learn_keys, learn_text) = if is_learnable_english(&picked) {
                        (Some(raw_keys), Some(picked.clone()))
                    } else {
                        (None, None)
                    };
                    let punct = if self.force_chinese_punct && self.mode == InputMode::Chinese {
                        self.map_punct(ch, picked.chars().last())
                            .unwrap_or("")
                            .to_owned()
                    } else {
                        ch.to_string()
                    };
                    return KeyAction::Commit {
                        text: format!("{picked}{punct}"),
                        learn_keys,
                        learn_text,
                    };
                }
                if !self.force_chinese_punct
                    && self.underscore_halfwidth
                    && self.smart_english_punct
                    && ch == '_'
                    && self.locked_segments.is_empty()
                    && self.keys.len() < MAX_KEYS_LEN
                {
                    return self.append_english_connector('_');
                }
                let has_full_chinese = self
                    .choices
                    .iter()
                    .any(|c| c.consumed_len >= self.keys.len() && !c.text.is_ascii());
                if !self.force_chinese_punct
                    && self.smart_english_punct
                    && matches!(ch, '.' | ':')
                    && self.locked_segments.is_empty()
                    && !has_full_chinese
                    && self.keys.len() < MAX_KEYS_LEN
                {
                    return self.append_english_connector(ch);
                }
                // Never drop trailing unconsumed pinyin on punctuation commit: if the active choice
                // is only a prefix, promote the full-span candidate (or remaining raw keys).
                let full_choice = self
                    .active_choice_at(self.selected)
                    .filter(|c| c.consumed_len >= self.keys.len())
                    .or_else(|| {
                        self.choices
                            .iter()
                            .find(|c| c.consumed_len >= self.keys.len())
                            .cloned()
                    });
                let picked_text = full_choice.map(|c| c.text);
                let locked_prefix = self.locked_text();
                let locked_raw = self.locked_raw_keys();
                let rem_keys = self.keys.clone();
                let before_punct = picked_text
                    .as_deref()
                    .unwrap_or(rem_keys.as_str())
                    .chars()
                    .last()
                    .or_else(|| locked_prefix.chars().last());
                let punct_owned = if self.force_chinese_punct {
                    self.map_punct(ch, before_punct).unwrap_or("").to_owned()
                } else if !self.chinese_punct
                    || (ch == '_' && self.underscore_halfwidth)
                    || (picked_text.is_none()
                        && self.locked_segments.is_empty()
                        && self.smart_english_punct
                        && matches!(ch, '.' | ':' | '_' | '^' | '<' | '>' | '\''))
                {
                    ch.to_string()
                } else {
                    self.map_punct(ch, before_punct).unwrap_or("").to_owned()
                };
                let _ = self.take_composing_reset(false);
                match picked_text {
                    Some(cand) => {
                        let full_text = format!("{locked_prefix}{cand}");
                        let full_keys = format!("{locked_raw}{rem_keys}");
                        let (learn_keys, learn_text) = if cand.is_ascii() {
                            if locked_prefix.is_empty() && is_learnable_english(&cand) {
                                (Some(rem_keys), Some(cand))
                            } else {
                                (None, None)
                            }
                        } else {
                            (Some(full_keys), Some(full_text.clone()))
                        };
                        KeyAction::Commit {
                            text: format!("{full_text}{punct_owned}"),
                            learn_keys,
                            learn_text,
                        }
                    }
                    None => {
                        let (learn_keys, learn_text) =
                            if locked_prefix.is_empty() && is_learnable_english(&rem_keys) {
                                (Some(rem_keys.clone()), Some(rem_keys.clone()))
                            } else {
                                (None, None)
                            };
                        KeyAction::Commit {
                            text: format!("{locked_prefix}{rem_keys}{punct_owned}"),
                            learn_keys,
                            learn_text,
                        }
                    }
                }
            }
            _ => KeyAction::PassThrough,
        }
    }

    pub fn set_candidates(&mut self, cands: Vec<String>) {
        let len = self.keys.len();
        let choices = cands
            .iter()
            .map(|text| WireCandidate {
                text: text.clone(),
                consumed_len: len,
                kind: WireCandidateKind::Full,
            })
            .collect();
        self.candidates = cands;
        self.choices = choices;
        self.page_starts = None;
        self.segmented_preedit.clear();
        self.first_char_offset = None;
        self.first_syllable_len = 0;
        self.exit_single_char_mode();
        if self.selected >= self.candidates.len() {
            self.selected = 0;
        }
    }

    pub fn set_rich_candidates(
        &mut self,
        items: Vec<WireCandidate>,
        segmented_preedit: Option<String>,
        first_char_offset: Option<usize>,
        first_syllable_len: usize,
    ) {
        self.candidates = items.iter().map(|it| it.text.clone()).collect();
        self.choices = items;
        self.page_starts = None;
        self.segmented_preedit = segmented_preedit.unwrap_or_default();
        self.first_char_offset = first_char_offset.filter(|&off| off < self.candidates.len());
        self.first_syllable_len = first_syllable_len;
        self.exit_single_char_mode();
        if self.selected >= self.candidates.len() {
            self.selected = 0;
        }
    }

    pub fn current_page(&self) -> (usize, usize, &[String], usize) {
        let view = self.all_candidates();
        if view.is_empty() {
            return (0, 0, &[], 0);
        }
        let sel = self.selected.min(view.len() - 1);
        let (page_idx, start, end, total_pages) = self.page_of(sel);
        (page_idx, total_pages, &view[start..end], sel - start)
    }

    /// Lets the UI pack pages to what fits on screen: `starts` holds the first index (within
    /// [`Self::all_candidates`]) of every page, beginning with 0, each page at most `page_size`
    /// long. Invalid input or `None` keeps fixed pages; any change of the list resets to them.
    pub fn set_page_starts(&mut self, starts: Option<Vec<usize>>) {
        let len = self.active_view_len();
        let page_size = self.page_size;
        self.page_starts = starts.filter(|s| {
            s.first() == Some(&0)
                && s.windows(2)
                    .all(|w| w[0] < w[1] && w[1] - w[0] <= page_size)
                && s.last()
                    .is_some_and(|&last| last < len && len - last <= page_size)
        });
    }

    /// Picks the `n`-th (0-based) candidate shown on the current page exactly like the digit keys
    /// (mouse clicks); indices outside the page are ignored.
    pub fn pick_on_page(&mut self, n: usize) -> KeyAction {
        if !self.is_composing() {
            return KeyAction::ConsumedNoChange;
        }
        self.select_on_page(n)
    }

    /// Text of the highlighted candidate, if any.
    pub fn highlighted_candidate(&self) -> Option<String> {
        self.active_choice_at(self.selected).map(|c| c.text)
    }

    /// Asks for fresh candidates for the current keys (after the server forgot a learned word).
    pub fn refresh_action(&mut self) -> KeyAction {
        if !self.is_composing() {
            KeyAction::ConsumedNoChange
        } else if self.is_english_composing() {
            self.refresh_english_candidates();
            KeyAction::UpdateComposition {
                need_convert: false,
            }
        } else {
            KeyAction::UpdateComposition { need_convert: true }
        }
    }

    pub fn all_candidates(&self) -> &[String] {
        &self.candidates[self.active_view_start()..self.active_view_end()]
    }

    pub fn pick_candidate(&mut self, rel_idx: usize) -> KeyAction {
        if let Some(choice) = self.active_choice_at(rel_idx) {
            self.apply_choice(choice)
        } else {
            KeyAction::ConsumedNoChange
        }
    }

    pub fn reset_composing(&mut self) {
        self.locked_segments.clear();
        self.keys.clear();
        self.clear_candidates();
    }

    pub fn on_focus_change(&mut self) {
        self.reset_composing();
        self.just_committed_chinese = false;
        self.last_fallback_tail = None;
        self.shift_pending_tap = false;
        self.shift_combo_used = false;
        self.shift_side = None;
        self.shift_down_at = None;
    }

    pub fn commit_raw_for_passthrough(&mut self) -> Option<String> {
        if self.is_composing() {
            Some(self.take_composing_reset(false))
        } else {
            None
        }
    }

    fn clear_candidates(&mut self) {
        self.candidates.clear();
        self.choices.clear();
        self.page_starts = None;
        self.segmented_preedit.clear();
        self.first_char_offset = None;
        self.first_syllable_len = 0;
        self.english_suggest_dirty = false;
        self.exit_single_char_mode();
        self.selected = 0;
    }

    fn exit_single_char_mode(&mut self) {
        if self.single_char_mode {
            // The visible list switches back to the full view.
            self.page_starts = None;
        }
        self.single_char_mode = false;
        self.selected_before_tab = None;
    }

    /// `(page index, first index, end index, page count)` of the page holding `sel` within the
    /// active view.
    fn page_of(&self, sel: usize) -> (usize, usize, usize, usize) {
        let len = self.active_view_len();
        if len == 0 {
            return (0, 0, 0, 0);
        }
        let sel = sel.min(len - 1);
        if let Some(starts) = self
            .page_starts
            .as_deref()
            .filter(|s| s.last().is_some_and(|&last| last < len))
        {
            let idx = match starts.binary_search(&sel) {
                Ok(i) => i,
                Err(i) => i.saturating_sub(1),
            };
            let end = starts.get(idx + 1).copied().unwrap_or(len);
            return (idx, starts[idx], end, starts.len());
        }
        let total = len.div_ceil(self.page_size);
        let idx = (sel / self.page_size).min(total - 1);
        let start = idx * self.page_size;
        (idx, start, (start + self.page_size).min(len), total)
    }

    fn page_start_at(&self, page_idx: usize) -> usize {
        match self.page_starts.as_deref() {
            Some(starts) => starts.get(page_idx).copied().unwrap_or(0),
            None => page_idx * self.page_size,
        }
    }

    fn page_up(&mut self) -> KeyAction {
        if self.active_view_len() > 0 {
            let (page_idx, ..) = self.page_of(self.selected);
            self.selected = if page_idx > 0 {
                self.page_start_at(page_idx - 1)
            } else {
                0
            };
        }
        KeyAction::UpdateComposition {
            need_convert: false,
        }
    }

    fn page_down(&mut self) -> KeyAction {
        if self.active_view_len() > 0 {
            let (page_idx, _, _, total_pages) = self.page_of(self.selected);
            if page_idx + 1 < total_pages {
                self.selected = self.page_start_at(page_idx + 1);
            }
        }
        KeyAction::UpdateComposition {
            need_convert: false,
        }
    }

    /// Commits / locks the `n`-th (0-based) candidate of the current page, if it is shown there.
    fn select_on_page(&mut self, n: usize) -> KeyAction {
        let (_, start, end, _) = self.page_of(self.selected);
        let idx = start + n;
        if idx >= end {
            return KeyAction::ConsumedNoChange;
        }
        match self.active_choice_at(idx) {
            Some(choice) => {
                self.selected = idx;
                self.apply_choice(choice)
            }
            None => KeyAction::ConsumedNoChange,
        }
    }

    /// No Chinese in sight: nothing locked and every candidate is ASCII.
    fn ascii_only(&self) -> bool {
        self.locked_segments.is_empty() && self.candidates.iter().all(|c| c.is_ascii())
    }

    fn pages_with_comma_period(&self) -> bool {
        self.comma_period_paging && !self.is_english_composing() && !self.ascii_only()
    }

    /// `v` + digits: digits (also from the keypad) and one `.` extend the composition instead of
    /// selecting candidates. Returns `None` for every other key or composition.
    fn handle_v_mode_key(&mut self, event: KeyEvent) -> Option<KeyAction> {
        if !self.locked_segments.is_empty() || !self.keys.starts_with('v') {
            return None;
        }
        let in_v_mode = is_v_mode_keys(&self.keys);
        if !in_v_mode && self.keys != "v" {
            return None;
        }
        let ch = match event {
            KeyEvent::Digit(d) if d <= 9 => (b'0' + d) as char,
            KeyEvent::RawChar(c @ '0'..='9') => c,
            KeyEvent::Char('.') | KeyEvent::RawChar('.') if in_v_mode => {
                if self.keys.contains('.') {
                    return Some(KeyAction::ConsumedNoChange);
                }
                '.'
            }
            _ => return None,
        };
        if self.keys.len() >= MAX_KEYS_LEN {
            return Some(KeyAction::ConsumedNoChange);
        }
        self.keys.push(ch);
        self.selected = 0;
        Some(KeyAction::UpdateComposition { need_convert: true })
    }

    /// Releases the pending Shift press: a clean, short tap of the configured Shift key toggles
    /// Chinese/English (committing the raw keys, or resuming Chinese decoding, when composing).
    fn finish_shift_tap(&mut self, check_hold: bool) -> KeyAction {
        self.shift_combo_used = false;
        let tap = self.shift_pending_tap
            && self.shift_toggle_enabled
            && self.shift_release_qualifies(check_hold);
        self.shift_pending_tap = false;
        self.shift_side = None;
        self.shift_down_at = None;
        if !tap {
            return KeyAction::PassThrough;
        }
        if self.is_composing() {
            if self.mode == InputMode::Chinese {
                let raw = self.take_composing_reset(false);
                self.mode = InputMode::English;
                return KeyAction::Commit {
                    text: raw,
                    learn_keys: None,
                    learn_text: None,
                };
            }
            self.mode = InputMode::Chinese;
            self.keys.make_ascii_lowercase();
            self.clear_candidates();
            return KeyAction::UpdateComposition { need_convert: true };
        }
        self.mode = match self.mode {
            InputMode::Chinese => InputMode::English,
            InputMode::English => InputMode::Chinese,
        };
        KeyAction::ConsumedNoChange
    }

    /// The pending press came from the configured Shift key and (with `check_hold`) was released
    /// within the tap time limit.
    fn shift_release_qualifies(&self, check_hold: bool) -> bool {
        let side_ok = match self.shift_toggle_key {
            ShiftToggleKey::Both => true,
            ShiftToggleKey::Left => self.shift_side == Some(ShiftSide::Left),
            ShiftToggleKey::Right => self.shift_side == Some(ShiftSide::Right),
        };
        let hold_ok = !check_hold
            || match (self.shift_tap_max_hold, self.shift_down_at) {
                (Some(max), Some(at)) => at.elapsed() <= max,
                _ => true,
            };
        side_ok && hold_ok
    }

    fn active_view_start(&self) -> usize {
        if self.single_char_mode {
            if let Some(off) = self.first_char_offset {
                if off < self.candidates.len() {
                    return off;
                }
            }
        }
        0
    }

    /// End of the active view. The single-character view holds the run of single characters at
    /// `first_char_offset` and nothing listed after them (the whole-input words beyond the head
    /// of the list).
    fn active_view_end(&self) -> usize {
        let start = self.active_view_start();
        let chars = self.choices.get(start..).map_or(0, |tail| {
            tail.iter()
                .take_while(|c| c.kind == WireCandidateKind::PrefixChar)
                .count()
        });
        if start > 0 && chars > 0 {
            start + chars
        } else {
            self.candidates.len()
        }
    }

    fn active_view_len(&self) -> usize {
        self.active_view_end() - self.active_view_start()
    }

    fn active_choice_at(&self, rel_idx: usize) -> Option<WireCandidate> {
        let abs = self.active_view_start().checked_add(rel_idx)?;
        if abs >= self.active_view_end() {
            return None;
        }
        self.choices.get(abs).cloned()
    }

    fn apply_choice(&mut self, mut choice: WireCandidate) -> KeyAction {
        if self.is_v_mode() {
            // Number / quick candidates always stand for the whole `v…` input.
            choice.consumed_len = self.keys.len();
        }
        if !self.is_english_composing()
            && choice.consumed_len > 0
            && choice.consumed_len < self.keys.len()
            && self.keys.is_char_boundary(choice.consumed_len)
        {
            let raw_part = self.keys[..choice.consumed_len].to_owned();
            let rest = self.keys[choice.consumed_len..].to_owned();
            self.locked_segments.push(LockedSegment {
                text: choice.text,
                raw_keys: raw_part,
                keys_len_after: rest.len(),
            });
            self.keys = rest;
            self.clear_candidates();
            return KeyAction::UpdateComposition { need_convert: true };
        }

        let locked_prefix = self.locked_text();
        let locked_raw = self.locked_raw_keys();
        let rem_keys = self.keys.clone();
        let is_ascii_choice = choice.text.is_ascii();
        let full_text = format!("{}{}", locked_prefix, choice.text);
        let learnable_english =
            is_ascii_choice && locked_prefix.is_empty() && is_learnable_english(&choice.text);
        let allow_undo = !full_text.is_ascii() || learnable_english;
        let _ = self.take_composing_reset(allow_undo);
        let full_raw = format!("{locked_raw}{rem_keys}");
        let (learn_keys, learn_text) = if is_ascii_choice {
            if learnable_english {
                (Some(rem_keys), Some(choice.text))
            } else {
                (None, None)
            }
        } else {
            (Some(full_raw), Some(full_text.clone()))
        };
        KeyAction::Commit {
            text: full_text,
            learn_keys,
            learn_text,
        }
    }

    /// Commits `locked text + full-span Chinese candidate + suffix` (the highlighted candidate when
    /// it covers every remaining key), learning the Chinese part like a punctuation commit.
    /// Returns `None` when no Chinese candidate covers the remaining keys.
    fn commit_full_chinese_with_suffix(&mut self, suffix: char) -> Option<KeyAction> {
        let full_choice = self
            .active_choice_at(self.selected)
            .filter(|c| c.consumed_len >= self.keys.len())
            .or_else(|| {
                self.choices
                    .iter()
                    .find(|c| c.consumed_len >= self.keys.len())
                    .cloned()
            })
            .filter(|c| !c.text.is_ascii())?;
        let full_keys = format!("{}{}", self.locked_raw_keys(), self.keys);
        let full_text = format!("{}{}", self.locked_text(), full_choice.text);
        let _ = self.take_composing_reset(false);
        let mut text = full_text.clone();
        text.push(suffix);
        Some(KeyAction::Commit {
            text,
            learn_keys: Some(full_keys),
            learn_text: Some(full_text),
        })
    }

    fn append_english_connector(&mut self, ch: char) -> KeyAction {
        if self.is_english_composing() {
            if let Some(picked) = self.candidates.get(self.selected).cloned() {
                if picked != self.keys && picked.len() < MAX_KEYS_LEN {
                    self.keys = picked;
                }
            }
        }
        if self.keys.len() < MAX_KEYS_LEN {
            self.keys.push(ch);
            self.exit_single_char_mode();
            self.refresh_english_candidates();
            KeyAction::UpdateComposition {
                need_convert: false,
            }
        } else {
            KeyAction::ConsumedNoChange
        }
    }

    fn should_emit_halfwidth_idle_punct(&self, ch: char, prev: Option<char>) -> bool {
        if self.force_chinese_punct {
            return false;
        }
        if ch == '_' && self.underscore_halfwidth {
            return true;
        }
        if !self.smart_english_punct {
            return false;
        }
        match ch {
            '.' => prev.is_none() || prev.is_some_and(|c| is_ascii_ident_prev(c) || c.is_whitespace()),
            // Thousands separators: `1,000`.
            ',' => prev.is_some_and(|c| c.is_ascii_digit()),
            ':' | '_' | '^' | '<' | '>' | '[' | ']' => prev.is_some_and(is_ascii_ident_prev),
            '\'' => prev.is_some_and(|c| c.is_ascii_alphabetic()),
            _ => false,
        }
    }

    fn refresh_english_candidates(&mut self) {
        let cands = suggest_english_candidates(&self.keys, 15);
        self.set_candidates(cands);
        self.english_suggest_dirty = self.keys.len() >= 2;
        self.selected = 0;
    }

    fn take_composing_reset(&mut self, committed_chinese: bool) -> String {
        let mut raw = self.locked_text();
        raw.push_str(&self.keys);
        self.locked_segments.clear();
        self.keys.clear();
        self.clear_candidates();
        self.just_committed_chinese = committed_chinese;
        raw
    }

    /// Chinese punctuation for `ch`; quotes open or close depending on `prev`, the character right
    /// before them.
    fn map_punct(&self, ch: char, prev: Option<char>) -> Option<&'static str> {
        match ch {
            ',' => Some("，"),
            '.' => Some("。"),
            '?' => Some("？"),
            '!' => Some("！"),
            ';' => Some("；"),
            ':' => Some("："),
            '(' => Some("（"),
            ')' => Some("）"),
            '[' => Some("【"),
            ']' => Some("】"),
            '<' => Some("《"),
            '>' => Some("》"),
            '\\' => Some("、"),
            '^' => Some("……"),
            '_' => Some("——"),
            '"' => Some(if quote_opens('"', prev) { "“" } else { "”" }),
            '\'' => Some(if quote_opens('\'', prev) { "‘" } else { "’" }),
            _ => None,
        }
    }
}

/// Whether a Chinese quote typed after `prev` opens: at the start of a line, after whitespace, an
/// opening bracket or quote, or a colon / enumeration comma (`说：“`, `“甲”、“乙”`). Right after
/// the same opening quote it closes, so `""` types an empty pair `“”`; anywhere else it closes.
fn quote_opens(quote: char, prev: Option<char>) -> bool {
    let Some(p) = prev else {
        return true;
    };
    if (quote == '"' && p == '“') || (quote == '\'' && p == '‘') {
        return false;
    }
    p.is_whitespace()
        || matches!(
            p,
            '(' | '['
                | '{'
                | '<'
                | '（'
                | '［'
                | '｛'
                | '〈'
                | '《'
                | '【'
                | '〔'
                | '〖'
                | '「'
                | '『'
                | '“'
                | '‘'
                | '：'
                | ':'
                | '、'
        )
}

/// `v` + digits with at most one `.` (`v123`, `v3.14`); mirrors `ime_core::quick::is_v_mode`.
fn is_v_mode_keys(keys: &str) -> bool {
    let Some(rest) = keys.strip_prefix('v') else {
        return false;
    };
    rest.as_bytes().first().is_some_and(u8::is_ascii_digit)
        && rest.bytes().all(|b| b.is_ascii_digit() || b == b'.')
        && rest.bytes().filter(|&b| b == b'.').count() <= 1
}

#[inline]
fn is_ascii_ident_prev(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || matches!(ch, '_' | '.' | '/' | '\\' | ':' | '-' | '@' | '#')
}

#[inline]
fn is_mapped_punct(ch: char) -> bool {
    matches!(
        ch,
        ',' | '.' | '?' | '!' | ';' | ':' | '(' | ')' | '<' | '>' | '\\' | '"' | '\'' | '^' | '_'
    )
}
