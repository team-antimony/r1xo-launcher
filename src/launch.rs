// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 team-antimony / r1xo contributors

//! Cross-platform game-directory preparation, local Demonware backend startup,
//! client/server process spawning (native Windows and Wine/Proton/Whisky/CrossOver
//! on Linux/macOS), and running-process detection.

use std::env;
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use sha2::{Digest, Sha256};

use crate::detect::constant_time_eq;

/// Video launch dvars translated to `+set r_mode` / `r_displayMode` / `r_displayRefresh`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct VideoOptions {
    /// Resolution string in `WxH` format (e.g. `"1920x1080"`).
    pub resolution: Option<String>,
    /// `"fullscreen"`, `"borderless"`, or `"windowed"`.
    pub window_mode: Option<String>,
    /// Refresh rate in Hz (e.g. `144`).
    pub refresh_hz: Option<u32>,
}

/// Options for preparing and launching the retail 3.19 client.
#[derive(Debug, Clone)]
pub struct ClientLaunchOptions {
    pub game_dir: PathBuf,
    pub client_dir: PathBuf,
    pub exe_path: PathBuf,
    pub player_name: String,
    pub game_server: String,
    pub master: Option<String>,
    pub skip_intro: bool,
    pub video: VideoOptions,
    pub extra_args: Vec<String>,
    pub wine_bin: Option<PathBuf>,
    pub wine_prefix: Option<PathBuf>,
    pub wait: bool,
    pub steam: String,
    pub steam_app_id: String,
    pub steam_sdk_dir: String,
    pub disable_cef: bool,
}

/// Options for launching the staged dedicated server (`start-server.ps1` / `codoMP_319.exe`).
#[derive(Debug, Clone)]
pub struct ServerLaunchOptions {
    pub server_dir: PathBuf,
    pub game_dir: Option<PathBuf>,
    pub master: Option<String>,
    pub exe_name: Option<String>,
    pub extra_args: Vec<String>,
    pub wine_bin: Option<PathBuf>,
    pub wine_prefix: Option<PathBuf>,
    pub wait: bool,
}

/// Outcome of a client or server spawn.
#[derive(Debug)]
pub struct LaunchOutcome {
    pub child: Option<Child>,
    pub exit_code: Option<i32>,
    pub logs: Vec<String>,
}

/// Prepares `<game_dir>` for local play:
/// - Creates `.orig` backups and writes loopback `dwauth.ini`, `stun.ini`,
///   `iips.ini`, `buildconfig.ini`, and `cacert.pem` (when `ca.pem` is present).
/// - Installs the `version.dll` proxy guard into `<game_dir>/version.dll` and
///   `<game_dir>/IIPS/version.dll` with `.orig` + `.sha256` verification.
pub fn prepare_game_dir(game_dir: &Path, client_dir: &Path) -> Result<Vec<String>, String> {
    if !game_dir.is_dir() {
        return Err(format!(
            "game directory does not exist: {}",
            game_dir.display()
        ));
    }

    let mut logs = Vec::new();

    ensure_ini_with_backup(
        &game_dir.join("dwauth.ini"),
        b"127.0.0.1 3075\r\n127.0.0.1 8443\r\n0x03EA\r\n",
        &mut logs,
    )?;
    ensure_ini_with_backup(&game_dir.join("stun.ini"), b"127.0.0.1\r\n", &mut logs)?;
    ensure_ini_with_backup(
        &game_dir.join("iips.ini"),
        b"enable_iips=1\r\niips_url=\"http://127.0.0.1/\"\r\n",
        &mut logs,
    )?;
    ensure_ini_with_backup(
        &game_dir.join("buildconfig.ini"),
        b"build_version=release\r\nbuild_version_column=2\r\nstream=release\r\nmain_version=r1xo\r\n",
        &mut logs,
    )?;

    ensure_cacert_319(game_dir, client_dir, &mut logs)?;

    let guard_src = client_dir.join("r1-version.dll");
    install_guard(game_dir, "version.dll", &guard_src, &mut logs)?;

    let iips_dir = game_dir.join("IIPS");
    if iips_dir.is_dir() {
        install_guard(&iips_dir, "version.dll", &guard_src, &mut logs)?;
    }

    Ok(logs)
}

/// Ensures `path` contains `desired` bytes, saving the original file to
/// `<path>.orig` on first modification.
fn ensure_ini_with_backup(
    path: &Path,
    desired: &[u8],
    logs: &mut Vec<String>,
) -> Result<(), String> {
    if let Ok(existing) = fs::read(path) {
        if existing == desired {
            return Ok(());
        }
        let orig = append_ext(path, "orig");
        if !orig.exists() {
            fs::copy(path, &orig).map_err(|e| {
                format!("failed to back up {} to {}: {e}", path.display(), orig.display())
            })?;
            logs.push(format!("backed up {}", orig.display()));
        }
    }

    fs::write(path, desired)
        .map_err(|e| format!("failed to write {}: {e}", path.display()))?;
    Ok(())
}

/// Appends `.<ext>` to a file path (e.g. `version.dll` -> `version.dll.orig`).
fn append_ext(path: &Path, ext: &str) -> PathBuf {
    let mut os = path.as_os_str().to_os_string();
    os.push(".");
    os.push(ext);
    PathBuf::from(os)
}

/// Ensures `<game_dir>/cacert.pem` includes the local backend CA (`ca.pem`),
/// keeping the stock CA bundle in `cacert.pem.orig`.
fn ensure_cacert_319(
    game_dir: &Path,
    client_dir: &Path,
    logs: &mut Vec<String>,
) -> Result<(), String> {
    let ca_candidates = [
        client_dir.join("backend").join("pki").join("ca.pem"),
        client_dir.join("backend").join("state").join("ca.pem"),
        client_dir.join("backend").join("local_auth").join("ca.pem"),
        client_dir.join("backend").join("ca.pem"),
    ];
    let ca_path = match ca_candidates.into_iter().find(|p| p.is_file()) {
        Some(p) => p,
        None => {
            logs.push("local CA (ca.pem) not found; skipping cacert.pem update".to_string());
            return Ok(());
        }
    };

    let ca_bytes = fs::read(&ca_path)
        .map_err(|e| format!("failed to read {}: {e}", ca_path.display()))?;
    if ca_bytes.is_empty() {
        return Ok(());
    }

    let cacert = game_dir.join("cacert.pem");
    let orig = append_ext(&cacert, "orig");

    if !orig.exists() && cacert.is_file() {
        let cur = fs::read(&cacert)
            .map_err(|e| format!("failed to read {}: {e}", cacert.display()))?;
        let trimmed = strip_local_ca_tail(&cur);
        let mut stock_out = trimmed.to_vec();
        stock_out.extend_from_slice(b"\r\n");
        fs::write(&orig, &stock_out)
            .map_err(|e| format!("failed to write {}: {e}", orig.display()))?;
        logs.push(format!("saved stock {}", orig.display()));
    }

    let stock = if orig.is_file() {
        fs::read(&orig).map_err(|e| format!("failed to read {}: {e}", orig.display()))?
    } else if cacert.is_file() {
        fs::read(&cacert).map_err(|e| format!("failed to read {}: {e}", cacert.display()))?
    } else {
        Vec::new()
    };

    let mut base = strip_local_ca_tail(&stock);
    while base.last().is_some_and(|&b| b == b'\r' || b == b'\n') {
        base = &base[..base.len() - 1];
    }

    let mut desired = Vec::with_capacity(base.len() + 2 + ca_bytes.len());
    desired.extend_from_slice(base);
    if !base.is_empty() {
        desired.extend_from_slice(b"\n\n");
    }
    desired.extend_from_slice(&ca_bytes);

    if let Ok(existing) = fs::read(&cacert) {
        if existing == desired {
            return Ok(());
        }
    }

    fs::write(&cacert, &desired)
        .map_err(|e| format!("failed to write {}: {e}", cacert.display()))?;
    logs.push(format!("updated {} with local CA", cacert.display()));
    Ok(())
}

fn strip_local_ca_tail(buf: &[u8]) -> &[u8] {
    const MARKER: &[u8] = b"# codol-local-ca";
    if let Some(pos) = buf.windows(MARKER.len()).position(|w| w == MARKER) {
        &buf[..pos]
    } else {
        buf
    }
}

