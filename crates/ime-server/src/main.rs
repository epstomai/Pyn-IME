//! Single local inference and guarded-learning service over Win32 Named Pipes.
//!
//! Listens on the per-user pipe (`ime_ipc::pipe::user_pipe_name`) at once and loads the model in
//! the background. Logs to `%LOCALAPPDATA%\Pyn\server.log`, never what the user types.

#![cfg_attr(not(test), windows_subsystem = "windows")]

mod log;
mod phrases;
mod service;

use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use ime_ipc::config::{data_dir, ImeConfig, CUSTOM_PHRASES_FILE, SERVER_LOG_FILE};
use ime_ipc::pipe::{
    current_process_token, to_wide_null, user_pipe_name, NamedPipeClient, NamedPipeServerInstance,
    PipeAudience,
};
use ime_ipc::protocol::{
    read_frame, write_frame, IpcRequest, IpcResponse, DEFAULT_PIPE_NAME, LEGACY_PIPE_NAME,
};
use windows::Win32::Foundation::{CloseHandle, GetLastError, ERROR_ALREADY_EXISTS, HANDLE};
use windows::Win32::System::Console::{
    AttachConsole, GetStdHandle, ATTACH_PARENT_PROCESS, STD_ERROR_HANDLE, STD_HANDLE,
    STD_OUTPUT_HANDLE,
};
use windows::Win32::System::Threading::CreateMutexW;
use windows_core::PCWSTR;

use crate::log::{log_error, log_info, log_warn};
use crate::service::{ClientAccess, ModelSource, ServerCtx, ServerSetup};

const UPDATE_STARTUP_DELAY_SECS: u64 = 15;
const UPDATE_POLL_SECS: u64 = 60;
/// I/O budget of `--ping` / `--shutdown` once connected (shutdown saves the dictionary first).
const CONTROL_IO_TIMEOUT: Duration = Duration::from_secs(10);

struct CliArgs {
    pipe_name: String,
    model_path: Option<PathBuf>,
    reranker_path: Option<PathBuf>,
    no_reranker: bool,
    user_dict_path: Option<PathBuf>,
    no_learn: bool,
    ping: bool,
    shutdown: bool,
}

fn parse_args() -> Result<CliArgs, String> {
    let mut pipe_name = user_pipe_name();
    let mut model_path: Option<PathBuf> = None;
    let mut reranker_path: Option<PathBuf> = None;
    let mut no_reranker = false;
    let mut user_dict_path: Option<PathBuf> = None;
    let mut no_learn = false;
    let mut ping = false;
    let mut shutdown = false;

    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--pipe" => {
                pipe_name = args
                    .next()
                    .ok_or_else(|| "--pipe requires a pipe name".to_owned())?;
            }
            "--model" => {
                let p = args
                    .next()
                    .ok_or_else(|| "--model requires a path".to_owned())?;
                model_path = Some(PathBuf::from(p));
            }
            "--reranker" => {
                let p = args
                    .next()
                    .ok_or_else(|| "--reranker requires a path".to_owned())?;
                reranker_path = Some(PathBuf::from(p));
            }
            "--no-reranker" => no_reranker = true,
            "--user-dict" => {
                let p = args
                    .next()
                    .ok_or_else(|| "--user-dict requires a path".to_owned())?;
                user_dict_path = Some(PathBuf::from(p));
            }
            "--no-learn" => no_learn = true,
            "--ping" => ping = true,
            "--shutdown" => shutdown = true,
            other => return Err(format!("unknown argument: {other}")),
        }
    }
    Ok(CliArgs {
        pipe_name,
        model_path,
        reranker_path,
        no_reranker,
        user_dict_path,
        no_learn,
        ping,
        shutdown,
    })
}

fn exe_dir() -> Option<PathBuf> {
    std::env::current_exe().ok()?.parent().map(Path::to_path_buf)
}

fn resolve_model_path(explicit: Option<PathBuf>, env_var: &str, filename: &str) -> Option<PathBuf> {
    if let Some(p) = explicit {
        return Some(p);
    }
    if let Ok(env_val) = std::env::var(env_var) {
        if !env_val.is_empty() {
            return Some(PathBuf::from(env_val));
        }
    }
    let mut candidates = Vec::new();
    if let Some(dir) = exe_dir() {
        candidates.push(dir.join("models").join(filename));
        candidates.push(dir.join(filename));
    }
    candidates.push(PathBuf::from("models").join(filename));
    candidates.into_iter().find(|p| p.exists())
}

fn resolve_user_dict_path(explicit: Option<PathBuf>) -> PathBuf {
    if let Some(p) = explicit {
        return p;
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

struct MutexGuard {
    handle: HANDLE,
}

impl Drop for MutexGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.handle);
        }
    }
}

