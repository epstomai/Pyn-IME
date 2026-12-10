//! What clicks and key presses do: `perform_action` for every control, mouse-down routing, and
//! the `AppState` helpers behind them (pages, service start / polling, reset to defaults).

use super::*;
use crate::nav::{focus_key, FocusKey};
use crate::service::{Job, Outcome, SvcState};

impl AppState {
    pub(crate) fn invalidate(&self) {
        if !self.hwnd.0.is_null() {
            unsafe {
                let _ = InvalidateRect(Some(self.hwnd), None, false);
            }
        }
    }

    pub(crate) fn hit_at(&self, x: i32, y: i32) -> Option<ControlAction> {
        self.hit_regions
            .iter()
            .find(|r| r.contains(x, y))
            .map(|r| r.action)
    }

    pub(crate) fn set_page(&mut self, page: Page) {
        if self.page == page {
            return;
        }
        self.page = page;
        self.hovered = None;
        if page == Page::Dict && self.service.state == SvcState::Running {
            self.dict_reload();
        }
        self.invalidate();
    }

    /// Sends a status ping when one is due (called from the poll timer).
    pub(crate) fn poll_service(&mut self) {
        if self.offline || self.hwnd.0.is_null() {
            return;
        }
        if self.service.ping_due() {
            self.service.ping_started = Some(Instant::now());
            self.spawn_job(Job::Ping);
        }
    }

    /// F5 / 重试: ping right away and reload the word list.
    pub(crate) fn refresh_now(&mut self) {
        self.service.last_ping = None;
        self.service.ping_started = None;
        self.poll_service();
        if self.page == Page::Dict && self.service.state == SvcState::Running {
            self.dict_reload();
        }
    }

    /// Applies finished background requests (WM_APP_IPC_DONE).
    pub(crate) fn drain_ipc(&mut self) {
        while let Ok(outcome) = self.ipc_rx.try_recv() {
            match outcome {
                Outcome::Ping(ping) => {
                    let was_running = self.service.state == SvcState::Running;
                    self.service.apply_ping(ping);
                    self.server_connected = self.service.is_up();
                    if self.service.state == SvcState::Running {
                        self.dict_reload_if_needed();
                        if !was_running
                            && (self.status_note.contains("启动")
                                || self.status_note.contains("没在运行")
                                || self.status_note == "改动会自动保存")
                        {
                            self.status_note = "服务已就绪，改动会立即生效".to_owned();
                        }
                    }
                }
                other => self.dict_on_outcome(other),
            }
        }
        self.invalidate();
    }

    pub(crate) fn start_service(&mut self) {
        if self.service.is_up() || self.service.state == SvcState::Starting {
            return;
        }
        match service::start_server() {
            Ok(()) => {
                self.service.state = SvcState::Starting;
                self.service.starting_since = Some(Instant::now());
                self.service.note = None;
                self.service.last_ping = None;
                self.status_note = "正在启动服务…".to_owned();
            }
            Err(msg) => {
                self.service.note = Some(msg.clone());
                self.status_note = msg;
            }
        }
        self.invalidate();
    }

    /// 恢复默认: appearance and typing habits go back to defaults; privacy and update choices
    /// (`learning_enabled`, `learning_paused`, `auto_check_updates`) stay as they are.
    pub(crate) fn reset_to_defaults(&mut self) {
        self.config = ImeConfig {
            learning_enabled: self.config.learning_enabled,
            learning_paused: self.config.learning_paused,
            auto_check_updates: self.config.auto_check_updates,
            ..ImeConfig::default()
        };
        self.persist_and_push();
        if let Some(rest) = self.status_note.strip_prefix("已保存") {
            self.status_note = format!("已恢复默认{rest}");
        }
    }

    fn toggle_config(&mut self, f: impl FnOnce(&mut ImeConfig)) {
        f(&mut self.config);
        self.persist_and_push();
    }

    fn set_note(&mut self, note: impl Into<String>) {
        self.status_note = note.into();
        self.invalidate();
    }
}

/// Moves the page scrollbar thumb while it is dragged.
pub(crate) fn drag_main_scroll(state: &mut AppState, y: i32) {
    let Some(grab) = state.main_drag else {
        return;
    };
    let track = state.main_track;
    let thumb_h = state.main_thumb.bottom - state.main_thumb.top;
    let usable = (track.bottom - track.top - thumb_h).max(1);
    let pos = (y - grab - track.top).clamp(0, usable);
    let idx = state.page.index();
    state.scroll[idx] = (pos as i64 * state.max_scroll() as i64 / usable as i64) as i32;
}