/// Installs `guard_src` as `<dir>/<dst_name>` with `.orig` backup and `.sha256` verification.
pub fn install_guard(
    dir: &Path,
    dst_name: &str,
    guard_src: &Path,
    logs: &mut Vec<String>,
) -> Result<(), String> {
    if !guard_src.is_file() {
        return Err(format!(
            "missing guard DLL {}; stage client build first",
            guard_src.display()
        ));
    }

    let src_hash = sha256_file_hex(guard_src)
        .map_err(|e| format!("cannot hash {}: {e}", guard_src.display()))?;

    let dst = dir.join(dst_name);
    let bak = append_ext(&dst, "orig");
    let bak_sha = append_ext(&bak, "sha256");
    let dst_sha = append_ext(&dst, "sha256");

    let have_dst = dst.is_file();
    if have_dst {
        if let Ok(cur_hash) = sha256_file_hex(&dst) {
            if constant_time_eq(cur_hash.as_bytes(), src_hash.as_bytes()) {
                return Ok(());
            }
        }
    }

    let have_bak = bak.is_file();
    let dst_is_shim = have_dst
        && read_hash_file(&dst_sha)
            .zip(sha256_file_hex(&dst).ok())
            .is_some_and(|(saved, cur)| constant_time_eq(saved.as_bytes(), cur.as_bytes()));

    if !have_bak {
        if have_dst && !dst_is_shim {
            let hdst = sha256_file_hex(&dst)
                .map_err(|e| format!("cannot hash {}: {e}", dst.display()))?;
            fs::copy(&dst, &bak)
                .map_err(|e| format!("could not back up {}: {e}", dst.display()))?;
            let hbak = sha256_file_hex(&bak)
                .map_err(|e| format!("cannot hash backup {}: {e}", bak.display()))?;
            if !constant_time_eq(hbak.as_bytes(), hdst.as_bytes()) {
                return Err(format!("backup verification failed for {}", bak.display()));
            }
            write_hash_file(&bak_sha, &hdst)?;
            logs.push(format!("{dst_name}: original saved as {}", bak.display()));
        }
    } else {
        let hbak = sha256_file_hex(&bak)
            .map_err(|e| format!("cannot hash backup {}: {e}", bak.display()))?;
        if let Some(saved_bak) = read_hash_file(&bak_sha) {
            if !constant_time_eq(saved_bak.as_bytes(), hbak.as_bytes()) {
                return Err(format!(
                    "{dst_name}: backup {} does not match recorded sha256; refusing to swap",
                    bak.display()
                ));
            }
        }
        if have_dst {
            let hdst = sha256_file_hex(&dst)
                .map_err(|e| format!("cannot hash {}: {e}", dst.display()))?;
            if !constant_time_eq(hdst.as_bytes(), hbak.as_bytes()) && !dst_is_shim {
                return Err(format!(
                    "{} exists and is neither the shim nor {}; move it away and relaunch",
                    dst.display(),
                    bak.display()
                ));
            }
        }
    }

    fs::copy(guard_src, &dst)
        .map_err(|e| format!("cannot install {} (is the game running?): {e}", dst.display()))?;
    let installed_hash = sha256_file_hex(&dst)
        .map_err(|e| format!("cannot verify installed {}: {e}", dst.display()))?;
    if !constant_time_eq(installed_hash.as_bytes(), src_hash.as_bytes()) {
        return Err(format!("installed {} failed sha256 verification", dst.display()));
    }
    write_hash_file(&dst_sha, &src_hash)?;
    logs.push(format!("installed guard {}", dst.display()));
    Ok(())
}

/// Resolved `R1MOD_STEAM*` environment variables passed to both the local
/// backend and the client process.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SteamEnv {
    pub enabled: bool,
    pub app_id: Option<String>,
    pub sdk_dir: Option<String>,
}

fn find_steam_dll(dir_or_dll: &str) -> Option<PathBuf> {
    let trimmed = dir_or_dll.trim();
    if trimmed.is_empty() {
        return None;
    }
    let p = Path::new(trimmed);
    if trimmed.to_ascii_lowercase().ends_with(".dll") && p.is_file() {
        return Some(p.to_path_buf());
    }
    let candidate = p.join("steam_api64.dll");
    if candidate.is_file() {
        return Some(candidate);
    }
    None
}

/// Mirrors `main.c:steam_prepare`: resolves `R1MOD_STEAM`, `R1MOD_STEAM_APPID`,
/// and `R1MOD_STEAM_SDK_DIR` from `steam`, `steam_app_id`, `steam_sdk_dir`,
/// `STEAM_SDK_DIR`, and `client_dir`.
pub fn resolve_steam_env(
    mode: &str,
    app_id: &str,
    sdk_dir: &str,
    env_sdk_dir: Option<&str>,
    client_dir: &Path,
) -> SteamEnv {
    let m = mode.trim().to_ascii_lowercase();
    let app = app_id.trim();
    let app = if app.is_empty() {
        crate::config::DEFAULT_STEAM_APP_ID
    } else {
        app
    };
    let app_opt = Some(app.to_string());

    if matches!(m.as_str(), "0" | "off" | "false") {
        return SteamEnv {
            enabled: false,
            app_id: app_opt,
            sdk_dir: None,
        };
    }

    let mut dll_path = find_steam_dll(sdk_dir)
        .or_else(|| env_sdk_dir.and_then(find_steam_dll))
        .or_else(|| find_steam_dll(&client_dir.to_string_lossy()));

    let explicit_on = matches!(m.as_str(), "1" | "on" | "true");
    let enabled = if explicit_on {
        true
    } else {
        app_opt.is_some() && dll_path.is_some()
    };

    if !enabled {
        dll_path = None;
    }

    let sdk_out = dll_path
        .map(|p| p.to_string_lossy().into_owned())
        .or_else(|| {
            let s = sdk_dir.trim();
            if s.is_empty() {
                None
            } else {
                Some(s.to_string())
            }
        });

    SteamEnv {
        enabled,
        app_id: app_opt,
        sdk_dir: sdk_out,
    }
}

fn apply_steam_and_cef_env(cmd: &mut Command, steam: Option<&SteamEnv>, disable_cef: Option<bool>) {
    if let Some(st) = steam {
        cmd.env("R1MOD_STEAM", if st.enabled { "1" } else { "0" });
        if let Some(app_id) = &st.app_id {
            cmd.env("R1MOD_STEAM_APPID", app_id);
        } else {
            cmd.env_remove("R1MOD_STEAM_APPID");
        }
        if let Some(sdk_dir) = &st.sdk_dir {
            cmd.env("R1MOD_STEAM_SDK_DIR", sdk_dir);
        } else {
            cmd.env_remove("R1MOD_STEAM_SDK_DIR");
        }
    }
    if let Some(off) = disable_cef {
        if off {
            cmd.env("R1MOD_DISABLE_CEF", "1");
        } else {
            cmd.env_remove("R1MOD_DISABLE_CEF");
        }
    }
}

fn resolve_backend_account_env(client_dir: &Path) -> Option<(String, String)> {
    let mut candidates = vec![client_dir.join("r1xo.ini")];
    if let Some(parent) = client_dir.parent() {
        candidates.push(parent.join("r1xo.ini"));
    }
    for ini_path in candidates {
        if ini_path.is_file() {
            let ini = crate::config::R1IniConfig::load_or_default(&ini_path);
            if let Some(account) = ini.launcher_account() {
                let adopt = ini.launcher_account_from().unwrap_or("").to_string();
                return Some((account.to_string(), adopt));
            }
        }
    }
    None
}

fn apply_account_env(cmd: &mut Command, client_dir: &Path) {
    if let Some((account, adopt)) = resolve_backend_account_env(client_dir) {
        cmd.env("R1MOD_ACCOUNT", account);
        // Set even when empty: an empty string tells server.py not to adopt by current player_name.
        cmd.env("R1MOD_ADOPT_NAME", adopt);
    } else {
        cmd.env_remove("R1MOD_ACCOUNT");
        cmd.env_remove("R1MOD_ADOPT_NAME");
    }
}

