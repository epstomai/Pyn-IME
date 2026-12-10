//! Connection from the TSF DLL to `ime-server`.
//!
//! * The pipe is the per-user name of [`ime_ipc::pipe::user_pipe_name`] (tests use a private
//!   name nobody serves).
//! * Every request has a time budget: [`KEY_TIMEOUT`] on the typing path, [`ACTION_TIMEOUT`] for
//!   settings, dictionary edits and service control. A failed request drops the connection (a
//!   pipe client is unusable after any error); the next request reconnects.
//! * The UI thread never waits for the server to start: a missing server is started detached
//!   and typing goes on offline (raw pinyin) meanwhile. Reconnects back off 0.5 s, 1 s, 2 s ...
//!   up to 5 s, and each waits at most [`CONNECT_WAIT_MS`] for a busy pipe.
//! * [`LinkStatus`] tells whether the server answers and has loaded its model.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use ime_ipc::pipe::{
    current_process_token, spawn_server_detached, start_process, to_wide_null, NamedPipeClient,
    INTEGRITY_MEDIUM,
};
use ime_ipc::protocol::{IpcRequest, IpcResponse, ERR_MODEL_LOADING};
use windows::Win32::Foundation::{CloseHandle, GetLastError, ERROR_FILE_NOT_FOUND, HMODULE};
use windows::Win32::System::LibraryLoader::{
    GetModuleHandleExW, GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS, GET_MODULE_HANDLE_EX_FLAG_PIN,
};
use windows::Win32::System::Pipes::WaitNamedPipeW;
use windows::Win32::System::Threading::{OpenMutexW, SYNCHRONIZATION_SYNCHRONIZE};
use windows_core::PCWSTR;

use crate::debug_log::tsf_log;

/// Time budget of a request on the typing path. Conversions take a few milliseconds; the
/// margin keeps a busy machine from passing for a dead server.
pub const KEY_TIMEOUT: Duration = Duration::from_millis(400);
/// Time budget of settings, dictionary and service-control requests.
pub const ACTION_TIMEOUT: Duration = Duration::from_millis(1500);
/// Longest wait for a free instance while every instance of the pipe is busy.
const CONNECT_WAIT_MS: u32 = 30;
/// Reconnect backoff.
const RETRY_FIRST: Duration = Duration::from_millis(500);
const RETRY_MAX: Duration = Duration::from_secs(5);
/// Backoff between attempts to start the server, so one that dies at start is not restarted in
/// a loop; a server that ran this long since the last start earns a quick restart again.
const SPAWN_FIRST: Duration = Duration::from_secs(3);
const SPAWN_MAX: Duration = Duration::from_secs(30);
const SPAWN_RESET: Duration = Duration::from_secs(120);
/// A server that is loading its model is pinged at most this often.
const LOADING_POLL: Duration = Duration::from_secs(1);
/// Consecutive timeouts after which the server counts as unreachable (one slow answer does not).
const TIMEOUTS_BEFORE_OFFLINE: u32 = 2;
/// "重启服务" runs on a thread of its own: how long the old server may take to answer `Shutdown`
/// (it saves the user dictionary first) and then to exit.
const RESTART_ANSWER_TIMEOUT: Duration = Duration::from_secs(5);
const RESTART_EXIT_WAIT: Duration = Duration::from_secs(10);
/// Meanwhile the link itself starts no server.
const RESTART_SPAWN_HOLD: Duration = Duration::from_secs(17);
/// With less budget left (`begin_budget`) a request is not tried at all.
const MIN_IO_TIMEOUT: Duration = Duration::from_millis(50);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinkStatus {
    /// The server answers and its model is loaded.
    Connected,
    /// The server answers but is still loading its model: typing gets raw pinyin.
    Loading,
    /// No answer from the server.
    Offline,
}

pub struct ServerLink {
    pipe_name: String,
    server_exe: Option<PathBuf>,
    /// The process token allows starting the server (not elevated, sandboxed or a service).
    host_may_spawn: bool,
    /// AppContainer or low-integrity host.
    host_sandboxed: bool,
    client: Option<NamedPipeClient>,
    status: LinkStatus,
    status_changed: bool,
    /// No connect attempt before this instant.
    retry_at: Option<Instant>,
    retry_delay: Duration,
    last_spawn: Option<Instant>,
    spawn_delay: Duration,
    last_ping: Option<Instant>,
    timeouts: u32,
    /// End of the time shared by the requests between `begin_budget` and `end_budget`.
    deadline: Option<Instant>,
    /// No server is started from here before this (a restart thread is starting one).
    spawn_hold_until: Option<Instant>,
}

