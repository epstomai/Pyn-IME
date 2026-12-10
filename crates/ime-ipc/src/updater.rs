//! GitHub Release update checking, SHA-256 verification, and Windows installer handoff.

use std::fs::File;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
#[cfg(windows)]
use std::io::Write;
#[cfg(windows)]
use std::os::windows::process::CommandExt;
#[cfg(windows)]
use std::process::Command;
#[cfg(windows)]
use windows::Win32::Networking::WinHttp::{
    WinHttpCloseHandle, WinHttpConnect, WinHttpCrackUrl, WinHttpOpen, WinHttpOpenRequest,
    WinHttpQueryDataAvailable, WinHttpQueryHeaders, WinHttpReadData, WinHttpReceiveResponse,
    WinHttpSendRequest, WinHttpSetOption, WinHttpSetTimeouts, URL_COMPONENTS,
    WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY, WINHTTP_ACCESS_TYPE_DEFAULT_PROXY, WINHTTP_FLAG_SECURE,
    WINHTTP_INTERNET_SCHEME_HTTPS, WINHTTP_OPTION_REDIRECT_POLICY,
    WINHTTP_OPTION_REDIRECT_POLICY_ALWAYS, WINHTTP_QUERY_CONTENT_LENGTH,
    WINHTTP_QUERY_FLAG_NUMBER, WINHTTP_QUERY_STATUS_CODE,
};
#[cfg(windows)]
use windows::Win32::Storage::FileSystem::{
    MoveFileExW, MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH,
};
#[cfg(windows)]
use windows_core::{HSTRING, PCWSTR};

#[cfg(windows)]
use crate::pipe::to_wide_null;

pub const GITHUB_OWNER: &str = "epstomai";
pub const GITHUB_REPO: &str = "Pyn-IME";
/// Version baked into this build. Release packaging sets `PYN_RELEASE_VERSION`: the `vX.Y.Z` tag of
/// a formal release, or `X.Y.Z+dev.N` for CI builds of main (build metadata, so they compare equal
/// to `X.Y.Z`). Update checks thus compare against the version users actually installed.
pub const CURRENT_VERSION: &str = match option_env!("PYN_RELEASE_VERSION") {
    Some(v) if !v.is_empty() => v,
    _ => env!("CARGO_PKG_VERSION"),
};
pub const RELEASES_API_URL: &str =
    "https://api.github.com/repos/epstomai/Pyn-IME/releases/latest";
pub const RELEASES_PAGE_URL: &str =
    "https://github.com/epstomai/Pyn-IME/releases/latest";
pub const AUTO_CHECK_INTERVAL_SECS: u64 = 6 * 3600;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReleaseInfo {
    pub tag_name: String,
    pub version: String,
    pub name: String,
    pub body: String,
    pub html_url: String,
    pub windows_zip_url: Option<String>,
    pub windows_zip_name: Option<String>,
    pub windows_zip_size: u64,
    pub sha256sums_url: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct UpdateState {
    pub last_check_unix: u64,
    pub latest: Option<ReleaseInfo>,
    pub dismissed_version: String,
    pub last_notified_version: String,
    pub last_error: Option<String>,
}

pub fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

pub fn normalize_version(raw: &str) -> String {
    let trimmed = raw.trim();
    trimmed
        .strip_prefix('v')
        .or_else(|| trimmed.strip_prefix('V'))
        .unwrap_or(trimmed)
        .to_owned()
}

/// Parses `v1.2.3`, `1.2`, or `v1.2.3-rc1` into `(major, minor, patch, is_prerelease)`.
pub fn parse_semver(raw: &str) -> Option<(u64, u64, u64, bool)> {
    let norm = normalize_version(raw);
    if norm.is_empty() {
        return None;
    }
    let no_build = norm.split('+').next().unwrap_or(&norm);
    let (core, is_pre) = match no_build.split_once('-') {
        Some((c, pre)) => (c, !pre.is_empty()),
        None => (no_build, false),
    };
    let mut parts = core.split('.');
    let major = parts.next()?.parse::<u64>().ok()?;
    let minor = match parts.next() {
        Some(s) => s.parse::<u64>().ok()?,
        None => 0,
    };
    let patch = match parts.next() {
        Some(s) => s.parse::<u64>().ok()?,
        None => 0,
    };
    if parts.next().is_some() {
        return None;
    }
    Some((major, minor, patch, is_pre))
}

pub fn is_newer_version(latest: &str, current: &str) -> bool {
    let Some((lma, lmi, lpa, lpre)) = parse_semver(latest) else {
        return false;
    };
    let Some((cma, cmi, cpa, cpre)) = parse_semver(current) else {
        return false;
    };
    match (lma, lmi, lpa).cmp(&(cma, cmi, cpa)) {
        std::cmp::Ordering::Greater => true,
        std::cmp::Ordering::Less => false,
        std::cmp::Ordering::Equal => cpre && !lpre,
    }
}

pub fn parse_github_release_json(raw: &str) -> Result<ReleaseInfo, String> {
    let val: serde_json::Value =
        serde_json::from_str(raw).map_err(|e| format!("解析发布信息失败：{e}"))?;
    if val.get("draft").and_then(|v| v.as_bool()).unwrap_or(false) {
        return Err("最新 Release 仍为草稿".to_owned());
    }
    if val
        .get("prerelease")
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
    {
        return Err("最新 Release 为预发布版本".to_owned());
    }
    let tag_name = val
        .get("tag_name")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "GitHub Release 缺少 tag_name".to_owned())?
        .to_owned();
    let version = normalize_version(&tag_name);
    if parse_semver(&version).is_none() {
        return Err(format!("无法识别的版本号：{tag_name}"));
    }
    let name = val
        .get("name")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| format!("Pyn {version}"));
    let body = val
        .get("body")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_owned();
    let html_url = val
        .get("html_url")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(RELEASES_PAGE_URL)
        .to_owned();

    let mut windows_zip_url = None;
    let mut windows_zip_name = None;
    let mut windows_zip_size = 0u64;
    let mut sha256sums_url = None;

    if let Some(assets) = val.get("assets").and_then(|v| v.as_array()) {
        for asset in assets {
            let Some(aname) = asset.get("name").and_then(|v| v.as_str()) else {
                continue;
            };
            let Some(url) = asset.get("browser_download_url").and_then(|v| v.as_str()) else {
                continue;
            };
            let lower = aname.to_ascii_lowercase();
            if lower.ends_with("-windows.zip") && windows_zip_url.is_none() {
                windows_zip_name = Some(aname.to_owned());
                windows_zip_url = Some(url.to_owned());
                windows_zip_size = asset.get("size").and_then(|v| v.as_u64()).unwrap_or(0);
            } else if lower == "sha256sums.txt" && sha256sums_url.is_none() {
                sha256sums_url = Some(url.to_owned());
            }
        }
    }

    Ok(ReleaseInfo {
        tag_name,
        version,
        name,
        body,
        html_url,
        windows_zip_url,
        windows_zip_name,
        windows_zip_size,
        sha256sums_url,
    })
}