/// Runs a control's action (mouse click, Space / Enter, arrow keys in a group).
pub(crate) unsafe fn perform_action(hwnd: HWND, state: &mut AppState, act: ControlAction) {
    use ControlAction as A;
    match act {
        A::SetPage(page) => state.set_page(page),
        A::SetTheme(t) => {
            if state.config.theme != t {
                state.config.theme = t;
                state.persist_and_push();
            }
        }
        A::SetLayout(l) => {
            if state.config.layout != l {
                state.config.layout = l;
                state.persist_and_push();
            }
        }
        A::SetHighlight(h) => {
            if state.config.highlight_style != h {
                state.config.highlight_style = h;
                state.persist_and_push();
            }
        }
        A::SetAccent(idx) => {
            let next = if idx == 0 {
                String::new()
            } else {
                ACCENT_PRESETS
                    .get(idx - 1)
                    .map(|&(_, hex)| hex.to_owned())
                    .unwrap_or_default()
            };
            if state.config.accent_color != next {
                state.config.accent_color = next;
                state.persist_and_push();
            }
        }
        A::PickCustomAccent => {
            state.open_color_picker();
            state.focus = Some(FocusKey::Action(A::ColorPickerDone));
        }
        A::ColorPickerDone => {
            state.close_color_picker(true);
            state.focus = Some(FocusKey::Action(A::PickCustomAccent));
        }
        A::ColorPickerCancel => {
            state.close_color_picker(false);
            state.focus = Some(FocusKey::Action(A::PickCustomAccent));
        }
        A::ColorPickerSatVal | A::ColorPickerHue => {}
        A::PickFont => {
            if state.font_picker_open {
                state.font_picker_open = false;
                state.hovered = None;
                state.dragging_scrollbar = false;
            } else {
                state.open_font_picker();
            }
        }
        A::SetFontCjkOnly(only) => {
            if state.font_cjk_only != only {
                state.font_cjk_only = only;
                state.font_scroll = 0;
                state.font_cursor = 0;
                state.dragging_scrollbar = false;
            }
        }
        A::ClearFontSearch => {
            state.font_search.clear();
            state.font_scroll = 0;
            state.font_cursor = 0;
        }
        A::SelectFontItem(idx) => {
            let items = state.filtered_font_items();
            if let Some((_, chosen, _)) = items.get(idx) {
                state.config.font_family = chosen.clone();
                state.font_picker_open = false;
                state.hovered = None;
                state.dragging_scrollbar = false;
                state.focus = Some(FocusKey::Action(A::PickFont));
                state.persist_and_push();
            }
        }
        A::FontSizeDec => {
            if state.config.font_size > 12 {
                state.config.font_size -= 1;
                state.persist_and_push();
            }
        }
        A::FontSizeInc => {
            if state.config.font_size < 22 {
                state.config.font_size += 1;
                state.persist_and_push();
            }
        }
        A::SetSelectedWeight(w) => {
            if state.config.selected_weight != w {
                state.config.selected_weight = w;
                state.persist_and_push();
            }
        }
        A::PageSizeDec => {
            if state.config.page_size > 3 {
                state.config.page_size -= 1;
                state.persist_and_push();
            }
        }
        A::PageSizeInc => {
            if state.config.page_size < 9 {
                state.config.page_size += 1;
                state.persist_and_push();
            }
        }
        A::ToggleDefaultPunct => {
            state.toggle_config(|c| c.default_chinese_punct = !c.default_chinese_punct)
        }
        A::ToggleSmartEnglishPunct => {
            state.toggle_config(|c| c.smart_english_punct = !c.smart_english_punct)
        }
        A::ToggleUnderscoreHalfwidth => {
            state.toggle_config(|c| c.underscore_halfwidth = !c.underscore_halfwidth)
        }
        A::ToggleShift => state.toggle_config(|c| c.shift_toggle = !c.shift_toggle),
        A::SetShiftKey(key) => {
            if state.config.shift_toggle && state.config.shift_toggle_key != key {
                state.config.shift_toggle_key = key;
                state.persist_and_push();
            }
        }
        A::ToggleInitialUpper => {
            state.toggle_config(|c| c.initial_upper_english = !c.initial_upper_english)
        }
        A::ToggleCaret => state.toggle_config(|c| c.show_preedit_caret = !c.show_preedit_caret),
        A::ToggleToast => state.toggle_config(|c| c.show_mode_toast = !c.show_mode_toast),
        A::ToggleSemicolonSelect => {
            state.toggle_config(|c| c.semicolon_quote_select = !c.semicolon_quote_select)
        }
        A::ToggleCommaPaging => {
            state.toggle_config(|c| c.comma_period_paging = !c.comma_period_paging)
        }
        A::ToggleCsAiBoost => state.toggle_config(|c| c.cs_ai_boost = !c.cs_ai_boost),
        A::ToggleFuzzy(idx) => {
            if let Some(&(id, _)) = FUZZY_RULES.get(idx) {
                state.toggle_config(|c| {
                    if let Some(pos) = c.fuzzy_rules.iter().position(|r| r == id) {
                        c.fuzzy_rules.remove(pos);
                    } else {
                        c.fuzzy_rules.push(id.to_owned());
                    }
                });
            }
        }
        A::ToggleTypoCorrection => state.toggle_config(|c| c.typo_correction = !c.typo_correction),
        A::ToggleQuickInput => state.toggle_config(|c| c.quick_input = !c.quick_input),
        A::ToggleCustomPhrases => state.toggle_config(|c| c.custom_phrases = !c.custom_phrases),
        A::EditCustomPhrases => match sys::edit_custom_phrases() {
            Ok(_) => state.set_note("已用记事本打开短语文件，改完保存即可"),
            Err(msg) => state.set_note(msg),
        },
        A::ToggleLearning => state.toggle_config(|c| c.learning_enabled = !c.learning_enabled),
        A::ToggleLearningPaused => {
            if state.config.learning_enabled {
                state.toggle_config(|c| c.learning_paused = !c.learning_paused);
            }
        }
        A::ToggleAutoCheckUpdates => {
            state.toggle_config(|c| c.auto_check_updates = !c.auto_check_updates)
        }
        A::CheckUpdatesNow => state.start_background_check(true),
        A::OpenUpdateModal => {
            state.update_modal_open = true;
            state.hovered = None;
            state.focus = None;
        }
        A::CloseUpdateModal => {
            if !state.update_snapshot().0.is_busy_installing() {
                state.update_modal_open = false;
                state.hovered = None;
                state.focus = None;
            }
        }
        A::StartUpdateInstall => state.start_background_install(),
        A::DismissUpdateVersion => {
            if let Some(rel) = state.update_snapshot().1 {
                let state_path = default_update_state_path();
                let mut st = UpdateState::load_from(&state_path);
                st.dismissed_version = rel.version.clone();
                let _ = st.save_atomic(&state_path);
                state.status_note = format!("不再提醒 v{} 这个版本", rel.version);
            }
            state.update_modal_open = false;
            state.hovered = None;
            state.focus = None;
        }
        A::OpenReleasePage => {
            let url = state
                .update_snapshot()
                .1
                .map(|r| r.html_url)
                .unwrap_or_else(|| RELEASES_PAGE_URL.to_owned());
            open_url_in_browser(&url);
        }
        A::OpenUserDictLocation | A::OpenDictWarning => {
            if open_user_dict_location() {
                state.set_note("已打开词库所在的文件夹");
            } else {
                state.set_note("没能打开词库文件夹");
            }
        }
        A::OpenDataDir => {
            if sys::open_folder(&data_dir()) {
                state.set_note("已打开数据文件夹");
            } else {
                state.set_note("没能打开数据文件夹");
            }
        }
        A::OpenServerLog => {
            let path = data_dir().join(SERVER_LOG_FILE);
            if !path.is_file() {
                state.set_note("还没有服务日志");
            } else if sys::open_in_notepad(&path) {
                state.set_note("已打开服务日志");
            } else {
                state.set_note("没能打开服务日志");
            }
        }
        A::StartService | A::DictStartService => state.start_service(),
        A::DictRetry => {
            state.dict.list = dict::ListState::Idle;
            state.refresh_now();
        }
        A::DictSearchBox => {
            state.focus = Some(FocusKey::Action(A::DictSearchBox));
        }
        A::DictClearSearch => {
            state.dict.query.clear();
            state.dict.page = 0;
            state.dict.cursor = 0;
            state.focus = Some(FocusKey::Action(A::DictSearchBox));
            state.dict_search_now();
        }
        A::DictToggleRow(i) => {
            if let Some(word) = state.dict.items.get(i) {
                let text = word.text.clone();
                if !state.dict.checked.remove(&text) {
                    state.dict.checked.insert(text);
                }
                state.dict.cursor = i;
            }
        }
        A::DictToggleAll => {
            let all = state
                .dict
                .items
                .iter()
                .all(|w| state.dict.checked.contains(&w.text));
            if all {
                state.dict.checked.clear();
            } else {
                let texts: Vec<String> = state.dict.items.iter().map(|w| w.text.clone()).collect();
                state.dict.checked.extend(texts);
            }
        }
        A::DictPrevPage | A::DictNextPage => {
            let next = if act == A::DictPrevPage {
                state.dict.page.checked_sub(1)
            } else {
                Some(state.dict.page + 1).filter(|&p| p < state.dict.page_count())
            };
            if let Some(page) = next {
                state.dict.page = page;
                state.dict.cursor = 0;
                state.dict.checked.clear();
                state.dict_reload();
            }
        }
        A::DictDeleteSelected => state.dict_delete_checked(),
        A::DictExport => state.dict_export(),
        A::DictImport => state.dict_import(),
        A::DictClear => {
            if state.dict_usable() && state.dict.busy.is_none() {
                state.confirm = Some(ConfirmKind::ClearDict);
                state.hovered = None;
                // 取消 is the default button; show which one Enter triggers.
                state.focus = Some(FocusKey::Action(A::ConfirmCancel));
                state.focus_visible = true;
            }
        }
        A::ResetDefaults => {
            state.confirm = Some(ConfirmKind::ResetDefaults);
            state.hovered = None;
            state.focus = Some(FocusKey::Action(A::ConfirmCancel));
            state.focus_visible = true;
        }
        A::ConfirmOk | A::ConfirmCancel => {
            let kind = state.confirm.take();
            state.hovered = None;
            state.focus = match kind {
                Some(ConfirmKind::ResetDefaults) => Some(FocusKey::Action(A::ResetDefaults)),
                Some(ConfirmKind::ClearDict) => Some(FocusKey::Action(A::DictClear)),
                None => None,
            };
            if act == A::ConfirmOk {
                match kind {
                    Some(ConfirmKind::ResetDefaults) => state.reset_to_defaults(),
                    Some(ConfirmKind::ClearDict) => state.dict_clear_confirmed(),
                    None => {}
                }
            }
        }
        A::CloseWindow => {
            let _ = DestroyWindow(hwnd);
            return;
        }
    }
    state.invalidate();
}