/// Starts the local Demonware backend (`backend/local_auth/server.py`) if
/// present in `client_dir` and ports 8443/3075 are not already listening.
pub fn ensure_local_backend(
    client_dir: &Path,
    player_name: &str,
    game_server: &str,
    logs: &mut Vec<String>,
) -> Result<Option<Child>, String> {
    ensure_local_backend_with_log(
        client_dir,
        None,
        player_name,
        game_server,
        None,
        None,
        None,
        logs,
    )
}

/// Starts the local Demonware backend (`backend/local_auth/server.py`) with
/// `CREATE_NO_WINDOW` on Windows, piping stdout/stderr asynchronously to
/// `backend.log` and an optional UI log channel (`log_tx`).
#[allow(clippy::too_many_arguments)]
pub fn ensure_local_backend_with_log(
    client_dir: &Path,
    game_dir: Option<&Path>,
    player_name: &str,
    game_server: &str,
    steam: Option<&SteamEnv>,
    log_tx: Option<mpsc::Sender<String>>,
    backend_log_path: Option<&Path>,
    logs: &mut Vec<String>,
) -> Result<Option<Child>, String> {
    let server_py = client_dir
        .join("backend")
        .join("local_auth")
        .join("server.py");
    if !server_py.is_file() {
        logs.push("local_auth/server.py not present; skipping local backend startup".to_string());
        return Ok(None);
    }

    if tcp_port_open(8443) || tcp_port_open(3075) {
        if let Some(pid) = stop_local_backend() {
            logs.push(format!(
                "stopped stale local backend (PID {pid}); restarting for {player_name}"
            ));
        }
    }

    // Fail fast with an actionable message if another process holds one of the backend's TCP ports.
    for port in [8443u16, 3075, 8000] {
        if tcp_port_open(port) {
            let holder = describe_port_holder(port)
                .unwrap_or_else(|| "another process".to_string());
            return Err(format!(
                "Port {port} is already in use by {holder}. Close that application (or stop any stale r1xo backend) and try again."
            ));
        }
    }

    let runner = resolve_backend_runner(client_dir).ok_or_else(|| {
        "No Python or uv runtime found for local_auth/server.py. Install uv (https://docs.astral.sh/uv/) or python3 with cryptography and try again.".to_string()
    })?;

    let backend_dir = client_dir.join("backend");
    let mut cmd = build_backend_command(&runner, &backend_dir, player_name, game_server);
    logs.push(format!(
        "starting local backend natively via {} ({})",
        runner.label(),
        runner.program().display()
    ));
    // Wire on-demand custom-game launcher when a staged server/ sits beside or inside client_dir.
    let server_script = custom_game_launcher_script(cfg!(windows));
    let mut server_launcher_candidates = Vec::new();
    if let Some(parent) = client_dir.parent() {
        server_launcher_candidates.push(parent.join("server").join(server_script));
    }
    server_launcher_candidates.push(client_dir.join("server").join(server_script));
    if let Some(launcher_path) = server_launcher_candidates.into_iter().find(|p| p.is_file()) {
        cmd.arg("--custom-game-launcher").arg(launcher_path);
    }
    if let Some(gdir) = game_dir.filter(|p| p.is_dir()) {
        cmd.arg("--custom-game-dir").arg(gdir);
        cmd.env("R1_GAME_DIR", gdir);
        cmd.env("R1MOD_GAME_DIR", gdir);
    }
    let default_log = backend_dir.join("backend.log");
    let log_file_path = backend_log_path.unwrap_or(&default_log);
    if let Some(parent) = log_file_path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    // One previous session is kept as backend.log.old; without this the file grew
    // across every launch and ended up in the support-log zip forever.
    if fs::metadata(log_file_path).map(|m| m.len() > 0).unwrap_or(false) {
        let mut old = log_file_path.as_os_str().to_os_string();
        old.push(".old");
        let _ = fs::rename(log_file_path, PathBuf::from(old));
    }
    let initial_offset = fs::metadata(log_file_path).map(|m| m.len()).unwrap_or(0);
    // Redirect stdout/stderr directly to backend.log (not an in-process pipe) so an
    // orphaned backend never stalls or hits BrokenPipeError after the launcher exits.
    let (stdout_cfg, stderr_cfg) = match OpenOptions::new()
        .create(true)
        .append(true)
        .open(log_file_path)
    {
        Ok(out_file) => match out_file.try_clone() {
            Ok(err_file) => (Stdio::from(out_file), Stdio::from(err_file)),
            Err(_) => (Stdio::from(out_file), Stdio::null()),
        },
        Err(_) => (Stdio::null(), Stdio::null()),
    };
    cmd.stdin(Stdio::null())
        .stdout(stdout_cfg)
        .stderr(stderr_cfg);
    apply_account_env(&mut cmd, client_dir);
    apply_steam_and_cef_env(&mut cmd, steam, None);
    apply_no_window(&mut cmd);

    let mut child = cmd.spawn().map_err(|e| {
        format!(
            "failed to start local backend via {} ({}): {e}",
            runner.label(),
            runner.program().display()
        )
    })?;

    if let Some(tx) = log_tx {
        tail_log_file_to_channel(
            log_file_path.to_path_buf(),
            initial_offset,
            "[backend] ",
            tx,
        );
    }

    // First-time `uv run --with cryptography` on Linux/Steam Deck may download
    // `cryptography` (or a managed Python), so allow extra startup headroom.
    let timeout_secs = match runner {
        BackendRunner::Uv(_) => 60,
        BackendRunner::BundledPython(_) | BackendRunner::SystemPython(_) => 10,
    };
    let deadline = Instant::now() + Duration::from_secs(timeout_secs);
    while Instant::now() < deadline {
        if tcp_port_open(8443) && tcp_port_open(3075) {
            logs.push("local backend ready on TCP 8443 & 3075".to_string());
            return Ok(Some(child));
        }
        if let Ok(Some(status)) = child.try_wait() {
            return Err(format!(
                "local backend ({}) exited early with {status}; check {}",
                runner.label(),
                log_file_path.display()
            ));
        }
        thread::sleep(Duration::from_millis(100));
    }

    logs.push(format!(
        "warning: local backend did not open 8443/3075 within {timeout_secs}s"
    ));
    Ok(Some(child))
}

/// Tails newly appended lines from `log_path` into `log_tx` until the receiver
/// disconnects (launcher exits). Never owns or blocks the child process's stdio.
fn tail_log_file_to_channel(
    log_path: PathBuf,
    mut offset: u64,
    prefix: &'static str,
    log_tx: mpsc::Sender<String>,
) {
    thread::spawn(move || loop {
        thread::sleep(Duration::from_millis(250));
        let Ok(mut file) = File::open(&log_path) else {
            continue;
        };
        let len = file.metadata().map(|m| m.len()).unwrap_or(0);
        if len < offset {
            offset = 0;
        }
        if len == offset {
            continue;
        }
        if file.seek(SeekFrom::Start(offset)).is_err() {
            continue;
        }
        let mut reader = BufReader::new(file);
        let mut line = String::new();
        loop {
            line.clear();
            let n = match reader.read_line(&mut line) {
                Ok(0) | Err(_) => break,
                Ok(n) => n,
            };
            // A line still being written has no newline yet: leave it for the next poll
            // instead of emitting half a line and then the other half as a second entry.
            if !line.ends_with('\n') {
                break;
            }
            offset += n as u64;
            let trimmed = line.trim_end();
            if !trimmed.is_empty()
                && log_tx
                    .send(format_backend_log_line(trimmed, prefix))
                    .is_err()
            {
                return;
            }
        }
    });
}

/// Backend events already carry `[HH:MM:SS.mmm] [LEVEL] [backend]`; prefixing them
/// again broke the launcher drawer's structured-line parser and showed the tag twice.
/// Raw output (startup errors, tracebacks) still gets the prefix.
fn format_backend_log_line(line: &str, prefix: &str) -> String {
    if is_structured_log_line(line) {
        line.to_string()
    } else {
        format!("{prefix}{line}")
    }
}

fn is_structured_log_line(line: &str) -> bool {
    let b = line.as_bytes();
    b.len() >= 23
        && b[0] == b'['
        && b[1].is_ascii_digit()
        && b[2].is_ascii_digit()
        && b[3] == b':'
        && b[4].is_ascii_digit()
        && b[5].is_ascii_digit()
        && b[6] == b':'
        && b[7].is_ascii_digit()
        && b[8].is_ascii_digit()
        && b[9] == b'.'
        && b[10].is_ascii_digit()
        && b[11].is_ascii_digit()
        && b[12].is_ascii_digit()
        && b[13] == b']'
        && b[14] == b' '
        && b[15] == b'['
        && b[21] == b']'
}

