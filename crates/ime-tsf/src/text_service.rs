//! Core Windows TSF COM Text Input Processor (`ITfTextInputProcessorEx` & sinks).

use std::cell::{Cell, RefCell};
use std::rc::{Rc, Weak};
use std::time::{Duration, Instant};

use ime_ipc::config::ImeConfig;
use ime_ipc::protocol::{IpcRequest, IpcResponse, ERR_MODEL_LOADING};
use ime_ipc::session::{
    InputMode, KeyAction, KeyEvent, KeyModifiers, SessionController, ShiftSide,
};
use windows::Win32::Foundation::{E_INVALIDARG, E_POINTER, LPARAM, RECT, WPARAM};
use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_INPROC_SERVER};
use windows::Win32::System::Variant::{
    VariantClear, VARIANT, VARIANT_0, VARIANT_0_0, VARIANT_0_0_0, VT_I4,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetKeyState, VK_ADD, VK_BACK, VK_CAPITAL, VK_CONTROL, VK_DECIMAL, VK_DELETE, VK_DIVIDE,
    VK_DOWN, VK_ESCAPE, VK_LBUTTON, VK_LCONTROL, VK_LEFT, VK_LMENU, VK_LSHIFT, VK_LWIN,
    VK_MBUTTON, VK_MENU,
    VK_MULTIPLY, VK_NEXT, VK_NUMLOCK, VK_NUMPAD0, VK_NUMPAD9, VK_OEM_1, VK_OEM_2, VK_OEM_3,
    VK_OEM_4, VK_OEM_5, VK_OEM_6, VK_OEM_7, VK_OEM_COMMA, VK_OEM_MINUS, VK_OEM_PERIOD,
    VK_OEM_PLUS, VK_PRIOR, VK_RBUTTON, VK_RCONTROL, VK_RETURN, VK_RIGHT, VK_RMENU, VK_RSHIFT,
    VK_RWIN, VK_SCROLL, VK_SHIFT, VK_SPACE, VK_SUBTRACT, VK_TAB, VK_UP,
};
use windows::Win32::UI::TextServices::{
    CLSID_TF_CategoryMgr, GUID_COMPARTMENT_EMPTYCONTEXT, GUID_COMPARTMENT_KEYBOARD_DISABLED,
    GUID_COMPARTMENT_KEYBOARD_INPUTMODE_CONVERSION, GUID_COMPARTMENT_KEYBOARD_OPENCLOSE,
    IEnumTfDisplayAttributeInfo, ITfCategoryMgr, ITfCompartmentEventSink,
    ITfCompartmentEventSink_Impl, ITfCompartmentMgr, ITfComposition, ITfCompositionSink,
    ITfCompositionSink_Impl, ITfContext, ITfDisplayAttributeInfo, ITfDisplayAttributeProvider,
    ITfDisplayAttributeProvider_Impl, ITfDocumentMgr, ITfEditSession, ITfKeyEventSink,
    ITfKeyEventSink_Impl, ITfKeystrokeMgr, ITfLangBarItem, ITfLangBarItemButton,
    ITfContextView, ITfLangBarItemMgr, ITfSource, ITfTextInputProcessorEx,
    ITfTextInputProcessorEx_Impl, ITfTextInputProcessor_Impl, ITfTextLayoutSink,
    ITfTextLayoutSink_Impl, ITfThreadMgr, ITfThreadMgrEventSink, ITfThreadMgrEventSink_Impl,
    TfLayoutCode, TF_LC_DESTROY,
    TF_CONVERSIONMODE_NATIVE, TF_CONVERSIONMODE_SYMBOL, TF_ES_ASYNCDONTCARE, TF_ES_READ,
    TF_ES_READWRITE, TF_ES_SYNC, TF_INVALID_COOKIE, TF_MOD_CONTROL, TF_MOD_ON_KEYUP,
    TF_MOD_SHIFT, TF_PRESERVEDKEY,
};
use windows_core::{implement, BOOL, ComObject, Error, GUID, IUnknownImpl, Interface, Ref, Result};

use crate::candidate_ui::{
    CandidateEvent, CandidateEventHandler, CandidateViewState, CandidateWindow,
};
use crate::debug_log::{catch_panic, is_enabled, tsf_log};
use crate::display_attr::{EnumDisplayAttributeInfo, InputDisplayAttributeInfo};
use crate::edit_session::{
    CancelCompositionSession, CommitCompositionSession, ContextRead, ReadContextAndCaretSession,
    RefreshCaretSession, UpdateCompositionSession,
};
use crate::globals::{dll_add_ref, dll_release, next_session_id};
use crate::guids::active_guids;
use crate::lang_bar::{LangBarCommand, LangBarModeButton, LangBarState};
use crate::server_link::{
    launch_settings, LinkStatus, ServerLink, ACTION_TIMEOUT, KEY_TIMEOUT,
};

const PRESERVED_KEY_SHIFT: TF_PRESERVEDKEY = TF_PRESERVEDKEY {
    uVKey: VK_SHIFT.0 as u32,
    uModifiers: TF_MOD_ON_KEYUP,
};

const PRESERVED_KEY_PUNCT: TF_PRESERVEDKEY = TF_PRESERVEDKEY {
    uVKey: VK_OEM_PERIOD.0 as u32,
    uModifiers: TF_MOD_CONTROL,
};

const PRESERVED_KEY_FORCE_PUNCT: TF_PRESERVEDKEY = TF_PRESERVEDKEY {
    uVKey: VK_OEM_PERIOD.0 as u32,
    uModifiers: TF_MOD_CONTROL | TF_MOD_SHIFT,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PunctHotkey {
    Toggle,
    ForceChinese,
}

/// Backspace may un-learn the last commit only this soon after it.
const UNDO_WINDOW: Duration = Duration::from_secs(5);
/// A Shift held longer than this is no tap: its release does not toggle Chinese/English.
const SHIFT_TAP_MAX_HOLD: Duration = Duration::from_millis(500);
/// UTF-16 units `ReadContextAndCaretSession` reads before the caret.
const CONTEXT_READ_UNITS: usize = 32;
/// Longest the host's UI thread waits for the server on a tray menu action.
const MENU_IPC_BUDGET: Duration = Duration::from_millis(900);

/// Recorded at a learned commit: Backspace un-learns it only while these still hold (B8).
struct UndoGuard {
    at: Instant,
    /// The committed text, which must still end right before the caret.
    text: String,
    /// `mouse_press_mark` at the commit: a click since then cancels the undo.
    mouse: u8,
}

fn request_edit_session_failed(res: &Result<windows_core::HRESULT>) -> bool {
    match res {
        Ok(hr) => hr.is_err(),
        Err(_) => true,
    }
}

fn result_hr_u32(res: &Result<windows_core::HRESULT>) -> u32 {
    match res {
        Ok(hr) => hr.0 as u32,
        Err(e) => e.code().0 as u32,
    }
}

fn res_unit_hr<T>(res: &Result<T>) -> u32 {
    match res {
        Ok(_) => 0,
        Err(e) => e.code().0 as u32,
    }
}

fn action_name(action: &KeyAction) -> &'static str {
    match action {
        KeyAction::PassThrough => "PassThrough",
        KeyAction::PassThroughAndUndo => "PassThroughAndUndo",
        KeyAction::UpdateComposition { .. } => "UpdateComposition",
        KeyAction::Commit { .. } => "Commit",
        KeyAction::CancelComposition => "CancelComposition",
        KeyAction::ConsumedNoChange => "ConsumedNoChange",
    }
}

fn is_pure_modifier_or_toggle_vk(vk: u16) -> bool {
    vk == VK_SHIFT.0
        || vk == VK_LSHIFT.0
        || vk == VK_RSHIFT.0
        || vk == VK_CONTROL.0
        || vk == VK_LCONTROL.0
        || vk == VK_RCONTROL.0
        || vk == VK_MENU.0
        || vk == VK_LMENU.0
        || vk == VK_RMENU.0
        || vk == VK_LWIN.0
        || vk == VK_RWIN.0
        || vk == VK_CAPITAL.0
        || vk == VK_NUMLOCK.0
        || vk == VK_SCROLL.0
}

struct TextServiceState {
    tid: u32,
    session_id: u64,
    thread_mgr: Option<ITfThreadMgr>,
    thread_mgr_cookie: u32,
    conv_comp_cookie: u32,
    syncing_compartment: bool,
    /// We are writing OPENCLOSE ourselves: its OnChange is ours to ignore.
    writing_openclose: bool,
    composition: Rc<RefCell<Option<ITfComposition>>>,
    display_attr_atom: u32,
    config: ImeConfig,
    config_revision: u64,
    last_config_poll: Option<Instant>,
    session: SessionController,
    last_test_key: Option<(usize, KeyEvent, KeyModifiers)>,
    last_preserved_punct: Option<(PunctHotkey, Instant)>,
    /// Connection to ime-server: bounded requests, background start, reconnect backoff.
    link: ServerLink,
    last_context_text: String,
    undo_guard: Option<UndoGuard>,
    /// A Backspace emptied the composition: its auto-repeats are swallowed until the key is
    /// released, so holding Backspace never runs on into the text before the composition.
    swallow_backspace_repeat: bool,
    /// `mouse_press_mark` when Shift went down: a click during the hold cancels the tap.
    shift_mouse_mark: Option<u8>,
    /// `GUID_COMPARTMENT_KEYBOARD_OPENCLOSE` sink cookie.
    openclose_cookie: u32,
    /// Weak route from the candidate window back to the text service.
    ui_events: Option<CandidateEventHandler>,
    /// State last shown by the tray button.
    last_lang_bar: Option<LangBarState>,
    /// The focused field declares a password / PIN / private input scope: its text is neither sent
    /// as context nor learned. Refreshed on every composition update, cleared on focus change.
    private_input: bool,
    candidate_wnd: Option<CandidateWindow>,
    last_caret_rect: Option<RECT>,
    /// Context currently observed through `ITfTextLayoutSink` and its advise cookie.
    layout_sink: Option<(ITfContext, u32)>,
    lang_bar_btn: Option<ComObject<LangBarModeButton>>,
}

fn unadvise_layout_sink(sink: Option<(ITfContext, u32)>) {
    if let Some((ctx, cookie)) = sink {
        if let Ok(src) = ctx.cast::<ITfSource>() {
            unsafe {
                let _ = src.UnadviseSink(cookie);
            }
        }
    }
}

impl TextServiceState {
    fn new() -> Self {
        // Tests neither read nor depend on the user's settings.
        let config = if cfg!(test) {
            ImeConfig::default()
        } else {
            ImeConfig::load_from(&ImeConfig::default_config_path())
        };
        let mut session = SessionController::new();
        session.apply_config(&config, None);
        session.set_shift_tap_max_hold(Some(SHIFT_TAP_MAX_HOLD));
        Self {
            tid: 0,
            session_id: next_session_id(),
            thread_mgr: None,
            thread_mgr_cookie: TF_INVALID_COOKIE,
            conv_comp_cookie: TF_INVALID_COOKIE,
            syncing_compartment: false,
            writing_openclose: false,
            composition: Rc::new(RefCell::new(None)),
            display_attr_atom: 0,
            config,
            config_revision: 0,
            last_config_poll: None,
            session,
            last_test_key: None,
            last_preserved_punct: None,
            link: ServerLink::new(),
            last_context_text: String::new(),
            undo_guard: None,
            swallow_backspace_repeat: false,
            shift_mouse_mark: None,
            openclose_cookie: TF_INVALID_COOKIE,
            ui_events: None,
            last_lang_bar: None,
            private_input: false,
            candidate_wnd: None,
            last_caret_rect: None,
            layout_sink: None,
            lang_bar_btn: None,
        }
    }

    fn ensure_candidate_window(&mut self) -> Option<&mut CandidateWindow> {
        if self.candidate_wnd.is_none() {
            if let Ok(mut wnd) = CandidateWindow::new() {
                wnd.set_config(self.config.clone());
                wnd.set_event_handler(self.ui_events.clone());
                self.candidate_wnd = Some(wnd);
            }
        }
        self.candidate_wnd.as_mut()
    }

    fn apply_new_config(&mut self, cfg: ImeConfig, rev: u64) {
        let prev = self.config.clone();
        self.session.apply_config(&cfg, Some(&prev));
        self.config = cfg.clone();
        if rev != 0 {
            self.config_revision = rev;
        }
        if let Some(ref mut wnd) = self.candidate_wnd {
            wnd.set_config(cfg);
        }
        // Page size, layout or font may have changed: the pages shown and the session's must
        // agree before the next digit key or click.
        if self.session.is_composing() {
            self.render_candidates();
        }
    }