/// Single-instance mutex of one pipe name. `Local\` is per logon session and the per-user pipe
/// name carries a hash of the user SID, so every user in every session gets one service.
fn mutex_name_for(pipe_name: &str) -> String {
    let tail = pipe_name.rsplit('\\').next().unwrap_or(pipe_name);
    format!(r"Local\PynServerMutex_{tail}")
}

fn acquire_single_instance_mutex(name: &str) -> io::Result<Option<MutexGuard>> {
    let wide = to_wide_null(name);
    let handle = unsafe { CreateMutexW(None, false, PCWSTR(wide.as_ptr())) }
        .map_err(|e| io::Error::from_raw_os_error(e.code().0))?;
    let err = unsafe { GetLastError() };
    if err == ERROR_ALREADY_EXISTS {
        unsafe {
            let _ = CloseHandle(handle);
        }
        return Ok(None);
    }
    Ok(Some(MutexGuard { handle }))
}

/// One pipe name this instance listens on.
struct Listener {
    name: String,
    audience: PipeAudience,
}

/// Accept loop of one pipe name. The next instance is created before an accepted client is handed
/// to its thread, so the name never disappears (and cannot be claimed by someone else) while the
/// service runs.
fn serve_pipe_loop(ctx: Arc<ServerCtx>, listener: Listener) {
    // The very first instance of the per-user name must be ours, not a squatter's.
    let mut first_instance = listener.audience == PipeAudience::CurrentUser;
    let mut next: Option<NamedPipeServerInstance> = None;
    let mut failures = 0u32;
    while !ctx.is_shutting_down() {
        let pipe = match next.take() {
            Some(pipe) => pipe,
            None => match NamedPipeServerInstance::create_with(
                &listener.name,
                listener.audience,
                first_instance,
            ) {
                Ok(pipe) => {
                    if failures > 0 {
                        log_info!("listening on {} again", listener.name);
                    }
                    failures = 0;
                    first_instance = false;
                    pipe
                }
                Err(err) => {
                    failures += 1;
                    if failures == 1 || failures.is_multiple_of(300) {
                        if first_instance && err.kind() == ErrorKind::PermissionDenied {
                            log_error!(
                                "pipe {} already exists in another process; retrying",
                                listener.name
                            );
                        } else {
                            log_error!("CreateNamedPipeW({}) failed: {err}", listener.name);
                        }
                    }
                    std::thread::sleep(Duration::from_millis(200));
                    continue;
                }
            },
        };
        if let Err(err) = pipe.accept() {
            // A client that connected and left before the accept (`BrokenPipe`) is harmless.
            if err.kind() != ErrorKind::BrokenPipe {
                log_warn!("ConnectNamedPipe({}) failed: {err}", listener.name);
            }
            continue;
        }
        if ctx.is_shutting_down() {
            break;
        }
        next = NamedPipeServerInstance::create_with(&listener.name, listener.audience, false).ok();
        let ctx_cloned = Arc::clone(&ctx);
        if let Err(err) = std::thread::Builder::new()
            .name("pipe-client".to_owned())
            .spawn(move || serve_connection(pipe, ctx_cloned))
        {
            log_error!("cannot start a thread for a pipe client: {err}");
        }
    }
}

fn serve_connection(mut pipe: NamedPipeServerInstance, ctx: Arc<ServerCtx>) {
    // Every user's service also listens on the shared legacy names: only serve this session.
    if let Some(own_session) = ctx.session_id {
        match pipe.client_session_id() {
            Ok(session) if session != own_session => {
                log_refused_session(session);
                return;
            }
            Ok(_) => {}
            Err(err) => log_warn!("cannot read a pipe client's session: {err}"),
        }
    }
    // Decided from the client's token on the first request that needs it.
    let mut client_access: Option<ClientAccess> = None;
    loop {
        if ctx.is_shutting_down() {
            break;
        }
        let req: IpcRequest = match read_frame(&mut pipe) {
            Ok(r) => r,
            Err(e)
                if matches!(
                    e.kind(),
                    ErrorKind::UnexpectedEof | ErrorKind::BrokenPipe | ErrorKind::ConnectionReset
                ) =>
            {
                break;
            }
            Err(e) => {
                // Only the kind: decode errors can quote the request.
                log_warn!("dropping a pipe client after an unreadable request ({:?})", e.kind());
                let _ = write_frame(
                    &mut pipe,
                    &IpcResponse::Error {
                        message: e.to_string(),
                    },
                );
                break;
            }
        };

        let access = if service::needs_manage_access(&req) {
            *client_access.get_or_insert_with(|| {
                ClientAccess::for_client(pipe.client_token().ok().as_ref(), ctx.own_integrity)
            })
        } else {
            ClientAccess::NONE
        };
        let is_shutdown = matches!(req, IpcRequest::Shutdown);
        let resp = service::dispatch(&ctx, req, access);
        let stopping = is_shutdown && ctx.is_shutting_down();
        if write_frame(&mut pipe, &resp).is_err() {
            break;
        }
        if stopping {
            wake_listeners(&ctx);
            break;
        }
    }
}

