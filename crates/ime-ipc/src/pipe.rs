//! Win32 Named Pipe server/client with AppContainer-accessible DACL and detached launcher.
//!
//! Each user and logon session has its own pipe ([`user_pipe_name`]) that only this user (also
//! from its elevated and AppContainer processes) and SYSTEM can open. The old machine-wide names
//! stay available for TSF DLLs loaded before an upgrade ([`PipeAudience::SharedLegacy`]); servers
//! check the client's logon session on those before serving.

use std::ffi::c_void;
use std::io::{self, Read, Write};
use std::os::windows::ffi::OsStrExt;
use std::path::Path;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{
    CloseHandle, LocalFree, ERROR_BROKEN_PIPE, ERROR_IO_PENDING, ERROR_PIPE_BUSY,
    ERROR_PIPE_CONNECTED, ERROR_PIPE_NOT_CONNECTED, ERROR_SEM_TIMEOUT, HANDLE, HLOCAL,
    INVALID_HANDLE_VALUE, WAIT_OBJECT_0,
};
use windows::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
};
use windows::Win32::Security::{
    GetSidSubAuthority, GetSidSubAuthorityCount, GetTokenInformation, RevertToSelf,
    TokenElevationType, TokenElevationTypeFull, TokenIntegrityLevel, TokenIsAppContainer,
    TokenSessionId, TokenUser, PSECURITY_DESCRIPTOR, PSID, SECURITY_ATTRIBUTES,
    TOKEN_INFORMATION_CLASS, TOKEN_MANDATORY_LABEL, TOKEN_QUERY, TOKEN_USER,
};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FlushFileBuffers, ReadFile, WriteFile, FILE_FLAGS_AND_ATTRIBUTES,
    FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_FLAG_OVERLAPPED, FILE_SHARE_NONE, OPEN_EXISTING,
    PIPE_ACCESS_DUPLEX, SECURITY_IDENTIFICATION, SECURITY_SQOS_PRESENT,
};
use windows::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, GetNamedPipeClientSessionId,
    GetNamedPipeServerSessionId, ImpersonateNamedPipeClient, WaitNamedPipeW, PIPE_READMODE_BYTE,
    PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_UNLIMITED_INSTANCES, PIPE_WAIT,
};
use windows::Win32::System::Threading::{
    CreateEventW, CreateProcessW, GetCurrentProcess, GetCurrentThread, OpenProcessToken,
    OpenThreadToken, WaitForSingleObject, PROCESS_CREATION_FLAGS, PROCESS_INFORMATION,
    STARTUPINFOW,
};
use windows::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
use windows_core::{PCWSTR, PWSTR};

use crate::protocol::{read_frame, write_frame, IpcRequest, IpcResponse, DEFAULT_PIPE_NAME};

const SDDL_REVISION_1: u32 = 1;
/// DACL of the legacy machine-wide names: every authenticated user, because every user's service
/// listens there and DLLs from before the per-user pipe connect there.
const LEGACY_PIPE_SDDL: &str = "D:(A;;GA;;;BA)(A;;GA;;;SY)(A;;GA;;;AU)(A;;GRGW;;;AC)S:(ML;;NW;;;LW)";
/// What AppContainer clients get on the per-user pipe: `FILE_READ_DATA | FILE_WRITE_DATA |
/// FILE_READ_ATTRIBUTES | READ_CONTROL | SYNCHRONIZE`. Unlike `GRGW` this leaves out
/// `FILE_CREATE_PIPE_INSTANCE`, so a sandboxed app cannot add an impostor instance of the pipe.
const APPCONTAINER_CLIENT_RIGHTS: &str = "0x120083";
/// Access a client asks for: `FILE_READ_DATA | FILE_WRITE_DATA | FILE_READ_ATTRIBUTES |
/// SYNCHRONIZE` (`GENERIC_WRITE` would also ask for `FILE_CREATE_PIPE_INSTANCE`).
const CLIENT_ACCESS: u32 = 0x0001 | 0x0002 | 0x0080 | 0x0010_0000;
/// `GetCurrentProcessToken()` pseudo handle (Windows 8+).
const CURRENT_PROCESS_TOKEN: isize = -4;
const DETACHED_PROCESS: u32 = 0x0000_0008;
const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const CREATE_BREAKAWAY_FROM_JOB: u32 = 0x0100_0000;

/// Mandatory integrity levels, as in [`TokenSummary::integrity_rid`].
pub const INTEGRITY_LOW: u32 = 0x1000;
pub const INTEGRITY_MEDIUM: u32 = 0x2000;
pub const INTEGRITY_HIGH: u32 = 0x3000;

