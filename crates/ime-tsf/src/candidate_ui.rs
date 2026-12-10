//! Floating Windows 11 DPI-aware GDI candidate window styled after Vercel's Geist UI
//! (true monochrome Light/Dark themes, modern CJK typography, SDF-antialiased pills, native DWM rounded border).

use std::cell::{Cell, RefCell};
use std::collections::HashSet;
use std::ptr::null_mut;
use std::rc::Rc;
use std::sync::{Once, OnceLock};

use ime_ipc::config::{accent_highlight, CandidateLayout, HighlightStyle, ImeConfig, ThemeMode};
use ime_ipc::pipe::to_wide_null;
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM};
use windows::Win32::Graphics::Dwm::{
    DwmSetWindowAttribute, DWMWA_BORDER_COLOR, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND,
    DWM_WINDOW_CORNER_PREFERENCE,
};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, BitBlt, ClientToScreen, CreateCompatibleDC, CreateDIBSection, CreateFontW,
    DeleteDC, DeleteObject, DrawTextW, EndPaint, EnumFontFamiliesExW, GdiFlush, GetDC,
    GetMonitorInfoW, GetTextExtentPoint32W, InvalidateRect, MonitorFromPoint, ReleaseDC,
    SelectObject, SetBkMode, SetTextColor, BITMAPINFO, BITMAPINFOHEADER, BI_RGB,
    CLEARTYPE_QUALITY, CLIP_DEFAULT_PRECIS, DEFAULT_CHARSET, DEFAULT_PITCH, DIB_RGB_COLORS,
    DT_CENTER, DT_END_ELLIPSIS, DT_LEFT, DT_NOPREFIX, DT_RIGHT, DT_SINGLELINE, DT_VCENTER,
    FF_SWISS, HDC, HFONT, HMONITOR, LOGFONTW, MONITORINFO, MONITOR_DEFAULTTONEAREST,
    OUT_DEFAULT_PRECIS, PAINTSTRUCT, SRCCOPY, TEXTMETRICW, TRANSPARENT,
};
use windows::Win32::System::Registry::{RegGetValueW, HKEY_CURRENT_USER, RRF_RT_REG_DWORD};
use windows::Win32::UI::HiDpi::{
    GetAwarenessFromDpiAwarenessContext, GetDpiForMonitor, GetDpiForWindow,
    GetWindowDpiAwarenessContext, DPI_AWARENESS_PER_MONITOR_AWARE, DPI_AWARENESS_UNAWARE,
    MDT_EFFECTIVE_DPI,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetCapture, ReleaseCapture, SetCapture, TrackMouseEvent, TME_LEAVE, TRACKMOUSEEVENT,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, GetClientRect, GetCursorPos,
    GetGUIThreadInfo, IsWindowVisible, KillTimer, LoadCursorW, RegisterClassExW, SetTimer,
    SetWindowPos, ShowWindow, CS_HREDRAW, CS_VREDRAW, GUITHREADINFO, GWLP_USERDATA,
    HWND_TOPMOST, IDC_ARROW, MA_NOACTIVATE, SET_WINDOW_POS_FLAGS, SWP_NOACTIVATE,
    SWP_SHOWWINDOW, SW_HIDE, WM_CAPTURECHANGED, WM_DPICHANGED, WM_LBUTTONDOWN, WM_LBUTTONUP,
    WM_MOUSEACTIVATE, WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_PAINT, WM_TIMER, WNDCLASSEXW,
    WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
};
use windows_core::PCWSTR;

use crate::debug_log::catch_panic;
use crate::globals::dll_hinstance;
use crate::guids::active_guids;

const TOAST_TIMER_ID: usize = 1;
const CARET_TIMER_ID: usize = 2;
const STATUS_TIMER_ID: usize = 3;
const CARET_BLINK_MS: u32 = 530;
const TOAST_MS: u32 = 850;
/// Messages longer than a mode label stay up longer.
const TOAST_LONG_MS: u32 = 1500;
const STATUS_TICK_MS: u32 = 1000;
/// `WM_MOUSELEAVE` (declared in the `Win32_UI_Controls` feature, which this crate leaves off).
const WM_MOUSELEAVE: u32 = 0x02A3;
const WHEEL_DELTA: i32 = 120;
/// Unscaled metrics shared by the layout and the page packing.
const ROW_PAD_X: i32 = 6;
const ITEM_PAD_X: i32 = 9;
const IDX_GAP: i32 = 5;
const HORIZ_GAP: i32 = 3;
/// Narrowest the window may be limited to (the vertical layout's minimum width).
const MIN_MAX_WIDTH: i32 = 176;
/// Status note: dot diameter and the gap after it.
const NOTE_DOT: i32 = 6;
const NOTE_DOT_GAP: i32 = 5;
static REGISTER_CLASS_ONCE: Once = Once::new();
static WINDOW_CLASS_NAME: OnceLock<String> = OnceLock::new();
static DETECTED_CJK_FONT: OnceLock<String> = OnceLock::new();

fn window_class_name() -> &'static str {
    WINDOW_CLASS_NAME
        .get_or_init(|| {
            let gen = active_guids().generation;
            if gen == 0 {
                "PynCandidateWnd".to_owned()
            } else {
                format!("PynCandidateWnd_g{gen:04x}")
            }
        })
        .as_str()
}

const PREFERRED_CJK_FONTS: &[&str] = &[
    "MiSans",
    "OPPO Sans 4.0",
    "HarmonyOS Sans SC",
    "Noto Sans SC",
    "Source Han Sans",
    "思源黑体",
    "Microsoft YaHei",
    "Microsoft YaHei UI",
];

#[derive(Debug, Clone, Default)]
pub struct CandidateViewState {
    pub preedit: String,
    pub mode_label: String,
    pub page_text: String,
    pub candidates: Vec<String>,
    pub selected_in_page: usize,
    pub is_toast: bool,
    /// Shown at the right of the header while typing cannot be converted (`服务未连接`,
    /// `正在加载…`); empty when the service works.
    pub status_note: String,
}

/// Mouse and timer events of the candidate window, handled by the text service.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CandidateEvent {
    /// Left click on the `n`-th (0-based) candidate of the shown page.
    Pick(usize),
    /// Mouse wheel over the window: `true` = next page.
    Page(bool),
    /// About once a second while a status note is shown.
    StatusTick,
    /// A toast shown over the candidate list (`show_toast(.., true)`) expired.
    ToastDone,
}

pub type CandidateEventHandler = Rc<dyn Fn(CandidateEvent)>;

struct PanelRenderState {
    view: CandidateViewState,
    config: ImeConfig,
    draw_fallback_border: bool,
    caret_visible: Cell<bool>,
    /// Scale the window was measured with: DPI of the monitor it was placed on / 96.
    scale: Cell<f32>,
    /// Candidate under the mouse, candidate the left button went down on, `WM_MOUSELEAVE` armed.
    hover: Cell<Option<usize>>,
    pressed: Cell<Option<usize>>,
    tracking_leave: Cell<bool>,
    /// Wheel movement not yet turned into a page step (high-resolution wheels).
    wheel_rest: Cell<i32>,
    /// Client rectangles of the painted candidates, for hit testing.
    item_rects: RefCell<Vec<RECT>>,
    /// The toast covers a candidate list that comes back when it expires.
    toast_over_list: Cell<bool>,
    on_event: RefCell<Option<CandidateEventHandler>>,
}

impl Default for PanelRenderState {
    fn default() -> Self {
        Self {
            view: CandidateViewState::default(),
            config: ImeConfig::default(),
            draw_fallback_border: false,
            caret_visible: Cell::new(true),
            scale: Cell::new(1.0),
            hover: Cell::new(None),
            pressed: Cell::new(None),
            tracking_leave: Cell::new(false),
            wheel_rest: Cell::new(0),
            item_rects: RefCell::new(Vec::new()),
            toast_over_list: Cell::new(false),
            on_event: RefCell::new(None),
        }
    }
}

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
struct GeistPalette {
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
    badge_zh_bg: Rgb,
    badge_zh_border: Rgb,
    badge_zh_fg: Rgb,
    badge_en_bg: Rgb,
    badge_en_border: Rgb,
    badge_en_fg: Rgb,
    toast_bg: Rgb,
    toast_fg: Rgb,
}

fn resolve_is_light(theme: ThemeMode) -> bool {
    match theme {
        ThemeMode::Auto => read_apps_use_light_theme(),
        ThemeMode::Dark => false,
        ThemeMode::Light => true,
    }
}