impl Default for ServerLink {
    fn default() -> Self {
        Self::new()
    }
}

impl ServerLink {
    pub fn new() -> Self {
        Self::with_target(default_pipe_name(), default_server_exe())
    }

    fn with_target(pipe_name: String, server_exe: Option<PathBuf>) -> Self {
        let rights = host_rights();
        Self {
            pipe_name,
            server_exe,
            host_may_spawn: rights.may_spawn,
            host_sandboxed: rights.sandboxed,
            client: None,
            status: LinkStatus::Offline,
            status_changed: false,
            retry_at: None,
            retry_delay: RETRY_FIRST,
            last_spawn: None,
            spawn_delay: SPAWN_FIRST,
            last_ping: None,
            timeouts: 0,
            deadline: None,
            spawn_hold_until: None,
        }
    }

    pub fn status(&self) -> LinkStatus {
        self.status
    }

    /// Whether this process can start the server, and so restart it.
    pub fn may_start_server(&self) -> bool {
        self.host_may_spawn && self.server_exe.is_some()
    }

    /// The host is an AppContainer (UWP / Store app) or low-integrity sandbox.
    pub fn host_sandboxed(&self) -> bool {
        self.host_sandboxed
    }

    /// Reports once that [`Self::status`] (or its explanation) changed.
    pub fn take_status_changed(&mut self) -> bool {
        std::mem::take(&mut self.status_changed)
    }

