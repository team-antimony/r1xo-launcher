// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 team-antimony / r1xo contributors

//! Native cross-platform process enumeration, TCP listener discovery, graceful
//! local-backend lifecycle control (`control.py` health/shutdown + PID files),
//! Wine/Proton runtime detection, and process-tree termination.
//!
//! Avoids shelling out to `tasklist`, `netstat`, `taskkill`, or `lsof`, which
//! spawn noisy helper processes on Windows and fail or drop columns under Wine,
//! Proton, and minimal Linux distributions (Arch / SteamOS).

use std::collections::HashSet;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::net::{SocketAddr, TcpStream, UdpSocket};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

/// Default loopback TCP port of `local_auth.control`.
pub const BACKEND_CONTROL_PORT: u16 = 20812;
/// Default loopback TCP auth port of `local_auth.server`.
pub const BACKEND_AUTH_PORT: u16 = 8443;
/// Default loopback TCP lobby port of `local_auth.server`.
pub const BACKEND_LOBBY_PORT: u16 = 3075;
/// Default loopback UDP discovery port of `local_auth.server`.
pub const BACKEND_DISCOVERY_PORT: u16 = 3074;
/// Default loopback UDP STUN / TCP content port of `local_auth.server`.
pub const BACKEND_STUN_PORT: u16 = 8000;

/// Health snapshot returned by `local_auth.control` (`{"op":"health"}`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackendHealth {
    pub ready: bool,
    pub pid: Option<u32>,
    pub lobby_connected: bool,
    pub auth_port: Option<u16>,
    pub lobby_port: Option<u16>,
}

/// Process-wide tracker for launcher-owned backend/client/server state and
/// active log-tailer cancellation.
#[derive(Default)]
struct TrackedState {
    backend_pid: Option<u32>,
    backend_pgid: Option<u32>,
    backend_client_dir: Option<PathBuf>,
    tail_stop: Option<Arc<AtomicBool>>,
    client_pid: Option<u32>,
    server_pid: Option<u32>,
}

static TRACKER: OnceLock<Mutex<TrackedState>> = OnceLock::new();

fn tracker() -> &'static Mutex<TrackedState> {
    TRACKER.get_or_init(|| Mutex::new(TrackedState::default()))
}

/// Registers a newly spawned backend process and cancels any previous log tailer.
pub fn register_backend(pid: u32, pgid: Option<u32>, client_dir: &Path) -> Arc<AtomicBool> {
    let stop = Arc::new(AtomicBool::new(false));
    if let Ok(mut guard) = tracker().lock() {
        if let Some(prev) = guard.tail_stop.take() {
            prev.store(true, Ordering::SeqCst);
        }
        guard.backend_pid = Some(pid);
        guard.backend_pgid = pgid;
        guard.backend_client_dir = Some(client_dir.to_path_buf());
        guard.tail_stop = Some(stop.clone());
    }
    stop
}

/// Cancels any running backend log tailer and clears tracked backend PID state.
pub fn clear_tracked_backend() {
    if let Ok(mut guard) = tracker().lock() {
        if let Some(prev) = guard.tail_stop.take() {
            prev.store(true, Ordering::SeqCst);
        }
        guard.backend_pid = None;
        guard.backend_pgid = None;
    }
}

/// Records the PID of the most recently launched game client.
pub fn register_client_pid(pid: u32) {
    if let Ok(mut guard) = tracker().lock() {
        guard.client_pid = Some(pid);
    }
}

/// Records the PID of the most recently launched dedicated server.
pub fn register_server_pid(pid: u32) {
    if let Ok(mut guard) = tracker().lock() {
        guard.server_pid = Some(pid);
    }
}

/// Returns `(pid, pgid, client_dir)` for the tracked backend, if any.
pub fn tracked_backend_info() -> (Option<u32>, Option<u32>, Option<PathBuf>) {
    tracker()
        .lock()
        .map(|g| (g.backend_pid, g.backend_pgid, g.backend_client_dir.clone()))
        .unwrap_or((None, None, None))
}

