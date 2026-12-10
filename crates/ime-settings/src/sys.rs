//! Win32 environment helpers for the settings window: high contrast, monitor work areas,
//! common file dialogs, the local date and opening files / folders.

use std::io::Write;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use ime_ipc::config::{data_dir, CUSTOM_PHRASES_FILE};
use ime_ipc::pipe::to_wide_null;
use windows::Win32::Foundation::{HWND, POINT, RECT};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, GetSysColor, MonitorFromPoint, MonitorFromWindow, HMONITOR, MONITORINFO,
    MONITOR_DEFAULTTONEAREST, MONITOR_DEFAULTTOPRIMARY, SYS_COLOR_INDEX,
};
use windows::Win32::System::SystemInformation::GetLocalTime;
use windows::Win32::UI::Controls::Dialogs::{
    GetOpenFileNameW, GetSaveFileNameW, OFN_EXPLORER, OFN_FILEMUSTEXIST, OFN_NOCHANGEDIR,
    OFN_OVERWRITEPROMPT, OFN_PATHMUSTEXIST, OPENFILENAMEW,
};
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::Input::Ime::{
    ImmGetContext, ImmReleaseContext, ImmSetCompositionWindow, CFS_POINT, COMPOSITIONFORM,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateCaret, DestroyCaret, GetCursorPos, SetCaretPos, SystemParametersInfoW,
    SPI_GETHIGHCONTRAST, SPI_GETWHEELSCROLLLINES, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS,
};
use windows_core::{PCWSTR, PWSTR};

use crate::Rgb;

/// `HIGHCONTRASTW` (declared here to avoid pulling in the whole accessibility module).
#[repr(C)]
struct HighContrastW {
    cb_size: u32,
    flags: u32,
    default_scheme: *mut u16,
}

const HCF_HIGHCONTRASTON: u32 = 0x1;

/// Whether a Windows high-contrast (contrast theme) is active.
pub fn high_contrast_enabled() -> bool {
    let mut hc = HighContrastW {
        cb_size: std::mem::size_of::<HighContrastW>() as u32,
        flags: 0,
        default_scheme: std::ptr::null_mut(),
    };
    let res = unsafe {
        SystemParametersInfoW(
            SPI_GETHIGHCONTRAST,
            hc.cb_size,
            Some((&mut hc as *mut HighContrastW).cast()),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        )
    };
    res.is_ok() && hc.flags & HCF_HIGHCONTRASTON != 0
}

pub fn sys_color(index: SYS_COLOR_INDEX) -> Rgb {
    let c = unsafe { GetSysColor(index) };
    Rgb(
        (c & 0xFF) as u8,
        ((c >> 8) & 0xFF) as u8,
        ((c >> 16) & 0xFF) as u8,
    )
}

/// Lines to scroll per wheel notch; `u32::MAX` means one page.
pub fn wheel_scroll_lines() -> u32 {
    let mut lines = 3u32;
    let res = unsafe {
        SystemParametersInfoW(
            SPI_GETWHEELSCROLLLINES,
            0,
            Some((&mut lines as *mut u32).cast()),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        )
    };
    if res.is_ok() {
        lines
    } else {
        3
    }
}

/// Work area (without the taskbar) and effective DPI of one monitor.
#[derive(Debug, Clone, Copy)]
pub struct MonitorArea {
    pub work: RECT,
    pub dpi: u32,
}

fn monitor_area(mon: HMONITOR) -> Option<MonitorArea> {
    if mon.is_invalid() {
        return None;
    }
    let mut mi = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    if !unsafe { GetMonitorInfoW(mon, &mut mi) }.as_bool() {
        return None;
    }
    let (mut dpi_x, mut dpi_y) = (96u32, 96u32);
    if unsafe { GetDpiForMonitor(mon, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y) }.is_err()
        || dpi_x == 0
    {
        dpi_x = 96;
    }
    Some(MonitorArea {
        work: mi.rcWork,
        dpi: dpi_x,
    })
}

/// The monitor under the mouse pointer (where the user just launched the app), else the primary.
pub fn monitor_at_cursor() -> Option<MonitorArea> {
    let mut pt = POINT::default();
    if unsafe { GetCursorPos(&mut pt) }.is_err() {
        pt = POINT::default();
    }
    monitor_area(unsafe { MonitorFromPoint(pt, MONITOR_DEFAULTTOPRIMARY) })
}

pub fn monitor_of_window(hwnd: HWND) -> Option<MonitorArea> {
    monitor_area(unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) })
}

/// Local date as `(year, month, day)`.
pub fn local_date() -> (u16, u16, u16) {
    let st = unsafe { GetLocalTime() };
    (st.wYear, st.wMonth, st.wDay)
}