pub fn parse_sha256sum_for_file(sums_text: &str, filename: &str) -> Option<String> {
    let target = filename.trim();
    for line in sums_text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let mut parts = trimmed.split_whitespace();
        let Some(hash) = parts.next() else {
            continue;
        };
        let Some(file_part) = parts.next() else {
            continue;
        };
        let clean_name = file_part.trim_start_matches('*');
        let base_name = clean_name
            .rsplit(['/', '\\'])
            .next()
            .unwrap_or(clean_name);
        if hash.len() == 64
            && hash.bytes().all(|b| b.is_ascii_hexdigit())
            && (clean_name.eq_ignore_ascii_case(target)
                || base_name.eq_ignore_ascii_case(target))
        {
            return Some(hash.to_ascii_lowercase());
        }
    }
    None
}

/// Pure-Rust streaming SHA-256 implementation (FIPS 180-4) with zero external crate dependencies.
pub fn sha256_file(path: &Path) -> io::Result<String> {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
        0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
        0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
        0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
        0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
        0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
        0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
    ];

    fn compress(state: &mut [u32; 8], block: &[u8; 64]) {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                block[i * 4],
                block[i * 4 + 1],
                block[i * 4 + 2],
                block[i * 4 + 3],
            ]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = *state;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let t1 = h
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        state[0] = state[0].wrapping_add(a);
        state[1] = state[1].wrapping_add(b);
        state[2] = state[2].wrapping_add(c);
        state[3] = state[3].wrapping_add(d);
        state[4] = state[4].wrapping_add(e);
        state[5] = state[5].wrapping_add(f);
        state[6] = state[6].wrapping_add(g);
        state[7] = state[7].wrapping_add(h);
    }

    let mut state: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a,
        0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19,
    ];
    let mut block = [0u8; 64];
    let mut block_len = 0usize;
    let mut total_bits = 0u64;

    let mut file = File::open(path)?;
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        total_bits = total_bits.wrapping_add((n as u64) * 8);
        let mut offset = 0usize;
        while offset < n {
            let take = (64 - block_len).min(n - offset);
            block[block_len..block_len + take].copy_from_slice(&buf[offset..offset + take]);
            block_len += take;
            offset += take;
            if block_len == 64 {
                compress(&mut state, &block);
                block_len = 0;
            }
        }
    }

    block[block_len] = 0x80;
    block_len += 1;
    if block_len > 56 {
        block[block_len..64].fill(0);
        compress(&mut state, &block);
        block_len = 0;
    }
    block[block_len..56].fill(0);
    block[56..64].copy_from_slice(&total_bits.to_be_bytes());
    compress(&mut state, &block);

    let mut hex = String::with_capacity(64);
    for word in state {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{word:08x}");
    }
    Ok(hex)
}

fn pyn_data_dir() -> PathBuf {
    if let Ok(local_app_data) = std::env::var("LOCALAPPDATA") {
        if !local_app_data.is_empty() {
            return PathBuf::from(local_app_data).join("Pyn");
        }
    }
    PathBuf::from(".")
}

