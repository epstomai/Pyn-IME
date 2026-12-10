//! Requests to `ime-server`: status pings and learned-word management.
//!
//! Each request runs on its own short-lived worker thread, so a slow or stuck server never
//! freezes the window. Results come back through a channel plus a posted window message.

use std::io;
use std::path::PathBuf;
use std::sync::mpsc::Sender;
use std::sync::OnceLock;
use std::time::Duration;

use ime_ipc::pipe::{spawn_server_detached, user_pipe_name, NamedPipeClient};
use ime_ipc::protocol::{IpcRequest, IpcResponse, WireUserWord, ERR_MODEL_LOADING};
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::UI::WindowsAndMessaging::PostMessageW;

pub const PING_TIMEOUT: Duration = Duration::from_millis(1500);
pub const CONFIG_TIMEOUT: Duration = Duration::from_secs(2);
pub const LIST_TIMEOUT: Duration = Duration::from_secs(5);
pub const FILE_TIMEOUT: Duration = Duration::from_secs(60);
const CONNECT_WAIT_MS: u32 = 300;

static PIPE_OVERRIDE: OnceLock<String> = OnceLock::new();

/// Test hook (`--pipe NAME`): talk to a test server instead of the user's own.
pub fn set_pipe_override(name: String) {
    let _ = PIPE_OVERRIDE.set(name);
}

pub fn pipe_name() -> String {
    PIPE_OVERRIDE.get().cloned().unwrap_or_else(user_pipe_name)
}

/// Why a request did not get a normal answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Failure {
    /// Nothing is listening on the pipe.
    NotRunning,
    /// The server is still loading its model.
    Loading,
    /// The server is older than this settings app and does not know the request.
    Unsupported,
    /// Connected, but no answer in time.
    TimedOut,
    /// The server reported an error.
    Server(String),
}

impl Failure {
    pub fn describe(&self) -> String {
        match self {
            Failure::NotRunning => "服务没在运行".to_owned(),
            Failure::Loading => "服务还在加载，稍等一下再试".to_owned(),
            Failure::Unsupported => "服务版本过旧，暂不支持，更新 Pyn 后再试".to_owned(),
            Failure::TimedOut => "服务没有响应，稍后再试".to_owned(),
            Failure::Server(msg) => msg.clone(),
        }
    }
}

pub fn classify_error(message: &str) -> Failure {
    let msg = message.trim();
    if msg == ERR_MODEL_LOADING {
        return Failure::Loading;
    }
    let lower = msg.to_ascii_lowercase();
    // Older servers cannot decode new requests and answer with a serde error.
    if lower.contains("unsupported")
        || lower.contains("not implemented")
        || lower.contains("unimplemented")
        || lower.contains("unknown variant")
        || lower.starts_with("json decode")
    {
        return Failure::Unsupported;
    }
    Failure::Server(msg.to_owned())
}

fn io_failure(err: &io::Error) -> Failure {
    match err.kind() {
        io::ErrorKind::TimedOut => Failure::TimedOut,
        io::ErrorKind::NotFound
        | io::ErrorKind::UnexpectedEof
        | io::ErrorKind::BrokenPipe
        | io::ErrorKind::ConnectionReset
        | io::ErrorKind::ConnectionAborted => Failure::NotRunning,
        _ => Failure::Server(format!("连接出错：{err}")),
    }
}

