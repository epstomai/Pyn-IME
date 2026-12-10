//! Custom-phrase file cache and the local clock used by quick candidates.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use ime_core::quick::{CustomPhrases, LocalDateTime};
use windows::Win32::System::SystemInformation::GetLocalTime;

use crate::log::{log_info, log_warn};

/// How often the phrase file's timestamp is looked at (never on every keystroke).
const CHECK_INTERVAL: Duration = Duration::from_secs(2);

/// The user's phrase file, reloaded when its modification time or size changes.
pub struct PhraseCache {
    path: PathBuf,
    phrases: Arc<CustomPhrases>,
    /// `(modified, len)` of the file the cache was built from; `None` when it did not exist.
    stamp: Option<(SystemTime, u64)>,
    last_check: Option<Instant>,
}

impl PhraseCache {
    pub fn new(path: PathBuf) -> Self {
        Self {
            path,
            phrases: Arc::new(CustomPhrases::default()),
            stamp: None,
            last_check: None,
        }
    }

    /// Current phrases; the file is checked at most every 2 s and re-read only when it changed.
    pub fn current(&mut self) -> Arc<CustomPhrases> {
        let now = Instant::now();
        if self
            .last_check
            .is_none_or(|t| now.duration_since(t) >= CHECK_INTERVAL)
        {
            let first = self.last_check.is_none();
            self.last_check = Some(now);
            let stamp = file_stamp(&self.path);
            if first || stamp != self.stamp {
                self.stamp = stamp;
                match CustomPhrases::load(&self.path) {
                    Ok(phrases) => {
                        if !(first && stamp.is_none()) {
                            log_info!("custom phrases loaded: {} entries", phrases.len());
                        }
                        self.phrases = Arc::new(phrases);
                    }
                    Err(err) => log_warn!(
                        "cannot read the custom phrase file {}: {err}",
                        self.path.display()
                    ),
                }
            }
        }
        Arc::clone(&self.phrases)
    }
}

fn file_stamp(path: &Path) -> Option<(SystemTime, u64)> {
    let meta = std::fs::metadata(path).ok()?;
    Some((meta.modified().ok()?, meta.len()))
}

/// Local wall-clock time for the date / time / weekday quick candidates.
pub fn local_now() -> LocalDateTime {
    let t = unsafe { GetLocalTime() };
    LocalDateTime {
        year: i32::from(t.wYear),
        month: t.wMonth as u8,
        day: t.wDay as u8,
        hour: t.wHour as u8,
        minute: t.wMinute as u8,
        second: t.wSecond as u8,
        // SYSTEMTIME counts from Sunday = 0, like `LocalDateTime`.
        weekday: t.wDayOfWeek as u8,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn phrase_file_is_rechecked_at_most_every_two_seconds() {
        let dir = std::env::temp_dir().join(format!("pyn_phrases_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("custom_phrases.txt");

        let mut cache = PhraseCache::new(path.clone());
        cache.current();
        assert_eq!(cache.stamp, None);

        std::fs::write(&path, "你好\tnh\n").unwrap();
        cache.current();
        assert_eq!(cache.stamp, None, "not re-checked within the interval");

        cache.last_check = Some(Instant::now() - CHECK_INTERVAL);
        cache.current();
        let first = cache.stamp.expect("file seen after the interval");
        assert_eq!(first.1, "你好\tnh\n".len() as u64);

        std::fs::write(&path, "你好\tnh\n再见\tzj\n").unwrap();
        cache.last_check = Some(Instant::now() - CHECK_INTERVAL);
        cache.current();
        assert_ne!(cache.stamp, Some(first), "a changed file is reloaded");

        std::fs::remove_file(&path).unwrap();
        cache.last_check = Some(Instant::now() - CHECK_INTERVAL);
        cache.current();
        assert_eq!(cache.stamp, None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn local_time_is_plausible() {
        let now = local_now();
        assert!(now.year >= 2024);
        assert!((1..=12).contains(&now.month));
        assert!((1..=31).contains(&now.day));
        assert!(now.hour < 24 && now.minute < 60 && now.second < 61);
        assert!(now.weekday < 7);
    }
}
