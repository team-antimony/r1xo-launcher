// SPDX-License-Identifier: GPL-3.0-only
//! Native WebView (`tao` + `wry` + `rfd`) application host and JSON IPC bridge.

use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::thread;

use serde::{Deserialize, Serialize};
use tao::dpi::LogicalSize;
use tao::event::{Event, WindowEvent};
use tao::event_loop::{ControlFlow, EventLoopBuilder, EventLoopProxy};
use tao::window::{Icon, Theme as WindowTheme, WindowBuilder};
use wry::{WebContext, WebViewBuilder};

use crate::cli::CliArgs;
use crate::config::{list_profiles, profile_ini_path, LauncherPrefs, R1IniConfig};
use crate::detect::{
    autodetect_in_dir, scan_common_game_dirs, BuildRegistry, DetectionResult,
};
use crate::launch::{
    is_client_or_server_running, launch_client_with_log, launch_server, ClientLaunchOptions,
    ServerLaunchOptions, VideoOptions,
};
use crate::paths::StagingPaths;
use crate::releases::{
    discover_releases, download_launcher_update, download_verify_and_stage, evaluate_auto_update,
    fetch_master_metadata, load_cached_master_metadata, load_installed_state, verify_installed,
    Component, DiscoveryResult, DownloadProgress, InstalledComponent, InstalledState,
    MasterMetadata, ReleaseChannel, ReleaseInfo, VerificationReport,
};
use crate::theme::{Density, HexColor, ThemePack, ThemeRegistry};

const EMBEDDED_HTML: &str = include_str!("../../assets/ui/index.html");
const EMBEDDED_CSS: &str = include_str!("../../assets/ui/style.css");
const EMBEDDED_JS: &str = include_str!("../../assets/ui/app.js");
const EMBEDDED_ICON_PNG: &[u8] = include_bytes!("../../../branding/r1xo/r1xo-icon.png");

#[derive(Debug)]
enum UserEvent {
    Ipc(String),
    Bg(BgEvent),
}