    /// Flips `learning_paused` in the server's settings (tray menu); the message for the user.
    fn flip_learning_pause(&mut self) -> &'static str {
        let current = self.link.request(&IpcRequest::GetConfig, KEY_TIMEOUT);
        let Some(IpcResponse::Config { mut config, .. }) = current else {
            return "服务未连接，没能切换学习";
        };
        config.learning_paused = !config.learning_paused;
        let done = if config.learning_paused {
            "已暂停学习"
        } else {
            "已恢复学习"
        };
        let saved = self
            .link
            .request(&IpcRequest::SetConfig { config }, ACTION_TIMEOUT);
        match saved {
            Some(IpcResponse::Config { config, revision }) => {
                self.apply_new_config(config, revision);
                done
            }
            Some(IpcResponse::Ack { ok: true }) => {
                self.sync_config_from_server(true);
                done
            }
            _ => "没能保存设置",
        }
    }

    fn sync_config_from_server(&mut self, force: bool) -> bool {
        if !force {
            if let Some(t) = self.last_config_poll {
                if t.elapsed() < Duration::from_secs(2) {
                    return false;
                }
            }
        }
        // Only from a server that answers, and briefly: this runs on the host's UI thread (focus
        // changes, the tray menu).
        if self.link.status() != LinkStatus::Connected {
            return false;
        }
        self.last_config_poll = Some(Instant::now());
        if let Some(IpcResponse::Config { config, revision }) =
            self.link.request(&IpcRequest::GetConfig, KEY_TIMEOUT)
        {
            if revision != self.config_revision || config != self.config {
                self.apply_new_config(config, revision);
                return true;
            }
        }
        false
    }

    fn note_preserved_punct(&mut self, kind: PunctHotkey) {
        self.last_preserved_punct = Some((kind, Instant::now()));
    }

    fn consume_recent_preserved_punct(&mut self, kind: PunctHotkey) -> bool {
        let matched = self
            .last_preserved_punct
            .is_some_and(|(prev, at)| prev == kind && at.elapsed() < Duration::from_millis(120));
        if matched {
            self.last_preserved_punct = None;
        }
        matched
    }

    fn hide_candidate_window(&self) {
        if let Some(ref wnd) = self.candidate_wnd {
            wnd.hide();
        }
    }

    /// Sends `req` with the time budget of its kind (see `server_link`).
    fn send_ipc(&mut self, req: &IpcRequest) -> Option<IpcResponse> {
        let timeout = match req {
            IpcRequest::Ping
            | IpcRequest::Convert { .. }
            | IpcRequest::SuggestEnglish { .. }
            | IpcRequest::Commit { .. }
            | IpcRequest::Undo { .. }
            | IpcRequest::ResetSession { .. } => KEY_TIMEOUT,
            _ => ACTION_TIMEOUT,
        };
        self.link.request(req, timeout)
    }

    fn render_candidates(&mut self) {
        if !self.session.is_composing() {
            self.hide_candidate_window();
            return;
        }
        let mode_label = if self.session.is_english_composing() {
            "英"
        } else if self.session.force_chinese_punct() {
            "中。"
        } else if self.session.chinese_punct() {
            "中"
        } else {
            "中."
        }
        .to_owned();
        let caret = self.last_caret_rect;
        let page_size = self.session.page_size();
        let _ = self.ensure_candidate_window();
        // Pages hold what fits on the caret's monitor: every candidate shown can be picked and
        // nothing that can be picked is hidden.
        let starts = match self.candidate_wnd.as_mut() {
            Some(wnd) => wnd.paginate(self.session.all_candidates(), page_size, caret),
            None => None,
        };
        self.session.set_page_starts(starts);
        let (page_idx, total_pages, slice, selected_in_page) = self.session.current_page();
        let page_text = if self.session.is_single_char_mode() {
            format!("字 {}/{}", page_idx + 1, total_pages.max(1))
        } else if total_pages > 1 {
            format!("{}/{}", page_idx + 1, total_pages)
        } else {
            String::new()
        };
        let view = CandidateViewState {
            preedit: self.session.panel_preedit(),
            mode_label,
            page_text,
            candidates: slice.to_vec(),
            selected_in_page,
            is_toast: false,
            status_note: self.link.candidate_note().to_owned(),
        };
        if let Some(wnd) = self.candidate_wnd.as_mut() {
            wnd.update_and_show(view, caret);
        }
    }

    fn lang_bar_state(&self, open: bool) -> LangBarState {
        LangBarState {
            mode: self.session.mode(),
            chinese_punct: self.session.chinese_punct(),
            force_chinese_punct: self.session.force_chinese_punct(),
            open,
            service: self.link.tooltip_text(),
            online: self.link.status() != LinkStatus::Offline,
            learning_paused: self.config.learning_paused,
            can_restart: self.link.may_start_server(),
            can_open_settings: !self.link.host_sandboxed(),
            shift_opens: self.config.shift_toggle,
        }
    }

    /// Drops the per-field key state that must not outlive a focus change.
    fn clear_transient_key_state(&mut self) {
        self.undo_guard = None;
        self.swallow_backspace_repeat = false;
        self.shift_mouse_mark = None;
    }
}

#[implement(
    ITfTextInputProcessorEx,
    ITfKeyEventSink,
    ITfThreadMgrEventSink,
    ITfCompositionSink,
    ITfDisplayAttributeProvider,
    ITfCompartmentEventSink,
    ITfTextLayoutSink
)]
pub struct TextService {
    inner: Rc<RefCell<TextServiceState>>,
}

impl TextService {
    pub fn new() -> Self {
        dll_add_ref();
        Self {
            inner: Rc::new(RefCell::new(TextServiceState::new())),
        }
    }

    fn deactivate_internal(&self) {
        let layout_sink = self.inner.borrow_mut().layout_sink.take();
        unadvise_layout_sink(layout_sink);
        let (tm_opt, tid, tm_cookie, comp_cookie, oc_cookie, lang_bar_btn, session_id) = {
            let mut st = self.inner.borrow_mut();
            st.session.on_focus_change();
            st.clear_transient_key_state();
            st.last_test_key = None;
            st.last_preserved_punct = None;
            *st.composition.borrow_mut() = None;
            st.hide_candidate_window();
            st.candidate_wnd = None;
            let res = (
                st.thread_mgr.take(),
                st.tid,
                std::mem::replace(&mut st.thread_mgr_cookie, TF_INVALID_COOKIE),
                std::mem::replace(&mut st.conv_comp_cookie, TF_INVALID_COOKIE),
                std::mem::replace(&mut st.openclose_cookie, TF_INVALID_COOKIE),
                st.lang_bar_btn.take(),
                st.session_id,
            );
            st.link.disconnect();
            st.ui_events = None;
            st.last_lang_bar = None;
            res
        };
        let _ = session_id;

        if let Some(btn) = lang_bar_btn {
            btn.detach();
            if let Some(ref tm) = tm_opt {
                if let Ok(lb_mgr) = tm.cast::<ITfLangBarItemMgr>() {
                    let item: ITfLangBarItem = btn.to_interface::<ITfLangBarItemButton>().into();
                    unsafe {
                        let _ = lb_mgr.RemoveItem(&item);
                    }
                }
            }
        }

        if let Some(tm) = tm_opt {
            tsf_log!("lifecycle", "deactivate tid={tid}");
            let g = active_guids();
            if let Ok(km) = tm.cast::<ITfKeystrokeMgr>() {
                unsafe {
                    let _ = km.UnpreserveKey(&g.preserved_key_shift, &PRESERVED_KEY_SHIFT);
                    let _ = km.UnpreserveKey(&g.preserved_key_punct, &PRESERVED_KEY_PUNCT);
                    let _ = km.UnpreserveKey(
                        &g.preserved_key_force_punct,
                        &PRESERVED_KEY_FORCE_PUNCT,
                    );
                    let _ = km.UnadviseKeyEventSink(tid);
                }
            }
            unadvise_compartment_sink(
                &tm,
                &GUID_COMPARTMENT_KEYBOARD_INPUTMODE_CONVERSION,
                comp_cookie,
            );
            unadvise_compartment_sink(&tm, &GUID_COMPARTMENT_KEYBOARD_OPENCLOSE, oc_cookie);
            if tm_cookie != TF_INVALID_COOKIE {
                if let Ok(src) = tm.cast::<ITfSource>() {
                    unsafe {
                        let _ = src.UnadviseSink(tm_cookie);
                    }
                }
            }
        }
    }

    fn sync_mode_compartment(&self) {
        sync_mode_compartment_for(&self.inner);
    }

    fn show_toast_label(&self, pic: Option<&ITfContext>, label: &str) {
        self.inner.borrow_mut().sync_config_from_server(false);
        if !self.inner.borrow().config.show_mode_toast {
            return;
        }
        if self.inner.borrow().last_caret_rect.is_none() {
            if let Some(ctx) = pic {
                let (_, caret) = self.read_context_and_caret(ctx);
                if let Some(rc) = caret {
                    self.inner.borrow_mut().last_caret_rect = Some(rc);
                }
            }
        }
        let mut st = self.inner.borrow_mut();
        let caret = st.last_caret_rect;
        if let Some(wnd) = st.ensure_candidate_window() {
            wnd.show_mode_toast(label, caret);
        }
    }

    fn show_mode_toast_now(&self, pic: Option<&ITfContext>) {
        let label = match self.inner.borrow().session.mode() {
            InputMode::Chinese => "中",
            InputMode::English => "英",
        };
        self.show_toast_label(pic, label);
    }

    /// Shows the result of an explicit command near the caret (also with mode toasts turned
    /// off). While composing it covers the candidate list for a moment; the list comes back.
    fn show_message(&self, pic: Option<&ITfContext>, text: &str) {
        if self.inner.borrow().last_caret_rect.is_none() {
            if let Some(ctx) = pic {
                let (_, caret) = self.read_context_and_caret(ctx);
                if let Some(rc) = caret {
                    self.inner.borrow_mut().last_caret_rect = Some(rc);
                }
            }
        }
        let mut st = self.inner.borrow_mut();
        let caret = st.last_caret_rect;
        let over_list = st.session.is_composing();
        if let Some(wnd) = st.ensure_candidate_window() {
            wnd.show_toast(text, caret, over_list);
        }
    }

    fn toggle_punctuation_mode(&self, pic: Option<&ITfContext>) {
        let (chinese_punct, is_composing) = {
            let mut st = self.inner.borrow_mut();
            let punct = st.session.toggle_chinese_punct();
            (punct, st.session.is_composing())
        };
        self.sync_mode_compartment();
        if is_composing {
            self.inner.borrow_mut().render_candidates();
        } else {
            self.show_toast_label(pic, if chinese_punct { "，。" } else { ",." });
        }
    }

    fn toggle_force_chinese_punct_mode(&self, pic: Option<&ITfContext>) {
        let (forced, is_composing) = {
            let mut st = self.inner.borrow_mut();
            let forced = st.session.toggle_force_chinese_punct();
            (forced, st.session.is_composing())
        };
        self.sync_mode_compartment();
        if is_composing {
            self.inner.borrow_mut().render_candidates();
        } else {
            self.show_toast_label(pic, if forced { "全，。" } else { "，。" });
        }
    }

    fn read_context_and_caret(&self, context: &ITfContext) -> (String, Option<RECT>) {
        let read = self.read_context(context);
        (read.text, read.caret)
    }

    /// Text before the caret, caret rectangle, private-field and empty-selection flags.
    fn read_context(&self, context: &ITfContext) -> ContextRead {
        let (tid, comp) = {
            let st = self.inner.borrow();
            let comp = st.composition.borrow().clone();
            (st.tid, comp)
        };
        let out = Rc::new(RefCell::new(ContextRead::default()));
        let sess: ITfEditSession =
            ReadContextAndCaretSession::new(context.clone(), comp, Rc::clone(&out)).into();
        let ran = unsafe { context.RequestEditSession(tid, &sess, TF_ES_SYNC | TF_ES_READ) };
        let read = out.borrow().clone();
        if !request_edit_session_failed(&ran) {
            self.inner.borrow_mut().private_input = read.private;
        }
        read
    }

    /// B8: Backspace right after a learned commit un-learns it only while the commit is still
    /// in place: little time passed, no mouse click since, nothing selected and the committed
    /// text still ends right before the caret.
    fn undo_still_valid(&self, context: Option<&ITfContext>) -> bool {
        let guard = self.inner.borrow_mut().undo_guard.take();
        let (Some(guard), Some(context)) = (guard, context) else {
            return false;
        };
        if guard.at.elapsed() > UNDO_WINDOW || mouse_press_mark() != guard.mouse {
            return false;
        }
        let read = self.read_context(context);
        read.collapsed && !read.private && commit_precedes_caret(&read.text, &guard.text)
    }

    fn run_cancel_composition(&self, context: &ITfContext, sync: bool) {
        self.run_end_composition(context, "", sync);
    }

    /// Ends the current composition, leaving `keep` in the document (empty = discard it).
    fn run_end_composition(&self, context: &ITfContext, keep: &str, sync: bool) {
        let (tid, comp) = {
            let st = self.inner.borrow();
            let comp = st.composition.borrow_mut().take();
            (st.tid, comp)
        };
        if comp.is_none() {
            return;
        }
        let sess: ITfEditSession =
            CancelCompositionSession::keeping(context.clone(), comp, keep).into();
        let flags = if sync {
            TF_ES_SYNC | TF_ES_READWRITE
        } else {
            TF_ES_ASYNCDONTCARE | TF_ES_READWRITE
        };
        let res = unsafe { context.RequestEditSession(tid, &sess, flags) };
        if request_edit_session_failed(&res) {
            let sync_hr = result_hr_u32(&res);
            let async_hr = if sync {
                let r2 = unsafe {
                    context.RequestEditSession(tid, &sess, TF_ES_ASYNCDONTCARE | TF_ES_READWRITE)
                };
                Some(result_hr_u32(&r2))
            } else {
                None
            };
            tsf_log!(
                "edit_session",
                "RequestEditSession(cancel) sync={} sync_hr=0x{:08x} async_hr={:?}",
                sync,
                sync_hr,
                async_hr.map(|h| format!("0x{h:08x}"))
            );
        }
    }
}