/// Returns the Wine version string if this Windows binary is executing under
/// Wine or Proton (`ntdll.dll!wine_get_version`), or `None` on native Windows/Unix.
pub fn wine_version() -> Option<String> {
    #[cfg(target_os = "windows")]
    {
        use std::ffi::{c_char, c_void, CStr};

        #[link(name = "kernel32")]
        extern "system" {
            fn GetModuleHandleA(lp_module_name: *const c_char) -> *mut c_void;
            fn GetProcAddress(h_module: *mut c_void, lp_proc_name: *const c_char) -> *mut c_void;
        }

        unsafe {
            let ntdll = GetModuleHandleA(c"ntdll.dll".as_ptr());
            if ntdll.is_null() {
                return None;
            }
            let proc = GetProcAddress(ntdll, c"wine_get_version".as_ptr());
            if proc.is_null() {
                return None;
            }
            let get_ver: extern "C" fn() -> *const c_char = std::mem::transmute(proc);
            let ptr = get_ver();
            if ptr.is_null() {
                return Some("unknown".to_string());
            }
            Some(CStr::from_ptr(ptr).to_string_lossy().into_owned())
        }
    }
    #[cfg(not(target_os = "windows"))]
    {
        None
    }
}

/// Returns `true` when this Windows binary is running inside Wine or Proton.
pub fn is_running_under_wine() -> bool {
    wine_version().is_some()
}

/// Converts a Unix absolute path to a Wine `Z:\...` path so Win32 DLLs inside
/// Wine/Proton receive canonical Windows paths in `R1MOD_*` environment variables.
pub fn posix_to_wine_path(path: &Path) -> String {
    let raw = path.to_string_lossy();
    if cfg!(target_os = "windows") {
        return raw.into_owned();
    }
    if raw.len() >= 2 && raw.as_bytes()[1] == b':' {
        return raw.replace('/', "\\");
    }
    if raw.starts_with('/') {
        let converted = raw.replace('/', "\\");
        format!("Z:{converted}")
    } else {
        raw.replace('/', "\\")
    }
}

/// Tests whether a local loopback TCP port accepts connections within `timeout`.
pub fn tcp_port_open_timeout(port: u16, timeout: Duration) -> bool {
    let addr: SocketAddr = ([127, 0, 0, 1], port).into();
    TcpStream::connect_timeout(&addr, timeout).is_ok()
}

/// Tests whether a local loopback TCP port accepts connections (150 ms timeout).
pub fn tcp_port_open(port: u16) -> bool {
    tcp_port_open_timeout(port, Duration::from_millis(150))
}

/// Tests whether a loopback UDP port can currently be bound (returns `true` if free).
pub fn udp_port_available(port: u16) -> bool {
    UdpSocket::bind(("127.0.0.1", port)).is_ok()
}

/// Sends a single JSON-line request to `local_auth.control` on loopback and
/// returns the first decoded JSON reply line.
pub fn control_request(port: u16, body: &str, timeout: Duration) -> Option<serde_json::Value> {
    let addr: SocketAddr = ([127, 0, 0, 1], port).into();
    let mut stream = TcpStream::connect_timeout(&addr, timeout).ok()?;
    let _ = stream.set_read_timeout(Some(timeout));
    let _ = stream.set_write_timeout(Some(timeout));
    stream.write_all(body.as_bytes()).ok()?;
    stream.write_all(b"\n").ok()?;
    let _ = stream.flush();
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    let n = reader.read_line(&mut line).ok()?;
    if n == 0 {
        return None;
    }
    serde_json::from_str(line.trim()).ok()
}

/// Queries `{"op":"health"}` from `local_auth.control`.
pub fn backend_health(control_port: u16) -> Option<BackendHealth> {
    let val = control_request(control_port, r#"{"op":"health"}"#, Duration::from_millis(300))?;
    if val.get("state").and_then(|v| v.as_str()) != Some("ok") {
        return None;
    }
    Some(BackendHealth {
        ready: val.get("ready").and_then(|v| v.as_bool()).unwrap_or(false),
        pid: val
            .get("pid")
            .and_then(|v| v.as_u64())
            .and_then(|p| u32::try_from(p).ok()),
        lobby_connected: val
            .get("lobby_connected")
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
        auth_port: val
            .get("auth_port")
            .and_then(|v| v.as_u64())
            .and_then(|p| u16::try_from(p).ok()),
        lobby_port: val
            .get("lobby_port")
            .and_then(|v| v.as_u64())
            .and_then(|p| u16::try_from(p).ok()),
    })
}

/// Sends `{"op":"shutdown"}` to `local_auth.control` so `server.py` executes
/// its clean `finally:` teardown (removing PID files, stopping Steam & custom servers).
pub fn request_backend_shutdown(control_port: u16) -> Option<u32> {
    let val = control_request(
        control_port,
        r#"{"op":"shutdown"}"#,
        Duration::from_millis(400),
    )?;
    if val.get("state").and_then(|v| v.as_str()) != Some("shutting_down") {
        return None;
    }
    val.get("pid")
        .and_then(|v| v.as_u64())
        .and_then(|p| u32::try_from(p).ok())
}

/// Reads `<client_dir>/backend/state/backend_<auth_port>.pid` (`"<pid> <unix_ts>"`).
pub fn read_backend_pid_file(client_dir: &Path, auth_port: u16) -> Option<u32> {
    let path = client_dir
        .join("backend")
        .join("state")
        .join(format!("backend_{auth_port}.pid"));
    let raw = fs::read_to_string(path).ok()?;
    raw.split_whitespace().next()?.parse::<u32>().ok()
}

/// Enumerates live processes as `(pid, display_name_or_cmdline)` using native OS APIs.
pub fn list_processes() -> Vec<(u32, String)> {
    #[cfg(target_os = "windows")]
    {
        windows_impl::list_processes()
    }
    #[cfg(target_os = "linux")]
    {
        linux_impl::list_processes()
    }
    #[cfg(target_os = "macos")]
    {
        macos_impl::list_processes()
    }
    #[cfg(not(any(target_os = "windows", target_os = "linux", target_os = "macos")))]
    {
        Vec::new()
    }
}

/// Returns `true` if `pid` currently refers to a live OS process.
pub fn is_pid_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    #[cfg(target_os = "windows")]
    {
        windows_impl::is_pid_alive(pid)
    }
    #[cfg(unix)]
    {
        unix_impl::is_pid_alive(pid)
    }
    #[cfg(not(any(target_os = "windows", unix)))]
    {
        false
    }
}