pub fn to_wide_null(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Who may open a server pipe instance.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PipeAudience {
    /// The current user (also from its elevated and AppContainer processes) and SYSTEM.
    CurrentUser,
    /// Legacy machine-wide DACL for [`DEFAULT_PIPE_NAME`] / `LEGACY_PIPE_NAME`: any
    /// authenticated user may connect, so check [`NamedPipeServerInstance::client_session_id`].
    SharedLegacy,
}

pub struct NamedPipeServerInstance {
    handle: HANDLE,
}

unsafe impl Send for NamedPipeServerInstance {}

impl NamedPipeServerInstance {
    /// Creates a listening instance that only the current user and SYSTEM can open (see
    /// [`PipeAudience::CurrentUser`]). Remote clients are always rejected.
    pub fn create(pipe_name: &str) -> io::Result<Self> {
        Self::create_with(pipe_name, PipeAudience::CurrentUser, false)
    }

    /// [`Self::create`] with an explicit audience. With `first_instance` the call fails
    /// (`PermissionDenied`) if any process already created this name: a server uses it for its
    /// very first instance so it never joins a name that someone else squats.
    pub fn create_with(
        pipe_name: &str,
        audience: PipeAudience,
        first_instance: bool,
    ) -> io::Result<Self> {
        let sddl = match audience {
            PipeAudience::CurrentUser => format!(
                "D:(A;;GA;;;{})(A;;GA;;;SY)(A;;{APPCONTAINER_CLIENT_RIGHTS};;;AC)S:(ML;;NW;;;LW)",
                current_process_token()?.user_sid
            ),
            PipeAudience::SharedLegacy => LEGACY_PIPE_SDDL.to_owned(),
        };
        let wide_name = to_wide_null(pipe_name);
        let wide_sddl = to_wide_null(&sddl);
        let mut sd = PSECURITY_DESCRIPTOR::default();

        unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                PCWSTR(wide_sddl.as_ptr()),
                SDDL_REVISION_1,
                &mut sd,
                None,
            )
            .map_err(win_error)?;
        }

        let sa = SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: sd.0,
            bInheritHandle: false.into(),
        };
        let mut open_mode = PIPE_ACCESS_DUPLEX.0;
        if first_instance {
            open_mode |= FILE_FLAG_FIRST_PIPE_INSTANCE.0;
        }

        let handle = unsafe {
            CreateNamedPipeW(
                PCWSTR(wide_name.as_ptr()),
                FILE_FLAGS_AND_ATTRIBUTES(open_mode),
                PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
                PIPE_UNLIMITED_INSTANCES,
                65536,
                65536,
                0,
                Some(&sa),
            )
        };
        let create_error = io::Error::last_os_error();

        unsafe {
            let _ = LocalFree(Some(HLOCAL(sd.0)));
        }

        if handle == INVALID_HANDLE_VALUE || handle.is_invalid() {
            return Err(create_error);
        }
        Ok(Self { handle })
    }

    pub fn accept(&self) -> io::Result<()> {
        match unsafe { ConnectNamedPipe(self.handle, None) } {
            Ok(()) => Ok(()),
            Err(e) if e.code() == ERROR_PIPE_CONNECTED.to_hresult() => Ok(()),
            Err(e) => Err(win_error(e)),
        }
    }

    /// Logon session of the connected client.
    pub fn client_session_id(&self) -> io::Result<u32> {
        let mut session = 0u32;
        unsafe { GetNamedPipeClientSessionId(self.handle, &mut session) }.map_err(win_error)?;
        Ok(session)
    }

    /// Token facts of the connected client (user, session, AppContainer, integrity). Call it
    /// after reading from the pipe: the pipe file system impersonates the security context of
    /// the last message read. Works for clients that only allow identification.
    pub fn client_token(&self) -> io::Result<TokenSummary> {
        unsafe { ImpersonateNamedPipeClient(self.handle) }.map_err(win_error)?;
        let mut token = HANDLE::default();
        // `OpenAsSelf`: open the thread token with the server's own rights, which also works for
        // identification-level impersonation.
        let summary = unsafe { OpenThreadToken(GetCurrentThread(), TOKEN_QUERY, true, &mut token) }
            .map_err(win_error)
            .and_then(|()| {
                let summary = token_summary(token);
                unsafe {
                    let _ = CloseHandle(token);
                }
                summary
            });
        if unsafe { RevertToSelf() }.is_err() {
            // Never go on running under the client's identity.
            std::process::abort();
        }
        summary
    }
}

impl Read for NamedPipeServerInstance {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        pipe_read(self.handle, buf)
    }
}

impl Write for NamedPipeServerInstance {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        pipe_write(self.handle, buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        unsafe { FlushFileBuffers(self.handle).map_err(|e| io::Error::from_raw_os_error(e.code().0)) }
    }
}