/// One request on a fresh connection, bounded by `timeout`. `Error` answers become `Err`.
pub fn request(req: &IpcRequest, timeout: Duration) -> Result<IpcResponse, Failure> {
    let mut client =
        NamedPipeClient::connect(&pipe_name(), CONNECT_WAIT_MS).map_err(|_| Failure::NotRunning)?;
    client.set_io_timeout(Some(timeout));
    match client.request(req) {
        Ok(IpcResponse::Error { message }) => Err(classify_error(&message)),
        Ok(resp) => Ok(resp),
        Err(err) => Err(io_failure(&err)),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Ping {
    Up {
        version: String,
        model_loaded: bool,
        warning: Option<String>,
    },
    /// Nothing listening.
    Down,
    /// Connected but no usable answer (stuck or incompatible).
    NoAnswer,
}

pub enum Job {
    Ping,
    ListWords {
        seq: u64,
        query: String,
        offset: usize,
        limit: usize,
    },
    Forget {
        texts: Vec<String>,
    },
    Clear,
    Export {
        path: PathBuf,
    },
    Import {
        path: PathBuf,
    },
}

pub type WordPage = (usize, Vec<WireUserWord>);

pub enum Outcome {
    Ping(Ping),
    Words {
        seq: u64,
        result: Result<WordPage, Failure>,
    },
    Forgot {
        removed: usize,
        failure: Option<Failure>,
    },
    Cleared(Result<(), Failure>),
    Exported {
        path: PathBuf,
        result: Result<(), Failure>,
    },
    /// `(added, merged, skipped)`.
    Imported(Result<(usize, usize, usize), Failure>),
}

fn unexpected() -> Failure {
    Failure::Server("服务返回了看不懂的结果".to_owned())
}

fn ack(resp: Result<IpcResponse, Failure>) -> Result<(), Failure> {
    match resp? {
        IpcResponse::Ack { ok: true } => Ok(()),
        IpcResponse::Ack { ok: false } => Err(Failure::Server("服务没能完成这个操作".to_owned())),
        _ => Err(unexpected()),
    }
}

fn ping() -> Ping {
    let Ok(mut client) = NamedPipeClient::connect(&pipe_name(), CONNECT_WAIT_MS) else {
        return Ping::Down;
    };
    client.set_io_timeout(Some(PING_TIMEOUT));
    match client.request(&IpcRequest::Ping) {
        Ok(IpcResponse::Pong {
            version,
            model_loaded,
            user_dict_warning,
            ..
        }) => Ping::Up {
            version,
            model_loaded,
            warning: user_dict_warning.filter(|w| !w.trim().is_empty()),
        },
        Ok(IpcResponse::Error { message }) if message.trim() == ERR_MODEL_LOADING => Ping::Up {
            version: String::new(),
            model_loaded: false,
            warning: None,
        },
        Ok(_) => Ping::NoAnswer,
        Err(err) if err.kind() == io::ErrorKind::TimedOut => Ping::NoAnswer,
        Err(_) => Ping::Down,
    }
}

pub fn run(job: Job) -> Outcome {
    match job {
        Job::Ping => Outcome::Ping(ping()),
        Job::ListWords {
            seq,
            query,
            offset,
            limit,
        } => {
            let result = request(
                &IpcRequest::ListUserWords {
                    query,
                    offset,
                    limit,
                },
                LIST_TIMEOUT,
            )
            .and_then(|resp| match resp {
                IpcResponse::UserWords { total, items } => Ok((total, items)),
                _ => Err(unexpected()),
            });
            Outcome::Words { seq, result }
        }
        Job::Forget { texts } => {
            let mut removed = 0;
            let mut failure = None;
            for text in texts {
                match request(&IpcRequest::ForgetUserWord { text }, LIST_TIMEOUT) {
                    Ok(IpcResponse::Ack { ok }) => removed += usize::from(ok),
                    Ok(_) => {
                        failure = Some(unexpected());
                        break;
                    }
                    Err(f) => {
                        failure = Some(f);
                        break;
                    }
                }
            }
            Outcome::Forgot { removed, failure }
        }
        Job::Clear => Outcome::Cleared(ack(request(&IpcRequest::ClearUserDict, FILE_TIMEOUT))),
        Job::Export { path } => {
            let result = ack(request(
                &IpcRequest::ExportUserDict {
                    path: path.to_string_lossy().into_owned(),
                },
                FILE_TIMEOUT,
            ));
            Outcome::Exported { path, result }
        }
        Job::Import { path } => Outcome::Imported(
            request(
                &IpcRequest::ImportUserDict {
                    path: path.to_string_lossy().into_owned(),
                },
                FILE_TIMEOUT,
            )
            .and_then(|resp| match resp {
                IpcResponse::ImportReport {
                    added,
                    merged,
                    skipped,
                } => Ok((added, merged, skipped)),
                _ => Err(unexpected()),
            }),
        ),
    }
}

/// Runs `job` on a worker thread; the outcome goes to `tx` and `notify_msg` is posted to the
/// window so the UI thread drains the channel.
pub fn spawn(job: Job, tx: Sender<Outcome>, hwnd_raw: isize, notify_msg: u32) {
    std::thread::spawn(move || {
        let outcome = run(job);
        if tx.send(outcome).is_ok() && hwnd_raw != 0 {
            unsafe {
                let _ = PostMessageW(
                    Some(HWND(hwnd_raw as *mut core::ffi::c_void)),
                    notify_msg,
                    WPARAM(0),
                    LPARAM(0),
                );
            }
        }
    });
}

/// What the settings window knows about the server.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SvcState {
    /// No ping answered yet.
    Unknown,
    NotRunning,
    /// "启动服务" was clicked and the pipe is not up yet.
    Starting,
    /// Up, model still loading.
    Loading,
    Running,
    /// Pipe exists but pings get no usable answer.
    Unresponsive,
}

/// Seconds to wait for a freshly launched server before giving up.
const START_GRACE: Duration = Duration::from_secs(25);

pub struct ServiceView {
    pub state: SvcState,
    pub version: String,
    pub warning: Option<String>,
    /// Extra line shown with the status (start failures).
    pub note: Option<String>,
    pub ping_started: Option<std::time::Instant>,
    pub last_ping: Option<std::time::Instant>,
    pub starting_since: Option<std::time::Instant>,
}

impl Default for ServiceView {
    fn default() -> Self {
        Self {
            state: SvcState::Unknown,
            version: String::new(),
            warning: None,
            note: None,
            ping_started: None,
            last_ping: None,
            starting_since: None,
        }
    }
}

impl ServiceView {
    pub fn is_up(&self) -> bool {
        matches!(self.state, SvcState::Running | SvcState::Loading)
    }

    /// Updates the state from a ping; returns whether anything visible changed.
    pub fn apply_ping(&mut self, ping: Ping) -> bool {
        let before = (
            self.state,
            self.version.clone(),
            self.warning.clone(),
            self.note.clone(),
        );
        let now = std::time::Instant::now();
        self.ping_started = None;
        self.last_ping = Some(now);
        let starting = self
            .starting_since
            .is_some_and(|t| now.duration_since(t) < START_GRACE);
        match ping {
            Ping::Up {
                version,
                model_loaded,
                warning,
            } => {
                self.state = if model_loaded {
                    SvcState::Running
                } else {
                    SvcState::Loading
                };
                if !version.is_empty() {
                    self.version = version;
                }
                self.warning = warning;
                self.note = None;
                self.starting_since = None;
            }
            Ping::Down | Ping::NoAnswer if starting => self.state = SvcState::Starting,
            Ping::Down => {
                if self.starting_since.take().is_some() {
                    self.note = Some("服务没能启动，可以打开日志看看原因".to_owned());
                }
                self.state = SvcState::NotRunning;
                self.warning = None;
            }
            Ping::NoAnswer => {
                self.starting_since = None;
                self.state = SvcState::Unresponsive;
            }
        }
        before
            != (
                self.state,
                self.version.clone(),
                self.warning.clone(),
                self.note.clone(),
            )
    }

    /// How long to wait between status pings in the current state.
    pub fn poll_interval(&self) -> Duration {
        match self.state {
            SvcState::Unknown | SvcState::Starting | SvcState::Loading => {
                Duration::from_millis(800)
            }
            SvcState::Running => Duration::from_secs(5),
            SvcState::NotRunning | SvcState::Unresponsive => Duration::from_secs(3),
        }
    }

    /// Whether a new ping should be sent now. A ping stuck for long is abandoned (its worker
    /// thread just ends later) so a hung server cannot stop the polling.
    pub fn ping_due(&mut self) -> bool {
        let now = std::time::Instant::now();
        if let Some(started) = self.ping_started {
            if now.duration_since(started) < Duration::from_secs(6) {
                return false;
            }
            self.ping_started = None;
            if self.state != SvcState::Starting {
                self.state = SvcState::Unresponsive;
            }
        }
        self.last_ping
            .is_none_or(|t| now.duration_since(t) >= self.poll_interval())
    }
}

/// `ime-server.exe` installed next to this program.
pub fn server_exe_path() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    Some(exe.parent()?.join("ime-server.exe"))
}

