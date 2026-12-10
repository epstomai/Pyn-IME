//! Window procedure and placement: initial size fitted to the monitor work area, a minimum
//! size, per-monitor DPI changes, work-area / theme / contrast changes, scrolling, timers and
//! background-request results.

use super::*;
use crate::actions::{drag_main_scroll, handle_click};
use crate::nav::FocusKey;

fn scaled(v: i32, dpi: u32) -> i32 {
    ((v as i64 * dpi as i64 + 48) / 96) as i32
}

/// Outer window size for a logical client size at `dpi`.
pub(crate) fn outer_size(client_w: i32, client_h: i32, dpi: u32) -> (i32, i32) {
    let mut rc = RECT {
        left: 0,
        top: 0,
        right: scaled(client_w, dpi),
        bottom: scaled(client_h, dpi),
    };
    unsafe {
        let _ =
            AdjustWindowRectExForDpi(&mut rc, WS_OVERLAPPEDWINDOW, false, WINDOW_EX_STYLE(0), dpi);
    }
    (rc.right - rc.left, rc.bottom - rc.top)
}

/// Fits a `w` x `h` window into `work` (keeping `margin` free when there is room), centered.
/// Returns `(x, y, w, h)`.
pub(crate) fn fit_rect(
    work: RECT,
    w: i32,
    h: i32,
    min_w: i32,
    min_h: i32,
    margin: i32,
) -> (i32, i32, i32, i32) {
    let work_w = (work.right - work.left).max(1);
    let work_h = (work.bottom - work.top).max(1);
    let ww = w.min(work_w - 2 * margin).max(min_w).min(work_w);
    let hh = h.min(work_h - 2 * margin).max(min_h).min(work_h);
    (
        work.left + (work_w - ww) / 2,
        work.top + (work_h - hh) / 2,
        ww,
        hh,
    )
}

/// Where the window opens: preferred size, shrunk to the work area of the monitor under the
/// mouse, centered there. Returns `(x, y, w, h)`.
pub(crate) fn initial_placement() -> (i32, i32, i32, i32) {
    let area = sys::monitor_at_cursor().unwrap_or_else(|| sys::MonitorArea {
        work: RECT {
            left: 0,
            top: 0,
            right: unsafe { GetSystemMetrics(SM_CXSCREEN) },
            bottom: unsafe { GetSystemMetrics(SM_CYSCREEN) },
        },
        dpi: 96,
    });
    let (w, h) = outer_size(INITIAL_W, INITIAL_H, area.dpi);
    let (min_w, min_h) = outer_size(MIN_W, MIN_H, area.dpi);
    fit_rect(area.work, w, h, min_w, min_h, scaled(16, area.dpi))
}

/// After the taskbar / work area changed: pull the window back inside and shrink it if needed.
unsafe fn fit_window_to_work_area(hwnd: HWND) {
    if IsIconic(hwnd).as_bool() || IsZoomed(hwnd).as_bool() {
        return;
    }
    let Some(area) = sys::monitor_of_window(hwnd) else {
        return;
    };
    let mut rc = RECT::default();
    if GetWindowRect(hwnd, &mut rc).is_err() {
        return;
    }
    let work = area.work;
    let w = (rc.right - rc.left).min(work.right - work.left);
    let h = (rc.bottom - rc.top).min(work.bottom - work.top);
    let x = rc.left.clamp(work.left, work.right - w);
    let y = rc.top.clamp(work.top, work.bottom - h);
    if (x, y, w, h) != (rc.left, rc.top, rc.right - rc.left, rc.bottom - rc.top) {
        let _ = SetWindowPos(hwnd, None, x, y, w, h, SWP_NOZORDER | SWP_NOACTIVATE);
    }
}

fn signed_lo_hi(lp: isize) -> (i32, i32) {
    let x = ((lp & 0xFFFF) as u16) as i16 as i32;
    let y = (((lp >> 16) & 0xFFFF) as u16) as i16 as i32;
    (x, y)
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
    pages::render_settings_surface(mem_dc, pixels, w, h, scale, state);
    let _ = BitBlt(hdc, 0, 0, w, h, Some(mem_dc), 0, 0, SRCCOPY);
    SelectObject(mem_dc, old_bmp);
    let _ = DeleteObject(dib.into());
    let _ = DeleteDC(mem_dc);
}

/// Keeps the system caret and the IME composition window at the search box caret, so the
/// candidate window of an input method (and screen magnifiers) follow it.
unsafe fn sync_text_caret(hwnd: HWND, state: &mut AppState) {
    let caret = if state.focus == Some(FocusKey::Action(ControlAction::DictSearchBox))
        && state.confirm.is_none()
        && !state.update_modal_open
    {
        state.dict.caret
    } else {
        None
    };
    match caret {
        Some(rc) => {
            if !state.sys_caret {
                state.sys_caret = sys::create_caret(hwnd, rc.bottom - rc.top);
            }
            sys::move_caret(hwnd, rc);
        }
        None if state.sys_caret => {
            sys::destroy_caret();
            state.sys_caret = false;
        }
        None => {}
    }
}