impl Drop for NamedPipeServerInstance {
    fn drop(&mut self) {
        unsafe {
            let _ = FlushFileBuffers(self.handle);
            let _ = DisconnectNamedPipe(self.handle);
            let _ = CloseHandle(self.handle);
        }
    }
}

/// Pipe name the current user's clients (TSF, settings) connect to and the server listens on:
/// `\\.\pipe\PynTSF_v2_s<session>_<hash of the user SID>`.
///
/// It is built only from the process token's user SID and logon session id, which every process
/// of the user can read: AppContainer (UWP / Store app) and low-integrity processes carry the real
/// user SID in their token, and the elevated processes of a UAC admin have the same SID and
/// session as the user's normal ones. So a TSF DLL computes the same name in any host process.
/// Falls back to [`DEFAULT_PIPE_NAME`] (still served as a legacy name) if the token is unreadable.
pub fn user_pipe_name() -> String {
    static NAME: OnceLock<String> = OnceLock::new();
    NAME.get_or_init(|| match current_process_token() {
        Ok(me) => pipe_name_for(&me.user_sid, me.session_id),
        Err(_) => DEFAULT_PIPE_NAME.to_owned(),
    })
    .clone()
}

/// The per-user pipe name for `user_sid` in logon session `session_id` (see [`user_pipe_name`]).
pub fn pipe_name_for(user_sid: &str, session_id: u32) -> String {
    // FNV-1a 64: fixed across builds and architectures (x86 and x64 DLLs must agree).
    let hash = user_sid.bytes().fold(0xcbf2_9ce4_8422_2325u64, |h, b| {
        (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3)
    });
    format!(r"\\.\pipe\PynTSF_v2_s{session_id}_{hash:016x}")
}

/// Security facts about a process or a pipe client.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TokenSummary {
    /// String SID of the token user (`S-1-5-21-...`); the real user also inside an AppContainer.
    pub user_sid: String,
    /// Logon session (fast user switching / Remote Desktop session).
    pub session_id: u32,
    pub app_container: bool,
    /// Mandatory integrity RID (`INTEGRITY_*`); 0 if it could not be read.
    pub integrity_rid: u32,
    /// Elevated half of a UAC split token: the same user also runs non-elevated programs.
    pub elevated_split_token: bool,
}

impl TokenSummary {
    /// SYSTEM, LOCAL SERVICE or NETWORK SERVICE.
    pub fn is_service_account(&self) -> bool {
        matches!(self.user_sid.as_str(), "S-1-5-18" | "S-1-5-19" | "S-1-5-20")
    }

    /// Runs with administrator rights (elevated, or high / system integrity).
    pub fn is_elevated(&self) -> bool {
        self.elevated_split_token || self.integrity_rid >= INTEGRITY_HIGH
    }
}

/// Token facts of this process (read once; they never change for a process).
pub fn current_process_token() -> io::Result<TokenSummary> {
    static CURRENT: OnceLock<Option<TokenSummary>> = OnceLock::new();
    CURRENT
        .get_or_init(|| read_current_process_token().ok())
        .clone()
        .ok_or_else(|| io::Error::other("cannot read the process token"))
}

pub struct NamedPipeClient {
    handle: HANDLE,
    /// Manual-reset event that the overlapped reads and writes complete on.
    event: HANDLE,
    /// Per-request I/O budget (see [`NamedPipeClient::set_io_timeout`]).
    io_timeout: Option<Duration>,
    /// Deadline shared by the write and the read of the request in progress.
    deadline: Option<Instant>,
    /// A request failed part-way (timeout, broken pipe, bad frame): the byte stream may stop
    /// mid-frame, so the connection is never used again.
    abandoned: bool,
}

unsafe impl Send for NamedPipeClient {}