/// Wakes every accept loop (blocked in `ConnectNamedPipe`) so it sees the shutdown flag.
fn wake_listeners(ctx: &ServerCtx) {
    for name in &ctx.listen_names {
        let _ = NamedPipeClient::connect(name, 200);
    }
}

/// Logs a refused client from another logon session, at most once a minute (old DLLs retry).
fn log_refused_session(session: u32) {
    static LAST_LOGGED: AtomicU64 = AtomicU64::new(0);
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let last = LAST_LOGGED.load(Ordering::Relaxed);
    if now >= last + 60
        && LAST_LOGGED
            .compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed)
            .is_ok()
    {
        log_warn!("refused a pipe client from logon session {session}");
    }
}

fn has_valid_std_handle(kind: STD_HANDLE) -> bool {
    matches!(unsafe { GetStdHandle(kind) }, Ok(h) if !h.0.is_null() && !h.is_invalid())
}

fn attach_parent_console_if_needed() {
    if !has_valid_std_handle(STD_OUTPUT_HANDLE) && !has_valid_std_handle(STD_ERROR_HANDLE) {
        let _ = unsafe { AttachConsole(ATTACH_PARENT_PROCESS) };
    }
}

fn run_control_command(pipe_name: &str, req: IpcRequest) -> ! {
    attach_parent_console_if_needed();
    let result = NamedPipeClient::connect(pipe_name, 1000).and_then(|mut client| {
        client.set_io_timeout(Some(CONTROL_IO_TIMEOUT));
        client.request(&req)
    });
    match result {
        Ok(resp) => {
            println!("{}", serde_json::to_string(&resp).unwrap_or_default());
            std::process::exit(0);
        }
        Err(err) => {
            eprintln!("ime-server control error: {err}");
            std::process::exit(1);
        }
    }
}