/// WM_LBUTTONDOWN.
pub(crate) unsafe fn handle_click(hwnd: HWND, state: &mut AppState, x: i32, y: i32) {
    state.focus_visible = false;
    if state.color_picker_open {
        match state.hit_at(x, y) {
            Some(act @ (ControlAction::ColorPickerSatVal | ControlAction::ColorPickerHue)) => {
                state.picker_drag = Some(if act == ControlAction::ColorPickerHue {
                    PickerDrag::Hue
                } else {
                    PickerDrag::SatVal
                });
                let _ = SetCapture(hwnd);
                state.picker_drag_to(x, y);
            }
            Some(ControlAction::ColorPickerCancel) => {
                perform_action(hwnd, state, ControlAction::ColorPickerCancel)
            }
            Some(ControlAction::ColorPickerDone | ControlAction::PickCustomAccent) => {
                perform_action(hwnd, state, ControlAction::ColorPickerDone)
            }
            _ => {
                if !rect_contains(state.picker_rect, x, y) {
                    perform_action(hwnd, state, ControlAction::ColorPickerDone);
                }
            }
        }
        state.invalidate();
        return;
    }
    if state.font_picker_open && rect_contains(state.scrollbar_track_rect, x, y) {
        state.dragging_scrollbar = true;
        let _ = SetCapture(hwnd);
        scroll_to_track_y(state, y);
        state.invalidate();
        return;
    }
    let overlay_open = state.update_modal_open || state.confirm.is_some() || state.font_picker_open;
    if !overlay_open && rect_contains(state.main_track, x, y) {
        let thumb = state.main_thumb;
        let grab = if rect_contains(thumb, x, y) {
            y - thumb.top
        } else {
            (thumb.bottom - thumb.top) / 2
        };
        state.main_drag = Some(grab);
        let _ = SetCapture(hwnd);
        drag_main_scroll(state, y);
        state.invalidate();
        return;
    }

    let Some(act) = state.hit_at(x, y) else {
        if state.confirm.is_some() {
            if !rect_contains(state.confirm_rect, x, y) {
                perform_action(hwnd, state, ControlAction::ConfirmCancel);
            }
            return;
        }
        if state.update_modal_open {
            let busy = state.update_snapshot().0.is_busy_installing();
            if !busy && !rect_contains(state.update_modal_rect, x, y) {
                perform_action(hwnd, state, ControlAction::CloseUpdateModal);
            }
            return;
        }
        if state.font_picker_open && !rect_contains(state.font_picker_rect, x, y) {
            state.font_picker_open = false;
            state.hovered = None;
            state.dragging_scrollbar = false;
        }
        state.focus = None;
        state.invalidate();
        return;
    };
    if let Some(key) = focus_key(act) {
        state.focus = Some(key);
    }
    perform_action(hwnd, state, act);
}

pub(crate) fn open_user_dict_location() -> bool {
    sys::reveal_in_folder(&data_dir().join(USER_DICT_FILE))
}