/// Applies `CREATE_NO_WINDOW` (`0x0800_0000`) on Windows so helper processes
/// never flash or linger as a background console window.
fn apply_no_window(cmd: &mut Command) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    #[cfg(not(windows))]
    {
        let _ = cmd;
    }
}

fn custom_game_launcher_script(is_windows: bool) -> &'static str {
    if is_windows {
        "start-server.ps1"
    } else {
        "start-server.sh"
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum BackendRunner {
    /// Bundled standalone Python (`python/python.exe` on Windows, `python/bin/python3` on Unix).
    BundledPython(PathBuf),
    /// Native host `uv` binary running `uv run --with cryptography python -m local_auth.server ...`.
    /// Preferred on Linux/macOS (e.g. Steam Deck) where the staged client bundle only ships
    /// Windows Python and system `python3` typically lacks `cryptography`.
    Uv(PathBuf),
    /// Fallback native host `python3` / `python`.
    SystemPython(PathBuf),
}

impl BackendRunner {
    fn program(&self) -> &Path {
        match self {
            BackendRunner::BundledPython(p)
            | BackendRunner::Uv(p)
            | BackendRunner::SystemPython(p) => p,
        }
    }

    fn label(&self) -> &'static str {
        match self {
            BackendRunner::BundledPython(_) => "bundled python",
            BackendRunner::Uv(_) => "uv",
            BackendRunner::SystemPython(_) => "system python",
        }
    }
}

fn find_bundled_python(client_dir: &Path, is_windows: bool) -> Option<PathBuf> {
    let bundled = if is_windows {
        client_dir.join("python").join("python.exe")
    } else {
        client_dir.join("python").join("bin").join("python3")
    };
    bundled.is_file().then_some(bundled)
}

fn find_uv_in_common_dirs(home: Option<&Path>, is_windows: bool) -> Option<PathBuf> {
    if is_windows {
        return None;
    }
    let mut candidates = Vec::new();
    if let Some(h) = home {
        candidates.push(h.join(".local").join("bin").join("uv"));
        candidates.push(h.join(".cargo").join("bin").join("uv"));
    }
    candidates.push(PathBuf::from("/usr/local/bin/uv"));
    candidates.push(PathBuf::from("/usr/bin/uv"));
    candidates.push(PathBuf::from("/opt/homebrew/bin/uv"));
    candidates.into_iter().find(|p| p.is_file())
}

fn find_uv_binary() -> Option<PathBuf> {
    if let Some(found) = find_on_path("uv") {
        return Some(found);
    }
    let home = env::var_os("HOME").map(PathBuf::from);
    find_uv_in_common_dirs(home.as_deref(), cfg!(windows))
}

fn find_system_python() -> Option<PathBuf> {
    for name in ["python3", "python"] {
        if let Some(found) = find_on_path(name) {
            return Some(found);
        }
    }
    None
}

fn resolve_backend_runner_with(
    client_dir: &Path,
    is_windows: bool,
    uv_bin: Option<PathBuf>,
    sys_python: Option<PathBuf>,
) -> Option<BackendRunner> {
    if let Some(bundled) = find_bundled_python(client_dir, is_windows) {
        return Some(BackendRunner::BundledPython(bundled));
    }
    if let Some(uv) = uv_bin {
        return Some(BackendRunner::Uv(uv));
    }
    sys_python.map(BackendRunner::SystemPython)
}

fn resolve_backend_runner(client_dir: &Path) -> Option<BackendRunner> {
    resolve_backend_runner_with(client_dir, cfg!(windows), find_uv_binary(), find_system_python())
}

fn build_backend_command(
    runner: &BackendRunner,
    backend_dir: &Path,
    player_name: &str,
    game_server: &str,
) -> Command {
    let mut cmd = Command::new(runner.program());
    cmd.current_dir(backend_dir);
    match runner {
        BackendRunner::BundledPython(_) => {
            cmd.args(["-E", "-s", "-m", "local_auth.server"]);
        }
        BackendRunner::Uv(_) => {
            cmd.args([
                "run",
                "--with",
                "cryptography",
                "python",
                "-m",
                "local_auth.server",
            ]);
        }
        BackendRunner::SystemPython(_) => {
            cmd.args(["-m", "local_auth.server"]);
        }
    }
    cmd.args([
        "--player",
        player_name,
        "--port",
        "8443",
        "--lobby-port",
        "3075",
        "--discovery-port",
        "3074",
        "--stun-port",
        "8000",
        "--game-server",
        game_server,
    ]);
    cmd
}

fn tcp_port_open(port: u16) -> bool {
    let addr: SocketAddr = ([127, 0, 0, 1], port).into();
    TcpStream::connect_timeout(&addr, Duration::from_millis(150)).is_ok()
}

/// Best-effort lookup of the process holding a local TCP listening port so
/// port-conflict errors name the offending PID/executable instead of failing silently.
fn describe_port_holder(port: u16) -> Option<String> {
    #[cfg(target_os = "windows")]
    {
        let mut cmd = Command::new("netstat");
        cmd.args(["-ano", "-p", "TCP"]);
        apply_no_window(&mut cmd);
        let out = cmd.output().ok()?;
        let text = String::from_utf8_lossy(&out.stdout);
        let needle = format!(":{port}");
        for line in text.lines() {
            let cols: Vec<&str> = line.split_whitespace().collect();
            if cols.len() >= 5
                && cols[0].eq_ignore_ascii_case("TCP")
                && cols[1].ends_with(&needle)
                && cols[3].eq_ignore_ascii_case("LISTENING")
            {
                let pid = cols[4];
                let mut tl = Command::new("tasklist");
                tl.args(["/FI", &format!("PID eq {pid}"), "/FO", "CSV", "/NH"]);
                apply_no_window(&mut tl);
                if let Ok(tl_out) = tl.output() {
                    let tl_text = String::from_utf8_lossy(&tl_out.stdout);
                    if let Some(first) = tl_text.lines().next() {
                        if let Some(name) = first.split(',').next() {
                            let clean = name.trim().trim_matches('"');
                            if !clean.is_empty() && !clean.starts_with("INFO:") {
                                return Some(format!("{clean} (PID {pid})"));
                            }
                        }
                    }
                }
                return Some(format!("PID {pid}"));
            }
        }
        None
    }
    #[cfg(not(target_os = "windows"))]
    {
        let out = Command::new("lsof")
            .args(["-nP", &format!("-iTCP:{port}"), "-sTCP:LISTEN", "-t"])
            .output()
            .ok()?;
        let pid = String::from_utf8_lossy(&out.stdout)
            .lines()
            .next()
            .map(str::trim)
            .filter(|s| !s.is_empty())?
            .to_string();
        Some(format!("PID {pid}"))
    }
}

/// Builds the video dvar CLI arguments (`+set r_mode`, `r_displayMode`, `r_displayRefresh`).
pub fn build_video_args(video: &VideoOptions) -> Vec<String> {
    let mut args = Vec::new();

    if let Some(res) = &video.resolution {
        if let Some((w_str, h_str)) = res.trim().split_once('x') {
            if let (Ok(w), Ok(h)) = (w_str.parse::<u32>(), h_str.parse::<u32>()) {
                if (1024..=16384).contains(&w) && (720..=16384).contains(&h) {
                    args.push("+set".to_string());
                    args.push("r_mode".to_string());
                    args.push(format!("{w}x{h}"));
                }
            }
        }
    }

    if let Some(mode) = &video.window_mode {
        let mapped = match mode.trim().to_ascii_lowercase().as_str() {
            "fullscreen" => Some("fullscreen"),
            "borderless" => Some("windowed fullscreen (no border)"),
            "windowed" => Some("windowed"),
            _ => None,
        };
        if let Some(val) = mapped {
            args.push("+set".to_string());
            args.push("r_displayMode".to_string());
            args.push(val.to_string());
        }
    }

    if let Some(hz) = video.refresh_hz {
        if (24..=500).contains(&hz) {
            args.push("+set".to_string());
            args.push("r_displayRefresh".to_string());
            args.push(format!("{hz} Hz"));
        }
    }

    args
}