/// Returns the display/executable name of `pid`, if running.
pub fn process_name_for_pid(pid: u32) -> Option<String> {
    list_processes()
        .into_iter()
        .find(|(p, _)| *p == pid)
        .map(|(_, name)| name)
}

/// Finds the PID listening on local IPv4 TCP `port` (`127.0.0.1` or `0.0.0.0`).
/// Uses `GetExtendedTcpTable` on Windows, `/proc/net/tcp` on Linux (no `lsof`),
/// and `lsof` on macOS.
pub fn find_tcp_listener_pid(port: u16) -> Option<u32> {
    #[cfg(target_os = "windows")]
    {
        windows_impl::find_tcp_listener_pid(port)
    }
    #[cfg(target_os = "linux")]
    {
        linux_impl::find_tcp_listener_pid(port)
    }
    #[cfg(target_os = "macos")]
    {
        macos_impl::find_tcp_listener_pid(port)
    }
    #[cfg(not(any(target_os = "windows", target_os = "linux", target_os = "macos")))]
    {
        let _ = port;
        None
    }
}

/// Human-readable description of whatever process currently holds TCP `port`.
pub fn describe_port_holder(port: u16, client_dir: Option<&Path>) -> Option<String> {
    if let Some(pid) = find_tcp_listener_pid(port) {
        if let Some(name) = process_name_for_pid(pid) {
            return Some(format!("{name} (PID {pid})"));
        }
        return Some(format!("PID {pid}"));
    }
    if port == BACKEND_AUTH_PORT || port == BACKEND_LOBBY_PORT || port == BACKEND_CONTROL_PORT {
        if let Some(health) = backend_health(BACKEND_CONTROL_PORT) {
            if let Some(pid) = health.pid {
                return Some(format!("r1xo local backend (PID {pid})"));
            }
        }
        if let Some(cdir) = client_dir {
            if let Some(pid) = read_backend_pid_file(cdir, BACKEND_AUTH_PORT) {
                if is_pid_alive(pid) {
                    return Some(format!("r1xo local backend (PID {pid})"));
                }
            }
        }
    }
    None
}

/// Terminates a single PID (or Unix process group `pgid`) gracefully, then
/// escalates to force-kill after `grace`.
pub fn terminate_pid_graceful_then_force(pid: u32, pgid: Option<u32>, grace: Duration) -> bool {
    if pid == 0 {
        return false;
    }
    #[cfg(target_os = "windows")]
    {
        let _ = pgid;
        windows_impl::terminate_pid(pid, grace)
    }
    #[cfg(unix)]
    {
        unix_impl::terminate_pid_or_pgid(pid, pgid, grace)
    }
    #[cfg(not(any(target_os = "windows", unix)))]
    {
        let _ = (pgid, grace);
        false
    }
}

/// Terminates all processes matching any executable name in `targets` (case-insensitive).
/// Returns the list of terminated PIDs.
pub fn kill_processes_by_name(targets: &[&str]) -> Vec<u32> {
    let wanted: Vec<String> = targets.iter().map(|s| s.to_ascii_lowercase()).collect();
    let self_pid = std::process::id();
    let mut killed = Vec::new();
    let mut seen = HashSet::new();

    for (pid, cmd) in list_processes() {
        if pid == self_pid || !seen.insert(pid) {
            continue;
        }
        if process_matches_any(&cmd, &wanted)
            && terminate_pid_graceful_then_force(pid, None, Duration::from_secs(2))
        {
            killed.push(pid);
        }
    }
    killed
}