impl NamedPipeClient {
    /// Connects to `pipe_name`. While every instance is busy it waits up to `wait_timeout_ms` in
    /// total (`0` = no waiting). Refuses a server that runs in another logon session.
    pub fn connect(pipe_name: &str, wait_timeout_ms: u32) -> io::Result<Self> {
        let wide_name = to_wide_null(pipe_name);
        let deadline = Instant::now() + Duration::from_millis(u64::from(wait_timeout_ms));
        let handle = loop {
            match open_pipe_handle(&wide_name) {
                Ok(handle) => break handle,
                Err(e) if e.code() == ERROR_PIPE_BUSY.to_hresult() => {
                    let left = remaining_ms(deadline);
                    if left == 0 {
                        return Err(pipe_busy_error());
                    }
                    // `WaitNamedPipeW` reads 0 as "server default" and u32::MAX as "forever";
                    // `remaining_ms` stays in between.
                    let waited = unsafe { WaitNamedPipeW(PCWSTR(wide_name.as_ptr()), left) };
                    if !waited.as_bool() {
                        let err = io::Error::last_os_error();
                        if err.raw_os_error() == Some(ERROR_SEM_TIMEOUT.0 as i32) {
                            return Err(pipe_busy_error());
                        }
                        return Err(err);
                    }
                }
                Err(e) => return Err(win_error(e)),
            }
        };
        let event = match unsafe { CreateEventW(None, true, false, PCWSTR::null()) } {
            Ok(event) => event,
            Err(e) => {
                unsafe {
                    let _ = CloseHandle(handle);
                }
                return Err(win_error(e));
            }
        };
        let client = Self {
            handle,
            event,
            io_timeout: None,
            deadline: None,
            abandoned: false,
        };
        client.check_server_session()?;
        Ok(client)
    }

    /// Bounds each later `request` (write + read) by `timeout`; `None` (the default) blocks.
    /// A request that runs out of time fails with `io::ErrorKind::TimedOut`, after which the
    /// connection is unusable: drop it and reconnect.
    pub fn set_io_timeout(&mut self, timeout: Option<Duration>) {
        self.io_timeout = timeout;
    }

    /// Sends `req` and reads the answer. After any error the connection is abandoned (later
    /// requests fail with `BrokenPipe` at once): drop it and reconnect.
    pub fn request(&mut self, req: &IpcRequest) -> io::Result<IpcResponse> {
        self.deadline = self.io_timeout.map(|t| Instant::now() + t);
        let result = write_frame(self, req).and_then(|()| read_frame(self));
        self.deadline = None;
        if result.is_err() {
            self.abandoned = true;
        }
        result
    }

    /// Refuses a server in another logon session: pipe names are machine-wide, so another user
    /// could create a look-alike name before the real server starts.
    fn check_server_session(&self) -> io::Result<()> {
        let mut server_session = 0u32;
        if unsafe { GetNamedPipeServerSessionId(self.handle, &mut server_session) }.is_err() {
            return Ok(()); // cannot tell
        }
        match current_process_token() {
            Ok(me) if me.session_id != server_session => Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "the pipe server runs in another logon session",
            )),
            _ => Ok(()),
        }
    }

    fn overlapped_io(&mut self, buf: IoBuf<'_>) -> io::Result<usize> {
        if self.abandoned {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "pipe connection abandoned after a failed request; reconnect",
            ));
        }
        let deadline = self
            .deadline
            .or_else(|| self.io_timeout.map(|t| Instant::now() + t));
        let mut ov = OVERLAPPED {
            hEvent: self.event,
            ..Default::default()
        };
        let reading = matches!(buf, IoBuf::Read(_));
        // SAFETY: `ov` and the buffer outlive the operation: every path below either returns
        // before anything was queued or waits for the operation to complete (also on timeout).
        let started = unsafe {
            match buf {
                IoBuf::Read(b) => ReadFile(self.handle, Some(b), None, Some(&mut ov as *mut _)),
                IoBuf::Write(b) => WriteFile(self.handle, Some(b), None, Some(&mut ov as *mut _)),
            }
        };
        if let Err(e) = started {
            if e.code() != ERROR_IO_PENDING.to_hresult() {
                return io_failure(e, reading);
            }
            let wait_ms = deadline.map_or(u32::MAX, remaining_ms);
            if unsafe { WaitForSingleObject(self.event, wait_ms) } != WAIT_OBJECT_0 {
                unsafe {
                    let _ = CancelIoEx(self.handle, Some(&ov as *const _));
                }
                let mut done = 0u32;
                // Wait for the cancellation before `ov` and the buffer go away.
                return match unsafe { GetOverlappedResult(self.handle, &ov, &mut done, true) } {
                    Ok(()) => Ok(done as usize), // completed just before the cancel
                    Err(_) => {
                        self.abandoned = true;
                        Err(io::Error::new(
                            io::ErrorKind::TimedOut,
                            "pipe request timed out",
                        ))
                    }
                };
            }
        }
        let mut done = 0u32;
        match unsafe { GetOverlappedResult(self.handle, &ov, &mut done, true) } {
            Ok(()) => Ok(done as usize),
            Err(e) => io_failure(e, reading),
        }
    }
}

enum IoBuf<'a> {
    Read(&'a mut [u8]),
    Write(&'a [u8]),
}

impl Read for NamedPipeClient {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        self.overlapped_io(IoBuf::Read(buf))
    }
}

impl Write for NamedPipeClient {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        self.overlapped_io(IoBuf::Write(buf))
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Drop for NamedPipeClient {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.handle);
            let _ = CloseHandle(self.event);
        }
    }
}