/// System Open / Save dialog for dictionary files. `None` when the user cancels.
pub fn pick_dict_file(owner: HWND, save: bool, default_name: &str) -> Option<PathBuf> {
    let filter: Vec<u16> =
        "词库文件 (*.tsv)\0*.tsv\0文本文件 (*.txt)\0*.txt\0所有文件 (*.*)\0*.*\0\0"
            .encode_utf16()
            .collect();
    let title = to_wide_null(if save { "导出词库" } else { "导入词库" });
    let def_ext = to_wide_null("tsv");
    let mut file_buf = vec![0u16; 4096];
    for (slot, ch) in file_buf
        .iter_mut()
        .zip(default_name.encode_utf16().take(4000))
    {
        *slot = ch;
    }
    let flags = OFN_EXPLORER
        | OFN_NOCHANGEDIR
        | OFN_PATHMUSTEXIST
        | if save {
            OFN_OVERWRITEPROMPT
        } else {
            OFN_FILEMUSTEXIST
        };
    let mut ofn = OPENFILENAMEW {
        lStructSize: std::mem::size_of::<OPENFILENAMEW>() as u32,
        hwndOwner: owner,
        lpstrFilter: PCWSTR(filter.as_ptr()),
        nFilterIndex: 1,
        lpstrFile: PWSTR(file_buf.as_mut_ptr()),
        nMaxFile: file_buf.len() as u32,
        lpstrTitle: PCWSTR(title.as_ptr()),
        lpstrDefExt: PCWSTR(def_ext.as_ptr()),
        Flags: flags,
        ..Default::default()
    };
    let ok = unsafe {
        if save {
            GetSaveFileNameW(&mut ofn)
        } else {
            GetOpenFileNameW(&mut ofn)
        }
    };
    if !ok.as_bool() {
        return None;
    }
    let len = file_buf
        .iter()
        .position(|&c| c == 0)
        .unwrap_or(file_buf.len());
    (len > 0).then(|| PathBuf::from(String::from_utf16_lossy(&file_buf[..len])))
}

/// System caret for a self-drawn text box (invisible: the box draws its own caret). Screen
/// magnifiers and input methods use it to find where text goes.
pub fn create_caret(hwnd: HWND, height: i32) -> bool {
    unsafe { CreateCaret(hwnd, None, 1, height.max(1)).is_ok() }
}

/// Moves the system caret and the IME composition window to the text caret `rc`.
pub fn move_caret(hwnd: HWND, rc: RECT) {
    unsafe {
        let _ = SetCaretPos(rc.left, rc.top);
        let himc = ImmGetContext(hwnd);
        if !himc.0.is_null() {
            let form = COMPOSITIONFORM {
                dwStyle: CFS_POINT,
                ptCurrentPos: POINT {
                    x: rc.left,
                    y: rc.top,
                },
                rcArea: RECT::default(),
            };
            let _ = ImmSetCompositionWindow(himc, &form);
            let _ = ImmReleaseContext(hwnd, himc);
        }
    }
}

pub fn destroy_caret() {
    unsafe {
        let _ = DestroyCaret();
    }
}

pub fn open_in_notepad(path: &Path) -> bool {
    Command::new("notepad.exe").arg(path).spawn().is_ok()
}

pub fn open_folder(dir: &Path) -> bool {
    let _ = std::fs::create_dir_all(dir);
    Command::new("explorer.exe").arg(dir).spawn().is_ok()
}

/// Opens Explorer with `path` selected, or its folder when the file does not exist yet.
pub fn reveal_in_folder(path: &Path) -> bool {
    if path.is_file() {
        Command::new("explorer.exe")
            .raw_arg(format!("/select,\"{}\"", path.display()))
            .spawn()
            .is_ok()
    } else {
        match path.parent() {
            Some(dir) if !dir.as_os_str().is_empty() => open_folder(dir),
            _ => false,
        }
    }
}

/// Written (UTF-8, CRLF) the first time the user edits custom phrases.
const CUSTOM_PHRASES_TEMPLATE: &str = "\
# Pyn 自定义短语
#
# 每行一条：文本<Tab>编码<Tab>权重
#   · 三项之间用 Tab 键隔开，不是空格；权重可以不写，数字越大越靠前
#   · 编码用小写字母，比如 yx、dz
#   · 以 # 开头的行是注释，不会生效
#
# 文本里可以用这些占位符：
#   $date      日期，比如 2026-12-09
#   $cdate     中文日期，比如 2026年12月9日
#   $time      时间，比如 14:05
#   $weekday   星期，比如 星期三
#   $$         一个 $ 符号
#
# 保存后生效。下面是两个例子，删掉行首的 # 就能用：
#
# 我的邮箱是 name@example.com\tyx
# 今天是$cdate，$weekday\tjt\t10
";

pub fn custom_phrases_path() -> PathBuf {
    data_dir().join(CUSTOM_PHRASES_FILE)
}

/// Creates the custom phrase file from the template when it does not exist yet, then opens it
/// in Notepad. Returns a short message for the status line on failure.
pub fn edit_custom_phrases() -> Result<PathBuf, String> {
    let path = custom_phrases_path();
    if !path.exists() {
        if let Some(dir) = path.parent() {
            if !dir.as_os_str().is_empty() {
                std::fs::create_dir_all(dir).map_err(|e| format!("没能创建短语文件：{e}"))?;
            }
        }
        let template = CUSTOM_PHRASES_TEMPLATE.replace('\n', "\r\n");
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
        {
            Ok(mut file) => file
                .write_all(template.as_bytes())
                .map_err(|e| format!("没能写入短语文件：{e}"))?,
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(format!("没能创建短语文件：{e}")),
        }
    }
    if open_in_notepad(&path) {
        Ok(path)
    } else {
        Err("没能打开记事本".to_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn custom_phrase_template_is_all_comments() {
        for line in CUSTOM_PHRASES_TEMPLATE.lines() {
            assert!(line.is_empty() || line.starts_with('#'), "{line}");
        }
        assert!(CUSTOM_PHRASES_TEMPLATE.contains("\tyx"));
        assert!(CUSTOM_PHRASES_TEMPLATE.contains("$cdate"));
    }
}