fn palette_for(cfg: &ImeConfig) -> GeistPalette {
    let is_light = resolve_is_light(cfg.theme);
    let mut pal = base_palette(is_light, cfg.highlight_style);
    if let Some(accent) = cfg.accent_rgb() {
        let hl = accent_highlight(
            accent,
            pal.bg.into(),
            pal.border.into(),
            is_light,
            cfg.highlight_style,
        );
        pal.border = hl.border.into();
        pal.badge_zh_bg = hl.badge_bg.into();
        pal.badge_zh_border = hl.badge_border.into();
        pal.badge_zh_fg = hl.badge_fg.into();
        pal.badge_en_bg = hl.solid_bg.into();
        pal.badge_en_border = hl.solid_bg.into();
        pal.badge_en_fg = hl.solid_fg.into();
        pal.sel_bg = hl.sel_bg.into();
        pal.sel_border = hl.sel_border.map(Rgb::from);
        pal.sel_fg = hl.sel_fg.into();
        pal.sel_index = hl.sel_index.into();
        pal.caret = hl.caret.into();
    }
    pal
}

fn base_palette(is_light: bool, highlight: HighlightStyle) -> GeistPalette {
    match (is_light, highlight) {
        (true, HighlightStyle::Subtle) => GeistPalette {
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
            badge_zh_bg: Rgb(0xF5, 0xF5, 0xF5),
            badge_zh_border: Rgb(0xE5, 0xE5, 0xE5),
            badge_zh_fg: Rgb(0x52, 0x52, 0x52),
            badge_en_bg: Rgb(0x17, 0x17, 0x17),
            badge_en_border: Rgb(0x17, 0x17, 0x17),
            badge_en_fg: Rgb(0xFF, 0xFF, 0xFF),
            toast_bg: Rgb(0xFF, 0xFF, 0xFF),
            toast_fg: Rgb(0x17, 0x17, 0x17),
        },
        (true, HighlightStyle::Inverted) => GeistPalette {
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
            badge_zh_bg: Rgb(0xF5, 0xF5, 0xF5),
            badge_zh_border: Rgb(0xE5, 0xE5, 0xE5),
            badge_zh_fg: Rgb(0x52, 0x52, 0x52),
            badge_en_bg: Rgb(0x17, 0x17, 0x17),
            badge_en_border: Rgb(0x17, 0x17, 0x17),
            badge_en_fg: Rgb(0xFF, 0xFF, 0xFF),
            toast_bg: Rgb(0xFF, 0xFF, 0xFF),
            toast_fg: Rgb(0x17, 0x17, 0x17),
        },
        (false, HighlightStyle::Subtle) => GeistPalette {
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
            badge_zh_bg: Rgb(0x17, 0x17, 0x17),
            badge_zh_border: Rgb(0x2E, 0x2E, 0x2E),
            badge_zh_fg: Rgb(0xA3, 0xA3, 0xA3),
            badge_en_bg: Rgb(0x26, 0x26, 0x26),
            badge_en_border: Rgb(0x45, 0x45, 0x45),
            badge_en_fg: Rgb(0xFA, 0xFA, 0xFA),
            toast_bg: Rgb(0x0A, 0x0A, 0x0A),
            toast_fg: Rgb(0xFA, 0xFA, 0xFA),
        },
        (false, HighlightStyle::Inverted) => GeistPalette {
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
            badge_zh_bg: Rgb(0x17, 0x17, 0x17),
            badge_zh_border: Rgb(0x2E, 0x2E, 0x2E),
            badge_zh_fg: Rgb(0xA3, 0xA3, 0xA3),
            badge_en_bg: Rgb(0x26, 0x26, 0x26),
            badge_en_border: Rgb(0x45, 0x45, 0x45),
            badge_en_fg: Rgb(0xFA, 0xFA, 0xFA),
            toast_bg: Rgb(0x0A, 0x0A, 0x0A),
            toast_fg: Rgb(0xFA, 0xFA, 0xFA),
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

fn enumerate_installed_fonts() -> HashSet<String> {
    let mut set = HashSet::new();
    unsafe {
        let hdc = GetDC(None);
        if !hdc.is_invalid() {
            let lf = LOGFONTW {
                lfCharSet: DEFAULT_CHARSET,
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
    }
    set
}

pub fn detect_best_cjk_font() -> &'static str {
    DETECTED_CJK_FONT
        .get_or_init(|| {
            let installed = enumerate_installed_fonts();
            for &candidate in PREFERRED_CJK_FONTS {
                if installed.contains(candidate) {
                    return candidate.to_owned();
                }
            }
            "Microsoft YaHei UI".to_owned()
        })
        .as_str()
}

fn resolve_font_face<'a>(cfg: &'a ImeConfig) -> &'a str {
    let trimmed = cfg.font_family.trim();
    if trimmed.is_empty() {
        detect_best_cjk_font()
    } else {
        trimmed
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

pub struct CandidateWindow {
    hwnd: HWND,
    state: Box<PanelRenderState>,
    last_dwm_border: Option<u32>,
    /// Last `paginate` input and result.
    page_cache: Option<(PageCacheKey, Vec<usize>)>,
}

#[derive(PartialEq)]
struct PageCacheKey {
    candidates: Vec<String>,
    page_size: usize,
    max_w: i32,
    scale_bits: u32,
    font_size: i64,
    weight: i64,
    face: String,
}

impl CandidateWindow {
    pub fn new() -> windows_core::Result<Self> {
        let hinst = dll_hinstance();
        let class_name = window_class_name();
        REGISTER_CLASS_ONCE.call_once(|| {
            let class_w = to_wide_null(class_name);
            let wc = WNDCLASSEXW {
                cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
                style: CS_HREDRAW | CS_VREDRAW,
                lpfnWndProc: Some(wnd_proc),
                hInstance: hinst,
                hCursor: unsafe { LoadCursorW(None, IDC_ARROW) }.unwrap_or_default(),
                lpszClassName: PCWSTR(class_w.as_ptr()),
                ..Default::default()
            };
            unsafe {
                RegisterClassExW(&wc);
            }
        });

        let class_w = to_wide_null(class_name);
        let title_w = to_wide_null("Pyn");
        let hwnd = unsafe {
            CreateWindowExW(
                WS_EX_NOACTIVATE | WS_EX_TOPMOST | WS_EX_TOOLWINDOW,
                PCWSTR(class_w.as_ptr()),
                PCWSTR(title_w.as_ptr()),
                WS_POPUP,
                0,
                0,
                200,
                40,
                None,
                None,
                Some(hinst),
                None,
            )?
        };

        let mut state = Box::new(PanelRenderState::default());
        let pal = palette_for(&state.config);
        let border_colorref = pal.border.to_colorref().0;
        let dwm_border_ok = unsafe {
            let corner: DWM_WINDOW_CORNER_PREFERENCE = DWMWCP_ROUND;
            let _ = DwmSetWindowAttribute(
                hwnd,
                DWMWA_WINDOW_CORNER_PREFERENCE,
                (&corner as *const DWM_WINDOW_CORNER_PREFERENCE).cast(),
                std::mem::size_of_val(&corner) as u32,
            );
            DwmSetWindowAttribute(
                hwnd,
                DWMWA_BORDER_COLOR,
                (&border_colorref as *const u32).cast(),
                std::mem::size_of_val(&border_colorref) as u32,
            )
            .is_ok()
        };
        state.draw_fallback_border = !dwm_border_ok;

        let ptr = (&*state as *const PanelRenderState) as isize;
        unsafe {
            set_window_user_data(hwnd, ptr);
        }
        Ok(Self {
            hwnd,
            state,
            last_dwm_border: dwm_border_ok.then_some(border_colorref),
            page_cache: None,
        })
    }

    pub fn set_config(&mut self, cfg: ImeConfig) {
        self.state.config = cfg;
        self.sync_dwm_border();
    }

    /// Receives clicks, wheel steps and timer ticks (see [`CandidateEvent`]).
    pub fn set_event_handler(&mut self, handler: Option<CandidateEventHandler>) {
        *self.state.on_event.borrow_mut() = handler;
    }

    /// Splits `candidates` into pages that fit the width of the monitor the window will show on
    /// (horizontal layout; at most `page_size` and at least one per page). Returns the first
    /// index of every page; `None` for the vertical layout, which keeps fixed pages.
    pub fn paginate(
        &mut self,
        candidates: &[String],
        page_size: usize,
        caret_rect: Option<RECT>,
    ) -> Option<Vec<usize>> {
        if self.state.config.layout == CandidateLayout::Vertical || candidates.is_empty() {
            return None;
        }
        let page_size = page_size.max(1);
        let place = place_for(self.hwnd, caret_rect);
        let px = |v: i32| ((v as f32) * place.scale).round() as i32;
        let max_w = max_window_width(place.work, &px);
        let cfg = &self.state.config;
        let key = PageCacheKey {
            candidates: candidates.to_vec(),
            page_size,
            max_w,
            scale_bits: place.scale.to_bits(),
            font_size: cfg.font_size as i64,
            weight: cfg.selected_weight as i64,
            face: resolve_font_face(cfg).to_owned(),
        };
        if let Some((cached, starts)) = &self.page_cache {
            if *cached == key {
                return Some(starts.clone());
            }
        }
        let starts = measure_pages(self.hwnd, candidates, page_size, cfg, max_w, &px);
        self.page_cache = Some((key, starts.clone()));
        Some(starts)
    }

    fn sync_dwm_border(&mut self) {
        let pal = palette_for(&self.state.config);
        let border_colorref = pal.border.to_colorref().0;
        if self.last_dwm_border == Some(border_colorref) {
            return;
        }
        let ok = unsafe {
            DwmSetWindowAttribute(
                self.hwnd,
                DWMWA_BORDER_COLOR,
                (&border_colorref as *const u32).cast(),
                std::mem::size_of_val(&border_colorref) as u32,
            )
            .is_ok()
        };
        self.state.draw_fallback_border = !ok;
        self.last_dwm_border = ok.then_some(border_colorref);
    }

    pub fn update_and_show(&mut self, view: CandidateViewState, caret_rect: Option<RECT>) {
        unsafe {
            let _ = KillTimer(Some(self.hwnd), TOAST_TIMER_ID);
        }
        self.state.toast_over_list.set(false);
        self.state.caret_visible.set(true);
        self.state.hover.set(None);
        // Clicks wait for the next paint to lay out the new candidates.
        self.state.pressed.set(None);
        self.state.item_rects.borrow_mut().clear();
        self.sync_dwm_border();
        self.state.view = view;
        let state_ptr = (&*self.state as *const PanelRenderState) as isize;
        unsafe {
            set_window_user_data(self.hwnd, state_ptr);
        }

        let place = place_for(self.hwnd, caret_rect);
        self.state.scale.set(place.scale);
        let px = |v: i32| ((v as f32) * place.scale).round() as i32;
        let max_win_w = max_window_width(place.work, &px);
        let (win_w, win_h) = measure_window_size(
            self.hwnd,
            &self.state.view,
            &self.state.config,
            max_win_w,
            &px,
        );
        let (x, y) = compute_window_pos_in_work(
            place.anchor_x,
            place.anchor_top,
            place.anchor_bottom,
            place.work,
            win_w,
            win_h,
            &px,
        );

        unsafe {
            let _ = SetWindowPos(
                self.hwnd,
                Some(HWND_TOPMOST),
                x,
                y,
                win_w,
                win_h,
                show_flags(),
            );
            let _ = InvalidateRect(Some(self.hwnd), None, false);
            if self.state.config.show_preedit_caret && !self.state.view.preedit.is_empty() {
                let _ = SetTimer(Some(self.hwnd), CARET_TIMER_ID, CARET_BLINK_MS, None);
            } else {
                let _ = KillTimer(Some(self.hwnd), CARET_TIMER_ID);
            }
            if self.state.view.status_note.is_empty() {
                let _ = KillTimer(Some(self.hwnd), STATUS_TIMER_ID);
            } else {
                let _ = SetTimer(Some(self.hwnd), STATUS_TIMER_ID, STATUS_TICK_MS, None);
            }
        }
    }

    pub fn show_mode_toast(&mut self, label: &str, caret_rect: Option<RECT>) {
        self.show_toast(label, caret_rect, false);
    }

    /// Shows `label` as a toast near the caret. With `over_list` it covers the candidate list
    /// for a moment and [`CandidateEvent::ToastDone`] then asks for the list back.
    pub fn show_toast(&mut self, label: &str, caret_rect: Option<RECT>, over_list: bool) {
        unsafe {
            let _ = KillTimer(Some(self.hwnd), TOAST_TIMER_ID);
            let _ = KillTimer(Some(self.hwnd), CARET_TIMER_ID);
            let _ = KillTimer(Some(self.hwnd), STATUS_TIMER_ID);
        }
        self.sync_dwm_border();
        self.state.toast_over_list.set(over_list);
        self.state.hover.set(None);
        self.state.pressed.set(None);
        self.state.item_rects.borrow_mut().clear();
        self.state.view = CandidateViewState {
            preedit: label.to_owned(),
            is_toast: true,
            ..Default::default()
        };
        let state_ptr = (&*self.state as *const PanelRenderState) as isize;
        unsafe {
            set_window_user_data(self.hwnd, state_ptr);
        }

        let place = place_for(self.hwnd, caret_rect);
        self.state.scale.set(place.scale);
        let px = |v: i32| ((v as f32) * place.scale).round() as i32;
        let (win_w, win_h) = measure_toast_size(self.hwnd, label, &self.state.config, &px);
        let (x, y) = compute_window_pos_in_work(
            place.anchor_x,
            place.anchor_top,
            place.anchor_bottom,
            place.work,
            win_w,
            win_h,
            &px,
        );
        let toast_ms = if label.chars().count() > 3 {
            TOAST_LONG_MS
        } else {
            TOAST_MS
        };

        unsafe {
            let _ = SetWindowPos(
                self.hwnd,
                Some(HWND_TOPMOST),
                x,
                y,
                win_w,
                win_h,
                show_flags(),
            );
            let _ = InvalidateRect(Some(self.hwnd), None, false);
            let _ = SetTimer(Some(self.hwnd), TOAST_TIMER_ID, toast_ms, None);
        }
    }

    pub fn hide(&self) {
        unsafe {
            let _ = KillTimer(Some(self.hwnd), TOAST_TIMER_ID);
            let _ = KillTimer(Some(self.hwnd), CARET_TIMER_ID);
            let _ = KillTimer(Some(self.hwnd), STATUS_TIMER_ID);
            if GetCapture() == self.hwnd {
                let _ = ReleaseCapture();
            }
            let _ = ShowWindow(self.hwnd, SW_HIDE);
        }
        self.state.toast_over_list.set(false);
        self.state.hover.set(None);
        self.state.pressed.set(None);
    }
}

impl Drop for CandidateWindow {
    fn drop(&mut self) {
        unsafe {
            let _ = KillTimer(Some(self.hwnd), TOAST_TIMER_ID);
            let _ = KillTimer(Some(self.hwnd), CARET_TIMER_ID);
            let _ = KillTimer(Some(self.hwnd), STATUS_TIMER_ID);
            set_window_user_data(self.hwnd, 0);
            let _ = DestroyWindow(self.hwnd);
        }
    }
}

struct PanelFonts {
    preedit: HFONT,
    cand: HFONT,
    cand_sel: HFONT,
    index: HFONT,
    meta: HFONT,
    badge: HFONT,
    toast: HFONT,
}

impl PanelFonts {
    unsafe fn create(cfg: &ImeConfig, px: &impl Fn(i32) -> i32) -> Self {
        let face = resolve_font_face(cfg);
        let base_sz = cfg.font_size.clamp(12, 22);
        let pre_sz = (base_sz - 1).max(12);
        let small_sz = (base_sz - 4).clamp(10, 14);
        let toast_sz = (base_sz - 1).clamp(13, 18);
        let sel_weight = cfg.selected_weight.clamp(400, 700) as i32;
        Self {
            preedit: create_font(face, px(pre_sz), 400),
            cand: create_font(face, px(base_sz), 400),
            cand_sel: create_font(face, px(base_sz), sel_weight),
            index: create_font("Segoe UI Variable Text", px(small_sz), 500),
            meta: create_font("Segoe UI Variable Text", px(small_sz), 500),
            badge: create_font(face, px(small_sz), 400),
            toast: create_font(face, px(toast_sz), 400),
        }
    }

    unsafe fn destroy(self) {
        let _ = DeleteObject(self.preedit.into());
        let _ = DeleteObject(self.cand.into());
        let _ = DeleteObject(self.cand_sel.into());
        let _ = DeleteObject(self.index.into());
        let _ = DeleteObject(self.meta.into());
        let _ = DeleteObject(self.badge.into());
        let _ = DeleteObject(self.toast.into());
    }
}

struct CandidateItemLayout {
    x0: i32,
    y0: i32,
    x1: i32,
    y1: i32,
    idx_w: i32,
}

struct PanelLayout {
    header_pad_x: i32,
    header_top: i32,
    header_h: i32,
    div_y: i32,
    row_pad_x: i32,
    item_pad_x: i32,
    idx_gap: i32,
    preedit_w: i32,
    page_w: i32,
    note_w: i32,
    badge_w: i32,
    badge_h: i32,
    badge_gap: i32,
    items: Vec<CandidateItemLayout>,
    win_w: i32,
    win_h: i32,
}

unsafe fn compute_panel_layout(
    hdc: HDC,
    state: &CandidateViewState,
    cfg: &ImeConfig,
    max_win_w: i32,
    fonts: &PanelFonts,
    px: &impl Fn(i32) -> i32,
) -> PanelLayout {
    let base_sz = cfg.font_size.clamp(12, 22);
    let header_pad_x = px(11);
    let header_top = px(6);
    let header_h = px((base_sz + 7).max(22));
    let header_bottom_pad = px(6);
    let div_y = header_top + header_h + header_bottom_pad;
    let row_pad_x = px(ROW_PAD_X);
    let row_pad_top = px(6);
    let row_pad_bottom = px(6);
    let row_y = div_y + 1 + row_pad_top;
    let row_h = px((base_sz + 13).max(27));
    let item_pad_x = px(ITEM_PAD_X);
    let idx_gap = px(IDX_GAP);
    let horiz_gap = px(HORIZ_GAP);
    let vert_gap = px(2);

    let badge_h = px((base_sz + 4).clamp(18, 24));
    let badge_gap = px(8);

    let old_font = SelectObject(hdc, fonts.preedit.into());
    let preedit_w = text_width(hdc, &state.preedit);

    SelectObject(hdc, fonts.meta.into());
    let page_w = text_width(hdc, &state.page_text);
    let note_w = if state.status_note.is_empty() {
        0
    } else {
        px(NOTE_DOT) + px(NOTE_DOT_GAP) + text_width(hdc, &state.status_note)
    };

    let badge_w = if state.mode_label.is_empty() {
        0
    } else {
        SelectObject(hdc, fonts.badge.into());
        (text_width(hdc, &state.mode_label) + px(10)).max(px(21))
    };

    let meta_parts = [note_w, page_w, badge_w];
    let meta_gaps = meta_parts.iter().filter(|w| **w > 0).count().saturating_sub(1) as i32;
    let right_meta_w = meta_parts.iter().sum::<i32>() + badge_gap * meta_gaps;
    let caret_extra = if cfg.show_preedit_caret && !state.preedit.is_empty() {
        px(6)
    } else {
        0
    };
    let header_content_w = preedit_w + caret_extra + px(14) + right_meta_w;
    let header_total_w = header_content_w + header_pad_x * 2;
    let max_w = max_win_w.max(px(MIN_MAX_WIDTH));

    let mut items = Vec::with_capacity(state.candidates.len());
    let (win_w, win_h) = if cfg.layout == CandidateLayout::Vertical && !state.candidates.is_empty()
    {
        let mut widest_item = 0i32;
        let mut idx_widths = Vec::with_capacity(state.candidates.len());
        for (i, cand) in state.candidates.iter().enumerate() {
            let idx_str = (i + 1).to_string();
            SelectObject(hdc, fonts.index.into());
            let idx_w = text_width(hdc, &idx_str);

            SelectObject(hdc, fonts.cand_sel.into());
            let cand_w = text_width(hdc, cand);
            widest_item = widest_item.max(item_pad_x * 2 + idx_w + idx_gap + cand_w);
            idx_widths.push(idx_w);
        }
        let win_w = header_total_w
            .max(widest_item + row_pad_x * 2)
            .clamp(px(176), max_w);
        let item_x0 = row_pad_x;
        let item_x1 = (win_w - row_pad_x).max(item_x0);
        let mut cur_y = row_y;
        for idx_w in idx_widths {
            items.push(CandidateItemLayout {
                x0: item_x0,
                y0: cur_y,
                x1: item_x1,
                y1: cur_y + row_h,
                idx_w,
            });
            cur_y += row_h + vert_gap;
        }
        let last_y1 = items.last().map(|it| it.y1).unwrap_or(row_y);
        (win_w, last_y1 + row_pad_bottom)
    } else {
        if !state.candidates.is_empty() {
            let mut cur_x = row_pad_x;
            for (i, cand) in state.candidates.iter().enumerate() {
                let idx_str = (i + 1).to_string();
                SelectObject(hdc, fonts.index.into());
                let idx_w = text_width(hdc, &idx_str);

                SelectObject(hdc, fonts.cand_sel.into());
                let cand_w = text_width(hdc, cand);

                let item_w = item_pad_x * 2 + idx_w + idx_gap + cand_w;
                let x0 = cur_x;
                let x1 = x0 + item_w;
                items.push(CandidateItemLayout {
                    x0,
                    y0: row_y,
                    x1,
                    y1: row_y + row_h,
                    idx_w,
                });
                cur_x = x1 + horiz_gap;
            }
        }
        let cands_total_w = items.last().map(|it| it.x1 + row_pad_x).unwrap_or(0);
        let win_w = header_total_w.max(cands_total_w).clamp(px(136), max_w);
        let win_h = if state.candidates.is_empty() {
            header_top * 2 + header_h
        } else {
            row_y + row_h + row_pad_bottom
        };
        (win_w, win_h)
    };

    SelectObject(hdc, old_font);

    PanelLayout {
        header_pad_x,
        header_top,
        header_h,
        div_y,
        row_pad_x,
        item_pad_x,
        idx_gap,
        preedit_w,
        page_w,
        note_w,
        badge_w,
        badge_h,
        badge_gap,
        items,
        win_w,
        win_h,
    }
}

fn measure_window_size(
    hwnd: HWND,
    state: &CandidateViewState,
    cfg: &ImeConfig,
    max_win_w: i32,
    px: &impl Fn(i32) -> i32,
) -> (i32, i32) {
    unsafe {
        let hdc = GetDC(Some(hwnd));
        if !hdc.is_invalid() {
            let fonts = PanelFonts::create(cfg, px);
            let layout = compute_panel_layout(hdc, state, cfg, max_win_w, &fonts, px);
            fonts.destroy();
            ReleaseDC(Some(hwnd), hdc);
            return (layout.win_w, layout.win_h);
        }
    }

    let base_sz = cfg.font_size.clamp(12, 22);
    let header_top = px(6);
    let header_h = px((base_sz + 7).max(22));
    let row_h = px((base_sz + 13).max(27));
    let win_w = px(156).min(max_win_w.max(px(MIN_MAX_WIDTH)));
    let win_h = if state.candidates.is_empty() {
        header_top * 2 + header_h
    } else {
        header_top + header_h + px(6) + 1 + px(6) + row_h + px(6)
    };
    (win_w, win_h)
}

fn measure_toast_size(
    hwnd: HWND,
    label: &str,
    cfg: &ImeConfig,
    px: &impl Fn(i32) -> i32,
) -> (i32, i32) {
    let toast_sz = (cfg.font_size.clamp(12, 22) - 1).clamp(13, 18);
    unsafe {
        let hdc = GetDC(Some(hwnd));
        if !hdc.is_invalid() {
            let font = create_font(resolve_font_face(cfg), px(toast_sz), 400);
            let old = SelectObject(hdc, font.into());
            let tw = text_width(hdc, label);
            SelectObject(hdc, old);
            let _ = DeleteObject(font.into());
            ReleaseDC(Some(hwnd), hdc);
            return ((tw + px(18)).max(px(38)), px(32));
        }
    }
    (px(38), px(32))
}

fn gui_caret_anchor(margin: i32, fallback_h: i32) -> Option<(i32, i32, i32)> {
    let mut gti = GUITHREADINFO {
        cbSize: std::mem::size_of::<GUITHREADINFO>() as u32,
        ..Default::default()
    };
    unsafe {
        if GetGUIThreadInfo(0, &mut gti).is_err() || gti.hwndCaret.0.is_null() {
            return None;
        }
        if gti.rcCaret.bottom <= gti.rcCaret.top && gti.rcCaret.right <= gti.rcCaret.left {
            return None;
        }
        let mut tl = POINT {
            x: gti.rcCaret.left,
            y: gti.rcCaret.top,
        };
        let mut br = POINT {
            x: gti.rcCaret.right,
            y: gti.rcCaret.bottom,
        };
        if !ClientToScreen(gti.hwndCaret, &mut tl).as_bool()
            || !ClientToScreen(gti.hwndCaret, &mut br).as_bool()
        {
            return None;
        }
        let bottom = if br.y > tl.y { br.y } else { tl.y + fallback_h };
        Some((tl.x, tl.y, bottom + margin))
    }
}

fn monitor_work_rect(
    caret_rect: Option<RECT>,
    px: &impl Fn(i32) -> i32,
) -> (i32, i32, i32, RECT, HMONITOR) {
    let margin = px(6);
    let (anchor_x, anchor_top, anchor_bottom) = match caret_rect {
        Some(rc) => (rc.left, rc.top, rc.bottom + margin),
        None => match gui_caret_anchor(margin, px(18)) {
            Some(anchor) => anchor,
            None => {
                let mut pt = POINT::default();
                unsafe {
                    let _ = GetCursorPos(&mut pt);
                }
                (pt.x, pt.y - px(20), pt.y + px(18))
            }
        },
    };

    let hmon = unsafe {
        MonitorFromPoint(
            POINT {
                x: anchor_x,
                y: anchor_bottom,
            },
            MONITOR_DEFAULTTONEAREST,
        )
    };
    let mut mi = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    let ok = unsafe { GetMonitorInfoW(hmon, &mut mi).as_bool() };
    let work = if ok {
        mi.rcWork
    } else {
        RECT {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1080,
        }
    };
    (anchor_x, anchor_top, anchor_bottom, work, hmon)
}

/// Where the window goes for `caret_rect`, and the DPI scale to draw it with there.
struct Placement {
    anchor_x: i32,
    anchor_top: i32,
    anchor_bottom: i32,
    work: RECT,
    scale: f32,
}

fn place_for(hwnd: HWND, caret_rect: Option<RECT>) -> Placement {
    let current = window_scale(hwnd);
    let cpx = |v: i32| ((v as f32) * current).round() as i32;
    let (anchor_x, anchor_top, anchor_bottom, work, hmon) = monitor_work_rect(caret_rect, &cpx);
    Placement {
        anchor_x,
        anchor_top,
        anchor_bottom,
        work,
        scale: target_scale(hwnd, hmon, current),
    }
}

fn window_scale(hwnd: HWND) -> f32 {
    let dpi = unsafe { GetDpiForWindow(hwnd) };
    if dpi == 0 {
        1.0
    } else {
        dpi as f32 / 96.0
    }
}

/// Scale for drawing on monitor `hmon`. A per-monitor-aware window uses that monitor's DPI (it
/// may be moving there from a monitor with another DPI); a system-aware window keeps the system
/// DPI and a DPI-unaware one 96, which Windows then stretches.
fn target_scale(hwnd: HWND, hmon: HMONITOR, current: f32) -> f32 {
    let awareness =
        unsafe { GetAwarenessFromDpiAwarenessContext(GetWindowDpiAwarenessContext(hwnd)) };
    if awareness == DPI_AWARENESS_UNAWARE {
        return 1.0;
    }
    if awareness == DPI_AWARENESS_PER_MONITOR_AWARE && !hmon.is_invalid() {
        let (mut dpi_x, mut dpi_y) = (0u32, 0u32);
        if unsafe { GetDpiForMonitor(hmon, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y) }.is_ok()
            && dpi_x != 0
        {
            return dpi_x as f32 / 96.0;
        }
    }
    current
}

/// Widest the window may get on a monitor with work area `work`.
fn max_window_width(work: RECT, px: &impl Fn(i32) -> i32) -> i32 {
    (work.right - work.left - px(24)).max(px(MIN_MAX_WIDTH))
}

/// Tests lay out and paint the window but never show it on the desktop.
fn show_flags() -> SET_WINDOW_POS_FLAGS {
    if cfg!(test) {
        SWP_NOACTIVATE
    } else {
        SWP_NOACTIVATE | SWP_SHOWWINDOW
    }
}

/// Measures `candidates` like the horizontal `compute_panel_layout` and packs them into pages
/// no wider than `max_w`.
fn measure_pages(
    hwnd: HWND,
    candidates: &[String],
    page_size: usize,
    cfg: &ImeConfig,
    max_w: i32,
    px: &impl Fn(i32) -> i32,
) -> Vec<usize> {
    let (idx_w, cand_w) = unsafe {
        let hdc = GetDC(Some(hwnd));
        if hdc.is_invalid() {
            return (0..candidates.len()).step_by(page_size).collect();
        }
        let fonts = PanelFonts::create(cfg, px);
        let old = SelectObject(hdc, fonts.index.into());
        let idx_w: Vec<i32> = (1..=page_size)
            .map(|i| text_width(hdc, &i.to_string()))
            .collect();
        SelectObject(hdc, fonts.cand_sel.into());
        let cand_w: Vec<i32> = candidates.iter().map(|c| text_width(hdc, c)).collect();
        SelectObject(hdc, old);
        fonts.destroy();
        ReleaseDC(Some(hwnd), hdc);
        (idx_w, cand_w)
    };
    pack_pages(
        &cand_w,
        &idx_w,
        page_size,
        max_w - px(ROW_PAD_X) * 2,
        px(ITEM_PAD_X) * 2 + px(IDX_GAP),
        px(HORIZ_GAP),
    )
}

/// Greedy page packing: item `i` on page position `j` is `fixed + idx_w[j] + cand_w[i]` wide,
/// items sit `gap` apart and a row holds at most `avail`. Every page gets at least one item and
/// at most `page_size`. Returns the first index of every page.
fn pack_pages(
    cand_w: &[i32],
    idx_w: &[i32],
    page_size: usize,
    avail: i32,
    fixed: i32,
    gap: i32,
) -> Vec<usize> {
    let label = |j: usize| idx_w.get(j).or(idx_w.last()).copied().unwrap_or(0);
    let mut starts = Vec::new();
    let mut i = 0;
    while i < cand_w.len() {
        starts.push(i);
        let mut row = fixed + label(0) + cand_w[i];
        let mut n = 1;
        i += 1;
        while i < cand_w.len() && n < page_size {
            let w = fixed + label(n) + cand_w[i];
            if row + gap + w > avail {
                break;
            }
            row += gap + w;
            n += 1;
            i += 1;
        }
    }
    starts
}

fn mix_rgb(a: Rgb, b: Rgb, t: f32) -> Rgb {
    let lerp = |x: u8, y: u8| (x as f32 + (y as f32 - x as f32) * t).round().clamp(0.0, 255.0) as u8;
    Rgb(lerp(a.0, b.0), lerp(a.1, b.1), lerp(a.2, b.2))
}

/// Amber dot of the status note, toned for light or dark panels.
fn note_dot_color(bg: Rgb) -> Rgb {
    if bg.0 as u32 + bg.1 as u32 + bg.2 as u32 > 384 {
        Rgb(0xD9, 0x77, 0x06)
    } else {
        Rgb(0xF5, 0xA5, 0x24)
    }
}

/// The window's render state (owned by its `CandidateWindow`, which clears the pointer before
/// destroying the window). Never keep it across `fire_event`: the handler may update the window.
unsafe fn panel_ref<'a>(hwnd: HWND) -> Option<&'a PanelRenderState> {
    (get_window_user_data(hwnd) as *const PanelRenderState).as_ref()
}

unsafe fn fire_event(hwnd: HWND, event: CandidateEvent) {
    let handler = panel_ref(hwnd).and_then(|p| p.on_event.borrow().clone());
    if let Some(handler) = handler {
        handler(event);
    }
}

/// Candidate (index on the page) under the client point in `lparam`.
fn hit_test(panel: &PanelRenderState, lparam: LPARAM) -> Option<usize> {
    if panel.view.is_toast {
        return None;
    }
    let x = (lparam.0 & 0xFFFF) as u16 as i16 as i32;
    let y = ((lparam.0 >> 16) & 0xFFFF) as u16 as i16 as i32;
    panel
        .item_rects
        .borrow()
        .iter()
        .take(panel.view.candidates.len())
        .position(|rc| x >= rc.left && x < rc.right && y >= rc.top && y < rc.bottom)
}

fn compute_window_pos_in_work(
    anchor_x: i32,
    anchor_top: i32,
    anchor_bottom: i32,
    work: RECT,
    win_w: i32,
    win_h: i32,
    px: &impl Fn(i32) -> i32,
) -> (i32, i32) {
    let margin = px(6);
    let max_x = (work.right - win_w).max(work.left);
    let x = anchor_x.clamp(work.left, max_x);
    let mut y = anchor_bottom;
    if y + win_h > work.bottom {
        y = anchor_top - win_h - margin;
    }
    let max_y = (work.bottom - win_h).max(work.top);
    y = y.clamp(work.top, max_y);
    (x, y)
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

/// Draws a subpixel-antialiased SDF rounded rectangle with optional crisp 1px inset stroke.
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

unsafe extern "system" fn wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    // A panic must not unwind into the host's message loop: the message then gets the default
    // handling.
    catch_panic(
        "candidate window",
        || DefWindowProcW(hwnd, msg, wparam, lparam),
        || wnd_proc_inner(hwnd, msg, wparam, lparam),
    )
}

unsafe fn wnd_proc_inner(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        windows::Win32::UI::WindowsAndMessaging::WM_ERASEBKGND => LRESULT(1),
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let hdc = BeginPaint(hwnd, &mut ps);
            let ptr = get_window_user_data(hwnd) as *const PanelRenderState;
            if !ptr.is_null() {
                paint_candidate_panel(hwnd, hdc, &*ptr);
            }
            let _ = EndPaint(hwnd, &ps);
            LRESULT(0)
        }
        // Clicks never take the focus from the document.
        WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
        // Every show re-measures the window for its monitor; keep the size it was given.
        WM_DPICHANGED => LRESULT(0),
        WM_MOUSEMOVE => {
            if let Some(panel) = panel_ref(hwnd) {
                if !panel.tracking_leave.get() {
                    let mut tme = TRACKMOUSEEVENT {
                        cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                        dwFlags: TME_LEAVE,
                        hwndTrack: hwnd,
                        dwHoverTime: 0,
                    };
                    panel.tracking_leave.set(TrackMouseEvent(&mut tme).is_ok());
                }
                let hit = hit_test(panel, lparam);
                if hit != panel.hover.get() {
                    panel.hover.set(hit);
                    let _ = InvalidateRect(Some(hwnd), None, false);
                }
            }
            LRESULT(0)
        }
        WM_MOUSELEAVE => {
            if let Some(panel) = panel_ref(hwnd) {
                panel.tracking_leave.set(false);
                if panel.hover.take().is_some() {
                    let _ = InvalidateRect(Some(hwnd), None, false);
                }
            }
            LRESULT(0)
        }
        WM_LBUTTONDOWN => {
            if let Some(panel) = panel_ref(hwnd) {
                let hit = hit_test(panel, lparam);
                panel.pressed.set(hit);
                if hit.is_some() {
                    let _ = SetCapture(hwnd);
                }
            }
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            // A click is press and release on the same candidate.
            let picked = panel_ref(hwnd).and_then(|panel| {
                panel
                    .pressed
                    .take()
                    .filter(|&down| hit_test(panel, lparam) == Some(down))
            });
            if GetCapture() == hwnd {
                let _ = ReleaseCapture();
            }
            if let Some(index) = picked {
                fire_event(hwnd, CandidateEvent::Pick(index));
            }
            LRESULT(0)
        }
        WM_CAPTURECHANGED => {
            if let Some(panel) = panel_ref(hwnd) {
                panel.pressed.set(None);
            }
            LRESULT(0)
        }
        WM_MOUSEWHEEL => {
            let delta = ((wparam.0 >> 16) & 0xFFFF) as u16 as i16 as i32;
            let mut steps = Vec::new();
            if let Some(panel) = panel_ref(hwnd) {
                if !panel.view.is_toast && !panel.view.candidates.is_empty() {
                    let mut rest = panel.wheel_rest.get() + delta;
                    while rest >= WHEEL_DELTA {
                        steps.push(false);
                        rest -= WHEEL_DELTA;
                    }
                    while rest <= -WHEEL_DELTA {
                        steps.push(true);
                        rest += WHEEL_DELTA;
                    }
                    panel.wheel_rest.set(rest);
                }
            }
            for next_page in steps {
                fire_event(hwnd, CandidateEvent::Page(next_page));
            }
            LRESULT(0)
        }
        WM_TIMER => {
            if wparam.0 == TOAST_TIMER_ID {
                let _ = KillTimer(Some(hwnd), TOAST_TIMER_ID);
                let restore = panel_ref(hwnd).is_some_and(|p| p.toast_over_list.replace(false));
                if restore {
                    fire_event(hwnd, CandidateEvent::ToastDone);
                }
                // Hide unless the handler brought the candidate list back.
                if panel_ref(hwnd).is_none_or(|p| p.view.is_toast) {
                    let _ = ShowWindow(hwnd, SW_HIDE);
                }
            } else if wparam.0 == STATUS_TIMER_ID {
                let active = panel_ref(hwnd)
                    .is_some_and(|p| !p.view.is_toast && !p.view.status_note.is_empty())
                    && IsWindowVisible(hwnd).as_bool();
                if active {
                    fire_event(hwnd, CandidateEvent::StatusTick);
                } else {
                    let _ = KillTimer(Some(hwnd), STATUS_TIMER_ID);
                }
            } else if wparam.0 == CARET_TIMER_ID {
                let ptr = get_window_user_data(hwnd) as *const PanelRenderState;
                if !ptr.is_null() {
                    let panel = &*ptr;
                    if panel.config.show_preedit_caret
                        && !panel.view.is_toast
                        && !panel.view.preedit.is_empty()
                    {
                        panel.caret_visible.set(!panel.caret_visible.get());
                        let _ = InvalidateRect(Some(hwnd), None, false);
                    } else {
                        let _ = KillTimer(Some(hwnd), CARET_TIMER_ID);
                    }
                }
            }
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

unsafe fn paint_candidate_panel(hwnd: HWND, hdc: HDC, panel: &PanelRenderState) {
    let mut rc = RECT::default();
    let _ = GetClientRect(hwnd, &mut rc);
    let w = (rc.right - rc.left).max(1);
    let h = (rc.bottom - rc.top).max(1);

    // Paint with the scale the window was measured with (the DPI of its monitor).
    let scale = panel.scale.get();
    let pal = palette_for(&panel.config);

    let mem_dc = CreateCompatibleDC(Some(hdc));
    let bmi = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: w,
            biHeight: -h, // top-down DIB
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut bits_ptr: *mut core::ffi::c_void = null_mut();
    let Ok(dib) = CreateDIBSection(
        Some(hdc),
        &bmi,
        DIB_RGB_COLORS,
        &mut bits_ptr,
        None,
        0,
    ) else {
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
    render_panel_into_surface(mem_dc, pixels, w, h, scale, pal, panel);

    let _ = BitBlt(hdc, 0, 0, w, h, Some(mem_dc), 0, 0, SRCCOPY);
    SelectObject(mem_dc, old_bmp);
    let _ = DeleteObject(dib.into());
    let _ = DeleteDC(mem_dc);
}

unsafe fn render_panel_into_surface(
    mem_dc: HDC,
    pixels: &mut [u32],
    w: i32,
    h: i32,
    scale: f32,
    pal: GeistPalette,
    panel: &PanelRenderState,
) {
    let px = |v: i32| ((v as f32) * scale).round() as i32;
    let state = &panel.view;
    let cfg = &panel.config;

    let surface_bg = if state.is_toast { pal.toast_bg } else { pal.bg };
    pixels.fill(surface_bg.to_bgra());

    if panel.draw_fallback_border {
        fill_rect_px(pixels, w, h, 0, 0, w, 1, pal.border);
        fill_rect_px(pixels, w, h, 0, h - 1, w, h, pal.border);
        fill_rect_px(pixels, w, h, 0, 0, 1, h, pal.border);
        fill_rect_px(pixels, w, h, w - 1, 0, w, h, pal.border);
    }

    SetBkMode(mem_dc, TRANSPARENT);
    let fonts = PanelFonts::create(cfg, &px);
    let old_font = SelectObject(mem_dc, fonts.preedit.into());

    if state.is_toast {
        panel.item_rects.borrow_mut().clear();
        let _ = GdiFlush();
        SelectObject(mem_dc, fonts.toast.into());
        SetTextColor(mem_dc, pal.toast_fg.to_colorref());
        let mut toast_w: Vec<u16> = state.preedit.encode_utf16().collect();
        let mut toast_rc = RECT {
            left: 0,
            top: px(1),
            right: w,
            bottom: h,
        };
        if !toast_w.is_empty() {
            DrawTextW(
                mem_dc,
                &mut toast_w,
                &mut toast_rc,
                DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
            );
        }
    } else {
        let layout = compute_panel_layout(mem_dc, state, cfg, w, &fonts, &px);
        *panel.item_rects.borrow_mut() = layout
            .items
            .iter()
            .map(|it| RECT {
                left: it.x0,
                top: it.y0,
                right: it.x1.min(w),
                bottom: it.y1,
            })
            .collect();

        // 1. Pre-draw vector geometry into the 32bpp DIB before ClearType text.
        // Header mode <Kbd> badge pill (right-aligned)
        let badge_x1 = w - layout.header_pad_x;
        let badge_x0 = (badge_x1 - layout.badge_w).max(layout.header_pad_x);
        let badge_y0 = layout.header_top + (layout.header_h - layout.badge_h) / 2;
        let badge_y1 = badge_y0 + layout.badge_h;
        let is_en_badge = state.mode_label == "英";
        if layout.badge_w > 0 && badge_x1 > badge_x0 {
            let (b_bg, b_border) = if is_en_badge {
                (pal.badge_en_bg, pal.badge_en_border)
            } else {
                (pal.badge_zh_bg, pal.badge_zh_border)
            };
            draw_aa_rounded_rect(
                pixels,
                w,
                h,
                badge_x0,
                badge_y0,
                badge_x1,
                badge_y1,
                4.5 * scale,
                b_bg,
                Some(b_border),
            );
        }

        // Right-aligned header meta, right to left: mode badge, page text, status note.
        let page_right = if layout.badge_w > 0 {
            badge_x0 - layout.badge_gap
        } else {
            w - layout.header_pad_x
        };
        let note_right = if layout.page_w > 0 {
            page_right - layout.page_w - layout.badge_gap
        } else {
            page_right
        };
        let note_left = note_right - layout.note_w;
        let meta_left = if layout.note_w > 0 {
            note_left
        } else if layout.page_w > 0 {
            page_right - layout.page_w
        } else if layout.badge_w > 0 {
            badge_x0
        } else {
            w - layout.header_pad_x
        };
        let show_note = layout.note_w > 0 && note_left >= layout.header_pad_x;
        if show_note {
            let d = px(NOTE_DOT);
            let dot_y0 = layout.header_top + (layout.header_h - d) / 2;
            draw_aa_rounded_rect(
                pixels,
                w,
                h,
                note_left,
                dot_y0,
                note_left + d,
                dot_y0 + d,
                d as f32 / 2.0,
                note_dot_color(pal.bg),
                None,
            );
        }

        // Subtle vertical preedit cursor bar right after preedit text
        let pre_right = (meta_left - px(8)).max(layout.header_pad_x);
        if cfg.show_preedit_caret
            && panel.caret_visible.get()
            && !state.preedit.is_empty()
            && layout.header_pad_x + layout.preedit_w + px(5) <= pre_right
        {
            let pre_sz = (cfg.font_size.clamp(12, 22) - 1).max(12);
            let caret_x = layout.header_pad_x + layout.preedit_w + px(3);
            let caret_w = (scale.floor() as i32).max(1);
            let caret_h = px(pre_sz + 3).min(layout.header_h - px(2)).max(px(12));
            let caret_y0 = layout.header_top + (layout.header_h - caret_h) / 2;
            fill_rect_px(
                pixels,
                w,
                h,
                caret_x,
                caret_y0,
                caret_x + caret_w,
                caret_y0 + caret_h,
                pal.caret,
            );
        }

        // Full-bleed Geist hairline divider + selected candidate pill
        let max_cand_right = (w - layout.row_pad_x).max(layout.row_pad_x);
        if !state.candidates.is_empty() {
            let div_x0 = if panel.draw_fallback_border { 1 } else { 0 };
            let div_x1 = if panel.draw_fallback_border { w - 1 } else { w };
            fill_rect_px(pixels, w, h, div_x0, layout.div_y, div_x1, layout.div_y + 1, pal.divider);

            if let Some(hovered) = panel
                .hover
                .get()
                .filter(|&i| i != state.selected_in_page)
                .and_then(|i| layout.items.get(i))
            {
                if hovered.x0 < max_cand_right {
                    draw_aa_rounded_rect(
                        pixels,
                        w,
                        h,
                        hovered.x0,
                        hovered.y0,
                        hovered.x1.min(max_cand_right),
                        hovered.y1,
                        6.0 * scale,
                        mix_rgb(pal.bg, pal.sel_bg, 0.6),
                        None,
                    );
                }
            }
            if let Some(sel_item) = layout.items.get(state.selected_in_page) {
                if sel_item.x0 < max_cand_right {
                    let sel_x1 = sel_item.x1.min(max_cand_right);
                    draw_aa_rounded_rect(
                        pixels,
                        w,
                        h,
                        sel_item.x0,
                        sel_item.y0,
                        sel_x1,
                        sel_item.y1,
                        6.0 * scale,
                        pal.sel_bg,
                        pal.sel_border,
                    );
                }
            }
        }

        let _ = GdiFlush();

        // 2. Draw crisp native ClearType text on top of the opaque antialiased surfaces.
        SelectObject(mem_dc, fonts.preedit.into());
        SetTextColor(mem_dc, pal.preedit.to_colorref());
        let mut pre_w: Vec<u16> = state.preedit.encode_utf16().collect();
        let mut pre_rc = RECT {
            left: layout.header_pad_x,
            top: layout.header_top,
            right: pre_right,
            bottom: layout.header_top + layout.header_h,
        };
        if !pre_w.is_empty() && pre_rc.right > pre_rc.left {
            DrawTextW(
                mem_dc,
                &mut pre_w,
                &mut pre_rc,
                DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX | DT_END_ELLIPSIS,
            );
        }

        if layout.page_w > 0 {
            SelectObject(mem_dc, fonts.meta.into());
            SetTextColor(mem_dc, pal.muted.to_colorref());
            let page_right = if layout.badge_w > 0 {
                badge_x0 - layout.badge_gap
            } else {
                w - layout.header_pad_x
            };
            let mut page_w_utf16: Vec<u16> = state.page_text.encode_utf16().collect();
            let mut page_rc = RECT {
                left: (page_right - layout.page_w - px(2)).max(layout.header_pad_x),
                top: layout.header_top,
                right: page_right,
                bottom: layout.header_top + layout.header_h,
            };
            if page_rc.right > page_rc.left {
                DrawTextW(
                    mem_dc,
                    &mut page_w_utf16,
                    &mut page_rc,
                    DT_RIGHT | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
                );
            }
        }

        if show_note {
            SelectObject(mem_dc, fonts.meta.into());
            SetTextColor(mem_dc, pal.muted.to_colorref());
            let mut note_utf16: Vec<u16> = state.status_note.encode_utf16().collect();
            let mut note_rc = RECT {
                left: note_left + px(NOTE_DOT) + px(NOTE_DOT_GAP),
                top: layout.header_top,
                right: note_right,
                bottom: layout.header_top + layout.header_h,
            };
            if note_rc.right > note_rc.left {
                DrawTextW(
                    mem_dc,
                    &mut note_utf16,
                    &mut note_rc,
                    DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
                );
            }
        }

        if layout.badge_w > 0 && badge_x1 > badge_x0 {
            SelectObject(mem_dc, fonts.badge.into());
            let badge_fg = if is_en_badge {
                pal.badge_en_fg
            } else {
                pal.badge_zh_fg
            };
            SetTextColor(mem_dc, badge_fg.to_colorref());
            let mut badge_utf16: Vec<u16> = state.mode_label.encode_utf16().collect();
            let mut badge_rc = RECT {
                left: badge_x0,
                top: badge_y0 + px(1),
                right: badge_x1,
                bottom: badge_y1,
            };
            DrawTextW(
                mem_dc,
                &mut badge_utf16,
                &mut badge_rc,
                DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
            );
        }

        if !state.candidates.is_empty() {
            for (i, (cand, item)) in state
                .candidates
                .iter()
                .zip(layout.items.iter())
                .enumerate()
            {
                if item.x0 >= max_cand_right {
                    break;
                }
                let x1_clamped = item.x1.min(max_cand_right);
                let is_sel = i == state.selected_in_page;

                let idx_left = item.x0 + layout.item_pad_x;
                let idx_right = (idx_left + item.idx_w).min(x1_clamped);
                if idx_right > idx_left {
                    SelectObject(mem_dc, fonts.index.into());
                    SetTextColor(
                        mem_dc,
                        if is_sel { pal.sel_index } else { pal.index }.to_colorref(),
                    );
                    let mut idx_utf16: Vec<u16> = (i + 1).to_string().encode_utf16().collect();
                    let mut idx_rc = RECT {
                        left: idx_left,
                        top: item.y0 + px(1),
                        right: idx_right,
                        bottom: item.y1,
                    };
                    DrawTextW(
                        mem_dc,
                        &mut idx_utf16,
                        &mut idx_rc,
                        DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
                    );
                }

                let text_left = idx_left + item.idx_w + layout.idx_gap;
                let text_right = (x1_clamped - layout.item_pad_x + px(2)).min(x1_clamped);
                if text_right > text_left {
                    SelectObject(
                        mem_dc,
                        if is_sel { fonts.cand_sel } else { fonts.cand }.into(),
                    );
                    SetTextColor(
                        mem_dc,
                        if is_sel { pal.sel_fg } else { pal.text }.to_colorref(),
                    );
                    let mut cand_utf16: Vec<u16> = cand.encode_utf16().collect();
                    let mut cand_rc = RECT {
                        left: text_left,
                        top: item.y0 + px(1),
                        right: text_right,
                        bottom: item.y1,
                    };
                    DrawTextW(
                        mem_dc,
                        &mut cand_utf16,
                        &mut cand_rc,
                        DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX | DT_END_ELLIPSIS,
                    );
                }
            }
        }
    }

    SelectObject(mem_dc, old_font);
    fonts.destroy();
}

#[cfg(test)]
mod tests {
    use super::*;

    fn view(cands: &[&str]) -> CandidateViewState {
        CandidateViewState {
            preedit: "nihao".into(),
            mode_label: "中".into(),
            page_text: "1/2".into(),
            candidates: cands.iter().map(|c| c.to_string()).collect(),
            selected_in_page: 0,
            is_toast: false,
            status_note: String::new(),
        }
    }

    #[test]
    fn horizontal_and_vertical_layout_measure_properly() {
        let mut wnd = CandidateWindow::new().unwrap();
        let px = |v: i32| v;
        let cfg_h = ImeConfig::default();
        let mut cfg_v = ImeConfig::default();
        cfg_v.layout = CandidateLayout::Vertical;

        let view_two = view(&["你好", "拟好"]);
        let view_five = view(&["你好", "拟好", "霓好", "尼好", "泥好"]);

        let (w2, h2) = measure_window_size(wnd.hwnd, &view_two, &cfg_h, 960, &px);
        let (w5, h5) = measure_window_size(wnd.hwnd, &view_five, &cfg_h, 960, &px);
        assert_eq!(h2, h5);
        assert!(w5 > h5);
        assert!(w5 > w2);

        let (vw, vh) = measure_window_size(wnd.hwnd, &view_five, &cfg_v, 960, &px);
        assert!(vh > vw);
        assert!(vh > h5);

        // A status note widens the header, not the rows.
        let mut noted = view_two.clone();
        noted.status_note = "服务未连接".into();
        let (wn, hn) = measure_window_size(wnd.hwnd, &noted, &cfg_h, 960, &px);
        assert!(wn > w2);
        assert_eq!(hn, h2);

        // Tests never show the window (see `show_flags`), they only run the code paths.
        wnd.set_config(cfg_h);
        wnd.update_and_show(view_five.clone(), None);
        let mut view_sel = view_five;
        view_sel.selected_in_page = 3;
        wnd.update_and_show(view_sel, None);
        wnd.update_and_show(noted, None);
        wnd.show_mode_toast("英", None);
        wnd.show_toast("已删除学习记录", None, true);
        assert!(wnd.state.toast_over_list.get());
        wnd.hide();
        assert!(!wnd.state.toast_over_list.get());
        assert!(!unsafe { IsWindowVisible(wnd.hwnd) }.as_bool());
    }

    #[test]
    fn pages_pack_to_width_and_page_size() {
        // Items of 4 + 2 + 10 = 16 in rows of 40 with gaps of 1: two per page.
        assert_eq!(pack_pages(&[10; 5], &[2; 5], 5, 40, 4, 1), vec![0, 2, 4]);
        // The page size still caps a wide row.
        assert_eq!(pack_pages(&[1; 5], &[1; 3], 3, 1000, 1, 1), vec![0, 3]);
        // A candidate wider than the row gets a page of its own.
        assert_eq!(pack_pages(&[100, 5, 5], &[1; 3], 3, 40, 1, 1), vec![0, 1]);
        assert!(pack_pages(&[], &[1; 3], 3, 40, 1, 1).is_empty());
    }

    #[test]
    fn paginate_fits_the_monitor_and_is_cached() {
        let mut wnd = CandidateWindow::new().unwrap();
        let short: Vec<String> = (0..20).map(|i| format!("词{i}")).collect();
        let starts = wnd.paginate(&short, 9, None).expect("horizontal layout packs pages");
        assert_eq!(starts[0], 0);
        assert!(starts.windows(2).all(|w| w[1] > w[0] && w[1] - w[0] <= 9));
        assert_eq!(wnd.paginate(&short, 9, None), Some(starts));
        // Candidates wider than any monitor get a page each and stay selectable.
        let long: Vec<String> = (0..6)
            .map(|i| format!("{i}{}", "很长的候选词".repeat(60)))
            .collect();
        assert_eq!(wnd.paginate(&long, 9, None), Some((0..6).collect()));
        wnd.set_config(ImeConfig {
            layout: CandidateLayout::Vertical,
            ..Default::default()
        });
        assert_eq!(wnd.paginate(&short, 9, None), None);
    }

    #[test]
    fn mouse_clicks_wheel_and_activation_are_reported() {
        let mut wnd = CandidateWindow::new().unwrap();
        let seen = Rc::new(RefCell::new(Vec::new()));
        let sink = Rc::clone(&seen);
        wnd.set_event_handler(Some(Rc::new(move |ev| sink.borrow_mut().push(ev))));
        wnd.update_and_show(view(&["你好", "拟好"]), None);
        // Nothing is painted while hidden: give the hit test known rectangles.
        *wnd.state.item_rects.borrow_mut() = vec![
            RECT {
                left: 0,
                top: 0,
                right: 50,
                bottom: 20,
            },
            RECT {
                left: 60,
                top: 0,
                right: 110,
                bottom: 20,
            },
        ];
        let at = |x: i32, y: i32| LPARAM(((y as isize) << 16) | (x as isize & 0xFFFF));
        let wheel = |delta: i32| WPARAM((delta as u16 as usize) << 16);
        unsafe {
            let activate = wnd_proc(wnd.hwnd, WM_MOUSEACTIVATE, WPARAM(0), LPARAM(0));
            assert_eq!(activate.0, MA_NOACTIVATE as isize);
            wnd_proc(wnd.hwnd, WM_MOUSEMOVE, WPARAM(0), at(70, 5));
            assert_eq!(wnd.state.hover.get(), Some(1));
            // Press on one candidate and release on another: no pick.
            wnd_proc(wnd.hwnd, WM_LBUTTONDOWN, WPARAM(1), at(10, 5));
            wnd_proc(wnd.hwnd, WM_LBUTTONUP, WPARAM(0), at(70, 5));
            // Press and release on the second one: pick it.
            wnd_proc(wnd.hwnd, WM_LBUTTONDOWN, WPARAM(1), at(70, 5));
            wnd_proc(wnd.hwnd, WM_LBUTTONUP, WPARAM(0), at(72, 6));
            // One notch down, then two half notches up.
            wnd_proc(wnd.hwnd, WM_MOUSEWHEEL, wheel(-120), LPARAM(0));
            wnd_proc(wnd.hwnd, WM_MOUSEWHEEL, wheel(60), LPARAM(0));
            wnd_proc(wnd.hwnd, WM_MOUSEWHEEL, wheel(60), LPARAM(0));
            wnd_proc(wnd.hwnd, WM_MOUSELEAVE, WPARAM(0), LPARAM(0));
        }
        assert_eq!(wnd.state.hover.get(), None);
        assert_eq!(
            *seen.borrow(),
            vec![
                CandidateEvent::Pick(1),
                CandidateEvent::Page(true),
                CandidateEvent::Page(false)
            ]
        );
        wnd.hide();
    }

    #[test]
    fn rgb_conversions_and_font_detection_work() {
        let c = Rgb(0x12, 0x34, 0x56);
        assert_eq!(c.to_colorref().0, 0x0056_3412);
        assert_eq!(c.to_bgra(), 0xFF12_3456);
        assert!(!detect_best_cjk_font().is_empty());
        assert_eq!(mix_rgb(Rgb(0, 0, 0), Rgb(200, 100, 50), 0.5), Rgb(100, 50, 25));
    }
}