fn main() {
    let cli = match parse_args() {
        Ok(c) => c,
        Err(msg) => {
            attach_parent_console_if_needed();
            eprintln!("error: {msg}");
            std::process::exit(2);
        }
    };

    if cli.ping {
        run_control_command(&cli.pipe_name, IpcRequest::Ping);
    }
    if cli.shutdown {
        run_control_command(&cli.pipe_name, IpcRequest::Shutdown);
    }

    let data_dir = data_dir();
    log::init(data_dir.join(SERVER_LOG_FILE));
    log::install_panic_hook();
    log_info!(
        "ime-server {} starting: pid {}, args {:?}, pipe {}",
        ime_ipc::updater::CURRENT_VERSION,
        std::process::id(),
        std::env::args().skip(1).collect::<Vec<_>>(),
        cli.pipe_name
    );
    let me = current_process_token().ok();
    match &me {
        Some(me) => {
            log_info!(
                "logon session {}, integrity 0x{:x}{}",
                me.session_id,
                me.integrity_rid,
                if me.app_container { ", AppContainer" } else { "" }
            );
            if me.elevated_split_token {
                log_warn!(
                    "running elevated because an elevated program started it; it still serves \
                     the user's normal programs, but refuses file import/export to them"
                );
            } else if me.is_elevated() {
                log_info!("running with administrator rights (no UAC split token for this logon)");
            }
            if me.is_service_account() {
                log_warn!("running as service account {}", me.user_sid);
            }
        }
        None => log_warn!("cannot read the process token; pipe clients are not checked by session"),
    }

    let _mutex_guard = match acquire_single_instance_mutex(&mutex_name_for(&cli.pipe_name)) {
        Ok(Some(guard)) => guard,
        Ok(None) => {
            log_info!("another ime-server already serves {}; exiting", cli.pipe_name);
            return;
        }
        Err(err) => {
            log_error!("single-instance mutex failed: {err}");
            std::process::exit(1);
        }
    };

    // Only the instance on the user's own pipe also serves the legacy shared names (TSF DLLs
    // loaded before an upgrade) and checks for updates; `--pipe` test instances do neither.
    let is_default_instance = cli.pipe_name == user_pipe_name();
    let main_listener = Listener {
        name: cli.pipe_name.clone(),
        audience: PipeAudience::CurrentUser,
    };
    let legacy_listeners: Vec<Listener> = if is_default_instance {
        [DEFAULT_PIPE_NAME, LEGACY_PIPE_NAME]
            .into_iter()
            .filter(|name| *name != cli.pipe_name)
            .map(|name| Listener {
                name: name.to_owned(),
                audience: PipeAudience::SharedLegacy,
            })
            .collect()
    } else {
        Vec::new()
    };

    let config_path = ImeConfig::default_config_path();
    let ctx = Arc::new(ServerCtx::new(ServerSetup {
        listen_names: std::iter::once(&main_listener)
            .chain(&legacy_listeners)
            .map(|l| l.name.clone())
            .collect(),
        session_id: me.as_ref().map(|t| t.session_id),
        own_integrity: me.as_ref().map_or(0, |t| t.integrity_rid),
        user_dict_path: resolve_user_dict_path(cli.user_dict_path),
        config: ImeConfig::load_from(&config_path),
        config_path,
        phrases_path: data_dir.join(CUSTOM_PHRASES_FILE),
        force_no_learn: cli.no_learn,
    }));

    // Listen at once: the model (~180 MB) and the user dictionary load in the background, and
    // requests that need them answer `model_loading` until then.
    let mut legacy_threads = Vec::new();
    for listener in legacy_listeners {
        let legacy_ctx = Arc::clone(&ctx);
        match std::thread::Builder::new()
            .name("pipe-legacy".to_owned())
            .spawn(move || serve_pipe_loop(legacy_ctx, listener))
        {
            Ok(handle) => legacy_threads.push(handle),
            Err(err) => log_error!("cannot start a legacy pipe listener: {err}"),
        }
    }
    let source = ModelSource {
        model_path: cli.model_path,
        reranker_path: cli.reranker_path,
        no_reranker: cli.no_reranker,
    };
    if let Err(err) = service::spawn_model_loader(Arc::clone(&ctx), source) {
        log_error!("cannot start the model loader: {err}");
        std::process::exit(1);
    }

    let update_thread = if is_default_instance {
        let upd_ctx = Arc::clone(&ctx);
        Some(std::thread::spawn(move || {
            run_background_update_loop(&upd_ctx);
        }))
    } else {
        None
    };

    serve_pipe_loop(Arc::clone(&ctx), main_listener);

    service::flush_user_dict(&ctx, true);
    // Give the other threads a moment to finish, but do not wait on them: the wake-up connection
    // of a shared legacy name can land on another user's service, leaving our accept loop asleep.
    // Returning from `main` ends them.
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline
        && !legacy_threads
            .iter()
            .chain(update_thread.iter())
            .all(|handle| handle.is_finished())
    {
        std::thread::sleep(Duration::from_millis(20));
    }
    log_info!("ime-server stopped");
}

fn sleep_until_shutdown(ctx: &ServerCtx, secs: u64) -> bool {
    for _ in 0..secs {
        if ctx.shutdown.load(Ordering::Relaxed) {
            return true;
        }
        std::thread::sleep(Duration::from_secs(1));
    }
    ctx.shutdown.load(Ordering::Relaxed)
}

fn spawn_update_prompt() {
    use std::os::windows::process::CommandExt;
    const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;

    let Some(dir) = exe_dir() else {
        return;
    };
    let settings_exe = dir.join("ime-settings.exe");
    if !settings_exe.is_file() {
        return;
    }
    let _ = std::process::Command::new(&settings_exe)
        .arg("--update-prompt")
        .current_dir(&dir)
        .creation_flags(CREATE_NEW_PROCESS_GROUP)
        .spawn();
}

fn run_background_update_loop(ctx: &ServerCtx) {
    if sleep_until_shutdown(ctx, UPDATE_STARTUP_DELAY_SECS) {
        return;
    }
    while !ctx.shutdown.load(Ordering::Relaxed) {
        let auto_check = ctx.auto_check_updates();
        if auto_check {
            let state_path = ime_ipc::updater::default_update_state_path();
            let state = ime_ipc::updater::UpdateState::load_from(&state_path);
            if state.should_auto_check(ime_ipc::updater::unix_now()) {
                if let Ok((mut new_state, true)) =
                    ime_ipc::updater::check_for_update_and_save(&state_path)
                {
                    if let Some(rel) = new_state.available_update().cloned() {
                        if rel.version != new_state.dismissed_version
                            && rel.version != new_state.last_notified_version
                        {
                            new_state.last_notified_version = rel.version;
                            let _ = new_state.save_atomic(&state_path);
                            spawn_update_prompt();
                        }
                    }
                }
            }
        }
        if sleep_until_shutdown(ctx, UPDATE_POLL_SECS) {
            break;
        }
    }
}