/// Launches `ime-server.exe` detached. The error is a short message for the user.
pub fn start_server() -> Result<(), String> {
    match server_exe_path() {
        Some(path) if path.is_file() => {
            spawn_server_detached(&path).map_err(|e| format!("没能启动服务：{e}"))
        }
        _ => Err("找不到 ime-server.exe，重新安装 Pyn 可以解决".to_owned()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_server_errors() {
        assert_eq!(classify_error("model_loading"), Failure::Loading);
        assert_eq!(classify_error("unsupported"), Failure::Unsupported);
        assert_eq!(classify_error("not implemented"), Failure::Unsupported);
        assert_eq!(
            classify_error(
                "json decode: unknown variant `list_user_words`, expected one of `ping`"
            ),
            Failure::Unsupported
        );
        assert_eq!(
            classify_error("disk full"),
            Failure::Server("disk full".to_owned())
        );
    }

    #[test]
    fn missing_pipe_means_not_running() {
        set_pipe_override(format!(
            r"\\.\pipe\PynSettingsNoSuchPipe_{}",
            std::process::id()
        ));
        assert_eq!(
            request(&IpcRequest::Ping, Duration::from_millis(200)),
            Err(Failure::NotRunning)
        );
        assert_eq!(ping(), Ping::Down);
    }
}