/// Prepares the game directory, starts the local backend if present, and spawns
/// `codoMP_client_shipRetail.exe` natively on Windows or via Wine/Proton/Whisky/CrossOver
/// on Linux/macOS.
pub fn launch_client(opts: &ClientLaunchOptions) -> Result<LaunchOutcome, String> {
    launch_client_with_log(opts, None, None)
}

/// Same as [`launch_client`], while forwarding local backend stdout/stderr lines
/// to `log_tx` and `backend_log_path` (defaulting to `<client_dir>/backend/backend.log`).
pub fn launch_client_with_log(
    opts: &ClientLaunchOptions,
    log_tx: Option<mpsc::Sender<String>>,
    backend_log_path: Option<&Path>,
) -> Result<LaunchOutcome, String> {
    let mut logs = prepare_game_dir(&opts.game_dir, &opts.client_dir)?;
    let env_sdk = env::var("STEAM_SDK_DIR").ok();
    let steam_env = resolve_steam_env(
        &opts.steam,
        &opts.steam_app_id,
        &opts.steam_sdk_dir,
        env_sdk.as_deref(),
        &opts.client_dir,
    );
    let mut backend_child = ensure_local_backend_with_log(
        &opts.client_dir,
        Some(&opts.game_dir),
        &opts.player_name,
        &opts.game_server,
        Some(&steam_env),
        log_tx,
        backend_log_path,
        &mut logs,
    )?;
    // Re-run cacert update after backend startup so a freshly generated backend/pki/ca.pem
    // is appended to <game_dir>/cacert.pem on first launch too.
    ensure_cacert_319(&opts.game_dir, &opts.client_dir, &mut logs)?;

    let mut game_args = vec!["-q".to_string()];
    game_args.extend(build_video_args(&opts.video));
    game_args.extend(opts.extra_args.iter().cloned());

    let mut cmd = build_windows_or_wine_command(
        &opts.exe_path,
        &opts.game_dir,
        &game_args,
        opts.wine_bin.as_deref(),
        opts.wine_prefix.as_deref(),
        true,
    )?;

    let exe_name = opts
        .exe_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("codoMP_client_shipRetail.exe");

    cmd.env("R1MOD_HOME", &opts.client_dir);
    if let Some(log_dir) = backend_log_path.and_then(|p| p.parent()) {
        let _ = fs::create_dir_all(log_dir);
        cmd.env("R1MOD_LOG_DIR", log_dir);
    }
    cmd.env("R1MOD_GAME_DIR", &opts.game_dir);
    cmd.env("R1MOD_TARGET_EXE", exe_name);
    cmd.env("R1MOD_RUNTIME_UNPACK_319", "1");
    cmd.env("R1MOD_PLAYER", &opts.player_name);
    cmd.env(
        "R1MOD_VERSION",
        option_env!("R1_VERSION").unwrap_or("0.0.0-dev"),
    );
    cmd.env(
        "R1MOD_CHANNEL",
        option_env!("R1_BUILD_CHANNEL").unwrap_or("dev"),
    );

    let backend_dir = opts.client_dir.join("backend");
    if backend_dir.is_dir() {
        cmd.env("R1MOD_BACKEND_DIR", &backend_dir);
    }
    if opts.skip_intro {
        cmd.env("R1MOD_SKIP_INTRO", "1");
    } else {
        cmd.env_remove("R1MOD_SKIP_INTRO");
    }
    if let Some(master) = &opts.master {
        if !master.trim().is_empty() {
            cmd.env("R1MOD_MASTER", master.trim());
        }
    }
    apply_steam_and_cef_env(&mut cmd, Some(&steam_env), Some(opts.disable_cef));

    let mut child = cmd
        .spawn()
        .map_err(|e| format!("could not start {}: {e}", opts.exe_path.display()))?;
    logs.push(format!(
        "started client pid {} ({})",
        child.id(),
        opts.exe_path.display()
    ));

    if opts.wait {
        let status = child
            .wait()
            .map_err(|e| format!("failed waiting for client: {e}"))?;
        let code = status.code();
        logs.push(format!("client exited with {:?}", code));
        if let Some(mut backend) = backend_child.take() {
            let _ = backend.kill();
            let _ = backend.wait();
            logs.push("stopped local backend after client exit".to_string());
        }
        return Ok(LaunchOutcome {
            child: None,
            exit_code: code,
            logs,
        });
    }

    if let Some(mut backend) = backend_child.take() {
        let mut game = child;
        thread::spawn(move || {
            let _ = game.wait();
            let _ = backend.kill();
            let _ = backend.wait();
        });
        return Ok(LaunchOutcome {
            child: None,
            exit_code: None,
            logs,
        });
    }

    Ok(LaunchOutcome {
        child: Some(child),
        exit_code: None,
        logs,
    })
}

/// Launches the staged dedicated server via `start-server.ps1` (Windows) /
/// `start-server.sh` (Unix) when present so paths, config templates, security key,
/// and `+map` are prepared properly; falls back to direct `codoMP_319.exe` spawn.
pub fn launch_server(opts: &ServerLaunchOptions) -> Result<LaunchOutcome, String> {
    #[cfg(target_os = "windows")]
    {
        let ps1 = opts.server_dir.join("start-server.ps1");
        if ps1.is_file() {
            let mut cmd = Command::new("powershell.exe");
            cmd.current_dir(&opts.server_dir)
                .args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-File"])
                .arg(&ps1);
            if let Some(gdir) = opts.game_dir.as_deref().filter(|p| p.is_dir()) {
                cmd.arg("-GameDir").arg(gdir);
            }
            if let Some(master) = opts
                .master
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                cmd.arg("-Master").arg(master);
            }
            if let Some(exe) = opts.exe_name.as_deref().filter(|s| !s.is_empty()) {
                cmd.arg("-Exe").arg(exe);
            }
            cmd.args(&opts.extra_args);
            apply_no_window(&mut cmd);

            let out = cmd
                .output()
                .map_err(|e| format!("could not run {}: {e}", ps1.display()))?;
            let stdout = String::from_utf8_lossy(&out.stdout);
            let stderr = String::from_utf8_lossy(&out.stderr);
            let mut logs: Vec<String> = stdout
                .lines()
                .chain(stderr.lines())
                .map(str::trim)
                .filter(|l| !l.is_empty())
                .map(|l| format!("[server] {l}"))
                .collect();

            if !out.status.success() {
                let reason = logs
                    .iter()
                    .find(|l| !l.is_empty())
                    .cloned()
                    .unwrap_or_else(|| format!("exit code {:?}", out.status.code()));
                return Err(format!("start-server.ps1 failed: {reason}"));
            }
            if logs.is_empty() {
                logs.push(format!("started dedicated server via {}", ps1.display()));
            }
            return Ok(LaunchOutcome {
                child: None,
                exit_code: out.status.code(),
                logs,
            });
        }
    }

    #[cfg(not(target_os = "windows"))]
    {
        let sh = opts.server_dir.join("start-server.sh");
        if sh.is_file() {
            let mut cmd = Command::new("sh");
            cmd.current_dir(&opts.server_dir).arg(&sh);
            if let Some(gdir) = opts.game_dir.as_deref().filter(|p| p.is_dir()) {
                cmd.env("R1_GAME_DIR", gdir);
            }
            if let Some(master) = opts
                .master
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                cmd.env("R1_MASTER", master);
            }
            cmd.args(&opts.extra_args);
            let child = cmd
                .spawn()
                .map_err(|e| format!("could not run {}: {e}", sh.display()))?;
            let logs = vec![format!(
                "started dedicated server pid {} ({})",
                child.id(),
                sh.display()
            )];
            return Ok(LaunchOutcome {
                child: Some(child),
                exit_code: None,
                logs,
            });
        }
    }

    let exe_name = opts.exe_name.as_deref().unwrap_or("codoMP_319.exe");
    let direct = opts.server_dir.join(exe_name);
    let in_bin = opts.server_dir.join("bin").join(exe_name);
    let exe_path = if direct.is_file() {
        direct
    } else if in_bin.is_file() {
        in_bin
    } else {
        return Err(format!(
            "staged dedicated server not found in {} (checked {} and {})",
            opts.server_dir.display(),
            direct.display(),
            in_bin.display()
        ));
    };

    let mut cmd = build_windows_or_wine_command(
        &exe_path,
        &opts.server_dir,
        &opts.extra_args,
        opts.wine_bin.as_deref(),
        opts.wine_prefix.as_deref(),
        false,
    )?;

    let mut child = cmd
        .spawn()
        .map_err(|e| format!("could not start server {}: {e}", exe_path.display()))?;

    let mut logs = vec![format!(
        "started dedicated server pid {} ({})",
        child.id(),
        exe_path.display()
    )];

    if opts.wait {
        let status = child
            .wait()
            .map_err(|e| format!("failed waiting for server: {e}"))?;
        let code = status.code();
        logs.push(format!("server exited with {:?}", code));
        return Ok(LaunchOutcome {
            child: None,
            exit_code: code,
            logs,
        });
    }

    Ok(LaunchOutcome {
        child: Some(child),
        exit_code: None,
        logs,
    })
}