/// Matches a process executable name or Unix cmdline against lowercase target basenames.
pub fn process_matches_any(proc_entry: &str, wanted_lower: &[String]) -> bool {
    let lower = proc_entry.to_ascii_lowercase();
    for target in wanted_lower {
        if lower == *target {
            return true;
        }
        // Check each whitespace/NUL-delimited token's basename (handles Wine/Proton
        // cmdlines like `Z:\Games\CODOL\codoMP_client_shipRetail.exe -q`).
        for token in lower.split(|c: char| c.is_whitespace() || c == '\0') {
            let trimmed = token.trim_matches(|c| c == '"' || c == '\'');
            let base = trimmed
                .rsplit(['/', '\\'])
                .next()
                .unwrap_or(trimmed);
            if base == target.as_str() {
                return true;
            }
        }
    }
    false
}

/// Returns `true` if `proc_entry` looks like a Python or `uv` backend process.
fn looks_like_backend_process(proc_entry: &str) -> bool {
    let lower = proc_entry.to_ascii_lowercase();
    lower.contains("python") || lower.contains("local_auth") || lower.contains("uv")
}

/// Returns `true` if a local backend appears to be running (tracked PID alive,
/// control health responds, or auth/lobby ports open).
pub fn is_backend_likely_running() -> bool {
    let (tracked_pid, _, _) = tracked_backend_info();
    if tracked_pid.is_some_and(is_pid_alive) {
        return true;
    }
    tcp_port_open_timeout(BACKEND_AUTH_PORT, Duration::from_millis(80))
        || tcp_port_open_timeout(BACKEND_LOBBY_PORT, Duration::from_millis(80))
        || tcp_port_open_timeout(BACKEND_CONTROL_PORT, Duration::from_millis(80))
}

/// Gracefully stops any running local r1xo backend (via `control.py` shutdown,
/// tracked PID/PGID, PID record file, or native TCP listener lookup) and waits
/// for ports 8443/3075/20812 to release.
pub fn stop_local_backend_in(client_dir: Option<&Path>) -> Option<u32> {
    let (tracked_pid, tracked_pgid, tracked_dir) = tracked_backend_info();
    let eff_dir = client_dir.or(tracked_dir.as_deref());

    // 1. Try clean in-process shutdown over loopback control channel first.
    if let Some(pid) = request_backend_shutdown(BACKEND_CONTROL_PORT) {
        if wait_for_backend_ports_closed(Duration::from_millis(2500)) {
            clear_tracked_backend();
            return Some(pid);
        }
        // Still holding ports after grace period -> escalate to OS termination.
        let pgid = if tracked_pid == Some(pid) {
            tracked_pgid
        } else {
            None
        };
        terminate_pid_graceful_then_force(pid, pgid, Duration::from_secs(2));
        let _ = wait_for_backend_ports_closed(Duration::from_secs(2));
        clear_tracked_backend();
        return Some(pid);
    }

    // 2. Fall back to tracked PID, PID file, or native TCP listener lookup.
    let mut candidate_pid: Option<(u32, Option<u32>)> = None;

    if let Some(pid) = tracked_pid.filter(|&p| is_pid_alive(p)) {
        candidate_pid = Some((pid, tracked_pgid));
    }

    if candidate_pid.is_none() {
        if let Some(cdir) = eff_dir {
            if let Some(pid) = read_backend_pid_file(cdir, BACKEND_AUTH_PORT) {
                if is_pid_alive(pid)
                    && process_name_for_pid(pid)
                        .as_deref()
                        .map(looks_like_backend_process)
                        .unwrap_or(true)
                {
                    candidate_pid = Some((pid, None));
                }
            }
        }
    }

    if candidate_pid.is_none() {
        for port in [BACKEND_AUTH_PORT, BACKEND_LOBBY_PORT, BACKEND_CONTROL_PORT] {
            if let Some(pid) = find_tcp_listener_pid(port) {
                if process_name_for_pid(pid)
                    .as_deref()
                    .is_some_and(looks_like_backend_process)
                {
                    candidate_pid = Some((pid, None));
                    break;
                }
            }
        }
    }

    // 3. Under Wine/Proton, `GetExtendedTcpTable` may not expose the owning PID if
    //    `python.exe` wasn't tracked by this launcher instance; check if a python.exe
    //    is alive while 8443/3075 is open.
    if candidate_pid.is_none()
        && is_running_under_wine()
        && (tcp_port_open(BACKEND_AUTH_PORT) || tcp_port_open(BACKEND_LOBBY_PORT))
    {
        for (pid, name) in list_processes() {
            if name.eq_ignore_ascii_case("python.exe") {
                candidate_pid = Some((pid, None));
                break;
            }
        }
    }

    let (pid, pgid) = candidate_pid?;
    clear_tracked_backend();
    if !terminate_pid_graceful_then_force(pid, pgid, Duration::from_secs(2)) {
        return None;
    }
    let _ = wait_for_backend_ports_closed(Duration::from_secs(3));
    Some(pid)
}