    /// Short note for the candidate window while typing cannot be converted (empty when fine).
    pub fn candidate_note(&self) -> &'static str {
        match self.status {
            LinkStatus::Connected => "",
            LinkStatus::Loading => "正在加载…",
            LinkStatus::Offline if self.host_may_spawn => "服务未连接",
            LinkStatus::Offline => "服务未运行",
        }
    }

    /// Service state for the tray tooltip.
    pub fn tooltip_text(&self) -> &'static str {
        match self.status {
            LinkStatus::Connected => "服务已连接",
            LinkStatus::Loading => "正在加载模型",
            LinkStatus::Offline if self.host_may_spawn => "服务未连接",
            LinkStatus::Offline => "服务未运行，在普通程序里打字即可启动",
        }
    }

    /// Closes the connection (deactivation); the next request reconnects.
    pub fn disconnect(&mut self) {
        self.client = None;
    }

    /// The requests until [`Self::end_budget`] (connects and probes included) share `total`:
    /// tray actions on the host's UI thread stay short however the server behaves.
    pub fn begin_budget(&mut self, total: Duration) {
        self.deadline = Some(Instant::now() + total);
    }

    pub fn end_budget(&mut self) {
        self.deadline = None;
    }

    /// `wanted`, cut to what is left of the budget; `None` once too little is left to try.
    fn io_timeout(&self, wanted: Duration) -> Option<Duration> {
        let Some(deadline) = self.deadline else {
            return Some(wanted);
        };
        let left = deadline.saturating_duration_since(Instant::now());
        (left >= MIN_IO_TIMEOUT).then(|| wanted.min(left))
    }

    /// Sends `req` and waits at most `timeout` for the answer. `None`: offline (also while the
    /// reconnect backoff runs), timed out or failed.
    pub fn request(&mut self, req: &IpcRequest, timeout: Duration) -> Option<IpcResponse> {
        for attempt in 0..2 {
            let reused = self.client.is_some();
            if !self.ensure_connected() {
                return None;
            }
            let wait = self.io_timeout(timeout)?;
            let client = self.client.as_mut()?;
            client.set_io_timeout(Some(wait));
            match client.request(req) {
                Ok(resp) => {
                    self.timeouts = 0;
                    self.note_response(req, &resp);
                    return Some(resp);
                }
                Err(e) => {
                    self.client = None;
                    tsf_log!(
                        "ipc",
                        "request failed kind={:?} reused={} err={}",
                        e.kind(),
                        reused,
                        e
                    );
                    if e.kind() == io::ErrorKind::TimedOut {
                        // One slow answer only costs the connection; two in a row mean the
                        // server hangs.
                        self.timeouts += 1;
                        if self.timeouts >= TIMEOUTS_BEFORE_OFFLINE {
                            self.go_offline(Instant::now());
                        }
                        return None;
                    }
                    // A connection opened before the server restarted breaks at once: reconnect
                    // and send once more. A fresh connection is not retried.
                    if attempt == 0 && reused && is_stale_connection(&e) {
                        continue;
                    }
                    self.go_offline(Instant::now());
                    return None;
                }
            }
        }
        None
    }

    /// Re-checks a degraded link without stalling typing: a loading server is pinged at most
    /// once a second; an offline one is retried on the backoff schedule (and started if missing).
    pub fn poll(&mut self) {
        match self.status {
            LinkStatus::Connected => {}
            LinkStatus::Loading => {
                if self.last_ping.is_none_or(|t| t.elapsed() >= LOADING_POLL) {
                    self.last_ping = Some(Instant::now());
                    let _ = self.request(&IpcRequest::Ping, KEY_TIMEOUT);
                }
            }
            LinkStatus::Offline => {
                let _ = self.ensure_connected();
            }
        }
    }

    /// "重启服务": a thread of its own asks the server to exit, waits until it has and starts a
    /// new one; the host's UI thread waits for none of it. `false` when this process may not
    /// start the server (or no thread could start).
    pub fn restart(&mut self) -> bool {
        if !self.may_start_server() {
            return false;
        }
        let Some(exe) = self.server_exe.clone() else {
            return false;
        };
        if !begin_restart(self.pipe_name.clone(), exe) {
            return false;
        }
        // Our connection belongs to the old server, and the restart thread starts the new one.
        let now = Instant::now();
        self.client = None;
        self.timeouts = 0;
        self.set_status(LinkStatus::Offline);
        self.retry_delay = RETRY_FIRST;
        self.retry_at = Some(now + RETRY_FIRST);
        self.spawn_hold_until = Some(now + RESTART_SPAWN_HOLD);
        true
    }

    fn ensure_connected(&mut self) -> bool {
        if self.client.is_some() {
            return true;
        }
        let now = Instant::now();
        if self.retry_at.is_some_and(|t| now < t) {
            return false;
        }
        match NamedPipeClient::connect(&self.pipe_name, CONNECT_WAIT_MS) {
            Ok(client) => {
                self.client = Some(client);
                self.retry_at = None;
                self.retry_delay = RETRY_FIRST;
                self.probe()
            }
            Err(e) => {
                tsf_log!("ipc", "connect failed kind={:?} err={}", e.kind(), e);
                if e.kind() == io::ErrorKind::NotFound {
                    self.maybe_spawn(now);
                }
                self.go_offline(now);
                false
            }
        }
    }

    /// Asks a new connection whether the model is loaded (the answer also proves the server
    /// works).
    fn probe(&mut self) -> bool {
        let Some(wait) = self.io_timeout(KEY_TIMEOUT) else {
            // Out of budget: the next request connects again.
            self.client = None;
            return false;
        };
        let Some(client) = self.client.as_mut() else {
            return false;
        };
        client.set_io_timeout(Some(wait));
        let answer = client.request(&IpcRequest::Ping);
        self.last_ping = Some(Instant::now());
        match answer {
            Ok(resp) => {
                self.note_response(&IpcRequest::Ping, &resp);
                true
            }
            Err(e) => {
                tsf_log!("ipc", "probe failed kind={:?} err={}", e.kind(), e);
                self.go_offline(Instant::now());
                false
            }
        }
    }

    fn maybe_spawn(&mut self, now: Instant) {
        if !self.may_start_server() || self.spawn_hold_until.is_some_and(|t| now < t) {
            return;
        }
        if let Some(last) = self.last_spawn {
            let since = now.saturating_duration_since(last);
            if since < self.spawn_delay {
                return;
            }
            self.spawn_delay = if since > SPAWN_RESET {
                SPAWN_FIRST
            } else {
                (self.spawn_delay * 2).min(SPAWN_MAX)
            };
        }
        self.last_spawn = Some(now);
        if self.spawn_now() {
            // The new server creates its pipe within moments: look again soon.
            self.retry_delay = RETRY_FIRST;
        }
    }

    fn spawn_now(&mut self) -> bool {
        let Some(exe) = self.server_exe.as_deref() else {
            return false;
        };
        match spawn_server_detached(exe) {
            Ok(()) => {
                tsf_log!("ipc", "started {}", exe.display());
                true
            }
            Err(e) => {
                tsf_log!(
                    "ipc",
                    "start {} failed kind={:?} err={}",
                    exe.display(),
                    e.kind(),
                    e
                );
                if e.kind() == io::ErrorKind::PermissionDenied {
                    // Elevated or sandboxed host: never retried here; a normal program of the
                    // user starts the server when typing.
                    self.host_may_spawn = false;
                    self.status_changed = true;
                }
                false
            }
        }
    }

    fn note_response(&mut self, req: &IpcRequest, resp: &IpcResponse) {
        let next = match resp {
            IpcResponse::Pong {
                model_loaded: true, ..
            } => LinkStatus::Connected,
            IpcResponse::Pong {
                model_loaded: false,
                ..
            } => LinkStatus::Loading,
            IpcResponse::Error { message } if message == ERR_MODEL_LOADING => LinkStatus::Loading,
            _ if uses_model(req) || self.status == LinkStatus::Offline => LinkStatus::Connected,
            _ => self.status,
        };
        self.set_status(next);
    }

    fn go_offline(&mut self, now: Instant) {
        self.client = None;
        self.timeouts = 0;
        self.set_status(LinkStatus::Offline);
        self.retry_at = Some(now + self.retry_delay);
        self.retry_delay = (self.retry_delay * 2).min(RETRY_MAX);
    }

    fn set_status(&mut self, status: LinkStatus) {
        if self.status != status {
            tsf_log!("ipc", "link {:?} -> {:?}", self.status, status);
            self.status = status;
            self.status_changed = true;
        }
    }
}