pub(crate) unsafe extern "system" fn wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if msg == WM_ERASEBKGND {
        return LRESULT(1);
    }
    if msg == WM_GETMINMAXINFO {
        // Also sent during CreateWindowEx, before the state pointer is attached.
        let dpi = match GetDpiForWindow(hwnd) {
            0 => 96,
            d => d,
        };
        let (min_w, min_h) = outer_size(MIN_W, MIN_H, dpi);
        if let Some(mmi) = (lparam.0 as *mut MINMAXINFO).as_mut() {
            mmi.ptMinTrackSize = POINT { x: min_w, y: min_h };
        }
        return LRESULT(0);
    }
    let ptr = get_window_user_data(hwnd) as *mut AppState;
    if ptr.is_null() {
        if msg == WM_DESTROY {
            PostQuitMessage(0);
            return LRESULT(0);
        }
        return DefWindowProcW(hwnd, msg, wparam, lparam);
    }
    let state = &mut *ptr;
    match msg {
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let hdc = BeginPaint(hwnd, &mut ps);
            paint_window(hwnd, hdc, state);
            let _ = EndPaint(hwnd, &ps);
            sync_text_caret(hwnd, state);
            return LRESULT(0);
        }
        WM_SIZE => {
            state.invalidate();
            return LRESULT(0);
        }
        WM_DPICHANGED => {
            let new_dpi = (wparam.0 & 0xFFFF) as u32;
            if new_dpi > 0 && state.dpi > 0 && new_dpi != state.dpi {
                for s in state.scroll.iter_mut() {
                    *s = (*s as i64 * new_dpi as i64 / state.dpi as i64) as i32;
                }
            }
            if new_dpi > 0 {
                state.dpi = new_dpi;
            }
            if let Some(rc) = (lparam.0 as *const RECT).as_ref() {
                let _ = SetWindowPos(
                    hwnd,
                    None,
                    rc.left,
                    rc.top,
                    rc.right - rc.left,
                    rc.bottom - rc.top,
                    SWP_NOZORDER | SWP_NOACTIVATE,
                );
            }
            state.invalidate();
            return LRESULT(0);
        }
        WM_SETTINGCHANGE | WM_SYSCOLORCHANGE | WM_THEMECHANGED => {
            state.high_contrast = sys::high_contrast_enabled();
            sync_titlebar_theme(
                hwnd,
                state.config.theme,
                state.high_contrast,
                &mut state.last_dark_titlebar,
            );
            if msg == WM_SETTINGCHANGE && wparam.0 as u32 == SPI_SETWORKAREA.0 {
                fit_window_to_work_area(hwnd);
            }
            if msg == WM_SETTINGCHANGE && wparam.0 as u32 == SPI_SETHIGHCONTRAST.0 {
                state.hovered = None;
            }
            state.invalidate();
        }
        WM_SETCURSOR => {
            if ((lparam.0 & 0xFFFF) as u32) == HTCLIENT {
                if let Ok(cur) = LoadCursorW(
                    None,
                    if state.hovered.is_some() {
                        IDC_HAND
                    } else {
                        IDC_ARROW
                    },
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
                state.invalidate();
                return LRESULT(0);
            }
            if state.dragging_scrollbar && state.font_picker_open {
                scroll_to_track_y(state, y);
                state.invalidate();
                return LRESULT(0);
            }
            if state.main_drag.is_some() {
                drag_main_scroll(state, y);
                state.invalidate();
                return LRESULT(0);
            }
            let overlay_open = state.update_modal_open
                || state.confirm.is_some()
                || state.font_picker_open
                || state.color_picker_open;
            let over_bar = !overlay_open && rect_contains(state.main_track, x, y);
            let hit = if over_bar { None } else { state.hit_at(x, y) };
            if let Ok(cur) = LoadCursorW(None, if hit.is_some() { IDC_HAND } else { IDC_ARROW }) {
                SetCursor(Some(cur));
            }
            if hit != state.hovered || over_bar != state.scroll_hover {
                state.hovered = hit;
                state.scroll_hover = over_bar;
                state.invalidate();
            }
            return LRESULT(0);
        }
        WM_MOUSELEAVE => {
            state.tracking_mouse = false;
            if state.hovered.is_some() || state.scroll_hover {
                state.hovered = None;
                state.scroll_hover = false;
                state.invalidate();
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
                state.invalidate();
                return LRESULT(0);
            }
            if state.dragging_scrollbar || state.main_drag.is_some() {
                state.dragging_scrollbar = false;
                state.main_drag = None;
                let _ = ReleaseCapture();
                state.invalidate();
                return LRESULT(0);
            }
        }
        WM_CAPTURECHANGED => {
            if state.picker_drag.take().is_some() {
                state.picker_flush();
            }
            state.dragging_scrollbar = false;
            state.main_drag = None;
            state.invalidate();
            return LRESULT(0);
        }
        WM_MOUSEWHEEL => {
            let delta = ((wparam.0 >> 16) as u16) as i16 as i32;
            if state.font_picker_open {
                let step = ((delta.unsigned_abs() as usize) / 120).max(1) * 3;
                let max_scroll = state
                    .font_total_items
                    .saturating_sub(state.font_visible_rows);
                if delta > 0 {
                    state.font_scroll = state.font_scroll.saturating_sub(step);
                } else if delta < 0 {
                    state.font_scroll = (state.font_scroll + step).min(max_scroll);
                }
                state.invalidate();
                return LRESULT(0);
            }
            if state.color_picker_open || state.update_modal_open || state.confirm.is_some() {
                return LRESULT(0);
            }
            let view_h = state.viewport.bottom - state.viewport.top;
            let line = ((20.0 * state.scale).round() as i32).max(1);
            let lines = sys::wheel_scroll_lines();
            let per_notch = if lines == u32::MAX {
                (view_h - 2 * line).max(line)
            } else {
                (lines.min(20) as i32) * line
            };
            if state.scroll_by(-(delta * per_notch / 120)) {
                state.invalidate();
            }
            return LRESULT(0);
        }
        WM_CHAR => {
            let code = wparam.0 as u32;
            if state.color_picker_open {
                if let Some(ch) = char::from_u32(code) {
                    state.picker_type_hex(ch);
                    state.invalidate();
                }
                return LRESULT(0);
            }
            if state.font_picker_open {
                if code == 0x08 {
                    if state.font_search.pop().is_some() {
                        state.font_scroll = 0;
                        state.font_cursor = 0;
                    }
                } else if let Some(ch) = char::from_u32(code) {
                    if !ch.is_control() {
                        state.font_search.push(ch);
                        state.font_scroll = 0;
                        state.font_cursor = 0;
                    }
                }
                state.invalidate();
                return LRESULT(0);
            }
            if state.confirm.is_some() || state.update_modal_open {
                return LRESULT(0);
            }
            if state.focus == Some(FocusKey::Action(ControlAction::DictSearchBox)) {
                if let Some(ch) = char::from_u32(code) {
                    if state.dict_search_input(ch) {
                        state.invalidate();
                    }
                }
                return LRESULT(0);
            }
        }
        WM_KEYDOWN => {
            if nav::handle_key(hwnd, state, wparam.0 as u16) {
                return LRESULT(0);
            }
        }
        WM_TIMER => {
            match wparam.0 {
                TIMER_SERVICE_POLL => state.poll_service(),
                TIMER_DICT_SEARCH => {
                    let _ = KillTimer(Some(hwnd), TIMER_DICT_SEARCH);
                    state.dict_search_now();
                    state.invalidate();
                }
                _ => {}
            }
            return LRESULT(0);
        }
        WM_APP_IPC_DONE => {
            state.drain_ipc();
            return LRESULT(0);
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
                state.focus = None;
            }
            state.invalidate();
            if close_win {
                let _ = DestroyWindow(hwnd);
            }
            return LRESULT(0);
        }
        WM_APP_SHOW_UPDATE_PROMPT => {
            if state.update_snapshot().1.is_some() {
                state.update_modal_open = true;
                state.hovered = None;
                state.focus = None;
                state.invalidate();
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
            let _ = KillTimer(Some(hwnd), TIMER_SERVICE_POLL);
            let _ = KillTimer(Some(hwnd), TIMER_DICT_SEARCH);
            if state.sys_caret {
                sys::destroy_caret();
                state.sys_caret = false;
            }
            PostQuitMessage(0);
            return LRESULT(0);
        }
        _ => {}
    }
    DefWindowProcW(hwnd, msg, wparam, lparam)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fits_window_into_small_work_area() {
        // 1080p, 150 %, taskbar at the bottom.
        let work = RECT {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1032,
        };
        let (x, y, w, h) = fit_rect(work, 916, 1255, 736, 640, 24);
        assert_eq!((w, h), (916, 984));
        assert_eq!((x, y), ((1920 - 916) / 2, 24));
        // Never smaller than the minimum, never larger than the work area.
        let tiny = RECT {
            left: 100,
            top: 0,
            right: 900,
            bottom: 600,
        };
        let (x, y, w, h) = fit_rect(tiny, 916, 1255, 736, 640, 24);
        assert_eq!((w, h), (752, 600));
        assert_eq!((x, y), (124, 0));
    }

    #[test]
    fn scales_logical_sizes() {
        assert_eq!(scaled(600, 96), 600);
        assert_eq!(scaled(600, 144), 900);
        assert_eq!(scaled(16, 120), 20);
    }
}