impl TextService_Impl {
    /// Observe layout changes of `context` so the candidate window follows the composition once the
    /// host has actually laid it out (the first `GetTextExt` after focusing a window is often stale).
    fn ensure_layout_sink(&self, context: &ITfContext) {
        let same = self
            .inner
            .borrow()
            .layout_sink
            .as_ref()
            .is_some_and(|(c, _)| c.as_raw() == context.as_raw());
        if same {
            return;
        }
        let old = self.inner.borrow_mut().layout_sink.take();
        unadvise_layout_sink(old);
        let Ok(src) = context.cast::<ITfSource>() else {
            return;
        };
        let sink: ITfTextLayoutSink = self.to_interface();
        match unsafe { src.AdviseSink(&ITfTextLayoutSink::IID, &sink) } {
            Ok(cookie) => {
                self.inner.borrow_mut().layout_sink = Some((context.clone(), cookie));
            }
            Err(e) => {
                tsf_log!(
                    "caret",
                    "AdviseSink(TextLayout) failed hr=0x{:08x}",
                    e.code().0 as u32
                );
            }
        }
    }

    fn activate_impl(&self, ptim: Ref<ITfThreadMgr>, tid: u32, dwflags: u32) -> Result<()> {
        let tm = ptim.ok()?.clone();
        self.deactivate_internal();

        {
            let mut st = self.inner.borrow_mut();
            st.tid = tid;
            st.thread_mgr = Some(tm.clone());
            if let Ok(cat_mgr) =
                unsafe { CoCreateInstance::<_, ITfCategoryMgr>(&CLSID_TF_CategoryMgr, None, CLSCTX_INPROC_SERVER) }
            {
                if let Ok(atom) = unsafe { cat_mgr.RegisterGUID(&active_guids().display_attr_input) } {
                    st.display_attr_atom = atom;
                }
            }
        }

        let key_sink: ITfKeyEventSink = self.to_interface();
        let keystroke_mgr: ITfKeystrokeMgr = tm.cast()?;
        let adv_key_res = unsafe { keystroke_mgr.AdviseKeyEventSink(tid, &key_sink, true) };
        let key_hr = res_unit_hr(&adv_key_res);
        if adv_key_res.is_err() {
            tsf_log!(
                "lifecycle",
                "activate tid={tid} dwflags=0x{dwflags:x} AdviseKeyEventSink failed hr=0x{key_hr:08x}"
            );
        }
        adv_key_res?;

        let g = active_guids();
        let shift_desc: Vec<u16> = "Toggle Chinese/English".encode_utf16().collect();
        let punct_desc: Vec<u16> = "Toggle Chinese/English Punctuation".encode_utf16().collect();
        let force_punct_desc: Vec<u16> =
            "Toggle Forced Chinese Punctuation".encode_utf16().collect();
        let _ = unsafe {
            keystroke_mgr.PreserveKey(
                tid,
                &g.preserved_key_shift,
                &PRESERVED_KEY_SHIFT,
                &shift_desc,
            )
        };
        let _ = unsafe {
            keystroke_mgr.PreserveKey(
                tid,
                &g.preserved_key_punct,
                &PRESERVED_KEY_PUNCT,
                &punct_desc,
            )
        };
        let _ = unsafe {
            keystroke_mgr.PreserveKey(
                tid,
                &g.preserved_key_force_punct,
                &PRESERVED_KEY_FORCE_PUNCT,
                &force_punct_desc,
            )
        };

        let tm_sink: ITfThreadMgrEventSink = self.to_interface();
        let source: ITfSource = tm.cast()?;
        let adv_tm_res = unsafe { source.AdviseSink(&ITfThreadMgrEventSink::IID, &tm_sink) };
        let tm_hr = res_unit_hr(&adv_tm_res);
        if adv_tm_res.is_err() {
            tsf_log!(
                "lifecycle",
                "activate tid={tid} dwflags=0x{dwflags:x} AdviseSink(TM) failed hr=0x{tm_hr:08x}"
            );
        }
        let cookie = adv_tm_res?;
        self.inner.borrow_mut().thread_mgr_cookie = cookie;

        // Routes from the candidate window and the tray menu back to this text service. They
        // hold weak references, so they never keep it alive.
        let weak_ui = self.to_interface::<ITfKeyEventSink>().downgrade().ok();
        let ui_events: CandidateEventHandler = Rc::new(move |event| {
            if let Some(sink) = weak_ui.as_ref().and_then(|w| w.upgrade()) {
                if let Ok(this) = sink.cast_object_ref::<TextService>() {
                    this.on_candidate_event(event);
                }
            }
        });
        self.inner.borrow_mut().ui_events = Some(ui_events);

        let mut lb_hr: Option<u32> = None;
        if let Ok(lb_mgr) = tm.cast::<ITfLangBarItemMgr>() {
            let init_state = self.inner.borrow().lang_bar_state(true);
            let weak_inner: Weak<RefCell<TextServiceState>> = Rc::downgrade(&self.inner);
            let weak_cmd = self.to_interface::<ITfKeyEventSink>().downgrade().ok();
            let btn = ComObject::new(LangBarModeButton::new(
                g.clsid,
                init_state,
                Box::new(move || {
                    if let Some(inner_rc) = weak_inner.upgrade() {
                        toggle_mode_from_lang_bar(&inner_rc);
                    }
                }),
                Box::new(move |cmd| {
                    if let Some(sink) = weak_cmd.as_ref().and_then(|w| w.upgrade()) {
                        if let Ok(this) = sink.cast_object_ref::<TextService>() {
                            this.on_lang_bar_command(cmd);
                        }
                    }
                }),
            ));
            let item: ITfLangBarItem = btn.to_interface::<ITfLangBarItemButton>().into();
            let add_res = unsafe { lb_mgr.AddItem(&item) };
            lb_hr = Some(res_unit_hr(&add_res));
            if add_res.is_ok() {
                self.inner.borrow_mut().lang_bar_btn = Some(btn);
            } else {
                btn.detach();
            }
        }

        // Switching to Pyn turns it on. Afterwards the application, the system IME hotkey or the
        // user may close it through OPENCLOSE, which is respected (`on_open_close_changed`).
        set_keyboard_open(&self.inner);
        self.sync_mode_compartment();
        let comp_sink: ITfCompartmentEventSink = self.to_interface();
        let adv_conv = advise_compartment_sink(
            &tm,
            &GUID_COMPARTMENT_KEYBOARD_INPUTMODE_CONVERSION,
            &comp_sink,
        );
        let conv_hr: Option<u32> = adv_conv.as_ref().map(res_unit_hr);
        if let Some(Ok(ck)) = adv_conv {
            self.inner.borrow_mut().conv_comp_cookie = ck;
        }
        if let Some(Ok(ck)) =
            advise_compartment_sink(&tm, &GUID_COMPARTMENT_KEYBOARD_OPENCLOSE, &comp_sink)
        {
            self.inner.borrow_mut().openclose_cookie = ck;
        }

        if is_enabled() {
            let openclose = get_compartment_i32(&tm, &GUID_COMPARTMENT_KEYBOARD_OPENCLOSE);
            let conv =
                get_compartment_i32(&tm, &GUID_COMPARTMENT_KEYBOARD_INPUTMODE_CONVERSION);
            tsf_log!(
                "lifecycle",
                "activate tid={tid} dwflags=0x{dwflags:x} key_hr=0x{key_hr:08x} tm_hr=0x{tm_hr:08x} lb_hr={:?} conv_hr={:?} openclose={:?} conv={:?}",
                lb_hr.map(|h| format!("0x{h:08x}")),
                conv_hr.map(|h| format!("0x{h:08x}")),
                openclose,
                conv
            );
        }

        // Reach (or start) the server now, so the model loads before the first key.
        self.inner.borrow_mut().link.poll();
        self.refresh_lang_bar();
        Ok(())
    }

    fn run_commit_text(&self, context: &ITfContext, text: String) {
        self.run_commit_text_with_sync(context, text, true);
    }

    fn run_commit_text_with_sync(&self, context: &ITfContext, text: String, sync: bool) {
        let (tid, comp) = {
            let st = self.inner.borrow();
            let comp = st.composition.borrow_mut().take();
            (st.tid, comp)
        };
        let comp_sink: ITfCompositionSink = self.to_interface();
        let sess: ITfEditSession =
            CommitCompositionSession::new(context.clone(), comp, comp_sink, text).into();
        let flags = if sync {
            TF_ES_SYNC | TF_ES_READWRITE
        } else {
            TF_ES_ASYNCDONTCARE | TF_ES_READWRITE
        };
        let res = unsafe { context.RequestEditSession(tid, &sess, flags) };
        if request_edit_session_failed(&res) {
            let sync_hr = result_hr_u32(&res);
            let async_hr = if sync {
                let r2 = unsafe {
                    context.RequestEditSession(tid, &sess, TF_ES_ASYNCDONTCARE | TF_ES_READWRITE)
                };
                Some(result_hr_u32(&r2))
            } else {
                None
            };
            tsf_log!(
                "edit_session",
                "RequestEditSession(commit) sync={} sync_hr=0x{:08x} async_hr={:?}",
                sync,
                sync_hr,
                async_hr.map(|h| format!("0x{h:08x}"))
            );
        }
    }

    fn run_update_composition(&self, context: &ITfContext, preedit: String) -> (bool, Option<String>) {
        self.run_update_composition_with_sync(context, preedit, true)
    }

    fn run_update_composition_with_sync(
        &self,
        context: &ITfContext,
        preedit: String,
        sync: bool,
    ) -> (bool, Option<String>) {
        let (tid, comp_slot, atom) = {
            let st = self.inner.borrow();
            (st.tid, Rc::clone(&st.composition), st.display_attr_atom)
        };
        let comp_sink: ITfCompositionSink = self.to_interface();
        let caret_out = Rc::new(RefCell::new(None));
        let context_out = Rc::new(RefCell::new(None));
        let private_out = Rc::new(Cell::new(false));
        let sess: ITfEditSession = UpdateCompositionSession::new(
            context.clone(),
            comp_slot,
            comp_sink,
            preedit,
            atom,
            Rc::clone(&caret_out),
            Rc::clone(&context_out),
            Rc::clone(&private_out),
        )
        .into();
        let flags = if sync {
            TF_ES_SYNC | TF_ES_READWRITE
        } else {
            TF_ES_ASYNCDONTCARE | TF_ES_READWRITE
        };
        let sync_res = unsafe { context.RequestEditSession(tid, &sess, flags) };
        let sync_failed = request_edit_session_failed(&sync_res);
        let res = if sync && sync_failed {
            let sync_hr = result_hr_u32(&sync_res);
            let async_res = unsafe {
                context.RequestEditSession(tid, &sess, TF_ES_ASYNCDONTCARE | TF_ES_READWRITE)
            };
            if request_edit_session_failed(&async_res) {
                tsf_log!(
                    "edit_session",
                    "RequestEditSession(update) sync_hr=0x{:08x} async_hr=0x{:08x}",
                    sync_hr,
                    result_hr_u32(&async_res)
                );
            } else {
                tsf_log!(
                    "edit_session",
                    "RequestEditSession(update) sync_hr=0x{:08x} async_ok=0x{:08x}",
                    sync_hr,
                    result_hr_u32(&async_res)
                );
            }
            async_res
        } else {
            if sync_failed {
                tsf_log!(
                    "edit_session",
                    "RequestEditSession(update) sync=false hr=0x{:08x}",
                    result_hr_u32(&sync_res)
                );
            }
            sync_res
        };
        let ok = !request_edit_session_failed(&res);
        let new_caret = *caret_out.borrow();
        if new_caret.is_some() {
            self.inner.borrow_mut().last_caret_rect = new_caret;
        }
        let pre_ctx = context_out.borrow().clone();
        if pre_ctx.is_some() {
            // The session ran synchronously, so it also checked the field's input scope.
            self.inner.borrow_mut().private_input = private_out.get();
        }
        (ok, pre_ctx)
    }

    fn refresh_english_suggestions_from_server(&self, poll_config_fallback: bool) {
        let eng_keys_opt = {
            let mut st = self.inner.borrow_mut();
            if st.session.take_english_suggest_needed() {
                Some(st.session.keys().to_owned())
            } else {
                None
            }
        };
        if let Some(eng_keys) = eng_keys_opt {
            let resp = self.inner.borrow_mut().send_ipc(&IpcRequest::SuggestEnglish {
                keys: eng_keys.clone(),
                limit: 15,
            });
            if let Some(IpcResponse::Candidates {
                candidates,
                config_revision,
                ..
            }) = resp
            {
                let mut st = self.inner.borrow_mut();
                if st.session.keys() == eng_keys && !candidates.is_empty() {
                    st.session.set_candidates(candidates);
                }
                if config_revision != 0 && config_revision != st.config_revision {
                    st.sync_config_from_server(true);
                }
            }
        } else if poll_config_fallback {
            self.inner.borrow_mut().sync_config_from_server(false);
        }
    }

    fn apply_shift_toggle_action(&self, pic: Option<&ITfContext>, action: KeyAction) {
        let tm = self.inner.borrow().thread_mgr.clone();
        if !keyboard_open(tm.as_ref()) {
            // Closed (B11): a clean Shift tap opens Pyn again, in Chinese.
            if !matches!(action, KeyAction::PassThrough) {
                {
                    let mut st = self.inner.borrow_mut();
                    st.session.reset_composing();
                    st.session.set_mode(InputMode::Chinese);
                }
                set_keyboard_open(&self.inner);
                self.sync_mode_compartment();
                tsf_log!("compartment", "Shift tap opened the keyboard");
                self.show_mode_toast_now(pic);
            }
            self.refresh_lang_bar();
            return;
        }
        self.sync_mode_compartment();
        match action {
            KeyAction::UpdateComposition { need_convert } => {
                if need_convert {
                    let (inline_preedit, ctx_text) = {
                        let st = self.inner.borrow();
                        (st.session.inline_preedit(), st.last_context_text.clone())
                    };
                    if let Some(ctx) = pic {
                        let _ = self.run_update_composition_with_sync(ctx, inline_preedit, false);
                    }
                    self.request_candidates(ctx_text);
                } else {
                    self.refresh_english_suggestions_from_server(false);
                }
                self.inner.borrow_mut().render_candidates();
            }
            KeyAction::Commit { text, .. } => {
                if let Some(ctx) = pic {
                    self.run_commit_text(ctx, text);
                }
                let mut st = self.inner.borrow_mut();
                st.last_test_key = None;
                st.hide_candidate_window();
                let sid = st.session_id;
                let _ = st.send_ipc(&IpcRequest::ResetSession { session_id: sid });
                drop(st);
                self.show_mode_toast_now(pic);
            }
            KeyAction::ConsumedNoChange => {
                self.show_mode_toast_now(pic);
            }
            _ => {}
        }
    }

