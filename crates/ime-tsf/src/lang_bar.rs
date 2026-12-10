//! Windows 10/11 TSF system tray IME mode indicator (`GUID_LBI_INPUTMODE`).
//!
//! Registers an `ITfLangBarItemButton` with `GUID_LBI_INPUTMODE` so the Windows taskbar
//! displays a crisp DPI-aware `中` / `英` mode icon beside the Pyn language icon. A left click
//! toggles Chinese/English; a right click opens a menu (settings, punctuation, learning pause,
//! service restart). The tooltip also tells the service state and the learning pause.

use std::cell::RefCell;
use std::ptr::null_mut;

use ime_ipc::pipe::to_wide_null;
use ime_ipc::session::InputMode;
use windows::Win32::Foundation::{COLORREF, E_INVALIDARG, E_POINTER, HWND, POINT, RECT};
use windows::Win32::Graphics::Gdi::{
    CreateBitmap, CreateCompatibleDC, CreateDIBSection, CreateFontW, DeleteDC, DeleteObject,
    DrawTextW, GdiFlush, SelectObject, SetBkMode, SetTextColor, ANTIALIASED_QUALITY, BITMAPINFO,
    BITMAPINFOHEADER, BI_RGB, CLIP_DEFAULT_PRECIS, DEFAULT_CHARSET, DEFAULT_PITCH, DIB_RGB_COLORS,
    DT_CENTER, DT_NOPREFIX, DT_SINGLELINE, DT_VCENTER, FF_SWISS, FW_MEDIUM, HBITMAP, HFONT,
    OUT_DEFAULT_PRECIS, TRANSPARENT,
};
use windows::Win32::System::Ole::{CONNECT_E_CANNOTCONNECT, CONNECT_E_NOCONNECTION};
use windows::Win32::System::Registry::{RegGetValueW, HKEY_CURRENT_USER, RRF_RT_REG_DWORD};
use windows::Win32::UI::HiDpi::{GetDpiForSystem, GetSystemMetricsForDpi};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Input::KeyboardAndMouse::{GetActiveWindow, GetFocus};
use windows::Win32::UI::TextServices::{
    ITfLangBarItemButton, ITfLangBarItemButton_Impl, ITfLangBarItemSink, ITfLangBarItem_Impl,
    ITfMenu, ITfSource, ITfSource_Impl, TfLBIClick, GUID_LBI_INPUTMODE, TF_LANGBARITEMINFO,
    TF_LBI_CLK_LEFT, TF_LBI_CLK_RIGHT, TF_LBI_ICON, TF_LBI_STATUS, TF_LBI_STYLE_BTN_BUTTON,
    TF_LBI_STYLE_SHOWNINTRAY, TF_LBI_TEXT, TF_LBI_TOOLTIP,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreateIconIndirect, CreatePopupMenu, DestroyMenu, GetForegroundWindow,
    GetWindowThreadProcessId, TrackPopupMenuEx, HICON, ICONINFO, MF_CHECKED, MF_GRAYED,
    MF_SEPARATOR, MF_STRING, SM_CXSMICON, TPM_BOTTOMALIGN, TPM_NONOTIFY, TPM_RETURNCMD,
    TPM_RIGHTBUTTON,
};
use windows_core::{
    implement, BOOL, BSTR, Error, GUID, IUnknown, Interface, PCWSTR, Ref, Result,
};

use crate::debug_log::catch_panic;
use crate::globals::{dll_add_ref, dll_release};

const UPDATE_ALL_FLAGS: u32 = TF_LBI_ICON | TF_LBI_STATUS | TF_LBI_TOOLTIP | TF_LBI_TEXT;

/// What the tray button shows: mode, punctuation, whether Pyn is open, the service state and
/// the learning pause (tooltip and right-click menu).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LangBarState {
    pub mode: InputMode,
    pub chinese_punct: bool,
    pub force_chinese_punct: bool,
    /// `GUID_COMPARTMENT_KEYBOARD_OPENCLOSE`: closed = keys pass through as English.
    pub open: bool,
    /// Service state for the tooltip ("服务已连接", ...).
    pub service: &'static str,
    /// The service answers: menu entries that need it are enabled.
    pub online: bool,
    pub learning_paused: bool,
    /// This program may restart the service.
    pub can_restart: bool,
    /// This program may start the settings program (not a sandboxed app).
    pub can_open_settings: bool,
    /// While closed, a Shift tap opens Pyn again (the Shift toggle is on).
    pub shift_opens: bool,
}