/// Constructs a native Windows `Command` or a Unix Wine/Proton/Whisky/CrossOver `Command`.
fn build_windows_or_wine_command(
    exe_path: &Path,
    working_dir: &Path,
    args: &[String],
    wine_bin: Option<&Path>,
    wine_prefix: Option<&Path>,
    inject_version_override: bool,
) -> Result<Command, String> {
    if cfg!(target_os = "windows") {
        let mut cmd = Command::new(exe_path);
        cmd.current_dir(working_dir).args(args);
        return Ok(cmd);
    }

    let wine = match wine_bin {
        Some(p) => p.to_path_buf(),
        None => detect_wine_binary().ok_or_else(|| {
            "Wine/Proton/Whisky/CrossOver not found; pass --wine or set R1XO_WINE".to_string()
        })?,
    };

    let mut cmd = Command::new(&wine);
    cmd.current_dir(working_dir).arg(exe_path).args(args);

    if let Some(prefix) = wine_prefix {
        cmd.env("WINEPREFIX", prefix);
    }

    if inject_version_override {
        let overrides = match env::var("WINEDLLOVERRIDES") {
            Ok(existing) if !existing.is_empty() => {
                if existing.contains("version=") {
                    existing
                } else {
                    format!("{existing};version=n,b")
                }
            }
            _ => "version=n,b".to_string(),
        };
        cmd.env("WINEDLLOVERRIDES", overrides);
    }

    Ok(cmd)
}

/// Auto-detects a Wine, Proton, Whisky, CrossOver, or GPTK binary on Unix hosts.
pub fn detect_wine_binary() -> Option<PathBuf> {
    for name in ["wine64", "wine"] {
        if let Some(p) = find_on_path(name) {
            return Some(p);
        }
    }

    let candidates: &[&str] = if cfg!(target_os = "macos") {
        &[
            "/Applications/Whisky.app/Contents/Resources/Libraries/Wine/bin/wine64",
            "/Applications/CrossOver.app/Contents/SharedSupport/CrossOver/bin/wine",
            "/opt/homebrew/bin/wine64",
            "/opt/homebrew/bin/wine",
            "/usr/local/bin/wine64",
            "/usr/local/bin/wine",
        ]
    } else {
        &["/usr/bin/wine64", "/usr/bin/wine", "/usr/local/bin/wine"]
    };

    for raw in candidates {
        let p = PathBuf::from(raw);
        if p.is_file() {
            return Some(p);
        }
    }

    // Check Steam Proton installations on Linux.
    if cfg!(target_os = "linux") {
        if let Ok(home) = env::var("HOME") {
            let steam_common = PathBuf::from(home)
                .join(".local/share/Steam/steamapps/common");
            if let Ok(entries) = fs::read_dir(steam_common) {
                for entry in entries.flatten() {
                    let name = entry.file_name();
                    if name.to_string_lossy().starts_with("Proton") {
                        let proton_wine = entry.path().join("files/bin/wine");
                        if proton_wine.is_file() {
                            return Some(proton_wine);
                        }
                    }
                }
            }
        }
    }

    None
}

fn find_on_path(bin: &str) -> Option<PathBuf> {
    let path_var = env::var_os("PATH")?;
    for dir in env::split_paths(&path_var) {
        let candidate = dir.join(bin);
        if candidate.is_file() {
            return Some(candidate);
        }
        #[cfg(target_os = "windows")]
        {
            let with_exe = dir.join(format!("{bin}.exe"));
            if with_exe.is_file() {
                return Some(with_exe);
            }
        }
    }
    None
}

/// Live running status of client and dedicated server processes.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RunningProcesses {
    pub client: bool,
    pub server: bool,
}

/// Detects whether CoDOL 3.19 client and/or dedicated server processes are currently running.
pub fn detect_running_processes() -> RunningProcesses {
    const CLIENT_NAMES: &[&str] = &["codomp_client_shipretail.exe"];
    const SERVER_NAMES: &[&str] = &["codomp_319.exe", "codomp_319_debug.exe"];

    #[cfg(target_os = "windows")]
    {
        let mut cmd = Command::new("tasklist");
        cmd.args(["/FO", "CSV", "/NH"])
            .stdin(Stdio::null())
            .stderr(Stdio::null());
        apply_no_window(&mut cmd);
        if let Ok(out) = cmd.output() {
            let text = String::from_utf8_lossy(&out.stdout).to_ascii_lowercase();
            return RunningProcesses {
                client: CLIENT_NAMES.iter().any(|t| text.contains(t)),
                server: SERVER_NAMES.iter().any(|t| text.contains(t)),
            };
        }
        RunningProcesses::default()
    }

    #[cfg(target_os = "linux")]
    {
        let mut res = RunningProcesses::default();
        if let Ok(entries) = fs::read_dir("/proc") {
            for entry in entries.flatten() {
                let name = entry.file_name();
                if !name.to_string_lossy().chars().all(|c| c.is_ascii_digit()) {
                    continue;
                }
                if let Ok(bytes) = fs::read(entry.path().join("cmdline")) {
                    let lower = String::from_utf8_lossy(&bytes).to_ascii_lowercase();
                    if CLIENT_NAMES.iter().any(|t| lower.contains(t)) {
                        res.client = true;
                    }
                    if SERVER_NAMES.iter().any(|t| lower.contains(t)) {
                        res.server = true;
                    }
                }
            }
        }
        res
    }

    #[cfg(target_os = "macos")]
    {
        if let Ok(out) = Command::new("ps")
            .args(["-ax", "-o", "args="])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
        {
            let text = String::from_utf8_lossy(&out.stdout).to_ascii_lowercase();
            return RunningProcesses {
                client: CLIENT_NAMES.iter().any(|t| text.contains(t)),
                server: SERVER_NAMES.iter().any(|t| text.contains(t)),
            };
        }
        RunningProcesses::default()
    }

    #[cfg(not(any(target_os = "windows", target_os = "linux", target_os = "macos")))]
    {
        RunningProcesses::default()
    }
}

/// Returns `true` if a CoDOL 3.19 client or dedicated server process is currently running.
///
/// Used by atomic staging/update and profile-switch operations to refuse swaps
/// while game binaries are locked.
pub fn is_client_or_server_running() -> bool {
    let r = detect_running_processes();
    r.client || r.server
}

/// Terminates running CoDOL 3.19 client processes and any local `local_auth.server`
/// backend listening on ports 8443/3075.
pub fn stop_client_processes() -> Result<Vec<String>, String> {
    let mut logs = Vec::new();
    if kill_by_image_name("codoMP_client_shipRetail.exe") {
        logs.push("Stopped CoDOL client (codoMP_client_shipRetail.exe).".to_string());
    }
    if let Some(pid) = find_backend_listener_pid() {
        if kill_by_pid(pid) {
            logs.push(format!("Stopped local backend (PID {pid})."));
        }
    }
    if logs.is_empty() {
        logs.push("No running client or local backend process found.".to_string());
    }
    Ok(logs)
}

/// Terminates running r1xo dedicated server processes (`codoMP_319.exe` / `codoMP_319_debug.exe`).
pub fn stop_server_processes() -> Result<Vec<String>, String> {
    let mut logs = Vec::new();
    for img in ["codoMP_319.exe", "codoMP_319_debug.exe"] {
        if kill_by_image_name(img) {
            logs.push(format!("Stopped dedicated server ({img})."));
        }
    }
    if logs.is_empty() {
        logs.push("No running dedicated server process found.".to_string());
    }
    Ok(logs)
}