/// Requests that only succeed once the model is loaded.
fn uses_model(req: &IpcRequest) -> bool {
    matches!(
        req,
        IpcRequest::Convert { .. }
            | IpcRequest::SuggestEnglish { .. }
            | IpcRequest::Commit { .. }
            | IpcRequest::Undo { .. }
    )
}

/// Errors of a connection the server closed since the last request.
fn is_stale_connection(e: &io::Error) -> bool {
    matches!(
        e.kind(),
        io::ErrorKind::BrokenPipe
            | io::ErrorKind::UnexpectedEof
            | io::ErrorKind::ConnectionReset
            | io::ErrorKind::ConnectionAborted
            | io::ErrorKind::NotConnected
    )
}

/// One restart thread per process at a time.
static RESTARTING: AtomicBool = AtomicBool::new(false);

/// Starts the restart thread (or finds one under way); `false` when no thread could start.
fn begin_restart(pipe_name: String, exe: PathBuf) -> bool {
    if RESTARTING.swap(true, Ordering::AcqRel) {
        return true;
    }
    // The thread may outlive every COM object of this DLL: keep the DLL loaded.
    pin_this_module();
    let started = std::thread::Builder::new()
        .name("pyn-restart-server".into())
        .spawn(move || {
            let outcome = restart_server(
                &pipe_name,
                &exe,
                RESTART_ANSWER_TIMEOUT,
                RESTART_EXIT_WAIT,
                &|exe| spawn_server_detached(exe),
            );
            tsf_log!("ipc", "restart: {:?}", outcome);
            RESTARTING.store(false, Ordering::Release);
        })
        .is_ok();
    if !started {
        RESTARTING.store(false, Ordering::Release);
    }
    started
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RestartOutcome {
    /// The old server exited (or none ran) and a new one was started.
    Started,
    StartFailed,
    /// The server refused to stop (the caller may not stop it).
    Refused,
    /// The server does not answer (hangs): a second server could not take over its pipe, so
    /// none is started.
    NoAnswer,
    /// The server answered but did not exit in time; none is started.
    StillRunning,
}

/// Body of the restart thread: asks the server on `pipe_name` to exit, waits until it is gone
/// and starts `exe` with `start`. A server that does not answer is left alone.
fn restart_server(
    pipe_name: &str,
    exe: &Path,
    answer_timeout: Duration,
    exit_wait: Duration,
    start: &dyn Fn(&Path) -> io::Result<()>,
) -> RestartOutcome {
    match NamedPipeClient::connect(pipe_name, CONNECT_WAIT_MS) {
        Ok(mut client) => {
            client.set_io_timeout(Some(answer_timeout));
            match client.request(&IpcRequest::Shutdown) {
                Ok(IpcResponse::Error { message }) => {
                    tsf_log!("ipc", "restart: Shutdown refused: {}", message);
                    return RestartOutcome::Refused;
                }
                Ok(_) => {}
                Err(e) => {
                    tsf_log!("ipc", "restart: no answer to Shutdown: {}", e);
                    return RestartOutcome::NoAnswer;
                }
            }
        }
        // Not running: just start it.
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => {
            tsf_log!("ipc", "restart: server unreachable: {}", e);
            return RestartOutcome::NoAnswer;
        }
    }
    if !wait_for_server_exit(pipe_name, exit_wait) {
        return RestartOutcome::StillRunning;
    }
    match start(exe) {
        Ok(()) => RestartOutcome::Started,
        Err(e) => {
            tsf_log!("ipc", "restart: start {} failed: {}", exe.display(), e);
            RestartOutcome::StartFailed
        }
    }
}

/// Waits until the server of `pipe_name` has exited: its single-instance mutex is gone and
/// nobody serves the pipe any more (a new server could not take over before).
fn wait_for_server_exit(pipe_name: &str, max: Duration) -> bool {
    let pipe = to_wide_null(pipe_name);
    let mutex = to_wide_null(&server_mutex_name(pipe_name));
    let deadline = Instant::now() + max;
    loop {
        if server_mutex_gone(&mutex) && pipe_gone(&pipe) {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// The single-instance mutex `ime-server` holds while it runs for `pipe_name`.
fn server_mutex_name(pipe_name: &str) -> String {
    let tail = pipe_name.rsplit('\\').next().unwrap_or(pipe_name);
    format!(r"Local\PynServerMutex_{tail}")
}

fn server_mutex_gone(mutex: &[u16]) -> bool {
    match unsafe { OpenMutexW(SYNCHRONIZATION_SYNCHRONIZE, false, PCWSTR(mutex.as_ptr())) } {
        Ok(handle) => {
            unsafe {
                let _ = CloseHandle(handle);
            }
            false
        }
        // Not found: the server is gone. No access: the pipe alone decides.
        Err(_) => true,
    }
}

/// Nobody serves `pipe` (checked without taking one of its instances).
fn pipe_gone(pipe: &[u16]) -> bool {
    let waited = unsafe { WaitNamedPipeW(PCWSTR(pipe.as_ptr()), 1) };
    !waited.as_bool() && unsafe { GetLastError() } == ERROR_FILE_NOT_FOUND
}

/// Keeps this DLL loaded for the rest of the process.
fn pin_this_module() {
    let mut module = HMODULE::default();
    let anchor = pin_this_module as fn() as usize as *const u16;
    let _ = unsafe {
        GetModuleHandleExW(
            GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_PIN,
            PCWSTR(anchor),
            &mut module,
        )
    };
}

struct HostRights {
    /// Not the elevated half of a UAC split token, not sandboxed, not a service account: the
    /// rules `spawn_server_detached` enforces.
    may_spawn: bool,
    /// AppContainer or below medium integrity.
    sandboxed: bool,
}

fn host_rights() -> HostRights {
    match current_process_token() {
        Ok(me) => {
            let sandboxed =
                me.app_container || (me.integrity_rid != 0 && me.integrity_rid < INTEGRITY_MEDIUM);
            HostRights {
                may_spawn: !(me.elevated_split_token || sandboxed || me.is_service_account()),
                sandboxed,
            }
        }
        Err(_) => HostRights {
            may_spawn: true,
            sandboxed: false,
        },
    }
}

/// Starts `ime-settings.exe` (next to this DLL) as a program of its own: none of the host's
/// handles, its own folder as current directory (`start_process`).
pub fn launch_settings() -> io::Result<()> {
    const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
    const CREATE_BREAKAWAY_FROM_JOB: u32 = 0x0100_0000;
    let exe = crate::globals::dll_module_path()
        .and_then(|dll| dll.parent().map(|dir| dir.join("ime-settings.exe")))
        .filter(|exe| exe.exists())
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "ime-settings.exe not found"))?;
    // Outside the host's job when allowed, so closing the host does not close the settings.
    match start_process(&exe, CREATE_NEW_PROCESS_GROUP | CREATE_BREAKAWAY_FROM_JOB) {
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
            start_process(&exe, CREATE_NEW_PROCESS_GROUP)
        }
        other => other,
    }
}

#[cfg(not(test))]
fn default_pipe_name() -> String {
    ime_ipc::pipe::user_pipe_name()
}

/// Tests never reach a real server: every link gets a name nobody serves.
#[cfg(test)]
fn default_pipe_name() -> String {
    use std::sync::atomic::{AtomicU32, Ordering};
    static SEQ: AtomicU32 = AtomicU32::new(0);
    format!(
        r"\\.\pipe\PynTSF_test_{}_{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    )
}

#[cfg(not(test))]
fn default_server_exe() -> Option<PathBuf> {
    let exe = crate::globals::dll_module_path()?
        .parent()?
        .join("ime-server.exe");
    exe.exists().then_some(exe)
}

/// Tests never start a server.
#[cfg(test)]
fn default_server_exe() -> Option<PathBuf> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::ffi::c_void;
    use std::sync::{mpsc, Arc};
    use std::thread;

    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::System::Threading::CreateMutexW;

    use ime_ipc::pipe::NamedPipeServerInstance;
    use ime_ipc::protocol::{read_frame, write_frame};

    type Answer =
        dyn Fn(&IpcRequest, usize, usize) -> Option<(IpcResponse, Duration)> + Send + Sync;

    fn pong(loaded: bool) -> IpcResponse {
        IpcResponse::Pong {
            version: "test".into(),
            model_loaded: loaded,
            reranker_loaded: false,
            learning_enabled: true,
            user_dict_warning: None,
        }
    }

    fn candidates(text: &str) -> IpcResponse {
        IpcResponse::Candidates {
            candidates: vec![text.into()],
            latency_ms: 1.0,
            config_revision: 0,
            items: Vec::new(),
            segmented_preedit: None,
            first_char_offset: None,
            first_syllable_len: 0,
        }
    }

    fn convert() -> IpcRequest {
        IpcRequest::Convert {
            session_id: 1,
            context: String::new(),
            keys: "nihao".into(),
            limit: 5,
        }
    }

    /// Fake server on `name` for `conns` connections, each served on its own thread: request
    /// `i` of connection `conn` gets `answer(req, conn, i)` after its delay; `None` hangs up.
    fn serve(name: &str, conns: usize, answer: Arc<Answer>) {
        let name = name.to_owned();
        let (ready_tx, ready_rx) = mpsc::channel();
        thread::spawn(move || {
            let mut next = NamedPipeServerInstance::create(&name).expect("create pipe");
            ready_tx.send(()).unwrap();
            for conn in 0..conns {
                let inst = next;
                if inst.accept().is_err() {
                    return;
                }
                next = NamedPipeServerInstance::create(&name).expect("create pipe");
                let answer = Arc::clone(&answer);
                thread::spawn(move || {
                    let mut inst = inst;
                    for i in 0.. {
                        let Ok(req) = read_frame::<_, IpcRequest>(&mut inst) else {
                            break;
                        };
                        let Some((resp, delay)) = answer(&req, conn, i) else {
                            break;
                        };
                        thread::sleep(delay);
                        if write_frame(&mut inst, &resp).is_err() {
                            break;
                        }
                    }
                });
            }
        });
        ready_rx.recv().unwrap();
    }

    fn link_for(name: &str) -> ServerLink {
        let mut link = ServerLink::with_target(name.to_owned(), None);
        // Explanations as for a normal program, whatever account runs the tests.
        link.host_may_spawn = true;
        link
    }

    #[test]
    fn offline_link_backs_off_without_blocking() {
        let mut link = link_for(&default_pipe_name());
        let t0 = Instant::now();
        assert!(link.request(&IpcRequest::Ping, KEY_TIMEOUT).is_none());
        assert_eq!(link.status(), LinkStatus::Offline);
        assert_eq!(link.candidate_note(), "服务未连接");
        assert_eq!(link.retry_delay, Duration::from_secs(1));
        // Inside the backoff window nothing is tried at all.
        assert!(link.request(&convert(), KEY_TIMEOUT).is_none());
        assert!(t0.elapsed() < Duration::from_millis(300));
        assert_eq!(link.retry_delay, Duration::from_secs(1));
        for _ in 0..8 {
            link.retry_at = None;
            assert!(!link.ensure_connected());
        }
        assert_eq!(link.retry_delay, RETRY_MAX);
        // Without a server executable nothing can be (re)started.
        assert!(!link.may_start_server());
        assert!(!link.restart());
        link.host_may_spawn = false;
        assert_eq!(link.candidate_note(), "服务未运行");
        assert!(link.tooltip_text().contains("普通程序"));
    }

    #[test]
    fn tracks_model_loading_and_recovery() {
        let name = default_pipe_name();
        let loaded = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&loaded);
        serve(
            &name,
            1,
            Arc::new(move |req, _, _| {
                let ready = flag.load(Ordering::SeqCst);
                let resp = match req {
                    IpcRequest::Ping => pong(ready),
                    IpcRequest::Convert { .. } if !ready => IpcResponse::Error {
                        message: ERR_MODEL_LOADING.into(),
                    },
                    IpcRequest::Convert { .. } => candidates("你好"),
                    _ => IpcResponse::Ack { ok: true },
                };
                Some((resp, Duration::ZERO))
            }),
        );
        let mut link = link_for(&name);
        let resp = link.request(&convert(), KEY_TIMEOUT);
        assert!(matches!(resp, Some(IpcResponse::Error { .. })));
        assert_eq!(link.status(), LinkStatus::Loading);
        assert!(link.take_status_changed());
        assert!(!link.take_status_changed());
        assert_eq!(link.candidate_note(), "正在加载…");

        // Polling a loading server is rate limited ...
        loaded.store(true, Ordering::SeqCst);
        link.poll();
        assert_eq!(link.status(), LinkStatus::Loading);
        // ... and notices the loaded model once due.
        link.last_ping = None;
        link.poll();
        assert_eq!(link.status(), LinkStatus::Connected);
        assert_eq!(link.candidate_note(), "");
        assert!(matches!(
            link.request(&convert(), KEY_TIMEOUT),
            Some(IpcResponse::Candidates { .. })
        ));
        assert_eq!(link.status(), LinkStatus::Connected);
    }

    #[test]
    fn slow_answers_drop_the_connection_then_go_offline() {
        let name = default_pipe_name();
        serve(
            &name,
            3,
            Arc::new(|req, _, _| {
                Some(match req {
                    IpcRequest::Ping => (pong(true), Duration::ZERO),
                    _ => (candidates("慢"), Duration::from_millis(700)),
                })
            }),
        );
        let mut link = link_for(&name);
        let t0 = Instant::now();
        assert!(link
            .request(&convert(), Duration::from_millis(100))
            .is_none());
        assert!(t0.elapsed() < Duration::from_millis(450));
        // One timeout costs the connection, not the status.
        assert_eq!(link.status(), LinkStatus::Connected);
        assert!(link.client.is_none());
        assert!(link.retry_at.is_none());
        // A second one in a row: offline, with backoff.
        assert!(link
            .request(&convert(), Duration::from_millis(100))
            .is_none());
        assert_eq!(link.status(), LinkStatus::Offline);
        assert!(link.retry_at.is_some());
    }

    #[test]
    fn reconnects_once_after_the_server_restarted() {
        let name = default_pipe_name();
        serve(
            &name,
            2,
            Arc::new(|req, conn, _| match req {
                IpcRequest::Ping => Some((pong(true), Duration::ZERO)),
                // The first connection is dropped by the "old" server at its first real request.
                _ if conn == 0 => None,
                _ => Some((candidates("你好"), Duration::ZERO)),
            }),
        );
        let mut link = link_for(&name);
        link.poll();
        assert_eq!(link.status(), LinkStatus::Connected);
        assert!(matches!(
            link.request(&convert(), KEY_TIMEOUT),
            Some(IpcResponse::Candidates { .. })
        ));
        assert_eq!(link.status(), LinkStatus::Connected);
    }

    #[test]
    fn a_budget_bounds_the_total_wait() {
        let name = default_pipe_name();
        serve(
            &name,
            4,
            Arc::new(|req, _, _| {
                Some(match req {
                    IpcRequest::Ping => (pong(true), Duration::ZERO),
                    _ => (candidates("慢"), Duration::from_millis(300)),
                })
            }),
        );
        let mut link = link_for(&name);
        link.poll();
        assert_eq!(link.status(), LinkStatus::Connected);
        let t0 = Instant::now();
        link.begin_budget(Duration::from_millis(500));
        assert!(link.request(&convert(), KEY_TIMEOUT).is_some());
        // Only about 200 ms are left for the second one.
        assert!(link.request(&convert(), KEY_TIMEOUT).is_none());
        assert!(t0.elapsed() < Duration::from_millis(650));
        // Spent: nothing more is tried, and that alone does not make the server offline.
        assert!(link.request(&IpcRequest::Ping, KEY_TIMEOUT).is_none());
        assert!(t0.elapsed() < Duration::from_millis(700));
        link.end_budget();
        assert_ne!(link.status(), LinkStatus::Offline);
    }

    fn some_exe() -> PathBuf {
        PathBuf::from(r"C:\nowhere\ime-server.exe")
    }

    /// Holds `ime-server`'s single-instance mutex for `pipe_name`, as a running server does.
    fn hold_server_mutex(pipe_name: &str) -> HANDLE {
        let name = to_wide_null(&server_mutex_name(pipe_name));
        unsafe { CreateMutexW(None, false, PCWSTR(name.as_ptr())) }.expect("create mutex")
    }

    #[test]
    fn restart_starts_a_missing_server() {
        let starts = Cell::new(0);
        let outcome = restart_server(
            &default_pipe_name(),
            &some_exe(),
            Duration::from_millis(300),
            Duration::from_secs(2),
            &|_| {
                starts.set(starts.get() + 1);
                Ok(())
            },
        );
        assert_eq!(outcome, RestartOutcome::Started);
        assert_eq!(starts.get(), 1);
    }

    #[test]
    fn restart_waits_until_the_old_server_has_exited() {
        let name = default_pipe_name();
        serve(
            &name,
            1,
            Arc::new(|req, _, _| match req {
                IpcRequest::Shutdown => Some((IpcResponse::Ack { ok: true }, Duration::ZERO)),
                _ => None,
            }),
        );
        // The old server exits (gives up its mutex) a moment after it answered.
        let held = hold_server_mutex(&name).0 as usize;
        thread::spawn(move || {
            thread::sleep(Duration::from_millis(300));
            unsafe {
                let _ = CloseHandle(HANDLE(held as *mut c_void));
            }
        });
        let starts = Cell::new(0);
        let t0 = Instant::now();
        let outcome = restart_server(
            &name,
            &some_exe(),
            Duration::from_millis(500),
            Duration::from_secs(5),
            &|_| {
                starts.set(starts.get() + 1);
                Ok(())
            },
        );
        assert_eq!(outcome, RestartOutcome::Started);
        assert!(t0.elapsed() >= Duration::from_millis(250));
        assert_eq!(starts.get(), 1);
    }

    #[test]
    fn restart_leaves_hung_refusing_and_lingering_servers_alone() {
        let hung = default_pipe_name();
        serve(
            &hung,
            1,
            Arc::new(|_, _, _| Some((IpcResponse::Ack { ok: true }, Duration::from_millis(800)))),
        );
        let refusing = default_pipe_name();
        serve(
            &refusing,
            1,
            Arc::new(|_, _, _| {
                let message = "没有权限执行这个操作".to_owned();
                Some((IpcResponse::Error { message }, Duration::ZERO))
            }),
        );
        let lingering = default_pipe_name();
        serve(
            &lingering,
            1,
            Arc::new(|_, _, _| Some((IpcResponse::Ack { ok: true }, Duration::ZERO))),
        );
        let held = hold_server_mutex(&lingering);
        let starts = Cell::new(0);
        let start = |_: &Path| {
            starts.set(starts.get() + 1);
            Ok(())
        };
        let short = Duration::from_millis(300);
        assert_eq!(
            restart_server(
                &hung,
                &some_exe(),
                Duration::from_millis(200),
                short,
                &start
            ),
            RestartOutcome::NoAnswer
        );
        assert_eq!(
            restart_server(&refusing, &some_exe(), short, short, &start),
            RestartOutcome::Refused
        );
        assert_eq!(
            restart_server(&lingering, &some_exe(), short, short, &start),
            RestartOutcome::StillRunning
        );
        assert_eq!(starts.get(), 0);
        unsafe {
            let _ = CloseHandle(held);
        }
    }
}