impl Default for LangBarState {
    fn default() -> Self {
        Self {
            mode: InputMode::Chinese,
            chinese_punct: true,
            force_chinese_punct: false,
            open: true,
            service: "",
            online: false,
            learning_paused: false,
            can_restart: false,
            can_open_settings: false,
            shift_opens: true,
        }
    }
}

/// Right-click menu commands, carried out by the text service.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LangBarCommand {
    /// The menu is about to open: refresh the state it shows.
    MenuOpening,
    OpenSettings,
    TogglePunct,
    ToggleLearningPause,
    RestartServer,
}

const MENU_SETTINGS: usize = 1;
const MENU_PUNCT: usize = 2;
const MENU_LEARNING: usize = 3;
const MENU_RESTART: usize = 4;

/// One line of the right-click menu; `id == 0` is a separator.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct MenuEntry {
    id: usize,
    label: &'static str,
    checked: bool,
    enabled: bool,
}

const SEPARATOR: MenuEntry = MenuEntry {
    id: 0,
    label: "",
    checked: false,
    enabled: true,
};

fn menu_entries(s: &LangBarState) -> [MenuEntry; 6] {
    [
        MenuEntry {
            id: MENU_SETTINGS,
            label: "打开设置",
            checked: false,
            enabled: s.can_open_settings,
        },
        SEPARATOR,
        MenuEntry {
            id: MENU_PUNCT,
            label: "中文标点（Ctrl+.）",
            checked: s.chinese_punct,
            enabled: s.open,
        },
        MenuEntry {
            id: MENU_LEARNING,
            label: "暂停学习",
            checked: s.learning_paused,
            enabled: s.online,
        },
        SEPARATOR,
        MenuEntry {
            id: MENU_RESTART,
            label: if s.can_restart {
                "重启服务"
            } else {
                "重启服务（请在设置程序里操作）"
            },
            checked: false,
            enabled: s.can_restart,
        },
    ]
}

fn command_for(id: usize) -> Option<LangBarCommand> {
    match id {
        MENU_SETTINGS => Some(LangBarCommand::OpenSettings),
        MENU_PUNCT => Some(LangBarCommand::TogglePunct),
        MENU_LEARNING => Some(LangBarCommand::ToggleLearningPause),
        MENU_RESTART => Some(LangBarCommand::RestartServer),
        _ => None,
    }
}

/// Mode the icon and label show: a closed keyboard types English.
fn shown_mode(s: &LangBarState) -> InputMode {
    if s.open {
        s.mode
    } else {
        InputMode::English
    }
}

fn tooltip_for(s: &LangBarState) -> String {
    let mode = if !s.open {
        if s.shift_opens {
            "已关闭（直通英文）· 单击 Shift 或点这里打开"
        } else {
            "已关闭（直通英文）· 点这里打开"
        }
    } else {
        match (s.mode, s.chinese_punct, s.force_chinese_punct) {
            (InputMode::Chinese, true, true) => "中文（强制中文标点）",
            (InputMode::Chinese, true, false) => "中文（中文标点）",
            (InputMode::Chinese, false, _) => "中文（英文标点）",
            (InputMode::English, _, _) => "英文",
        }
    };
    let mut tip = format!("Pyn 拼音 · {mode}");
    if !s.service.is_empty() {
        tip.push_str(" · ");
        tip.push_str(s.service);
    }
    if s.learning_paused {
        tip.push_str(" · 学习已暂停");
    }
    tip
}

struct LangBarInner {
    state: LangBarState,
    next_cookie: u32,
    sinks: Vec<(u32, ITfLangBarItemSink)>,
    on_click_toggle: Option<Box<dyn Fn()>>,
    on_command: Option<Box<dyn Fn(LangBarCommand)>>,
    /// `detach` ran: callbacks taken out while running are not put back.
    detached: bool,
}