pub fn default_update_state_path() -> PathBuf {
    pyn_data_dir().join("update_state.json")
}

pub fn default_updates_dir() -> PathBuf {
    pyn_data_dir().join("updates")
}

/// Transcript of the last `run_update.ps1` run, kept in the update cache for troubleshooting.
pub const UPDATE_LOG_NAME: &str = "update.log";

/// Deletes everything in the update cache except the entries named in `keep` (case-insensitive).
/// Each update downloads a ~100 MB installer zip and extracts it; without pruning, failed or
/// interrupted updates would leave those behind forever.
pub fn prune_update_cache(updates_dir: &Path, keep: &[&str]) {
    let Ok(entries) = std::fs::read_dir(updates_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if keep.iter().any(|k| name.eq_ignore_ascii_case(k)) {
            continue;
        }
        let path = entry.path();
        let _ = if entry.file_type().is_ok_and(|t| t.is_dir()) {
            std::fs::remove_dir_all(&path)
        } else {
            std::fs::remove_file(&path)
        };
    }
}

pub fn resolve_install_dir(current_exe: Option<&Path>) -> PathBuf {
    if let Some(exe) = current_exe {
        if let Some(parent) = exe.parent() {
            let lower = parent.to_string_lossy().to_ascii_lowercase();
            let in_cargo_target =
                lower.contains("\\target\\") || lower.contains("/target/");
            if !in_cargo_target && parent.join("ime_tsf.dll").is_file() {
                return parent.to_path_buf();
            }
        }
    }
    if let Ok(pf) = std::env::var("ProgramFiles") {
        if !pf.is_empty() {
            return PathBuf::from(pf).join("Pyn");
        }
    }
    PathBuf::from(r"C:\Program Files\Pyn")
}

impl UpdateState {
    pub fn load_from(path: &Path) -> Self {
        match std::fs::read_to_string(path) {
            Ok(raw) => serde_json::from_str::<Self>(&raw).unwrap_or_default(),
            Err(_) => Self::default(),
        }
    }

    pub fn save_atomic(&self, path: &Path) -> io::Result<()> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        let json = serde_json::to_string_pretty(self)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("json encode: {e}")))?;
        let tmp_path = path.with_extension("json.tmp");
        std::fs::write(&tmp_path, json)?;
        #[cfg(windows)]
        {
            let wide_src = to_wide_null(&tmp_path.to_string_lossy());
            let wide_dst = to_wide_null(&path.to_string_lossy());
            unsafe {
                MoveFileExW(
                    PCWSTR(wide_src.as_ptr()),
                    PCWSTR(wide_dst.as_ptr()),
                    MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
                )
            }
            .map_err(|e| io::Error::from_raw_os_error(e.code().0))
        }
        #[cfg(not(windows))]
        {
            std::fs::rename(&tmp_path, path)
        }
    }

    pub fn available_update(&self) -> Option<&ReleaseInfo> {
        let rel = self.latest.as_ref()?;
        if is_newer_version(&rel.version, CURRENT_VERSION) {
            Some(rel)
        } else {
            None
        }
    }

    pub fn should_auto_check(&self, now_unix: u64) -> bool {
        self.last_check_unix == 0
            || now_unix.saturating_sub(self.last_check_unix) >= AUTO_CHECK_INTERVAL_SECS
    }
}

#[cfg(windows)]
struct WinHttpHandle(*mut core::ffi::c_void);

#[cfg(windows)]
impl Drop for WinHttpHandle {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                let _ = WinHttpCloseHandle(self.0);
            }
        }
    }
}

#[cfg(windows)]
struct CrackedHttpsUrl {
    host: String,
    port: u16,
    path_and_query: String,
}

#[cfg(windows)]
fn crack_https_url(url: &str) -> Result<CrackedHttpsUrl, String> {
    let url_w: Vec<u16> = url.encode_utf16().collect();
    let mut host_buf = vec![0u16; 256];
    let mut path_buf = vec![0u16; 2048];
    let mut extra_buf = vec![0u16; 2048];
    let mut comps = URL_COMPONENTS {
        dwStructSize: std::mem::size_of::<URL_COMPONENTS>() as u32,
        lpszHostName: windows_core::PWSTR(host_buf.as_mut_ptr()),
        dwHostNameLength: host_buf.len() as u32,
        lpszUrlPath: windows_core::PWSTR(path_buf.as_mut_ptr()),
        dwUrlPathLength: path_buf.len() as u32,
        lpszExtraInfo: windows_core::PWSTR(extra_buf.as_mut_ptr()),
        dwExtraInfoLength: extra_buf.len() as u32,
        ..Default::default()
    };
    unsafe {
        WinHttpCrackUrl(&url_w, 0, &mut comps)
            .map_err(|e| format!("解析更新地址失败：{e}"))?;
    }
    if comps.nScheme != WINHTTP_INTERNET_SCHEME_HTTPS {
        return Err("仅支持 HTTPS 更新地址".to_owned());
    }
    let host = String::from_utf16_lossy(&host_buf[..comps.dwHostNameLength as usize]);
    let path = String::from_utf16_lossy(&path_buf[..comps.dwUrlPathLength as usize]);
    let extra = String::from_utf16_lossy(&extra_buf[..comps.dwExtraInfoLength as usize]);
    let mut path_and_query = if path.is_empty() { "/".to_owned() } else { path };
    path_and_query.push_str(&extra);
    if host.is_empty() {
        return Err("更新地址缺少主机名".to_owned());
    }
    Ok(CrackedHttpsUrl {
        host,
        port: comps.nPort,
        path_and_query,
    })
}

