//! Native Vercel / Geist-styled GUI Settings application for Pyn (`ime-settings.exe`).
//! Hot-reloads changes live to running `ime-server.exe` and `ime_tsf.dll` without app restarts.

#![cfg_attr(not(test), windows_subsystem = "windows")]

mod actions;
mod dict;
mod nav;
mod pages;
mod service;
mod snapshot;
mod sys;
mod ui;
mod window;

use std::collections::HashSet;
use std::path::PathBuf;
use std::ptr::null_mut;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use ime_ipc::config::{
    accent_highlight, data_dir, format_hex_color, parse_hex_color, CandidateLayout, HighlightStyle, ImeConfig,
    ShiftToggleKey, ThemeMode, ACCENT_PRESETS, FUZZY_RULES, SERVER_LOG_FILE, USER_DICT_FILE,
};
use ime_ipc::pipe::to_wide_null;
use ime_ipc::protocol::{IpcRequest, IpcResponse};
use ime_ipc::updater::{
    check_for_update_and_save, default_update_state_path, download_and_prepare_update,
    launch_update_installer, resolve_install_dir, unix_now, ReleaseInfo, UpdateState,
    CURRENT_VERSION, RELEASES_PAGE_URL,
};
use windows::Win32::Foundation::{
    COLORREF, ERROR_ALREADY_EXISTS, GetLastError, HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT,
    SIZE, WPARAM,
};
use windows::Win32::Graphics::Dwm::{
    DwmSetWindowAttribute, DWMWA_USE_IMMERSIVE_DARK_MODE, DWMWA_WINDOW_CORNER_PREFERENCE,
    DWMWCP_ROUND, DWM_WINDOW_CORNER_PREFERENCE,
};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, BitBlt, CreateCompatibleDC, CreateDIBSection, CreateFontW, DeleteDC, DeleteObject,
    DrawTextW, EndPaint, EnumFontFamiliesExW, GdiFlush, GetDC, GetTextExtentPoint32W,
    InvalidateRect, ReleaseDC, SelectObject, SetBkMode, SetTextColor, BITMAPINFO,
    BITMAPINFOHEADER, BI_RGB, CLEARTYPE_QUALITY, CLIP_DEFAULT_PRECIS, COLOR_BTNFACE, COLOR_BTNTEXT,
    COLOR_GRAYTEXT, COLOR_HIGHLIGHT, COLOR_HIGHLIGHTTEXT, COLOR_WINDOW, COLOR_WINDOWTEXT,
    DEFAULT_CHARSET, DEFAULT_PITCH, DIB_RGB_COLORS, DRAW_TEXT_FORMAT, DT_CALCRECT, DT_CENTER,
    DT_END_ELLIPSIS, DT_LEFT, DT_NOPREFIX, DT_RIGHT, DT_SINGLELINE, DT_VCENTER, DT_WORDBREAK,
    FF_SWISS, GB2312_CHARSET, HDC, HFONT, LOGFONTW, OUT_DEFAULT_PRECIS, PAINTSTRUCT, SRCCOPY,
    SYS_COLOR_INDEX, TEXTMETRICW, TRANSPARENT,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Registry::{RegGetValueW, HKEY_CURRENT_USER, RRF_RT_REG_DWORD};
use windows::Win32::System::Threading::CreateMutexW;
use windows::Win32::UI::Controls::WM_MOUSELEAVE;
use windows::Win32::UI::HiDpi::{
    AdjustWindowRectExForDpi, GetDpiForWindow, SetProcessDpiAwarenessContext,
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    ReleaseCapture, SetCapture, TrackMouseEvent, TME_LEAVE, TRACKMOUSEEVENT, VK_DOWN, VK_ESCAPE,
    VK_NEXT, VK_PRIOR, VK_RETURN, VK_UP,
};
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, FindWindowW, GetClientRect,
    GetMessageW, GetSystemMetrics, GetWindowRect, IsIconic, IsZoomed, KillTimer, LoadCursorW,
    LoadImageW, PostMessageW, PostQuitMessage, RegisterClassExW, SetCursor, SetForegroundWindow,
    SetTimer, SetWindowPos, ShowWindow, TranslateMessage, CS_HREDRAW, CS_VREDRAW, GWLP_USERDATA,
    HICON, HTCLIENT, IDC_ARROW, IDC_HAND, IMAGE_ICON, LR_DEFAULTCOLOR, MINMAXINFO, MSG, SM_CXICON,
    SM_CXSCREEN, SM_CXSMICON, SM_CYICON, SM_CYSCREEN, SM_CYSMICON, SPI_SETHIGHCONTRAST,
    SPI_SETWORKAREA, SWP_NOACTIVATE, SWP_NOZORDER, SW_RESTORE, SW_SHOW, WINDOW_EX_STYLE, WM_APP,
    WM_CAPTURECHANGED, WM_CHAR, WM_CLOSE, WM_DESTROY, WM_DPICHANGED, WM_ERASEBKGND,
    WM_GETMINMAXINFO, WM_KEYDOWN, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEMOVE, WM_MOUSEWHEEL,
    WM_PAINT, WM_SETCURSOR, WM_SETTINGCHANGE, WM_SIZE, WM_SYSCOLORCHANGE, WM_THEMECHANGED,
    WM_TIMER, WNDCLASSEXW, WS_OVERLAPPEDWINDOW,
};
use windows_core::{BOOL, PCWSTR};

use actions::perform_action;

const CLASS_NAME: &str = "PynSettingsWnd";
const WINDOW_TITLE: &str = "Pyn 设置";
const MUTEX_NAME: &str = r"Local\PynSettingsMutex_v1";
/// Preferred client size when the window opens (logical px; shrunk to fit the work area).
const INITIAL_W: i32 = 600;
const INITIAL_H: i32 = 800;
/// Smallest client size the window can be resized to (logical px).
const MIN_W: i32 = 480;
const MIN_H: i32 = 400;
const WM_APP_UPDATE_EVENT: u32 = WM_APP + 1;
const WM_APP_SHOW_UPDATE_PROMPT: u32 = WM_APP + 2;
/// A `service` worker finished; drain `AppState::ipc_rx`.
const WM_APP_IPC_DONE: u32 = WM_APP + 3;
const TIMER_SERVICE_POLL: usize = 1;
const TIMER_DICT_SEARCH: usize = 2;