#[implement(ITfLangBarItemButton, ITfSource)]
pub struct LangBarModeButton {
    clsid: GUID,
    inner: RefCell<LangBarInner>,
}

impl LangBarModeButton {
    pub fn new(
        clsid: GUID,
        state: LangBarState,
        on_click_toggle: Box<dyn Fn()>,
        on_command: Box<dyn Fn(LangBarCommand)>,
    ) -> Self {
        dll_add_ref();
        Self {
            clsid,
            inner: RefCell::new(LangBarInner {
                state,
                next_cookie: 1,
                sinks: Vec::new(),
                on_click_toggle: Some(on_click_toggle),
                on_command: Some(on_command),
                detached: false,
            }),
        }
    }

    /// Shows `state`, notifying the tray when anything changed.
    pub fn set_state(&self, state: LangBarState) {
        let sinks = {
            let mut st = self.inner.borrow_mut();
            if st.state == state {
                return;
            }
            st.state = state;
            st.sinks.iter().map(|(_, s)| s.clone()).collect::<Vec<_>>()
        };
        for sink in sinks {
            unsafe {
                let _ = sink.OnUpdate(UPDATE_ALL_FLAGS);
            }
        }
    }

    pub fn detach(&self) {
        let mut st = self.inner.borrow_mut();
        st.sinks.clear();
        st.on_click_toggle = None;
        st.on_command = None;
        st.detached = true;
    }

    /// Runs the command callback without holding the borrow (it may update this button).
    fn run_command(&self, cmd: LangBarCommand) {
        let cb = self.inner.borrow_mut().on_command.take();
        if let Some(f) = cb {
            f(cmd);
            let mut st = self.inner.borrow_mut();
            if st.on_command.is_none() && !st.detached {
                st.on_command = Some(f);
            }
        }
    }

    fn show_menu(&self, pt: POINT) {
        self.run_command(LangBarCommand::MenuOpening);
        let state = self.inner.borrow().state;
        let Some(owner) = menu_owner() else {
            return;
        };
        if let Some(cmd) = unsafe { track_menu(&state, owner, pt) } {
            self.run_command(cmd);
        }
    }
}

/// Window that owns the popup menu: the focused window of this (the host's UI) thread.
fn menu_owner() -> Option<HWND> {
    if cfg!(test) {
        return None; // tests never open a menu on the desktop
    }
    unsafe {
        let focus = GetFocus();
        if !focus.is_invalid() {
            return Some(focus);
        }
        let active = GetActiveWindow();
        if !active.is_invalid() {
            return Some(active);
        }
        let fg = GetForegroundWindow();
        (!fg.is_invalid() && GetWindowThreadProcessId(fg, None) == GetCurrentThreadId())
            .then_some(fg)
    }
}

/// Shows the right-click menu at `pt` and returns the chosen command.
unsafe fn track_menu(state: &LangBarState, owner: HWND, pt: POINT) -> Option<LangBarCommand> {
    let menu = CreatePopupMenu().ok()?;
    for entry in menu_entries(state) {
        if entry.id == 0 {
            let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
            continue;
        }
        let mut flags = MF_STRING;
        if entry.checked {
            flags |= MF_CHECKED;
        }
        if !entry.enabled {
            flags |= MF_GRAYED;
        }
        let label = to_wide_null(entry.label);
        let _ = AppendMenuW(menu, flags, entry.id, PCWSTR(label.as_ptr()));
    }
    let flags = TPM_RETURNCMD | TPM_NONOTIFY | TPM_RIGHTBUTTON | TPM_BOTTOMALIGN;
    let chosen = TrackPopupMenuEx(menu, flags.0, pt.x, pt.y, owner, None);
    let _ = DestroyMenu(menu);
    usize::try_from(chosen.0).ok().and_then(command_for)
}

impl Drop for LangBarModeButton {
    fn drop(&mut self) {
        dll_release();
    }
}