#[cfg(windows)]
fn winhttp_get_open(
    url: &str,
    headers: Option<&str>,
    receive_timeout_ms: i32,
) -> Result<(WinHttpHandle, WinHttpHandle, WinHttpHandle, u32, u64), String> {
    let parsed = crack_https_url(url)?;
    let ua = HSTRING::from(format!("Pyn-IME/{CURRENT_VERSION}"));
    let session_ptr = unsafe {
        WinHttpOpen(
            &ua,
            WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
            PCWSTR::null(),
            PCWSTR::null(),
            0,
        )
    };
    let session_ptr = if session_ptr.is_null() {
        unsafe {
            WinHttpOpen(
                &ua,
                WINHTTP_ACCESS_TYPE_DEFAULT_PROXY,
                PCWSTR::null(),
                PCWSTR::null(),
                0,
            )
        }
    } else {
        session_ptr
    };
    if session_ptr.is_null() {
        return Err(format!("初始化 WinHTTP 失败：{}", io::Error::last_os_error()));
    }
    let session = WinHttpHandle(session_ptr);
    unsafe {
        let _ = WinHttpSetTimeouts(session.0, 10_000, 10_000, 15_000, receive_timeout_ms);
    }

    let host_h = HSTRING::from(&parsed.host);
    let conn_ptr = unsafe { WinHttpConnect(session.0, &host_h, parsed.port, 0) };
    if conn_ptr.is_null() {
        return Err(format!("连接服务器失败：{}", io::Error::last_os_error()));
    }
    let conn = WinHttpHandle(conn_ptr);

    let verb = HSTRING::from("GET");
    let obj = HSTRING::from(&parsed.path_and_query);
    let req_ptr = unsafe {
        WinHttpOpenRequest(
            conn.0,
            &verb,
            &obj,
            PCWSTR::null(),
            PCWSTR::null(),
            std::ptr::null(),
            WINHTTP_FLAG_SECURE,
        )
    };
    if req_ptr.is_null() {
        return Err(format!("创建请求失败：{}", io::Error::last_os_error()));
    }
    let req = WinHttpHandle(req_ptr);

    let redirect_policy: u32 = WINHTTP_OPTION_REDIRECT_POLICY_ALWAYS;
    unsafe {
        let _ = WinHttpSetOption(
            Some(req.0),
            WINHTTP_OPTION_REDIRECT_POLICY,
            Some(std::slice::from_raw_parts(
                (&redirect_policy as *const u32).cast::<u8>(),
                std::mem::size_of::<u32>(),
            )),
        );
    }

    let headers_w: Option<Vec<u16>> = headers.map(|h| h.encode_utf16().collect());
    unsafe {
        WinHttpSendRequest(
            req.0,
            headers_w.as_deref(),
            None,
            0,
            0,
            0,
        )
        .map_err(|e| format!("网络请求失败：{e}"))?;
        WinHttpReceiveResponse(req.0, std::ptr::null_mut())
            .map_err(|e| format!("接收响应失败：{e}"))?;
    }

    let mut status_code: u32 = 0;
    let mut status_len: u32 = std::mem::size_of::<u32>() as u32;
    unsafe {
        WinHttpQueryHeaders(
            req.0,
            WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
            PCWSTR::null(),
            Some((&mut status_code as *mut u32).cast()),
            &mut status_len,
            std::ptr::null_mut(),
        )
        .map_err(|e| format!("读取 HTTP 状态码失败：{e}"))?;
    }

    let mut cl_buf = [0u16; 32];
    let mut cl_bytes = (cl_buf.len() * 2) as u32;
    let content_length = unsafe {
        if WinHttpQueryHeaders(
            req.0,
            WINHTTP_QUERY_CONTENT_LENGTH,
            PCWSTR::null(),
            Some(cl_buf.as_mut_ptr().cast()),
            &mut cl_bytes,
            std::ptr::null_mut(),
        )
        .is_ok()
        {
            let chars = (cl_bytes as usize) / 2;
            let s = String::from_utf16_lossy(&cl_buf[..chars.min(cl_buf.len())]);
            s.trim().trim_end_matches('\0').parse::<u64>().unwrap_or(0)
        } else {
            0
        }
    };

    Ok((session, conn, req, status_code, content_length))
}

#[cfg(windows)]
fn format_http_error(status: u32) -> String {
    match status {
        403 | 429 => format!("GitHub 接口访问受限（HTTP {status}），请稍后再试"),
        404 => "未找到 GitHub Release（HTTP 404）".to_owned(),
        _ => format!("GitHub 请求返回 HTTP {status}"),
    }
}

