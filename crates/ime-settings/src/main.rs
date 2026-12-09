//! Native Vercel / Geist-styled GUI Settings application for Pyn (`ime-settings.exe`).
//! Hot-reloads changes live to running `ime-server.exe` and `ime_tsf.dll` without app restarts.

#![cfg_attr(not(test), windows_subsystem = "windows")]

use std::collections::HashSet;
use std::os::windows::process::CommandExt;
use std::path::PathBuf;
use std::process::Command;
use std::ptr::null_mut;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use ime_ipc::config::{
    accent_highlight, format_hex_color, parse_hex_color, CandidateLayout, HighlightStyle, ImeConfig, ThemeMode,
    ACCENT_PRESETS,
};
use ime_ipc::pipe::{to_wide_null, NamedPipeClient};
use ime_ipc::protocol::{IpcRequest, IpcResponse, DEFAULT_PIPE_NAME};
use ime_ipc::updater::{
    check_for_update_and_save, default_update_state_path, download_and_prepare_update,
    launch_update_installer, resolve_install_dir, unix_now, ReleaseInfo, UpdateState,
    CURRENT_VERSION, RELEASES_PAGE_URL,
};
use windows::Win32::Foundation::{
    COLORREF, ERROR_ALREADY_EXISTS, GetLastError, HINSTANCE, HWND, LPARAM, LRESULT, RECT, SIZE,
    WPARAM,
};
use windows::Win32::Graphics::Dwm::{
    DwmSetWindowAttribute, DWMWA_USE_IMMERSIVE_DARK_MODE, DWMWA_WINDOW_CORNER_PREFERENCE,
    DWMWCP_ROUND, DWM_WINDOW_CORNER_PREFERENCE,
};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, BitBlt, CreateCompatibleDC, CreateDIBSection, CreateFontW, DeleteDC, DeleteObject,
    DrawTextW, EndPaint, EnumFontFamiliesExW, GdiFlush, GetDC, GetDeviceCaps,
    GetTextExtentPoint32W, InvalidateRect, ReleaseDC, SelectObject, SetBkMode, SetTextColor,
    BITMAPINFO, BITMAPINFOHEADER, BI_RGB, CLEARTYPE_QUALITY, CLIP_DEFAULT_PRECIS,
    DEFAULT_CHARSET, DEFAULT_PITCH, DIB_RGB_COLORS, DRAW_TEXT_FORMAT, DT_CENTER, DT_END_ELLIPSIS,
    DT_LEFT, DT_NOPREFIX, DT_RIGHT, DT_SINGLELINE, DT_VCENTER, DT_WORDBREAK, FF_SWISS,
    GB2312_CHARSET, HDC, HFONT, LOGFONTW, LOGPIXELSX, OUT_DEFAULT_PRECIS, PAINTSTRUCT, SRCCOPY,
    TEXTMETRICW, TRANSPARENT,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Registry::{RegGetValueW, HKEY_CURRENT_USER, RRF_RT_REG_DWORD};
use windows::Win32::System::Threading::CreateMutexW;
use windows::Win32::UI::Controls::WM_MOUSELEAVE;
use windows::Win32::UI::HiDpi::{
    GetDpiForWindow, SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    ReleaseCapture, SetCapture, TrackMouseEvent, TME_LEAVE, TRACKMOUSEEVENT, VK_DOWN, VK_ESCAPE,
    VK_NEXT, VK_PRIOR, VK_RETURN, VK_UP,
};
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::{
    AdjustWindowRectEx, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW,
    FindWindowW, GetClientRect, GetMessageW, GetSystemMetrics, LoadCursorW, LoadImageW,
    PostMessageW, PostQuitMessage, RegisterClassExW, SetCursor, SetForegroundWindow, ShowWindow,
    TranslateMessage, CS_HREDRAW, CS_VREDRAW, GWLP_USERDATA, HICON, HTCLIENT, IDC_ARROW, IDC_HAND,
    IMAGE_ICON, LR_DEFAULTCOLOR, MSG, SM_CXICON, SM_CXSCREEN, SM_CXSMICON, SM_CYICON, SM_CYSCREEN,
    SM_CYSMICON, SW_RESTORE, SW_SHOW, WM_APP, WM_CHAR, WM_CLOSE, WM_DESTROY, WM_ERASEBKGND,
    WM_KEYDOWN, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_PAINT, WM_SETCURSOR,
    WNDCLASSEXW, WS_CAPTION, WS_MINIMIZEBOX, WS_OVERLAPPED, WS_SYSMENU,
};
use windows_core::{BOOL, PCWSTR};

const CLASS_NAME: &str = "PynSettingsWnd";
const WINDOW_TITLE: &str = "Pyn 设置";
const MUTEX_NAME: &str = r"Local\PynSettingsMutex_v1";
const LOGICAL_W: i32 = 580;
const LOGICAL_H: i32 = 944;
const WM_APP_UPDATE_EVENT: u32 = WM_APP + 1;
const WM_APP_SHOW_UPDATE_PROMPT: u32 = WM_APP + 2;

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
}