impl ITfLangBarItem_Impl for LangBarModeButton_Impl {
    fn GetInfo(&self, pinfo: *mut TF_LANGBARITEMINFO) -> Result<()> {
        if pinfo.is_null() {
            return Err(Error::from(E_POINTER));
        }
        let mut desc = [0u16; 32];
        for (slot, ch) in desc.iter_mut().take(31).zip("Pyn Input Mode".encode_utf16()) {
            *slot = ch;
        }
        unsafe {
            (*pinfo).clsidService = self.clsid;
            (*pinfo).guidItem = GUID_LBI_INPUTMODE;
            (*pinfo).dwStyle = TF_LBI_STYLE_BTN_BUTTON | TF_LBI_STYLE_SHOWNINTRAY;
            (*pinfo).ulSort = 0;
            (*pinfo).szDescription = desc;
        }
        Ok(())
    }

    fn GetStatus(&self) -> Result<u32> {
        Ok(0)
    }

    fn Show(&self, _fshow: BOOL) -> Result<()> {
        Ok(())
    }

    fn GetTooltipString(&self) -> Result<BSTR> {
        let tip = tooltip_for(&self.inner.borrow().state);
        Ok(BSTR::from(tip.as_str()))
    }
}

impl ITfLangBarItemButton_Impl for LangBarModeButton_Impl {
    fn OnClick(&self, click: TfLBIClick, pt: &POINT, _prcarea: *const RECT) -> Result<()> {
        // The click and the menu command run behind `catch_panic`: never unwind into the host.
        catch_panic("lang bar OnClick", || Ok(()), || {
            if click == TF_LBI_CLK_LEFT {
                // Move the callback out while it runs so a re-entrant `set_state` never
                // conflicts.
                let cb = self.inner.borrow_mut().on_click_toggle.take();
                if let Some(f) = cb {
                    f();
                    let mut st = self.inner.borrow_mut();
                    if st.on_click_toggle.is_none() && !st.detached {
                        st.on_click_toggle = Some(f);
                    }
                }
            } else if click == TF_LBI_CLK_RIGHT {
                self.show_menu(*pt);
            }
            Ok(())
        })
    }

    fn InitMenu(&self, _pmenu: Ref<ITfMenu>) -> Result<()> {
        Ok(())
    }

    fn OnMenuSelect(&self, _wid: u32) -> Result<()> {
        Ok(())
    }

    fn GetIcon(&self) -> Result<HICON> {
        let (mode, chinese_punct) = {
            let state = self.inner.borrow().state;
            (shown_mode(&state), state.chinese_punct)
        };
        let is_light_taskbar = read_system_uses_light_theme();
        create_mode_hicon(mode, chinese_punct, is_light_taskbar)
    }

    fn GetText(&self) -> Result<BSTR> {
        let label = match shown_mode(&self.inner.borrow().state) {
            InputMode::Chinese => "中",
            InputMode::English => "英",
        };
        Ok(BSTR::from(label))
    }
}

impl ITfSource_Impl for LangBarModeButton_Impl {
    fn AdviseSink(&self, riid: *const GUID, punk: Ref<IUnknown>) -> Result<u32> {
        if riid.is_null() {
            return Err(Error::from(E_INVALIDARG));
        }
        if unsafe { *riid } != ITfLangBarItemSink::IID {
            return Err(Error::from(CONNECT_E_CANNOTCONNECT));
        }
        let unk = punk.ok()?;
        let sink: ITfLangBarItemSink = unk.cast().map_err(|_| Error::from(CONNECT_E_CANNOTCONNECT))?;
        let mut st = self.inner.borrow_mut();
        let cookie = st.next_cookie;
        st.next_cookie = st.next_cookie.wrapping_add(1).max(1);
        st.sinks.push((cookie, sink));
        Ok(cookie)
    }

    fn UnadviseSink(&self, dwcookie: u32) -> Result<()> {
        let mut st = self.inner.borrow_mut();
        let before = st.sinks.len();
        st.sinks.retain(|(c, _)| *c != dwcookie);
        if st.sinks.len() == before {
            return Err(Error::from(CONNECT_E_NOCONNECTION));
        }
        Ok(())
    }
}