    fn handle_shift_release_event(&self, pic: Option<&ITfContext>, wparam: usize) -> bool {
        let (ev, mods) = map_win_key(wparam, true);
        if matches!(ev, KeyEvent::ShiftUp) {
            let pending = self.inner.borrow().session.shift_pending_tap();
            if pending {
                self.cancel_shift_tap_if_clicked();
                let action = self.inner.borrow_mut().session.handle_key(ev, mods);
                self.apply_shift_toggle_action(pic, action);
                return true;
            }
        }
        false
    }

    /// Asks the server for candidates of the current keys after `ctx_text` (and the locked
    /// prefix) and stores them; without an answer (offline, model loading) the raw keys are the
    /// only candidate.
    fn request_candidates(&self, ctx_text: String) {
        let (rem_keys, locked_prefix, sid) = {
            let st = self.inner.borrow();
            (
                st.session.keys().to_owned(),
                st.session.locked_text(),
                st.session_id,
            )
        };
        let convert_ctx = if locked_prefix.is_empty() {
            ctx_text
        } else {
            format!("{ctx_text}{locked_prefix}")
        };
        let resp = self.inner.borrow_mut().send_ipc(&IpcRequest::Convert {
            session_id: sid,
            context: convert_ctx,
            keys: rem_keys.clone(),
            limit: 250,
        });
        let mut st = self.inner.borrow_mut();
        if let Some(IpcResponse::Candidates {
            candidates,
            config_revision,
            items,
            segmented_preedit,
            first_char_offset,
            first_syllable_len,
            ..
        }) = resp
        {
            if !items.is_empty() {
                st.session.set_rich_candidates(
                    items,
                    segmented_preedit,
                    first_char_offset,
                    first_syllable_len,
                );
            } else {
                st.session.set_candidates(candidates);
            }
            if config_revision != 0 && config_revision != st.config_revision {
                st.sync_config_from_server(true);
            }
        } else {
            st.session.set_candidates(vec![rem_keys]);
        }
    }

    /// Converts the current keys again without touching the document (the server came back or
    /// forgot a word) and redraws the candidates.
    fn reconvert(&self) {
        let (action, ctx_text) = {
            let mut st = self.inner.borrow_mut();
            (st.session.refresh_action(), st.last_context_text.clone())
        };
        match action {
            KeyAction::UpdateComposition { need_convert: true } => {
                self.request_candidates(ctx_text)
            }
            KeyAction::UpdateComposition {
                need_convert: false,
            } => self.refresh_english_suggestions_from_server(false),
            _ => {}
        }
        self.inner.borrow_mut().render_candidates();
    }

    /// Context of the live composition, else the focused document's top context.
    fn composition_context(&self) -> Option<ITfContext> {
        let (comp, tm) = {
            let st = self.inner.borrow();
            let comp = st.composition.borrow().clone();
            (comp, st.thread_mgr.clone())
        };
        let from_comp = comp
            .and_then(|c| unsafe { c.GetRange() }.ok())
            .and_then(|r| unsafe { r.GetContext() }.ok());
        if from_comp.is_some() {
            return from_comp;
        }
        let dm = unsafe { tm?.GetFocus() }.ok()?;
        unsafe { dm.GetTop() }.ok()
    }

    /// Runs an action that came from the mouse (pick, wheel paging) the way a key would.
    fn apply_ui_action(&self, action: KeyAction) {
        if matches!(action, KeyAction::PassThrough | KeyAction::ConsumedNoChange) {
            return;
        }
        if let Some(context) = self.composition_context() {
            let _ = self.execute_action(&context, action);
        }
    }

    /// Clicks, wheel steps and timers of the candidate window (B5, A4, B7).
    fn on_candidate_event(&self, event: CandidateEvent) {
        // A key or another event is being handled (re-entered through a nested message loop).
        if self.inner.try_borrow_mut().is_err() {
            return;
        }
        match event {
            CandidateEvent::Pick(index) => {
                let action = {
                    let mut st = self.inner.borrow_mut();
                    if !st.session.is_composing() {
                        return;
                    }
                    st.session.pick_on_page(index)
                };
                self.apply_ui_action(action);
            }
            CandidateEvent::Page(next) => {
                let action = {
                    let mut st = self.inner.borrow_mut();
                    if !st.session.is_composing() {
                        return;
                    }
                    let key = if next {
                        KeyEvent::PageDown
                    } else {
                        KeyEvent::PageUp
                    };
                    st.session.handle_key(key, KeyModifiers::default())
                };
                self.apply_ui_action(action);
            }
            CandidateEvent::StatusTick => {
                let (changed, composing, connected) = {
                    let mut st = self.inner.borrow_mut();
                    let before = st.link.status();
                    st.link.poll();
                    let now = st.link.status();
                    (
                        now != before,
                        st.session.is_composing(),
                        now == LinkStatus::Connected,
                    )
                };
                if changed && composing {
                    if connected {
                        self.reconvert();
                    } else {
                        self.inner.borrow_mut().render_candidates();
                    }
                }
            }
            CandidateEvent::ToastDone => {
                let mut st = self.inner.borrow_mut();
                if st.session.is_composing() {
                    st.render_candidates();
                }
            }
        }
        self.refresh_lang_bar();
    }

    /// Right-click menu of the tray button (B6).
    fn on_lang_bar_command(&self, command: LangBarCommand) {
        if self.inner.try_borrow_mut().is_err() {
            return;
        }
        match command {
            LangBarCommand::MenuOpening => {
                // Fresh state for the menu, without keeping the host waiting long.
                let mut st = self.inner.borrow_mut();
                st.link.begin_budget(MENU_IPC_BUDGET);
                st.link.poll();
                st.sync_config_from_server(true);
                st.link.end_budget();
            }
            LangBarCommand::OpenSettings => {
                if let Err(e) = launch_settings() {
                    tsf_log!("langbar", "open settings failed: {}", e);
                    self.show_message(None, "没能打开设置程序");
                }
            }
            LangBarCommand::TogglePunct => self.toggle_punctuation_mode(None),
            LangBarCommand::ToggleLearningPause => self.toggle_learning_pause(),
            LangBarCommand::RestartServer => {
                let restarted = self.inner.borrow_mut().link.restart();
                self.show_message(
                    None,
                    if restarted {
                        "正在重启服务…"
                    } else {
                        "没能重启服务，请在设置程序里操作"
                    },
                );
            }
        }
        self.refresh_lang_bar();
    }

    /// Tray menu: pause / resume learning. Only with a connected server and within
    /// `MENU_IPC_BUDGET`, since the host's UI thread waits for it.
    fn toggle_learning_pause(&self) {
        let msg = {
            let mut st = self.inner.borrow_mut();
            if st.link.status() == LinkStatus::Connected {
                st.link.begin_budget(MENU_IPC_BUDGET);
                let msg = st.flip_learning_pause();
                st.link.end_budget();
                msg
            } else {
                "服务未连接，没能切换学习"
            }
        };
        self.show_message(None, msg);
    }

    /// Ctrl+Del (B7): the server forgets the highlighted candidate if it was learned.
    fn forget_highlighted(&self, context: &ITfContext) {
        let Some(text) = self.inner.borrow().session.highlighted_candidate() else {
            return;
        };
        let resp = self
            .inner
            .borrow_mut()
            .send_ipc(&IpcRequest::ForgetUserWord { text });
        let msg = match resp {
            Some(IpcResponse::Ack { ok: true }) => {
                self.reconvert();
                "已删除学习记录"
            }
            Some(IpcResponse::Ack { ok: false }) => "这个词不是学来的",
            Some(IpcResponse::Error { message }) if message == ERR_MODEL_LOADING => {
                "正在加载，请稍后再试"
            }
            Some(_) => "没能删除",
            None => "服务未连接",
        };
        self.show_message(Some(context), msg);
    }

    /// B10: a mouse click while Shift was held (Shift+click, drag-select) makes the release no
    /// tap.
    fn cancel_shift_tap_if_clicked(&self) {
        let mut st = self.inner.borrow_mut();
        if let Some(mark) = st.shift_mouse_mark.take() {
            if mark != mouse_press_mark() {
                st.session.cancel_shift_tap();
            }
        }
    }

    fn refresh_lang_bar(&self) {
        refresh_lang_bar_for(&self.inner);
    }

    /// OPENCLOSE changed (B11). Closed by the application or the system IME hotkey: the
    /// Chinese already composed stays, the rest of the composition goes and keys pass through
    /// until it is opened again.
    fn on_open_close_changed(&self) {
        let Ok(tm) = self.inner.try_borrow().map(|st| st.thread_mgr.clone()) else {
            return;
        };
        let open = keyboard_open(tm.as_ref());
        tsf_log!("compartment", "OnChange OPENCLOSE open={}", open);
        if !open {
            self.abandon_composition();
            if let Ok(mut st) = self.inner.try_borrow_mut() {
                st.clear_transient_key_state();
                st.hide_candidate_window();
            }
        }
        self.refresh_lang_bar();
    }

    /// Ends the composition the way a focus change does: the Chinese already locked in stays in
    /// the document, the pinyin goes and nothing is learned.
    fn abandon_composition(&self) {
        let keep = match self.inner.try_borrow() {
            Ok(st) if st.session.is_composing() => st.session.locked_text(),
            _ => return,
        };
        if let Some(context) = self.composition_context() {
            self.run_end_composition(&context, &keep, false);
        }
        let Ok(mut st) = self.inner.try_borrow_mut() else {
            return;
        };
        st.session.reset_composing();
        st.last_test_key = None;
        if let Ok(mut comp) = st.composition.try_borrow_mut() {
            *comp = None;
        }
        st.hide_candidate_window();
        let sid = st.session_id;
        let _ = st.send_ipc(&IpcRequest::ResetSession { session_id: sid });
    }

    /// B11: while closed every key goes to the application, but Shift taps are still followed,
    /// so that a clean tap (the same rules as the Chinese/English toggle) opens Pyn again.
    fn note_key_while_closed(&self, pic: Option<&ITfContext>, wparam: usize, lparam: isize) {
        let is_repeat = ((lparam as u32) & 0x4000_0000) != 0;
        let (ev, mods) = map_win_key(wparam, false);
        let dropped = {
            let Ok(mut st) = self.inner.try_borrow_mut() else {
                return;
            };
            let dropped = st.session.consume_dropped_shift_tap(ev, mods);
            st.session.note_test_key_with_repeat(ev, mods, is_repeat);
            if matches!(ev, KeyEvent::ShiftDown) && !is_repeat {
                if let Some(side) = shift_side(wparam, lparam) {
                    st.session.note_shift_side(side);
                }
                st.shift_mouse_mark = Some(mouse_press_mark());
            }
            dropped
        };
        if let Some(action) = dropped {
            self.apply_shift_toggle_action(pic, action);
        }
    }

    fn note_key_up(&self, wparam: usize) {
        if (wparam & 0xFF) as u16 == VK_BACK.0 {
            self.inner.borrow_mut().swallow_backspace_repeat = false;
        }
    }

    fn execute_action(&self, context: &ITfContext, action: KeyAction) -> bool {
        match action {
            KeyAction::PassThrough | KeyAction::ConsumedNoChange => true,
            KeyAction::PassThroughAndUndo => {
                let still_valid = self.undo_still_valid(Some(context));
                let mut st = self.inner.borrow_mut();
                let sid = st.session_id;
                if still_valid && !st.private_input {
                    let _ = st.send_ipc(&IpcRequest::Undo { session_id: sid });
                }
                true
            }
            KeyAction::UpdateComposition { need_convert } => {
                let inline_preedit = self.inner.borrow().session.inline_preedit();
                self.ensure_layout_sink(context);
                let (ok, pre_ctx) = self.run_update_composition(context, inline_preedit);
                if !ok {
                    let mut st = self.inner.borrow_mut();
                    st.session.reset_composing();
                    st.last_test_key = None;
                    *st.composition.borrow_mut() = None;
                    st.hide_candidate_window();
                    return false;
                }
                if need_convert {
                    let (ctx_text, caret) = match pre_ctx {
                        Some(ctx_s) if self.inner.borrow().last_caret_rect.is_some() => {
                            (ctx_s, None)
                        }
                        Some(ctx_s) => {
                            let (_, c) = self.read_context_and_caret(context);
                            (ctx_s, c)
                        }
                        None => self.read_context_and_caret(context),
                    };
                    {
                        let mut st = self.inner.borrow_mut();
                        st.last_context_text = ctx_text.clone();
                        if let Some(rc) = caret {
                            st.last_caret_rect = Some(rc);
                        }
                    }
                    self.request_candidates(ctx_text);
                } else {
                    if let Some(ctx_s) = pre_ctx {
                        self.inner.borrow_mut().last_context_text = ctx_s;
                    }
                    if self.inner.borrow().last_caret_rect.is_none() {
                        let (ctx_text, caret) = self.read_context_and_caret(context);
                        let mut st = self.inner.borrow_mut();
                        st.last_context_text = ctx_text;
                        if let Some(rc) = caret {
                            st.last_caret_rect = Some(rc);
                        }
                    }
                    self.refresh_english_suggestions_from_server(true);
                }
                self.inner.borrow_mut().render_candidates();
                true
            }
            KeyAction::Commit {
                text,
                learn_keys,
                learn_text,
            } => {
                let has_trailing_punct = learn_text.as_deref().is_some_and(|lt| text != lt);
                let committed = text.clone();
                self.run_commit_text(context, text);
                let mut st = self.inner.borrow_mut();
                st.hide_candidate_window();
                // How the commit looks, for the Backspace undo checks (B8).
                st.undo_guard = st.session.undo_armed().then(|| UndoGuard {
                    at: Instant::now(),
                    text: committed,
                    mouse: mouse_press_mark(),
                });
                let sid = st.session_id;
                let ctx_text = st.last_context_text.clone();
                // Nothing typed into a password / PIN / private field is ever learned.
                let learn = if st.private_input {
                    None
                } else {
                    learn_keys.zip(learn_text)
                };
                if let Some((lk, lt)) = learn {
                    let _ = st.send_ipc(&IpcRequest::Commit {
                        session_id: sid,
                        context: ctx_text,
                        keys: lk,
                        text: lt,
                    });
                    if has_trailing_punct {
                        let _ = st.send_ipc(&IpcRequest::ResetSession { session_id: sid });
                    }
                } else {
                    let _ = st.send_ipc(&IpcRequest::ResetSession { session_id: sid });
                }
                true
            }
            KeyAction::CancelComposition => {
                self.run_cancel_composition(context, true);
                let mut st = self.inner.borrow_mut();
                st.hide_candidate_window();
                let sid = st.session_id;
                let _ = st.send_ipc(&IpcRequest::ResetSession { session_id: sid });
                true
            }
        }
    }
}