const CURATED_CJK_FONTS: &[&str] = &[
    "MiSans",
    "OPPO Sans 4.0",
    "HarmonyOS Sans SC",
    "Noto Sans SC",
    "Source Han Sans",
    "思源黑体",
    "等线",
    "Microsoft YaHei",
    "Microsoft YaHei UI",
    "Segoe UI Variable Text",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Rgb(u8, u8, u8);

impl Rgb {
    #[inline]
    const fn to_colorref(self) -> COLORREF {
        COLORREF((self.0 as u32) | ((self.1 as u32) << 8) | ((self.2 as u32) << 16))
    }

    #[inline]
    const fn to_bgra(self) -> u32 {
        0xFF00_0000 | ((self.0 as u32) << 16) | ((self.1 as u32) << 8) | (self.2 as u32)
    }
}

impl From<(u8, u8, u8)> for Rgb {
    fn from(c: (u8, u8, u8)) -> Self {
        Rgb(c.0, c.1, c.2)
    }
}

impl From<Rgb> for (u8, u8, u8) {
    fn from(c: Rgb) -> Self {
        (c.0, c.1, c.2)
    }
}

#[derive(Debug, Clone, Copy)]
struct SettingsPalette {
    window_bg: Rgb,
    card_bg: Rgb,
    card_border: Rgb,
    stage_bg: Rgb,
    stage_dot: Rgb,
    divider: Rgb,
    text_primary: Rgb,
    text_secondary: Rgb,
    text_muted: Rgb,
    seg_bg: Rgb,
    seg_border: Rgb,
    seg_active_bg: Rgb,
    seg_active_fg: Rgb,
    seg_hover_bg: Rgb,
    btn_bg: Rgb,
    btn_border: Rgb,
    btn_hover_bg: Rgb,
    btn_fg: Rgb,
    primary_bg: Rgb,
    primary_hover_bg: Rgb,
    primary_fg: Rgb,
    toggle_off_bg: Rgb,
    toggle_off_border: Rgb,
    toggle_off_knob: Rgb,
    toggle_on_bg: Rgb,
    toggle_on_knob: Rgb,
    status_ok: Rgb,
    status_warn: Rgb,
    /// Labels of disabled rows and controls.
    text_disabled: Rgb,
    /// Keyboard focus ring.
    focus_ring: Rgb,
    danger_bg: Rgb,
    danger_hover_bg: Rgb,
    danger_fg: Rgb,
    /// Notice banners (service stopped, dictionary warnings).
    warn_bg: Rgb,
    warn_border: Rgb,
    scroll_thumb: Rgb,
    scroll_thumb_active: Rgb,
}

/// Settings-window chrome; a custom accent recolors toggles, the primary button and the
/// active segment label so the whole window follows the chosen theme color. A Windows contrast
/// theme replaces all of it with system colors.
fn settings_palette(cfg: &ImeConfig, high_contrast: bool) -> SettingsPalette {
    if high_contrast {
        return high_contrast_palette();
    }
    let mut pal = base_settings_palette(cfg.theme);
    if let Some(accent) = cfg.accent_rgb() {
        let on_accent = ime_ipc::config::readable_on(accent);
        pal.primary_bg = accent.into();
        pal.primary_hover_bg = ime_ipc::config::mix_rgb(accent, (0, 0, 0), 0.12).into();
        pal.primary_fg = on_accent.into();
        pal.toggle_on_bg = accent.into();
        pal.toggle_on_knob = Rgb(0xFF, 0xFF, 0xFF);
        pal.seg_active_fg =
            ime_ipc::config::ensure_contrast(accent, pal.seg_active_bg.into(), 4.5).into();
        pal.focus_ring = ime_ipc::config::ensure_contrast(accent, pal.window_bg.into(), 3.0).into();
    }
    pal
}

/// `--high-contrast` snapshots use a fixed "high contrast black" scheme instead of the live
/// system colors.
static HC_SAMPLE_COLORS: AtomicBool = AtomicBool::new(false);

fn high_contrast_palette() -> SettingsPalette {
    let sample = HC_SAMPLE_COLORS.load(Ordering::Relaxed);
    let c = |index: SYS_COLOR_INDEX, sample_color: Rgb| {
        if sample {
            sample_color
        } else {
            sys::sys_color(index)
        }
    };
    let window = c(COLOR_WINDOW, Rgb(0x00, 0x00, 0x00));
    let text = c(COLOR_WINDOWTEXT, Rgb(0xFF, 0xFF, 0xFF));
    let btn = c(COLOR_BTNFACE, Rgb(0x00, 0x00, 0x00));
    let btn_text = c(COLOR_BTNTEXT, Rgb(0xFF, 0xFF, 0xFF));
    let hl = c(COLOR_HIGHLIGHT, Rgb(0x1A, 0xEB, 0xFF));
    let hl_text = c(COLOR_HIGHLIGHTTEXT, Rgb(0x00, 0x00, 0x00));
    let gray = c(COLOR_GRAYTEXT, Rgb(0x3F, 0xF2, 0x3F));
    SettingsPalette {
        window_bg: window,
        card_bg: window,
        card_border: text,
        stage_bg: window,
        stage_dot: window,
        divider: text,
        text_primary: text,
        text_secondary: text,
        text_muted: text,
        seg_bg: window,
        seg_border: text,
        seg_active_bg: hl,
        seg_active_fg: hl_text,
        seg_hover_bg: window,
        btn_bg: btn,
        btn_border: btn_text,
        btn_hover_bg: btn,
        btn_fg: btn_text,
        primary_bg: hl,
        primary_hover_bg: hl,
        primary_fg: hl_text,
        toggle_off_bg: window,
        toggle_off_border: text,
        toggle_off_knob: text,
        toggle_on_bg: hl,
        toggle_on_knob: hl_text,
        status_ok: text,
        status_warn: text,
        text_disabled: gray,
        focus_ring: text,
        danger_bg: hl,
        danger_hover_bg: hl,
        danger_fg: hl_text,
        warn_bg: window,
        warn_border: text,
        scroll_thumb: text,
        scroll_thumb_active: hl,
    }
}

fn base_settings_palette(theme: ThemeMode) -> SettingsPalette {
    if resolve_is_light(theme) {
        SettingsPalette {
            window_bg: Rgb(0xFA, 0xFA, 0xFA),
            card_bg: Rgb(0xFF, 0xFF, 0xFF),
            card_border: Rgb(0xE5, 0xE5, 0xE5),
            stage_bg: Rgb(0xF4, 0xF4, 0xF5),
            stage_dot: Rgb(0xE2, 0xE2, 0xE6),
            divider: Rgb(0xF0, 0xF0, 0xF0),
            text_primary: Rgb(0x17, 0x17, 0x17),
            text_secondary: Rgb(0x52, 0x52, 0x52),
            text_muted: Rgb(0x73, 0x73, 0x73),
            seg_bg: Rgb(0xF4, 0xF4, 0xF5),
            seg_border: Rgb(0xE4, 0xE4, 0xE7),
            seg_active_bg: Rgb(0xFF, 0xFF, 0xFF),
            seg_active_fg: Rgb(0x17, 0x17, 0x17),
            seg_hover_bg: Rgb(0xEA, 0xEA, 0xEC),
            btn_bg: Rgb(0xFF, 0xFF, 0xFF),
            btn_border: Rgb(0xE4, 0xE4, 0xE7),
            btn_hover_bg: Rgb(0xF4, 0xF4, 0xF5),
            btn_fg: Rgb(0x17, 0x17, 0x17),
            primary_bg: Rgb(0x17, 0x17, 0x17),
            primary_hover_bg: Rgb(0x2E, 0x2E, 0x2E),
            primary_fg: Rgb(0xFF, 0xFF, 0xFF),
            toggle_off_bg: Rgb(0xE4, 0xE4, 0xE7),
            toggle_off_border: Rgb(0xD4, 0xD4, 0xD8),
            toggle_off_knob: Rgb(0xFF, 0xFF, 0xFF),
            toggle_on_bg: Rgb(0x17, 0x17, 0x17),
            toggle_on_knob: Rgb(0xFF, 0xFF, 0xFF),
            status_ok: Rgb(0x16, 0xA3, 0x4A),
            status_warn: Rgb(0xB4, 0x53, 0x09),
            text_disabled: Rgb(0xB0, 0xB0, 0xB4),
            focus_ring: Rgb(0x25, 0x63, 0xEB),
            danger_bg: Rgb(0xDC, 0x26, 0x26),
            danger_hover_bg: Rgb(0xB9, 0x1C, 0x1C),
            danger_fg: Rgb(0xFF, 0xFF, 0xFF),
            warn_bg: Rgb(0xFF, 0xFB, 0xEB),
            warn_border: Rgb(0xFD, 0xE6, 0x8A),
            scroll_thumb: Rgb(0xC8, 0xC8, 0xCC),
            scroll_thumb_active: Rgb(0x8A, 0x8A, 0x8A),
        }
    } else {
        SettingsPalette {
            window_bg: Rgb(0x00, 0x00, 0x00),
            card_bg: Rgb(0x0A, 0x0A, 0x0A),
            card_border: Rgb(0x24, 0x24, 0x24),
            stage_bg: Rgb(0x11, 0x11, 0x11),
            stage_dot: Rgb(0x20, 0x20, 0x20),
            divider: Rgb(0x1A, 0x1A, 0x1A),
            text_primary: Rgb(0xFA, 0xFA, 0xFA),
            text_secondary: Rgb(0xA3, 0xA3, 0xA3),
            text_muted: Rgb(0x8A, 0x8A, 0x8A),
            seg_bg: Rgb(0x14, 0x14, 0x14),
            seg_border: Rgb(0x26, 0x26, 0x26),
            seg_active_bg: Rgb(0x26, 0x26, 0x26),
            seg_active_fg: Rgb(0xFA, 0xFA, 0xFA),
            seg_hover_bg: Rgb(0x1C, 0x1C, 0x1C),
            btn_bg: Rgb(0x14, 0x14, 0x14),
            btn_border: Rgb(0x2E, 0x2E, 0x2E),
            btn_hover_bg: Rgb(0x1F, 0x1F, 0x1F),
            btn_fg: Rgb(0xED, 0xED, 0xED),
            primary_bg: Rgb(0xFA, 0xFA, 0xFA),
            primary_hover_bg: Rgb(0xE5, 0xE5, 0xE5),
            primary_fg: Rgb(0x0A, 0x0A, 0x0A),
            toggle_off_bg: Rgb(0x22, 0x22, 0x22),
            toggle_off_border: Rgb(0x33, 0x33, 0x33),
            toggle_off_knob: Rgb(0x8A, 0x8A, 0x8A),
            toggle_on_bg: Rgb(0xFA, 0xFA, 0xFA),
            toggle_on_knob: Rgb(0x0A, 0x0A, 0x0A),
            status_ok: Rgb(0x22, 0xC5, 0x5E),
            status_warn: Rgb(0xF5, 0x9E, 0x0B),
            text_disabled: Rgb(0x4D, 0x4D, 0x4D),
            focus_ring: Rgb(0x60, 0xA5, 0xFA),
            danger_bg: Rgb(0xDC, 0x26, 0x26),
            danger_hover_bg: Rgb(0xB9, 0x1C, 0x1C),
            danger_fg: Rgb(0xFF, 0xFF, 0xFF),
            warn_bg: Rgb(0x1C, 0x15, 0x05),
            warn_border: Rgb(0x4A, 0x37, 0x0B),
            scroll_thumb: Rgb(0x3A, 0x3A, 0x3A),
            scroll_thumb_active: Rgb(0x6E, 0x6E, 0x6E),
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct CandPalette {
    bg: Rgb,
    border: Rgb,
    divider: Rgb,
    preedit: Rgb,
    caret: Rgb,
    text: Rgb,
    index: Rgb,
    muted: Rgb,
    sel_bg: Rgb,
    sel_border: Option<Rgb>,
    sel_fg: Rgb,
    sel_index: Rgb,
    badge_bg: Rgb,
    badge_border: Rgb,
    badge_fg: Rgb,
}

fn candidate_preview_palette(cfg: &ImeConfig) -> CandPalette {
    let is_light = resolve_is_light(cfg.theme);
    let mut pal = base_candidate_preview_palette(is_light, cfg.highlight_style);
    if let Some(accent) = cfg.accent_rgb() {
        let hl = accent_highlight(
            accent,
            pal.bg.into(),
            pal.border.into(),
            is_light,
            cfg.highlight_style,
        );
        pal.border = hl.border.into();
        pal.badge_bg = hl.badge_bg.into();
        pal.badge_border = hl.badge_border.into();
        pal.badge_fg = hl.badge_fg.into();
        pal.sel_bg = hl.sel_bg.into();
        pal.sel_border = hl.sel_border.map(Rgb::from);
        pal.sel_fg = hl.sel_fg.into();
        pal.sel_index = hl.sel_index.into();
        pal.caret = hl.caret.into();
    }
    pal
}

fn base_candidate_preview_palette(is_light: bool, highlight: HighlightStyle) -> CandPalette {
    match (is_light, highlight) {
        (true, HighlightStyle::Subtle) => CandPalette {
            bg: Rgb(0xFF, 0xFF, 0xFF),
            border: Rgb(0xE5, 0xE5, 0xE5),
            divider: Rgb(0xEB, 0xEB, 0xEB),
            preedit: Rgb(0x17, 0x17, 0x17),
            caret: Rgb(0x17, 0x17, 0x17),
            text: Rgb(0x66, 0x66, 0x66),
            index: Rgb(0xA3, 0xA3, 0xA3),
            muted: Rgb(0x8A, 0x8A, 0x8A),
            sel_bg: Rgb(0xF4, 0xF4, 0xF5),
            sel_border: Some(Rgb(0xD4, 0xD4, 0xD8)),
            sel_fg: Rgb(0x0A, 0x0A, 0x0A),
            sel_index: Rgb(0x73, 0x73, 0x73),
            badge_bg: Rgb(0xF5, 0xF5, 0xF5),
            badge_border: Rgb(0xE5, 0xE5, 0xE5),
            badge_fg: Rgb(0x52, 0x52, 0x52),
        },
        (true, HighlightStyle::Inverted) => CandPalette {
            bg: Rgb(0xFF, 0xFF, 0xFF),
            border: Rgb(0xE5, 0xE5, 0xE5),
            divider: Rgb(0xEB, 0xEB, 0xEB),
            preedit: Rgb(0x17, 0x17, 0x17),
            caret: Rgb(0x17, 0x17, 0x17),
            text: Rgb(0x40, 0x40, 0x40),
            index: Rgb(0xA3, 0xA3, 0xA3),
            muted: Rgb(0x8A, 0x8A, 0x8A),
            sel_bg: Rgb(0x17, 0x17, 0x17),
            sel_border: None,
            sel_fg: Rgb(0xFF, 0xFF, 0xFF),
            sel_index: Rgb(0xA3, 0xA3, 0xA3),
            badge_bg: Rgb(0xF5, 0xF5, 0xF5),
            badge_border: Rgb(0xE5, 0xE5, 0xE5),
            badge_fg: Rgb(0x52, 0x52, 0x52),
        },
        (false, HighlightStyle::Subtle) => CandPalette {
            bg: Rgb(0x0A, 0x0A, 0x0A),
            border: Rgb(0x2E, 0x2E, 0x2E),
            divider: Rgb(0x1F, 0x1F, 0x1F),
            preedit: Rgb(0xFA, 0xFA, 0xFA),
            caret: Rgb(0xFA, 0xFA, 0xFA),
            text: Rgb(0xA3, 0xA3, 0xA3),
            index: Rgb(0x5C, 0x5C, 0x5C),
            muted: Rgb(0x73, 0x73, 0x73),
            sel_bg: Rgb(0x1F, 0x1F, 0x1F),
            sel_border: Some(Rgb(0x3A, 0x3A, 0x3A)),
            sel_fg: Rgb(0xFF, 0xFF, 0xFF),
            sel_index: Rgb(0xA3, 0xA3, 0xA3),
            badge_bg: Rgb(0x17, 0x17, 0x17),
            badge_border: Rgb(0x2E, 0x2E, 0x2E),
            badge_fg: Rgb(0xA3, 0xA3, 0xA3),
        },
        (false, HighlightStyle::Inverted) => CandPalette {
            bg: Rgb(0x0A, 0x0A, 0x0A),
            border: Rgb(0x2E, 0x2E, 0x2E),
            divider: Rgb(0x1F, 0x1F, 0x1F),
            preedit: Rgb(0xFA, 0xFA, 0xFA),
            caret: Rgb(0xFA, 0xFA, 0xFA),
            text: Rgb(0xD4, 0xD4, 0xD4),
            index: Rgb(0x66, 0x66, 0x66),
            muted: Rgb(0x73, 0x73, 0x73),
            sel_bg: Rgb(0xF5, 0xF5, 0xF5),
            sel_border: None,
            sel_fg: Rgb(0x0A, 0x0A, 0x0A),
            sel_index: Rgb(0x66, 0x66, 0x66),
            badge_bg: Rgb(0x17, 0x17, 0x17),
            badge_border: Rgb(0x2E, 0x2E, 0x2E),
            badge_fg: Rgb(0xA3, 0xA3, 0xA3),
        },
    }
}

fn read_apps_use_light_theme() -> bool {
    let subkey = to_wide_null(r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize");
    let value = to_wide_null("AppsUseLightTheme");
    let mut data = 1u32;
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
    if err.is_ok() {
        data != 0
    } else {
        true
    }
}

fn resolve_is_light(theme: ThemeMode) -> bool {
    match theme {
        ThemeMode::Auto => read_apps_use_light_theme(),
        ThemeMode::Dark => false,
        ThemeMode::Light => true,
    }
}

unsafe extern "system" fn collect_font_proc(
    lpelfe: *const LOGFONTW,
    _lpntme: *const TEXTMETRICW,
    _font_type: u32,
    lparam: LPARAM,
) -> i32 {
    if lpelfe.is_null() || lparam.0 == 0 {
        return 1;
    }
    let lf = &*lpelfe;
    let end = lf
        .lfFaceName
        .iter()
        .position(|&c| c == 0)
        .unwrap_or(lf.lfFaceName.len());
    let name = String::from_utf16_lossy(&lf.lfFaceName[..end]);
    if !name.is_empty() && !name.starts_with('@') {
        let set = &mut *(lparam.0 as *mut HashSet<String>);
        set.insert(name);
    }
    1
}

struct FontCatalog {
    auto_detected: String,
    curated: Vec<String>,
    cjk_others: Vec<String>,
    all_others: Vec<String>,
}

const EXCLUDED_BITMAP_FONTS: &[&str] = &["Fixedsys", "System", "Terminal", "8514oem"];

unsafe fn enumerate_fonts_for_charset(charset: u8) -> HashSet<String> {
    let mut set = HashSet::new();
    let hdc = GetDC(None);
    if !hdc.is_invalid() {
        let lf = LOGFONTW {
            lfCharSet: windows::Win32::Graphics::Gdi::FONT_CHARSET(charset),
            ..Default::default()
        };
        let _ = EnumFontFamiliesExW(
            hdc,
            &lf,
            Some(collect_font_proc),
            LPARAM(&mut set as *mut HashSet<String> as isize),
            0,
        );
        ReleaseDC(None, hdc);
    }
    set
}

fn build_font_catalog() -> FontCatalog {
    let gb_set = unsafe { enumerate_fonts_for_charset(GB2312_CHARSET.0) };
    let all_set = unsafe { enumerate_fonts_for_charset(DEFAULT_CHARSET.0) };
    let is_excluded = |n: &str| EXCLUDED_BITMAP_FONTS.iter().any(|&ex| ex.eq_ignore_ascii_case(n));

    let auto_detected = CURATED_CJK_FONTS
        .iter()
        .copied()
        .find(|name| all_set.contains(*name))
        .unwrap_or("Microsoft YaHei UI")
        .to_owned();

    let mut curated = Vec::new();
    let mut seen_curated = HashSet::new();
    for &name in CURATED_CJK_FONTS {
        if all_set.contains(name) && !is_excluded(name) {
            curated.push(name.to_owned());
            seen_curated.insert(name);
        }
    }

    let mut cjk_others: Vec<String> = gb_set
        .iter()
        .filter(|n| !seen_curated.contains(n.as_str()) && !is_excluded(n.as_str()))
        .cloned()
        .collect();
    cjk_others.sort_by_key(|a| a.to_lowercase());

    let mut all_others: Vec<String> = all_set
        .into_iter()
        .filter(|n| {
            !seen_curated.contains(n.as_str())
                && !gb_set.contains(n.as_str())
                && !is_excluded(n.as_str())
        })
        .collect();
    all_others.sort_by_key(|a| a.to_ascii_lowercase());

    FontCatalog {
        auto_detected,
        curated,
        cjk_others,
        all_others,
    }
}

/// Pages shown as tabs in the header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Page {
    Appearance,
    Input,
    Dict,
    About,
}

impl Page {
    const ALL: [Page; 4] = [Page::Appearance, Page::Input, Page::Dict, Page::About];

    fn index(self) -> usize {
        self as usize
    }

    fn label(self) -> &'static str {
        match self {
            Page::Appearance => "外观",
            Page::Input => "输入",
            Page::Dict => "词库",
            Page::About => "关于",
        }
    }

    fn from_arg(arg: &str) -> Option<Page> {
        match arg {
            "appearance" => Some(Page::Appearance),
            "input" => Some(Page::Input),
            "dict" => Some(Page::Dict),
            "about" => Some(Page::About),
            _ => None,
        }
    }
}

/// Actions that ask before they run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ConfirmKind {
    ResetDefaults,
    ClearDict,
}

impl ConfirmKind {
    /// (title, explanation, confirm button)
    fn texts(self) -> (&'static str, &'static str, &'static str) {
        match self {
            ConfirmKind::ResetDefaults => (
                "恢复默认设置？",
                "外观、字体、标点、快捷键、模糊音和快捷输入会恢复成默认值。\n「使用已学词」「暂停记录新词」「自动检查更新」保持不变，学到的词也不会删除。",
                "恢复默认",
            ),
            ConfirmKind::ClearDict => (
                "清空所有学到的词？",
                "清空前会先自动备份，备份文件和词库在同一个文件夹里。清空后，候选顺序会回到刚安装时的样子。",
                "清空",
            ),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ControlAction {
    SetPage(Page),
    SetTheme(ThemeMode),
    SetLayout(CandidateLayout),
    SetHighlight(HighlightStyle),
    /// 0 = monochrome default, `n` = `ACCENT_PRESETS[n - 1]`.
    SetAccent(usize),
    PickCustomAccent,
    ColorPickerSatVal,
    ColorPickerHue,
    ColorPickerDone,
    ColorPickerCancel,
    PickFont,
    SetFontCjkOnly(bool),
    ClearFontSearch,
    SelectFontItem(usize),
    FontSizeDec,
    FontSizeInc,
    SetSelectedWeight(u16),
    PageSizeDec,
    PageSizeInc,
    ToggleDefaultPunct,
    ToggleSmartEnglishPunct,
    ToggleUnderscoreHalfwidth,
    ToggleShift,
    SetShiftKey(ShiftToggleKey),
    ToggleInitialUpper,
    ToggleCaret,
    ToggleToast,
    ToggleSemicolonSelect,
    ToggleCommaPaging,
    ToggleCsAiBoost,
    /// Index into `FUZZY_RULES`.
    ToggleFuzzy(usize),
    ToggleTypoCorrection,
    ToggleQuickInput,
    ToggleCustomPhrases,
    EditCustomPhrases,
    ToggleLearning,
    ToggleLearningPaused,
    ToggleAutoCheckUpdates,
    CheckUpdatesNow,
    OpenUpdateModal,
    CloseUpdateModal,
    StartUpdateInstall,
    DismissUpdateVersion,
    OpenReleasePage,
    OpenUserDictLocation,
    /// "打开位置" next to a dictionary warning.
    OpenDictWarning,
    OpenDataDir,
    OpenServerLog,
    StartService,
    /// "启动服务" inside the word list (a separate focus stop from the banner's).
    DictStartService,
    DictRetry,
    DictSearchBox,
    DictClearSearch,
    /// Row index on the current page.
    DictToggleRow(usize),
    DictToggleAll,
    DictPrevPage,
    DictNextPage,
    DictDeleteSelected,
    DictExport,
    DictImport,
    DictClear,
    ConfirmOk,
    ConfirmCancel,
    ResetDefaults,
    CloseWindow,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum UpdatePhase {
    Idle,
    Checking,
    UpToDate,
    Available,
    Downloading { downloaded: u64, total: u64 },
    Verifying,
    Launching,
    Error(String),
}

impl UpdatePhase {
    fn is_busy_installing(&self) -> bool {
        matches!(
            self,
            Self::Downloading { .. } | Self::Verifying | Self::Launching
        )
    }
}

struct UpdateShared {
    phase: UpdatePhase,
    latest: Option<ReleaseInfo>,
    pending_open_modal: bool,
    pending_close_window: bool,
    status_override: Option<String>,
}

#[derive(Debug, Clone, Copy)]
struct HitRegion {
    rect: RECT,
    action: ControlAction,
    /// Selected option of a segmented group (arrow keys move from it).
    active: bool,
    /// Mouse hits only count inside this rect (the scroll viewport); empty = anywhere.
    clip: RECT,
}

impl HitRegion {
    fn new(rect: RECT, action: ControlAction) -> Self {
        Self {
            rect,
            action,
            active: false,
            clip: RECT::default(),
        }
    }

    fn contains(&self, x: i32, y: i32) -> bool {
        rect_contains(self.rect, x, y)
            && (self.clip.right <= self.clip.left || rect_contains(self.clip, x, y))
    }
}

struct AppState {
    hwnd: HWND,
    config: ImeConfig,
    config_path: PathBuf,
    fonts: FontCatalog,
    server_connected: bool,
    status_note: String,
    hit_regions: Vec<HitRegion>,
    hovered: Option<ControlAction>,
    tracking_mouse: bool,
    last_dark_titlebar: Option<bool>,
    font_picker_open: bool,
    font_cjk_only: bool,
    font_search: String,
    font_scroll: usize,
    /// Keyboard cursor in the filtered font list.
    font_cursor: usize,
    font_picker_rect: RECT,
    scrollbar_track_rect: RECT,
    font_visible_rows: usize,
    font_total_items: usize,
    dragging_scrollbar: bool,
    color_picker_open: bool,
    picker_hsv: (f32, f32, f32),
    picker_original: String,
    picker_drag: Option<PickerDrag>,
    picker_rect: RECT,
    picker_sv_rect: RECT,
    picker_hue_rect: RECT,
    picker_hex: String,
    picker_hex_typing: bool,
    /// Live accent change not yet persisted / pushed to the engine.
    picker_dirty: bool,
    /// Any accent change happened since the picker opened (cancel must restore it).
    picker_changed: bool,
    update_modal_open: bool,
    update_modal_rect: RECT,
    update_shared: Arc<Mutex<UpdateShared>>,
    page: Page,
    /// Scroll offset of each page in device px.
    scroll: [i32; 4],
    /// Height of the current page's content (device px, last frame).
    content_h: i32,
    /// Scrollable area between header and footer (last frame).
    viewport: RECT,
    scale: f32,
    /// Window DPI (scroll offsets are rescaled when it changes).
    dpi: u32,
    main_track: RECT,
    main_thumb: RECT,
    /// Grab offset inside the thumb while the page scrollbar is dragged.
    main_drag: Option<i32>,
    scroll_hover: bool,
    focus: Option<nav::FocusKey>,
    /// Show the focus ring (after keyboard use; hidden again by mouse clicks).
    focus_visible: bool,
    high_contrast: bool,
    confirm: Option<ConfirmKind>,
    confirm_rect: RECT,
    service: service::ServiceView,
    dict: dict::DictView,
    ipc_tx: Sender<service::Outcome>,
    ipc_rx: Receiver<service::Outcome>,
    /// Snapshot rendering: never talk to the server.
    offline: bool,
    font_btn_rect: RECT,
    accent_btn_rect: RECT,
    /// A (hidden) system caret exists for the search box.
    sys_caret: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PickerDrag {
    SatVal,
    Hue,
}

impl AppState {
    fn new(config: ImeConfig, server_connected: bool) -> Self {
        let status_note = if server_connected {
            "改动会立即生效".to_owned()
        } else {
            "改动会自动保存".to_owned()
        };
        let cached_update = UpdateState::load_from(&default_update_state_path());
        let cached_rel = cached_update.available_update().cloned();
        let initial_phase = if cached_rel.is_some() {
            UpdatePhase::Available
        } else {
            UpdatePhase::Idle
        };
        let update_shared = Arc::new(Mutex::new(UpdateShared {
            phase: initial_phase,
            latest: cached_rel,
            pending_open_modal: false,
            pending_close_window: false,
            status_override: None,
        }));
        let (ipc_tx, ipc_rx) = channel();
        Self {
            hwnd: HWND::default(),
            config,
            config_path: ImeConfig::default_config_path(),
            fonts: build_font_catalog(),
            server_connected,
            status_note,
            hit_regions: Vec::new(),
            hovered: None,
            tracking_mouse: false,
            last_dark_titlebar: None,
            font_picker_open: false,
            font_cjk_only: true,
            font_search: String::new(),
            font_scroll: 0,
            font_cursor: 0,
            font_picker_rect: RECT::default(),
            scrollbar_track_rect: RECT::default(),
            font_visible_rows: 10,
            font_total_items: 0,
            dragging_scrollbar: false,
            color_picker_open: false,
            picker_hsv: (0.0, 0.0, 1.0),
            picker_original: String::new(),
            picker_drag: None,
            picker_rect: RECT::default(),
            picker_sv_rect: RECT::default(),
            picker_hue_rect: RECT::default(),
            picker_hex: String::new(),
            picker_hex_typing: false,
            picker_dirty: false,
            picker_changed: false,
            update_modal_open: false,
            update_modal_rect: RECT::default(),
            update_shared,
            page: Page::Appearance,
            scroll: [0; 4],
            content_h: 0,
            viewport: RECT::default(),
            scale: 1.0,
            dpi: 96,
            main_track: RECT::default(),
            main_thumb: RECT::default(),
            main_drag: None,
            scroll_hover: false,
            focus: None,
            focus_visible: false,
            high_contrast: false,
            confirm: None,
            confirm_rect: RECT::default(),
            service: service::ServiceView::default(),
            dict: dict::DictView::default(),
            ipc_tx,
            ipc_rx,
            offline: false,
            font_btn_rect: RECT::default(),
            accent_btn_rect: RECT::default(),
            sys_caret: false,
        }
    }

    fn update_snapshot(&self) -> (UpdatePhase, Option<ReleaseInfo>) {
        let guard = self.update_shared.lock().unwrap();
        (guard.phase.clone(), guard.latest.clone())
    }

    fn start_background_check(&mut self, open_modal_if_found: bool) {
        {
            let mut guard = self.update_shared.lock().unwrap();
            if matches!(guard.phase, UpdatePhase::Checking) || guard.phase.is_busy_installing() {
                if open_modal_if_found && guard.latest.is_some() {
                    self.update_modal_open = true;
                }
                return;
            }
            guard.phase = UpdatePhase::Checking;
            guard.status_override = Some("正在检查更新…".to_owned());
        }
        self.status_note = "正在检查更新…".to_owned();
        if !self.hwnd.0.is_null() {
            unsafe {
                let _ = InvalidateRect(Some(self.hwnd), None, false);
            }
        }
        let shared = Arc::clone(&self.update_shared);
        let hwnd_raw = self.hwnd.0 as isize;
        std::thread::spawn(move || {
            let state_path = default_update_state_path();
            let res = check_for_update_and_save(&state_path);
            {
                let mut guard = shared.lock().unwrap();
                match res {
                    Ok((new_state, is_newer)) => {
                        if is_newer {
                            guard.latest = new_state.available_update().cloned();
                            guard.phase = UpdatePhase::Available;
                            if let Some(ref rel) = guard.latest {
                                guard.status_override =
                                    Some(format!("发现新版本 v{}（当前 v{}）", rel.version, CURRENT_VERSION));
                            }
                            if open_modal_if_found {
                                guard.pending_open_modal = true;
                            }
                        } else {
                            guard.latest = None;
                            guard.phase = UpdatePhase::UpToDate;
                            guard.status_override =
                                Some(format!("已经是最新版 v{CURRENT_VERSION}"));
                        }
                    }
                    Err(err) => {
                        guard.phase = UpdatePhase::Error(err.clone());
                        guard.status_override = Some(format!("检查更新失败：{err}"));
                    }
                }
            }
            post_update_event(hwnd_raw);
        });
    }

    fn start_background_install(&mut self) {
        let Some(rel) = self.update_shared.lock().unwrap().latest.clone() else {
            return;
        };
        {
            let mut guard = self.update_shared.lock().unwrap();
            if guard.phase.is_busy_installing() {
                return;
            }
            guard.phase = UpdatePhase::Downloading {
                downloaded: 0,
                total: rel.windows_zip_size,
            };
            guard.status_override = Some(format!("正在下载 Pyn v{}…", rel.version));
        }
        self.status_note = format!("正在下载 Pyn v{}…", rel.version);
        if !self.hwnd.0.is_null() {
            unsafe {
                let _ = InvalidateRect(Some(self.hwnd), None, false);
            }
        }
        let shared = Arc::clone(&self.update_shared);
        let hwnd_raw = self.hwnd.0 as isize;
        std::thread::spawn(move || {
            let mut last_notify = Instant::now();
            let shared_dl = Arc::clone(&shared);
            let shared_ver = Arc::clone(&shared);
            let res = download_and_prepare_update(
                &rel,
                |downloaded, total| {
                    let should_notify = downloaded == 0
                        || (total > 0 && downloaded >= total)
                        || last_notify.elapsed().as_millis() >= 120;
                    if should_notify {
                        last_notify = Instant::now();
                        {
                            let mut guard = shared_dl.lock().unwrap();
                            guard.phase = UpdatePhase::Downloading { downloaded, total };
                        }
                        post_update_event(hwnd_raw);
                    }
                },
                || {
                    {
                        let mut guard = shared_ver.lock().unwrap();
                        guard.phase = UpdatePhase::Verifying;
                        guard.status_override = Some("正在校验安装包…".to_owned());
                    }
                    post_update_event(hwnd_raw);
                },
            );
            match res {
                Ok(zip_path) => {
                    {
                        let mut guard = shared.lock().unwrap();
                        guard.phase = UpdatePhase::Launching;
                        guard.status_override = Some("正在启动安装程序…".to_owned());
                    }
                    post_update_event(hwnd_raw);
                    let install_dir =
                        resolve_install_dir(std::env::current_exe().ok().as_deref());
                    match launch_update_installer(
                        &zip_path,
                        &rel.version,
                        &install_dir,
                        std::process::id(),
                    ) {
                        Ok(()) => {
                            let mut guard = shared.lock().unwrap();
                            guard.pending_close_window = true;
                        }
                        Err(err) => {
                            let mut guard = shared.lock().unwrap();
                            guard.phase = UpdatePhase::Error(err.clone());
                            guard.status_override = Some(err);
                        }
                    }
                }
                Err(err) => {
                    let mut guard = shared.lock().unwrap();
                    guard.phase = UpdatePhase::Error(err.clone());
                    guard.status_override = Some(err);
                }
            }
            post_update_event(hwnd_raw);
        });
    }

    fn effective_font_name(&self) -> &str {
        let t = self.config.font_family.trim();
        if t.is_empty() {
            &self.fonts.auto_detected
        } else {
            t
        }
    }

    fn filtered_font_items(&self) -> Vec<(String, String, bool)> {
        let q = self.font_search.trim().to_lowercase();
        let cur = self.config.font_family.trim();
        let matches_q = |text: &str, val: &str| -> bool {
            q.is_empty()
                || text.to_lowercase().contains(&q)
                || val.to_lowercase().contains(&q)
        };
        let mut out = Vec::new();
        let auto_label = format!("自动（{}）", self.fonts.auto_detected);
        if matches_q(&auto_label, "") {
            out.push((auto_label, String::new(), cur.is_empty()));
        }
        for name in &self.fonts.curated {
            if matches_q(name, name) {
                out.push((name.clone(), name.clone(), cur == name));
            }
        }
        for name in &self.fonts.cjk_others {
            if matches_q(name, name) {
                out.push((name.clone(), name.clone(), cur == name));
            }
        }
        if !self.font_cjk_only {
            for name in &self.fonts.all_others {
                if matches_q(name, name) {
                    out.push((name.clone(), name.clone(), cur == name));
                }
            }
        }
        out
    }

    fn open_font_picker(&mut self) {
        self.font_picker_open = true;
        self.font_search.clear();
        let cur = self.config.font_family.trim();
        if !cur.is_empty() && self.fonts.all_others.iter().any(|n| n == cur) {
            self.font_cjk_only = false;
        }
        let items = self.filtered_font_items();
        self.font_total_items = items.len();
        let vis = self.font_visible_rows.max(1);
        let max_scroll = items.len().saturating_sub(vis);
        self.font_scroll = items
            .iter()
            .position(|it| it.2)
            .map(|idx| {
                if idx >= vis {
                    idx.saturating_sub(2).min(max_scroll)
                } else {
                    0
                }
            })
            .unwrap_or(0);
        self.font_cursor = items.iter().position(|it| it.2).unwrap_or(0);
    }

    fn open_color_picker(&mut self) {
        self.font_picker_open = false;
        self.dragging_scrollbar = false;
        self.color_picker_open = true;
        self.picker_original = self.config.accent_color.clone();
        let start = self
            .config
            .accent_rgb()
            .or_else(|| parse_hex_color(ACCENT_PRESETS[0].1))
            .unwrap_or((0x25, 0x63, 0xEB));
        self.picker_hsv = rgb_to_hsv(start);
        self.picker_drag = None;
        self.picker_hex.clear();
        self.picker_hex_typing = false;
        self.picker_dirty = false;
        self.picker_changed = false;
        self.hovered = None;
    }

    fn picker_color(&self) -> (u8, u8, u8) {
        let (h, s, v) = self.picker_hsv;
        hsv_to_rgb(h, s, v)
    }

    /// Updates the in-memory accent so the preview stage repaints live; persisting waits for
    /// mouse-up / confirm to avoid rewriting config.json on every mouse move.
    fn picker_apply_live(&mut self) {
        let hex = format_hex_color(self.picker_color());
        if self.config.accent_color != hex {
            self.config.accent_color = hex;
            self.picker_dirty = true;
            self.picker_changed = true;
        }
    }

    fn picker_drag_to(&mut self, x: i32, y: i32) {
        match self.picker_drag {
            Some(PickerDrag::SatVal) => {
                let r = self.picker_sv_rect;
                let fw = (r.right - r.left).max(1) as f32;
                let fh = (r.bottom - r.top).max(1) as f32;
                self.picker_hsv.1 = ((x - r.left) as f32 / fw).clamp(0.0, 1.0);
                self.picker_hsv.2 = 1.0 - ((y - r.top) as f32 / fh).clamp(0.0, 1.0);
            }
            Some(PickerDrag::Hue) => {
                let r = self.picker_hue_rect;
                let fw = (r.right - r.left).max(1) as f32;
                self.picker_hsv.0 = ((x - r.left) as f32 / fw).clamp(0.0, 1.0) * 360.0;
            }
            None => return,
        }
        self.picker_hex_typing = false;
        self.picker_apply_live();
    }

    fn picker_flush(&mut self) {
        if self.picker_dirty {
            self.picker_dirty = false;
            self.persist_and_push();
        }
    }

    fn close_color_picker(&mut self, commit: bool) {
        if commit {
            self.picker_flush();
        } else {
            self.config.accent_color = self.picker_original.clone();
            if self.picker_changed {
                self.picker_dirty = false;
                self.persist_and_push();
            }
        }
        self.color_picker_open = false;
        self.picker_drag = None;
        self.picker_hex_typing = false;
        self.hovered = None;
    }

    fn picker_type_hex(&mut self, ch: char) {
        if !self.picker_hex_typing {
            self.picker_hex_typing = true;
            self.picker_hex = if ch == '\u{8}' {
                format_hex_color(self.picker_color())[1..].to_owned()
            } else {
                String::new()
            };
        }
        if ch == '\u{8}' {
            self.picker_hex.pop();
        } else if ch.is_ascii_hexdigit() && self.picker_hex.len() < 6 {
            self.picker_hex.push(ch.to_ascii_uppercase());
        } else {
            return;
        }
        if self.picker_hex.len() == 6 {
            if let Some(c) = parse_hex_color(&self.picker_hex) {
                self.picker_hsv = rgb_to_hsv(c);
                self.picker_apply_live();
            }
        }
    }

    fn persist_and_push(&mut self) {
        self.config = self.config.clone().normalized();
        let save_res = self.config.save_atomic(&self.config_path);
        let push = if self.offline {
            Err(service::Failure::NotRunning)
        } else {
            service::request(
                &IpcRequest::SetConfig {
                    config: self.config.clone(),
                },
                service::CONFIG_TIMEOUT,
            )
        };
        self.status_note = match (&push, &save_res) {
            (Ok(IpcResponse::Config { .. }), _) => "已保存，立即生效".to_owned(),
            (_, Err(err)) => format!("保存失败：{err}"),
            (Err(service::Failure::NotRunning), Ok(())) => "已保存，服务启动后生效".to_owned(),
            (Err(service::Failure::Loading), Ok(())) => "已保存，服务加载完就会生效".to_owned(),
            (Err(service::Failure::TimedOut), Ok(())) => "已保存，但服务没有响应".to_owned(),
            (Err(service::Failure::Server(msg)), Ok(())) => {
                format!("已保存，但没能同步到服务：{msg}")
            }
            (Err(service::Failure::Unsupported) | Ok(_), Ok(())) => "已保存".to_owned(),
        };
        let up = !matches!(push, Err(service::Failure::NotRunning));
        if up != self.server_connected || up != self.service.is_up() {
            // Let the next poll tick refresh the service status right away.
            self.service.last_ping = None;
        }
        self.server_connected = up;
        sync_titlebar_theme(
            self.hwnd,
            self.config.theme,
            self.high_contrast,
            &mut self.last_dark_titlebar,
        );
        if !self.hwnd.0.is_null() {
            unsafe {
                let _ = InvalidateRect(Some(self.hwnd), None, false);
            }
        }
    }
}

#[cfg(target_pointer_width = "64")]
unsafe fn get_window_user_data(hwnd: HWND) -> isize {
    windows::Win32::UI::WindowsAndMessaging::GetWindowLongPtrW(hwnd, GWLP_USERDATA)
}

#[cfg(target_pointer_width = "32")]
unsafe fn get_window_user_data(hwnd: HWND) -> isize {
    windows::Win32::UI::WindowsAndMessaging::GetWindowLongW(hwnd, GWLP_USERDATA) as isize
}

#[cfg(target_pointer_width = "64")]
unsafe fn set_window_user_data(hwnd: HWND, value: isize) {
    windows::Win32::UI::WindowsAndMessaging::SetWindowLongPtrW(hwnd, GWLP_USERDATA, value);
}

#[cfg(target_pointer_width = "32")]
unsafe fn set_window_user_data(hwnd: HWND, value: isize) {
    windows::Win32::UI::WindowsAndMessaging::SetWindowLongW(hwnd, GWLP_USERDATA, value as i32);
}

fn sync_titlebar_theme(hwnd: HWND, theme: ThemeMode, high_contrast: bool, last: &mut Option<bool>) {
    if hwnd.0.is_null() {
        return;
    }
    // Contrast themes paint the caption with system colors themselves.
    let dark = !high_contrast && !resolve_is_light(theme);
    if *last == Some(dark) {
        return;
    }
    let dark_val: BOOL = BOOL::from(dark);
    unsafe {
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_USE_IMMERSIVE_DARK_MODE,
            (&dark_val as *const BOOL).cast(),
            std::mem::size_of_val(&dark_val) as u32,
        );
    }
    *last = Some(dark);
}

fn load_initial_config(offline: bool) -> (ImeConfig, bool) {
    if !offline {
        if let Ok(IpcResponse::Config { config, .. }) =
            service::request(&IpcRequest::GetConfig, service::CONFIG_TIMEOUT)
        {
            return (config.normalized(), true);
        }
    }
    (ImeConfig::load_from(&ImeConfig::default_config_path()), false)
}

unsafe fn create_font(face_name: &str, height: i32, weight: i32) -> HFONT {
    let face = to_wide_null(face_name);
    CreateFontW(
        -height,
        0,
        0,
        0,
        weight,
        0,
        0,
        0,
        DEFAULT_CHARSET,
        OUT_DEFAULT_PRECIS,
        CLIP_DEFAULT_PRECIS,
        CLEARTYPE_QUALITY,
        (DEFAULT_PITCH.0 as u32) | (FF_SWISS.0 as u32),
        PCWSTR(face.as_ptr()),
    )
}

unsafe fn text_width(hdc: HDC, text: &str) -> i32 {
    if text.is_empty() {
        return 0;
    }
    let w: Vec<u16> = text.encode_utf16().collect();
    let mut sz = SIZE::default();
    if GetTextExtentPoint32W(hdc, &w, &mut sz).as_bool() {
        sz.cx
    } else {
        0
    }
}

unsafe fn draw_text(hdc: HDC, text: &str, rc: RECT, color: Rgb, flags: DRAW_TEXT_FORMAT) {
    if rc.right <= rc.left || rc.bottom <= rc.top || text.is_empty() {
        return;
    }
    SetTextColor(hdc, color.to_colorref());
    let mut utf16: Vec<u16> = text.encode_utf16().collect();
    let mut r = rc;
    DrawTextW(hdc, &mut utf16, &mut r, flags);
}

#[inline]
fn blend_over(dst: u32, r: f32, g: f32, b: f32, alpha: f32) -> u32 {
    let a = alpha.clamp(0.0, 1.0);
    if a <= 0.001 {
        return dst;
    }
    if a >= 0.999 {
        let rr = r.round().clamp(0.0, 255.0) as u32;
        let gg = g.round().clamp(0.0, 255.0) as u32;
        let bb = b.round().clamp(0.0, 255.0) as u32;
        return 0xFF00_0000 | (rr << 16) | (gg << 8) | bb;
    }
    let dr = ((dst >> 16) & 0xFF) as f32;
    let dg = ((dst >> 8) & 0xFF) as f32;
    let db = (dst & 0xFF) as f32;
    let inv = 1.0 - a;
    let rr = (r * a + dr * inv).round().clamp(0.0, 255.0) as u32;
    let gg = (g * a + dg * inv).round().clamp(0.0, 255.0) as u32;
    let bb = (b * a + db * inv).round().clamp(0.0, 255.0) as u32;
    0xFF00_0000 | (rr << 16) | (gg << 8) | bb
}

#[allow(clippy::too_many_arguments)]
fn fill_rect_px(
    pixels: &mut [u32],
    buf_w: i32,
    buf_h: i32,
    x0: i32,
    y0: i32,
    x1: i32,
    y1: i32,
    color: Rgb,
) {
    let min_x = x0.max(0);
    let max_x = x1.min(buf_w);
    let min_y = y0.max(0);
    let max_y = y1.min(buf_h);
    if max_x <= min_x || max_y <= min_y {
        return;
    }
    let bgra = color.to_bgra();
    for y in min_y..max_y {
        let row = (y * buf_w) as usize;
        pixels[row + min_x as usize..row + max_x as usize].fill(bgra);
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_aa_rounded_rect(
    pixels: &mut [u32],
    buf_w: i32,
    buf_h: i32,
    x0: i32,
    y0: i32,
    x1: i32,
    y1: i32,
    radius: f32,
    fill: Rgb,
    border: Option<Rgb>,
) {
    if x1 <= x0 || y1 <= y0 || buf_w <= 0 || buf_h <= 0 {
        return;
    }
    let fx0 = x0 as f32;
    let fy0 = y0 as f32;
    let fx1 = x1 as f32;
    let fy1 = y1 as f32;
    let cx = (fx0 + fx1) * 0.5;
    let cy = (fy0 + fy1) * 0.5;
    let hw = (fx1 - fx0) * 0.5;
    let hh = (fy1 - fy0) * 0.5;
    let r = radius.min(hw).min(hh).max(0.0);
    let bx = (hw - r).max(0.0);
    let by = (hh - r).max(0.0);

    let min_x = (x0 - 1).max(0);
    let max_x = (x1 + 1).min(buf_w);
    let min_y = (y0 - 1).max(0);
    let max_y = (y1 + 1).min(buf_h);

    for py in min_y..max_y {
        let dy = (py as f32 + 0.5 - cy).abs() - by;
        let row_off = (py * buf_w) as usize;
        for px in min_x..max_x {
            let dx = (px as f32 + 0.5 - cx).abs() - bx;
            let qx = dx.max(0.0);
            let qy = dy.max(0.0);
            let sd = (qx * qx + qy * qy).sqrt() + dx.max(dy).min(0.0) - r;
            let outer_cov = (0.5 - sd).clamp(0.0, 1.0);
            if outer_cov <= 0.001 {
                continue;
            }
            let idx = row_off + px as usize;
            if let Some(bc) = border {
                let inner_cov = (-0.5 - sd).clamp(0.0, 1.0);
                let border_cov = (outer_cov - inner_cov).max(0.0);
                let inv_outer = 1.0 / outer_cov;
                let sr = (fill.0 as f32 * inner_cov + bc.0 as f32 * border_cov) * inv_outer;
                let sg = (fill.1 as f32 * inner_cov + bc.1 as f32 * border_cov) * inv_outer;
                let sb = (fill.2 as f32 * inner_cov + bc.2 as f32 * border_cov) * inv_outer;
                pixels[idx] = blend_over(pixels[idx], sr, sg, sb, outer_cov);
            } else {
                pixels[idx] = blend_over(
                    pixels[idx],
                    fill.0 as f32,
                    fill.1 as f32,
                    fill.2 as f32,
                    outer_cov,
                );
            }
        }
    }
}

fn draw_aa_circle(
    pixels: &mut [u32],
    buf_w: i32,
    buf_h: i32,
    cx: f32,
    cy: f32,
    radius: f32,
    fill: Rgb,
) {
    let min_x = ((cx - radius - 1.5).floor() as i32).max(0);
    let max_x = ((cx + radius + 1.5).ceil() as i32).min(buf_w);
    let min_y = ((cy - radius - 1.5).floor() as i32).max(0);
    let max_y = ((cy + radius + 1.5).ceil() as i32).min(buf_h);
    for py in min_y..max_y {
        let dy = py as f32 + 0.5 - cy;
        let row_off = (py * buf_w) as usize;
        for px in min_x..max_x {
            let dx = px as f32 + 0.5 - cx;
            let dist = (dx * dx + dy * dy).sqrt() - radius;
            let cov = (0.5 - dist).clamp(0.0, 1.0);
            if cov > 0.001 {
                let idx = row_off + px as usize;
                pixels[idx] = blend_over(pixels[idx], fill.0 as f32, fill.1 as f32, fill.2 as f32, cov);
            }
        }
    }
}

struct UiFonts {
    title: HFONT,
    section: HFONT,
    body: HFONT,
    body_med: HFONT,
    small: HFONT,
}

impl UiFonts {
    unsafe fn create(face: &str, px: &impl Fn(i32) -> i32) -> Self {
        Self {
            title: create_font(face, px(18), 500),
            section: create_font(face, px(12), 500),
            body: create_font(face, px(13), 400),
            body_med: create_font(face, px(13), 400),
            small: create_font(face, px(12), 400),
        }
    }

    unsafe fn destroy(self) {
        let _ = DeleteObject(self.title.into());
        let _ = DeleteObject(self.section.into());
        let _ = DeleteObject(self.body.into());
        let _ = DeleteObject(self.body_med.into());
        let _ = DeleteObject(self.small.into());
    }
}

struct PendingLabel {
    text: String,
    rc: RECT,
    color: Rgb,
    font: HFONT,
    flags: DRAW_TEXT_FORMAT,
}


fn hsv_to_rgb(h: f32, s: f32, v: f32) -> (u8, u8, u8) {
    let h6 = h.rem_euclid(360.0) / 60.0;
    let c = v * s;
    let x = c * (1.0 - ((h6 % 2.0) - 1.0).abs());
    let (r, g, b) = match h6 as i32 {
        0 => (c, x, 0.0),
        1 => (x, c, 0.0),
        2 => (0.0, c, x),
        3 => (0.0, x, c),
        4 => (x, 0.0, c),
        _ => (c, 0.0, x),
    };
    let m = v - c;
    let to = |f: f32| ((f + m) * 255.0).round().clamp(0.0, 255.0) as u8;
    (to(r), to(g), to(b))
}

fn rgb_to_hsv(c: (u8, u8, u8)) -> (f32, f32, f32) {
    let (r, g, b) = (c.0 as f32 / 255.0, c.1 as f32 / 255.0, c.2 as f32 / 255.0);
    let max = r.max(g).max(b);
    let min = r.min(g).min(b);
    let d = max - min;
    let h = if d <= f32::EPSILON {
        0.0
    } else if max == r {
        60.0 * ((g - b) / d).rem_euclid(6.0)
    } else if max == g {
        60.0 * ((b - r) / d + 2.0)
    } else {
        60.0 * ((r - g) / d + 4.0)
    };
    let s = if max <= f32::EPSILON { 0.0 } else { d / max };
    (h, s, max)
}

/// Anti-aliased rounded-rect fill whose color varies per pixel; `color_at(u, v)` gets 0..1 coords.
fn fill_gradient_rounded_rect(
    pixels: &mut [u32],
    buf_w: i32,
    buf_h: i32,
    rc: RECT,
    radius: f32,
    color_at: impl Fn(f32, f32) -> (u8, u8, u8),
) {
    let (x0, y0, x1, y1) = (rc.left as f32, rc.top as f32, rc.right as f32, rc.bottom as f32);
    let (cx, cy) = ((x0 + x1) * 0.5, (y0 + y1) * 0.5);
    let r = radius.min((x1 - x0) * 0.5).min((y1 - y0) * 0.5);
    let (hx, hy) = ((x1 - x0) * 0.5 - r, (y1 - y0) * 0.5 - r);
    let (fw, fh) = ((x1 - x0 - 1.0).max(1.0), (y1 - y0 - 1.0).max(1.0));
    for py in rc.top.max(0)..rc.bottom.min(buf_h) {
        let fy = py as f32 + 0.5;
        let row = (py * buf_w) as usize;
        for px in rc.left.max(0)..rc.right.min(buf_w) {
            let fx = px as f32 + 0.5;
            let qx = (fx - cx).abs() - hx;
            let qy = (fy - cy).abs() - hy;
            let outside = (qx.max(0.0).powi(2) + qy.max(0.0).powi(2)).sqrt();
            let dist = outside + qx.max(qy).min(0.0) - r;
            let cov = (0.5 - dist).clamp(0.0, 1.0);
            if cov > 0.001 {
                let (cr, cg, cb) = color_at((fx - 0.5 - x0) / fw, (fy - 0.5 - y0) / fh);
                let idx = row + px as usize;
                pixels[idx] = blend_over(pixels[idx], cr as f32, cg as f32, cb as f32, cov);
            }
        }
    }
}

fn draw_picker_thumb(pixels: &mut [u32], w: i32, h: i32, cx: f32, cy: f32, scale: f32, fill: Rgb) {
    draw_aa_circle(pixels, w, h, cx, cy, 8.5 * scale, Rgb(0x26, 0x26, 0x26));
    draw_aa_circle(pixels, w, h, cx, cy, 7.5 * scale, Rgb(0xFF, 0xFF, 0xFF));
    draw_aa_circle(pixels, w, h, cx, cy, 5.5 * scale, fill);
}

fn post_update_event(hwnd_raw: isize) {
    if hwnd_raw != 0 {
        unsafe {
            let _ = PostMessageW(
                Some(HWND(hwnd_raw as *mut core::ffi::c_void)),
                WM_APP_UPDATE_EVENT,
                WPARAM(0),
                LPARAM(0),
            );
        }
    }
}

fn open_url_in_browser(url: &str) {
    let op = to_wide_null("open");
    let target = to_wide_null(url);
    unsafe {
        let _ = ShellExecuteW(
            None,
            PCWSTR(op.as_ptr()),
            PCWSTR(target.as_ptr()),
            PCWSTR::null(),
            PCWSTR::null(),
            SW_SHOW,
        );
    }
}

fn format_release_notes_preview(body: &str) -> String {
    let mut lines: Vec<String> = Vec::new();
    for raw in body.replace("\r\n", "\n").lines() {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        let cleaned = trimmed
            .trim_start_matches('#')
            .trim()
            .strip_prefix("- ")
            .or_else(|| trimmed.trim_start_matches('#').trim().strip_prefix("* "))
            .map(|s| format!("• {s}"))
            .unwrap_or_else(|| trimmed.trim_start_matches('#').trim().to_owned());
        if !cleaned.is_empty() {
            lines.push(cleaned);
        }
        if lines.len() >= 6 {
            break;
        }
    }
    if lines.is_empty() {
        "更新内容可以在「详情」里查看。".to_owned()
    } else {
        lines.join("\n")
    }
}

fn dim_backdrop(pixels: &mut [u32], buf_w: i32, buf_h: i32, alpha: f32) {
    let total = (buf_w.max(0) as usize).saturating_mul(buf_h.max(0) as usize);
    for px_val in pixels.iter_mut().take(total) {
        *px_val = blend_over(*px_val, 0.0, 0.0, 0.0, alpha);
    }
}

#[allow(clippy::too_many_arguments)]
unsafe fn draw_update_modal(
    mem_dc: HDC,
    pixels: &mut [u32],
    w: i32,
    h: i32,
    scale: f32,
    pal: &SettingsPalette,
    fonts: &UiFonts,
    state: &mut AppState,
    px: &impl Fn(i32) -> i32,
) {
    state.hit_regions.clear();
    let is_light = resolve_is_light(state.config.theme);
    dim_backdrop(pixels, w, h, if is_light { 0.34 } else { 0.56 });

    let (phase, latest_opt) = state.update_snapshot();
    let rel = latest_opt.unwrap_or(ReleaseInfo {
        tag_name: format!("v{CURRENT_VERSION}"),
        version: CURRENT_VERSION.to_owned(),
        name: format!("Pyn {CURRENT_VERSION}"),
        body: String::new(),
        html_url: RELEASES_PAGE_URL.to_owned(),
        windows_zip_url: None,
        windows_zip_name: None,
        windows_zip_size: 0,
        sha256sums_url: None,
    });

    let modal_w = px(468);
    let modal_h = px(326);
    let mx0 = (w - modal_w) / 2;
    let my0 = (h - modal_h) / 2;
    let mx1 = mx0 + modal_w;
    let my1 = my0 + modal_h;
    state.update_modal_rect = RECT {
        left: mx0,
        top: my0,
        right: mx1,
        bottom: my1,
    };

    let r_card = 12.0 * scale;
    let r_inner = 8.0 * scale;
    let r_ctrl = 6.0 * scale;
    draw_aa_rounded_rect(
        pixels,
        w,
        h,
        mx0,
        my0,
        mx1,
        my1,
        r_card,
        pal.card_bg,
        Some(pal.card_border),
    );

    let pad_x = px(20);
    let pad_top = px(18);
    let title_rc = RECT {
        left: mx0 + pad_x,
        top: my0 + pad_top,
        right: mx1 - pad_x,
        bottom: my0 + pad_top + px(24),
    };
    let sub_rc = RECT {
        left: mx0 + pad_x,
        top: title_rc.bottom + px(2),
        right: mx1 - pad_x,
        bottom: title_rc.bottom + px(20),
    };

    let size_text = if rel.windows_zip_size > 0 {
        format!(
            " · 安装包 {:.1} MB",
            rel.windows_zip_size as f64 / (1024.0 * 1024.0)
        )
    } else {
        String::new()
    };
    let sub_text = format!(
        "当前版本 v{CURRENT_VERSION} → 最新版 v{}{size_text}",
        rel.version
    );

    let notes_x0 = mx0 + pad_x;
    let notes_y0 = sub_rc.bottom + px(12);
    let notes_x1 = mx1 - pad_x;
    let notes_y1 = notes_y0 + px(142);
    draw_aa_rounded_rect(
        pixels,
        w,
        h,
        notes_x0,
        notes_y0,
        notes_x1,
        notes_y1,
        r_inner,
        pal.stage_bg,
        Some(pal.card_border),
    );

    let status_y0 = notes_y1 + px(14);
    let status_y1 = status_y0 + px(38);
    let status_text_rc = RECT {
        left: mx0 + pad_x,
        top: status_y0,
        right: mx1 - pad_x,
        bottom: status_y0 + px(20),
    };
    let bar_y0 = status_y0 + px(24);
    let bar_y1 = bar_y0 + px(8);

    let status_msg: String;
    let mut status_col = pal.text_secondary;
    match &phase {
        UpdatePhase::Downloading { downloaded, total } => {
            let pct = if *total > 0 {
                ((*downloaded as f64 / *total as f64).clamp(0.0, 1.0) * 100.0).round() as u32
            } else {
                0
            };
            let dl_mb = *downloaded as f64 / (1024.0 * 1024.0);
            if *total > 0 {
                let tot_mb = *total as f64 / (1024.0 * 1024.0);
                status_msg = format!("正在下载安装包… {dl_mb:.1} / {tot_mb:.1} MB ({pct}%)");
            } else {
                status_msg = format!("正在下载安装包… {dl_mb:.1} MB");
            }
            status_col = pal.text_primary;
            draw_aa_rounded_rect(
                pixels,
                w,
                h,
                notes_x0,
                bar_y0,
                notes_x1,
                bar_y1,
                4.0 * scale,
                pal.seg_bg,
                Some(pal.seg_border),
            );
            let frac = if *total > 0 {
                (*downloaded as f32 / *total as f32).clamp(0.02, 1.0)
            } else {
                0.25
            };
            let fill_x1 = notes_x0 + (((notes_x1 - notes_x0) as f32) * frac).round() as i32;
            draw_aa_rounded_rect(
                pixels,
                w,
                h,
                notes_x0,
                bar_y0,
                fill_x1.max(notes_x0 + px(8)),
                bar_y1,
                4.0 * scale,
                pal.primary_bg,
                None,
            );
        }
        UpdatePhase::Verifying => {
            status_msg = "正在校验安装包…".to_owned();
            status_col = pal.text_primary;
            draw_aa_rounded_rect(
                pixels,
                w,
                h,
                notes_x0,
                bar_y0,
                notes_x1,
                bar_y1,
                4.0 * scale,
                pal.primary_bg,
                None,
            );
        }
        UpdatePhase::Launching => {
            status_msg = "正在启动安装程序…".to_owned();
            status_col = pal.status_ok;
            draw_aa_rounded_rect(
                pixels,
                w,
                h,
                notes_x0,
                bar_y0,
                notes_x1,
                bar_y1,
                4.0 * scale,
                pal.status_ok,
                None,
            );
        }
        UpdatePhase::Error(err) => {
            status_msg = format!("更新失败：{err}");
            status_col = pal.status_warn;
        }
        _ => {
            status_msg = "点「立即更新」会自动下载并安装。".to_owned();
        }
    }

    let busy = phase.is_busy_installing();
    let btn_h = px(30);
    let btn_y1 = my1 - px(18);
    let btn_y0 = btn_y1 - btn_h;
    let gap = px(8);

    let dismiss_rc = RECT {
        left: notes_x0,
        top: btn_y0,
        right: notes_x0 + px(88),
        bottom: btn_y1,
    };
    let release_rc = RECT {
        left: dismiss_rc.right + gap,
        top: btn_y0,
        right: dismiss_rc.right + gap + px(68),
        bottom: btn_y1,
    };
    let install_rc = RECT {
        left: notes_x1 - px(92),
        top: btn_y0,
        right: notes_x1,
        bottom: btn_y1,
    };
    let later_rc = RECT {
        left: install_rc.left - gap - px(64),
        top: btn_y0,
        right: install_rc.left - gap,
        bottom: btn_y1,
    };

    let mut draw_modal_btn = |pixels: &mut [u32], rc: RECT, action: ControlAction, primary: bool, enabled: bool| {
        let hov = enabled && state.hovered == Some(action);
        let (bg, border) = if primary {
            (
                if !enabled {
                    pal.seg_bg
                } else if hov {
                    pal.primary_hover_bg
                } else {
                    pal.primary_bg
                },
                None,
            )
        } else {
            (
                if hov { pal.btn_hover_bg } else { pal.btn_bg },
                Some(pal.btn_border),
            )
        };
        draw_aa_rounded_rect(
            pixels,
            w,
            h,
            rc.left,
            rc.top,
            rc.right,
            rc.bottom,
            r_ctrl,
            bg,
            border,
        );
        if enabled {
            state.hit_regions.push(HitRegion::new(rc, action));
        }
    };

    if !busy {
        draw_modal_btn(pixels, dismiss_rc, ControlAction::DismissUpdateVersion, false, true);
        draw_modal_btn(pixels, release_rc, ControlAction::OpenReleasePage, false, true);
        draw_modal_btn(pixels, later_rc, ControlAction::CloseUpdateModal, false, true);
    } else {
        draw_modal_btn(pixels, release_rc, ControlAction::OpenReleasePage, false, true);
    }
    let can_install = !busy && rel.windows_zip_url.is_some();
    draw_modal_btn(pixels, install_rc, ControlAction::StartUpdateInstall, true, can_install);

    let _ = GdiFlush();

    SelectObject(mem_dc, fonts.title.into());
    draw_text(
        mem_dc,
        &format!("发现新版本 Pyn v{}", rel.version),
        title_rc,
        pal.text_primary,
        DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX | DT_END_ELLIPSIS,
    );

    SelectObject(mem_dc, fonts.small.into());
    draw_text(
        mem_dc,
        &sub_text,
        sub_rc,
        pal.text_secondary,
        DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX | DT_END_ELLIPSIS,
    );

    SelectObject(mem_dc, fonts.small.into());
    let notes_text_rc = RECT {
        left: notes_x0 + px(12),
        top: notes_y0 + px(10),
        right: notes_x1 - px(12),
        bottom: notes_y1 - px(10),
    };
    draw_text(
        mem_dc,
        &format_release_notes_preview(&rel.body),
        notes_text_rc,
        pal.text_secondary,
        DT_LEFT | DT_WORDBREAK | DT_NOPREFIX | DT_END_ELLIPSIS,
    );

    SelectObject(mem_dc, fonts.small.into());
    draw_text(
        mem_dc,
        &status_msg,
        status_text_rc,
        status_col,
        DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX | DT_END_ELLIPSIS,
    );

    if !busy {
        draw_text(
            mem_dc,
            "跳过此版本",
            dismiss_rc,
            pal.text_secondary,
            DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
        );
        draw_text(
            mem_dc,
            "稍后",
            later_rc,
            pal.btn_fg,
            DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
        );
    }
    draw_text(
        mem_dc,
        "详情",
        release_rc,
        pal.btn_fg,
        DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
    );
    let install_label = match &phase {
        UpdatePhase::Downloading { .. } => "下载中…",
        UpdatePhase::Verifying => "校验中…",
        UpdatePhase::Launching => "安装中…",
        _ => "立即更新",
    };
    draw_text(
        mem_dc,
        install_label,
        install_rc,
        if can_install { pal.primary_fg } else { pal.text_muted },
        DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
    );
    let _ = status_y1;
}

#[allow(clippy::too_many_arguments)]
unsafe fn draw_color_picker_popover(
    mem_dc: HDC,
    pixels: &mut [u32],
    w: i32,
    h: i32,
    scale: f32,
    pal: &SettingsPalette,
    fonts: &UiFonts,
    anchor: RECT,
    state: &mut AppState,
    px: &impl Fn(i32) -> i32,
) {
    // The popover is modal: only its own controls (and the anchor button) stay clickable.
    let anchor_hit = state
        .hit_regions
        .iter()
        .find(|r| r.action == ControlAction::PickCustomAccent)
        .copied();
    state.hit_regions.clear();
    if let Some(hit) = anchor_hit {
        state.hit_regions.push(hit);
    }

    let pad = px(12);
    let sv_h = px(152);
    let hue_h = px(12);
    let foot_h = px(30);
    let gap = px(14);
    let pop_h = pad + sv_h + gap + hue_h + gap + foot_h + pad;
    let pop_right = anchor.right.min(w - px(8));
    let pop_left = (pop_right - px(268)).max(px(8));
    // Below the button, or above it when the window is too short there.
    let (area_top, area_bottom) = if state.viewport.bottom > state.viewport.top {
        (state.viewport.top, state.viewport.bottom)
    } else {
        (0, h)
    };
    let fits_below = anchor.bottom + px(6) + pop_h <= area_bottom - px(6);
    let pop_top = if fits_below || anchor.top - px(6) - pop_h < area_top + px(6) {
        (anchor.bottom + px(6)).min(h - px(8) - pop_h).max(px(8))
    } else {
        anchor.top - px(6) - pop_h
    };
    let pop_bottom = pop_top + pop_h;
    state.picker_rect = RECT {
        left: pop_left,
        top: pop_top,
        right: pop_right,
        bottom: pop_bottom,
    };
    let is_light = resolve_is_light(state.config.theme);
    let r_card = 10.0 * scale;
    let r_ctrl = 6.0 * scale;
    draw_aa_shadow(pixels, w, h, pop_left, pop_top, pop_right, pop_bottom, r_card, is_light);
    draw_aa_rounded_rect(
        pixels,
        w,
        h,
        pop_left,
        pop_top,
        pop_right,
        pop_bottom,
        r_card,
        pal.card_bg,
        Some(pal.btn_border),
    );

    let (hue, sat, val) = state.picker_hsv;
    let current = state.picker_color();

    // Saturation (x) / value (y) plane.
    let sv = RECT {
        left: pop_left + pad,
        top: pop_top + pad,
        right: pop_right - pad,
        bottom: pop_top + pad + sv_h,
    };
    fill_gradient_rounded_rect(pixels, w, h, sv, 7.0 * scale, |u, v| hsv_to_rgb(hue, u, 1.0 - v));
    state.picker_sv_rect = sv;

    // Hue rail.
    let hue_rc = RECT {
        left: sv.left,
        top: sv.bottom + gap,
        right: sv.right,
        bottom: sv.bottom + gap + hue_h,
    };
    fill_gradient_rounded_rect(pixels, w, h, hue_rc, hue_h as f32 * 0.5, |u, _| {
        hsv_to_rgb(u * 360.0, 1.0, 1.0)
    });
    state.picker_hue_rect = hue_rc;

    let sv_w = (sv.right - sv.left) as f32;
    let sv_hf = (sv.bottom - sv.top) as f32;
    draw_picker_thumb(
        pixels,
        w,
        h,
        sv.left as f32 + sat * sv_w,
        sv.top as f32 + (1.0 - val) * sv_hf,
        scale,
        Rgb::from(current),
    );
    draw_picker_thumb(
        pixels,
        w,
        h,
        hue_rc.left as f32 + (hue / 360.0).clamp(0.0, 1.0) * (hue_rc.right - hue_rc.left) as f32,
        (hue_rc.top + hue_rc.bottom) as f32 * 0.5,
        scale,
        Rgb::from(hsv_to_rgb(hue, 1.0, 1.0)),
    );
    state.hit_regions.push(HitRegion::new(
        RECT {
            left: sv.left - px(4),
            top: sv.top - px(4),
            right: sv.right + px(4),
            bottom: sv.bottom + px(4),
        },
        ControlAction::ColorPickerSatVal,
    ));
    state.hit_regions.push(HitRegion::new(
        RECT {
            left: hue_rc.left - px(6),
            top: hue_rc.top - px(7),
            right: hue_rc.right + px(6),
            bottom: hue_rc.bottom + px(7),
        },
        ControlAction::ColorPickerHue,
    ));

    // Footer: swatch · hex field · 取消 / 完成
    let fy = hue_rc.bottom + gap;
    let swatch = RECT {
        left: sv.left,
        top: fy,
        right: sv.left + foot_h,
        bottom: fy + foot_h,
    };
    draw_aa_rounded_rect(
        pixels,
        w,
        h,
        swatch.left,
        swatch.top,
        swatch.right,
        swatch.bottom,
        r_ctrl,
        Rgb::from(current),
        Some(pal.btn_border),
    );
    let hex_rc = RECT {
        left: swatch.right + px(8),
        top: fy,
        right: swatch.right + px(8) + px(90),
        bottom: fy + foot_h,
    };
    draw_aa_rounded_rect(
        pixels,
        w,
        h,
        hex_rc.left,
        hex_rc.top,
        hex_rc.right,
        hex_rc.bottom,
        r_ctrl,
        pal.seg_bg,
        Some(if state.picker_hex_typing { pal.text_primary } else { pal.seg_border }),
    );
    let done_rc = RECT {
        left: sv.right - px(52),
        top: fy,
        right: sv.right,
        bottom: fy + foot_h,
    };
    let cancel_rc = RECT {
        left: done_rc.left - px(6) - px(52),
        top: fy,
        right: done_rc.left - px(6),
        bottom: fy + foot_h,
    };
    let hov_cancel = state.hovered == Some(ControlAction::ColorPickerCancel);
    draw_aa_rounded_rect(
        pixels,
        w,
        h,
        cancel_rc.left,
        cancel_rc.top,
        cancel_rc.right,
        cancel_rc.bottom,
        r_ctrl,
        if hov_cancel { pal.btn_hover_bg } else { pal.btn_bg },
        Some(pal.btn_border),
    );
    let hov_done = state.hovered == Some(ControlAction::ColorPickerDone);
    draw_aa_rounded_rect(
        pixels,
        w,
        h,
        done_rc.left,
        done_rc.top,
        done_rc.right,
        done_rc.bottom,
        r_ctrl,
        if hov_done { pal.primary_hover_bg } else { pal.primary_bg },
        None,
    );
    state.hit_regions.push(HitRegion::new(cancel_rc, ControlAction::ColorPickerCancel));
    state.hit_regions.push(HitRegion::new(done_rc, ControlAction::ColorPickerDone));

    let _ = GdiFlush();
    let hex_text = if state.picker_hex_typing {
        format!("#{}", state.picker_hex)
    } else {
        format_hex_color(current)
    };
    let text_rc = RECT {
        left: hex_rc.left + px(10),
        top: hex_rc.top,
        right: hex_rc.right - px(6),
        bottom: hex_rc.bottom,
    };
    SelectObject(mem_dc, fonts.body.into());
    draw_text(
        mem_dc,
        &hex_text,
        text_rc,
        pal.text_primary,
        DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
    );
    if state.picker_hex_typing {
        let caret_x = text_rc.left + text_width(mem_dc, &hex_text) + px(1);
        fill_rect_px(
            pixels,
            w,
            h,
            caret_x,
            hex_rc.top + px(8),
            caret_x + px(1).max(1),
            hex_rc.bottom - px(8),
            pal.text_primary,
        );
    }
    SelectObject(mem_dc, fonts.small.into());
    draw_text(
        mem_dc,
        "取消",
        cancel_rc,
        pal.btn_fg,
        DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
    );
    draw_text(
        mem_dc,
        "完成",
        done_rc,
        pal.primary_fg,
        DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
    );
}

#[allow(clippy::too_many_arguments)]
fn draw_segmented_control(
    pixels: &mut [u32],
    buf_w: i32,
    buf_h: i32,
    outer_r: f32,
    inner_r: f32,
    pal: &SettingsPalette,
    font: HFONT,
    rect: RECT,
    opts: &[(&str, bool, ControlAction)],
    hovered: Option<ControlAction>,
    hits: &mut Vec<HitRegion>,
    labels: &mut Vec<PendingLabel>,
) {
    draw_aa_rounded_rect(
        pixels,
        buf_w,
        buf_h,
        rect.left,
        rect.top,
        rect.right,
        rect.bottom,
        outer_r,
        pal.seg_bg,
        Some(pal.seg_border),
    );
    let n = opts.len().max(1) as i32;
    let pad = 3;
    let inner_w = (rect.right - rect.left - pad * 2).max(n);
    let seg_w = inner_w / n;
    for (i, &(label, active, action)) in opts.iter().enumerate() {
        let sx0 = rect.left + pad + (i as i32) * seg_w;
        let sx1 = if i as i32 == n - 1 {
            rect.right - pad
        } else {
            sx0 + seg_w
        };
        let sy0 = rect.top + pad;
        let sy1 = rect.bottom - pad;
        if active {
            draw_aa_rounded_rect(
                pixels,
                buf_w,
                buf_h,
                sx0,
                sy0,
                sx1,
                sy1,
                inner_r,
                pal.seg_active_bg,
                Some(pal.btn_border),
            );
        } else if hovered == Some(action) {
            draw_aa_rounded_rect(
                pixels,
                buf_w,
                buf_h,
                sx0,
                sy0,
                sx1,
                sy1,
                inner_r,
                pal.seg_hover_bg,
                None,
            );
        }
        hits.push(HitRegion {
            active,
            ..HitRegion::new(
                RECT {
                    left: sx0,
                    top: rect.top,
                    right: sx1,
                    bottom: rect.bottom,
                },
                action,
            )
        });
        labels.push(PendingLabel {
            text: label.to_owned(),
            rc: RECT {
                left: sx0,
                top: sy0,
                right: sx1,
                bottom: sy1,
            },
            color: if active { pal.seg_active_fg } else { pal.text_secondary },
            font,
            flags: DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
        });
    }
}


#[allow(clippy::too_many_arguments)]
unsafe fn draw_candidate_preview_in_stage(
    mem_dc: HDC,
    pixels: &mut [u32],
    buf_w: i32,
    buf_h: i32,
    scale: f32,
    stage: RECT,
    cfg: &ImeConfig,
    font_face: &str,
    px: &impl Fn(i32) -> i32,
) {
    let cpal = candidate_preview_palette(cfg);
    let stage_h = stage.bottom - stage.top;
    let max_stage_w = (stage.right - stage.left - px(28)).max(px(180));
    let max_panel_h = (stage_h - px(14)).max(px(64));

    let base_sz = if cfg.layout == CandidateLayout::Vertical {
        cfg.font_size.clamp(12, 15)
    } else {
        cfg.font_size.clamp(12, 22)
    };
    let pre_sz = (base_sz - 1).max(12);
    let small_sz = (base_sz - 4).clamp(10, 14);
    let sel_weight = cfg.selected_weight.clamp(400, 700) as i32;

    let f_pre = create_font(font_face, px(pre_sz), 400);
    let f_cand = create_font(font_face, px(base_sz), 400);
    let f_cand_sel = create_font(font_face, px(base_sz), sel_weight);
    let f_idx = create_font("Segoe UI Variable Text", px(small_sz), 500);
    let f_badge = create_font(font_face, px(small_sz), 400);

    let sample_pool = [
        "谢谢", "写写", "斜斜", "歇歇", "泄泄", "械械", "邂邂", "屑屑", "蟹蟹",
    ];
    let page_count = cfg.page_size.clamp(3, sample_pool.len());

    let (header_pad_x, header_top, header_h, header_bot, row_pad_top, row_pad_bot, row_h, v_gap) =
        if cfg.layout == CandidateLayout::Vertical {
            (
                px(10),
                px(4),
                px((base_sz + 4).clamp(18, 20)),
                px(3),
                px(3),
                px(4),
                px((base_sz + 5).clamp(19, 21)),
                px(1),
            )
        } else {
            (
                px(11),
                px(5),
                px((base_sz + 6).max(21)),
                px(5),
                px(5),
                px(5),
                px((base_sz + 12).max(26)),
                px(2),
            )
        };
    let div_off = header_top + header_h + header_bot;
    let row_pad_x = px(6);
    let item_pad_x = px(8);
    let idx_gap = px(5);
    let item_gap = px(3);
    let badge_h = px((base_sz + 3).clamp(16, 22));
    let badge_gap = px(7);

    // Restored before the fonts are deleted (a font still selected into the DC would leak).
    let prev_font = SelectObject(mem_dc, f_pre.into());
    let preedit_str = "xiexie";
    let preedit_w = text_width(mem_dc, preedit_str);

    SelectObject(mem_dc, f_idx.into());
    let page_str = "1/3";
    let page_w = text_width(mem_dc, page_str);

    let mode_label = if cfg.default_chinese_punct { "中" } else { "中." };
    SelectObject(mem_dc, f_badge.into());
    let badge_w = (text_width(mem_dc, mode_label) + px(10)).max(px(21));

    let header_total_w =
        preedit_w + px(22) + page_w + badge_gap + badge_w + header_pad_x * 2;

    let mut samples: Vec<&str> = Vec::new();
    let mut idx_ws: Vec<i32> = Vec::new();
    let mut item_ws: Vec<i32> = Vec::new();
    let mut widest_item = 0i32;

    if cfg.layout == CandidateLayout::Vertical {
        let mut target_n = page_count.min(3);
        while target_n > 2 {
            let ph = div_off
                + 1
                + row_pad_top
                + (target_n as i32) * row_h
                + ((target_n as i32 - 1).max(0)) * v_gap
                + row_pad_bot;
            if ph <= max_panel_h {
                break;
            }
            target_n -= 1;
        }
        for (i, &cand) in sample_pool[..target_n].iter().enumerate() {
            SelectObject(mem_dc, f_idx.into());
            let iw = text_width(mem_dc, &(i + 1).to_string());
            SelectObject(mem_dc, if i == 0 { f_cand_sel } else { f_cand }.into());
            let cw = text_width(mem_dc, cand);
            let full_w = item_pad_x * 2 + iw + idx_gap + cw;
            widest_item = widest_item.max(full_w);
            samples.push(cand);
            idx_ws.push(iw);
            item_ws.push(full_w);
        }
    } else {
        let max_items_w = max_stage_w - row_pad_x * 2;
        let mut used_w = 0i32;
        for (i, &cand) in sample_pool[..page_count].iter().enumerate() {
            SelectObject(mem_dc, f_idx.into());
            let iw = text_width(mem_dc, &(i + 1).to_string());
            SelectObject(mem_dc, if i == 0 { f_cand_sel } else { f_cand }.into());
            let cw = text_width(mem_dc, cand);
            let full_w = item_pad_x * 2 + iw + idx_gap + cw;
            let next_used = if i == 0 { full_w } else { used_w + item_gap + full_w };
            if i >= 1 && next_used > max_items_w {
                break;
            }
            used_w = next_used;
            samples.push(cand);
            idx_ws.push(iw);
            item_ws.push(full_w);
        }
    }

    let (panel_w, panel_h) = if cfg.layout == CandidateLayout::Vertical {
        let pw = header_total_w
            .max(widest_item + row_pad_x * 2)
            .clamp(px(185), max_stage_w);
        let ph = div_off
            + 1
            + row_pad_top
            + (samples.len() as i32) * row_h
            + ((samples.len() as i32 - 1).max(0)) * v_gap
            + row_pad_bot;
        (pw, ph)
    } else {
        let total_horiz = item_ws.iter().sum::<i32>()
            + item_gap * ((samples.len() as i32 - 1).max(0))
            + row_pad_x * 2;
        let pw = header_total_w.max(total_horiz).clamp(px(180), max_stage_w);
        let ph = div_off + 1 + row_pad_top + row_h + row_pad_bot;
        (pw, ph)
    };

    let px0 = stage.left + ((stage.right - stage.left) - panel_w) / 2;
    let py0 = stage.top + ((stage_h - panel_h) / 2).max(px(6));
    let px1 = px0 + panel_w;
    let py1 = py0 + panel_h;

    draw_aa_rounded_rect(
        pixels,
        buf_w,
        buf_h,
        px0,
        py0,
        px1,
        py1,
        8.0 * scale,
        cpal.bg,
        Some(cpal.border),
    );

    // Header badge
    let bx1 = px1 - header_pad_x;
    let bx0 = bx1 - badge_w;
    let by0 = py0 + header_top + (header_h - badge_h) / 2;
    let by1 = by0 + badge_h;
    draw_aa_rounded_rect(
        pixels,
        buf_w,
        buf_h,
        bx0,
        by0,
        bx1,
        by1,
        4.5 * scale,
        cpal.badge_bg,
        Some(cpal.badge_border),
    );

    // Caret bar
    if cfg.show_preedit_caret {
        let cx = px0 + header_pad_x + preedit_w + px(3);
        let cw = (scale.floor() as i32).max(1);
        let ch = px(pre_sz + 3).min(header_h - px(2)).max(px(12));
        let cy0 = py0 + header_top + (header_h - ch) / 2;
        fill_rect_px(pixels, buf_w, buf_h, cx, cy0, cx + cw, cy0 + ch, cpal.caret);
    }

    // Divider
    fill_rect_px(
        pixels,
        buf_w,
        buf_h,
        px0 + 1,
        py0 + div_off,
        px1 - 1,
        py0 + div_off + 1,
        cpal.divider,
    );

    let mut item_rects = Vec::with_capacity(samples.len());
    if cfg.layout == CandidateLayout::Vertical {
        let mut cy = py0 + div_off + 1 + row_pad_top;
        for _ in 0..samples.len() {
            item_rects.push(RECT {
                left: px0 + row_pad_x,
                top: cy,
                right: px1 - row_pad_x,
                bottom: cy + row_h,
            });
            cy += row_h + v_gap;
        }
    } else {
        let mut cx = px0 + row_pad_x;
        let ry = py0 + div_off + 1 + row_pad_top;
        for &iw in &item_ws {
            let x1 = (cx + iw).min(px1 - row_pad_x);
            item_rects.push(RECT {
                left: cx,
                top: ry,
                right: x1,
                bottom: ry + row_h,
            });
            cx = x1 + item_gap;
        }
    }

    if let Some(sel_rc) = item_rects.first() {
        draw_aa_rounded_rect(
            pixels,
            buf_w,
            buf_h,
            sel_rc.left,
            sel_rc.top,
            sel_rc.right,
            sel_rc.bottom,
            6.0 * scale,
            cpal.sel_bg,
            cpal.sel_border,
        );
    }

    let _ = GdiFlush();

    // Header ClearType text
    SelectObject(mem_dc, f_pre.into());
    draw_text(
        mem_dc,
        preedit_str,
        RECT {
            left: px0 + header_pad_x,
            top: py0 + header_top,
            right: bx0 - badge_gap - page_w - px(8),
            bottom: py0 + header_top + header_h,
        },
        cpal.preedit,
        DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
    );
    SelectObject(mem_dc, f_idx.into());
    draw_text(
        mem_dc,
        page_str,
        RECT {
            left: bx0 - badge_gap - page_w - px(4),
            top: py0 + header_top,
            right: bx0 - badge_gap,
            bottom: py0 + header_top + header_h,
        },
        cpal.muted,
        DT_RIGHT | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
    );
    SelectObject(mem_dc, f_badge.into());
    draw_text(
        mem_dc,
        mode_label,
        RECT {
            left: bx0,
            top: by0 + px(1),
            right: bx1,
            bottom: by1,
        },
        cpal.badge_fg,
        DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
    );

    // Candidate items ClearType text
    let max_right = px1 - row_pad_x;
    for (i, (&cand, (&rc, &idx_w))) in samples
        .iter()
        .zip(item_rects.iter().zip(idx_ws.iter()))
        .enumerate()
    {
        if rc.left >= max_right {
            break;
        }
        let is_sel = i == 0;
        let idx_left = rc.left + item_pad_x;
        let idx_right = (idx_left + idx_w).min(rc.right);
        SelectObject(mem_dc, f_idx.into());
        draw_text(
            mem_dc,
            &(i + 1).to_string(),
            RECT {
                left: idx_left,
                top: rc.top + px(1),
                right: idx_right,
                bottom: rc.bottom,
            },
            if is_sel { cpal.sel_index } else { cpal.index },
            DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
        );
        let text_left = idx_left + idx_w + idx_gap;
        let text_right = (rc.right - item_pad_x + px(2)).min(rc.right);
        SelectObject(
            mem_dc,
            if is_sel { f_cand_sel } else { f_cand }.into(),
        );
        draw_text(
            mem_dc,
            cand,
            RECT {
                left: text_left,
                top: rc.top + px(1),
                right: text_right,
                bottom: rc.bottom,
            },
            if is_sel { cpal.sel_fg } else { cpal.text },
            DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX | DT_END_ELLIPSIS,
        );
    }

    SelectObject(mem_dc, prev_font);
    let _ = DeleteObject(f_pre.into());
    let _ = DeleteObject(f_cand.into());
    let _ = DeleteObject(f_cand_sel.into());
    let _ = DeleteObject(f_idx.into());
    let _ = DeleteObject(f_badge.into());
}

#[inline]
fn rect_contains(r: RECT, x: i32, y: i32) -> bool {
    r.right > r.left && r.bottom > r.top && x >= r.left && x < r.right && y >= r.top && y < r.bottom
}

#[allow(clippy::too_many_arguments)]
fn draw_aa_shadow(
    pixels: &mut [u32],
    buf_w: i32,
    buf_h: i32,
    x0: i32,
    y0: i32,
    x1: i32,
    y1: i32,
    radius: f32,
    is_light: bool,
) {
    let spread = 8.0_f32;
    let y_off = 3.0_f32;
    let max_alpha = if is_light { 0.14_f32 } else { 0.65_f32 };
    let min_x = ((x0 as f32 - spread).floor() as i32).max(0);
    let max_x = ((x1 as f32 + spread).ceil() as i32).min(buf_w);
    let min_y = ((y0 as f32 - spread + y_off).floor() as i32).max(0);
    let max_y = ((y1 as f32 + spread + y_off).ceil() as i32).min(buf_h);

    let cx = (x0 + x1) as f32 * 0.5;
    let cy = (y0 + y1) as f32 * 0.5 + y_off;
    let hw = (x1 - x0) as f32 * 0.5;
    let hh = (y1 - y0) as f32 * 0.5;
    let r = radius.min(hw).min(hh).max(0.0);
    let bx = (hw - r).max(0.0);
    let by = (hh - r).max(0.0);

    for py in min_y..max_y {
        let dy = (py as f32 + 0.5 - cy).abs() - by;
        let row_off = (py * buf_w) as usize;
        for px in min_x..max_x {
            let dx = (px as f32 + 0.5 - cx).abs() - bx;
            let qx = dx.max(0.0);
            let qy = dy.max(0.0);
            let sd = (qx * qx + qy * qy).sqrt() + dx.max(dy).min(0.0) - r;
            if sd > 0.0 && sd < spread {
                let t = 1.0 - sd / spread;
                let a = max_alpha * t * t;
                let idx = row_off + px as usize;
                pixels[idx] = blend_over(pixels[idx], 0.0, 0.0, 0.0, a);
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
unsafe fn draw_font_picker_popover(
    mem_dc: HDC,
    pixels: &mut [u32],
    w: i32,
    h: i32,
    scale: f32,
    pal: &SettingsPalette,
    fonts: &UiFonts,
    font_btn_rc: RECT,
    state: &mut AppState,
    px: &impl Fn(i32) -> i32,
) {
    let pick_btn_hit = state
        .hit_regions
        .iter()
        .find(|r| r.action == ControlAction::PickFont)
        .copied();
    state.hit_regions.clear();
    if let Some(hit) = pick_btn_hit {
        state.hit_regions.push(hit);
    }

    let pop_right = font_btn_rc.right.min(w - px(8));
    let pop_left = (pop_right - px(292)).max(px(8));
    // Below the button when a useful list fits there, otherwise above it.
    // Stay between the header and the footer so 完成 remains visible.
    let (area_top, area_bottom) = if state.viewport.bottom > state.viewport.top {
        (state.viewport.top, state.viewport.bottom)
    } else {
        (0, h)
    };
    let want_h = px(330);
    let below = area_bottom - px(6) - (font_btn_rc.bottom + px(4));
    let above = font_btn_rc.top - px(4) - (area_top + px(6));
    let (pop_top, pop_bottom) = if below >= want_h || below >= above {
        let top = font_btn_rc.bottom + px(4);
        (top, top + want_h.min(below.max(px(120))))
    } else {
        let bottom = font_btn_rc.top - px(4);
        (bottom - want_h.min(above), bottom)
    };
    let pop_rc = RECT {
        left: pop_left,
        top: pop_top,
        right: pop_right,
        bottom: pop_bottom,
    };
    state.font_picker_rect = pop_rc;

    let is_light = resolve_is_light(state.config.theme);
    let r_card = 8.0 * scale;
    let r_ctrl = 6.0 * scale;
    let r_seg_inner = 4.5 * scale;

    draw_aa_shadow(
        pixels, w, h, pop_left, pop_top, pop_right, pop_bottom, r_card, is_light,
    );
    draw_aa_rounded_rect(
        pixels,
        w,
        h,
        pop_left,
        pop_top,
        pop_right,
        pop_bottom,
        r_card,
        pal.card_bg,
        Some(pal.btn_border),
    );

    let mut pop_labels: Vec<PendingLabel> = Vec::with_capacity(24);
    let top_bar_h = px(36);
    let search_rc = RECT {
        left: pop_left + px(8),
        top: pop_top + px(6),
        right: pop_left + px(8) + px(188),
        bottom: pop_top + px(30),
    };
    draw_aa_rounded_rect(
        pixels,
        w,
        h,
        search_rc.left,
        search_rc.top,
        search_rc.right,
        search_rc.bottom,
        r_ctrl,
        pal.seg_bg,
        Some(pal.seg_border),
    );

    let text_right_limit = if state.font_search.is_empty() {
        search_rc.right - px(8)
    } else {
        let clear_rc = RECT {
            left: search_rc.right - px(20),
            top: search_rc.top,
            right: search_rc.right,
            bottom: search_rc.bottom,
        };
        let hov_clr = state.hovered == Some(ControlAction::ClearFontSearch);
        state.hit_regions.push(HitRegion::new(clear_rc, ControlAction::ClearFontSearch));
        pop_labels.push(PendingLabel {
            text: "×".to_owned(),
            rc: clear_rc,
            color: if hov_clr { pal.text_primary } else { pal.text_muted },
            font: fonts.small,
            flags: DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
        });
        clear_rc.left - px(2)
    };

    if state.font_search.is_empty() {
        pop_labels.push(PendingLabel {
            text: "搜索字体".to_owned(),
            rc: RECT {
                left: search_rc.left + px(8),
                top: search_rc.top,
                right: text_right_limit,
                bottom: search_rc.bottom,
            },
            color: pal.text_muted,
            font: fonts.small,
            flags: DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX | DT_END_ELLIPSIS,
        });
    } else {
        SelectObject(mem_dc, fonts.small.into());
        let tw = text_width(mem_dc, &state.font_search);
        let text_left = search_rc.left + px(8);
        let caret_x = (text_left + tw + px(1)).min(text_right_limit - px(2));
        let caret_ch = px(12);
        let caret_y0 = search_rc.top + (search_rc.bottom - search_rc.top - caret_ch) / 2;
        fill_rect_px(
            pixels,
            w,
            h,
            caret_x,
            caret_y0,
            caret_x + 1,
            caret_y0 + caret_ch,
            pal.text_secondary,
        );
        pop_labels.push(PendingLabel {
            text: state.font_search.clone(),
            rc: RECT {
                left: text_left,
                top: search_rc.top,
                right: text_right_limit,
                bottom: search_rc.bottom,
            },
            color: pal.text_primary,
            font: fonts.small,
            flags: DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX | DT_END_ELLIPSIS,
        });
    }

    let seg_rc = RECT {
        left: search_rc.right + px(8),
        top: pop_top + px(6),
        right: pop_right - px(8),
        bottom: pop_top + px(30),
    };
    draw_segmented_control(
        pixels,
        w,
        h,
        r_ctrl,
        r_seg_inner,
        pal,
        fonts.small,
        seg_rc,
        &[
            ("中文", state.font_cjk_only, ControlAction::SetFontCjkOnly(true)),
            ("全部", !state.font_cjk_only, ControlAction::SetFontCjkOnly(false)),
        ],
        state.hovered,
        &mut state.hit_regions,
        &mut pop_labels,
    );

    fill_rect_px(
        pixels,
        w,
        h,
        pop_left + 1,
        pop_top + top_bar_h,
        pop_right - 1,
        pop_top + top_bar_h + 1,
        pal.divider,
    );

    let list_top = pop_top + top_bar_h + px(4);
    let list_bottom = pop_bottom - px(6);
    let item_h = px(28);
    let visible_rows = ((list_bottom - list_top) / item_h).max(1) as usize;

    let items = state.filtered_font_items();
    let total = items.len();
    let max_scroll = total.saturating_sub(visible_rows);
    state.font_scroll = state.font_scroll.min(max_scroll);
    state.font_visible_rows = visible_rows;
    state.font_total_items = total;

    let need_scroll = total > visible_rows;
    let row_right = if need_scroll {
        pop_right - px(14)
    } else {
        pop_right - px(6)
    };

    if need_scroll {
        let track_top = list_top;
        let track_bottom = list_top + (visible_rows as i32) * item_h;
        state.scrollbar_track_rect = RECT {
            left: pop_right - px(12),
            top: track_top,
            right: pop_right - px(2),
            bottom: track_bottom,
        };
        let track_h = (track_bottom - track_top).max(1);
        let thumb_h = ((track_h as usize * visible_rows) / total).max(px(20) as usize) as i32;
        let usable = (track_h - thumb_h).max(1);
        let thumb_y = track_top + ((usable as usize * state.font_scroll) / max_scroll.max(1)) as i32;
        let thumb_col = if state.dragging_scrollbar {
            pal.text_secondary
        } else {
            pal.text_muted
        };
        draw_aa_rounded_rect(
            pixels,
            w,
            h,
            pop_right - px(8),
            thumb_y,
            pop_right - px(4),
            thumb_y + thumb_h,
            2.0 * scale,
            thumb_col,
            None,
        );
    } else {
        state.scrollbar_track_rect = RECT::default();
    }

    if items.is_empty() {
        pop_labels.push(PendingLabel {
            text: "没有找到这个字体".to_owned(),
            rc: RECT {
                left: pop_left + px(12),
                top: list_top,
                right: pop_right - px(12),
                bottom: list_top + px(120),
            },
            color: pal.text_muted,
            font: fonts.small,
            flags: DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
        });
    } else {
        for (row_idx, (idx, (label, _val, is_sel))) in items
            .iter()
            .enumerate()
            .skip(state.font_scroll)
            .take(visible_rows)
            .enumerate()
        {
            let ry0 = list_top + (row_idx as i32) * item_h;
            let ry1 = ry0 + item_h;
            let row_rc = RECT {
                left: pop_left + px(6),
                top: ry0,
                right: row_right,
                bottom: ry1,
            };
            let act = ControlAction::SelectFontItem(idx);
            let hov = state.hovered == Some(act) || (state.focus_visible && idx == state.font_cursor);
            if hov {
                draw_aa_rounded_rect(
                    pixels,
                    w,
                    h,
                    row_rc.left,
                    row_rc.top,
                    row_rc.right,
                    row_rc.bottom,
                    r_seg_inner,
                    pal.btn_hover_bg,
                    None,
                );
            } else if *is_sel {
                draw_aa_rounded_rect(
                    pixels,
                    w,
                    h,
                    row_rc.left,
                    row_rc.top,
                    row_rc.right,
                    row_rc.bottom,
                    r_seg_inner,
                    pal.seg_bg,
                    None,
                );
            }
            state.hit_regions.push(HitRegion::new(row_rc, act));
            if *is_sel {
                pop_labels.push(PendingLabel {
                    text: "✓".to_owned(),
                    rc: RECT {
                        left: row_rc.left + px(6),
                        top: row_rc.top,
                        right: row_rc.left + px(20),
                        bottom: row_rc.bottom,
                    },
                    color: pal.text_primary,
                    font: fonts.small,
                    flags: DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
                });
            }
            pop_labels.push(PendingLabel {
                text: label.clone(),
                rc: RECT {
                    left: row_rc.left + px(22),
                    top: row_rc.top,
                    right: row_rc.right - px(8),
                    bottom: row_rc.bottom,
                },
                color: if *is_sel || hov {
                    pal.text_primary
                } else {
                    pal.text_secondary
                },
                font: fonts.small,
                flags: DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX | DT_END_ELLIPSIS,
            });
        }
    }

    let _ = GdiFlush();
    for lbl in pop_labels {
        SelectObject(mem_dc, lbl.font.into());
        draw_text(mem_dc, &lbl.text, lbl.rc, lbl.color, lbl.flags);
    }
}

fn scroll_to_track_y(state: &mut AppState, y: i32) {
    let track = state.scrollbar_track_rect;
    let track_h = (track.bottom - track.top).max(1);
    let max_scroll = state.font_total_items.saturating_sub(state.font_visible_rows);
    if max_scroll == 0 {
        state.font_scroll = 0;
        return;
    }
    let thumb_h = ((track_h as usize * state.font_visible_rows) / state.font_total_items.max(1))
        .max(20) as i32;
    let usable = (track_h - thumb_h).max(1);
    let rel = (y - track.top - thumb_h / 2).clamp(0, usable);
    state.font_scroll = ((rel as usize * max_scroll) + usable as usize / 2) / usable as usize;
}

fn main() {
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }

    let mut snap = snapshot::SnapshotOpts::default();
    let mut preview_path: Option<String> = None;
    let mut probe_path: Option<String> = None;
    let mut probe_export: Option<String> = None;
    let mut probe_import: Option<String> = None;
    let mut pipe_override: Option<String> = None;
    let mut update_prompt = false;
    let int_arg = |v: Option<String>| v.and_then(|s| s.trim().parse::<i32>().ok());
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            // Hidden test hooks; see `snapshot.rs`.
            "--render-preview" | "--snapshot" => preview_path = args.next(),
            "--ipc-probe" => probe_path = args.next(),
            "--probe-export" => probe_export = args.next(),
            "--probe-import" => probe_import = args.next(),
            "--live" => snap.live = true,
            "--pipe" => pipe_override = args.next(),
            "--open-font-picker" => snap.open_font_picker = true,
            "--open-color-picker" => snap.open_color_picker = true,
            "--open-update-modal" => snap.open_update_modal = true,
            "--width" => snap.width = int_arg(args.next()).unwrap_or(snap.width),
            "--height" => snap.height = int_arg(args.next()).unwrap_or(snap.height),
            "--full" => snap.height = 0,
            "--dpi" => snap.dpi = int_arg(args.next()).unwrap_or(144).clamp(48, 480) as u32,
            "--scroll" => snap.scroll = int_arg(args.next()).unwrap_or(0),
            "--tab" => snap.tabs = int_arg(args.next()).unwrap_or(1).max(0) as usize,
            "--hover" => {
                snap.hover = args.next().and_then(|v| {
                    let (x, y) = v.split_once(',')?;
                    Some((x.trim().parse().ok()?, y.trim().parse().ok()?))
                })
            }
            "--page" => {
                if let Some(page) = args.next().and_then(|p| Page::from_arg(&p)) {
                    snap.page = page;
                }
            }
            "--high-contrast" => snap.high_contrast = true,
            "--confirm" => {
                snap.confirm = match args.next().as_deref() {
                    Some("reset") => Some(ConfirmKind::ResetDefaults),
                    Some("clear") => Some(ConfirmKind::ClearDict),
                    _ => None,
                }
            }
            "--service" => {
                snap.service = match args.next().as_deref() {
                    Some("stopped") => service::SvcState::NotRunning,
                    Some("starting") => service::SvcState::Starting,
                    Some("loading") => service::SvcState::Loading,
                    Some("unresponsive") => service::SvcState::Unresponsive,
                    Some("unknown") => service::SvcState::Unknown,
                    _ => service::SvcState::Running,
                }
            }
            "--dict-warning" => snap.dict_warning = true,
            "--dict-sample" => snap.dict_sample = true,
            "--dict-checked" => snap.dict_checked = int_arg(args.next()).unwrap_or(0).max(0) as usize,
            "--dict-query" => snap.dict_query = args.next(),
            "--dict-error" => {
                snap.dict_failure = args.next().map(|e| match e.as_str() {
                    "unsupported" => service::Failure::Unsupported,
                    "timeout" => service::Failure::TimedOut,
                    "loading" => service::Failure::Loading,
                    _ => service::Failure::Server(e),
                })
            }
            "--update-prompt" => update_prompt = true,
            "--accent" => {
                // `--accent none` forces the monochrome default.
                snap.accent = args.next().map(|a| if a == "none" { String::new() } else { a });
            }
            "--theme" => {
                snap.theme = match args.next().as_deref() {
                    Some("dark") => Some(ThemeMode::Dark),
                    Some("light") => Some(ThemeMode::Light),
                    Some("auto") => Some(ThemeMode::Auto),
                    _ => None,
                }
            }
            "--layout" => {
                snap.layout = match args.next().as_deref() {
                    Some("horizontal") => Some(CandidateLayout::Horizontal),
                    Some("vertical") => Some(CandidateLayout::Vertical),
                    _ => None,
                }
            }
            "--highlight" => {
                snap.highlight = match args.next().as_deref() {
                    Some("subtle") => Some(HighlightStyle::Subtle),
                    Some("inverted") => Some(HighlightStyle::Inverted),
                    _ => None,
                }
            }
            _ => {}
        }
    }
    let has_pipe_override = pipe_override.is_some();
    if let Some(name) = pipe_override {
        service::set_pipe_override(name);
    }
    if let Some(out) = probe_path {
        // Never probe the user's own server.
        if !has_pipe_override {
            eprintln!("--ipc-probe needs --pipe <test pipe name>");
            std::process::exit(2);
        }
        if let Err(err) = snapshot::ipc_probe(&out, probe_export.as_deref(), probe_import.as_deref()) {
            eprintln!("ipc probe failed: {err}");
            std::process::exit(1);
        }
        return;
    }
    if let Some(path) = preview_path {
        // Snapshots never talk to the user's server (a `--pipe` given above takes precedence).
        service::set_pipe_override(format!(r"\\.\pipe\PynSettingsSnapshot_{}", std::process::id()));
        snap.path = path;
        if let Err(err) = snapshot::render_snapshot(&snap) {
            eprintln!("render preview failed: {err}");
            std::process::exit(1);
        }
        return;
    }

    let mutex_w = to_wide_null(MUTEX_NAME);
    let _mutex = unsafe { CreateMutexW(None, false, PCWSTR(mutex_w.as_ptr())) }.ok();
    if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
        let cls_w = to_wide_null(CLASS_NAME);
        let tit_w = to_wide_null(WINDOW_TITLE);
        if let Ok(existing) = unsafe { FindWindowW(PCWSTR(cls_w.as_ptr()), PCWSTR(tit_w.as_ptr())) }
        {
            if !existing.0.is_null() {
                unsafe {
                    let _ = ShowWindow(existing, SW_RESTORE);
                    let _ = SetForegroundWindow(existing);
                    if update_prompt {
                        let _ = PostMessageW(
                            Some(existing),
                            WM_APP_SHOW_UPDATE_PROMPT,
                            WPARAM(0),
                            LPARAM(0),
                        );
                    }
                }
            }
        }
        return;
    }

    let hinst: HINSTANCE = unsafe { GetModuleHandleW(None) }
        .map(HINSTANCE::from)
        .unwrap_or_default();
    let cls_w = to_wide_null(CLASS_NAME);
    let tit_w = to_wide_null(WINDOW_TITLE);

    let icon_big = unsafe {
        LoadImageW(
            Some(hinst),
            PCWSTR(std::ptr::without_provenance(1)),
            IMAGE_ICON,
            GetSystemMetrics(SM_CXICON),
            GetSystemMetrics(SM_CYICON),
            LR_DEFAULTCOLOR,
        )
        .map(|h| HICON(h.0))
        .unwrap_or_default()
    };
    let icon_sm = unsafe {
        LoadImageW(
            Some(hinst),
            PCWSTR(std::ptr::without_provenance(1)),
            IMAGE_ICON,
            GetSystemMetrics(SM_CXSMICON),
            GetSystemMetrics(SM_CYSMICON),
            LR_DEFAULTCOLOR,
        )
        .map(|h| HICON(h.0))
        .unwrap_or_default()
    };

    let wc = WNDCLASSEXW {
        cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
        style: CS_HREDRAW | CS_VREDRAW,
        lpfnWndProc: Some(window::wnd_proc),
        hInstance: hinst,
        hIcon: icon_big,
        hCursor: unsafe { LoadCursorW(None, IDC_ARROW).ok() }.unwrap_or_default(),
        hIconSm: icon_sm,
        lpszClassName: PCWSTR(cls_w.as_ptr()),
        ..Default::default()
    };
    unsafe {
        RegisterClassExW(&wc);
    }

    let (cfg, connected) = load_initial_config(false);
    let mut app_state = Box::new(AppState::new(cfg, connected));
    app_state.high_contrast = sys::high_contrast_enabled();

    let (wx, wy, ww, wh) = window::initial_placement();
    let Ok(hwnd) = (unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            PCWSTR(cls_w.as_ptr()),
            PCWSTR(tit_w.as_ptr()),
            WS_OVERLAPPEDWINDOW,
            wx,
            wy,
            ww,
            wh,
            None,
            None,
            Some(hinst),
            None,
        )
    }) else {
        return;
    };

    app_state.hwnd = hwnd;
    app_state.dpi = match unsafe { GetDpiForWindow(hwnd) } {
        0 => 96,
        d => d,
    };
    let state_ptr = (&mut *app_state as *mut AppState) as isize;
    unsafe {
        set_window_user_data(hwnd, state_ptr);
        let corner: DWM_WINDOW_CORNER_PREFERENCE = DWMWCP_ROUND;
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_WINDOW_CORNER_PREFERENCE,
            (&corner as *const DWM_WINDOW_CORNER_PREFERENCE).cast(),
            std::mem::size_of_val(&corner) as u32,
        );
    }
    sync_titlebar_theme(
        hwnd,
        app_state.config.theme,
        app_state.high_contrast,
        &mut app_state.last_dark_titlebar,
    );

    if update_prompt {
        if app_state.update_snapshot().1.is_some() {
            app_state.update_modal_open = true;
        } else {
            app_state.start_background_check(true);
        }
    } else if app_state.config.auto_check_updates {
        let cached = UpdateState::load_from(&default_update_state_path());
        if cached.should_auto_check(unix_now()) {
            app_state.start_background_check(false);
        }
    }

    unsafe {
        SetTimer(Some(hwnd), TIMER_SERVICE_POLL, 400, None);
    }
    app_state.poll_service();

    unsafe {
        let _ = ShowWindow(hwnd, SW_SHOW);
        let _ = InvalidateRect(Some(hwnd), None, false);
    }

    let mut msg = MSG::default();
    unsafe {
        while GetMessageW(&mut msg, None, 0, 0).into() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        set_window_user_data(hwnd, 0);
    }
}

#[cfg(test)]
mod picker_tests {
    use super::*;

    #[test]
    fn hsv_roundtrip_matches_presets() {
        for &(_, hex) in ACCENT_PRESETS {
            let c = parse_hex_color(hex).unwrap();
            let (h, s, v) = rgb_to_hsv(c);
            assert_eq!(hsv_to_rgb(h, s, v), c, "{hex}");
        }
        assert_eq!(hsv_to_rgb(0.0, 0.0, 1.0), (255, 255, 255));
        assert_eq!(hsv_to_rgb(360.0, 1.0, 1.0), (255, 0, 0));
        assert_eq!(hsv_to_rgb(120.0, 1.0, 0.0), (0, 0, 0));
    }
}