fn read_system_uses_light_theme() -> bool {
    let subkey = to_wide_null(r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize");
    let value = to_wide_null("SystemUsesLightTheme");
    let mut data = 0u32;
    let mut size = std::mem::size_of::<u32>() as u32;
    let err = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            PCWSTR(subkey.as_ptr()),
            PCWSTR(value.as_ptr()),
            RRF_RT_REG_DWORD,
            None,
            Some((&mut data as *mut u32).cast()),
            Some(&mut size),
        )
    };
    err.is_ok() && data != 0
}

/// Renders a crisp, DPI-aware 32-bit premultiplied ARGB `HICON` (`中` or `英`) for the
/// Windows taskbar tray. Callers (`ITfLangBarItemButton::GetIcon` consumers) own the
/// returned `HICON` and free it via `DestroyIcon`.
pub fn create_mode_hicon(
    mode: InputMode,
    chinese_punct: bool,
    is_light_taskbar: bool,
) -> Result<HICON> {
    let dpi = unsafe { GetDpiForSystem() }.max(96);
    let size = unsafe { GetSystemMetricsForDpi(SM_CXSMICON, dpi) }.clamp(16, 48);

    let hdc = unsafe { CreateCompatibleDC(None) };
    if hdc.is_invalid() {
        return Err(Error::from_thread());
    }

    let bmi = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: size,
            biHeight: -size,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };

    let mut bits_ptr: *mut std::ffi::c_void = null_mut();
    let hbm_color: HBITMAP =
        unsafe { CreateDIBSection(Some(hdc), &bmi, DIB_RGB_COLORS, &mut bits_ptr, None, 0)? };
    if hbm_color.is_invalid() || bits_ptr.is_null() {
        unsafe {
            let _ = DeleteDC(hdc);
        }
        return Err(Error::from_thread());
    }

    let old_bmp = unsafe { SelectObject(hdc, hbm_color.into()) };
    let pixel_count = (size * size) as usize;
    let pixels = unsafe { std::slice::from_raw_parts_mut(bits_ptr as *mut u32, pixel_count) };
    pixels.fill(0);

    let font_h = -((size as f32 * 0.86).round() as i32).max(12);
    let face = to_wide_null("Microsoft YaHei UI");
    let hfont: HFONT = unsafe {
        CreateFontW(
            font_h,
            0,
            0,
            0,
            FW_MEDIUM.0 as i32,
            0,
            0,
            0,
            DEFAULT_CHARSET,
            OUT_DEFAULT_PRECIS,
            CLIP_DEFAULT_PRECIS,
            ANTIALIASED_QUALITY,
            (DEFAULT_PITCH.0 | FF_SWISS.0) as u32,
            PCWSTR(face.as_ptr()),
        )
    };
    let old_font = if !hfont.is_invalid() {
        Some(unsafe { SelectObject(hdc, hfont.into()) })
    } else {
        None
    };

    let glyph = match mode {
        InputMode::Chinese => "中",
        InputMode::English => "英",
    };
    let mut glyph_w: Vec<u16> = glyph.encode_utf16().collect();
    let mut rc = RECT {
        left: 0,
        top: 0,
        right: size,
        bottom: size,
    };

    unsafe {
        SetBkMode(hdc, TRANSPARENT);
        SetTextColor(hdc, COLORREF(0x00FF_FFFF));
        let _ = DrawTextW(
            hdc,
            &mut glyph_w,
            &mut rc,
            DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
        );
        let _ = GdiFlush();
    }

    let (fg_r, fg_g, fg_b): (u32, u32, u32) = if is_light_taskbar {
        (0x17, 0x17, 0x17)
    } else {
        (0xFF, 0xFF, 0xFF)
    };

    for px in pixels.iter_mut() {
        let cov = ((*px >> 8) & 0xFF) as f32 / 255.0;
        if cov <= 0.002 {
            *px = 0;
        } else {
            let alpha = (cov.powf(0.75) * 255.0).round().clamp(0.0, 255.0) as u32;
            let r = (fg_r * alpha + 127) / 255;
            let g = (fg_g * alpha + 127) / 255;
            let b = (fg_b * alpha + 127) / 255;
            *px = (alpha << 24) | (r << 16) | (g << 8) | b;
        }
    }

    // Subtle bottom-right dot when Chinese mode is using half-width English punctuation.
    if mode == InputMode::Chinese && !chinese_punct {
        let dot = (size / 7).clamp(2, 5);
        let x0 = size - dot;
        let y0 = size - dot;
        let solid = (0xFFu32 << 24) | (fg_r << 16) | (fg_g << 8) | fg_b;
        for y in y0..size {
            let row = (y * size) as usize;
            for x in x0..size {
                pixels[row + x as usize] = solid;
            }
        }
    }

    if let Some(prev_f) = old_font {
        unsafe {
            let _ = SelectObject(hdc, prev_f);
            let _ = DeleteObject(hfont.into());
        }
    }
    unsafe {
        let _ = SelectObject(hdc, old_bmp);
        let _ = DeleteDC(hdc);
    }

    let hbm_mask: HBITMAP = unsafe { CreateBitmap(size, size, 1, 1, None) };
    let icon_info = ICONINFO {
        fIcon: BOOL(1),
        xHotspot: 0,
        yHotspot: 0,
        hbmMask: hbm_mask,
        hbmColor: hbm_color,
    };
    let res = unsafe { CreateIconIndirect(&icon_info) };

    unsafe {
        if !hbm_mask.is_invalid() {
            let _ = DeleteObject(hbm_mask.into());
        }
        let _ = DeleteObject(hbm_color.into());
    }
    res
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::rc::Rc;
    use windows::Win32::UI::TextServices::{ITfLangBarItem, ITfLangBarItemSink_Impl};
    use windows::Win32::UI::WindowsAndMessaging::DestroyIcon;
    use windows_core::ComObject;

    #[implement(ITfLangBarItemSink)]
    struct MockSink {
        updates: Rc<Cell<u32>>,
    }

    impl ITfLangBarItemSink_Impl for MockSink_Impl {
        fn OnUpdate(&self, dwflags: u32) -> Result<()> {
            self.updates.set(self.updates.get() + 1);
            assert_ne!(dwflags & TF_LBI_ICON, 0);
            Ok(())
        }
    }

    fn chinese() -> LangBarState {
        LangBarState {
            service: "服务已连接",
            online: true,
            can_restart: true,
            can_open_settings: true,
            ..Default::default()
        }
    }

    #[test]
    fn lang_bar_mode_button_interfaces_icons_and_click_toggle() {
        let clicks = Rc::new(Cell::new(0u32));
        let clicks_cb = Rc::clone(&clicks);
        let commands = Rc::new(RefCell::new(Vec::new()));
        let commands_cb = Rc::clone(&commands);
        let clsid = crate::guids::active_guids().clsid;
        let btn = ComObject::new(LangBarModeButton::new(
            clsid,
            chinese(),
            Box::new(move || clicks_cb.set(clicks_cb.get() + 1)),
            Box::new(move |cmd| commands_cb.borrow_mut().push(cmd)),
        ));

        let button: ITfLangBarItemButton = btn.to_interface();
        let item: ITfLangBarItem = button.clone().into();
        let source: ITfSource = btn.to_interface();

        let mut info = TF_LANGBARITEMINFO::default();
        unsafe { item.GetInfo(&mut info).unwrap() };
        assert_eq!(info.clsidService, clsid);
        assert_eq!(info.guidItem, GUID_LBI_INPUTMODE);
        assert_ne!(info.dwStyle & TF_LBI_STYLE_BTN_BUTTON, 0);
        assert_ne!(info.dwStyle & TF_LBI_STYLE_SHOWNINTRAY, 0);
        assert_eq!(unsafe { item.GetStatus().unwrap() }, 0);
        assert_eq!(unsafe { button.GetText().unwrap() }.to_string(), "中");
        let tip = unsafe { item.GetTooltipString().unwrap() }.to_string();
        assert!(tip.contains("中文") && tip.contains("服务已连接"));

        // Advise sink and verify update notifications fire cleanly.
        let updates = Rc::new(Cell::new(0u32));
        let sink: ITfLangBarItemSink = MockSink {
            updates: Rc::clone(&updates),
        }
        .into();
        let cookie = unsafe { source.AdviseSink(&ITfLangBarItemSink::IID, &sink).unwrap() };

        // Generate HICONs for Chinese, Chinese(en-punct), and English in both dark/light themes.
        for (mode, punct, light) in [
            (InputMode::Chinese, true, false),
            (InputMode::Chinese, false, false),
            (InputMode::English, true, false),
            (InputMode::Chinese, true, true),
            (InputMode::English, true, true),
        ] {
            let hicon = create_mode_hicon(mode, punct, light).unwrap();
            assert!(!hicon.is_invalid());
            unsafe {
                let _ = DestroyIcon(hicon);
            }
        }

        // State changes notify the sink; an unchanged state does not.
        let forced = LangBarState {
            force_chinese_punct: true,
            ..chinese()
        };
        btn.set_state(forced);
        assert_eq!(updates.get(), 1);
        assert!(unsafe { item.GetTooltipString().unwrap() }
            .to_string()
            .contains("强制中文标点"));
        btn.set_state(forced);
        assert_eq!(updates.get(), 1);

        btn.set_state(LangBarState {
            mode: InputMode::English,
            ..chinese()
        });
        assert_eq!(updates.get(), 2);
        assert_eq!(unsafe { button.GetText().unwrap() }.to_string(), "英");
        let hicon = unsafe { button.GetIcon().unwrap() };
        assert!(!hicon.is_invalid());
        unsafe {
            let _ = DestroyIcon(hicon);
        }

        // A closed keyboard shows English; the tooltip names service and learning state.
        btn.set_state(LangBarState {
            open: false,
            learning_paused: true,
            service: "服务未连接",
            online: false,
            ..chinese()
        });
        assert_eq!(updates.get(), 3);
        assert_eq!(unsafe { button.GetText().unwrap() }.to_string(), "英");
        let tip = unsafe { item.GetTooltipString().unwrap() }.to_string();
        assert!(tip.contains("已关闭") && tip.contains("服务未连接") && tip.contains("学习已暂停"));

        // Left click toggles; right click first asks for fresh menu state (tests never open the
        // menu itself).
        let pt = POINT { x: 0, y: 0 };
        let rc = RECT::default();
        unsafe { button.OnClick(TF_LBI_CLK_LEFT, pt, &rc).unwrap() };
        assert_eq!(clicks.get(), 1);
        unsafe { button.OnClick(TF_LBI_CLK_RIGHT, pt, &rc).unwrap() };
        assert_eq!(*commands.borrow(), vec![LangBarCommand::MenuOpening]);

        unsafe { source.UnadviseSink(cookie).unwrap() };
        btn.detach();
        unsafe { button.OnClick(TF_LBI_CLK_LEFT, pt, &rc).unwrap() };
        assert_eq!(clicks.get(), 1);
    }

    #[test]
    fn menu_entries_follow_state() {
        let on = menu_entries(&chinese());
        assert_eq!(on.iter().filter(|e| e.id == 0).count(), 2);
        assert!(on.iter().all(|e| e.id == 0 || e.enabled));
        assert!(on.iter().any(|e| e.id == MENU_PUNCT && e.checked));
        assert!(on.iter().any(|e| e.id == MENU_LEARNING && !e.checked));

        let limited = menu_entries(&LangBarState {
            learning_paused: true,
            online: false,
            can_restart: false,
            can_open_settings: false,
            ..chinese()
        });
        let find = |id| *limited.iter().find(|e| e.id == id).unwrap();
        assert!(find(MENU_LEARNING).checked && !find(MENU_LEARNING).enabled);
        assert!(!find(MENU_RESTART).enabled && find(MENU_RESTART).label.contains("设置"));
        assert!(!find(MENU_SETTINGS).enabled);
        for id in [MENU_SETTINGS, MENU_PUNCT, MENU_LEARNING, MENU_RESTART] {
            assert!(command_for(id).is_some());
        }
        assert_eq!(command_for(0), None);

        // Closed: the tooltip tells how to open Pyn again.
        let closed = LangBarState {
            open: false,
            ..chinese()
        };
        assert!(tooltip_for(&closed).contains("单击 Shift 或点这里打开"));
        let no_shift = tooltip_for(&LangBarState {
            shift_opens: false,
            ..closed
        });
        assert!(no_shift.contains("点这里打开") && !no_shift.contains("Shift"));
    }
}