impl Drop for TextService {
    fn drop(&mut self) {
        self.deactivate_internal();
        dll_release();
    }
}

impl ITfTextInputProcessor_Impl for TextService_Impl {
    fn Activate(&self, ptim: Ref<ITfThreadMgr>, tid: u32) -> Result<()> {
        self.activate_impl(ptim, tid, 0)
    }

    fn Deactivate(&self) -> Result<()> {
        self.deactivate_internal();
        Ok(())
    }
}

impl ITfTextInputProcessorEx_Impl for TextService_Impl {
    fn ActivateEx(&self, ptim: Ref<ITfThreadMgr>, tid: u32, dwflags: u32) -> Result<()> {
        self.activate_impl(ptim, tid, dwflags)
    }
}

// TSF calls these on the host's UI thread. Each runs behind `catch_panic`: a bug costs at most this
// one key or focus event (the key then goes to the application), never the host process.
impl ITfKeyEventSink_Impl for TextService_Impl {
    fn OnSetFocus(&self, fforeground: BOOL) -> Result<()> {
        catch_panic("key OnSetFocus", || Ok(()), || {
            self.on_key_sink_focus(fforeground)
        })
    }

    fn OnTestKeyDown(&self, pic: Ref<ITfContext>, wparam: WPARAM, lparam: LPARAM) -> Result<BOOL> {
        catch_panic("OnTestKeyDown", || Ok(BOOL(0)), || {
            self.on_test_key_down(pic, wparam, lparam)
        })
    }

    fn OnTestKeyUp(&self, pic: Ref<ITfContext>, wparam: WPARAM, lparam: LPARAM) -> Result<BOOL> {
        catch_panic("OnTestKeyUp", || Ok(BOOL(0)), || {
            self.on_test_key_up(pic, wparam, lparam)
        })
    }

    fn OnKeyDown(&self, pic: Ref<ITfContext>, wparam: WPARAM, lparam: LPARAM) -> Result<BOOL> {
        catch_panic("OnKeyDown", || Ok(BOOL(0)), || {
            self.on_key_down(pic, wparam, lparam)
        })
    }

    fn OnKeyUp(&self, pic: Ref<ITfContext>, wparam: WPARAM, lparam: LPARAM) -> Result<BOOL> {
        catch_panic("OnKeyUp", || Ok(BOOL(0)), || {
            self.on_key_up(pic, wparam, lparam)
        })
    }

    fn OnPreservedKey(&self, pic: Ref<ITfContext>, rguid: *const GUID) -> Result<BOOL> {
        catch_panic("OnPreservedKey", || Ok(BOOL(0)), || {
            self.on_preserved_key(pic, rguid)
        })
    }
}

impl TextService_Impl {
    fn on_key_sink_focus(&self, fforeground: BOOL) -> Result<()> {
        if !fforeground.as_bool() {
            let mut st = self.inner.borrow_mut();
            let mode = st.session.mode();
            st.session.on_focus_change();
            st.clear_transient_key_state();
            st.last_test_key = None;
            st.last_preserved_punct = None;
            *st.composition.borrow_mut() = None;
            st.hide_candidate_window();
            drop(st);
            tsf_log!("focus", "key_sink OnSetFocus fg=false mode={mode:?}");
        } else {
            let mode = {
                let mut st = self.inner.borrow_mut();
                st.sync_config_from_server(false);
                st.session.mode()
            };
            self.sync_mode_compartment();
            tsf_log!("focus", "key_sink OnSetFocus fg=true mode={mode:?}");
        }
        Ok(())
    }

    fn on_test_key_down(
        &self,
        pic: Ref<ITfContext>,
        wparam: windows::Win32::Foundation::WPARAM,
        lparam: windows::Win32::Foundation::LPARAM,
    ) -> Result<BOOL> {
        let vk = (wparam.0 & 0xFF) as u16;
        let tm_opt = self.inner.borrow().thread_mgr.clone();
        let disabled_info = inspect_context_disabled(tm_opt.as_ref(), pic.as_ref());
        // Closed through OPENCLOSE (B11): like a disabled field, keys go to the application.
        let closed = !keyboard_open(tm_opt.as_ref());
        if disabled_info.any_disabled() || closed {
            self.abandon_composition();
            if closed && !disabled_info.any_disabled() {
                self.note_key_while_closed(pic.as_ref(), wparam.0, lparam.0);
            }
            if is_enabled() {
                let oc = tm_opt
                    .as_ref()
                    .and_then(|t| get_compartment_i32(t, &GUID_COMPARTMENT_KEYBOARD_OPENCLOSE));
                let cv = tm_opt.as_ref().and_then(|t| {
                    get_compartment_i32(t, &GUID_COMPARTMENT_KEYBOARD_INPUTMODE_CONVERSION)
                });
                tsf_log!(
                    "key",
                    "OnTestKeyDown vk=0x{:02x} DISABLED kbd_dis={} empty={} tm_dis={} openclose={:?} conv={:?}",
                    vk,
                    disabled_info.ctx_kbd_disabled,
                    disabled_info.ctx_empty,
                    disabled_info.tm_kbd_disabled,
                    oc,
                    cv
                );
            }
            return Ok(BOOL(0));
        }

        let is_repeat = ((lparam.0 as u32) & 0x4000_0000) != 0;
        let (ev, mods) = map_win_key(wparam.0, false);

        // B9: auto-repeat of the Backspace that emptied the composition is swallowed until the
        // key is released; any new key press ends that.
        {
            let mut st = self.inner.borrow_mut();
            if st.swallow_backspace_repeat {
                if vk == VK_BACK.0 && is_repeat && !st.session.is_composing() {
                    return Ok(BOOL(1));
                }
                if !is_pure_modifier_or_toggle_vk(vk) {
                    st.swallow_backspace_repeat = false;
                }
            }
        }

        // B7: Ctrl+Del while composing forgets the highlighted candidate (in OnKeyDown).
        if is_forget_key(vk, mods) {
            let mut st = self.inner.borrow_mut();
            if st.session.is_composing() && st.session.highlighted_candidate().is_some() {
                st.last_test_key = Some((wparam.0, ev, mods));
                return Ok(BOOL(1));
            }
        }

        if vk == VK_OEM_PERIOD.0 && mods.ctrl && !mods.alt && !mods.shift && !mods.win {
            let mode = {
                let mut st = self.inner.borrow_mut();
                st.last_test_key = Some((wparam.0, ev, mods));
                st.session.note_test_key_with_repeat(ev, mods, is_repeat);
                st.session.mode()
            };
            tsf_log!(
                "key",
                "OnTestKeyDown vk=0x{:02x} mode={:?} composing=false eaten=true (ctrl_dot)",
                vk,
                mode
            );
            return Ok(BOOL(1));
        }

        if vk == VK_OEM_PERIOD.0 && mods.ctrl && mods.shift && !mods.alt && !mods.win {
            let mode = {
                let mut st = self.inner.borrow_mut();
                st.last_test_key = Some((wparam.0, ev, mods));
                st.session.note_test_key_with_repeat(ev, mods, is_repeat);
                st.session.mode()
            };
            tsf_log!(
                "key",
                "OnTestKeyDown vk=0x{:02x} mode={:?} composing=false eaten=true (ctrl_shift_dot)",
                vk,
                mode
            );
            return Ok(BOOL(1));
        }

        let dropped_action = self
            .inner
            .borrow_mut()
            .session
            .consume_dropped_shift_tap(ev, mods);
        if let Some(action) = dropped_action {
            self.apply_shift_toggle_action(pic.as_ref(), action);
        }

        let (eaten, fire_undo, fallback_commit, sid, mode, composing) = {
            let mut st = self.inner.borrow_mut();
            let eaten = st.session.should_consume(ev, mods);
            st.last_test_key = if eaten {
                Some((wparam.0, ev, mods))
            } else {
                None
            };
            st.session.note_test_key_with_repeat(ev, mods, is_repeat);
            if matches!(ev, KeyEvent::ShiftDown) && !is_repeat {
                // B10: which Shift went down, and the mouse state, to judge the release.
                if let Some(side) = shift_side(wparam.0, lparam.0) {
                    st.session.note_shift_side(side);
                }
                st.shift_mouse_mark = Some(mouse_press_mark());
            }
            let fallback_commit = if !eaten
                && !mods.ctrl
                && !mods.alt
                && !mods.win
                && !is_pure_modifier_or_toggle_vk(vk)
                && st.session.is_composing()
            {
                st.session.commit_raw_for_passthrough()
            } else {
                None
            };
            let fire_undo = if !eaten && fallback_commit.is_none() {
                st.session.note_passthrough_key(ev, mods);
                st.session.should_undo_on_passthrough_key(ev, mods)
            } else {
                false
            };
            (
                eaten,
                fire_undo,
                fallback_commit,
                st.session_id,
                st.session.mode(),
                st.session.is_composing(),
            )
        };
        if let Some(raw) = fallback_commit {
            if let Some(ctx) = pic.as_ref() {
                self.run_commit_text_with_sync(ctx, raw, false);
            }
            let mut st = self.inner.borrow_mut();
            st.hide_candidate_window();
            let _ = st.send_ipc(&IpcRequest::ResetSession { session_id: sid });
        } else if fire_undo && self.undo_still_valid(pic.as_ref()) {
            let mut st = self.inner.borrow_mut();
            if !st.private_input {
                let _ = st.send_ipc(&IpcRequest::Undo { session_id: sid });
            }
        }
        tsf_log!(
            "key",
            "OnTestKeyDown vk=0x{:02x} mode={:?} composing={} eaten={}",
            vk,
            mode,
            composing,
            eaten
        );
        self.refresh_lang_bar();
        Ok(BOOL::from(eaten))
    }

    fn on_test_key_up(
        &self,
        pic: Ref<ITfContext>,
        wparam: windows::Win32::Foundation::WPARAM,
        _lparam: windows::Win32::Foundation::LPARAM,
    ) -> Result<BOOL> {
        self.note_key_up(wparam.0);
        let _ = self.handle_shift_release_event(pic.as_ref(), wparam.0);
        Ok(BOOL(0))
    }