/// Starts `ime-server.exe` detached from the caller (no console, own process group, outside the
/// caller's job when allowed).
///
/// Refuses with `PermissionDenied` when the caller's identity would make a bad per-user service:
/// the elevated half of a UAC split token (the service would keep administrator rights while it
/// serves all the user's normal programs), AppContainer or low-integrity sandboxes (it could not
/// reach the user's data), and service accounts. Such callers only connect; a normal program of
/// the user (or the logon Run entry) starts the service.
pub fn spawn_server_detached(exe_path: &Path) -> io::Result<()> {
    if let Some(reason) = spawn_refusal(current_process_token().ok().as_ref()) {
        return Err(io::Error::new(io::ErrorKind::PermissionDenied, reason));
    }
    let base_flags = CREATE_NO_WINDOW | DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP;
    match start_process(exe_path, base_flags | CREATE_BREAKAWAY_FROM_JOB) {
        // Inside a job that does not allow breaking away: start inside it.
        Err(err) if err.kind() == io::ErrorKind::PermissionDenied => {
            start_process(exe_path, base_flags)
        }
        other => other,
    }
}

/// Starts `exe` (no arguments) with the `CREATE_*` process creation `flags`, handing it none of
/// the caller's handles and with the exe's own folder as current directory: a long-running child
/// must neither keep the caller's pipes open (a terminal or IDE waiting for them to close would
/// hang) nor hold on to the caller's current directory (a USB stick could not be ejected). The
/// process and thread handles are closed at once.
pub fn start_process(exe: &Path, flags: u32) -> io::Result<()> {
    let app: Vec<u16> = exe.as_os_str().encode_wide().chain(Some(0)).collect();
    // The command line is the quoted path; CreateProcessW may write into this buffer.
    let mut cmd_line: Vec<u16> = std::iter::once(u16::from(b'"'))
        .chain(exe.as_os_str().encode_wide())
        .chain([u16::from(b'"'), 0])
        .collect();
    let dir: Option<Vec<u16>> = exe
        .parent()
        .filter(|d| !d.as_os_str().is_empty())
        .map(|d| d.as_os_str().encode_wide().chain(Some(0)).collect());
    let startup = STARTUPINFOW {
        cb: std::mem::size_of::<STARTUPINFOW>() as u32,
        ..Default::default()
    };
    let mut info = PROCESS_INFORMATION::default();
    unsafe {
        CreateProcessW(
            PCWSTR(app.as_ptr()),
            Some(PWSTR(cmd_line.as_mut_ptr())),
            None,
            None,
            false,
            PROCESS_CREATION_FLAGS(flags),
            None,
            dir.as_ref().map_or(PCWSTR::null(), |d| PCWSTR(d.as_ptr())),
            &startup,
            &mut info,
        )
    }
    .map_err(win_error)?;
    unsafe {
        let _ = CloseHandle(info.hThread);
        let _ = CloseHandle(info.hProcess);
    }
    Ok(())
}

/// Why a process with this token must not start the service; `None` = it may (also when the
/// token is unknown, which keeps the old behavior). UAC turned off (a full admin token that is
/// not split) is the normal state of such machines and may start it.
fn spawn_refusal(me: Option<&TokenSummary>) -> Option<&'static str> {
    let me = me?;
    if me.elevated_split_token {
        Some("以管理员身份运行的程序不会启动输入法服务，在普通程序里打字或重新登录后会自动启动")
    } else if me.app_container || (me.integrity_rid != 0 && me.integrity_rid < INTEGRITY_MEDIUM) {
        Some("沙盒里的程序不能启动输入法服务")
    } else if me.is_service_account() {
        Some("系统服务账户不运行输入法服务")
    } else {
        None
    }
}

fn open_pipe_handle(wide_name: &[u16]) -> windows_core::Result<HANDLE> {
    unsafe {
        CreateFileW(
            PCWSTR(wide_name.as_ptr()),
            CLIENT_ACCESS,
            FILE_SHARE_NONE,
            None,
            OPEN_EXISTING,
            // Overlapped for timeouts; identification only, so the server (or an impostor that
            // holds the name) can see who we are but never act as us.
            FILE_FLAGS_AND_ATTRIBUTES(
                FILE_FLAG_OVERLAPPED.0 | SECURITY_SQOS_PRESENT.0 | SECURITY_IDENTIFICATION.0,
            ),
            None,
        )
    }
}