#[cfg(windows)]
pub fn fetch_text_https(url: &str, headers: Option<&str>, max_bytes: usize) -> Result<String, String> {
    let (_s, _c, req, status, _) = winhttp_get_open(url, headers, 20_000)?;
    if status != 200 {
        return Err(format_http_error(status));
    }
    let mut out = Vec::with_capacity(8192);
    let mut chunk = vec![0u8; 16 * 1024];
    loop {
        let mut avail: u32 = 0;
        unsafe {
            WinHttpQueryDataAvailable(req.0, &mut avail)
                .map_err(|e| format!("读取网络数据失败：{e}"))?;
        }
        if avail == 0 {
            break;
        }
        let to_read = (avail as usize).min(chunk.len());
        let mut read: u32 = 0;
        unsafe {
            WinHttpReadData(req.0, chunk.as_mut_ptr().cast(), to_read as u32, &mut read)
                .map_err(|e| format!("读取响应流失败：{e}"))?;
        }
        if read == 0 {
            break;
        }
        if out.len() + (read as usize) > max_bytes {
            return Err("响应内容过大".to_owned());
        }
        out.extend_from_slice(&chunk[..read as usize]);
    }
    String::from_utf8(out).map_err(|e| format!("响应不是有效 UTF-8：{e}"))
}

#[cfg(windows)]
pub fn fetch_latest_release() -> Result<ReleaseInfo, String> {
    let headers = "Accept: application/vnd.github+json\r\nX-GitHub-Api-Version: 2022-11-28\r\n";
    let text = fetch_text_https(RELEASES_API_URL, Some(headers), 2 * 1024 * 1024)?;
    parse_github_release_json(&text)
}

#[cfg(windows)]
pub fn check_for_update_and_save(state_path: &Path) -> Result<(UpdateState, bool), String> {
    let mut state = UpdateState::load_from(state_path);
    state.last_check_unix = unix_now();
    match fetch_latest_release() {
        Ok(rel) => {
            let is_newer = is_newer_version(&rel.version, CURRENT_VERSION);
            state.latest = Some(rel);
            state.last_error = None;
            let _ = state.save_atomic(state_path);
            Ok((state, is_newer))
        }
        Err(err) => {
            state.last_error = Some(err.clone());
            let _ = state.save_atomic(state_path);
            Err(err)
        }
    }
}

#[cfg(windows)]
pub fn download_file_https<F>(
    url: &str,
    dest: &Path,
    fallback_total: u64,
    mut on_progress: F,
) -> Result<(), String>
where
    F: FnMut(u64, u64),
{
    if let Some(parent) = dest.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("创建下载目录失败：{e}"))?;
        }
    }
    let (_s, _c, req, status, content_length) = winhttp_get_open(url, None, 120_000)?;
    if status != 200 {
        return Err(format_http_error(status));
    }
    let total = if content_length > 0 {
        content_length
    } else {
        fallback_total
    };

    let part_path = PathBuf::from(format!("{}.part", dest.display()));
    let mut file = File::create(&part_path)
        .map_err(|e| format!("创建临时安装包失败：{e}"))?;
    let mut downloaded = 0u64;
    let mut buf = vec![0u8; 64 * 1024];
    on_progress(0, total);

    let write_res: Result<(), String> = (|| {
        loop {
            let mut avail: u32 = 0;
            unsafe {
                WinHttpQueryDataAvailable(req.0, &mut avail)
                    .map_err(|e| format!("检查下载流失败：{e}"))?;
            }
            if avail == 0 {
                break;
            }
            let to_read = (avail as usize).min(buf.len());
            let mut read: u32 = 0;
            unsafe {
                WinHttpReadData(req.0, buf.as_mut_ptr().cast(), to_read as u32, &mut read)
                    .map_err(|e| format!("下载数据包失败：{e}"))?;
            }
            if read == 0 {
                break;
            }
            file.write_all(&buf[..read as usize])
                .map_err(|e| format!("写入安装包失败：{e}"))?;
            downloaded += read as u64;
            on_progress(downloaded, total.max(downloaded));
        }
        file.flush().map_err(|e| format!("刷新安装包文件失败：{e}"))?;
        Ok(())
    })();

    drop(file);
    if let Err(err) = write_res {
        let _ = std::fs::remove_file(&part_path);
        return Err(err);
    }

    let wide_src = to_wide_null(&part_path.to_string_lossy());
    let wide_dst = to_wide_null(&dest.to_string_lossy());
    unsafe {
        MoveFileExW(
            PCWSTR(wide_src.as_ptr()),
            PCWSTR(wide_dst.as_ptr()),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
    }
    .map_err(|e| format!("保存安装包失败：{e}"))?;
    Ok(())
}