    fn on_key_down(
        &self,
        pic: Ref<ITfContext>,
        wparam: windows::Win32::Foundation::WPARAM,
        lparam: windows::Win32::Foundation::LPARAM,
    ) -> Result<BOOL> {
        let vk = (wparam.0 & 0xFF) as u16;
        let is_repeat = ((lparam.0 as u32) & 0x4000_0000) != 0;
        let tm_opt = self.inner.borrow().thread_mgr.clone();
        let disabled_info = inspect_context_disabled(tm_opt.as_ref(), pic.as_ref());
        let closed = !keyboard_open(tm_opt.as_ref());
        if disabled_info.any_disabled() || closed {
            self.abandon_composition();
            if closed && !disabled_info.any_disabled() {
                self.note_key_while_closed(pic.as_ref(), wparam.0, lparam.0);
            }
            tsf_log!(
                "key",
                "OnKeyDown vk=0x{:02x} DISABLED kbd_dis={} empty={} tm_dis={}",
                vk,
                disabled_info.ctx_kbd_disabled,
                disabled_info.ctx_empty,
                disabled_info.tm_kbd_disabled
            );
            return Ok(BOOL(0));
        }
        let context = pic.ok()?;
        let (ev, mods) = {
            let mut st = self.inner.borrow_mut();
            match st.last_test_key.take() {
                Some((wp, cached_ev, cached_mods)) if wp == wparam.0 => (cached_ev, cached_mods),
                _ => map_win_key(wparam.0, false),
            }
        };
        if vk == VK_BACK.0 && is_repeat {
            let st = self.inner.borrow();
            if st.swallow_backspace_repeat && !st.session.is_composing() {
                return Ok(BOOL(1));
            }
        }
        if is_forget_key(vk, mods) && self.inner.borrow().session.is_composing() {
            if !is_repeat {
                self.forget_highlighted(context);
            }
            return Ok(BOOL(1));
        }
        if vk == VK_OEM_PERIOD.0 && mods.ctrl && !mods.alt && !mods.shift && !mods.win {
            let skip = is_repeat
                || self
                    .inner
                    .borrow_mut()
                    .consume_recent_preserved_punct(PunctHotkey::Toggle);
            if !skip {
                self.toggle_punctuation_mode(Some(context));
            }
            tsf_log!(
                "key",
                "OnKeyDown vk=0x{:02x} action=TogglePunct eaten=true applied={}",
                vk,
                !skip
            );
            return Ok(BOOL(1));
        }
        if vk == VK_OEM_PERIOD.0 && mods.ctrl && mods.shift && !mods.alt && !mods.win {
            let skip = {
                let mut st = self.inner.borrow_mut();
                st.session.note_test_key_with_repeat(ev, mods, is_repeat);
                is_repeat || st.consume_recent_preserved_punct(PunctHotkey::ForceChinese)
            };
            if !skip {
                self.toggle_force_chinese_punct_mode(Some(context));
            }
            tsf_log!(
                "key",
                "OnKeyDown vk=0x{:02x} action=ToggleForceChinesePunct eaten=true applied={}",
                vk,
                !skip
            );
            return Ok(BOOL(1));
        }
        let was_composing = self.inner.borrow().session.is_composing();
        let need_ctx = self.inner.borrow().session.needs_idle_punct_context(ev, mods);
        let action = if need_ctx {
            let (ctx_str, _) = self.read_context_and_caret(context);
            let prev_ch = ctx_str.chars().last();
            self.inner
                .borrow_mut()
                .session
                .handle_key_with_context(ev, mods, prev_ch)
        } else {
            self.inner.borrow_mut().session.handle_key(ev, mods)
        };
        let act_name = action_name(&action);
        let eaten = !matches!(action, KeyAction::PassThrough | KeyAction::PassThroughAndUndo);
        let applied = self.execute_action(context, action);
        if matches!(ev, KeyEvent::Backspace) && was_composing {
            let mut st = self.inner.borrow_mut();
            st.swallow_backspace_repeat = !st.session.is_composing();
        }
        tsf_log!(
            "key",
            "OnKeyDown vk=0x{:02x} action={} eaten={} applied={}",
            vk,
            act_name,
            eaten,
            applied
        );
        self.refresh_lang_bar();
        Ok(BOOL::from(eaten && applied))
    }

    fn on_key_up(
        &self,
        pic: Ref<ITfContext>,
        wparam: windows::Win32::Foundation::WPARAM,
        _lparam: windows::Win32::Foundation::LPARAM,
    ) -> Result<BOOL> {
        self.note_key_up(wparam.0);
        let _ = self.handle_shift_release_event(pic.as_ref(), wparam.0);
        Ok(BOOL(0))
    }

    fn on_preserved_key(&self, pic: Ref<ITfContext>, rguid: *const GUID) -> Result<BOOL> {
        if rguid.is_null() {
            return Ok(BOOL(0));
        }
        let guid = unsafe { *rguid };
        let g = active_guids();
        // Closed through OPENCLOSE (B11): the punctuation hotkeys belong to the application; a
        // Shift tap still opens Pyn again (`apply_shift_toggle_action`).
        let open = keyboard_open(self.inner.borrow().thread_mgr.as_ref());
        if guid != g.preserved_key_shift && !open {
            return Ok(BOOL(0));
        }
        if guid == g.preserved_key_shift {
            if key_down(VK_CONTROL.0)
                || key_down(VK_MENU.0)
                || key_down(VK_LWIN.0)
                || key_down(VK_RWIN.0)
                || key_down(VK_LBUTTON.0)
                || key_down(VK_RBUTTON.0)
            {
                self.inner.borrow_mut().session.note_test_key(
                    KeyEvent::Other,
                    KeyModifiers {
                        ctrl: true,
                        ..Default::default()
                    },
                );
                return Ok(BOOL(0));
            }
            self.cancel_shift_tap_if_clicked();
            let action = self.inner.borrow_mut().session.take_preserved_shift_tap();
            if let Some(act) = action {
                self.apply_shift_toggle_action(pic.as_ref(), act);
                Ok(BOOL(1))
            } else {
                Ok(BOOL(0))
            }
        } else if guid == g.preserved_key_punct {
            self.inner
                .borrow_mut()
                .note_preserved_punct(PunctHotkey::Toggle);
            self.toggle_punctuation_mode(pic.as_ref());
            Ok(BOOL(1))
        } else if guid == g.preserved_key_force_punct {
            {
                let mut st = self.inner.borrow_mut();
                st.note_preserved_punct(PunctHotkey::ForceChinese);
                st.session.note_test_key(
                    KeyEvent::Other,
                    KeyModifiers {
                        ctrl: true,
                        shift: true,
                        ..Default::default()
                    },
                );
            }
            self.toggle_force_chinese_punct_mode(pic.as_ref());
            Ok(BOOL(1))
        } else {
            Ok(BOOL(0))
        }
    }
}

impl ITfThreadMgrEventSink_Impl for TextService_Impl {
    fn OnInitDocumentMgr(&self, _pdim: Ref<ITfDocumentMgr>) -> Result<()> {
        Ok(())
    }

    fn OnUninitDocumentMgr(&self, _pdim: Ref<ITfDocumentMgr>) -> Result<()> {
        Ok(())
    }

    fn OnSetFocus(
        &self,
        pdimfocus: Ref<ITfDocumentMgr>,
        pdimprevfocus: Ref<ITfDocumentMgr>,
    ) -> Result<()> {
        catch_panic("thread OnSetFocus", || Ok(()), || {
            self.on_thread_focus(pdimfocus, pdimprevfocus)
        })
    }

    fn OnPushContext(&self, _pic: Ref<ITfContext>) -> Result<()> {
        Ok(())
    }

    fn OnPopContext(&self, _pic: Ref<ITfContext>) -> Result<()> {
        Ok(())
    }
}

impl TextService_Impl {
    fn on_thread_focus(
        &self,
        pdimfocus: Ref<ITfDocumentMgr>,
        pdimprevfocus: Ref<ITfDocumentMgr>,
    ) -> Result<()> {
        let layout_sink = self.inner.borrow_mut().layout_sink.take();
        unadvise_layout_sink(layout_sink);
        if let Some(prev_dm) = pdimprevfocus.as_ref() {
            if let Ok(prev_ctx) = unsafe { prev_dm.GetTop() } {
                // Keep the Chinese the user already locked in (`中国` of `中国renmin`) instead of
                // deleting it with the rest of the composition; unconverted pinyin is dropped and
                // nothing is learned from this partial input.
                let keep = self.inner.borrow().session.locked_text();
                self.run_end_composition(&prev_ctx, &keep, false);
            }
        }
        let tm_opt = {
            let mut st = self.inner.borrow_mut();
            st.session.on_focus_change();
            st.clear_transient_key_state();
            st.last_test_key = None;
            st.last_preserved_punct = None;
            *st.composition.borrow_mut() = None;
            st.last_caret_rect = None;
            st.private_input = false;
            st.hide_candidate_window();
            let sid = st.session_id;
            let _ = st.send_ipc(&IpcRequest::ResetSession { session_id: sid });
            st.sync_config_from_server(false);
            st.thread_mgr.clone()
        };
        let focus_dm = pdimfocus.as_ref().is_some();
        let prev_dm = pdimprevfocus.as_ref().is_some();
        let top_ctx = pdimfocus
            .as_ref()
            .and_then(|dm| unsafe { dm.GetTop() }.ok());
        let disabled_info = inspect_context_disabled(tm_opt.as_ref(), top_ctx.as_ref());
        if is_enabled() {
            let openclose = tm_opt
                .as_ref()
                .and_then(|t| get_compartment_i32(t, &GUID_COMPARTMENT_KEYBOARD_OPENCLOSE));
            let conv = tm_opt.as_ref().and_then(|t| {
                get_compartment_i32(t, &GUID_COMPARTMENT_KEYBOARD_INPUTMODE_CONVERSION)
            });
            tsf_log!(
                "focus",
                "tm OnSetFocus focus_dm={} prev_dm={} top_ctx={} kbd_dis={} empty={} tm_dis={} openclose={:?} conv={:?}",
                focus_dm,
                prev_dm,
                top_ctx.is_some(),
                disabled_info.ctx_kbd_disabled,
                disabled_info.ctx_empty,
                disabled_info.tm_kbd_disabled,
                openclose,
                conv
            );
        }
        if focus_dm && !disabled_info.any_disabled() {
            self.sync_mode_compartment();
        }
        self.refresh_lang_bar();
        Ok(())
    }

}

impl ITfCompositionSink_Impl for TextService_Impl {
    fn OnCompositionTerminated(
        &self,
        ecwrite: u32,
        _pcomposition: Ref<ITfComposition>,
    ) -> Result<()> {
        let Ok(mut st) = self.inner.try_borrow_mut() else {
            return Ok(());
        };
        if let Ok(mut comp) = st.composition.try_borrow_mut() {
            *comp = None;
        }
        st.session.reset_composing();
        st.hide_candidate_window();
        drop(st);
        tsf_log!("comp", "OnCompositionTerminated ecwrite={ecwrite}");
        Ok(())
    }
}

impl ITfTextLayoutSink_Impl for TextService_Impl {
    fn OnLayoutChange(
        &self,
        pic: Ref<ITfContext>,
        lcode: TfLayoutCode,
        _pview: Ref<ITfContextView>,
    ) -> Result<()> {
        if lcode == TF_LC_DESTROY {
            return Ok(());
        }
        let Some(context) = pic.as_ref() else {
            return Ok(());
        };
        let (tid, comp) = match self.inner.try_borrow() {
            Ok(st) if st.session.is_composing() => {
                let comp = st.composition.try_borrow().ok().and_then(|c| c.clone());
                (st.tid, comp)
            }
            _ => return Ok(()),
        };
        let Some(comp) = comp else {
            return Ok(());
        };
        let weak = Rc::downgrade(&self.inner);
        let on_rect: Box<dyn Fn(RECT)> = Box::new(move |rc: RECT| {
            let Some(inner) = weak.upgrade() else {
                return;
            };
            let Ok(mut st) = inner.try_borrow_mut() else {
                return;
            };
            if !st.session.is_composing() || st.last_caret_rect == Some(rc) {
                return;
            }
            st.last_caret_rect = Some(rc);
            st.render_candidates();
        });
        let sess: ITfEditSession = RefreshCaretSession::new(context.clone(), comp, on_rect).into();
        let _ = unsafe { context.RequestEditSession(tid, &sess, TF_ES_ASYNCDONTCARE | TF_ES_READ) };
        Ok(())
    }
}

impl ITfDisplayAttributeProvider_Impl for TextService_Impl {
    fn EnumDisplayAttributeInfo(&self) -> Result<IEnumTfDisplayAttributeInfo> {
        Ok(EnumDisplayAttributeInfo::new().into())
    }

    fn GetDisplayAttributeInfo(&self, guid: *const GUID) -> Result<ITfDisplayAttributeInfo> {
        if guid.is_null() {
            return Err(Error::from(E_POINTER));
        }
        if unsafe { *guid } == active_guids().display_attr_input {
            Ok(InputDisplayAttributeInfo.into())
        } else {
            Err(Error::from(E_INVALIDARG))
        }
    }
}

impl ITfCompartmentEventSink_Impl for TextService_Impl {
    fn OnChange(&self, rguid: *const GUID) -> Result<()> {
        catch_panic("OnChange", || Ok(()), || self.on_compartment_change(rguid))
    }
}

impl TextService_Impl {
    fn on_compartment_change(&self, rguid: *const GUID) -> Result<()> {
        if rguid.is_null() {
            return Ok(());
        }
        let guid = unsafe { *rguid };
        let Ok((writing_openclose, syncing, tm_opt)) = self.inner.try_borrow().map(|st| {
            (
                st.writing_openclose,
                st.syncing_compartment,
                st.thread_mgr.clone(),
            )
        }) else {
            return Ok(());
        };
        if guid == GUID_COMPARTMENT_KEYBOARD_OPENCLOSE {
            // Opened or closed by the application, the system hotkey, ... (ours are ignored).
            if !writing_openclose {
                self.on_open_close_changed();
            }
            return Ok(());
        }
        if syncing {
            return Ok(());
        }
        if guid == GUID_COMPARTMENT_KEYBOARD_INPUTMODE_CONVERSION {
            if let Some(tm) = tm_opt {
                let disabled_info = inspect_focused_context_disabled(&tm);
                let val_opt =
                    get_compartment_i32(&tm, &GUID_COMPARTMENT_KEYBOARD_INPUTMODE_CONVERSION);
                if disabled_info.any_disabled() {
                    tsf_log!(
                        "compartment",
                        "OnChange CONVERSION focused_disabled=true kbd_dis={} empty={} tm_dis={} val={:?}",
                        disabled_info.ctx_kbd_disabled,
                        disabled_info.ctx_empty,
                        disabled_info.tm_kbd_disabled,
                        val_opt
                    );
                    return Ok(());
                }
                if let Some(val) = val_opt {
                    let Ok(mut st) = self.inner.try_borrow_mut() else {
                        return Ok(());
                    };
                    let (old_mode, final_mode, final_punct, final_force_punct) =
                        apply_external_conversion_mode(&mut st.session, val);
                    drop(st);
                    self.refresh_lang_bar();
                    tsf_log!(
                        "compartment",
                        "OnChange CONVERSION focused_disabled=false val=0x{:x} mode={:?}->{:?} punct={} force_punct={}",
                        val as u32,
                        old_mode,
                        final_mode,
                        final_punct,
                        final_force_punct
                    );
                } else {
                    tsf_log!(
                        "compartment",
                        "OnChange CONVERSION focused_disabled=false val=None"
                    );
                }
            }
        }
        Ok(())
    }
}