fn pipe_read(handle: HANDLE, buf: &mut [u8]) -> io::Result<usize> {
    if buf.is_empty() {
        return Ok(0);
    }
    let mut read = 0u32;
    match unsafe { ReadFile(handle, Some(buf), Some(&mut read), None) } {
        Ok(()) => Ok(read as usize),
        Err(e)
            if e.code() == ERROR_BROKEN_PIPE.to_hresult()
                || e.code() == ERROR_PIPE_NOT_CONNECTED.to_hresult() =>
        {
            Ok(0)
        }
        Err(e) => Err(win_error(e)),
    }
}

fn pipe_write(handle: HANDLE, buf: &[u8]) -> io::Result<usize> {
    if buf.is_empty() {
        return Ok(0);
    }
    let mut written = 0u32;
    unsafe { WriteFile(handle, Some(buf), Some(&mut written), None) }
        .map(|()| written as usize)
        .map_err(win_error)
}

/// Failed (overlapped) read or write; a peer that closed the pipe reads as end of stream.
fn io_failure(e: windows_core::Error, reading: bool) -> io::Result<usize> {
    if reading
        && (e.code() == ERROR_BROKEN_PIPE.to_hresult()
            || e.code() == ERROR_PIPE_NOT_CONNECTED.to_hresult())
    {
        return Ok(0);
    }
    Err(win_error(e))
}

/// `windows` error as an `io::Error` carrying the Win32 code, so `kind()` means something.
fn win_error(e: windows_core::Error) -> io::Error {
    let hr = e.code().0 as u32;
    if hr & 0xFFFF_0000 == 0x8007_0000 {
        io::Error::from_raw_os_error((hr & 0xFFFF) as i32)
    } else {
        io::Error::from_raw_os_error(hr as i32)
    }
}

fn pipe_busy_error() -> io::Error {
    io::Error::new(io::ErrorKind::TimedOut, "every pipe instance is busy")
}

/// Milliseconds left until `deadline`, in `0..u32::MAX` (never `INFINITE`).
fn remaining_ms(deadline: Instant) -> u32 {
    let left = deadline.saturating_duration_since(Instant::now()).as_millis();
    u32::try_from(left).unwrap_or(u32::MAX).min(u32::MAX - 1)
}

fn read_current_process_token() -> io::Result<TokenSummary> {
    let mut token = HANDLE::default();
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) }.is_ok() {
        let summary = token_summary(token);
        unsafe {
            let _ = CloseHandle(token);
        }
        if summary.is_ok() {
            return summary;
        }
    }
    // Restricted processes that may not open their own token can still query this one.
    token_summary(HANDLE(CURRENT_PROCESS_TOKEN as *mut c_void))
}

fn token_summary(token: HANDLE) -> io::Result<TokenSummary> {
    let user = token_buffer(token, TokenUser)?;
    // SAFETY: the buffer is 8-byte aligned and was filled by GetTokenInformation(TokenUser).
    let user_sid = sid_string(unsafe { (*user.as_ptr().cast::<TOKEN_USER>()).User.Sid })?;
    let session_id = token_value::<u32>(token, TokenSessionId)?;
    // Absent before Windows 8: no AppContainers there.
    let app_container = token_value::<u32>(token, TokenIsAppContainer).is_ok_and(|v| v != 0);
    let integrity_rid = token_integrity(token).unwrap_or(0);
    let elevated_split_token = token_value::<i32>(token, TokenElevationType)
        .is_ok_and(|v| v == TokenElevationTypeFull.0);
    Ok(TokenSummary {
        user_sid,
        session_id,
        app_container,
        integrity_rid,
        elevated_split_token,
    })
}

fn token_integrity(token: HANDLE) -> io::Result<u32> {
    let label = token_buffer(token, TokenIntegrityLevel)?;
    // SAFETY: as in `token_summary`; the label SID points into the same buffer.
    unsafe {
        let sid = (*label.as_ptr().cast::<TOKEN_MANDATORY_LABEL>()).Label.Sid;
        let count = *GetSidSubAuthorityCount(sid);
        if count == 0 {
            return Err(io::Error::other("integrity label without a RID"));
        }
        Ok(*GetSidSubAuthority(sid, u32::from(count) - 1))
    }
}

fn token_value<T: Copy + Default>(token: HANDLE, class: TOKEN_INFORMATION_CLASS) -> io::Result<T> {
    let mut value = T::default();
    let mut len = 0u32;
    unsafe {
        GetTokenInformation(
            token,
            class,
            Some((&mut value as *mut T).cast()),
            std::mem::size_of::<T>() as u32,
            &mut len,
        )
    }
    .map_err(win_error)?;
    Ok(value)
}