#[derive(Debug)]
enum BgEvent {
    Log(String),
    DiscoveryDone(Box<DiscoveryResult>),
    MasterDone(MasterMetadata),
    Progress(DownloadProgress),
    StageDone {
        component: Component,
        result: Result<String, String>,
    },
    VerifyDone(VerificationReport),
    LaunchDone {
        ok: bool,
        close_after: bool,
        message: String,
    },
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum InMsg {
    Ready,
    PickGameDir,
    SetGameDir { path: String },
    RecheckGame,
    SelectProfile { name: String },
    CreateProfile { name: String },
    SaveConfig { patch: Box<ConfigPatch> },
    LaunchClient,
    LaunchServer,
    CheckUpdates,
    InstallRelease { component: ComponentKey },
    VerifyRelease { component: ComponentKey },
    ExportSupportLogs,
    ApplyTheme {
        id: String,
        accent_hex: Option<String>,
        rounding: Option<f32>,
        density: Option<String>,
    },
    SaveCustomTheme { id: String },
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
enum ComponentKey {
    Launcher,
    Client,
    Server,
}

impl From<ComponentKey> for Component {
    fn from(k: ComponentKey) -> Self {
        match k {
            ComponentKey::Launcher => Component::Launcher,
            ComponentKey::Client => Component::Client,
            ComponentKey::Server => Component::Server,
        }
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct ConfigPatch {
    player_name: Option<String>,
    skip_intro: Option<bool>,
    close_on_launch: Option<bool>,
    video_resolution: Option<String>,
    video_window_mode: Option<String>,
    video_refresh: Option<String>,
    game_server: Option<String>,
    game_args: Option<String>,
    master: Option<String>,
    lang: Option<String>,
    steam: Option<String>,
    steam_app_id: Option<String>,
    steam_tcls: Option<bool>,
    discord: Option<bool>,
    discord_invite: Option<bool>,
    ui_hide_unsupported: Option<bool>,
    ui_theme: Option<String>,
    client_disable_cef: Option<bool>,
    input_raw: Option<bool>,
    input_gamepad: Option<bool>,
    channel: Option<String>,
    auto_update_client: Option<bool>,
    auto_update_server: Option<bool>,
}

#[derive(Debug, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum OutMsg {
    State { data: Box<StatePayload> },
    Log { line: String },
    Progress {
        component: &'static str,
        stage: String,
        filename: String,
        downloaded: u64,
        total: Option<u64>,
    },
}

#[derive(Debug, Serialize)]
struct StatePayload {
    version: &'static str,
    channel: &'static str,
    busy: bool,
    checking_updates: bool,
    status_line: String,
    server_available: bool,
    profiles: Vec<String>,
    active_profile: String,
    config: ConfigPayload,
    prefs: PrefsPayload,
    detection: DetectionPayload,
    releases: ReleasesPayload,
    themes: Vec<ThemeSummary>,
    active_theme_css: String,
    wcag_warnings: Vec<String>,
}

#[derive(Debug, Serialize)]
struct ConfigPayload {
    player_name: String,
    game_dir: String,
    skip_intro: bool,
    close_on_launch: bool,
    video_resolution: String,
    video_window_mode: String,
    video_refresh: String,
    game_server: String,
    game_args: String,
    master: String,
    lang: String,
    steam: String,
    steam_app_id: String,
    steam_tcls: bool,
    discord: bool,
    discord_invite: bool,
    ui_hide_unsupported: bool,
    ui_theme: String,
    client_disable_cef: bool,
    input_raw: bool,
    input_gamepad: bool,
}

#[derive(Debug, Serialize)]
struct PrefsPayload {
    channel: String,
    auto_update_client: bool,
    auto_update_server: bool,
    theme_id: String,
    accent_hex: String,
    rounding: f32,
    density: &'static str,
}

#[derive(Debug, Serialize)]
struct DetectionPayload {
    status: &'static str,
    label: String,
    version: Option<String>,
    build_number: Option<u32>,
    exe_path: Option<String>,
    reason: Option<String>,
}

#[derive(Debug, Serialize)]
struct ReleasesPayload {
    launcher: ComponentRelPayload,
    client: ComponentRelPayload,
    server: ComponentRelPayload,
    master: Option<MasterPayload>,
}

#[derive(Debug, Serialize)]
struct ComponentRelPayload {
    installed_version: Option<String>,
    latest_version: Option<String>,
    latest_tag: Option<String>,
    verification_label: Option<String>,
    update_available: bool,
    verify_ok: Option<bool>,
    verify_message: Option<String>,
    error: Option<String>,
}

#[derive(Debug, Serialize)]
struct MasterPayload {
    endpoint: String,
    status: String,
    reachable_servers: usize,
    listed_servers: usize,
}

#[derive(Debug, Serialize)]
struct ThemeSummary {
    id: String,
    name: String,
}

struct LauncherState {
    cli: CliArgs,
    paths: StagingPaths,
    prefs: LauncherPrefs,
    ini: R1IniConfig,
    profiles: Vec<String>,
    active_profile: String,

    player_name: String,
    skip_intro: bool,
    close_on_launch: bool,
    video_resolution: String,
    video_window_mode: String,
    video_refresh: String,
    game_server: String,
    game_args: String,
    master: String,
    lang: String,
    steam: String,
    steam_app_id: String,
    steam_tcls: bool,
    discord: bool,
    discord_invite: bool,
    ui_hide_unsupported: bool,
    ui_theme: String,
    client_disable_cef: bool,
    input_raw: bool,
    input_gamepad: bool,

    registry: ThemeRegistry,
    theme: ThemePack,

    build_registry: BuildRegistry,
    game_dir: PathBuf,
    detection: DetectionResult,
    discovery: DiscoveryResult,
    installed: InstalledState,
    master_meta: Option<MasterMetadata>,
    client_verify: Option<VerificationReport>,
    server_verify: Option<VerificationReport>,

    busy: bool,
    checking_updates: bool,
    status_line: String,
    logs: Vec<String>,
    proxy: EventLoopProxy<UserEvent>,
}

impl LauncherState {
    fn new(cli: CliArgs, paths: StagingPaths, proxy: EventLoopProxy<UserEvent>) -> Self {
        let prefs = LauncherPrefs::load_or_default(&paths.launcher_json);
        let ini = R1IniConfig::load_or_default(&paths.ini_path);
        let profiles = list_profiles(&paths.profiles_dir);
        let active_profile = ini.profile().to_string();

        let mut registry = ThemeRegistry::new();
        let theme_errs = registry.load_dir(&paths.themes_dir);
        let mut theme = registry.get_or_default(&prefs.theme);
        apply_theme_overrides(&mut theme, &prefs);

        let build_registry = BuildRegistry::new();
        let game_dir = resolve_game_dir(&cli, &paths, &ini, &build_registry);
        let detection = autodetect_in_dir(&game_dir, &build_registry);
        let installed = load_installed_state(&paths.root);
        let master_meta = load_cached_master_metadata(&paths.root);

        let player_name = ini.player_name().to_string();
        let skip_intro = if cli.skip_intro {
            true
        } else if cli.intro {
            false
        } else {
            ini.skip_intro()
        };
        let close_on_launch = ini.close_on_launch();
        let video_resolution = ini.video_resolution().to_string();
        let video_window_mode = ini.video_window_mode().to_string();
        let video_refresh = ini.video_refresh().to_string();
        let game_server = ini.game_server().to_string();
        let game_args = ini.game_args().to_string();
        let master = cli
            .effective_master()
            .unwrap_or_else(|| ini.master().to_string());
        let lang = ini.lang().to_string();
        let steam = ini.steam().to_string();
        let steam_app_id = ini.steam_app_id().to_string();
        let steam_tcls = ini.steam_tcls();
        let discord = ini.discord();
        let discord_invite = ini.discord_invite();
        let ui_hide_unsupported = ini.ui_hide_unsupported();
        let ui_theme = ini.ui_theme().to_string();
        let client_disable_cef = ini.client_disable_cef();
        let input_raw = ini.input_raw();
        let input_gamepad = ini.input_gamepad();

        let mut logs = vec![format!(
            "r1xo launcher {} ({}) — staging: {}",
            env!("R1_VERSION"),
            env!("R1_BUILD_CHANNEL"),
            paths.root.display()
        )];
        if paths.used_fallback {
            logs.push("Note: using per-user data directory fallback (ProgramData not writable).".to_owned());
        }
        for e in theme_errs {
            logs.push(format!("Theme load warning: {e}"));
        }

        let state = Self {
            cli,
            paths,
            prefs,
            ini,
            profiles,
            active_profile,
            player_name,
            skip_intro,
            close_on_launch,
            video_resolution,
            video_window_mode,
            video_refresh,
            game_server,
            game_args,
            master,
            lang,
            steam,
            steam_app_id,
            steam_tcls,
            discord,
            discord_invite,
            ui_hide_unsupported,
            ui_theme,
            client_disable_cef,
            input_raw,
            input_gamepad,
            registry,
            theme,
            build_registry,
            game_dir,
            detection,
            discovery: DiscoveryResult::default(),
            installed,
            master_meta,
            client_verify: None,
            server_verify: None,
            busy: false,
            checking_updates: true,
            status_line: "Checking for updates...".to_owned(),
            logs,
            proxy,
        };

        state.spawn_refresh_all(true);
        state
    }

    fn push_log(&mut self, webview: &wry::WebView, line: impl Into<String>) {
        let s = line.into();
        self.status_line = s.clone();
        self.logs.push(s.clone());
        if self.logs.len() > 500 {
            let drain = self.logs.len() - 500;
            self.logs.drain(0..drain);
        }
        send_to_js(webview, &OutMsg::Log { line: s });
    }

    fn save_ini_and_prefs(&mut self, webview: &wry::WebView) {
        self.ini.set_profile(&self.active_profile);
        self.ini.set_player_name(self.player_name.trim());
        self.ini.set("game_dir", &self.game_dir.to_string_lossy());
        self.ini.set_skip_intro(self.skip_intro);
        self.ini.set_close_on_launch(self.close_on_launch);
        self.ini.set_video_resolution(&self.video_resolution);
        self.ini.set_video_window_mode(&self.video_window_mode);
        self.ini.set_video_refresh(&self.video_refresh);
        self.ini.set_game_server(self.game_server.trim());
        self.ini.set_game_args(self.game_args.trim());
        self.ini.set_master(self.master.trim());
        self.ini.set_lang(&self.lang);
        self.ini.set_steam(self.steam.trim());
        self.ini.set_steam_app_id(self.steam_app_id.trim());
        self.ini.set_steam_tcls(self.steam_tcls);
        self.ini.set_discord(self.discord);
        self.ini
            .set("discord_app_id", crate::config::DISCORD_APP_ID);
        self.ini.set_discord_invite(self.discord_invite);
        self.ini.set_ui_hide_unsupported(self.ui_hide_unsupported);
        self.ini.set_ui_theme(self.ui_theme.trim());
        self.ini.set_client_disable_cef(self.client_disable_cef);
        self.ini.set_input_raw(self.input_raw);
        self.ini.set_input_gamepad(self.input_gamepad);
        self.ini.set_theme(&self.theme.id);

        if let Err(err) = self.ini.save(&self.paths.ini_path) {
            self.push_log(webview, format!("Failed to save r1xo.ini: {err}"));
        }
        let prof_path = profile_ini_path(&self.paths.profiles_dir, &self.active_profile);
        if let Err(err) = self.ini.save(&prof_path) {
            self.push_log(
                webview,
                format!("Failed to save profile {}: {err}", self.active_profile),
            );
        }

        self.prefs.theme = self.theme.id.clone();
        self.prefs.theme_overrides.accent_hex = Some(self.theme.colors.accent.to_hex());
        self.prefs.theme_overrides.rounding = Some(self.theme.metrics.card_rounding);
        self.prefs.theme_overrides.density = Some(match self.theme.metrics.density {
            Density::Compact => "compact".to_owned(),
            Density::Comfortable => "comfortable".to_owned(),
        });
        if let Err(err) = self.prefs.save(&self.paths.launcher_json) {
            self.push_log(webview, format!("Failed to save launcher.json: {err}"));
        }
    }

    fn switch_profile(&mut self, webview: &wry::WebView, name: &str) {
        let trimmed = name.trim();
        if trimmed.is_empty() {
            return;
        }
        if is_client_or_server_running() {
            self.push_log(webview, "Cannot switch profiles while client or server is running.");
            return;
        }
        self.save_ini_and_prefs(webview);
        let path = profile_ini_path(&self.paths.profiles_dir, trimmed);
        let mut next = if path.exists() {
            R1IniConfig::load_or_default(&path)
        } else {
            self.ini.clone()
        };
        next.set_profile(trimmed);
        if let Err(err) = next.save(&self.paths.ini_path) {
            self.push_log(webview, format!("Profile switch failed: {err}"));
            return;
        }
        let _ = next.save(&path);
        self.ini = next;
        self.active_profile = trimmed.to_string();
        self.profiles = list_profiles(&self.paths.profiles_dir);
        self.player_name = self.ini.player_name().to_string();
        self.skip_intro = self.ini.skip_intro();
        self.close_on_launch = self.ini.close_on_launch();
        self.video_resolution = self.ini.video_resolution().to_string();
        self.video_window_mode = self.ini.video_window_mode().to_string();
        self.video_refresh = self.ini.video_refresh().to_string();
        self.game_server = self.ini.game_server().to_string();
        self.game_args = self.ini.game_args().to_string();
        self.master = self.ini.master().to_string();
        self.lang = self.ini.lang().to_string();
        self.steam = self.ini.steam().to_string();
        self.steam_app_id = self.ini.steam_app_id().to_string();
        self.steam_tcls = self.ini.steam_tcls();
        self.discord = self.ini.discord();
        self.discord_invite = self.ini.discord_invite();
        self.ui_hide_unsupported = self.ini.ui_hide_unsupported();
        self.ui_theme = self.ini.ui_theme().to_string();
        self.client_disable_cef = self.ini.client_disable_cef();
        self.input_raw = self.ini.input_raw();
        self.input_gamepad = self.ini.input_gamepad();
        self.push_log(webview, format!("Switched to profile '{trimmed}'."));
    }

    fn set_game_dir(&mut self, webview: &wry::WebView, dir: PathBuf) {
        self.game_dir = dir;
        self.detection = autodetect_in_dir(&self.game_dir, &self.build_registry);
        self.save_ini_and_prefs(webview);
        let msg = match &self.detection {
            DetectionResult::Verified { spec, .. } => format!(
                "Verified retail {} ({}) in {}",
                spec.version_label,
                spec.build_number,
                self.game_dir.display()
            ),
            DetectionResult::RejectedOnly { rejected } => format!(
                "Rejected unpacked/modified binary in {}: {}",
                self.game_dir.display(),
                rejected
                    .first()
                    .map(|r| r.reason.as_str())
                    .unwrap_or("unverified")
            ),
            DetectionResult::NotFound => format!(
                "No supported retail CoDOL executable found in {}",
                self.game_dir.display()
            ),
        };
        self.push_log(webview, msg);
    }

    fn spawn_refresh_all(&self, allow_auto_update: bool) {
        let proxy = self.proxy.clone();
        let manifest_url = self.cli.manifest_url.clone();
        let channel = ReleaseChannel::from_str_lossy(
            self.cli
                .channel
                .as_deref()
                .unwrap_or(&self.prefs.channel),
        );
        let master = self.master.clone();
        let staging_root = self.paths.root.clone();
        let auto_client = self.cli.effective_auto_update(self.prefs.auto_update_client);
        let auto_server = self.cli.effective_auto_update(self.prefs.auto_update_server);
        let no_auto = self.cli.no_auto_update;

        thread::spawn(move || {
            let discovery = discover_releases(manifest_url.as_deref(), channel);
            let _ = proxy.send_event(UserEvent::Bg(BgEvent::DiscoveryDone(Box::new(
                discovery.clone(),
            ))));

            let meta = fetch_master_metadata(&master, &staging_root);
            let _ = proxy.send_event(UserEvent::Bg(BgEvent::MasterDone(meta)));

            if allow_auto_update && !no_auto {
                let installed = load_installed_state(&staging_root);
                let decision =
                    evaluate_auto_update(auto_client, auto_server, no_auto, &installed, &discovery);
                if decision.update_client {
                    if let Some(rel) = discovery.client.as_ref() {
                        run_stage_job(&proxy, &staging_root, rel);
                    }
                }
                if decision.update_server {
                    if let Some(rel) = discovery.server.as_ref() {
                        run_stage_job(&proxy, &staging_root, rel);
                    }
                }
            }
        });
    }

    fn spawn_stage_component(&mut self, webview: &wry::WebView, comp: Component) {
        let release = match comp {
            Component::Launcher => self.discovery.launcher.clone(),
            Component::Client => self.discovery.client.clone(),
            Component::Server => self.discovery.server.clone(),
        };
        let Some(rel) = release else {
            self.push_log(webview, format!("No {comp} release metadata available."));
            return;
        };
        self.busy = true;
        self.push_log(webview, format!("Downloading {comp} {}...", rel.version));
        let proxy = self.proxy.clone();
        let staging_root = self.paths.root.clone();
        thread::spawn(move || {
            run_stage_job(&proxy, &staging_root, &rel);
        });
    }

    fn spawn_verify(&self, comp: Component) {
        let proxy = self.proxy.clone();
        let staging_root = self.paths.root.clone();
        thread::spawn(move || {
            let rep = verify_installed(&staging_root, comp);
            let _ = proxy.send_event(UserEvent::Bg(BgEvent::VerifyDone(rep)));
        });
    }

    fn export_support_logs(&mut self, webview: &wry::WebView) {
        let zip_path = self.paths.root.join("r1xo-support-logs.zip");
        let result = (|| -> Result<usize, String> {
            use std::io::Write;
            let file = std::fs::File::create(&zip_path)
                .map_err(|e| format!("cannot create {}: {e}", zip_path.display()))?;
            let mut zip = zip::ZipWriter::new(file);
            let opts = zip::write::SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Deflated);
            let mut count = 0usize;

            // 1. Launcher session log + environment summary
            let mut header = format!(
                "r1xo launcher {} ({})\nstaging_root: {}\ngame_dir: {}\n\n",
                env!("R1_VERSION"),
                env!("R1_BUILD_CHANNEL"),
                self.paths.root.display(),
                self.game_dir.display()
            );
            for line in &self.logs {
                header.push_str(line);
                header.push('\n');
            }
            zip.start_file("launcher.log", opts).map_err(|e| e.to_string())?;
            zip.write_all(header.as_bytes()).map_err(|e| e.to_string())?;
            count += 1;

            // 2. Redacted r1xo.ini
            if let Ok(raw_ini) = std::fs::read_to_string(&self.paths.ini_path) {
                let mut redacted = String::new();
                for line in raw_ini.lines() {
                    let lower = line.to_ascii_lowercase();
                    if lower.contains("password") || lower.contains("rcon") || lower.contains("secret") {
                        if let Some((k, _)) = line.split_once('=') {
                            redacted.push_str(k.trim_end());
                            redacted.push_str("=<redacted>\n");
                            continue;
                        }
                    }
                    redacted.push_str(line);
                    redacted.push('\n');
                }
                zip.start_file("r1xo.ini", opts).map_err(|e| e.to_string())?;
                zip.write_all(redacted.as_bytes()).map_err(|e| e.to_string())?;
                count += 1;
            }

            // 3. Backend log (if present)
            for candidate in [
                self.paths.logs_dir.join("backend.log"),
                self.paths.client_dir.join("backend").join("backend.log"),
            ] {
                if let Ok(bytes) = std::fs::read(&candidate) {
                    zip.start_file("backend.log", opts).map_err(|e| e.to_string())?;
                    zip.write_all(&bytes).map_err(|e| e.to_string())?;
                    count += 1;
                    break;
                }
            }

            // 4. Most recent server qconsole.log (if present under server/data/home/)
            let home_dir = self.paths.server_dir.join("data").join("home");
            if let Ok(entries) = std::fs::read_dir(&home_dir) {
                let mut newest: Option<(std::time::SystemTime, PathBuf)> = None;
                for ent in entries.flatten() {
                    let candidate = ent.path().join("main").join("qconsole.log");
                    if let Ok(meta) = std::fs::metadata(&candidate) {
                        if let Ok(mtime) = meta.modified() {
                            if newest.as_ref().map(|(t, _)| mtime > *t).unwrap_or(true) {
                                newest = Some((mtime, candidate));
                            }
                        }
                    }
                }
                if let Some((_, qlog)) = newest {
                    if let Ok(bytes) = std::fs::read(&qlog) {
                        zip.start_file("qconsole.log", opts).map_err(|e| e.to_string())?;
                        zip.write_all(&bytes).map_err(|e| e.to_string())?;
                        count += 1;
                    }
                }
            }

            zip.finish().map_err(|e| e.to_string())?;
            Ok(count)
        })();

        match result {
            Ok(n) => {
                self.status_line = format!("Exported {n} support log file(s) to {}", zip_path.display());
                self.push_log(webview, self.status_line.clone());
                #[cfg(target_os = "windows")]
                {
                    let _ = std::process::Command::new("explorer")
                        .arg(format!("/select,{}", zip_path.display()))
                        .spawn();
                }
                #[cfg(target_os = "linux")]
                {
                    let _ = std::process::Command::new("xdg-open")
                        .arg(&self.paths.root)
                        .spawn();
                }
            }
            Err(err) => {
                self.status_line = format!("Support log export failed: {err}");
                self.push_log(webview, self.status_line.clone());
            }
        }
    }

    fn spawn_launch_client(&mut self, webview: &wry::WebView) {
        let exe_path = match &self.detection {
            DetectionResult::Verified { selected, .. } => selected.clone(),
            _ => {
                self.push_log(
                    webview,
                    "Cannot launch: select a valid game folder with retail 3.19.26.22.",
                );
                return;
            }
        };
        self.save_ini_and_prefs(webview);
        self.busy = true;
        self.push_log(webview, "Preparing game folder and starting client...");

        let opts = ClientLaunchOptions {
            game_dir: self.game_dir.clone(),
            client_dir: self.paths.client_dir.clone(),
            exe_path,
            player_name: self.player_name.trim().to_string(),
            game_server: self.game_server.trim().to_string(),
            master: Some(self.master.trim().to_string()),
            skip_intro: self.skip_intro,
            video: VideoOptions {
                resolution: non_empty(&self.video_resolution),
                window_mode: non_empty(&self.video_window_mode),
                refresh_hz: self.video_refresh.trim().parse::<u32>().ok(),
            },
            extra_args: self
                .game_args
                .split_whitespace()
                .map(str::to_string)
                .collect(),
            wine_bin: self.cli.wine.clone(),
            wine_prefix: self.cli.wineprefix.clone(),
            steam: self.steam.trim().to_string(),
            steam_app_id: self.steam_app_id.trim().to_string(),
            steam_sdk_dir: self.ini.steam_sdk_dir().to_string(),
            disable_cef: self.client_disable_cef,
            wait: false,
        };
        let close_after = self.close_on_launch;
        let backend_log = self.paths.logs_dir.join("backend.log");
        let proxy = self.proxy.clone();
        thread::spawn(move || {
            let (log_tx, log_rx) = std::sync::mpsc::channel::<String>();
            let fwd_proxy = proxy.clone();
            thread::spawn(move || {
                while let Ok(line) = log_rx.recv() {
                    let _ = fwd_proxy.send_event(UserEvent::Bg(BgEvent::Log(line)));
                }
            });
            let res = launch_client_with_log(&opts, Some(log_tx), Some(&backend_log));
            match res {
                Ok(outcome) => {
                    for l in outcome.logs {
                        let _ = proxy.send_event(UserEvent::Bg(BgEvent::Log(l)));
                    }
                    let _ = proxy.send_event(UserEvent::Bg(BgEvent::LaunchDone {
                        ok: true,
                        close_after,
                        message: "Client started.".to_owned(),
                    }));
                }
                Err(err) => {
                    let _ = proxy.send_event(UserEvent::Bg(BgEvent::LaunchDone {
                        ok: false,
                        close_after: false,
                        message: format!("Launch failed: {err}"),
                    }));
                }
            }
        });
    }

    fn spawn_launch_server(&mut self, webview: &wry::WebView) {
        self.busy = true;
        self.push_log(webview, "Starting staged dedicated server...");
        let opts = ServerLaunchOptions {
            server_dir: self.paths.server_dir.clone(),
            exe_name: None,
            extra_args: Vec::new(),
            wine_bin: self.cli.wine.clone(),
            wine_prefix: self.cli.wineprefix.clone(),
            wait: false,
        };
        let proxy = self.proxy.clone();
        thread::spawn(move || match launch_server(&opts) {
            Ok(outcome) => {
                for l in outcome.logs {
                    let _ = proxy.send_event(UserEvent::Bg(BgEvent::Log(l)));
                }
                let _ = proxy.send_event(UserEvent::Bg(BgEvent::LaunchDone {
                    ok: true,
                    close_after: false,
                    message: "Dedicated server started.".to_owned(),
                }));
            }
            Err(err) => {
                let _ = proxy.send_event(UserEvent::Bg(BgEvent::LaunchDone {
                    ok: false,
                    close_after: false,
                    message: format!("Server launch failed: {err}"),
                }));
            }
        });
    }

    fn build_state_payload(&self) -> StatePayload {
        let server_available = self.paths.server_dir.join("codoMP_319.exe").is_file()
            || self
                .paths
                .server_dir
                .join("bin")
                .join("codoMP_319.exe")
                .is_file();

        let detection = match &self.detection {
            DetectionResult::Verified { selected, spec, .. } => DetectionPayload {
                status: "verified",
                label: format!("Verified retail {} ({})", spec.version_label, spec.build_number),
                version: Some(spec.version_label.clone()),
                build_number: Some(spec.build_number),
                exe_path: Some(selected.to_string_lossy().to_string()),
                reason: None,
            },
            DetectionResult::RejectedOnly { rejected } => DetectionPayload {
                status: "rejected",
                label: "Unpacked or modified executable rejected".to_owned(),
                version: None,
                build_number: rejected.first().and_then(|r| r.build_number),
                exe_path: rejected.first().map(|r| r.path.to_string_lossy().to_string()),
                reason: rejected.first().map(|r| r.reason.clone()),
            },
            DetectionResult::NotFound => DetectionPayload {
                status: "not_found",
                label: "No retail CoDOL executable found".to_owned(),
                version: None,
                build_number: None,
                exe_path: None,
                reason: None,
            },
        };

        let themes = self
            .registry
            .list()
            .into_iter()
            .map(|t| ThemeSummary {
                id: t.id.clone(),
                name: t.name.clone(),
            })
            .collect();

        StatePayload {
            version: env!("R1_VERSION"),
            channel: env!("R1_BUILD_CHANNEL"),
            busy: self.busy,
            checking_updates: self.checking_updates,
            status_line: self.status_line.clone(),
            server_available,
            profiles: self.profiles.clone(),
            active_profile: self.active_profile.clone(),
            config: ConfigPayload {
                player_name: self.player_name.clone(),
                game_dir: self.game_dir.to_string_lossy().to_string(),
                skip_intro: self.skip_intro,
                close_on_launch: self.close_on_launch,
                video_resolution: self.video_resolution.clone(),
                video_window_mode: self.video_window_mode.clone(),
                video_refresh: self.video_refresh.clone(),
                game_server: self.game_server.clone(),
                game_args: self.game_args.clone(),
                master: self.master.clone(),
                lang: self.lang.clone(),
                steam: self.steam.clone(),
                steam_app_id: self.steam_app_id.clone(),
                steam_tcls: self.steam_tcls,
                discord: self.discord,
                discord_invite: self.discord_invite,
                ui_hide_unsupported: self.ui_hide_unsupported,
                ui_theme: self.ui_theme.clone(),
                client_disable_cef: self.client_disable_cef,
                input_raw: self.input_raw,
                input_gamepad: self.input_gamepad,
            },
            prefs: PrefsPayload {
                channel: self.prefs.channel.clone(),
                auto_update_client: self.prefs.auto_update_client,
                auto_update_server: self.prefs.auto_update_server,
                theme_id: self.theme.id.clone(),
                accent_hex: self.theme.colors.accent.to_hex(),
                rounding: self.theme.metrics.card_rounding,
                density: match self.theme.metrics.density {
                    Density::Compact => "compact",
                    Density::Comfortable => "comfortable",
                },
            },
            detection,
            releases: ReleasesPayload {
                launcher: launcher_rel(
                    self.discovery.launcher.as_ref(),
                    self.discovery.launcher_error.as_deref(),
                ),
                client: component_rel(
                    self.installed.client.as_ref(),
                    self.discovery.client.as_ref(),
                    self.client_verify.as_ref(),
                    self.discovery.client_error.as_deref(),
                ),
                server: component_rel(
                    self.installed.server.as_ref(),
                    self.discovery.server.as_ref(),
                    self.server_verify.as_ref(),
                    self.discovery.server_error.as_deref(),
                ),
                master: self.master_meta.as_ref().map(|m| MasterPayload {
                    endpoint: m.endpoint.clone(),
                    status: m.status.clone(),
                    reachable_servers: m.reachable_servers,
                    listed_servers: m.listed_servers,
                }),
            },
            themes,
            active_theme_css: self.theme.to_css_vars(),
            wcag_warnings: self.theme.wcag_warnings(),
        }
    }

    fn emit_state(&self, webview: &wry::WebView) {
        send_to_js(
            webview,
            &OutMsg::State {
                data: Box::new(self.build_state_payload()),
            },
        );
    }

    fn handle_ipc(&mut self, webview: &wry::WebView, raw: &str) {
        let msg: InMsg = match serde_json::from_str(raw) {
            Ok(m) => m,
            Err(err) => {
                self.push_log(webview, format!("IPC parse error: {err}"));
                return;
            }
        };

        match msg {
            InMsg::Ready => {
                for line in &self.logs {
                    send_to_js(webview, &OutMsg::Log { line: line.clone() });
                }
                self.emit_state(webview);
            }
            InMsg::PickGameDir => {
                let mut dlg = rfd::FileDialog::new().set_title("Select Call of Duty: Online Folder");
                if self.game_dir.is_dir() {
                    dlg = dlg.set_directory(&self.game_dir);
                }
                if let Some(dir) = dlg.pick_folder() {
                    self.set_game_dir(webview, dir);
                }
                self.emit_state(webview);
            }
            InMsg::SetGameDir { path } => {
                let p = PathBuf::from(path.trim());
                self.set_game_dir(webview, p);
                self.emit_state(webview);
            }
            InMsg::RecheckGame => {
                self.detection = autodetect_in_dir(&self.game_dir, &self.build_registry);
                self.push_log(webview, "Re-checked retail game executable.");
                self.emit_state(webview);
            }
            InMsg::SelectProfile { name } | InMsg::CreateProfile { name } => {
                self.switch_profile(webview, &name);
                self.emit_state(webview);
            }
            InMsg::SaveConfig { patch } => {
                if let Some(v) = patch.player_name {
                    self.player_name = v;
                }
                if let Some(v) = patch.skip_intro {
                    self.skip_intro = v;
                }
                if let Some(v) = patch.close_on_launch {
                    self.close_on_launch = v;
                }
                if let Some(v) = patch.video_resolution {
                    self.video_resolution = v;
                }
                if let Some(v) = patch.video_window_mode {
                    self.video_window_mode = v;
                }
                if let Some(v) = patch.video_refresh {
                    self.video_refresh = v;
                }
                if let Some(v) = patch.game_server {
                    self.game_server = v;
                }
                if let Some(v) = patch.game_args {
                    self.game_args = v;
                }
                if let Some(v) = patch.master {
                    self.master = v;
                }
                if let Some(v) = patch.lang {
                    self.lang = v;
                }
                if let Some(v) = patch.steam {
                    self.steam = v;
                }
                if let Some(v) = patch.steam_app_id {
                    self.steam_app_id = v;
                }
                if let Some(v) = patch.steam_tcls {
                    self.steam_tcls = v;
                }
                if let Some(v) = patch.discord {
                    self.discord = v;
                }
                if let Some(v) = patch.discord_invite {
                    self.discord_invite = v;
                }
                if let Some(v) = patch.ui_hide_unsupported {
                    self.ui_hide_unsupported = v;
                }
                if let Some(v) = patch.ui_theme {
                    self.ui_theme = v;
                }
                if let Some(v) = patch.client_disable_cef {
                    self.client_disable_cef = v;
                }
                if let Some(v) = patch.input_raw {
                    self.input_raw = v;
                }
                if let Some(v) = patch.input_gamepad {
                    self.input_gamepad = v;
                }
                if let Some(v) = patch.channel {
                    self.prefs.channel = v;
                }
                if let Some(v) = patch.auto_update_client {
                    self.prefs.auto_update_client = v;
                }
                if let Some(v) = patch.auto_update_server {
                    self.prefs.auto_update_server = v;
                }
                self.save_ini_and_prefs(webview);
                self.emit_state(webview);
            }
            InMsg::LaunchClient => {
                self.spawn_launch_client(webview);
                self.emit_state(webview);
            }
            InMsg::LaunchServer => {
                self.spawn_launch_server(webview);
                self.emit_state(webview);
            }
            InMsg::CheckUpdates => {
                self.checking_updates = true;
                self.push_log(webview, "Checking releases and master metadata...");
                self.spawn_refresh_all(false);
                self.emit_state(webview);
            }
            InMsg::InstallRelease { component } => {
                self.spawn_stage_component(webview, component.into());
                self.emit_state(webview);
            }
            InMsg::VerifyRelease { component } => {
                self.spawn_verify(component.into());
            }
            InMsg::ExportSupportLogs => {
                self.export_support_logs(webview);
                self.emit_state(webview);
            }
            InMsg::ApplyTheme {
                id,
                accent_hex,
                rounding,
                density,
            } => {
                if id != self.theme.id {
                    self.theme = self.registry.get_or_default(&id);
                }
                if let Some(hex_str) = accent_hex {
                    if let Ok(hex) = HexColor::from_hex(&hex_str) {
                        self.theme.colors.accent = hex;
                        self.theme.colors.logo_accent = hex;
                        self.theme.colors.select_line = hex;
                    }
                }
                if let Some(r) = rounding {
                    self.theme.metrics.card_rounding = r.clamp(0.0, 16.0);
                    self.theme.metrics.button_rounding =
                        (self.theme.metrics.card_rounding * 0.75).max(0.0);
                    self.theme.metrics.input_rounding =
                        (self.theme.metrics.card_rounding * 0.75).max(0.0);
                }
                if let Some(d) = density {
                    self.theme.metrics.density = if d.eq_ignore_ascii_case("compact") {
                        Density::Compact
                    } else {
                        Density::Comfortable
                    };
                }
                self.save_ini_and_prefs(webview);
                self.emit_state(webview);
            }
            InMsg::SaveCustomTheme { id } => {
                let mut custom = self.theme.clone();
                let trimmed = id.trim();
                if !trimmed.is_empty() {
                    custom.id = trimmed.to_string();
                    custom.name = trimmed.to_string();
                }
                match self.registry.save_custom(&self.paths.themes_dir, custom.clone()) {
                    Ok(()) => {
                        self.theme = custom;
                        self.save_ini_and_prefs(webview);
                        self.push_log(
                            webview,
                            format!(
                                "Saved custom theme '{}.toml' to {}",
                                self.theme.id,
                                self.paths.themes_dir.display()
                            ),
                        );
                    }
                    Err(err) => {
                        self.push_log(webview, format!("Failed to save theme: {err}"));
                    }
                }
                self.emit_state(webview);
            }
        }
    }

    fn handle_bg(&mut self, webview: &wry::WebView, ev: BgEvent) -> bool {
        match ev {
            BgEvent::Log(line) => {
                self.push_log(webview, line);
                false
            }
            BgEvent::DiscoveryDone(disc) => {
                self.checking_updates = false;
                self.discovery = *disc;
                self.status_line = "Ready".to_owned();
                self.emit_state(webview);
                false
            }
            BgEvent::MasterDone(meta) => {
                self.master_meta = Some(meta);
                self.emit_state(webview);
                false
            }
            BgEvent::Progress(prog) => {
                send_to_js(
                    webview,
                    &OutMsg::Progress {
                        component: match prog.component {
                            Component::Launcher => "launcher",
                            Component::Client => "client",
                            Component::Server => "server",
                        },
                        stage: format!("{:?}", prog.stage),
                        filename: prog.filename,
                        downloaded: prog.downloaded_bytes,
                        total: prog.total_bytes,
                    },
                );
                false
            }
            BgEvent::StageDone { component, result } => {
                self.busy = false;
                self.installed = load_installed_state(&self.paths.root);
                match result {
                    Ok(msg) => self.push_log(webview, format!("{component}: {msg}")),
                    Err(err) => self.push_log(webview, format!("{component} update failed: {err}")),
                }
                self.emit_state(webview);
                false
            }
            BgEvent::VerifyDone(rep) => {
                self.push_log(webview, rep.message.clone());
                match rep.component {
                    Component::Launcher => {}
                    Component::Client => self.client_verify = Some(rep),
                    Component::Server => self.server_verify = Some(rep),
                }
                self.emit_state(webview);
                false
            }
            BgEvent::LaunchDone {
                ok,
                close_after,
                message,
            } => {
                self.busy = false;
                self.push_log(webview, message);
                self.emit_state(webview);
                ok && close_after
            }
        }
    }
}

fn launcher_rel(latest: Option<&ReleaseInfo>, error: Option<&str>) -> ComponentRelPayload {
    let installed_ver = env!("R1_VERSION");
    let update_available = latest.is_some_and(|l| l.version != installed_ver);
    ComponentRelPayload {
        installed_version: Some(installed_ver.to_owned()),
        latest_version: latest.map(|l| l.version.clone()),
        latest_tag: latest.map(|l| l.tag.clone()),
        verification_label: latest.map(|l| l.verification.label().to_owned()),
        update_available,
        verify_ok: None,
        verify_message: None,
        error: error.map(str::to_owned),
    }
}

fn component_rel(
    installed: Option<&InstalledComponent>,
    latest: Option<&ReleaseInfo>,
    verify: Option<&VerificationReport>,
    error: Option<&str>,
) -> ComponentRelPayload {
    let update_available = match (installed, latest) {
        (Some(i), Some(l)) => i.version != l.version && i.tag != l.tag,
        (None, Some(_)) => true,
        _ => false,
    };
    ComponentRelPayload {
        installed_version: installed.map(|i| i.version.clone()),
        latest_version: latest.map(|l| l.version.clone()),
        latest_tag: latest.map(|l| l.tag.clone()),
        verification_label: latest.map(|l| l.verification.label().to_owned()),
        update_available,
        verify_ok: verify.map(|v| v.ok),
        verify_message: verify.map(|v| v.message.clone()),
        error: error.map(str::to_owned),
    }
}

fn run_stage_job(proxy: &EventLoopProxy<UserEvent>, staging_root: &Path, rel: &ReleaseInfo) {
    let msg = if rel.component == Component::Launcher {
        match download_launcher_update(staging_root, rel, |prog| {
            let _ = proxy.send_event(UserEvent::Bg(BgEvent::Progress(prog)));
        }) {
            Ok(zip_path) => Ok(format!(
                "downloaded verified launcher {} to {} (extract and replace r1xo.exe when ready)",
                rel.version,
                zip_path.display()
            )),
            Err(err) => Err(err.to_string()),
        }
    } else {
        let running = is_client_or_server_running();
        let res = download_verify_and_stage(staging_root, rel, running, |prog| {
            let _ = proxy.send_event(UserEvent::Bg(BgEvent::Progress(prog)));
        });
        match res {
            Ok(inst) => Ok(format!(
                "staged {} ({}, {})",
                inst.version,
                inst.tag,
                inst.verification.label()
            )),
            Err(err) => Err(err.to_string()),
        }
    };
    let _ = proxy.send_event(UserEvent::Bg(BgEvent::StageDone {
        component: rel.component,
        result: msg,
    }));
}

fn resolve_game_dir(
    cli: &CliArgs,
    paths: &StagingPaths,
    ini: &R1IniConfig,
    registry: &BuildRegistry,
) -> PathBuf {
    if let Some(dir) = cli.effective_game_dir() {
        return dir;
    }
    if let Some(ini_dir) = ini.get("game_dir").map(str::trim).filter(|s| !s.is_empty()) {
        let candidate = PathBuf::from(ini_dir);
        if candidate.is_dir() {
            return candidate;
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(parent) = exe.parent() {
            if matches!(autodetect_in_dir(parent, registry), DetectionResult::Verified { .. }) {
                return parent.to_path_buf();
            }
        }
    }
    if let Ok(cwd) = std::env::current_dir() {
        if matches!(autodetect_in_dir(&cwd, registry), DetectionResult::Verified { .. }) {
            return cwd;
        }
    }
    if let Some(found) = scan_common_game_dirs(registry) {
        return found;
    }
    paths.client_dir.clone()
}

fn apply_theme_overrides(theme: &mut ThemePack, prefs: &LauncherPrefs) {
    if let Some(hex_str) = prefs.theme_overrides.accent_hex.as_deref() {
        if let Ok(hex) = HexColor::from_hex(hex_str) {
            theme.colors.accent = hex;
            theme.colors.logo_accent = hex;
            theme.colors.select_line = hex;
        }
    }
    if let Some(r) = prefs.theme_overrides.rounding {
        theme.metrics.card_rounding = r.clamp(0.0, 16.0);
        theme.metrics.button_rounding = (theme.metrics.card_rounding * 0.75).max(0.0);
        theme.metrics.input_rounding = (theme.metrics.card_rounding * 0.75).max(0.0);
    }
    if let Some(d) = prefs.theme_overrides.density.as_deref() {
        theme.metrics.density = if d.eq_ignore_ascii_case("compact") {
            Density::Compact
        } else {
            Density::Comfortable
        };
    }
}

fn non_empty(s: &str) -> Option<String> {
    let trimmed = s.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

fn build_embedded_html() -> String {
    let style_tag = format!("<style>\n{EMBEDDED_CSS}\n</style>");
    let script_tag = format!("<script>\n{EMBEDDED_JS}\n</script>");

    let with_css = if EMBEDDED_HTML.contains("<link rel=\"stylesheet\" href=\"style.css\">") {
        EMBEDDED_HTML.replacen("<link rel=\"stylesheet\" href=\"style.css\">", &style_tag, 1)
    } else if EMBEDDED_HTML.contains("<link rel=\"stylesheet\" href=\"style.css\" />") {
        EMBEDDED_HTML.replacen(
            "<link rel=\"stylesheet\" href=\"style.css\" />",
            &style_tag,
            1,
        )
    } else if EMBEDDED_HTML.contains("</head>") {
        EMBEDDED_HTML.replacen("</head>", &format!("{style_tag}\n</head>"), 1)
    } else {
        format!("{style_tag}\n{EMBEDDED_HTML}")
    };

    if with_css.contains("<script src=\"app.js\"></script>") {
        with_css.replacen("<script src=\"app.js\"></script>", &script_tag, 1)
    } else if with_css.contains("</body>") {
        with_css.replacen("</body>", &format!("{script_tag}\n</body>"), 1)
    } else {
        format!("{with_css}\n{script_tag}")
    }
}

fn load_window_icon() -> Option<Icon> {
    let decoder = png::Decoder::new(Cursor::new(EMBEDDED_ICON_PNG));
    let mut reader = decoder.read_info().ok()?;
    let mut buf = vec![0u8; reader.output_buffer_size()];
    let info = reader.next_frame(&mut buf).ok()?;
    let bytes = &buf[..info.buffer_size()];
    let rgba = match info.color_type {
        png::ColorType::Rgba => bytes.to_vec(),
        png::ColorType::Rgb => bytes
            .as_chunks::<3>()
            .0
            .iter()
            .flat_map(|c| [c[0], c[1], c[2], 255])
            .collect(),
        _ => return None,
    };
    Icon::from_rgba(rgba, info.width, info.height).ok()
}

fn send_to_js(webview: &wry::WebView, msg: &OutMsg) {
    if let Ok(json) = serde_json::to_string(msg) {
        let script = format!("window.__r1xoReceive && window.__r1xoReceive({json});");
        let _ = webview.evaluate_script(&script);
    }
}

pub fn run_gui(cli: CliArgs, paths: StagingPaths) -> Result<(), String> {
    let event_loop = EventLoopBuilder::<UserEvent>::with_user_event().build();
    let proxy = event_loop.create_proxy();

    let mut wb = WindowBuilder::new()
        .with_title(format!("r1xo launcher {}", env!("R1_VERSION")))
        .with_inner_size(LogicalSize::new(640.0, 620.0))
        .with_min_inner_size(LogicalSize::new(560.0, 500.0))
        .with_theme(Some(WindowTheme::Dark));
    if let Some(icon) = load_window_icon() {
        wb = wb.with_window_icon(Some(icon));
    }
    let window = wb
        .build(&event_loop)
        .map_err(|e| format!("failed to create window: {e}"))?;

    let webview_data_dir = paths.root.join("webview");
    let _ = std::fs::create_dir_all(&webview_data_dir);
    let mut web_context = WebContext::new(Some(webview_data_dir));

    let ipc_proxy = proxy.clone();
    let webview = WebViewBuilder::with_web_context(&mut web_context)
        .with_html(build_embedded_html())
        .with_background_color((13, 13, 17, 255))
        .with_ipc_handler(move |req| {
            let _ = ipc_proxy.send_event(UserEvent::Ipc(req.body().to_string()));
        })
        .build(&window)
        .map_err(|e| format!("failed to create WebView: {e}"))?;

    let mut state = LauncherState::new(cli, paths, proxy);

    event_loop.run(move |event, _, control_flow| {
        *control_flow = ControlFlow::Wait;

        match event {
            Event::WindowEvent {
                event: WindowEvent::CloseRequested,
                ..
            } => {
                *control_flow = ControlFlow::Exit;
            }
            Event::UserEvent(UserEvent::Ipc(raw)) => {
                state.handle_ipc(&webview, &raw);
            }
            Event::UserEvent(UserEvent::Bg(bg)) => {
                if state.handle_bg(&webview, bg) {
                    *control_flow = ControlFlow::Exit;
                }
            }
            _ => {}
        }
    });
}