fn apply_external_conversion_mode(
    session: &mut SessionController,
    val: i32,
) -> (InputMode, InputMode, bool, bool) {
    let old_mode = session.mode();
    let new_mode = if (val & (TF_CONVERSIONMODE_NATIVE as i32)) != 0 {
        InputMode::Chinese
    } else {
        InputMode::English
    };
    session.set_mode(new_mode);
    (
        old_mode,
        session.mode(),
        session.chinese_punct(),
        session.force_chinese_punct(),
    )
}

fn sync_mode_compartment_for(inner: &Rc<RefCell<TextServiceState>>) {
    let (tm_opt, tid, mode, chinese_punct) = {
        let mut st = inner.borrow_mut();
        if st.syncing_compartment {
            return;
        }
        st.syncing_compartment = true;
        (
            st.thread_mgr.clone(),
            st.tid,
            st.session.mode(),
            st.session.chinese_punct(),
        )
    };
    // OPENCLOSE is not touched here: it is opened on activation (and from the tray) and
    // otherwise belongs to the application and the user (B11).
    if let Some(tm) = tm_opt {
        let conv_val = match (mode, chinese_punct) {
            (InputMode::Chinese, true) => {
                (TF_CONVERSIONMODE_NATIVE | TF_CONVERSIONMODE_SYMBOL) as i32
            }
            (InputMode::Chinese, false) => TF_CONVERSIONMODE_NATIVE as i32,
            (InputMode::English, _) => 0,
        };
        set_compartment_i32(
            &tm,
            tid,
            &GUID_COMPARTMENT_KEYBOARD_INPUTMODE_CONVERSION,
            conv_val,
        );
    }
    inner.borrow_mut().syncing_compartment = false;
    refresh_lang_bar_for(inner);
}

/// Opens the keyboard (`GUID_COMPARTMENT_KEYBOARD_OPENCLOSE` = 1). It has a flag of its own, so a
/// change of OPENCLOSE by someone else is never taken for ours (and the other way round).
fn set_keyboard_open(inner: &Rc<RefCell<TextServiceState>>) {
    let (tm_opt, tid) = {
        let Ok(mut st) = inner.try_borrow_mut() else {
            return;
        };
        if st.writing_openclose {
            return;
        }
        st.writing_openclose = true;
        (st.thread_mgr.clone(), st.tid)
    };
    if let Some(tm) = tm_opt {
        set_compartment_i32(&tm, tid, &GUID_COMPARTMENT_KEYBOARD_OPENCLOSE, 1);
    }
    inner.borrow_mut().writing_openclose = false;
}

/// Pushes mode, punctuation, open state, service state and learning pause to the tray button
/// when any of them changed.
fn refresh_lang_bar_for(inner: &Rc<RefCell<TextServiceState>>) {
    let (btn, state) = {
        let Ok(mut st) = inner.try_borrow_mut() else {
            return;
        };
        let _ = st.link.take_status_changed();
        let open = keyboard_open(st.thread_mgr.as_ref());
        let state = st.lang_bar_state(open);
        if st.last_lang_bar == Some(state) {
            return;
        }
        st.last_lang_bar = Some(state);
        (st.lang_bar_btn.clone(), state)
    };
    if let Some(btn) = btn {
        btn.set_state(state);
    }
}

fn toggle_mode_from_lang_bar(inner: &Rc<RefCell<TextServiceState>>) {
    let Ok(tm) = inner.try_borrow().map(|st| st.thread_mgr.clone()) else {
        return;
    };
    let closed = !keyboard_open(tm.as_ref());
    {
        let Ok(mut st) = inner.try_borrow_mut() else {
            return;
        };
        let next_mode = if closed {
            // Closed (system IME hotkey, the application): a click turns Pyn back on, in Chinese.
            InputMode::Chinese
        } else {
            match st.session.mode() {
                InputMode::Chinese => InputMode::English,
                InputMode::English => InputMode::Chinese,
            }
        };
        st.session.reset_composing();
        st.session.set_mode(next_mode);
        st.last_test_key = None;
        *st.composition.borrow_mut() = None;
        st.hide_candidate_window();
        let sid = st.session_id;
        let _ = st.send_ipc(&IpcRequest::ResetSession { session_id: sid });
    }
    if closed {
        set_keyboard_open(inner);
    }
    sync_mode_compartment_for(inner);
}

/// The keyboard is not closed through `GUID_COMPARTMENT_KEYBOARD_OPENCLOSE` (unset counts as
/// open).
fn keyboard_open(tm: Option<&ITfThreadMgr>) -> bool {
    tm.and_then(|t| get_compartment_i32(t, &GUID_COMPARTMENT_KEYBOARD_OPENCLOSE)) != Some(0)
}

/// Advises `sink` on the thread manager's compartment `guid`; `None` when the compartment or
/// its source is unavailable.
fn advise_compartment_sink(
    tm: &ITfThreadMgr,
    guid: &GUID,
    sink: &ITfCompartmentEventSink,
) -> Option<Result<u32>> {
    let cm = tm.cast::<ITfCompartmentMgr>().ok()?;
    let comp = unsafe { cm.GetCompartment(guid) }.ok()?;
    let src = comp.cast::<ITfSource>().ok()?;
    Some(unsafe { src.AdviseSink(&ITfCompartmentEventSink::IID, sink) })
}

fn unadvise_compartment_sink(tm: &ITfThreadMgr, guid: &GUID, cookie: u32) {
    if cookie == TF_INVALID_COOKIE {
        return;
    }
    if let Ok(cm) = tm.cast::<ITfCompartmentMgr>() {
        if let Ok(comp) = unsafe { cm.GetCompartment(guid) } {
            if let Ok(src) = comp.cast::<ITfSource>() {
                unsafe {
                    let _ = src.UnadviseSink(cookie);
                }
            }
        }
    }
}

/// Ctrl+Del (no other modifier): forget the highlighted candidate.
fn is_forget_key(vk: u16, mods: KeyModifiers) -> bool {
    vk == VK_DELETE.0 && mods.ctrl && !mods.alt && !mods.shift && !mods.win
}

/// Bits that flip on every press of the left, right and middle mouse buttons in this thread
/// (the low "toggle" bit of `GetKeyState`): a different mark means a click happened in between.
fn mouse_press_mark() -> u8 {
    [VK_LBUTTON, VK_RBUTTON, VK_MBUTTON]
        .iter()
        .enumerate()
        .fold(0u8, |mark, (i, vk)| {
            mark | (((unsafe { GetKeyState(vk.0 as i32) } & 1) as u8) << i)
        })
}

/// Which Shift key went down: the scan code in `lparam` (0x2A left, 0x36 right), else the
/// side-specific key states.
fn shift_side(wparam: usize, lparam: isize) -> Option<ShiftSide> {
    let vk = (wparam & 0xFF) as u16;
    if vk == VK_LSHIFT.0 {
        return Some(ShiftSide::Left);
    }
    if vk == VK_RSHIFT.0 {
        return Some(ShiftSide::Right);
    }
    match ((lparam as usize) >> 16) & 0xFF {
        0x2A => Some(ShiftSide::Left),
        0x36 => Some(ShiftSide::Right),
        _ => match (key_down(VK_LSHIFT.0), key_down(VK_RSHIFT.0)) {
            (true, false) => Some(ShiftSide::Left),
            (false, true) => Some(ShiftSide::Right),
            _ => None,
        },
    }
}

/// The committed text still ends right before the caret. `before` holds up to
/// `CONTEXT_READ_UNITS` UTF-16 units; a longer commit must fill that whole window.
fn commit_precedes_caret(before: &str, committed: &str) -> bool {
    if committed.is_empty() {
        return false;
    }
    before.ends_with(committed)
        || (before.encode_utf16().count() >= CONTEXT_READ_UNITS && committed.ends_with(before))
}

fn set_compartment_i32(tm: &ITfThreadMgr, tid: u32, guid: &GUID, val: i32) {
    let Ok(cm) = tm.cast::<ITfCompartmentMgr>() else {
        return;
    };
    let Ok(comp) = (unsafe { cm.GetCompartment(guid) }) else {
        return;
    };
    let mut var = VARIANT {
        Anonymous: VARIANT_0 {
            Anonymous: std::mem::ManuallyDrop::new(VARIANT_0_0 {
                vt: VT_I4,
                wReserved1: 0,
                wReserved2: 0,
                wReserved3: 0,
                Anonymous: VARIANT_0_0_0 { lVal: val },
            }),
        },
    };
    unsafe {
        let _ = comp.SetValue(tid, &var);
        let _ = VariantClear(&mut var);
    }
}

fn get_compartment_i32_from<T: Interface>(obj: &T, guid: &GUID) -> Option<i32> {
    let cm = obj.cast::<ITfCompartmentMgr>().ok()?;
    let comp = unsafe { cm.GetCompartment(guid) }.ok()?;
    let mut var = unsafe { comp.GetValue() }.ok()?;
    let res = unsafe {
        if var.Anonymous.Anonymous.vt == VT_I4 {
            Some(var.Anonymous.Anonymous.Anonymous.lVal)
        } else {
            None
        }
    };
    unsafe {
        let _ = VariantClear(&mut var);
    }
    res
}

fn get_compartment_i32(tm: &ITfThreadMgr, guid: &GUID) -> Option<i32> {
    get_compartment_i32_from(tm, guid)
}

#[derive(Debug, Clone, Copy, Default)]
struct ContextDisabledInfo {
    ctx_kbd_disabled: i32,
    ctx_empty: i32,
    tm_kbd_disabled: i32,
}

impl ContextDisabledInfo {
    fn any_disabled(&self) -> bool {
        self.ctx_kbd_disabled != 0 || self.ctx_empty != 0 || self.tm_kbd_disabled != 0
    }
}

fn inspect_context_disabled(
    tm: Option<&ITfThreadMgr>,
    context: Option<&ITfContext>,
) -> ContextDisabledInfo {
    let mut info = ContextDisabledInfo::default();
    if let Some(ctx) = context {
        info.ctx_kbd_disabled =
            get_compartment_i32_from(ctx, &GUID_COMPARTMENT_KEYBOARD_DISABLED).unwrap_or(0);
        info.ctx_empty = get_compartment_i32_from(ctx, &GUID_COMPARTMENT_EMPTYCONTEXT).unwrap_or(0);
    }
    if let Some(t) = tm {
        info.tm_kbd_disabled =
            get_compartment_i32_from(t, &GUID_COMPARTMENT_KEYBOARD_DISABLED).unwrap_or(0);
    }
    info
}

fn inspect_focused_context_disabled(tm: &ITfThreadMgr) -> ContextDisabledInfo {
    let dm = unsafe { tm.GetFocus() }.ok();
    let top = dm.and_then(|d| unsafe { d.GetTop() }.ok());
    inspect_context_disabled(Some(tm), top.as_ref())
}

#[cfg(test)]
#[allow(dead_code)]
fn is_context_disabled(tm: Option<&ITfThreadMgr>, context: Option<&ITfContext>) -> bool {
    inspect_context_disabled(tm, context).any_disabled()
}

fn key_down(vk: u16) -> bool {
    unsafe { GetKeyState(vk as i32) < 0 }
}

fn caps_toggled() -> bool {
    unsafe { (GetKeyState(VK_CAPITAL.0 as i32) & 1) != 0 }
}