/// Settings-window chrome; a custom accent recolors toggles, the primary button and the
/// active segment label so the whole window follows the chosen theme color.
fn settings_palette(cfg: &ImeConfig) -> SettingsPalette {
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
    }
    pal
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
            text_muted: Rgb(0x8A, 0x8A, 0x8A),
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
            status_warn: Rgb(0xD9, 0x77, 0x06),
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
            text_muted: Rgb(0x73, 0x73, 0x73),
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
        let mut lf = LOGFONTW::default();
        lf.lfCharSet = windows::Win32::Graphics::Gdi::FONT_CHARSET(charset);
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ControlAction {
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
    ToggleInitialUpper,
    ToggleCaret,
    ToggleToast,
    ToggleLearning,
    ToggleCsAiBoost,
    ToggleAutoCheckUpdates,
    CheckUpdatesNow,
    OpenUpdateModal,
    CloseUpdateModal,
    StartUpdateInstall,
    DismissUpdateVersion,
    OpenReleasePage,
    OpenUserDictLocation,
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
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PickerDrag {
    SatVal,
    Hue,
}

impl AppState {
    fn new(config: ImeConfig, server_connected: bool) -> Self {
        let status_note = if server_connected {
            "已连接引擎 · 修改实时生效".to_owned()
        } else {
            "引擎未运行 · 修改已保存到本地配置".to_owned()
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
            guard.status_override = Some("正在检查 GitHub 最新版本…".to_owned());
        }
        self.status_note = "正在检查 GitHub 最新版本…".to_owned();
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
                                Some(format!("当前已是最新版本 v{CURRENT_VERSION}"));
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
                        guard.status_override = Some("正在校验安装包 SHA-256…".to_owned());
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
        let auto_label = format!("自动优选 ({})", self.fonts.auto_detected);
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
        match NamedPipeClient::connect(DEFAULT_PIPE_NAME, 120).and_then(|mut c| {
            c.request(&IpcRequest::SetConfig {
                config: self.config.clone(),
            })
        }) {
            Ok(IpcResponse::Config { .. }) => {
                self.server_connected = true;
                self.status_note = "已保存并实时同步到输入引擎".to_owned();
            }
            Ok(IpcResponse::Error { message }) => {
                self.server_connected = false;
                self.status_note = format!("保存失败：{message}");
            }
            Ok(_) | Err(_) => {
                self.server_connected = false;
                self.status_note = match save_res {
                    Ok(()) => "引擎未运行 · 已写入本地配置，下次打字生效".to_owned(),
                    Err(err) => format!("写入本地配置失败：{err}"),
                };
            }
        }
        sync_titlebar_theme(self.hwnd, self.config.theme, &mut self.last_dark_titlebar);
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

fn sync_titlebar_theme(hwnd: HWND, theme: ThemeMode, last: &mut Option<bool>) {
    if hwnd.0.is_null() {
        return;
    }
    let dark = !resolve_is_light(theme);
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

fn load_initial_config() -> (ImeConfig, bool) {
    if let Ok(mut client) = NamedPipeClient::connect(DEFAULT_PIPE_NAME, 120) {
        if let Ok(IpcResponse::Config { config, .. }) = client.request(&IpcRequest::GetConfig) {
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

unsafe fn render_settings_surface(
    mem_dc: HDC,
    pixels: &mut [u32],
    w: i32,
    h: i32,
    scale: f32,
    state: &mut AppState,
) {
    let px = |v: i32| ((v as f32) * scale).round() as i32;
    let pal = settings_palette(&state.config);
    let ui_face = state.fonts.auto_detected.as_str();

    pixels.fill(pal.window_bg.to_bgra());
    state.hit_regions.clear();

    let fonts = UiFonts::create(ui_face, &px);
    let old_font = SelectObject(mem_dc, fonts.body.into());
    SetBkMode(mem_dc, TRANSPARENT);
    let mut labels: Vec<PendingLabel> = Vec::with_capacity(64);

    let pad_x = px(20);
    let card_x0 = pad_x;
    let card_x1 = w - pad_x;
    let r_card = 8.0 * scale;
    let r_ctrl = 6.0 * scale;
    let r_seg_inner = 4.5 * scale;

    // Header title + subtitle (y = 14..50)
    labels.push(PendingLabel {
        text: "Pyn".to_owned(),
        rc: RECT {
            left: pad_x,
            top: px(14),
            right: card_x1,
            bottom: px(35),
        },
        color: pal.text_primary,
        font: fonts.title,
        flags: DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
    });
    labels.push(PendingLabel {
        text: "候选窗外观、字体与输入行为配置".to_owned(),
        rc: RECT {
            left: pad_x,
            top: px(35),
            right: card_x1,
            bottom: px(51),
        },
        color: pal.text_muted,
        font: fonts.small,
        flags: DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
    });

    // ---------------------------------------------------------
    // Card 1: 实时预览 (y = 58..170, fixed height 112)
    // ---------------------------------------------------------
    let mut y = px(58);
    let preview_h = px(112);
    draw_aa_rounded_rect(
        pixels,
        w,
        h,
        card_x0,
        y,
        card_x1,
        y + preview_h,
        r_card,
        pal.stage_bg,
        Some(pal.card_border),
    );
    let step = px(12);
    let mut dy = y + px(8);
    while dy < y + preview_h - px(6) {
        let mut dx = card_x0 + px(10);
        while dx < card_x1 - px(8) {
            fill_rect_px(pixels, w, h, dx, dy, dx + 1, dy + 1, pal.stage_dot);
            dx += step;
        }
        dy += step;
    }
    labels.push(PendingLabel {
        text: "实时预览".to_owned(),
        rc: RECT {
            left: card_x0 + px(12),
            top: y + px(7),
            right: card_x0 + px(90),
            bottom: y + px(23),
        },
        color: pal.text_muted,
        font: fonts.small,
        flags: DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
    });

    draw_candidate_preview_in_stage(
        mem_dc,
        pixels,
        w,
        h,
        scale,
        RECT {
            left: card_x0,
            top: y,
            right: card_x1,
            bottom: y + preview_h,
        },
        &state.config,
        state.effective_font_name(),
        &px,
    );

    // ---------------------------------------------------------
    // Card 2: 外观与字体 (title 182..200, card 204..492)
    // ---------------------------------------------------------
    y = px(182);
    labels.push(PendingLabel {
        text: "外观与字体".to_owned(),
        rc: RECT {
            left: card_x0 + px(2),
            top: y,
            right: card_x1,
            bottom: y + px(18),
        },
        color: pal.text_muted,
        font: fonts.section,
        flags: DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
    });
    y = px(204);

    let row_h = px(36);
    let titles = [
        "界面主题",
        "候选布局",
        "首选高亮样式",
        "主题色",
        "候选窗字体",
        "候选字号",
        "首选词字重",
        "每页候选数",
    ];
    let card2_h = row_h * (titles.len() as i32);
    draw_aa_rounded_rect(
        pixels,
        w,
        h,
        card_x0,
        y,
        card_x1,
        y + card2_h,
        r_card,
        pal.card_bg,
        Some(pal.card_border),
    );

    let row_pad_x = px(14);
    for (idx, &title) in titles.iter().enumerate() {
        let ry = y + (idx as i32) * row_h;
        if idx > 0 {
            fill_rect_px(pixels, w, h, card_x0 + 1, ry, card_x1 - 1, ry + 1, pal.divider);
        }
        labels.push(PendingLabel {
            text: title.to_owned(),
            rc: RECT {
                left: card_x0 + row_pad_x,
                top: ry,
                right: card_x0 + px(210),
                bottom: ry + row_h,
            },
            color: pal.text_primary,
            font: fonts.body,
            flags: DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
        });
    }

    // Row 0: 界面主题
    draw_segmented_control(
        pixels,
        w,
        h,
        r_ctrl,
        r_seg_inner,
        &pal,
        fonts.small,
        RECT {
            left: card_x1 - row_pad_x - px(186),
            top: y + px(5),
            right: card_x1 - row_pad_x,
            bottom: y + row_h - px(5),
        },
        &[
            ("自动", state.config.theme == ThemeMode::Auto, ControlAction::SetTheme(ThemeMode::Auto)),
            ("深色", state.config.theme == ThemeMode::Dark, ControlAction::SetTheme(ThemeMode::Dark)),
            ("浅色", state.config.theme == ThemeMode::Light, ControlAction::SetTheme(ThemeMode::Light)),
        ],
        state.hovered,
        &mut state.hit_regions,
        &mut labels,
    );

    // Row 1: 候选布局
    {
        let ry = y + row_h;
        draw_segmented_control(
            pixels,
            w,
            h,
            r_ctrl,
            r_seg_inner,
            &pal,
            fonts.small,
            RECT {
                left: card_x1 - row_pad_x - px(132),
                top: ry + px(5),
                right: card_x1 - row_pad_x,
                bottom: ry + row_h - px(5),
            },
            &[
                ("横排", state.config.layout == CandidateLayout::Horizontal, ControlAction::SetLayout(CandidateLayout::Horizontal)),
                ("竖排", state.config.layout == CandidateLayout::Vertical, ControlAction::SetLayout(CandidateLayout::Vertical)),
            ],
            state.hovered,
            &mut state.hit_regions,
            &mut labels,
        );
    }

    // Row 2: 首选高亮样式
    {
        let ry = y + 2 * row_h;
        draw_segmented_control(
            pixels,
            w,
            h,
            r_ctrl,
            r_seg_inner,
            &pal,
            fonts.small,
            RECT {
                left: card_x1 - row_pad_x - px(164),
                top: ry + px(5),
                right: card_x1 - row_pad_x,
                bottom: ry + row_h - px(5),
            },
            &[
                ("极简边框", state.config.highlight_style == HighlightStyle::Subtle, ControlAction::SetHighlight(HighlightStyle::Subtle)),
                (
                    if state.config.accent_rgb().is_some() { "实色填充" } else { "黑白反色" },
                    state.config.highlight_style == HighlightStyle::Inverted,
                    ControlAction::SetHighlight(HighlightStyle::Inverted),
                ),
            ],
            state.hovered,
            &mut state.hit_regions,
            &mut labels,
        );
    }

    // Row 3: 主题色（默认黑白 + 预设色板 + HSV 取色器）
    let accent_btn_rc;
    {
        let ry = y + 3 * row_h;
        let cy = (ry + row_h / 2) as f32;
        let current = state.config.accent_rgb();
        let preset_idx = current.and_then(|c| {
            ACCENT_PRESETS
                .iter()
                .position(|&(_, hex)| parse_hex_color(hex) == Some(c))
        });
        let is_custom = current.is_some() && preset_idx.is_none();

        let custom_rc = RECT {
            left: card_x1 - row_pad_x - px(66),
            top: ry + px(6),
            right: card_x1 - row_pad_x,
            bottom: ry + row_h - px(6),
        };
        accent_btn_rc = custom_rc;
        let hov_custom = state.hovered == Some(ControlAction::PickCustomAccent);
        draw_aa_rounded_rect(
            pixels,
            w,
            h,
            custom_rc.left,
            custom_rc.top,
            custom_rc.right,
            custom_rc.bottom,
            r_ctrl,
            if hov_custom { pal.btn_hover_bg } else { pal.btn_bg },
            Some(if is_custom || state.color_picker_open { pal.text_primary } else { pal.btn_border }),
        );
        let mut custom_label_rc = custom_rc;
        if let (true, Some(c)) = (is_custom, current) {
            draw_aa_circle(
                pixels,
                w,
                h,
                (custom_rc.left + px(13)) as f32,
                cy,
                4.5 * scale,
                Rgb::from(c),
            );
            custom_label_rc.left += px(20);
            custom_label_rc.right -= px(4);
        }
        labels.push(PendingLabel {
            text: "自定义".to_owned(),
            rc: custom_label_rc,
            color: pal.btn_fg,
            font: fonts.small,
            flags: DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
        });
        state.hit_regions.push(HitRegion {
            rect: custom_rc,
            action: ControlAction::PickCustomAccent,
        });

        let slot = px(24);
        let swatch_r = 7.5 * scale;
        let count = ACCENT_PRESETS.len() + 1;
        let start_x = custom_rc.left - px(8) - slot * (count as i32);
        for i in 0..count {
            let cx_i = start_x + slot * (i as i32) + slot / 2;
            let cx = cx_i as f32;
            let (color, selected) = if i == 0 {
                (pal.text_primary, current.is_none())
            } else {
                let c = parse_hex_color(ACCENT_PRESETS[i - 1].1).unwrap_or((0, 0, 0));
                (Rgb::from(c), preset_idx == Some(i - 1))
            };
            let action = ControlAction::SetAccent(i);
            let hovered = state.hovered == Some(action);
            if selected || hovered {
                let ring = if selected { pal.text_primary } else { pal.text_muted };
                draw_aa_circle(pixels, w, h, cx, cy, swatch_r + 3.5 * scale, ring);
                draw_aa_circle(pixels, w, h, cx, cy, swatch_r + 2.0 * scale, pal.card_bg);
            }
            draw_aa_circle(pixels, w, h, cx, cy, swatch_r, color);
            state.hit_regions.push(HitRegion {
                rect: RECT {
                    left: cx_i - slot / 2,
                    top: ry + px(4),
                    right: cx_i + slot / 2,
                    bottom: ry + row_h - px(4),
                },
                action,
            });
        }

        let note = match (current, preset_idx) {
            (None, _) => "默认黑白".to_owned(),
            (Some(_), Some(idx)) => format!("{} · {}", ACCENT_PRESETS[idx].0, ACCENT_PRESETS[idx].1),
            (Some(_), None) => state.config.accent_color.clone(),
        };
        labels.push(PendingLabel {
            text: note,
            rc: RECT {
                left: card_x0 + px(66),
                top: ry,
                right: start_x - px(4),
                bottom: ry + row_h,
            },
            color: pal.text_muted,
            font: fonts.small,
            flags: DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX | DT_END_ELLIPSIS,
        });
    }

    // Row 4: 候选窗字体
    let font_btn_rc;
    {
        let ry = y + 4 * row_h;
        let btn_rc = RECT {
            left: card_x1 - row_pad_x - px(236),
            top: ry + px(5),
            right: card_x1 - row_pad_x,
            bottom: ry + row_h - px(5),
        };
        font_btn_rc = btn_rc;
        let hov = state.hovered == Some(ControlAction::PickFont);
        draw_aa_rounded_rect(
            pixels,
            w,
            h,
            btn_rc.left,
            btn_rc.top,
            btn_rc.right,
            btn_rc.bottom,
            r_ctrl,
            if hov { pal.btn_hover_bg } else { pal.btn_bg },
            Some(pal.btn_border),
        );
        state.hit_regions.push(HitRegion {
            rect: btn_rc,
            action: ControlAction::PickFont,
        });
        let font_label = if state.config.font_family.is_empty() {
            format!("自动优选 ({})", state.fonts.auto_detected)
        } else {
            state.config.font_family.clone()
        };
        labels.push(PendingLabel {
            text: font_label,
            rc: RECT {
                left: btn_rc.left + px(10),
                top: btn_rc.top,
                right: btn_rc.right - px(22),
                bottom: btn_rc.bottom,
            },
            color: pal.btn_fg,
            font: fonts.small,
            flags: DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX | DT_END_ELLIPSIS,
        });
        labels.push(PendingLabel {
            text: "▾".to_owned(),
            rc: RECT {
                left: btn_rc.right - px(20),
                top: btn_rc.top,
                right: btn_rc.right - px(8),
                bottom: btn_rc.bottom,
            },
            color: pal.text_muted,
            font: fonts.small,
            flags: DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
        });
    }

    // Row 5: 候选字号
    {
        let ry = y + 5 * row_h;
        draw_stepper(
            pixels,
            w,
            h,
            r_ctrl,
            &pal,
            fonts.body_med,
            RECT {
                left: card_x1 - row_pad_x - px(128),
                top: ry + px(5),
                right: card_x1 - row_pad_x,
                bottom: ry + row_h - px(5),
            },
            &format!("{} px", state.config.font_size),
            ControlAction::FontSizeDec,
            ControlAction::FontSizeInc,
            state.hovered,
            &mut state.hit_regions,
            &mut labels,
        );
    }

    // Row 6: 首选词字重
    {
        let ry = y + 6 * row_h;
        draw_segmented_control(
            pixels,
            w,
            h,
            r_ctrl,
            r_seg_inner,
            &pal,
            fonts.small,
            RECT {
                left: card_x1 - row_pad_x - px(228),
                top: ry + px(5),
                right: card_x1 - row_pad_x,
                bottom: ry + row_h - px(5),
            },
            &[
                ("常规 400", state.config.selected_weight == 400, ControlAction::SetSelectedWeight(400)),
                ("中等 500", state.config.selected_weight == 500, ControlAction::SetSelectedWeight(500)),
                ("半粗 600", state.config.selected_weight == 600, ControlAction::SetSelectedWeight(600)),
            ],
            state.hovered,
            &mut state.hit_regions,
            &mut labels,
        );
    }

    // Row 7: 每页候选数
    {
        let ry = y + 7 * row_h;
        draw_stepper(
            pixels,
            w,
            h,
            r_ctrl,
            &pal,
            fonts.body_med,
            RECT {
                left: card_x1 - row_pad_x - px(128),
                top: ry + px(5),
                right: card_x1 - row_pad_x,
                bottom: ry + row_h - px(5),
            },
            &format!("{} 项", state.config.page_size),
            ControlAction::PageSizeDec,
            ControlAction::PageSizeInc,
            state.hovered,
            &mut state.hit_regions,
            &mut labels,
        );
    }

    // ---------------------------------------------------------
    // Card 3: 输入与行为 (title 504..522, card 526..880)
    // ---------------------------------------------------------
    y = px(504);
    labels.push(PendingLabel {
        text: "输入与行为".to_owned(),
        rc: RECT {
            left: card_x0 + px(2),
            top: y,
            right: card_x1,
            bottom: y + px(18),
        },
        color: pal.text_muted,
        font: fonts.section,
        flags: DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
    });
    y = px(526);

    let toggle_rows = [
        ("默认中文标点（Ctrl+. 切换 / Ctrl+Shift+. 强制）", state.config.default_chinese_punct, ControlAction::ToggleDefaultPunct),
        ("智能英文符号（数字/英文/空格后半角）", state.config.smart_english_punct, ControlAction::ToggleSmartEnglishPunct),
        ("_ 直接输出英文下划线", state.config.underscore_halfwidth, ControlAction::ToggleUnderscoreHalfwidth),
        ("单击 Shift 切换中英文", state.config.shift_toggle, ControlAction::ToggleShift),
        ("首字母大写进入英文组合", state.config.initial_upper_english, ControlAction::ToggleInitialUpper),
        ("显示拼音输入光标", state.config.show_preedit_caret, ControlAction::ToggleCaret),
        ("切换模式时显示状态浮标", state.config.show_mode_toast, ControlAction::ToggleToast),
        ("启用本地词频自学习", state.config.learning_enabled, ControlAction::ToggleLearning),
        ("CS / AI 术语优先", state.config.cs_ai_boost, ControlAction::ToggleCsAiBoost),
        ("自动检查 GitHub 更新", state.config.auto_check_updates, ControlAction::ToggleAutoCheckUpdates),
    ];
    let t_row_h = px(29);
    let dict_row_h = px(32);
    let update_row_h = px(32);
    let card3_h = t_row_h * (toggle_rows.len() as i32) + dict_row_h + update_row_h;
    draw_aa_rounded_rect(
        pixels,
        w,
        h,
        card_x0,
        y,
        card_x1,
        y + card3_h,
        r_card,
        pal.card_bg,
        Some(pal.card_border),
    );

    let sw_w = px(36);
    let sw_h = px(20);
    for (idx, &(title, on, action)) in toggle_rows.iter().enumerate() {
        let ry = y + (idx as i32) * t_row_h;
        if idx > 0 {
            fill_rect_px(pixels, w, h, card_x0 + 1, ry, card_x1 - 1, ry + 1, pal.divider);
        }
        labels.push(PendingLabel {
            text: title.to_owned(),
            rc: RECT {
                left: card_x0 + row_pad_x,
                top: ry,
                right: card_x1 - row_pad_x - sw_w - px(12),
                bottom: ry + t_row_h,
            },
            color: pal.text_primary,
            font: fonts.body,
            flags: DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX | DT_END_ELLIPSIS,
        });

        let sx1 = card_x1 - row_pad_x;
        let sx0 = sx1 - sw_w;
        let sy0 = ry + (t_row_h - sw_h) / 2;
        let sy1 = sy0 + sw_h;
        let switch_r = (sw_h as f32) * 0.5;
        draw_aa_rounded_rect(
            pixels,
            w,
            h,
            sx0,
            sy0,
            sx1,
            sy1,
            switch_r,
            if on { pal.toggle_on_bg } else { pal.toggle_off_bg },
            if on { None } else { Some(pal.toggle_off_border) },
        );
        let knob_r = (sw_h as f32) * 0.36;
        let knob_cx = if on {
            sx1 as f32 - (sw_h as f32) * 0.5
        } else {
            sx0 as f32 + (sw_h as f32) * 0.5
        };
        let knob_cy = (sy0 + sy1) as f32 * 0.5;
        draw_aa_circle(
            pixels,
            w,
            h,
            knob_cx,
            knob_cy,
            knob_r,
            if on { pal.toggle_on_knob } else { pal.toggle_off_knob },
        );
        state.hit_regions.push(HitRegion {
            rect: RECT {
                left: card_x0 + px(12),
                top: ry,
                right: card_x1 - px(8),
                bottom: ry + t_row_h,
            },
            action,
        });
    }

    // Row 7 in Card 3: 打开本地词库位置
    {
        let ry = y + (toggle_rows.len() as i32) * t_row_h;
        fill_rect_px(pixels, w, h, card_x0 + 1, ry, card_x1 - 1, ry + 1, pal.divider);
        let open_w = px(80);
        let open_h = px(24);
        let open_rc = RECT {
            left: card_x1 - row_pad_x - open_w,
            top: ry + (dict_row_h - open_h) / 2,
            right: card_x1 - row_pad_x,
            bottom: ry + (dict_row_h + open_h) / 2,
        };
        labels.push(PendingLabel {
            text: "本地词库位置".to_owned(),
            rc: RECT {
                left: card_x0 + row_pad_x,
                top: ry,
                right: open_rc.left - px(12),
                bottom: ry + dict_row_h,
            },
            color: pal.text_primary,
            font: fonts.body,
            flags: DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX | DT_END_ELLIPSIS,
        });
        let hov_open = state.hovered == Some(ControlAction::OpenUserDictLocation);
        draw_aa_rounded_rect(
            pixels,
            w,
            h,
            open_rc.left,
            open_rc.top,
            open_rc.right,
            open_rc.bottom,
            r_ctrl,
            if hov_open { pal.btn_hover_bg } else { pal.btn_bg },
            Some(pal.btn_border),
        );
        labels.push(PendingLabel {
            text: "打开位置".to_owned(),
            rc: open_rc,
            color: pal.btn_fg,
            font: fonts.small,
            flags: DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
        });
        state.hit_regions.push(HitRegion {
            rect: open_rc,
            action: ControlAction::OpenUserDictLocation,
        });
    }

    // Row 12 in Card 3: 软件更新
    {
        let ry = y + (toggle_rows.len() as i32) * t_row_h + dict_row_h;
        fill_rect_px(pixels, w, h, card_x0 + 1, ry, card_x1 - 1, ry + 1, pal.divider);
        let (upd_phase, upd_rel) = state.update_snapshot();
        let upd_btn_w = px(80);
        let upd_btn_h = px(24);
        let upd_btn_rc = RECT {
            left: card_x1 - row_pad_x - upd_btn_w,
            top: ry + (update_row_h - upd_btn_h) / 2,
            right: card_x1 - row_pad_x,
            bottom: ry + (update_row_h + upd_btn_h) / 2,
        };
        let (upd_label, upd_color) = match (&upd_phase, &upd_rel) {
            (UpdatePhase::Available, Some(rel)) => (
                format!("发现新版本 v{}（当前 v{}）", rel.version, CURRENT_VERSION),
                pal.status_ok,
            ),
            (UpdatePhase::Downloading { .. } | UpdatePhase::Verifying | UpdatePhase::Launching, _) => (
                "正在准备更新…".to_owned(),
                pal.text_primary,
            ),
            (UpdatePhase::Checking, _) => (
                format!("正在检查 GitHub 更新…（v{}）", CURRENT_VERSION),
                pal.text_secondary,
            ),
            (UpdatePhase::UpToDate, _) => (
                format!("已是最新版本（v{}）", CURRENT_VERSION),
                pal.text_secondary,
            ),
            (UpdatePhase::Error(_), _) => (
                format!("检查更新失败（当前 v{}）", CURRENT_VERSION),
                pal.status_warn,
            ),
            _ => (
                format!("软件更新（当前 v{}）", CURRENT_VERSION),
                pal.text_primary,
            ),
        };
        labels.push(PendingLabel {
            text: upd_label,
            rc: RECT {
                left: card_x0 + row_pad_x,
                top: ry,
                right: upd_btn_rc.left - px(12),
                bottom: ry + update_row_h,
            },
            color: upd_color,
            font: fonts.body,
            flags: DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX | DT_END_ELLIPSIS,
        });

        let has_update = upd_rel.is_some();
        let (btn_text, btn_action) = if has_update {
            ("立即更新", ControlAction::OpenUpdateModal)
        } else if matches!(upd_phase, UpdatePhase::Checking) {
            ("检查中…", ControlAction::CheckUpdatesNow)
        } else {
            ("检查更新", ControlAction::CheckUpdatesNow)
        };
        let hov_upd = state.hovered == Some(btn_action);
        let (bg, border, fg) = if has_update {
            (
                if hov_upd { pal.primary_hover_bg } else { pal.primary_bg },
                None,
                pal.primary_fg,
            )
        } else {
            (
                if hov_upd { pal.btn_hover_bg } else { pal.btn_bg },
                Some(pal.btn_border),
                pal.btn_fg,
            )
        };
        draw_aa_rounded_rect(
            pixels,
            w,
            h,
            upd_btn_rc.left,
            upd_btn_rc.top,
            upd_btn_rc.right,
            upd_btn_rc.bottom,
            r_ctrl,
            bg,
            border,
        );
        labels.push(PendingLabel {
            text: btn_text.to_owned(),
            rc: upd_btn_rc,
            color: fg,
            font: fonts.small,
            flags: DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
        });
        state.hit_regions.push(HitRegion {
            rect: upd_btn_rc,
            action: btn_action,
        });
    }

    // ---------------------------------------------------------
    // Footer Status + Buttons (y = 842..874)
    // ---------------------------------------------------------
    let footer_y = y + card3_h + px(14);
    let btn_h = px(32);
    let dot_cy = (footer_y + btn_h / 2) as f32;
    draw_aa_circle(
        pixels,
        w,
        h,
        (card_x0 + px(6)) as f32,
        dot_cy,
        3.5 * scale,
        if state.server_connected { pal.status_ok } else { pal.status_warn },
    );

    let done_w = px(72);
    let reset_w = px(84);
    let btn_gap = px(8);
    let done_rc = RECT {
        left: card_x1 - done_w,
        top: footer_y,
        right: card_x1,
        bottom: footer_y + btn_h,
    };
    let reset_rc = RECT {
        left: done_rc.left - btn_gap - reset_w,
        top: footer_y,
        right: done_rc.left - btn_gap,
        bottom: footer_y + btn_h,
    };

    labels.push(PendingLabel {
        text: state.status_note.clone(),
        rc: RECT {
            left: card_x0 + px(16),
            top: footer_y,
            right: reset_rc.left - px(10),
            bottom: footer_y + btn_h,
        },
        color: pal.text_secondary,
        font: fonts.small,
        flags: DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX | DT_END_ELLIPSIS,
    });

    let hov_reset = state.hovered == Some(ControlAction::ResetDefaults);
    draw_aa_rounded_rect(
        pixels,
        w,
        h,
        reset_rc.left,
        reset_rc.top,
        reset_rc.right,
        reset_rc.bottom,
        r_ctrl,
        if hov_reset { pal.btn_hover_bg } else { pal.btn_bg },
        Some(pal.btn_border),
    );
    state.hit_regions.push(HitRegion {
        rect: reset_rc,
        action: ControlAction::ResetDefaults,
    });
    labels.push(PendingLabel {
        text: "恢复默认".to_owned(),
        rc: reset_rc,
        color: pal.btn_fg,
        font: fonts.small,
        flags: DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
    });

    let hov_done = state.hovered == Some(ControlAction::CloseWindow);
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
    state.hit_regions.push(HitRegion {
        rect: done_rc,
        action: ControlAction::CloseWindow,
    });
    labels.push(PendingLabel {
        text: "完成".to_owned(),
        rc: done_rc,
        color: pal.primary_fg,
        font: fonts.small,
        flags: DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
    });

    let _ = GdiFlush();

    for lbl in labels {
        SelectObject(mem_dc, lbl.font.into());
        draw_text(mem_dc, &lbl.text, lbl.rc, lbl.color, lbl.flags);
    }

    if state.font_picker_open {
        let _ = GdiFlush();
        draw_font_picker_popover(
            mem_dc,
            pixels,
            w,
            h,
            scale,
            &pal,
            &fonts,
            font_btn_rc,
            state,
            &px,
        );
    }

    if state.color_picker_open {
        let _ = GdiFlush();
        draw_color_picker_popover(mem_dc, pixels, w, h, scale, &pal, &fonts, accent_btn_rc, state, &px);
    }

    if state.update_modal_open {
        let _ = GdiFlush();
        draw_update_modal(mem_dc, pixels, w, h, scale, &pal, &fonts, state, &px);
    }

    SelectObject(mem_dc, old_font);
    fonts.destroy();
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
        "包含最新词库、候选排序优化与稳定性改进。".to_owned()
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
            status_msg = "正在校验安装包 SHA-256…".to_owned();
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
            status_msg = "正在启动安装程序并替换输入法组件…".to_owned();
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
            status_msg = "点击“立即更新”将自动下载安装包并运行安装程序。".to_owned();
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
            state.hit_regions.push(HitRegion { rect: rc, action });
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
            "忽略此版本",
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
        "发布页",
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
    let pop_right = anchor.right;
    let pop_left = (pop_right - px(268)).max(px(16));
    let pop_top = anchor.bottom + px(6);
    let pop_bottom = pop_top + pad + sv_h + gap + hue_h + gap + foot_h + pad;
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
    state.hit_regions.push(HitRegion {
        rect: RECT {
            left: sv.left - px(4),
            top: sv.top - px(4),
            right: sv.right + px(4),
            bottom: sv.bottom + px(4),
        },
        action: ControlAction::ColorPickerSatVal,
    });
    state.hit_regions.push(HitRegion {
        rect: RECT {
            left: hue_rc.left - px(6),
            top: hue_rc.top - px(7),
            right: hue_rc.right + px(6),
            bottom: hue_rc.bottom + px(7),
        },
        action: ControlAction::ColorPickerHue,
    });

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
    state.hit_regions.push(HitRegion {
        rect: cancel_rc,
        action: ControlAction::ColorPickerCancel,
    });
    state.hit_regions.push(HitRegion {
        rect: done_rc,
        action: ControlAction::ColorPickerDone,
    });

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
            rect: RECT {
                left: sx0,
                top: rect.top,
                right: sx1,
                bottom: rect.bottom,
            },
            action,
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
fn draw_stepper(
    pixels: &mut [u32],
    buf_w: i32,
    buf_h: i32,
    radius: f32,
    pal: &SettingsPalette,
    font: HFONT,
    rect: RECT,
    value_label: &str,
    dec_action: ControlAction,
    inc_action: ControlAction,
    hovered: Option<ControlAction>,
    hits: &mut Vec<HitRegion>,
    labels: &mut Vec<PendingLabel>,
) {
    let btn_w = (rect.bottom - rect.top).max(24);
    let left_rc = RECT {
        left: rect.left,
        top: rect.top,
        right: rect.left + btn_w,
        bottom: rect.bottom,
    };
    let right_rc = RECT {
        left: rect.right - btn_w,
        top: rect.top,
        right: rect.right,
        bottom: rect.bottom,
    };
    let mid_rc = RECT {
        left: left_rc.right,
        top: rect.top,
        right: right_rc.left,
        bottom: rect.bottom,
    };

    for (rc, action, sym) in [(left_rc, dec_action, "−"), (right_rc, inc_action, "+")] {
        let hov = hovered == Some(action);
        draw_aa_rounded_rect(
            pixels,
            buf_w,
            buf_h,
            rc.left,
            rc.top,
            rc.right,
            rc.bottom,
            radius,
            if hov { pal.btn_hover_bg } else { pal.btn_bg },
            Some(pal.btn_border),
        );
        hits.push(HitRegion { rect: rc, action });
        labels.push(PendingLabel {
            text: sym.to_owned(),
            rc,
            color: pal.btn_fg,
            font,
            flags: DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
        });
    }
    labels.push(PendingLabel {
        text: value_label.to_owned(),
        rc: mid_rc,
        color: pal.text_primary,
        font,
        flags: DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
    });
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

    SelectObject(mem_dc, f_pre.into());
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

    let pop_right = font_btn_rc.right;
    let pop_left = (pop_right - px(292)).max(px(16));
    let pop_top = font_btn_rc.bottom + px(4);
    let pop_bottom = px(682).min(h - px(14));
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
        state.hit_regions.push(HitRegion {
            rect: clear_rc,
            action: ControlAction::ClearFontSearch,
        });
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
            text: "输入筛选字体...".to_owned(),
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
            text: "未找到匹配字体".to_owned(),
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
            let hov = state.hovered == Some(act);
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
            state.hit_regions.push(HitRegion {
                rect: row_rc,
                action: act,
            });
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

unsafe fn handle_click(hwnd: HWND, state: &mut AppState, x: i32, y: i32) {
    if state.color_picker_open {
        let act = state
            .hit_regions
            .iter()
            .find(|r| rect_contains(r.rect, x, y))
            .map(|r| r.action);
        match act {
            Some(ControlAction::ColorPickerSatVal) | Some(ControlAction::ColorPickerHue) => {
                state.picker_drag = Some(if act == Some(ControlAction::ColorPickerHue) {
                    PickerDrag::Hue
                } else {
                    PickerDrag::SatVal
                });
                let _ = SetCapture(hwnd);
                state.picker_drag_to(x, y);
            }
            Some(ControlAction::ColorPickerCancel) => state.close_color_picker(false),
            Some(ControlAction::ColorPickerDone) | Some(ControlAction::PickCustomAccent) => {
                state.close_color_picker(true)
            }
            _ => {
                if !rect_contains(state.picker_rect, x, y) {
                    state.close_color_picker(true);
                }
            }
        }
        let _ = InvalidateRect(Some(hwnd), None, false);
        return;
    }
    if state.font_picker_open && rect_contains(state.scrollbar_track_rect, x, y) {
        state.dragging_scrollbar = true;
        let _ = SetCapture(hwnd);
        scroll_to_track_y(state, y);
        let _ = InvalidateRect(Some(hwnd), None, false);
        return;
    }

    let action = state
        .hit_regions
        .iter()
        .find(|r| rect_contains(r.rect, x, y))
        .map(|r| r.action);
    let Some(act) = action else {
        if state.update_modal_open {
            let busy = state.update_snapshot().0.is_busy_installing();
            if !busy && !rect_contains(state.update_modal_rect, x, y) {
                state.update_modal_open = false;
                state.hovered = None;
                let _ = InvalidateRect(Some(hwnd), None, false);
            }
            return;
        }
        if state.font_picker_open && !rect_contains(state.font_picker_rect, x, y) {
            state.font_picker_open = false;
            state.hovered = None;
            state.dragging_scrollbar = false;
            let _ = InvalidateRect(Some(hwnd), None, false);
        }
        return;
    };

    match act {
        ControlAction::SetTheme(t) => {
            if state.config.theme != t {
                state.config.theme = t;
                state.persist_and_push();
            }
        }
        ControlAction::SetLayout(l) => {
            if state.config.layout != l {
                state.config.layout = l;
                state.persist_and_push();
            }
        }
        ControlAction::SetHighlight(h) => {
            if state.config.highlight_style != h {
                state.config.highlight_style = h;
                state.persist_and_push();
            }
        }
        ControlAction::SetAccent(idx) => {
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
        ControlAction::PickCustomAccent => {
            state.open_color_picker();
            let _ = InvalidateRect(Some(hwnd), None, false);
        }
        ControlAction::ColorPickerSatVal
        | ControlAction::ColorPickerHue
        | ControlAction::ColorPickerDone
        | ControlAction::ColorPickerCancel => {}
        ControlAction::PickFont => {
            if state.font_picker_open {
                state.font_picker_open = false;
                state.hovered = None;
                state.dragging_scrollbar = false;
            } else {
                state.open_font_picker();
            }
            let _ = InvalidateRect(Some(hwnd), None, false);
        }
        ControlAction::SetFontCjkOnly(only) => {
            if state.font_cjk_only != only {
                state.font_cjk_only = only;
                state.font_scroll = 0;
                state.dragging_scrollbar = false;
                let _ = InvalidateRect(Some(hwnd), None, false);
            }
        }
        ControlAction::ClearFontSearch => {
            state.font_search.clear();
            state.font_scroll = 0;
            let _ = InvalidateRect(Some(hwnd), None, false);
        }
        ControlAction::SelectFontItem(idx) => {
            let items = state.filtered_font_items();
            if let Some((_, chosen, _)) = items.get(idx) {
                state.config.font_family = chosen.clone();
                state.font_picker_open = false;
                state.hovered = None;
                state.dragging_scrollbar = false;
                state.persist_and_push();
            }
        }
        ControlAction::FontSizeDec => {
            if state.config.font_size > 12 {
                state.config.font_size -= 1;
                state.persist_and_push();
            }
        }
        ControlAction::FontSizeInc => {
            if state.config.font_size < 22 {
                state.config.font_size += 1;
                state.persist_and_push();
            }
        }
        ControlAction::SetSelectedWeight(w) => {
            if state.config.selected_weight != w {
                state.config.selected_weight = w;
                state.persist_and_push();
            }
        }
        ControlAction::PageSizeDec => {
            if state.config.page_size > 3 {
                state.config.page_size -= 1;
                state.persist_and_push();
            }
        }
        ControlAction::PageSizeInc => {
            if state.config.page_size < 9 {
                state.config.page_size += 1;
                state.persist_and_push();
            }
        }
        ControlAction::ToggleDefaultPunct => {
            state.config.default_chinese_punct = !state.config.default_chinese_punct;
            state.persist_and_push();
        }
        ControlAction::ToggleSmartEnglishPunct => {
            state.config.smart_english_punct = !state.config.smart_english_punct;
            state.persist_and_push();
        }
        ControlAction::ToggleUnderscoreHalfwidth => {
            state.config.underscore_halfwidth = !state.config.underscore_halfwidth;
            state.persist_and_push();
        }
        ControlAction::ToggleShift => {
            state.config.shift_toggle = !state.config.shift_toggle;
            state.persist_and_push();
        }
        ControlAction::ToggleInitialUpper => {
            state.config.initial_upper_english = !state.config.initial_upper_english;
            state.persist_and_push();
        }
        ControlAction::ToggleCaret => {
            state.config.show_preedit_caret = !state.config.show_preedit_caret;
            state.persist_and_push();
        }
        ControlAction::ToggleToast => {
            state.config.show_mode_toast = !state.config.show_mode_toast;
            state.persist_and_push();
        }
        ControlAction::ToggleLearning => {
            state.config.learning_enabled = !state.config.learning_enabled;
            state.persist_and_push();
        }
        ControlAction::ToggleCsAiBoost => {
            state.config.cs_ai_boost = !state.config.cs_ai_boost;
            state.persist_and_push();
        }
        ControlAction::ToggleAutoCheckUpdates => {
            state.config.auto_check_updates = !state.config.auto_check_updates;
            state.persist_and_push();
        }
        ControlAction::CheckUpdatesNow => {
            state.start_background_check(true);
        }
        ControlAction::OpenUpdateModal => {
            state.update_modal_open = true;
            state.hovered = None;
            let _ = InvalidateRect(Some(hwnd), None, false);
        }
        ControlAction::CloseUpdateModal => {
            if !state.update_snapshot().0.is_busy_installing() {
                state.update_modal_open = false;
                state.hovered = None;
                let _ = InvalidateRect(Some(hwnd), None, false);
            }
        }
        ControlAction::StartUpdateInstall => {
            state.start_background_install();
        }
        ControlAction::DismissUpdateVersion => {
            if let Some(rel) = state.update_snapshot().1 {
                let state_path = default_update_state_path();
                let mut st = UpdateState::load_from(&state_path);
                st.dismissed_version = rel.version.clone();
                let _ = st.save_atomic(&state_path);
                state.status_note = format!("已忽略 v{} 更新提示", rel.version);
            }
            state.update_modal_open = false;
            state.hovered = None;
            let _ = InvalidateRect(Some(hwnd), None, false);
        }
        ControlAction::OpenReleasePage => {
            let url = state
                .update_snapshot()
                .1
                .map(|r| r.html_url)
                .unwrap_or_else(|| RELEASES_PAGE_URL.to_owned());
            open_url_in_browser(&url);
        }
        ControlAction::OpenUserDictLocation => {
            let ok = open_user_dict_location(&state.config_path);
            state.status_note = if ok {
                "已打开本地词库目录".to_owned()
            } else {
                "打开本地词库目录失败".to_owned()
            };
            let _ = InvalidateRect(Some(hwnd), None, false);
        }
        ControlAction::ResetDefaults => {
            state.config = ImeConfig::default();
            state.persist_and_push();
        }
        ControlAction::CloseWindow => {
            let _ = DestroyWindow(hwnd);
        }
    }
}

fn default_user_dict_path(config_path: &PathBuf) -> PathBuf {
    if let Some(dir) = config_path.parent() {
        if !dir.as_os_str().is_empty() {
            return dir.join("user_dict.tsv");
        }
    }
    if let Ok(local_app_data) = std::env::var("LOCALAPPDATA") {
        if !local_app_data.is_empty() {
            return PathBuf::from(local_app_data)
                .join("Pyn")
                .join("user_dict.tsv");
        }
    }
    PathBuf::from("user_dict.tsv")
}

fn open_user_dict_location(config_path: &PathBuf) -> bool {
    let dict_path = default_user_dict_path(config_path);
    let dir = dict_path
        .parent()
        .map(std::path::Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));
    let _ = std::fs::create_dir_all(&dir);

    if dict_path.exists() {
        Command::new("explorer.exe")
            .raw_arg(format!("/select,\"{}\"", dict_path.display()))
            .spawn()
            .is_ok()
    } else {
        Command::new("explorer.exe").arg(&dir).spawn().is_ok()
    }
}

unsafe fn paint_window(hwnd: HWND, hdc: HDC, state: &mut AppState) {
    let mut rc = RECT::default();
    let _ = GetClientRect(hwnd, &mut rc);
    let w = (rc.right - rc.left).max(1);
    let h = (rc.bottom - rc.top).max(1);
    let dpi = GetDpiForWindow(hwnd);
    let scale = if dpi == 0 { 1.0 } else { dpi as f32 / 96.0 };

    let mem_dc = CreateCompatibleDC(Some(hdc));
    let bmi = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: w,
            biHeight: -h,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut bits_ptr: *mut core::ffi::c_void = null_mut();
    let Ok(dib) = CreateDIBSection(Some(hdc), &bmi, DIB_RGB_COLORS, &mut bits_ptr, None, 0) else {
        let _ = DeleteDC(mem_dc);
        return;
    };
    if bits_ptr.is_null() {
        let _ = DeleteObject(dib.into());
        let _ = DeleteDC(mem_dc);
        return;
    }
    let old_bmp = SelectObject(mem_dc, dib.into());
    let pixels = std::slice::from_raw_parts_mut(bits_ptr.cast::<u32>(), (w * h) as usize);
    render_settings_surface(mem_dc, pixels, w, h, scale, state);
    let _ = BitBlt(hdc, 0, 0, w, h, Some(mem_dc), 0, 0, SRCCOPY);
    SelectObject(mem_dc, old_bmp);
    let _ = DeleteObject(dib.into());
    let _ = DeleteDC(mem_dc);
}

fn signed_lo_hi(lp: isize) -> (i32, i32) {
    let x = ((lp & 0xFFFF) as u16) as i16 as i32;
    let y = (((lp >> 16) & 0xFFFF) as u16) as i16 as i32;
    (x, y)
}

unsafe extern "system" fn wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let ptr = get_window_user_data(hwnd) as *mut AppState;
    if msg == WM_ERASEBKGND {
        return LRESULT(1);
    }
    if !ptr.is_null() {
        let state = &mut *ptr;
        match msg {
            WM_PAINT => {
                let mut ps = PAINTSTRUCT::default();
                let hdc = BeginPaint(hwnd, &mut ps);
                paint_window(hwnd, hdc, state);
                let _ = EndPaint(hwnd, &ps);
                return LRESULT(0);
            }
            WM_SETCURSOR => {
                if ((lparam.0 & 0xFFFF) as u32) == HTCLIENT {
                    if let Ok(cur) = LoadCursorW(
                        None,
                        if state.hovered.is_some() { IDC_HAND } else { IDC_ARROW },
                    ) {
                        SetCursor(Some(cur));
                    }
                    return LRESULT(1);
                }
            }
            WM_MOUSEMOVE => {
                if !state.tracking_mouse {
                    let mut tme = TRACKMOUSEEVENT {
                        cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                        dwFlags: TME_LEAVE,
                        hwndTrack: hwnd,
                        dwHoverTime: 0,
                    };
                    let _ = TrackMouseEvent(&mut tme);
                    state.tracking_mouse = true;
                }
                let (x, y) = signed_lo_hi(lparam.0);
                if state.picker_drag.is_some() {
                    state.picker_drag_to(x, y);
                    let _ = InvalidateRect(Some(hwnd), None, false);
                    return LRESULT(0);
                }
                if state.dragging_scrollbar && state.font_picker_open {
                    scroll_to_track_y(state, y);
                    let _ = InvalidateRect(Some(hwnd), None, false);
                    return LRESULT(0);
                }
                let hit = state
                    .hit_regions
                    .iter()
                    .find(|r| rect_contains(r.rect, x, y))
                    .map(|r| r.action);
                if let Ok(cur) = LoadCursorW(None, if hit.is_some() { IDC_HAND } else { IDC_ARROW })
                {
                    SetCursor(Some(cur));
                }
                if hit != state.hovered {
                    state.hovered = hit;
                    let _ = InvalidateRect(Some(hwnd), None, false);
                }
                return LRESULT(0);
            }
            WM_MOUSELEAVE => {
                state.tracking_mouse = false;
                if state.hovered.is_some() {
                    state.hovered = None;
                    let _ = InvalidateRect(Some(hwnd), None, false);
                }
                return LRESULT(0);
            }
            WM_LBUTTONDOWN => {
                let (x, y) = signed_lo_hi(lparam.0);
                handle_click(hwnd, state, x, y);
                return LRESULT(0);
            }
            WM_LBUTTONUP => {
                if state.picker_drag.take().is_some() {
                    let _ = ReleaseCapture();
                    state.picker_flush();
                    let _ = InvalidateRect(Some(hwnd), None, false);
                    return LRESULT(0);
                }
                if state.dragging_scrollbar {
                    state.dragging_scrollbar = false;
                    let _ = ReleaseCapture();
                    let _ = InvalidateRect(Some(hwnd), None, false);
                    return LRESULT(0);
                }
            }
            WM_MOUSEWHEEL => {
                if state.font_picker_open {
                    let delta = ((wparam.0 >> 16) as u16) as i16;
                    let step = ((delta.abs() as usize) / 120).max(1) * 3;
                    let max_scroll = state
                        .font_total_items
                        .saturating_sub(state.font_visible_rows);
                    if delta > 0 {
                        state.font_scroll = state.font_scroll.saturating_sub(step);
                    } else if delta < 0 {
                        state.font_scroll = (state.font_scroll + step).min(max_scroll);
                    }
                    let _ = InvalidateRect(Some(hwnd), None, false);
                    return LRESULT(0);
                }
            }
            WM_CHAR => {
                if state.color_picker_open {
                    if let Some(ch) = char::from_u32(wparam.0 as u32) {
                        state.picker_type_hex(ch);
                        let _ = InvalidateRect(Some(hwnd), None, false);
                    }
                    return LRESULT(0);
                }
                if state.font_picker_open {
                    let code = wparam.0 as u32;
                    if code == 0x08 {
                        if state.font_search.pop().is_some() {
                            state.font_scroll = 0;
                            let _ = InvalidateRect(Some(hwnd), None, false);
                        }
                    } else if let Some(ch) = char::from_u32(code) {
                        if !ch.is_control() {
                            state.font_search.push(ch);
                            state.font_scroll = 0;
                            let _ = InvalidateRect(Some(hwnd), None, false);
                        }
                    }
                    return LRESULT(0);
                }
            }
            WM_KEYDOWN => {
                if state.update_modal_open {
                    let vk = wparam.0 as u16;
                    if vk == VK_ESCAPE.0 && !state.update_snapshot().0.is_busy_installing() {
                        state.update_modal_open = false;
                        state.hovered = None;
                        let _ = InvalidateRect(Some(hwnd), None, false);
                        return LRESULT(0);
                    }
                }
                if state.color_picker_open {
                    let vk = wparam.0 as u16;
                    if vk == VK_ESCAPE.0 || vk == VK_RETURN.0 {
                        if state.picker_drag.take().is_some() {
                            let _ = ReleaseCapture();
                        }
                        state.close_color_picker(vk == VK_RETURN.0);
                        let _ = InvalidateRect(Some(hwnd), None, false);
                        return LRESULT(0);
                    }
                }
                if state.font_picker_open {
                    let vk = wparam.0 as u16;
                    let max_scroll = state
                        .font_total_items
                        .saturating_sub(state.font_visible_rows);
                    let page = state.font_visible_rows.saturating_sub(1).max(1);
                    if vk == VK_ESCAPE.0 {
                        state.font_picker_open = false;
                        state.hovered = None;
                        state.dragging_scrollbar = false;
                        let _ = InvalidateRect(Some(hwnd), None, false);
                        return LRESULT(0);
                    } else if vk == VK_RETURN.0 {
                        let items = state.filtered_font_items();
                        if let Some((_, chosen, _)) = items.first() {
                            state.config.font_family = chosen.clone();
                            state.font_picker_open = false;
                            state.hovered = None;
                            state.dragging_scrollbar = false;
                            state.persist_and_push();
                        }
                        return LRESULT(0);
                    } else if vk == VK_UP.0 {
                        state.font_scroll = state.font_scroll.saturating_sub(1);
                        let _ = InvalidateRect(Some(hwnd), None, false);
                        return LRESULT(0);
                    } else if vk == VK_DOWN.0 {
                        state.font_scroll = (state.font_scroll + 1).min(max_scroll);
                        let _ = InvalidateRect(Some(hwnd), None, false);
                        return LRESULT(0);
                    } else if vk == VK_PRIOR.0 {
                        state.font_scroll = state.font_scroll.saturating_sub(page);
                        let _ = InvalidateRect(Some(hwnd), None, false);
                        return LRESULT(0);
                    } else if vk == VK_NEXT.0 {
                        state.font_scroll = (state.font_scroll + page).min(max_scroll);
                        let _ = InvalidateRect(Some(hwnd), None, false);
                        return LRESULT(0);
                    }
                }
            }
            WM_APP_UPDATE_EVENT => {
                let (open_modal, close_win, status_override) = {
                    let mut guard = state.update_shared.lock().unwrap();
                    let open_m = guard.pending_open_modal;
                    guard.pending_open_modal = false;
                    let close_w = guard.pending_close_window;
                    guard.pending_close_window = false;
                    let st = guard.status_override.take();
                    (open_m, close_w, st)
                };
                if let Some(note) = status_override {
                    state.status_note = note;
                }
                if open_modal {
                    state.update_modal_open = true;
                    state.hovered = None;
                }
                let _ = InvalidateRect(Some(hwnd), None, false);
                if close_win {
                    let _ = DestroyWindow(hwnd);
                }
                return LRESULT(0);
            }
            WM_APP_SHOW_UPDATE_PROMPT => {
                if state.update_snapshot().1.is_some() {
                    state.update_modal_open = true;
                    state.hovered = None;
                    let _ = InvalidateRect(Some(hwnd), None, false);
                } else {
                    state.start_background_check(true);
                }
                return LRESULT(0);
            }
            WM_CLOSE => {
                let _ = DestroyWindow(hwnd);
                return LRESULT(0);
            }
            WM_DESTROY => {
                PostQuitMessage(0);
                return LRESULT(0);
            }
            _ => {}
        }
    } else if msg == WM_DESTROY {
        PostQuitMessage(0);
        return LRESULT(0);
    }
    DefWindowProcW(hwnd, msg, wparam, lparam)
}

fn render_offscreen_bmp_preview(
    path: &str,
    theme_override: Option<ThemeMode>,
    layout_override: Option<CandidateLayout>,
    highlight_override: Option<HighlightStyle>,
    accent_override: Option<String>,
    open_font_picker: bool,
    open_color_picker: bool,
    open_update_modal: bool,
) -> Result<(), String> {
    let (mut cfg, connected) = load_initial_config();
    if let Some(t) = theme_override {
        cfg.theme = t;
    }
    if let Some(l) = layout_override {
        cfg.layout = l;
    }
    if let Some(hl) = highlight_override {
        cfg.highlight_style = hl;
    }
    if let Some(accent) = accent_override {
        cfg.accent_color = accent;
        cfg = cfg.normalized();
    }
    let mut state = AppState::new(cfg, connected);
    if open_font_picker {
        state.open_font_picker();
    }
    if open_color_picker {
        state.open_color_picker();
    }
    if open_update_modal {
        let mut guard = state.update_shared.lock().unwrap();
        guard.phase = UpdatePhase::Available;
        guard.latest = Some(ReleaseInfo {
            tag_name: "v0.1.2".to_owned(),
            version: "0.1.2".to_owned(),
            name: "Pyn 0.1.2".to_owned(),
            body: "## 更新内容\n- 修复单字上文后接「了 / 的」候选排序\n- 新增 GitHub 自动检查更新与一键升级提示"
                .to_owned(),
            html_url: RELEASES_PAGE_URL.to_owned(),
            windows_zip_url: Some(
                "https://github.com/epstomai/Pyn-IME/releases/download/v0.1.2/Pyn-0.1.2-windows.zip"
                    .to_owned(),
            ),
            windows_zip_name: Some("Pyn-0.1.2-windows.zip".to_owned()),
            windows_zip_size: 96_501_669,
            sha256sums_url: None,
        });
        drop(guard);
        state.update_modal_open = true;
    }
    let scale = 1.5_f32;
    let w = ((LOGICAL_W as f32) * scale).round() as i32;
    let h = ((LOGICAL_H as f32) * scale).round() as i32;

    unsafe {
        let sdc = GetDC(None);
        if sdc.is_invalid() {
            return Err("GetDC failed".into());
        }
        let mdc = CreateCompatibleDC(Some(sdc));
        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                biHeight: -h,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits_ptr: *mut core::ffi::c_void = null_mut();
        let dib = CreateDIBSection(Some(sdc), &bmi, DIB_RGB_COLORS, &mut bits_ptr, None, 0)
            .map_err(|e| format!("CreateDIBSection: {e}"))?;
        let old_bmp = SelectObject(mdc, dib.into());
        let pixels = std::slice::from_raw_parts_mut(bits_ptr.cast::<u32>(), (w * h) as usize);
        render_settings_surface(mdc, pixels, w, h, scale, &mut state);
        let _ = GdiFlush();

        let row_bytes = (w * 4) as u32;
        let img_bytes = row_bytes * (h as u32);
        let file_size = 54 + img_bytes;
        let mut bmp = Vec::with_capacity(file_size as usize);
        bmp.extend_from_slice(b"BM");
        bmp.extend_from_slice(&file_size.to_le_bytes());
        bmp.extend_from_slice(&0u32.to_le_bytes());
        bmp.extend_from_slice(&54u32.to_le_bytes());
        bmp.extend_from_slice(&40u32.to_le_bytes());
        bmp.extend_from_slice(&w.to_le_bytes());
        bmp.extend_from_slice(&(-h).to_le_bytes());
        bmp.extend_from_slice(&1u16.to_le_bytes());
        bmp.extend_from_slice(&32u16.to_le_bytes());
        bmp.extend_from_slice(&0u32.to_le_bytes());
        bmp.extend_from_slice(&img_bytes.to_le_bytes());
        bmp.extend_from_slice(&0i32.to_le_bytes());
        bmp.extend_from_slice(&0i32.to_le_bytes());
        bmp.extend_from_slice(&0u32.to_le_bytes());
        bmp.extend_from_slice(&0u32.to_le_bytes());
        for &p in pixels.iter() {
            bmp.extend_from_slice(&p.to_le_bytes());
        }
        std::fs::write(path, bmp).map_err(|e| format!("write {path}: {e}"))?;

        SelectObject(mdc, old_bmp);
        let _ = DeleteObject(dib.into());
        let _ = DeleteDC(mdc);
        ReleaseDC(None, sdc);
    }
    Ok(())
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

fn main() {
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }

    let mut preview_path: Option<String> = None;
    let mut theme_override: Option<ThemeMode> = None;
    let mut layout_override: Option<CandidateLayout> = None;
    let mut highlight_override: Option<HighlightStyle> = None;
    let mut accent_override: Option<String> = None;
    let mut open_font_picker = false;
    let mut open_color_picker = false;
    let mut open_update_modal = false;
    let mut update_prompt = false;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--render-preview" => {
                preview_path = args.next();
            }
            "--open-font-picker" => {
                open_font_picker = true;
            }
            "--open-color-picker" => {
                open_color_picker = true;
            }
            "--open-update-modal" => {
                open_update_modal = true;
            }
            "--update-prompt" => {
                update_prompt = true;
            }
            "--accent" => {
                // `--accent none` forces the monochrome default.
                accent_override = args.next().map(|a| if a == "none" { String::new() } else { a });
            }
            "--theme" => {
                if let Some(t) = args.next() {
                    theme_override = match t.as_str() {
                        "dark" => Some(ThemeMode::Dark),
                        "light" => Some(ThemeMode::Light),
                        "auto" => Some(ThemeMode::Auto),
                        _ => None,
                    };
                }
            }
            "--layout" => {
                if let Some(l) = args.next() {
                    layout_override = match l.as_str() {
                        "horizontal" => Some(CandidateLayout::Horizontal),
                        "vertical" => Some(CandidateLayout::Vertical),
                        _ => None,
                    };
                }
            }
            "--highlight" => {
                if let Some(hl) = args.next() {
                    highlight_override = match hl.as_str() {
                        "subtle" => Some(HighlightStyle::Subtle),
                        "inverted" => Some(HighlightStyle::Inverted),
                        _ => None,
                    };
                }
            }
            _ => {}
        }
    }
    if let Some(ref path) = preview_path {
        if let Err(err) = render_offscreen_bmp_preview(
            path,
            theme_override,
            layout_override,
            highlight_override,
            accent_override,
            open_font_picker,
            open_color_picker,
            open_update_modal,
        ) {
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
            PCWSTR(1usize as *const u16),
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
            PCWSTR(1usize as *const u16),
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
        lpfnWndProc: Some(wnd_proc),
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

    let style = WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX;
    let (cfg, connected) = load_initial_config();
    let mut app_state = Box::new(AppState::new(cfg, connected));

    let dpi = unsafe {
        let sdc = GetDC(None);
        let d = if !sdc.is_invalid() {
            let x = GetDeviceCaps(Some(sdc), LOGPIXELSX);
            ReleaseDC(None, sdc);
            x
        } else {
            96
        };
        d.max(96) as u32
    };
    let scale = dpi as f32 / 96.0;
    let client_w = ((LOGICAL_W as f32) * scale).round() as i32;
    let client_h = ((LOGICAL_H as f32) * scale).round() as i32;
    let mut wr = RECT {
        left: 0,
        top: 0,
        right: client_w,
        bottom: client_h,
    };
    unsafe {
        let _ = AdjustWindowRectEx(&mut wr, style, false, Default::default());
    }
    let outer_w = wr.right - wr.left;
    let outer_h = wr.bottom - wr.top;
    let sw = unsafe { GetSystemMetrics(SM_CXSCREEN) };
    let sh = unsafe { GetSystemMetrics(SM_CYSCREEN) };
    let wx = ((sw - outer_w) / 2).max(0);
    let wy = ((sh - outer_h) / 2).max(0);

    let Ok(hwnd) = (unsafe {
        CreateWindowExW(
            Default::default(),
            PCWSTR(cls_w.as_ptr()),
            PCWSTR(tit_w.as_ptr()),
            style,
            wx,
            wy,
            outer_w,
            outer_h,
            None,
            None,
            Some(hinst),
            None,
        )
    }) else {
        return;
    };

    app_state.hwnd = hwnd;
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
