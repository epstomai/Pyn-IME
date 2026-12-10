//! Append-only service log (`config::data_dir()/server.log`), rotated to `server.log.1` at about
//! 1 MB, plus the panic hook that writes panics into it.
//!
//! Privacy rule for every caller: never log what the user types or sees. No keys, context,
//! candidates, committed text, phrases or learned words: only events, counts, durations, error
//! codes, file paths and config field names.

use std::fmt::Write as _;
use std::fs::{File, OpenOptions};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock, PoisonError};

use windows::Win32::System::SystemInformation::GetLocalTime;

/// Size at which the log is moved to `<name>.1` (replacing the previous one).
pub const MAX_LOG_BYTES: u64 = 1024 * 1024;

struct LogFile {
    path: PathBuf,
    file: Option<File>,
    size: u64,
}

static LOG: OnceLock<Mutex<LogFile>> = OnceLock::new();

/// Starts logging to `path`; later calls are ignored.
pub fn init(path: PathBuf) {
    let _ = LOG.set(Mutex::new(LogFile {
        path,
        file: None,
        size: 0,
    }));
}

/// Writes one line. Does nothing before `init`; logging failures are ignored.
pub fn write(level: &str, args: std::fmt::Arguments<'_>) {
    let Some(log) = LOG.get() else {
        return;
    };
    let t = unsafe { GetLocalTime() };
    let mut line = String::with_capacity(160);
    let _ = write!(
        line,
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}.{:03} [{}] {level} ",
        t.wYear,
        t.wMonth,
        t.wDay,
        t.wHour,
        t.wMinute,
        t.wSecond,
        t.wMilliseconds,
        std::process::id()
    );
    let mut message = String::new();
    let _ = message.write_fmt(args);
    // One event per line: control characters in error texts never split or forge lines.
    line.extend(
        message
            .chars()
            .map(|c| if c.is_control() { ' ' } else { c }),
    );
    line.push_str("\r\n");
    log.lock()
        .unwrap_or_else(PoisonError::into_inner)
        .append(line.as_bytes());
}

macro_rules! log_info {
    ($($arg:tt)*) => { $crate::log::write("INFO", format_args!($($arg)*)) };
}
macro_rules! log_warn {
    ($($arg:tt)*) => { $crate::log::write("WARN", format_args!($($arg)*)) };
}
macro_rules! log_error {
    ($($arg:tt)*) => { $crate::log::write("ERROR", format_args!($($arg)*)) };
}
pub(crate) use {log_error, log_info, log_warn};

impl LogFile {
    fn append(&mut self, bytes: &[u8]) {
        if self.file.is_none() && !self.open() {
            return;
        }
        if self.size > 0 && self.size + bytes.len() as u64 > MAX_LOG_BYTES {
            self.file = None;
            let _ = std::fs::rename(&self.path, rotated_path(&self.path));
            if !self.open() {
                return;
            }
        }
        if let Some(file) = self.file.as_mut() {
            if file.write_all(bytes).is_ok() {
                self.size += bytes.len() as u64;
            } else {
                self.file = None;
            }
        }
    }

    fn open(&mut self) -> bool {
        if let Some(parent) = self.path.parent() {
            if !parent.as_os_str().is_empty() {
                let _ = std::fs::create_dir_all(parent);
            }
        }
        match OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)
        {
            Ok(file) => {
                self.size = file.metadata().map(|m| m.len()).unwrap_or(0);
                self.file = Some(file);
                true
            }
            Err(_) => false,
        }
    }
}

/// `server.log` -> `server.log.1`.
pub fn rotated_path(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(".1");
    PathBuf::from(name)
}

/// Logs every panic (thread, source location, redacted message) before the default handling.
pub fn install_panic_hook() {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let payload = info.payload();
        let message = payload
            .downcast_ref::<&str>()
            .map(|s| (*s).to_owned())
            .or_else(|| payload.downcast_ref::<String>().cloned())
            .unwrap_or_default();
        let location = info
            .location()
            .map(|l| format!("{}:{}", l.file(), l.line()))
            .unwrap_or_else(|| "?".to_owned());
        let thread = std::thread::current();
        write(
            "ERROR",
            format_args!(
                "panic in thread '{}' at {location}: {}",
                thread.name().unwrap_or("unnamed"),
                redact_panic_message(&message)
            ),
        );
        previous(info);
    }));
}

/// Panic messages may quote the data being processed (a bad `str` slice prints the whole
/// string, `unwrap` prints the error value), so keep only the shape of the message: quoted
/// parts become `<..>`, other non-ASCII characters `?`, and the length is capped.
pub fn redact_panic_message(message: &str) -> String {
    let mut out = String::new();
    let mut open_quote: Option<char> = None;
    for c in message.chars() {
        if out.len() >= 200 {
            out.push_str("...");
            break;
        }
        match open_quote {
            Some(q) if c == q => open_quote = None,
            Some(_) => {}
            None if matches!(c, '`' | '\'' | '"') => {
                open_quote = Some(c);
                out.push_str("<..>");
            }
            None if c.is_ascii() && !c.is_ascii_control() => out.push(c),
            None => out.push('?'),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn panic_messages_lose_quoted_data_and_non_ascii_text() {
        assert_eq!(
            redact_panic_message(
                "byte index 1 is not a char boundary; it is inside '我' (bytes 0..3) of `我爱你`"
            ),
            "byte index 1 is not a char boundary; it is inside <..> (bytes 0..3) of <..>"
        );
        assert_eq!(
            redact_panic_message("called `Result::unwrap()` on an `Err` value: \"nihao\""),
            "called <..> on an <..> value: <..>"
        );
        assert_eq!(
            redact_panic_message("index out of bounds: the len is 3 but the index is 5"),
            "index out of bounds: the len is 3 but the index is 5"
        );
        assert_eq!(redact_panic_message("出错 of 你好"), "?? of ??");
        assert!(redact_panic_message(&"x".repeat(1000)).len() < 210);
    }

    #[test]
    fn log_file_rotates_at_the_size_limit() {
        let dir = std::env::temp_dir().join(format!("pyn_log_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("server.log");
        let mut log = LogFile {
            path: path.clone(),
            file: None,
            size: 0,
        };
        let line = [b'a'; 1000];
        let lines = (MAX_LOG_BYTES / 1000) as usize;
        for _ in 0..lines {
            log.append(&line);
        }
        assert!(!rotated_path(&path).exists());
        log.append(&line);
        log.append(&line);
        assert_eq!(
            std::fs::metadata(rotated_path(&path)).unwrap().len(),
            lines as u64 * 1000
        );
        assert_eq!(std::fs::metadata(&path).unwrap().len(), 2000);
        drop(log);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