fn wait_for_backend_ports_closed(timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if !tcp_port_open_timeout(BACKEND_AUTH_PORT, Duration::from_millis(80))
            && !tcp_port_open_timeout(BACKEND_LOBBY_PORT, Duration::from_millis(80))
            && !tcp_port_open_timeout(BACKEND_CONTROL_PORT, Duration::from_millis(80))
        {
            return true;
        }
        thread::sleep(Duration::from_millis(60));
    }
    !tcp_port_open_timeout(BACKEND_AUTH_PORT, Duration::from_millis(80))
        && !tcp_port_open_timeout(BACKEND_LOBBY_PORT, Duration::from_millis(80))
}

/// Applies `setsid()` in the child before exec on Unix so the backend and any
/// child processes (`uv` -> `python`) share one killable process group.
pub fn configure_backend_process_group(cmd: &mut std::process::Command) {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        unsafe {
            cmd.pre_exec(|| {
                if unix_impl::setsid() == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }
    #[cfg(not(unix))]
    {
        let _ = cmd;
    }
}

#[cfg(target_os = "windows")]
mod windows_impl {
    use std::ffi::c_void;
    use std::mem;
    use std::time::Duration;

    const TH32CS_SNAPPROCESS: u32 = 0x0000_0002;
    const INVALID_HANDLE_VALUE: isize = -1;
    const PROCESS_TERMINATE: u32 = 0x0001;
    const PROCESS_SYNCHRONIZE: u32 = 0x0010_0000;
    const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
    const STILL_ACTIVE: u32 = 259;
    const AF_INET: u32 = 2;
    const TCP_TABLE_OWNER_PID_LISTENER: u32 = 3;
    const NO_ERROR: u32 = 0;

    #[repr(C)]
    struct ProcessEntry32 {
        dw_size: u32,
        cnt_usage: u32,
        th32_process_id: u32,
        th32_default_heap_id: usize,
        th32_module_id: u32,
        cnt_threads: u32,
        th32_parent_process_id: u32,
        pc_pri_class_base: i32,
        dw_flags: u32,
        sz_exe_file: [u8; 260],
    }

    #[repr(C)]
    struct MibTcpRowOwnerPid {
        dw_state: u32,
        dw_local_addr: u32,
        dw_local_port: u32,
        dw_remote_addr: u32,
        dw_remote_port: u32,
        dw_owning_pid: u32,
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn CreateToolhelp32Snapshot(dw_flags: u32, th32_process_id: u32) -> isize;
        fn Process32First(h_snapshot: isize, lppe: *mut ProcessEntry32) -> i32;
        fn Process32Next(h_snapshot: isize, lppe: *mut ProcessEntry32) -> i32;
        fn OpenProcess(dw_desired_access: u32, b_inherit_handle: i32, dw_process_id: u32) -> isize;
        fn TerminateProcess(h_process: isize, u_exit_code: u32) -> i32;
        fn WaitForSingleObject(h_handle: isize, dw_milliseconds: u32) -> u32;
        fn GetExitCodeProcess(h_process: isize, lp_exit_code: *mut u32) -> i32;
        fn CloseHandle(h_object: isize) -> i32;
    }

    #[link(name = "iphlpapi")]
    extern "system" {
        fn GetExtendedTcpTable(
            p_tcp_table: *mut c_void,
            pdw_size: *mut u32,
            b_order: i32,
            ul_af: u32,
            table_class: u32,
            reserved: u32,
        ) -> u32;
    }

    pub fn list_processes() -> Vec<(u32, String)> {
        let mut out = Vec::new();
        unsafe {
            let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
            if snap == INVALID_HANDLE_VALUE || snap == 0 {
                return out;
            }
            let mut pe: ProcessEntry32 = mem::zeroed();
            pe.dw_size = mem::size_of::<ProcessEntry32>() as u32;
            if Process32First(snap, &mut pe) != 0 {
                loop {
                    let nul = pe
                        .sz_exe_file
                        .iter()
                        .position(|&b| b == 0)
                        .unwrap_or(pe.sz_exe_file.len());
                    let name = String::from_utf8_lossy(&pe.sz_exe_file[..nul]).into_owned();
                    if !name.is_empty() {
                        out.push((pe.th32_process_id, name));
                    }
                    if Process32Next(snap, &mut pe) == 0 {
                        break;
                    }
                }
            }
            CloseHandle(snap);
        }
        out
    }

    pub fn is_pid_alive(pid: u32) -> bool {
        unsafe {
            let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE, 0, pid);
            if h == 0 || h == INVALID_HANDLE_VALUE {
                return false;
            }
            let mut code: u32 = 0;
            let ok = GetExitCodeProcess(h, &mut code) != 0 && code == STILL_ACTIVE;
            CloseHandle(h);
            ok
        }
    }

    pub fn terminate_pid(pid: u32, grace: Duration) -> bool {
        unsafe {
            let h = OpenProcess(PROCESS_TERMINATE | PROCESS_SYNCHRONIZE, 0, pid);
            if h == 0 || h == INVALID_HANDLE_VALUE {
                return false;
            }
            let ok = TerminateProcess(h, 0) != 0;
            if ok {
                let ms = grace.as_millis().min(u32::MAX as u128) as u32;
                WaitForSingleObject(h, ms);
            }
            CloseHandle(h);
            ok
        }
    }

    pub fn find_tcp_listener_pid(port: u16) -> Option<u32> {
        let loopback = u32::from_ne_bytes([127, 0, 0, 1]);
        unsafe {
            let mut size: u32 = 0;
            let _ = GetExtendedTcpTable(
                std::ptr::null_mut(),
                &mut size,
                0,
                AF_INET,
                TCP_TABLE_OWNER_PID_LISTENER,
                0,
            );
            if size < 4 {
                return None;
            }
            // Add small headroom in case table grows between calls.
            let mut buf = vec![0u8; (size as usize) + 512];
            size = buf.len() as u32;
            let status = GetExtendedTcpTable(
                buf.as_mut_ptr() as *mut c_void,
                &mut size,
                0,
                AF_INET,
                TCP_TABLE_OWNER_PID_LISTENER,
                0,
            );
            if status != NO_ERROR || (size as usize) < 4 {
                return None;
            }
            let count = u32::from_ne_bytes([buf[0], buf[1], buf[2], buf[3]]) as usize;
            let row_size = mem::size_of::<MibTcpRowOwnerPid>();
            let rows_ptr = buf.as_ptr().add(4) as *const MibTcpRowOwnerPid;
            let max_rows = (buf.len() - 4) / row_size;
            for i in 0..count.min(max_rows) {
                let row = std::ptr::read_unaligned(rows_ptr.add(i));
                let local_port = u16::from_be((row.dw_local_port & 0xFFFF) as u16);
                if local_port == port
                    && (row.dw_local_addr == loopback || row.dw_local_addr == 0)
                    && row.dw_owning_pid != 0
                {
                    return Some(row.dw_owning_pid);
                }
            }
        }
        None
    }
}

#[cfg(unix)]
mod unix_impl {
    use std::thread;
    use std::time::{Duration, Instant};

    const SIGTERM: i32 = 15;
    const SIGKILL: i32 = 9;
    const EPERM: i32 = 1;

    extern "C" {
        pub fn setsid() -> i32;
        fn kill(pid: i32, sig: i32) -> i32;
    }

    pub fn is_pid_alive(pid: u32) -> bool {
        let Ok(p) = i32::try_from(pid) else {
            return false;
        };
        if p <= 0 {
            return false;
        }
        let rc = unsafe { kill(p, 0) };
        if rc == 0 {
            return true;
        }
        std::io::Error::last_os_error().raw_os_error() == Some(EPERM)
    }

    pub fn terminate_pid_or_pgid(pid: u32, pgid: Option<u32>, grace: Duration) -> bool {
        let Ok(p) = i32::try_from(pid) else {
            return false;
        };
        if p <= 0 {
            return false;
        }
        let target = pgid
            .and_then(|g| i32::try_from(g).ok())
            .filter(|&g| g > 0)
            .map(|g| -g)
            .unwrap_or(p);

        let sent = unsafe { kill(target, SIGTERM) } == 0
            || (target < 0 && unsafe { kill(p, SIGTERM) } == 0);
        if !sent && !is_pid_alive(pid) {
            return false;
        }

        let deadline = Instant::now() + grace;
        while Instant::now() < deadline {
            if !is_pid_alive(pid) {
                return true;
            }
            thread::sleep(Duration::from_millis(50));
        }

        if is_pid_alive(pid) {
            unsafe {
                let _ = kill(target, SIGKILL);
                if target < 0 {
                    let _ = kill(p, SIGKILL);
                }
            }
            let kill_deadline = Instant::now() + Duration::from_secs(1);
            while Instant::now() < kill_deadline && is_pid_alive(pid) {
                thread::sleep(Duration::from_millis(40));
            }
        }
        true
    }
}

#[cfg(target_os = "linux")]
mod linux_impl {
    use std::fs;

    pub fn list_processes() -> Vec<(u32, String)> {
        let mut out = Vec::new();
        let Ok(entries) = fs::read_dir("/proc") else {
            return out;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Ok(pid) = name.to_string_lossy().parse::<u32>() else {
                continue;
            };
            let proc_dir = entry.path();
            if let Ok(bytes) = fs::read(proc_dir.join("cmdline")) {
                if !bytes.is_empty() {
                    let text = bytes
                        .split(|&b| b == 0)
                        .filter(|s| !s.is_empty())
                        .map(|s| String::from_utf8_lossy(s))
                        .collect::<Vec<_>>()
                        .join(" ");
                    if !text.is_empty() {
                        out.push((pid, text));
                        continue;
                    }
                }
            }
            if let Ok(comm) = fs::read_to_string(proc_dir.join("comm")) {
                let trimmed = comm.trim();
                if !trimmed.is_empty() {
                    out.push((pid, trimmed.to_string()));
                }
            }
        }
        out
    }

    pub fn find_tcp_listener_pid(port: u16) -> Option<u32> {
        let raw = fs::read_to_string("/proc/net/tcp").ok()?;
        let inodes = super::parse_proc_net_tcp_listener_inodes(&raw, port);
        if inodes.is_empty() {
            return None;
        }
        let Ok(entries) = fs::read_dir("/proc") else {
            return None;
        };
        for entry in entries.flatten() {
            let Ok(pid) = entry.file_name().to_string_lossy().parse::<u32>() else {
                continue;
            };
            let fd_dir = entry.path().join("fd");
            let Ok(fds) = fs::read_dir(fd_dir) else {
                continue;
            };
            for fd in fds.flatten() {
                let Ok(target) = fs::read_link(fd.path()) else {
                    continue;
                };
                let s = target.to_string_lossy();
                if let Some(rest) = s.strip_prefix("socket:[").and_then(|r| r.strip_suffix(']')) {
                    if let Ok(ino) = rest.parse::<u64>() {
                        if inodes.contains(&ino) {
                            return Some(pid);
                        }
                    }
                }
            }
        }
        None
    }
}

#[cfg(target_os = "macos")]
mod macos_impl {
    use std::process::{Command, Stdio};

    pub fn list_processes() -> Vec<(u32, String)> {
        let mut out = Vec::new();
        let Ok(res) = Command::new("ps")
            .args(["-ax", "-o", "pid=,args="])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
        else {
            return out;
        };
        let text = String::from_utf8_lossy(&res.stdout);
        for line in text.lines() {
            let trimmed = line.trim();
            if let Some((pid_str, args)) = trimmed.split_once(char::is_whitespace) {
                if let Ok(pid) = pid_str.parse::<u32>() {
                    out.push((pid, args.trim().to_string()));
                }
            }
        }
        out
    }

    pub fn find_tcp_listener_pid(port: u16) -> Option<u32> {
        let out = Command::new("lsof")
            .args(["-nP", &format!("-iTCP:{port}"), "-sTCP:LISTEN", "-t"])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .ok()?;
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .next()
            .and_then(|s| s.trim().parse::<u32>().ok())
    }
}

/// Parses Linux `/proc/net/tcp` content and returns socket inodes for IPv4 TCP
/// listeners (`st == 0A`) bound to `127.0.0.1` (`0100007F`) or `0.0.0.0` (`00000000`)
/// on `port`. Pure function for cross-platform unit testing.
pub fn parse_proc_net_tcp_listener_inodes(proc_net_tcp: &str, port: u16) -> Vec<u64> {
    let want_port = format!("{port:04X}");
    let mut inodes = Vec::new();
    for line in proc_net_tcp.lines().skip(1) {
        let cols: Vec<&str> = line.split_whitespace().collect();
        if cols.len() < 10 {
            continue;
        }
        if !cols[3].eq_ignore_ascii_case("0A") {
            continue;
        }
        if let Some((addr_hex, port_hex)) = cols[1].split_once(':') {
            if port_hex.eq_ignore_ascii_case(&want_port)
                && (addr_hex.eq_ignore_ascii_case("0100007F")
                    || addr_hex.eq_ignore_ascii_case("00000000"))
            {
                if let Ok(ino) = cols[9].parse::<u64>() {
                    if ino != 0 {
                        inodes.push(ino);
                    }
                }
            }
        }
    }
    inodes
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    #[test]
    fn parse_proc_net_tcp_finds_loopback_and_any_listeners() {
        let sample = "\
  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode
   0: 0100007F:20FB 00000000:0000 0A 00000000:00000000 00:00000000 00000000  1000        0 54321 1 0 100 0 0 10 0
   1: 00000000:0C03 00000000:0000 0A 00000000:00000000 00:00000000 00000000  1000        0 67890 1 0 100 0 0 10 0
   2: 0100007F:20FB 0100007F:9999 01 00000000:00000000 00:00000000 00000000  1000        0 11111 1 0 100 0 0 10 0
   3: 0500A8C0:20FB 00000000:0000 0A 00000000:00000000 00:00000000 00000000  1000        0 22222 1 0 100 0 0 10 0
";
        assert_eq!(parse_proc_net_tcp_listener_inodes(sample, 8443), vec![54321]);
        assert_eq!(parse_proc_net_tcp_listener_inodes(sample, 3075), vec![67890]);
        assert!(parse_proc_net_tcp_listener_inodes(sample, 9999).is_empty());
    }

    #[test]
    fn process_matches_exact_basenames_across_win_and_wine_cmdlines() {
        let wanted = vec!["codomp_client_shipretail.exe".to_string()];
        assert!(process_matches_any("codoMP_client_shipRetail.exe", &wanted));
        assert!(process_matches_any(
            r#"Z:\home\deck\CODOL\codoMP_client_shipRetail.exe -q"#,
            &wanted
        ));
        assert!(process_matches_any(
            "/home/deck/.local/share/Steam/proton run /games/codol/codoMP_client_shipRetail.exe -q",
            &wanted
        ));
        assert!(!process_matches_any(
            "/usr/bin/grep codomp_client_shipretail.exe.bak",
            &wanted
        ));
    }

    #[test]
    fn posix_to_wine_path_maps_unix_paths_to_z_drive() {
        if cfg!(not(target_os = "windows")) {
            assert_eq!(
                posix_to_wine_path(Path::new("/home/deck/.local/share/r1xo/client")),
                r"Z:\home\deck\.local\share\r1xo\client"
            );
            assert_eq!(
                posix_to_wine_path(Path::new(r"C:\Games\CODOL")),
                r"C:\Games\CODOL"
            );
        }
    }

    #[test]
    fn native_process_enum_sees_current_process() {
        let me = std::process::id();
        assert!(is_pid_alive(me));
        let procs = list_processes();
        assert!(procs.iter().any(|(pid, _)| *pid == me));
    }

    #[test]
    fn native_tcp_listener_lookup_finds_self_listener() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind loopback");
        let port = listener.local_addr().unwrap().port();
        let owner = find_tcp_listener_pid(port);
        assert_eq!(owner, Some(std::process::id()));
    }

    #[test]
    fn control_health_and_shutdown_roundtrip_over_loopback() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind");
        let port = listener.local_addr().unwrap().port();
        let server = thread::spawn(move || {
            for _ in 0..2 {
                if let Ok((mut stream, _)) = listener.accept() {
                    let mut line = String::new();
                    let mut reader = BufReader::new(stream.try_clone().unwrap());
                    let _ = reader.read_line(&mut line);
                    if line.contains("\"health\"") {
                        let _ = stream.write_all(
                            br#"{"state":"ok","ready":true,"pid":4242,"lobby_connected":false,"auth_port":8443,"lobby_port":3075}"#,
                        );
                        let _ = stream.write_all(b"\n");
                    } else if line.contains("\"shutdown\"") {
                        let _ = stream.write_all(br#"{"state":"shutting_down","pid":4242}"#);
                        let _ = stream.write_all(b"\n");
                    }
                }
            }
        });

        let health = backend_health(port).expect("health");
        assert!(health.ready);
        assert_eq!(health.pid, Some(4242));
        assert_eq!(health.auth_port, Some(8443));
        assert_eq!(health.lobby_port, Some(3075));

        assert_eq!(request_backend_shutdown(port), Some(4242));
        server.join().unwrap();
    }
}