#[cfg(windows)]
pub fn verify_downloaded_zip_sha256(
    release: &ReleaseInfo,
    zip_path: &Path,
) -> Result<(), String> {
    let Some(ref sums_url) = release.sha256sums_url else {
        return Ok(());
    };
    let Some(ref zip_name) = release.windows_zip_name else {
        return Ok(());
    };
    let sums_text = fetch_text_https(sums_url, None, 256 * 1024)?;
    let Some(expected) = parse_sha256sum_for_file(&sums_text, zip_name) else {
        return Err(format!("SHA256SUMS.txt 中未找到 {zip_name} 的校验值"));
    };
    let actual = sha256_file(zip_path)
        .map_err(|e| format!("计算安装包 SHA-256 失败：{e}"))?;
    if !actual.eq_ignore_ascii_case(&expected) {
        let _ = std::fs::remove_file(zip_path);
        return Err("安装包 SHA-256 校验失败，请重试".to_owned());
    }
    Ok(())
}

#[cfg(windows)]
pub fn download_and_prepare_update<F, V>(
    release: &ReleaseInfo,
    on_progress: F,
    mut on_verifying: V,
) -> Result<PathBuf, String>
where
    F: FnMut(u64, u64),
    V: FnMut(),
{
    let url = release
        .windows_zip_url
        .as_deref()
        .ok_or_else(|| "该发布版本未包含 Windows 安装包".to_owned())?;
    let name = release
        .windows_zip_name
        .as_deref()
        .ok_or_else(|| "该发布版本缺少 Windows 安装包文件名".to_owned())?;

    let updates_dir = default_updates_dir();
    std::fs::create_dir_all(&updates_dir)
        .map_err(|e| format!("创建更新缓存目录失败：{e}"))?;
    // Drop installers and extracted copies left behind by earlier (failed or interrupted) updates.
    prune_update_cache(&updates_dir, &[name, UPDATE_LOG_NAME]);
    let zip_path = updates_dir.join(name);

    download_file_https(url, &zip_path, release.windows_zip_size, on_progress)?;
    on_verifying();
    verify_downloaded_zip_sha256(release, &zip_path)?;
    Ok(zip_path)
}

#[cfg(windows)]
fn ps_single_quoted(path: &Path) -> String {
    path.to_string_lossy().replace('\'', "''")
}

/// `run_update.ps1`: waits for the caller to exit, extracts the release zip and runs its
/// `install.ps1`, then always deletes the zip and the extracted copy. With `-NoPause`, install.ps1
/// asks for admin rights itself, waits for the elevated run and returns its exit code; install
/// errors are shown in the installer's own window, so only extraction failures need a popup here.
#[cfg(windows)]
const UPDATE_SCRIPT_TEMPLATE: &str = r#"$ErrorActionPreference = 'Stop'
$waitPid = @@WAIT_PID@@
for ($i = 0; $i -lt 50; $i++) {
    if (-not (Get-Process -Id $waitPid -ErrorAction SilentlyContinue)) { break }
    Start-Sleep -Milliseconds 100
}
$zip = '@@ZIP@@'
$staging = '@@STAGING@@'
$targetDir = '@@TARGET@@'
try { Start-Transcript -LiteralPath '@@LOG@@' -Force | Out-Null } catch { }
$code = 1
try {
    if (Test-Path -LiteralPath $staging) { Remove-Item -LiteralPath $staging -Recurse -Force }
    Expand-Archive -LiteralPath $zip -DestinationPath $staging -Force
    $installer = Get-ChildItem -LiteralPath $staging -Filter 'install.ps1' -Recurse -File | Select-Object -First 1
    if (-not $installer) { throw '更新包中缺少 install.ps1' }
    $ps = Join-Path $env:SystemRoot 'System32\WindowsPowerShell\v1.0\powershell.exe'
    & $ps -NoProfile -ExecutionPolicy Bypass -File $installer.FullName -Dir $targetDir -NoPause
    $code = $LASTEXITCODE
    Write-Host "install.ps1 exit code: $code"
} catch {
    Write-Host "update failed: $($_.Exception.Message)"
    try {
        $msg = "自动更新没能完成：$($_.Exception.Message)`n`n可以到 @@PAGE@@ 下载安装包手动安装。"
        $null = (New-Object -ComObject WScript.Shell).Popup($msg, 0, 'Pyn 更新', 0x30)
    } catch { }
} finally {
    Remove-Item -LiteralPath $staging -Recurse -Force -ErrorAction SilentlyContinue
    Remove-Item -LiteralPath $zip -Force -ErrorAction SilentlyContinue
    try { Stop-Transcript | Out-Null } catch { }
}
exit $code
"#;

#[cfg(windows)]
fn render_update_script(
    zip_path: &Path,
    staging: &Path,
    install_dir: &Path,
    log_path: &Path,
    wait_pid: u32,
) -> String {
    UPDATE_SCRIPT_TEMPLATE
        .replace("@@WAIT_PID@@", &wait_pid.to_string())
        .replace("@@ZIP@@", &ps_single_quoted(zip_path))
        .replace("@@STAGING@@", &ps_single_quoted(staging))
        .replace("@@TARGET@@", &ps_single_quoted(install_dir))
        .replace("@@LOG@@", &ps_single_quoted(log_path))
        .replace("@@PAGE@@", RELEASES_PAGE_URL)
        .replace('\n', "\r\n")
}