/// Variable-size token information in an 8-byte aligned buffer.
fn token_buffer(token: HANDLE, class: TOKEN_INFORMATION_CLASS) -> io::Result<Vec<u64>> {
    let mut len = 0u32;
    // Sizing call: fails with ERROR_INSUFFICIENT_BUFFER and reports the size.
    let _ = unsafe { GetTokenInformation(token, class, None, 0, &mut len) };
    if len == 0 {
        return Err(io::Error::last_os_error());
    }
    let mut buf = vec![0u64; (len as usize).div_ceil(8)];
    unsafe { GetTokenInformation(token, class, Some(buf.as_mut_ptr().cast()), len, &mut len) }
        .map_err(win_error)?;
    Ok(buf)
}

fn sid_string(sid: PSID) -> io::Result<String> {
    let mut raw = PWSTR::null();
    unsafe { ConvertSidToStringSidW(sid, &mut raw) }.map_err(win_error)?;
    let text = unsafe { raw.to_string() };
    unsafe {
        let _ = LocalFree(Some(HLOCAL(raw.0.cast())));
    }
    text.map_err(|_| io::Error::other("SID string is not valid UTF-16"))
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;
    use std::thread;

    use super::*;

    fn test_pipe_name(tag: &str) -> String {
        format!(r"\\.\pipe\PynTSF_pipe_test_{tag}_{}", std::process::id())
    }

    #[test]
    fn processes_start_without_the_callers_handles() {
        let system32 = std::env::var_os("SystemRoot")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| std::path::PathBuf::from(r"C:\Windows"))
            .join("System32");
        start_process(
            &system32.join("whoami.exe"),
            CREATE_NO_WINDOW | DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP,
        )
        .expect("start whoami.exe");
        let missing = start_process(&system32.join("pyn-no-such-program.exe"), CREATE_NO_WINDOW)
            .expect_err("a missing program cannot start");
        assert_eq!(missing.kind(), io::ErrorKind::NotFound);
    }

    #[test]
    fn user_pipe_name_is_per_user_and_session() {
        let me = current_process_token().unwrap();
        assert!(me.user_sid.starts_with("S-1-"), "{}", me.user_sid);
        assert!(!me.app_container);
        let name = user_pipe_name();
        assert_eq!(name, user_pipe_name());
        assert_eq!(name, pipe_name_for(&me.user_sid, me.session_id));
        // Fixed scheme: DLLs and services of different builds must agree.
        assert_eq!(
            pipe_name_for("S-1-5-18", 0),
            r"\\.\pipe\PynTSF_v2_s0_9903b212016a7e3c"
        );
        let sid = "S-1-5-21-1111111111-2222222222-3333333333-1001";
        assert_ne!(pipe_name_for(sid, 1), pipe_name_for(sid, 2));
        assert_ne!(
            pipe_name_for(sid, 1),
            pipe_name_for("S-1-5-21-1111111111-2222222222-3333333333-1002", 1)
        );
    }

    #[test]
    fn request_times_out_when_the_server_never_answers() {
        let name = test_pipe_name("timeout");
        let server = NamedPipeServerInstance::create(&name).unwrap();
        let (done_tx, done_rx) = mpsc::channel::<()>();
        let srv = thread::spawn(move || {
            server.accept().unwrap();
            let mut srv = server;
            let req: IpcRequest = read_frame(&mut srv).unwrap();
            assert_eq!(req, IpcRequest::Ping);
            // Never answer; keep the connection open until the client has given up.
            let _ = done_rx.recv_timeout(Duration::from_secs(10));
        });

        let mut client = NamedPipeClient::connect(&name, 1000).unwrap();
        client.set_io_timeout(Some(Duration::from_millis(200)));
        let started = Instant::now();
        let err = client.request(&IpcRequest::Ping).unwrap_err();
        let elapsed = started.elapsed();
        assert_eq!(err.kind(), io::ErrorKind::TimedOut, "{err}");
        assert!(elapsed >= Duration::from_millis(150), "{elapsed:?}");
        assert!(elapsed < Duration::from_millis(1000), "{elapsed:?}");

        // The connection is abandoned: later requests fail at once instead of reading the
        // late answer of the old one.
        let started = Instant::now();
        let err = client.request(&IpcRequest::Ping).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::BrokenPipe, "{err}");
        assert!(started.elapsed() < Duration::from_millis(100));
        done_tx.send(()).unwrap();
        srv.join().unwrap();
    }

    #[test]
    fn slow_answers_arrive_without_a_timeout_or_within_it() {
        let name = test_pipe_name("slow");
        let server = NamedPipeServerInstance::create(&name).unwrap();
        let srv = thread::spawn(move || {
            server.accept().unwrap();
            let mut srv = server;
            for _ in 0..2 {
                let _: IpcRequest = read_frame(&mut srv).unwrap();
                thread::sleep(Duration::from_millis(300));
                write_frame(&mut srv, &IpcResponse::Ack { ok: true }).unwrap();
            }
        });
        let mut client = NamedPipeClient::connect(&name, 1000).unwrap();
        let ack = IpcResponse::Ack { ok: true };
        assert_eq!(client.request(&IpcRequest::Stats).unwrap(), ack);
        client.set_io_timeout(Some(Duration::from_secs(5)));
        assert_eq!(client.request(&IpcRequest::Stats).unwrap(), ack);
        srv.join().unwrap();
    }

    #[test]
    fn connect_waits_at_most_its_timeout_while_every_instance_is_busy() {
        let name = test_pipe_name("busy");
        let _server = NamedPipeServerInstance::create(&name).unwrap();
        let _occupant = NamedPipeClient::connect(&name, 1000).unwrap();

        let started = Instant::now();
        let err = NamedPipeClient::connect(&name, 300)
            .err()
            .expect("the only instance is taken");
        let elapsed = started.elapsed();
        assert_eq!(err.kind(), io::ErrorKind::TimedOut, "{err}");
        assert!(elapsed >= Duration::from_millis(250), "{elapsed:?}");
        assert!(elapsed < Duration::from_millis(1500), "{elapsed:?}");

        let started = Instant::now();
        assert!(NamedPipeClient::connect(&name, 0).is_err());
        assert!(started.elapsed() < Duration::from_millis(100));

        let err = NamedPipeClient::connect(&test_pipe_name("missing"), 300)
            .err()
            .expect("no such pipe");
        assert_eq!(err.kind(), io::ErrorKind::NotFound, "{err}");
    }

    #[test]
    fn server_sees_the_client_session_and_token() {
        let name = test_pipe_name("ident");
        let server = NamedPipeServerInstance::create(&name).unwrap();
        let srv = thread::spawn(move || {
            server.accept().unwrap();
            let mut srv = server;
            let _: IpcRequest = read_frame(&mut srv).unwrap();
            let session = srv.client_session_id().unwrap();
            let token = srv.client_token().unwrap();
            write_frame(&mut srv, &IpcResponse::Ack { ok: true }).unwrap();
            (session, token)
        });
        let mut client = NamedPipeClient::connect(&name, 1000).unwrap();
        client.request(&IpcRequest::Ping).unwrap();
        let (session, token) = srv.join().unwrap();
        let me = current_process_token().unwrap();
        assert_eq!(session, me.session_id);
        assert_eq!(token, me);
    }

    #[test]
    fn first_instance_flag_refuses_a_name_already_taken() {
        let name = test_pipe_name("first");
        let _owner =
            NamedPipeServerInstance::create_with(&name, PipeAudience::CurrentUser, true).unwrap();
        let err = NamedPipeServerInstance::create_with(&name, PipeAudience::CurrentUser, true)
            .err()
            .expect("the name is taken");
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied, "{err}");
        assert!(
            NamedPipeServerInstance::create_with(&name, PipeAudience::CurrentUser, false).is_ok()
        );
        let legacy = test_pipe_name("legacy");
        assert!(
            NamedPipeServerInstance::create_with(&legacy, PipeAudience::SharedLegacy, false)
                .is_ok()
        );
    }

    #[test]
    fn spawn_refusal_rules() {
        let normal = TokenSummary {
            user_sid: "S-1-5-21-1-2-3-1001".into(),
            session_id: 1,
            app_container: false,
            integrity_rid: INTEGRITY_MEDIUM,
            elevated_split_token: false,
        };
        assert_eq!(spawn_refusal(Some(&normal)), None);
        assert_eq!(spawn_refusal(None), None);
        let elevated = TokenSummary {
            elevated_split_token: true,
            integrity_rid: INTEGRITY_HIGH,
            ..normal.clone()
        };
        assert!(spawn_refusal(Some(&elevated)).is_some());
        // UAC off: full admin tokens are not split and stay allowed.
        let uac_off = TokenSummary {
            integrity_rid: INTEGRITY_HIGH,
            ..normal.clone()
        };
        assert_eq!(spawn_refusal(Some(&uac_off)), None);
        let app = TokenSummary {
            app_container: true,
            integrity_rid: INTEGRITY_LOW,
            ..normal.clone()
        };
        assert!(spawn_refusal(Some(&app)).is_some());
        let low = TokenSummary {
            integrity_rid: INTEGRITY_LOW,
            ..normal.clone()
        };
        assert!(spawn_refusal(Some(&low)).is_some());
        let system = TokenSummary {
            user_sid: "S-1-5-18".into(),
            integrity_rid: 0x4000,
            ..normal
        };
        assert!(spawn_refusal(Some(&system)).is_some());
    }
}