fn kill_by_image_name(image: &str) -> bool {
    #[cfg(target_os = "windows")]
    {
        let mut cmd = Command::new("taskkill");
        cmd.args(["/F", "/IM", image])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        apply_no_window(&mut cmd);
        cmd.status().is_ok_and(|s| s.success())
    }
    #[cfg(not(target_os = "windows"))]
    {
        Command::new("pkill")
            .args(["-f", image])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    }
}

fn kill_by_pid(pid: u32) -> bool {
    #[cfg(target_os = "windows")]
    {
        let mut cmd = Command::new("taskkill");
        cmd.args(["/F", "/PID", &pid.to_string()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        apply_no_window(&mut cmd);
        cmd.status().is_ok_and(|s| s.success())
    }
    #[cfg(not(target_os = "windows"))]
    {
        Command::new("kill")
            .args(["-TERM", &pid.to_string()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    }
}

/// Terminates any lingering local Python backend listening on TCP 8443 or 3075
/// and waits briefly for the ports to release. Returns the killed PID if one was found.
pub fn stop_local_backend() -> Option<u32> {
    let pid = find_backend_listener_pid()?;
    if !kill_by_pid(pid) {
        return None;
    }
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline && (tcp_port_open(8443) || tcp_port_open(3075)) {
        thread::sleep(Duration::from_millis(50));
    }
    Some(pid)
}

/// Finds the PID of a local Python backend listening on TCP 8443 or 3075.
fn find_backend_listener_pid() -> Option<u32> {
    #[cfg(target_os = "windows")]
    {
        let mut cmd = Command::new("netstat");
        cmd.args(["-ano", "-p", "TCP"]);
        apply_no_window(&mut cmd);
        let out = cmd.output().ok()?;
        let text = String::from_utf8_lossy(&out.stdout);
        for port in [8443u16, 3075] {
            let needle = format!(":{port}");
            for line in text.lines() {
                let cols: Vec<&str> = line.split_whitespace().collect();
                if cols.len() >= 5
                    && cols[0].eq_ignore_ascii_case("TCP")
                    && cols[1].ends_with(&needle)
                    && cols[3].eq_ignore_ascii_case("LISTENING")
                {
                    if let Ok(pid) = cols[4].parse::<u32>() {
                        let mut tl = Command::new("tasklist");
                        tl.args(["/FI", &format!("PID eq {pid}"), "/FO", "CSV", "/NH"]);
                        apply_no_window(&mut tl);
                        if let Ok(tl_out) = tl.output() {
                            let tl_text = String::from_utf8_lossy(&tl_out.stdout).to_ascii_lowercase();
                            if tl_text.contains("python") {
                                return Some(pid);
                            }
                        }
                    }
                }
            }
        }
        None
    }
    #[cfg(not(target_os = "windows"))]
    {
        for port in [8443u16, 3075] {
            if let Ok(out) = Command::new("lsof")
                .args(["-nP", &format!("-iTCP:{port}"), "-sTCP:LISTEN", "-t"])
                .output()
            {
                if let Some(pid) = String::from_utf8_lossy(&out.stdout)
                    .lines()
                    .next()
                    .and_then(|s| s.trim().parse::<u32>().ok())
                {
                    return Some(pid);
                }
            }
        }
        None
    }
}

fn sha256_file_hex(path: &Path) -> std::io::Result<String> {
    let file = File::open(path)?;
    let mut reader = BufReader::with_capacity(64 * 1024, file);
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 8192];
    loop {
        let n = reader.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let digest = hasher.finalize();
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(64);
    for &b in &digest {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    Ok(out)
}

fn read_hash_file(path: &Path) -> Option<String> {
    let raw = fs::read_to_string(path).ok()?;
    let trimmed = raw.trim();
    if trimmed.len() == 64 && trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
        Some(trimmed.to_ascii_lowercase())
    } else {
        None
    }
}

fn write_hash_file(path: &Path, hex: &str) -> Result<(), String> {
    fs::write(path, format!("{hex}\r\n"))
        .map_err(|e| format!("failed to write {}: {e}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_test_dir(label: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("r1xo_launch_test_{label}_{nanos}"));
        let _ = fs::create_dir_all(&dir);
        dir
    }

    #[test]
    fn video_args_formats_valid_dvars_and_ignores_invalid() {
        let opts = VideoOptions {
            resolution: Some("1920x1080".to_string()),
            window_mode: Some("borderless".to_string()),
            refresh_hz: Some(144),
        };
        assert_eq!(
            build_video_args(&opts),
            vec![
                "+set",
                "r_mode",
                "1920x1080",
                "+set",
                "r_displayMode",
                "windowed fullscreen (no border)",
                "+set",
                "r_displayRefresh",
                "144 Hz",
            ]
        );

        let bad = VideoOptions {
            resolution: Some("640x480".to_string()),
            window_mode: Some("unknown".to_string()),
            refresh_hz: Some(999),
        };
        assert!(build_video_args(&bad).is_empty());
    }

    #[test]
    fn prepare_game_dir_creates_orig_backups_and_installs_guards() {
        let root = temp_test_dir("prep");
        let game_dir = root.join("game");
        let iips_dir = game_dir.join("IIPS");
        let client_dir = root.join("client");
        fs::create_dir_all(&iips_dir).unwrap();
        fs::create_dir_all(&client_dir).unwrap();

        fs::write(game_dir.join("dwauth.ini"), b"stock dwauth\r\n").unwrap();
        fs::write(game_dir.join("version.dll"), b"stock version dll").unwrap();
        fs::write(client_dir.join("r1-version.dll"), b"r1xo proxy dll").unwrap();

        let logs = prepare_game_dir(&game_dir, &client_dir).unwrap();
        assert!(!logs.is_empty());

        assert_eq!(
            fs::read(game_dir.join("dwauth.ini.orig")).unwrap(),
            b"stock dwauth\r\n"
        );
        assert_eq!(
            fs::read(game_dir.join("dwauth.ini")).unwrap(),
            b"127.0.0.1 3075\r\n127.0.0.1 8443\r\n0x03EA\r\n"
        );
        assert_eq!(
            fs::read(game_dir.join("version.dll.orig")).unwrap(),
            b"stock version dll"
        );
        assert_eq!(
            fs::read(game_dir.join("version.dll")).unwrap(),
            b"r1xo proxy dll"
        );
        assert_eq!(
            fs::read(iips_dir.join("version.dll")).unwrap(),
            b"r1xo proxy dll"
        );
        assert!(game_dir.join("version.dll.orig.sha256").is_file());
        assert!(game_dir.join("version.dll.sha256").is_file());

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn install_guard_refuses_tampered_backup() {
        let root = temp_test_dir("tamper");
        let game_dir = root.join("game");
        let client_dir = root.join("client");
        fs::create_dir_all(&game_dir).unwrap();
        fs::create_dir_all(&client_dir).unwrap();

        let src = client_dir.join("r1-version.dll");
        fs::write(&src, b"proxy v1").unwrap();
        fs::write(game_dir.join("version.dll"), b"stock").unwrap();

        let mut logs = Vec::new();
        install_guard(&game_dir, "version.dll", &src, &mut logs).unwrap();

        // Tamper with backup and update proxy.
        fs::write(game_dir.join("version.dll.orig"), b"tampered").unwrap();
        fs::write(&src, b"proxy v2").unwrap();

        let err = install_guard(&game_dir, "version.dll", &src, &mut logs).unwrap_err();
        assert!(err.contains("does not match recorded sha256"));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn steam_env_and_disable_cef_resolution() {
        let root = temp_test_dir("steam_env");
        let client_dir = root.join("client");
        fs::create_dir_all(&client_dir).unwrap();

        // auto without dll -> off, but the default MW3 dedicated server app id is still resolved
        let off = resolve_steam_env("auto", "", "", None, &client_dir);
        assert!(!off.enabled);
        assert_eq!(off.app_id.as_deref(), Some("42750"));
        assert_eq!(off.sdk_dir, None);

        // auto with steam_api64.dll in client_dir -> on, defaulting to 42750
        let dll = client_dir.join("steam_api64.dll");
        fs::write(&dll, b"stub").unwrap();
        let auto_default = resolve_steam_env("auto", "", "", None, &client_dir);
        assert!(auto_default.enabled);
        assert_eq!(auto_default.app_id.as_deref(), Some("42750"));

        // explicit app id still wins
        let auto_on = resolve_steam_env("auto", "480", "", None, &client_dir);
        assert!(auto_on.enabled);
        assert_eq!(auto_on.app_id.as_deref(), Some("480"));
        assert_eq!(
            auto_on.sdk_dir.as_deref(),
            Some(dll.to_string_lossy().as_ref())
        );

        // explicit "0" overrides dll presence
        let forced_off = resolve_steam_env("0", "480", "", None, &client_dir);
        assert!(!forced_off.enabled);

        // explicit "1" enables even without dll
        let empty_dir = root.join("empty");
        fs::create_dir_all(&empty_dir).unwrap();
        let forced_on = resolve_steam_env("1", "480", "", None, &empty_dir);
        assert!(forced_on.enabled);
        assert_eq!(forced_on.app_id.as_deref(), Some("480"));

        // verify Command env helper sets R1MOD_STEAM*, R1MOD_DISABLE_CEF
        let mut cmd = Command::new("dummy");
        apply_steam_and_cef_env(&mut cmd, Some(&auto_on), Some(true));
        let envs: std::collections::HashMap<_, _> = cmd
            .get_envs()
            .filter_map(|(k, v)| Some((k.to_string_lossy().into_owned(), v?.to_string_lossy().into_owned())))
            .collect();
        assert_eq!(envs.get("R1MOD_STEAM").map(String::as_str), Some("1"));
        assert_eq!(envs.get("R1MOD_STEAM_APPID").map(String::as_str), Some("480"));
        assert_eq!(envs.get("R1MOD_DISABLE_CEF").map(String::as_str), Some("1"));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn linux_skips_bundled_windows_python_exe_and_uses_shell_server_script() {
        let root = std::env::temp_dir().join(format!("r1xo-py-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let py_dir = root.join("python");
        fs::create_dir_all(&py_dir).unwrap();
        let win_py = py_dir.join("python.exe");
        fs::write(&win_py, b"MZ").unwrap();

        assert_eq!(find_bundled_python(&root, true), Some(win_py));
        assert_eq!(find_bundled_python(&root, false), None);

        let unix_bin = py_dir.join("bin");
        fs::create_dir_all(&unix_bin).unwrap();
        let unix_py = unix_bin.join("python3");
        fs::write(&unix_py, b"#!/bin/sh\n").unwrap();
        assert_eq!(find_bundled_python(&root, false), Some(unix_py));

        assert_eq!(custom_game_launcher_script(true), "start-server.ps1");
        assert_eq!(custom_game_launcher_script(false), "start-server.sh");

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn linux_prefers_native_uv_over_system_python_and_never_uses_wine() {
        let root = temp_test_dir("uv-runner");
        let client_dir = root.join("client");
        let py_dir = client_dir.join("python");
        fs::create_dir_all(&py_dir).unwrap();
        let win_py = py_dir.join("python.exe");
        fs::write(&win_py, b"MZ").unwrap();

        let fake_uv = root.join("uv");
        let fake_sys_py = root.join("python3");

        // Windows prefers bundled python.exe even when uv is present.
        assert_eq!(
            resolve_backend_runner_with(
                &client_dir,
                true,
                Some(fake_uv.clone()),
                Some(fake_sys_py.clone()),
            ),
            Some(BackendRunner::BundledPython(win_py))
        );

        // Linux skips Windows python.exe and picks native host `uv`.
        let linux_runner = resolve_backend_runner_with(
            &client_dir,
            false,
            Some(fake_uv.clone()),
            Some(fake_sys_py.clone()),
        )
        .unwrap();
        assert_eq!(linux_runner, BackendRunner::Uv(fake_uv.clone()));

        let backend_dir = client_dir.join("backend");
        let cmd = build_backend_command(&linux_runner, &backend_dir, "deckuser", "auto");
        assert_eq!(cmd.get_program(), fake_uv.as_os_str());
        let args: Vec<String> = cmd
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            &args[..6],
            [
                "run",
                "--with",
                "cryptography",
                "python",
                "-m",
                "local_auth.server"
            ]
        );
        assert!(args.contains(&"deckuser".to_string()));
        assert!(!args.iter().any(|a| a.to_ascii_lowercase().contains("wine")));

        // Falls back to system python3 when uv is unavailable.
        assert_eq!(
            resolve_backend_runner_with(&client_dir, false, None, Some(fake_sys_py.clone())),
            Some(BackendRunner::SystemPython(fake_sys_py))
        );

        // Finds ~/.local/bin/uv and ~/.cargo/bin/uv on Unix when omitted from PATH.
        let fake_home = root.join("home");
        let local_uv = fake_home.join(".local").join("bin").join("uv");
        fs::create_dir_all(local_uv.parent().unwrap()).unwrap();
        fs::write(&local_uv, b"#!/bin/sh\n").unwrap();
        assert_eq!(
            find_uv_in_common_dirs(Some(&fake_home), false),
            Some(local_uv)
        );
        assert_eq!(find_uv_in_common_dirs(Some(&fake_home), true), None);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn apply_account_env_forwards_launcher_account_and_adopt_name() {
        let root = std::env::temp_dir().join(format!("r1xo-acc-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let client_dir = root.join("client");
        fs::create_dir_all(&client_dir).unwrap();
        fs::write(
            client_dir.join("r1xo.ini"),
            "[r1xo]\nlauncher_account=31af3413829affb4\nlauncher_account_from=^:root\nplayer_name=^5root\n",
        )
        .unwrap();

        let mut cmd = Command::new("dummy");
        apply_account_env(&mut cmd, &client_dir);
        let envs: std::collections::HashMap<_, _> = cmd
            .get_envs()
            .filter_map(|(k, v)| Some((k.to_string_lossy().into_owned(), v?.to_string_lossy().into_owned())))
            .collect();
        assert_eq!(
            envs.get("R1MOD_ACCOUNT").map(String::as_str),
            Some("31af3413829affb4")
        );
        assert_eq!(
            envs.get("R1MOD_ADOPT_NAME").map(String::as_str),
            Some("^:root")
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn structured_backend_lines_are_not_duplicated_and_raw_lines_are_prefixed() {
        let structured = "[12:34:56.789] [WARN ] [backend] auth_rejected reason=\"bad request\"";
        assert_eq!(format_backend_log_line(structured, "[backend] "), structured);
        assert_eq!(
            format_backend_log_line("Traceback (most recent call last):", "[backend] "),
            "[backend] Traceback (most recent call last):"
        );
        // not a structured line: a leading tag alone, or a malformed timestamp
        assert_eq!(
            format_backend_log_line("[backend] already tagged", "[backend] "),
            "[backend] [backend] already tagged"
        );
        assert_eq!(
            format_backend_log_line("[12:34:56] [INFO ] [backend] short", "[backend] "),
            "[backend] [12:34:56] [INFO ] [backend] short"
        );
    }

    #[test]
    fn tail_thread_waits_for_complete_lines_and_formats_each_surface() {
        use std::io::Write as _;
        let root = temp_test_dir("tail");
        let path = root.join("backend.log");
        let structured = "[09:08:07.006] [WARN ] [backend] auth_rejected reason=\"bad request\"";
        // First write ends with one structured line plus the start of a raw line.
        fs::write(&path, format!("{structured}\nTraceback (most recent")).unwrap();

        let (tx, rx) = mpsc::channel();
        tail_log_file_to_channel(path.clone(), 0, "[backend] ", tx);

        let first = rx
            .recv_timeout(std::time::Duration::from_secs(2))
            .expect("structured line");
        assert_eq!(first, structured);
        // The partial line has no newline yet and must not be emitted as a line.
        assert!(rx.recv_timeout(std::time::Duration::from_millis(80)).is_err());

        let mut f = OpenOptions::new().append(true).open(&path).unwrap();
        f.write_all(b" call last):\n").unwrap();
        f.flush().unwrap();

        let second = rx
            .recv_timeout(std::time::Duration::from_secs(2))
            .expect("completed raw line");
        assert_eq!(second, "[backend] Traceback (most recent call last):");
        drop(rx);
        let _ = fs::remove_dir_all(&root);
    }
}