#[cfg(windows)]
pub fn launch_update_installer(
    zip_path: &Path,
    version: &str,
    install_dir: &Path,
    wait_pid: u32,
) -> Result<(), String> {
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;

    let updates_dir = default_updates_dir();
    std::fs::create_dir_all(&updates_dir)
        .map_err(|e| format!("创建更新目录失败：{e}"))?;
    let safe_ver: String = version
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '.' || c == '-' || c == '_' { c } else { '_' })
        .collect();
    let staging = updates_dir.join(format!("staging-{safe_ver}"));
    let script_path = updates_dir.join("run_update.ps1");
    let log_path = updates_dir.join(UPDATE_LOG_NAME);
    let script = render_update_script(zip_path, &staging, install_dir, &log_path, wait_pid);

    let mut bytes = Vec::with_capacity(script.len() + 3);
    bytes.extend_from_slice(&[0xEF, 0xBB, 0xBF]);
    bytes.extend_from_slice(script.as_bytes());
    std::fs::write(&script_path, bytes)
        .map_err(|e| format!("写入更新脚本失败：{e}"))?;

    Command::new("powershell.exe")
        .args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-WindowStyle", "Hidden", "-File"])
        .arg(&script_path)
        .creation_flags(CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP)
        .spawn()
        .map_err(|e| format!("启动更新安装程序失败：{e}"))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn semver_comparison_cases() {
        assert_eq!(normalize_version(" v0.1.1 "), "0.1.1");
        assert_eq!(parse_semver("v0.1.1"), Some((0, 1, 1, false)));
        assert_eq!(parse_semver("1.2"), Some((1, 2, 0, false)));
        assert_eq!(parse_semver("0.2.0-rc1"), Some((0, 2, 0, true)));

        assert!(is_newer_version("0.1.1", "0.1.0"));
        assert!(is_newer_version("v0.2.0", "0.1.9"));
        assert!(is_newer_version("0.1.10", "0.1.2"));
        assert!(is_newer_version("0.1.1", "0.1.1-rc1"));
        assert!(!is_newer_version("0.1.0", "0.1.0"));
        assert!(!is_newer_version("0.0.9", "0.1.0"));
        assert!(!is_newer_version("0.1.0-rc1", "0.1.0"));

        // CI builds of main carry build metadata (`X.Y.Z+dev.N`) and compare equal to `X.Y.Z`.
        assert_eq!(parse_semver("0.2.0+dev.7"), Some((0, 2, 0, false)));
        assert!(!is_newer_version("0.2.0", "0.2.0+dev.7"));
        assert!(is_newer_version("0.2.1", "0.2.0+dev.7"));
    }

    #[test]
    fn parse_github_release_json_extracts_windows_zip_and_sha256() {
        let json = r###"{
            "tag_name": "v0.1.1",
            "name": "Pyn 0.1.1",
            "draft": false,
            "prerelease": false,
            "html_url": "https://github.com/epstomai/Pyn-IME/releases/tag/v0.1.1",
            "body": "## 更新内容\n- 修复单字上下文排序",
            "assets": [
                {
                    "name": "Pyn-0.1.1-android-arm64.apk",
                    "size": 60374177,
                    "browser_download_url": "https://github.com/epstomai/Pyn-IME/releases/download/v0.1.1/Pyn-0.1.1-android-arm64.apk"
                },
                {
                    "name": "Pyn-0.1.1-windows.zip",
                    "size": 96501669,
                    "browser_download_url": "https://github.com/epstomai/Pyn-IME/releases/download/v0.1.1/Pyn-0.1.1-windows.zip"
                },
                {
                    "name": "SHA256SUMS.txt",
                    "size": 182,
                    "browser_download_url": "https://github.com/epstomai/Pyn-IME/releases/download/v0.1.1/SHA256SUMS.txt"
                }
            ]
        }"###;
        let rel = parse_github_release_json(json).expect("parse release json");
        assert_eq!(rel.tag_name, "v0.1.1");
        assert_eq!(rel.version, "0.1.1");
        assert_eq!(rel.name, "Pyn 0.1.1");
        assert_eq!(rel.windows_zip_name.as_deref(), Some("Pyn-0.1.1-windows.zip"));
        assert_eq!(rel.windows_zip_size, 96_501_669);
        assert!(rel.windows_zip_url.as_deref().unwrap().ends_with("Pyn-0.1.1-windows.zip"));
        assert!(rel.sha256sums_url.as_deref().unwrap().ends_with("SHA256SUMS.txt"));

        let draft = r#"{"tag_name":"v0.2.0","draft":true,"prerelease":false}"#;
        assert!(parse_github_release_json(draft).is_err());
    }

    #[test]
    fn sha256_matches_nist_vectors_and_sums_parser() {
        let dir = std::env::temp_dir().join(format!("pyn_sha_test_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let p_empty = dir.join("empty.bin");
        std::fs::write(&p_empty, b"").unwrap();
        assert_eq!(
            sha256_file(&p_empty).unwrap(),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );

        let p_abc = dir.join("abc.bin");
        std::fs::write(&p_abc, b"abc").unwrap();
        assert_eq!(
            sha256_file(&p_abc).unwrap(),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        let _ = std::fs::remove_dir_all(&dir);

        let sums = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad  Pyn-0.1.1-windows.zip\n";
        assert_eq!(
            parse_sha256sum_for_file(sums, "Pyn-0.1.1-windows.zip").as_deref(),
            Some("ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad")
        );
        assert_eq!(parse_sha256sum_for_file(sums, "other.zip"), None);
    }

    #[test]
    fn update_state_roundtrip_and_auto_check_interval() {
        let dir = std::env::temp_dir().join(format!("pyn_upd_state_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("update_state.json");
        let st = UpdateState {
            last_check_unix: 1_700_000_000,
            latest: Some(ReleaseInfo {
                tag_name: "v9.9.9".into(),
                version: "9.9.9".into(),
                name: "Pyn 9.9.9".into(),
                body: "Notes".into(),
                html_url: RELEASES_PAGE_URL.into(),
                windows_zip_url: Some("https://example.com/Pyn-9.9.9-windows.zip".into()),
                windows_zip_name: Some("Pyn-9.9.9-windows.zip".into()),
                windows_zip_size: 1024,
                sha256sums_url: None,
            }),
            dismissed_version: String::new(),
            last_notified_version: String::new(),
            last_error: None,
        };
        st.save_atomic(&path).unwrap();
        let loaded = UpdateState::load_from(&path);
        assert_eq!(loaded, st);
        assert!(loaded.available_update().is_some());
        assert!(!loaded.should_auto_check(1_700_000_000 + 3600));
        assert!(loaded.should_auto_check(1_700_000_000 + AUTO_CHECK_INTERVAL_SECS));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn resolve_install_dir_skips_cargo_target_dir() {
        let target_exe = Path::new(r"H:\Codex Projs\Input_Engine\target\release\ime-settings.exe");
        let resolved = resolve_install_dir(Some(target_exe));
        assert!(!resolved.to_string_lossy().to_ascii_lowercase().contains(r"\target\"));

        let dir = std::env::temp_dir().join(format!("pyn_inst_dir_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        std::fs::write(dir.join("ime_tsf.dll"), b"dll").unwrap();
        let installed_exe = dir.join("ime-settings.exe");
        assert_eq!(resolve_install_dir(Some(&installed_exe)), dir);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn prune_update_cache_keeps_only_listed_entries() {
        let dir = std::env::temp_dir().join(format!("pyn_upd_prune_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let nested = dir.join("staging-0.2.0").join("Pyn-0.2.0-windows");
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::write(nested.join("install.ps1"), b"x").unwrap();
        for name in [
            "Pyn-0.2.0-windows.zip",
            "Pyn-0.2.1-windows.zip.part",
            "Pyn-0.2.1-windows.zip",
            "run_update.ps1",
            UPDATE_LOG_NAME,
        ] {
            std::fs::write(dir.join(name), b"x").unwrap();
        }

        prune_update_cache(&dir, &["pyn-0.2.1-windows.zip", UPDATE_LOG_NAME]);
        let mut left: Vec<String> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        left.sort();
        assert_eq!(left, ["Pyn-0.2.1-windows.zip", UPDATE_LOG_NAME]);

        prune_update_cache(&dir.join("missing"), &[]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(windows)]
    #[test]
    fn update_script_is_fully_rendered_and_quoted() {
        let script = render_update_script(
            Path::new(r"C:\Users\O'Neil\updates\Pyn-0.2.1-windows.zip"),
            Path::new(r"C:\Users\O'Neil\updates\staging-0.2.1"),
            Path::new(r"C:\Program Files\Pyn"),
            Path::new(r"C:\Users\O'Neil\updates\update.log"),
            4242,
        );
        assert!(!script.contains("@@"), "unreplaced placeholder:\n{script}");
        assert!(script.contains("$waitPid = 4242\r\n"));
        assert!(script.contains(r"$zip = 'C:\Users\O''Neil\updates\Pyn-0.2.1-windows.zip'"));
        assert!(script.contains(r"$targetDir = 'C:\Program Files\Pyn'"));
        assert!(script.contains("-Dir $targetDir -NoPause"));
        assert!(script.contains(RELEASES_PAGE_URL));
        assert!(!script.replace("\r\n", "").contains('\n'));
    }

    #[test]
    #[ignore = "live network test against github.com"]
    fn live_github_release_check_smoke() {
        let rel = fetch_latest_release().expect("fetch latest release from GitHub");
        assert!(!rel.tag_name.is_empty());
        assert!(rel.windows_zip_url.is_some(), "missing windows zip asset: {rel:?}");
        if let Some(ref sums_url) = rel.sha256sums_url {
            let sums = fetch_text_https(sums_url, None, 256 * 1024)
                .expect("fetch SHA256SUMS.txt via WinHTTP redirect");
            let zip_name = rel.windows_zip_name.as_deref().unwrap();
            assert!(parse_sha256sum_for_file(&sums, zip_name).is_some());
        }
        println!("live release OK: {} ({})", rel.tag_name, rel.windows_zip_name.unwrap_or_default());
    }
}