fn map_win_key(wparam: usize, is_up: bool) -> (KeyEvent, KeyModifiers) {
    let vk = (wparam & 0xFF) as u16;
    let mods = KeyModifiers {
        ctrl: key_down(VK_CONTROL.0)
            || (!is_up && (vk == VK_CONTROL.0 || vk == VK_LCONTROL.0 || vk == VK_RCONTROL.0)),
        alt: key_down(VK_MENU.0)
            || (!is_up && (vk == VK_MENU.0 || vk == VK_LMENU.0 || vk == VK_RMENU.0)),
        shift: key_down(VK_SHIFT.0)
            || key_down(VK_LSHIFT.0)
            || key_down(VK_RSHIFT.0)
            || (!is_up && (vk == VK_SHIFT.0 || vk == VK_LSHIFT.0 || vk == VK_RSHIFT.0)),
        win: key_down(VK_LWIN.0)
            || key_down(VK_RWIN.0)
            || (!is_up && (vk == VK_LWIN.0 || vk == VK_RWIN.0)),
    };
    let ev = if vk == VK_SHIFT.0 || vk == VK_LSHIFT.0 || vk == VK_RSHIFT.0 {
        if is_up {
            KeyEvent::ShiftUp
        } else {
            KeyEvent::ShiftDown
        }
    } else if vk == VK_BACK.0 {
        KeyEvent::Backspace
    } else if vk == VK_SPACE.0 {
        KeyEvent::Space
    } else if vk == VK_RETURN.0 {
        KeyEvent::Enter
    } else if vk == VK_ESCAPE.0 {
        KeyEvent::Escape
    } else if vk == VK_LEFT.0 {
        KeyEvent::Left
    } else if vk == VK_RIGHT.0 {
        KeyEvent::Right
    } else if vk == VK_UP.0 {
        KeyEvent::Up
    } else if vk == VK_DOWN.0 {
        KeyEvent::Down
    } else if vk == VK_PRIOR.0 {
        KeyEvent::PageUp
    } else if vk == VK_NEXT.0 {
        KeyEvent::PageDown
    } else if vk == VK_TAB.0 {
        KeyEvent::Tab
    } else if (b'A' as u16..=b'Z' as u16).contains(&vk) {
        if !caps_toggled() {
            if !mods.shift {
                KeyEvent::Char((vk as u8 + 32) as char)
            } else if !mods.ctrl && !mods.alt && !mods.win {
                KeyEvent::UpperChar(vk as u8 as char)
            } else {
                KeyEvent::Other
            }
        } else if !mods.ctrl && !mods.alt && !mods.win {
            KeyEvent::RawChar(if mods.shift {
                (vk as u8 + 32) as char
            } else {
                vk as u8 as char
            })
        } else {
            KeyEvent::Other
        }
    } else if (b'0' as u16..=b'9' as u16).contains(&vk) {
        if !mods.shift {
            KeyEvent::Digit((vk as u8) - b'0')
        } else {
            match vk as u8 {
                b'1' => KeyEvent::Char('!'),
                b'2' => KeyEvent::RawChar('@'),
                b'3' => KeyEvent::RawChar('#'),
                b'4' => KeyEvent::RawChar('$'),
                b'5' => KeyEvent::RawChar('%'),
                b'6' => KeyEvent::Char('^'),
                b'7' => KeyEvent::RawChar('&'),
                b'8' => KeyEvent::RawChar('*'),
                b'9' => KeyEvent::Char('('),
                b'0' => KeyEvent::Char(')'),
                _ => KeyEvent::Other,
            }
        }
    } else if vk == VK_OEM_COMMA.0 {
        KeyEvent::Char(if mods.shift { '<' } else { ',' })
    } else if vk == VK_OEM_PERIOD.0 {
        KeyEvent::Char(if mods.shift { '>' } else { '.' })
    } else if vk == VK_OEM_2.0 {
        KeyEvent::Char(if mods.shift { '?' } else { '/' })
    } else if vk == VK_OEM_1.0 {
        KeyEvent::Char(if mods.shift { ':' } else { ';' })
    } else if vk == VK_OEM_7.0 {
        KeyEvent::Char(if mods.shift { '"' } else { '\'' })
    } else if vk == VK_OEM_MINUS.0 {
        KeyEvent::Char(if mods.shift { '_' } else { '-' })
    } else if vk == VK_OEM_PLUS.0 {
        if mods.shift {
            KeyEvent::RawChar('+')
        } else {
            KeyEvent::Char('=')
        }
    } else if vk == VK_OEM_5.0 {
        if !mods.shift {
            KeyEvent::Char('\\')
        } else {
            KeyEvent::RawChar('|')
        }
    } else if vk == VK_OEM_3.0 {
        KeyEvent::RawChar(if mods.shift { '~' } else { '`' })
    } else if vk == VK_OEM_4.0 {
        KeyEvent::RawChar(if mods.shift { '{' } else { '[' })
    } else if vk == VK_OEM_6.0 {
        KeyEvent::RawChar(if mods.shift { '}' } else { ']' })
    } else if (VK_NUMPAD0.0..=VK_NUMPAD9.0).contains(&vk) {
        KeyEvent::RawChar((b'0' + (vk - VK_NUMPAD0.0) as u8) as char)
    } else if vk == VK_MULTIPLY.0 {
        KeyEvent::RawChar('*')
    } else if vk == VK_ADD.0 {
        KeyEvent::RawChar('+')
    } else if vk == VK_SUBTRACT.0 {
        KeyEvent::RawChar('-')
    } else if vk == VK_DECIMAL.0 {
        KeyEvent::RawChar('.')
    } else if vk == VK_DIVIDE.0 {
        KeyEvent::RawChar('/')
    } else {
        KeyEvent::Other
    };
    (ev, mods)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::globals::dll_ref_count;
    use windows::Win32::UI::TextServices::{ITfKeyEventSink, ITfTextInputProcessorEx};

    #[test]
    fn preserved_keys_toggle_and_dedup_callbacks() {
        let tip: ITfTextInputProcessorEx = TextService::new().into();
        let imp: &TextService = unsafe { windows_core::AsImpl::as_impl(&tip) };
        let key_sink: ITfKeyEventSink = tip.cast().expect("cast ITfKeyEventSink");

        let wp_shift = windows::Win32::Foundation::WPARAM(VK_SHIFT.0 as usize);
        let lp0 = windows::Win32::Foundation::LPARAM(0);

        let g = active_guids();
        unsafe {
            // 1. OnPreservedKey(VK_SHIFT) toggles Chinese -> English even without prior ShiftDown.
            assert_eq!(imp.inner.borrow().session.mode(), InputMode::Chinese);
            assert!(key_sink.OnPreservedKey(None, &g.preserved_key_shift).unwrap().as_bool());
            assert_eq!(imp.inner.borrow().session.mode(), InputMode::English);

            // Immediate duplicate OnTestKeyUp / OnKeyUp must NOT double-toggle.
            let _ = key_sink.OnTestKeyUp(None, wp_shift, lp0);
            let _ = key_sink.OnKeyUp(None, wp_shift, lp0);
            assert_eq!(imp.inner.borrow().session.mode(), InputMode::English);

            // Second OnPreservedKey toggles English -> Chinese.
            assert!(key_sink.OnPreservedKey(None, &g.preserved_key_shift).unwrap().as_bool());
            assert_eq!(imp.inner.borrow().session.mode(), InputMode::Chinese);

            // 2. Shift combo (ShiftDown + Shift+'N') rejects preserved Shift release.
            let _ = key_sink.OnTestKeyDown(None, wp_shift, lp0);
            imp.inner.borrow_mut().session.note_test_key_with_repeat(
                KeyEvent::UpperChar('N'),
                KeyModifiers {
                    shift: true,
                    ..Default::default()
                },
                false,
            );
            assert!(!key_sink.OnPreservedKey(None, &g.preserved_key_shift).unwrap().as_bool());
            assert_eq!(imp.inner.borrow().session.mode(), InputMode::Chinese);

            // 3. OnPreservedKey(Ctrl+.) toggles Chinese <-> English punctuation cleanly.
            assert!(imp.inner.borrow().session.chinese_punct());
            assert!(key_sink.OnPreservedKey(None, &g.preserved_key_punct).unwrap().as_bool());
            assert!(!imp.inner.borrow().session.chinese_punct());
            assert!(key_sink.OnPreservedKey(None, &g.preserved_key_punct).unwrap().as_bool());
            assert!(imp.inner.borrow().session.chinese_punct());

            // 3b. OnPreservedKey(Ctrl+Shift+.) toggles forced Chinese punctuation (even from English punct)
            // and marks Shift combo used so releasing Shift afterward does NOT toggle English mode.
            assert!(key_sink.OnPreservedKey(None, &g.preserved_key_punct).unwrap().as_bool());
            assert!(!imp.inner.borrow().session.chinese_punct());
            assert!(key_sink.OnPreservedKey(None, &g.preserved_key_force_punct).unwrap().as_bool());
            assert!(imp.inner.borrow().session.chinese_punct());
            assert!(imp.inner.borrow().session.force_chinese_punct());
            assert!(!key_sink.OnPreservedKey(None, &g.preserved_key_shift).unwrap().as_bool());
            assert_eq!(imp.inner.borrow().session.mode(), InputMode::Chinese);

            // Second OnPreservedKey(Ctrl+Shift+.) turns off force lock while keeping regular Chinese punct.
            assert!(key_sink.OnPreservedKey(None, &g.preserved_key_force_punct).unwrap().as_bool());
            assert!(imp.inner.borrow().session.chinese_punct());
            assert!(!imp.inner.borrow().session.force_chinese_punct());

            // 3c. Deduplication prevents OnKeyDown from double-toggling right after OnPreservedKey,
            // and external compartment updates without TF_CONVERSIONMODE_SYMBOL never clobber chinese_punct.
            {
                let mut st = imp.inner.borrow_mut();
                st.note_preserved_punct(PunctHotkey::Toggle);
                assert!(st.consume_recent_preserved_punct(PunctHotkey::Toggle));
                assert!(!st.consume_recent_preserved_punct(PunctHotkey::Toggle));

                st.session.set_force_chinese_punct(true);
                let (_old, new_mode, punct, forced) = apply_external_conversion_mode(
                    &mut st.session,
                    TF_CONVERSIONMODE_NATIVE as i32,
                );
                assert_eq!(new_mode, InputMode::Chinese);
                assert!(punct);
                assert!(forced);

                let (_old, en_mode, punct_after_en, forced_after_en) =
                    apply_external_conversion_mode(&mut st.session, 0);
                assert_eq!(en_mode, InputMode::English);
                assert!(punct_after_en);
                assert!(forced_after_en);
                st.session.set_mode(InputMode::Chinese);
                st.session.set_force_chinese_punct(false);
            }

            // 4. Fallback: OnTestKeyDown(VK_SHIFT) -> OnKeyUp(VK_SHIFT) without OnPreservedKey/OnTestKeyUp.
            let _ = key_sink.OnTestKeyDown(None, wp_shift, lp0);
            let _ = key_sink.OnKeyUp(None, wp_shift, lp0);
            assert_eq!(imp.inner.borrow().session.mode(), InputMode::English);
            // Repeat OnKeyUp must not double-toggle.
            let _ = key_sink.OnKeyUp(None, wp_shift, lp0);
            assert_eq!(imp.inner.borrow().session.mode(), InputMode::English);

            // 5. Composing in Chinese mode + OnPreservedKey(VK_SHIFT) clears composing & switches to English.
            assert!(key_sink.OnPreservedKey(None, &g.preserved_key_shift).unwrap().as_bool());
            assert_eq!(imp.inner.borrow().session.mode(), InputMode::Chinese);
            {
                let mut st = imp.inner.borrow_mut();
                for ch in ['h', 'e', 'l', 'l', 'o'] {
                    st.session.handle_key(KeyEvent::Char(ch), KeyModifiers::default());
                }
                assert!(st.session.is_composing());
                assert_eq!(st.session.keys(), "hello");
            }
            assert!(key_sink.OnPreservedKey(None, &g.preserved_key_shift).unwrap().as_bool());
            assert_eq!(imp.inner.borrow().session.mode(), InputMode::English);
            assert!(!imp.inner.borrow().session.is_composing());
            assert_eq!(imp.inner.borrow().session.keys(), "");
        }
        drop(key_sink);
        drop(tip);
        // Release the process-global DLL ref check cleanly only up to live objects.
        let _ = dll_ref_count();
    }

    #[test]
    fn backspace_repeat_is_swallowed_only_after_emptying() {
        let tip: ITfTextInputProcessorEx = TextService::new().into();
        let imp: &TextService = unsafe { windows_core::AsImpl::as_impl(&tip) };
        let key_sink: ITfKeyEventSink = tip.cast().expect("cast ITfKeyEventSink");
        let wp_back = windows::Win32::Foundation::WPARAM(VK_BACK.0 as usize);
        let repeat = windows::Win32::Foundation::LPARAM(0x4000_0001);
        let first = windows::Win32::Foundation::LPARAM(1);
        unsafe {
            // Nothing composed and nothing to swallow: Backspace goes to the application.
            assert!(!key_sink.OnTestKeyDown(None, wp_back, repeat).unwrap().as_bool());
            imp.inner.borrow_mut().swallow_backspace_repeat = true;
            assert!(key_sink.OnTestKeyDown(None, wp_back, repeat).unwrap().as_bool());
            assert!(key_sink.OnTestKeyDown(None, wp_back, repeat).unwrap().as_bool());
            // Releasing the key ends it ...
            let _ = key_sink.OnTestKeyUp(None, wp_back, first);
            assert!(!imp.inner.borrow().swallow_backspace_repeat);
            assert!(!key_sink.OnTestKeyDown(None, wp_back, repeat).unwrap().as_bool());
            // ... and so does a new press.
            imp.inner.borrow_mut().swallow_backspace_repeat = true;
            assert!(!key_sink.OnTestKeyDown(None, wp_back, first).unwrap().as_bool());
            assert!(!imp.inner.borrow().swallow_backspace_repeat);
        }
    }

    #[test]
    fn undo_guard_shift_side_and_forget_key_helpers() {
        assert!(commit_precedes_caret("我们说你好", "你好"));
        assert!(!commit_precedes_caret("你好！", "你好"));
        assert!(!commit_precedes_caret("好", "你好"));
        assert!(!commit_precedes_caret("你好", ""));
        // A commit longer than the 32 units read before the caret.
        let long = "一二三四五六七八九十".repeat(4);
        let window: String = long.chars().skip(8).collect();
        assert_eq!(window.encode_utf16().count(), CONTEXT_READ_UNITS);
        assert!(commit_precedes_caret(&window, &long));

        assert_eq!(shift_side(VK_SHIFT.0 as usize, 0x002A_0001), Some(ShiftSide::Left));
        assert_eq!(shift_side(VK_SHIFT.0 as usize, 0x0036_0001), Some(ShiftSide::Right));
        assert_eq!(shift_side(VK_RSHIFT.0 as usize, 0), Some(ShiftSide::Right));

        let ctrl = KeyModifiers {
            ctrl: true,
            ..Default::default()
        };
        assert!(is_forget_key(VK_DELETE.0, ctrl));
        assert!(!is_forget_key(
            VK_DELETE.0,
            KeyModifiers {
                shift: true,
                ..ctrl
            }
        ));
        assert!(!is_forget_key(VK_BACK.0, ctrl));
        assert!(!is_forget_key(VK_DELETE.0, KeyModifiers::default()));
        // Without a click in between the mark stays the same.
        assert_eq!(mouse_press_mark(), mouse_press_mark());
        // Without a thread manager (not activated) the keyboard counts as open.
        assert!(keyboard_open(None));
    }
}
