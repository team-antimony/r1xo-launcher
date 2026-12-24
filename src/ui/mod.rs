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
use crate::config::{
    delete_profile, list_profiles, profile_ini_path, sanitize_player_name, sanitize_profile_name,
    LauncherPrefs, R1IniConfig, ThemeOverrides,
};
use crate::detect::{
    autodetect_in_dir, scan_common_game_dirs, BuildRegistry, DetectionResult,
};
use crate::launch::{
    detect_running_processes, is_client_or_server_running, launch_client_with_log, launch_server,
    stop_client_processes, stop_server_processes, ClientLaunchOptions, RunningProcesses,
    ServerLaunchOptions, VideoOptions,
};
use crate::paths::{sanitize_user_path, StagingPaths};
use crate::process::{is_backend_likely_running, stop_local_backend_in};
use crate::releases::{
    apply_launcher_self_update, discover_releases, download_verify_and_stage, evaluate_auto_update,
    fetch_master_metadata, is_dev_build, load_cached_master_metadata, load_installed_state,
    relaunch_current_exe, verify_installed, Component, DiscoveryResult, DownloadProgress,
    InstalledComponent, InstalledState, MasterMetadata, ReleaseChannel, ReleaseInfo,
    VerificationReport,
};
use crate::runners::{
    self, LocalRunnerInventory, RunnerCatalog, RunnerKind, RunnerProgress, RunnerRelease,
};
use crate::shortcuts::{create_shortcut, ShortcutTarget};
use crate::theme::{Density, HexColor, ThemePack, ThemeRegistry};

const EMBEDDED_HTML: &str = include_str!("../../assets/ui/index.html");
const EMBEDDED_CSS: &str = include_str!("../../assets/ui/style.css");
const EMBEDDED_LOG_FORMAT_JS: &str = include_str!("../../assets/ui/log_format.js");
const EMBEDDED_JS: &str = include_str!("../../assets/ui/app.js");
const EMBEDDED_ICON_PNG: &[u8] = include_bytes!("../../assets/icon/r1xo-icon.png");

#[derive(Debug)]
enum UserEvent {
    Ipc(String),
    Bg(BgEvent),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OpKind {
    LaunchClient,
    LaunchServer,
    StopClient,
    StopServer,
    Stage,
    ExportLogs,
    Runner,
}

#[derive(Debug, Default, Clone, Copy)]
struct InFlightOps {
    launch_client: bool,
    launch_server: bool,
    stop_client: bool,
    stop_server: bool,
    stage: u32,
    export_logs: bool,
    runner: bool,
}

impl InFlightOps {
    fn is_busy(&self) -> bool {
        self.launch_client
            || self.launch_server
            || self.stop_client
            || self.stop_server
            || self.stage > 0
            || self.runner
    }

    fn clear(&mut self, kind: OpKind) {
        match kind {
            OpKind::LaunchClient => self.launch_client = false,
            OpKind::LaunchServer => self.launch_server = false,
            OpKind::StopClient => self.stop_client = false,
            OpKind::StopServer => self.stop_server = false,
            OpKind::Stage => self.stage = self.stage.saturating_sub(1),
            OpKind::ExportLogs => self.export_logs = false,
            OpKind::Runner => self.runner = false,
        }
    }
}

/// Ensures an in-flight UI operation is always cleared on the event loop even if
/// a background worker thread panics before posting its normal completion event.
struct OpGuard {
    kind: OpKind,
    proxy: EventLoopProxy<UserEvent>,
    disarmed: bool,
}

impl OpGuard {
    fn new(kind: OpKind, proxy: EventLoopProxy<UserEvent>) -> Self {
        Self {
            kind,
            proxy,
            disarmed: false,
        }
    }

    fn disarm(&mut self) {
        self.disarmed = true;
    }
}

impl Drop for OpGuard {
    fn drop(&mut self) {
        if !self.disarmed {
            let _ = self
                .proxy
                .send_event(UserEvent::Bg(BgEvent::OpAborted(self.kind)));
        }
    }
}

#[derive(Debug)]
enum BgEvent {
    Log(String),
    AutoUpdateStarted(Component, String),
    DiscoveryDone(Box<DiscoveryResult>),
    MasterDone(MasterMetadata),
    Progress(DownloadProgress),
    StageDone {
        component: Component,
        result: Result<String, String>,
        relaunch_exe: Option<PathBuf>,
    },
    VerifyDone(VerificationReport),
    LaunchDone {
        kind: OpKind,
        ok: bool,
        close_after: bool,
        message: String,
        procs: RunningProcesses,
    },
    ProcessState(RunningProcesses),
    StopDone {
        kind: OpKind,
        message: String,
        procs: RunningProcesses,
    },
    DetectDone {
        gen: u64,
        game_dir: Option<PathBuf>,
        detection: Option<DetectionResult>,
        save: bool,
        recheck_toast: bool,
        autofind_toast: bool,
    },
    ExportDone {
        zip_path: PathBuf,
        result: Result<usize, String>,
    },
    OpAborted(OpKind),
    ShutdownReady,
    ShortcutDone {
        target: ShortcutTarget,
        result: Result<PathBuf, String>,
    },
    RunnerCatalogDone {
        catalog: Box<RunnerCatalog>,
        inventory: Box<LocalRunnerInventory>,
    },
    RunnerInventoryDone(Box<LocalRunnerInventory>),
    RunnerProgress(RunnerProgress),
    RunnerOpDone {
        ok: bool,
        message: String,
        inventory: Box<LocalRunnerInventory>,
        cleared_runner_id: Option<String>,
    },
    RunnerPathPicked {
        is_prefix: bool,
        path: PathBuf,
    },
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
enum ShortcutTargetKey {
    Desktop,
    StartMenu,
}

impl From<ShortcutTargetKey> for ShortcutTarget {
    fn from(k: ShortcutTargetKey) -> Self {
        match k {
            ShortcutTargetKey::Desktop => ShortcutTarget::Desktop,
            ShortcutTargetKey::StartMenu => ShortcutTarget::StartMenu,
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
enum OpenDirTarget {
    Game,
    Staging,
    Logs,
    Prefix,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum InMsg {
    Ready,
    PickGameDir,
    SetGameDir { path: String },
    RecheckGame,
    AutoFindGame,
    OpenDir { target: OpenDirTarget },
    SelectProfile { name: String },
    CreateProfile { name: String },
    DeleteProfile { name: String },
    SaveConfig { patch: Box<ConfigPatch> },
    LaunchClient,
    LaunchServer,
    StopClient,
    StopServer,
    CheckUpdates,
    InstallRelease { component: ComponentKey },
    VerifyRelease { component: ComponentKey },
    ExportSupportLogs,
    CreateShortcut { target: ShortcutTargetKey },
    ApplyTheme {
        id: String,
        accent_hex: Option<String>,
        rounding: Option<f32>,
        density: Option<String>,
    },
    ResetTheme,
    SaveCustomTheme { id: String },
    RefreshRunners,
    InstallRunner { kind: String },
    RemoveRunner { id: String, is_dxvk: bool },
    ApplyDxvk,
    ResetPrefix,
    SaveWinePrefs { patch: Box<WinePrefsPatch> },
    PickWineBin,
    PickWinePrefix,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct WinePrefsPatch {
    runner_mode: Option<String>,
    prefer_system_wine: Option<bool>,
    custom_wine_bin: Option<String>,
    custom_prefix: Option<String>,
    enable_dxvk: Option<bool>,
    esync: Option<bool>,
    fsync: Option<bool>,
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
    show_button_labels: Option<bool>,
}

#[derive(Debug, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum OutMsg {
    State { data: Box<StatePayload> },
    Log { line: String },
    Toast { message: String, kind: &'static str },
    ExpandLog,
    Progress {
        component: &'static str,
        stage: String,
        filename: String,
        downloaded: u64,
        total: Option<u64>,
    },
    RunnerProgress {
        kind: &'static str,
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
    platform: &'static str,
    runners_supported: bool,
    busy: bool,
    checking_updates: bool,
    status_line: String,
    staging_dir: String,
    server_available: bool,
    client_running: bool,
    server_running: bool,
    profiles: Vec<String>,
    active_profile: String,
    config: ConfigPayload,
    prefs: PrefsPayload,
    detection: DetectionPayload,
    releases: ReleasesPayload,
    runners: Option<RunnersPayload>,
    themes: Vec<ThemeSummary>,
    active_theme_css: String,
    theme_dark: bool,
    has_theme_overrides: bool,
    wcag_warnings: Vec<String>,
}

#[derive(Debug, Serialize)]
struct RunnersPayload {
    checking: bool,
    runner_mode: String,
    prefer_system_wine: bool,
    custom_wine_bin: String,
    custom_prefix: String,
    default_prefix: String,
    enable_dxvk: bool,
    esync: bool,
    fsync: bool,
    active_summary: String,
    env_summary: String,
    prefix_initialized: bool,
    prefix_dxvk_version: Option<String>,
    dxvk_installed: bool,
    options: Vec<RunnerOptionPayload>,
    catalog: RunnerCatalogPayload,
}

#[derive(Debug, Serialize)]
struct RunnerOptionPayload {
    value: String,
    label: String,
}

#[derive(Debug, Serialize)]
struct RunnerCatalogPayload {
    soda: RunnerRowPayload,
    wine_proton: RunnerRowPayload,
    ge_proton: RunnerRowPayload,
    dxvk: RunnerRowPayload,
}

#[derive(Debug, Serialize)]
struct RunnerRowPayload {
    kind: &'static str,
    installed_id: Option<String>,
    installed_version: Option<String>,
    latest_id: Option<String>,
    latest_version: Option<String>,
    latest_size_bytes: u64,
    update_available: bool,
    error: Option<String>,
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
    show_button_labels: bool,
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
    disabled_reason: Option<String>,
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
    runner_catalog: RunnerCatalog,
    runner_inventory: LocalRunnerInventory,
    checking_runners: bool,

    ops: InFlightOps,
    checking_updates: bool,
    detecting_game: bool,
    detect_gen: u64,
    closing: bool,
    running: RunningProcesses,
    status_line: String,
    logs: Vec<String>,
    proxy: EventLoopProxy<UserEvent>,
}

impl LauncherState {
    fn new(cli: CliArgs, paths: StagingPaths, proxy: EventLoopProxy<UserEvent>) -> Self {
        let prefs = LauncherPrefs::load_or_default(&paths.launcher_json);
        let mut ini = R1IniConfig::load_or_default(&paths.ini_path);
        let profiles = list_profiles(&paths.profiles_dir);
        let active_profile = ini.profile().to_string();
        if ini.ensure_account(true) {
            let _ = ini.save(&paths.ini_path);
            let _ = ini.save(&profile_ini_path(&paths.profiles_dir, &active_profile));
            let _ = ini.sync_to_client_dir(&paths.client_dir);
        }

        let mut registry = ThemeRegistry::new();
        let theme_errs = registry.load_dir(&paths.themes_dir);
        let mut theme = registry.get_or_default(&prefs.theme);
        apply_theme_overrides(&mut theme, &prefs);

        let build_registry = BuildRegistry::new();
        let initial_game_dir = cli
            .effective_game_dir()
            .map(|p| sanitize_user_path(&p.to_string_lossy()))
            .filter(|p| !p.as_os_str().is_empty())
            .or_else(|| {
                ini.get("game_dir")
                    .map(sanitize_user_path)
                    .filter(|p| !p.as_os_str().is_empty())
            })
            .unwrap_or_else(|| paths.client_dir.clone());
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

        let mut state = Self {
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
            game_dir: initial_game_dir,
            detection: DetectionResult::NotFound,
            discovery: DiscoveryResult::default(),
            installed,
            master_meta,
            client_verify: None,
            server_verify: None,
            runner_catalog: RunnerCatalog::default(),
            runner_inventory: LocalRunnerInventory::default(),
            checking_runners: runners::runners_supported(),
            ops: InFlightOps::default(),
            checking_updates: true,
            detecting_game: true,
            detect_gen: 1,
            closing: false,
            running: RunningProcesses::default(),
            status_line: "Checking installation and updates...".to_owned(),
            logs,
            proxy,
        };

        state.spawn_initial_detect();
        state.spawn_refresh_all(true);
        if runners::runners_supported() {
            state.spawn_refresh_runners();
        }
        state.spawn_process_watcher();
        state
    }

    fn spawn_initial_detect(&mut self) {
        let gen = self.detect_gen;
        let cli = self.cli.clone();
        let paths = self.paths.clone();
        let ini = self.ini.clone();
        let registry = self.build_registry.clone();
        let proxy = self.proxy.clone();
        thread::spawn(move || {
            let procs = detect_running_processes();
            let _ = proxy.send_event(UserEvent::Bg(BgEvent::ProcessState(procs)));
            let dir = resolve_game_dir(&cli, &paths, &ini, &registry);
            let detection = autodetect_in_dir(&dir, &registry);
            let _ = proxy.send_event(UserEvent::Bg(BgEvent::DetectDone {
                gen,
                game_dir: Some(dir),
                detection: Some(detection),
                save: false,
                recheck_toast: false,
                autofind_toast: false,
            }));
        });
    }

    fn spawn_detect_dir(&mut self, dir: PathBuf, save: bool, recheck_toast: bool) {
        self.detect_gen = self.detect_gen.wrapping_add(1);
        let gen = self.detect_gen;
        self.detecting_game = true;
        self.game_dir = dir.clone();
        let registry = self.build_registry.clone();
        let proxy = self.proxy.clone();
        thread::spawn(move || {
            let detection = autodetect_in_dir(&dir, &registry);
            let _ = proxy.send_event(UserEvent::Bg(BgEvent::DetectDone {
                gen,
                game_dir: Some(dir),
                detection: Some(detection),
                save,
                recheck_toast,
                autofind_toast: false,
            }));
        });
    }

    fn spawn_autofind_game(&mut self) {
        self.detect_gen = self.detect_gen.wrapping_add(1);
        let gen = self.detect_gen;
        self.detecting_game = true;
        let registry = self.build_registry.clone();
        let proxy = self.proxy.clone();
        thread::spawn(move || {
            let (game_dir, detection) = match scan_common_game_dirs(&registry) {
                Some(found) => {
                    let det = autodetect_in_dir(&found, &registry);
                    (Some(found), Some(det))
                }
                None => (None, None),
            };
            let _ = proxy.send_event(UserEvent::Bg(BgEvent::DetectDone {
                gen,
                game_dir,
                detection,
                save: true,
                recheck_toast: false,
                autofind_toast: true,
            }));
        });
    }

    fn spawn_process_watcher(&self) {
        let proxy = self.proxy.clone();
        let mut last = self.running;
        thread::spawn(move || loop {
            thread::sleep(std::time::Duration::from_millis(2500));
            let cur = detect_running_processes();
            if cur != last {
                last = cur;
                if proxy
                    .send_event(UserEvent::Bg(BgEvent::ProcessState(cur)))
                    .is_err()
                {
                    break;
                }
            }
        });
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
        self.ini.ensure_account(true);

        if let Err(err) = self.ini.save(&self.paths.ini_path) {
            self.push_log(webview, format!("Failed to save r1xo.ini: {err}"));
        }
        let _ = self.ini.sync_to_client_dir(&self.paths.client_dir);
        let prof_path = profile_ini_path(&self.paths.profiles_dir, &self.active_profile);
        if let Err(err) = self.ini.save(&prof_path) {
            self.push_log(
                webview,
                format!("Failed to save profile {}: {err}", self.active_profile),
            );
        }

        self.prefs.theme = self.theme.id.clone();
        if let Err(err) = self.prefs.save(&self.paths.launcher_json) {
            self.push_log(webview, format!("Failed to save launcher.json: {err}"));
        }
    }

    fn send_toast(&self, webview: &wry::WebView, message: impl Into<String>, kind: &'static str) {
        send_to_js(
            webview,
            &OutMsg::Toast {
                message: message.into(),
                kind,
            },
        );
    }

    fn switch_profile(&mut self, webview: &wry::WebView, name: &str) {
        let safe = sanitize_profile_name(name);
        if safe.is_empty() {
            return;
        }
        if self.running.client || self.running.server {
            let msg = "Cannot switch profiles while client or server is running.";
            self.push_log(webview, msg);
            self.send_toast(webview, msg, "warn");
            return;
        }
        self.save_ini_and_prefs(webview);
        let path = profile_ini_path(&self.paths.profiles_dir, &safe);
        let mut next = if path.exists() {
            let mut loaded = R1IniConfig::load_or_default(&path);
            loaded.ensure_account(true);
            loaded
        } else {
            let mut cloned = self.ini.clone();
            cloned.reset_account_for_new_profile();
            cloned
        };
        next.set_profile(&safe);
        if let Err(err) = next.save(&self.paths.ini_path) {
            self.push_log(webview, format!("Profile switch failed: {err}"));
            return;
        }
        let _ = next.save(&path);
        let _ = next.sync_to_client_dir(&self.paths.client_dir);
        self.ini = next;
        self.active_profile = safe.clone();
        self.profiles = list_profiles(&self.paths.profiles_dir);
        self.player_name = self.ini.player_name().to_string();
        if let Some(dir_str) = self.ini.get("game_dir") {
            let candidate = sanitize_user_path(dir_str);
            if !candidate.as_os_str().is_empty() && candidate != self.game_dir {
                self.spawn_detect_dir(candidate, false, false);
            }
        }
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
        self.push_log(webview, format!("Switched to profile '{safe}'."));
        self.send_toast(webview, format!("Profile '{safe}' active"), "ok");
    }

    fn delete_custom_profile(&mut self, webview: &wry::WebView, name: &str) {
        let safe = sanitize_profile_name(name);
        if safe.eq_ignore_ascii_case("default") {
            self.send_toast(webview, "Cannot delete the default profile.", "warn");
            return;
        }
        if self.running.client || self.running.server {
            let msg = "Cannot delete profiles while client or server is running.";
            self.push_log(webview, msg);
            self.send_toast(webview, msg, "warn");
            return;
        }
        match delete_profile(&self.paths.profiles_dir, &safe) {
            Ok(true) => {
                self.profiles = list_profiles(&self.paths.profiles_dir);
                self.push_log(webview, format!("Deleted profile '{safe}'."));
                if self.active_profile == safe {
                    self.switch_profile(webview, "default");
                } else {
                    self.send_toast(webview, format!("Deleted profile '{safe}'"), "ok");
                }
            }
            Ok(false) => {
                self.send_toast(webview, format!("Profile '{safe}' not found"), "warn");
            }
            Err(err) => {
                self.push_log(webview, format!("Failed to delete profile '{safe}': {err}"));
                self.send_toast(webview, format!("Delete failed: {err}"), "bad");
            }
        }
    }

    fn apply_detected_game_dir(
        &mut self,
        webview: &wry::WebView,
        dir: PathBuf,
        detection: DetectionResult,
        save: bool,
    ) {
        self.game_dir = dir;
        self.detection = detection;
        if save {
            self.save_ini_and_prefs(webview);
        }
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
        let no_auto = self.cli.no_auto_update || (is_dev_build() && !self.cli.auto_update);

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
                        let _ = proxy.send_event(UserEvent::Bg(BgEvent::AutoUpdateStarted(
                            Component::Client,
                            rel.version.clone(),
                        )));
                        run_stage_job(&proxy, &staging_root, rel);
                    }
                }
                if decision.update_server {
                    if let Some(rel) = discovery.server.as_ref() {
                        let _ = proxy.send_event(UserEvent::Bg(BgEvent::AutoUpdateStarted(
                            Component::Server,
                            rel.version.clone(),
                        )));
                        run_stage_job(&proxy, &staging_root, rel);
                    }
                }
            }
        });
    }

    fn spawn_stage_component(&mut self, webview: &wry::WebView, comp: Component) {
        if comp == Component::Launcher && is_dev_build() {
            let msg = "Dev build: launcher auto-updater is disabled.".to_owned();
            self.push_log(webview, msg.clone());
            self.send_toast(webview, msg, "warn");
            return;
        }
        let release = match comp {
            Component::Launcher => self.discovery.launcher.clone(),
            Component::Client => self.discovery.client.clone(),
            Component::Server => self.discovery.server.clone(),
        };
        let Some(rel) = release else {
            self.push_log(webview, format!("No {comp} release metadata available."));
            return;
        };
        self.ops.stage += 1;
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
        if self.ops.export_logs {
            self.send_toast(webview, "Support log export already in progress.", "warn");
            return;
        }
        self.ops.export_logs = true;
        self.push_log(webview, "Exporting support logs...");
        let paths = self.paths.clone();
        let game_dir = self.game_dir.clone();
        let logs = self.logs.clone();
        let proxy = self.proxy.clone();
        thread::spawn(move || {
            let mut guard = OpGuard::new(OpKind::ExportLogs, proxy.clone());
            let zip_path = paths.root.join("r1xo-support-logs.zip");
            let result = build_support_logs_zip(&paths, &game_dir, &logs, &zip_path);
            guard.disarm();
            let _ = proxy.send_event(UserEvent::Bg(BgEvent::ExportDone { zip_path, result }));
        });
    }

    fn spawn_launch_client(&mut self, webview: &wry::WebView) {
        if self.ops.is_busy() {
            self.send_toast(webview, "Another task is already in progress.", "warn");
            return;
        }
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
        self.ops.launch_client = true;
        send_to_js(webview, &OutMsg::ExpandLog);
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
            wine_prefs: self.prefs.wine.clone(),
            runners_dir: Some(self.paths.runners_dir.clone()),
            default_prefix_dir: Some(self.paths.wine_prefix_dir.clone()),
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
            let mut guard = OpGuard::new(OpKind::LaunchClient, proxy.clone());
            let (log_tx, log_rx) = std::sync::mpsc::channel::<String>();
            let fwd_proxy = proxy.clone();
            thread::spawn(move || {
                while let Ok(line) = log_rx.recv() {
                    let _ = fwd_proxy.send_event(UserEvent::Bg(BgEvent::Log(line)));
                }
            });
            let res = launch_client_with_log(&opts, Some(log_tx), Some(&backend_log));
            let procs = detect_running_processes();
            guard.disarm();
            match res {
                Ok(outcome) => {
                    for l in outcome.logs {
                        let _ = proxy.send_event(UserEvent::Bg(BgEvent::Log(l)));
                    }
                    let _ = proxy.send_event(UserEvent::Bg(BgEvent::LaunchDone {
                        kind: OpKind::LaunchClient,
                        ok: true,
                        close_after,
                        message: "Client started.".to_owned(),
                        procs,
                    }));
                }
                Err(err) => {
                    let _ = proxy.send_event(UserEvent::Bg(BgEvent::LaunchDone {
                        kind: OpKind::LaunchClient,
                        ok: false,
                        close_after: false,
                        message: format!("Launch failed: {err}"),
                        procs,
                    }));
                }
            }
        });
    }

    fn spawn_launch_server(&mut self, webview: &wry::WebView) {
        if self.ops.is_busy() {
            self.send_toast(webview, "Another task is already in progress.", "warn");
            return;
        }
        self.save_ini_and_prefs(webview);
        self.ops.launch_server = true;
        send_to_js(webview, &OutMsg::ExpandLog);
        self.push_log(webview, "Starting staged dedicated server...");
        let opts = ServerLaunchOptions {
            server_dir: self.paths.server_dir.clone(),
            game_dir: self.game_dir.is_dir().then(|| self.game_dir.clone()),
            master: non_empty(&self.master),
            exe_name: None,
            extra_args: Vec::new(),
            wine_bin: self.cli.wine.clone(),
            wine_prefix: self.cli.wineprefix.clone(),
            wine_prefs: self.prefs.wine.clone(),
            runners_dir: Some(self.paths.runners_dir.clone()),
            default_prefix_dir: Some(self.paths.wine_prefix_dir.clone()),
            wait: false,
        };
        let proxy = self.proxy.clone();
        thread::spawn(move || {
            let mut guard = OpGuard::new(OpKind::LaunchServer, proxy.clone());
            let res = launch_server(&opts);
            let procs = detect_running_processes();
            guard.disarm();
            match res {
                Ok(outcome) => {
                    for l in outcome.logs {
                        let _ = proxy.send_event(UserEvent::Bg(BgEvent::Log(l)));
                    }
                    let _ = proxy.send_event(UserEvent::Bg(BgEvent::LaunchDone {
                        kind: OpKind::LaunchServer,
                        ok: true,
                        close_after: false,
                        message: "Dedicated server started.".to_owned(),
                        procs,
                    }));
                }
                Err(err) => {
                    let _ = proxy.send_event(UserEvent::Bg(BgEvent::LaunchDone {
                        kind: OpKind::LaunchServer,
                        ok: false,
                        close_after: false,
                        message: format!("Server launch failed: {err}"),
                        procs,
                    }));
                }
            }
        });
    }

    fn spawn_stop_client(&mut self, webview: &wry::WebView) {
        if self.ops.is_busy() {
            self.send_toast(webview, "Another task is already in progress.", "warn");
            return;
        }
        self.ops.stop_client = true;
        self.push_log(webview, "Stopping client and local backend...");
        let proxy = self.proxy.clone();
        thread::spawn(move || {
            let mut guard = OpGuard::new(OpKind::StopClient, proxy.clone());
            let msg = match stop_client_processes() {
                Ok(lines) => {
                    for l in &lines {
                        let _ = proxy.send_event(UserEvent::Bg(BgEvent::Log(l.clone())));
                    }
                    lines.last().cloned().unwrap_or_else(|| "Client stopped.".to_owned())
                }
                Err(err) => format!("Failed to stop client: {err}"),
            };
            let procs = detect_running_processes();
            guard.disarm();
            let _ = proxy.send_event(UserEvent::Bg(BgEvent::StopDone {
                kind: OpKind::StopClient,
                message: msg,
                procs,
            }));
        });
    }

    fn spawn_stop_server(&mut self, webview: &wry::WebView) {
        if self.ops.is_busy() {
            self.send_toast(webview, "Another task is already in progress.", "warn");
            return;
        }
        self.ops.stop_server = true;
        self.push_log(webview, "Stopping dedicated server...");
        let proxy = self.proxy.clone();
        thread::spawn(move || {
            let mut guard = OpGuard::new(OpKind::StopServer, proxy.clone());
            let msg = match stop_server_processes() {
                Ok(lines) => {
                    for l in &lines {
                        let _ = proxy.send_event(UserEvent::Bg(BgEvent::Log(l.clone())));
                    }
                    lines.last().cloned().unwrap_or_else(|| "Dedicated server stopped.".to_owned())
                }
                Err(err) => format!("Failed to stop server: {err}"),
            };
            let procs = detect_running_processes();
            guard.disarm();
            let _ = proxy.send_event(UserEvent::Bg(BgEvent::StopDone {
                kind: OpKind::StopServer,
                message: msg,
                procs,
            }));
        });
    }

    fn build_state_payload(&self) -> StatePayload {
        let server_available = self.paths.server_dir.join("codoMP_319.exe").is_file()
            || self
                .paths
                .server_dir
                .join("bin")
                .join("codoMP_319.exe")
                .is_file()
            || self.paths.server_dir.join("bin").join("codoMP_319").is_file();

        let detection = if self.detecting_game {
            DetectionPayload {
                status: "not_found",
                label: "Checking game folder...".to_owned(),
                version: None,
                build_number: None,
                exe_path: None,
                reason: None,
            }
        } else {
            match &self.detection {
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
            }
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

        let has_theme_overrides = self.prefs.theme_overrides.accent_hex.is_some()
            || self.prefs.theme_overrides.rounding.is_some()
            || self.prefs.theme_overrides.density.is_some();

        StatePayload {
            version: env!("R1_VERSION"),
            channel: env!("R1_BUILD_CHANNEL"),
            platform: runners::host_platform(),
            runners_supported: runners::runners_supported(),
            busy: self.ops.is_busy(),
            checking_updates: self.checking_updates,
            status_line: self.status_line.clone(),
            staging_dir: self.paths.root.to_string_lossy().to_string(),
            server_available,
            client_running: self.running.client,
            server_running: self.running.server,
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
                show_button_labels: self.prefs.show_button_labels,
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
            runners: runners::runners_supported().then(|| self.build_runners_payload()),
            themes,
            active_theme_css: self.theme.to_css_vars(),
            theme_dark: self.theme.dark,
            has_theme_overrides,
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

    fn handle_ipc(&mut self, window: &tao::window::Window, webview: &wry::WebView, raw: &str) {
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
                #[cfg(target_os = "macos")]
                {
                    let mut dlg = rfd::FileDialog::new().set_title("Select Call of Duty: Online Folder");
                    if self.game_dir.is_dir() {
                        dlg = dlg.set_directory(&self.game_dir);
                    }
                    if let Some(dir) = dlg.pick_folder() {
                        let clean = sanitize_user_path(&dir.to_string_lossy());
                        self.spawn_detect_dir(clean, true, false);
                    }
                    self.emit_state(webview);
                }
                #[cfg(not(target_os = "macos"))]
                {
                    let start_dir = self.game_dir.clone();
                    let registry = self.build_registry.clone();
                    let proxy = self.proxy.clone();
                    self.detect_gen = self.detect_gen.wrapping_add(1);
                    let gen = self.detect_gen;
                    thread::spawn(move || {
                        let mut dlg =
                            rfd::FileDialog::new().set_title("Select Call of Duty: Online Folder");
                        if start_dir.is_dir() {
                            dlg = dlg.set_directory(&start_dir);
                        }
                        if let Some(dir) = dlg.pick_folder() {
                            let clean = sanitize_user_path(&dir.to_string_lossy());
                            let detection = autodetect_in_dir(&clean, &registry);
                            let _ = proxy.send_event(UserEvent::Bg(BgEvent::DetectDone {
                                gen,
                                game_dir: Some(clean),
                                detection: Some(detection),
                                save: true,
                                recheck_toast: false,
                                autofind_toast: false,
                            }));
                        }
                    });
                }
            }
            InMsg::SetGameDir { path } => {
                let p = sanitize_user_path(&path);
                self.spawn_detect_dir(p, true, false);
                self.emit_state(webview);
            }
            InMsg::RecheckGame => {
                let dir = self.game_dir.clone();
                self.spawn_detect_dir(dir, false, true);
                self.emit_state(webview);
            }
            InMsg::AutoFindGame => {
                self.push_log(webview, "Scanning common locations for retail 3.19.26.22...");
                self.spawn_autofind_game();
                self.emit_state(webview);
            }
            InMsg::OpenDir { target } => {
                let dir = match target {
                    OpenDirTarget::Game => self.game_dir.clone(),
                    OpenDirTarget::Staging => self.paths.root.clone(),
                    OpenDirTarget::Logs => self.paths.logs_dir.clone(),
                    OpenDirTarget::Prefix => {
                        let p = runners::effective_prefix_dir(
                            &self.prefs.wine,
                            &self.paths.wine_prefix_dir,
                        );
                        let _ = std::fs::create_dir_all(&p);
                        p
                    }
                };
                if dir.is_dir() {
                    open_dir_in_os(&dir);
                } else {
                    self.send_toast(webview, format!("Folder does not exist: {}", dir.display()), "warn");
                }
            }
            InMsg::SelectProfile { name } | InMsg::CreateProfile { name } => {
                self.switch_profile(webview, &name);
                self.emit_state(webview);
            }
            InMsg::DeleteProfile { name } => {
                self.delete_custom_profile(webview, &name);
                self.emit_state(webview);
            }
            InMsg::SaveConfig { patch } => {
                if let Some(v) = patch.player_name {
                    self.player_name = sanitize_player_name(&v);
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
                if let Some(v) = patch.show_button_labels {
                    self.prefs.show_button_labels = v;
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
            InMsg::StopClient => {
                self.spawn_stop_client(webview);
                self.emit_state(webview);
            }
            InMsg::StopServer => {
                self.spawn_stop_server(webview);
                self.emit_state(webview);
            }
            InMsg::CheckUpdates => {
                if self.checking_updates {
                    return;
                }
                self.checking_updates = true;
                self.push_log(webview, "Checking releases and master metadata...");
                self.spawn_refresh_all(false);
                self.emit_state(webview);
            }
            InMsg::InstallRelease { component } => {
                if self.ops.is_busy() {
                    self.send_toast(webview, "Another task is already in progress.", "warn");
                    return;
                }
                self.spawn_stage_component(webview, component.into());
                self.emit_state(webview);
            }
            InMsg::VerifyRelease { component } => {
                let comp: Component = component.into();
                self.push_log(webview, format!("Verifying {comp} files..."));
                self.spawn_verify(comp);
                self.emit_state(webview);
            }
            InMsg::ExportSupportLogs => {
                self.export_support_logs(webview);
                self.emit_state(webview);
            }
            InMsg::CreateShortcut { target } => {
                let target: ShortcutTarget = target.into();
                self.push_log(webview, format!("Creating {} shortcut...", target.label()));
                let proxy = self.proxy.clone();
                thread::spawn(move || {
                    let result = create_shortcut(target);
                    let _ = proxy.send_event(UserEvent::Bg(BgEvent::ShortcutDone {
                        target,
                        result,
                    }));
                });
            }
            InMsg::ApplyTheme {
                id,
                accent_hex,
                rounding,
                density,
            } => {
                let switching_preset = id != self.theme.id;
                if switching_preset {
                    self.theme = self.registry.get_or_default(&id);
                    self.prefs.theme_overrides = ThemeOverrides::default();
                }
                if let Some(hex_str) = accent_hex {
                    if let Ok(hex) = HexColor::from_hex(&hex_str) {
                        self.theme.apply_accent(hex);
                        self.prefs.theme_overrides.accent_hex = Some(hex.to_hex());
                    }
                }
                if let Some(r) = rounding {
                    let clamped = r.clamp(0.0, 12.0);
                    self.theme.metrics.card_rounding = clamped;
                    self.theme.metrics.button_rounding = (clamped * 0.5).max(0.0);
                    self.theme.metrics.input_rounding = clamped;
                    self.prefs.theme_overrides.rounding = Some(clamped);
                }
                if let Some(d) = density {
                    let is_compact = d.eq_ignore_ascii_case("compact");
                    self.theme.metrics.density = if is_compact {
                        Density::Compact
                    } else {
                        Density::Comfortable
                    };
                    self.prefs.theme_overrides.density = Some(if is_compact {
                        "compact".to_owned()
                    } else {
                        "comfortable".to_owned()
                    });
                }
                window.set_theme(Some(if self.theme.dark {
                    WindowTheme::Dark
                } else {
                    WindowTheme::Light
                }));
                self.save_ini_and_prefs(webview);
                self.emit_state(webview);
            }
            InMsg::ResetTheme => {
                self.prefs.theme_overrides = ThemeOverrides::default();
                self.theme = self.registry.get_or_default(&self.theme.id);
                window.set_theme(Some(if self.theme.dark {
                    WindowTheme::Dark
                } else {
                    WindowTheme::Light
                }));
                self.save_ini_and_prefs(webview);
                self.send_toast(webview, format!("Reset '{}' to preset defaults", self.theme.name), "ok");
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
                    Ok(saved_id) => {
                        custom.id = saved_id.clone();
                        self.theme = custom;
                        self.prefs.theme_overrides = ThemeOverrides::default();
                        self.save_ini_and_prefs(webview);
                        self.push_log(
                            webview,
                            format!(
                                "Saved custom theme '{saved_id}.toml' to {}",
                                self.paths.themes_dir.display()
                            ),
                        );
                        self.send_toast(webview, format!("Saved theme '{saved_id}.toml'"), "ok");
                    }
                    Err(err) => {
                        self.push_log(webview, format!("Failed to save theme: {err}"));
                        self.send_toast(webview, format!("Save failed: {err}"), "bad");
                    }
                }
                self.emit_state(webview);
            }
            InMsg::RefreshRunners => {
                if !runners::runners_supported() || self.checking_runners {
                    return;
                }
                self.checking_runners = true;
                self.push_log(webview, "Refreshing Wine/Proton runner catalog...");
                self.spawn_refresh_runners();
                self.emit_state(webview);
            }
            InMsg::InstallRunner { kind } => {
                if !runners::runners_supported() {
                    return;
                }
                if self.ops.is_busy() {
                    self.send_toast(webview, "Another task is already in progress.", "warn");
                    return;
                }
                let Some(rk) = RunnerKind::from_id(&kind) else {
                    self.send_toast(webview, format!("Unknown runner kind: {kind}"), "bad");
                    return;
                };
                let Some(rel) = self.runner_catalog.get(rk).cloned() else {
                    self.send_toast(webview, "Refresh catalog first to fetch release metadata.", "warn");
                    return;
                };
                self.spawn_install_runner(webview, rel);
                self.emit_state(webview);
            }
            InMsg::RemoveRunner { id, is_dxvk } => {
                if !runners::runners_supported() {
                    return;
                }
                if self.ops.is_busy() {
                    self.send_toast(webview, "Another task is already in progress.", "warn");
                    return;
                }
                self.spawn_remove_runner(webview, id, is_dxvk);
                self.emit_state(webview);
            }
            InMsg::ApplyDxvk => {
                if !runners::runners_supported() {
                    return;
                }
                if self.ops.is_busy() {
                    self.send_toast(webview, "Another task is already in progress.", "warn");
                    return;
                }
                self.spawn_apply_dxvk(webview);
                self.emit_state(webview);
            }
            InMsg::ResetPrefix => {
                if !runners::runners_supported() {
                    return;
                }
                if self.ops.is_busy() || self.running.client || self.running.server {
                    self.send_toast(
                        webview,
                        "Stop running game/server and finish active tasks before resetting prefix.",
                        "warn",
                    );
                    return;
                }
                self.spawn_reset_prefix(webview);
                self.emit_state(webview);
            }
            InMsg::SaveWinePrefs { patch } => {
                if let Some(v) = patch.runner_mode {
                    self.prefs.wine.runner_mode = v.trim().to_string();
                }
                if let Some(v) = patch.prefer_system_wine {
                    self.prefs.wine.prefer_system_wine = v;
                }
                if let Some(v) = patch.custom_wine_bin {
                    let trimmed = v.trim().to_string();
                    self.prefs.wine.custom_wine_bin = (!trimmed.is_empty()).then_some(trimmed);
                }
                if let Some(v) = patch.custom_prefix {
                    let trimmed = v.trim().to_string();
                    self.prefs.wine.custom_prefix = (!trimmed.is_empty()).then_some(trimmed);
                }
                if let Some(v) = patch.enable_dxvk {
                    self.prefs.wine.enable_dxvk = v;
                }
                if let Some(v) = patch.esync {
                    self.prefs.wine.esync = v;
                }
                if let Some(v) = patch.fsync {
                    self.prefs.wine.fsync = v;
                }
                self.save_ini_and_prefs(webview);
                if runners::runners_supported() {
                    self.spawn_rescan_runner_inventory();
                }
                self.emit_state(webview);
            }
            InMsg::PickWineBin => {
                if !runners::runners_supported() {
                    return;
                }
                let proxy = self.proxy.clone();
                thread::spawn(move || {
                    if let Some(file) = rfd::FileDialog::new()
                        .set_title("Select Wine or Proton Executable")
                        .pick_file()
                    {
                        let _ = proxy.send_event(UserEvent::Bg(BgEvent::RunnerPathPicked {
                            is_prefix: false,
                            path: file,
                        }));
                    }
                });
            }
            InMsg::PickWinePrefix => {
                if !runners::runners_supported() {
                    return;
                }
                let start = runners::effective_prefix_dir(
                    &self.prefs.wine,
                    &self.paths.wine_prefix_dir,
                );
                let proxy = self.proxy.clone();
                thread::spawn(move || {
                    let mut dlg = rfd::FileDialog::new().set_title("Select Wine Prefix Folder");
                    if start.is_dir() {
                        dlg = dlg.set_directory(&start);
                    }
                    if let Some(dir) = dlg.pick_folder() {
                        let _ = proxy.send_event(UserEvent::Bg(BgEvent::RunnerPathPicked {
                            is_prefix: true,
                            path: dir,
                        }));
                    }
                });
            }
        }
    }

    fn handle_bg(&mut self, webview: &wry::WebView, ev: BgEvent) -> bool {
        match ev {
            BgEvent::Log(line) => {
                self.push_log(webview, line);
                false
            }
            BgEvent::AutoUpdateStarted(comp, version) => {
                self.ops.stage += 1;
                self.push_log(webview, format!("Auto-updating {comp} to {version}..."));
                self.emit_state(webview);
                false
            }
            BgEvent::DiscoveryDone(disc) => {
                self.checking_updates = false;
                self.discovery = *disc;
                if !self.ops.is_busy() && !self.detecting_game {
                    self.status_line = "Ready".to_owned();
                }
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
            BgEvent::StageDone {
                component,
                result,
                relaunch_exe,
            } => {
                self.ops.clear(OpKind::Stage);
                self.installed = load_installed_state(&self.paths.root);
                match result {
                    Ok(msg) => self.push_log(webview, format!("{component}: {msg}")),
                    Err(err) => self.push_log(webview, format!("{component} update failed: {err}")),
                }
                self.emit_state(webview);
                if let Some(exe) = relaunch_exe {
                    match relaunch_current_exe(&exe) {
                        Ok(()) => return true,
                        Err(err) => {
                            self.push_log(
                                webview,
                                format!("launcher: updated, please restart manually ({err})"),
                            );
                            self.emit_state(webview);
                        }
                    }
                }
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
                kind,
                ok,
                close_after,
                message,
                procs,
            } => {
                self.ops.clear(kind);
                self.running = procs;
                self.push_log(webview, message);
                self.emit_state(webview);
                ok && close_after
            }
            BgEvent::ProcessState(procs) => {
                if self.running != procs {
                    self.running = procs;
                    self.emit_state(webview);
                }
                false
            }
            BgEvent::StopDone {
                kind,
                message,
                procs,
            } => {
                self.ops.clear(kind);
                self.running = procs;
                self.status_line = message.clone();
                self.send_toast(webview, message, "ok");
                self.emit_state(webview);
                false
            }
            BgEvent::DetectDone {
                gen,
                game_dir,
                detection,
                save,
                recheck_toast,
                autofind_toast,
            } => {
                if gen != self.detect_gen {
                    return false;
                }
                self.detecting_game = false;
                if let (Some(dir), Some(det)) = (game_dir, detection) {
                    if recheck_toast {
                        self.game_dir = dir;
                        self.detection = det;
                        let msg = match &self.detection {
                            DetectionResult::Verified { spec, .. } => {
                                self.send_toast(
                                    webview,
                                    format!("Verified retail {}", spec.version_label),
                                    "ok",
                                );
                                format!(
                                    "Re-checked: verified retail {} ({}).",
                                    spec.version_label, spec.build_number
                                )
                            }
                            DetectionResult::RejectedOnly { .. } => {
                                self.send_toast(
                                    webview,
                                    "Executable rejected (unpacked or modified)",
                                    "bad",
                                );
                                "Re-checked: unpacked or modified executable rejected.".to_owned()
                            }
                            DetectionResult::NotFound => {
                                self.send_toast(
                                    webview,
                                    "No retail CoDOL executable found",
                                    "warn",
                                );
                                "Re-checked: no retail CoDOL executable found.".to_owned()
                            }
                        };
                        self.push_log(webview, msg);
                    } else if autofind_toast {
                        self.apply_detected_game_dir(webview, dir, det, save);
                        self.send_toast(webview, "Found retail 3.19.26.22 installation", "ok");
                    } else if save {
                        self.apply_detected_game_dir(webview, dir, det, true);
                    } else {
                        self.game_dir = dir;
                        self.detection = det;
                        if !self.checking_updates && !self.ops.is_busy() {
                            self.status_line = "Ready".to_owned();
                        }
                    }
                } else if autofind_toast {
                    self.push_log(
                        webview,
                        "Auto-detect did not find a retail 3.19.26.22 folder in common locations.",
                    );
                    self.send_toast(webview, "No retail install found automatically", "warn");
                }
                self.emit_state(webview);
                false
            }
            BgEvent::ExportDone { zip_path, result } => {
                self.ops.clear(OpKind::ExportLogs);
                match result {
                    Ok(n) => {
                        self.status_line =
                            format!("Exported {n} support log file(s) to {}", zip_path.display());
                        self.push_log(webview, self.status_line.clone());
                        self.send_toast(webview, format!("Exported {n} support log(s)"), "ok");
                        reveal_file_in_os(&zip_path, &self.paths.root);
                    }
                    Err(err) => {
                        self.status_line = format!("Support log export failed: {err}");
                        self.push_log(webview, self.status_line.clone());
                        self.send_toast(webview, format!("Export failed: {err}"), "bad");
                    }
                }
                self.emit_state(webview);
                false
            }
            BgEvent::OpAborted(kind) => {
                self.ops.clear(kind);
                self.push_log(webview, format!("Background operation ({kind:?}) terminated unexpectedly."));
                self.emit_state(webview);
                false
            }
            BgEvent::ShutdownReady => true,
            BgEvent::ShortcutDone { target, result } => {
                match result {
                    Ok(path) => {
                        let msg = format!("Created {} shortcut: {}", target.label(), path.display());
                        self.push_log(webview, msg.clone());
                        self.send_toast(webview, format!("{} shortcut created", target.label()), "ok");
                    }
                    Err(err) => {
                        let msg = format!("Failed to create {} shortcut: {err}", target.label());
                        self.push_log(webview, msg.clone());
                        self.send_toast(webview, msg, "err");
                    }
                }
                self.emit_state(webview);
                false
            }
            BgEvent::RunnerCatalogDone { catalog, inventory } => {
                self.checking_runners = false;
                self.runner_catalog = *catalog;
                self.runner_inventory = *inventory;
                self.emit_state(webview);
                false
            }
            BgEvent::RunnerInventoryDone(inv) => {
                self.runner_inventory = *inv;
                self.emit_state(webview);
                false
            }
            BgEvent::RunnerProgress(prog) => {
                send_to_js(
                    webview,
                    &OutMsg::RunnerProgress {
                        kind: prog.kind.id(),
                        stage: prog.stage.to_string(),
                        filename: prog.filename,
                        downloaded: prog.downloaded_bytes,
                        total: prog.total_bytes,
                    },
                );
                false
            }
            BgEvent::RunnerOpDone {
                ok,
                message,
                inventory,
                cleared_runner_id,
            } => {
                self.ops.clear(OpKind::Runner);
                self.runner_inventory = *inventory;
                if let Some(removed_id) = cleared_runner_id {
                    if self.prefs.wine.runner_mode == format!("managed:{removed_id}") {
                        self.prefs.wine.runner_mode = "auto".to_string();
                        self.save_ini_and_prefs(webview);
                    }
                }
                self.push_log(webview, message.clone());
                self.send_toast(webview, message, if ok { "ok" } else { "bad" });
                self.emit_state(webview);
                false
            }
            BgEvent::RunnerPathPicked { is_prefix, path } => {
                let text = path.to_string_lossy().into_owned();
                if is_prefix {
                    self.prefs.wine.custom_prefix = Some(text);
                } else {
                    self.prefs.wine.custom_wine_bin = Some(text);
                    self.prefs.wine.runner_mode = "custom".to_string();
                }
                self.save_ini_and_prefs(webview);
                self.spawn_rescan_runner_inventory();
                self.emit_state(webview);
                false
            }
        }
    }

    fn build_runners_payload(&self) -> RunnersPayload {
        let prefix = runners::effective_prefix_dir(&self.prefs.wine, &self.paths.wine_prefix_dir);
        let active_summary = match runners::resolve_linux_runner(
            self.cli.wine.as_deref(),
            &self.prefs.wine,
            &self.runner_inventory,
        ) {
            Ok(r) => format!("Active: {}", r.label()),
            Err(_) => "Active: none installed — install Soda below or select System Wine"
                .to_string(),
        };

        let mut env_parts = Vec::new();
        if let Some(sys) = &self.runner_inventory.system_wine {
            env_parts.push(format!(
                "System Wine: {}",
                sys.version.as_deref().unwrap_or("found")
            ));
        } else {
            env_parts.push("System Wine: not installed".to_string());
        }
        if let Some(ver) = &self.runner_inventory.prefix_dxvk_version {
            env_parts.push(format!("Prefix DXVK: {ver}"));
        } else if !self.runner_inventory.dxvk.is_empty() {
            env_parts.push("Prefix DXVK: ready (applies on launch)".to_string());
        } else {
            env_parts.push("Prefix DXVK: not installed".to_string());
        }
        if self.runner_inventory.umu_run.is_some() {
            env_parts.push("umu-run: available".to_string());
        } else if self.runner_inventory.steam_sniper_run.is_some() {
            env_parts.push("Steam Runtime sniper: available".to_string());
        }

        let mut options = vec![
            RunnerOptionPayload {
                value: "auto".to_string(),
                label: if self.prefs.wine.prefer_system_wine {
                    "Auto (Prefer System Wine)".to_string()
                } else {
                    "Auto (Prefer Managed / Proton)".to_string()
                },
            },
            RunnerOptionPayload {
                value: "system".to_string(),
                label: match &self.runner_inventory.system_wine {
                    Some(sys) => format!(
                        "System Wine ({})",
                        sys.version.as_deref().unwrap_or("PATH")
                    ),
                    None => "System Wine (not found)".to_string(),
                },
            },
        ];
        for m in &self.runner_inventory.managed {
            options.push(RunnerOptionPayload {
                value: format!("managed:{}", m.id),
                label: format!("{} — {}", m.kind.display_name(), m.version),
            });
        }
        for ep in &self.runner_inventory.external_protons {
            options.push(RunnerOptionPayload {
                value: format!("proton:{}", ep.script.to_string_lossy()),
                label: format!("{} ({})", ep.name, ep.source),
            });
        }
        options.push(RunnerOptionPayload {
            value: "custom".to_string(),
            label: "Custom binary path…".to_string(),
        });

        let row_for = |kind: RunnerKind| -> RunnerRowPayload {
            let latest = self.runner_catalog.get(kind);
            let error = self.runner_catalog.error(kind).map(str::to_owned);
            let (installed_id, installed_version) = if kind.is_dxvk() {
                match self.runner_inventory.dxvk.first() {
                    Some(d) => (Some(d.id.clone()), Some(d.version.clone())),
                    None => (None, None),
                }
            } else {
                match self
                    .runner_inventory
                    .managed
                    .iter()
                    .find(|m| m.kind == kind)
                {
                    Some(m) => (Some(m.id.clone()), Some(m.version.clone())),
                    None => (None, None),
                }
            };
            let update_available = match (&installed_id, latest) {
                (Some(cur), Some(lat)) => cur != &lat.id,
                (None, Some(_)) => true,
                _ => false,
            };
            RunnerRowPayload {
                kind: kind.id(),
                installed_id,
                installed_version,
                latest_id: latest.map(|l| l.id.clone()),
                latest_version: latest.map(|l| l.version.clone()),
                latest_size_bytes: latest.map(|l| l.size_bytes).unwrap_or(0),
                update_available,
                error,
            }
        };

        RunnersPayload {
            checking: self.checking_runners,
            runner_mode: self.prefs.wine.runner_mode.clone(),
            prefer_system_wine: self.prefs.wine.prefer_system_wine,
            custom_wine_bin: self.prefs.wine.custom_wine_bin.clone().unwrap_or_default(),
            custom_prefix: self.prefs.wine.custom_prefix.clone().unwrap_or_default(),
            default_prefix: prefix.to_string_lossy().into_owned(),
            enable_dxvk: self.prefs.wine.enable_dxvk,
            esync: self.prefs.wine.esync,
            fsync: self.prefs.wine.fsync,
            active_summary,
            env_summary: env_parts.join(" | "),
            prefix_initialized: self.runner_inventory.prefix_initialized,
            prefix_dxvk_version: self.runner_inventory.prefix_dxvk_version.clone(),
            dxvk_installed: !self.runner_inventory.dxvk.is_empty(),
            options,
            catalog: RunnerCatalogPayload {
                soda: row_for(RunnerKind::Soda),
                wine_proton: row_for(RunnerKind::WineProton),
                ge_proton: row_for(RunnerKind::GeProton),
                dxvk: row_for(RunnerKind::Dxvk),
            },
        }
    }

    fn spawn_refresh_runners(&self) {
        let proxy = self.proxy.clone();
        let runners_dir = self.paths.runners_dir.clone();
        let prefix = runners::effective_prefix_dir(&self.prefs.wine, &self.paths.wine_prefix_dir);
        thread::spawn(move || {
            let inv = runners::scan_local_runners(&runners_dir, &prefix);
            let _ = proxy.send_event(UserEvent::Bg(BgEvent::RunnerInventoryDone(Box::new(
                inv.clone(),
            ))));
            let cat = runners::fetch_runner_catalog();
            let inv2 = runners::scan_local_runners(&runners_dir, &prefix);
            let _ = proxy.send_event(UserEvent::Bg(BgEvent::RunnerCatalogDone {
                catalog: Box::new(cat),
                inventory: Box::new(inv2),
            }));
        });
    }

    fn spawn_rescan_runner_inventory(&self) {
        let proxy = self.proxy.clone();
        let runners_dir = self.paths.runners_dir.clone();
        let prefix = runners::effective_prefix_dir(&self.prefs.wine, &self.paths.wine_prefix_dir);
        thread::spawn(move || {
            let inv = runners::scan_local_runners(&runners_dir, &prefix);
            let _ = proxy.send_event(UserEvent::Bg(BgEvent::RunnerInventoryDone(Box::new(inv))));
        });
    }

    fn spawn_install_runner(&mut self, webview: &wry::WebView, rel: RunnerRelease) {
        self.ops.runner = true;
        self.push_log(
            webview,
            format!("Installing {} ({})...", rel.kind.display_name(), rel.version),
        );
        let proxy = self.proxy.clone();
        let runners_dir = self.paths.runners_dir.clone();
        let downloads_dir = self.paths.downloads_dir.clone();
        let prefix = runners::effective_prefix_dir(&self.prefs.wine, &self.paths.wine_prefix_dir);
        let enable_dxvk = self.prefs.wine.enable_dxvk;
        let prefs = self.prefs.wine.clone();
        let cli_wine = self.cli.wine.clone();
        thread::spawn(move || {
            let mut guard = OpGuard::new(OpKind::Runner, proxy.clone());
            let p_clone = proxy.clone();
            let res = runners::install_runner_release(&rel, &runners_dir, &downloads_dir, move |p| {
                let _ = p_clone.send_event(UserEvent::Bg(BgEvent::RunnerProgress(p)));
            });
            let inv = runners::scan_local_runners(&runners_dir, &prefix);
            let (ok, message) = match res {
                Ok(dest) => {
                    let mut msg = format!(
                        "Installed {} ({}) to {}",
                        rel.kind.display_name(),
                        rel.version,
                        dest.display()
                    );
                    if rel.kind.is_dxvk() && enable_dxvk {
                        if let Some(dxvk) = inv.dxvk.first() {
                            let wine_bin = runners::resolve_linux_runner(
                                cli_wine.as_deref(),
                                &prefs,
                                &inv,
                            )
                            .ok()
                            .and_then(|r| match r {
                                runners::ResolvedRunner::Wine { bin, .. } => Some(bin),
                                runners::ResolvedRunner::Proton { .. } => None,
                            });
                            if let Ok(n) =
                                runners::apply_dxvk_to_prefix(dxvk, &prefix, wine_bin.as_deref())
                            {
                                msg = format!(
                                    "Installed DXVK {} and applied {n} DLLs to prefix.",
                                    dxvk.version
                                );
                            }
                        }
                    }
                    (true, msg)
                }
                Err(err) => (false, format!("{} install failed: {err}", rel.kind.display_name())),
            };
            let inv_final = runners::scan_local_runners(&runners_dir, &prefix);
            guard.disarm();
            let _ = proxy.send_event(UserEvent::Bg(BgEvent::RunnerOpDone {
                ok,
                message,
                inventory: Box::new(inv_final),
                cleared_runner_id: None,
            }));
        });
    }

    fn spawn_remove_runner(&mut self, webview: &wry::WebView, id: String, is_dxvk: bool) {
        self.ops.runner = true;
        self.push_log(webview, format!("Removing runner '{id}'..."));
        let proxy = self.proxy.clone();
        let runners_dir = self.paths.runners_dir.clone();
        let prefix = runners::effective_prefix_dir(&self.prefs.wine, &self.paths.wine_prefix_dir);
        thread::spawn(move || {
            let mut guard = OpGuard::new(OpKind::Runner, proxy.clone());
            let (ok, message, cleared) = match runners::remove_installed_runner(&runners_dir, &id, is_dxvk) {
                Ok(()) => (true, format!("Removed '{id}'."), (!is_dxvk).then_some(id)),
                Err(err) => (false, format!("Failed to remove '{id}': {err}"), None),
            };
            let inv = runners::scan_local_runners(&runners_dir, &prefix);
            guard.disarm();
            let _ = proxy.send_event(UserEvent::Bg(BgEvent::RunnerOpDone {
                ok,
                message,
                inventory: Box::new(inv),
                cleared_runner_id: cleared,
            }));
        });
    }

    fn spawn_apply_dxvk(&mut self, webview: &wry::WebView) {
        self.ops.runner = true;
        self.push_log(webview, "Applying DXVK DLLs to Wine prefix...");
        let proxy = self.proxy.clone();
        let runners_dir = self.paths.runners_dir.clone();
        let prefix = runners::effective_prefix_dir(&self.prefs.wine, &self.paths.wine_prefix_dir);
        let prefs = self.prefs.wine.clone();
        let cli_wine = self.cli.wine.clone();
        thread::spawn(move || {
            let mut guard = OpGuard::new(OpKind::Runner, proxy.clone());
            let inv = runners::scan_local_runners(&runners_dir, &prefix);
            let (ok, message) = match inv.dxvk.first() {
                Some(dxvk) => {
                    let wine_bin = runners::resolve_linux_runner(cli_wine.as_deref(), &prefs, &inv)
                        .ok()
                        .and_then(|r| match r {
                            runners::ResolvedRunner::Wine { bin, .. } => Some(bin),
                            runners::ResolvedRunner::Proton { .. } => None,
                        });
                    match runners::apply_dxvk_to_prefix(dxvk, &prefix, wine_bin.as_deref()) {
                        Ok(n) => (
                            true,
                            format!(
                                "Applied DXVK {} ({n} DLLs) to {}",
                                dxvk.version,
                                prefix.display()
                            ),
                        ),
                        Err(err) => (false, format!("DXVK apply failed: {err}")),
                    }
                }
                None => (false, "No DXVK package installed yet.".to_string()),
            };
            let inv_after = runners::scan_local_runners(&runners_dir, &prefix);
            guard.disarm();
            let _ = proxy.send_event(UserEvent::Bg(BgEvent::RunnerOpDone {
                ok,
                message,
                inventory: Box::new(inv_after),
                cleared_runner_id: None,
            }));
        });
    }

    fn spawn_reset_prefix(&mut self, webview: &wry::WebView) {
        self.ops.runner = true;
        let prefix = runners::effective_prefix_dir(&self.prefs.wine, &self.paths.wine_prefix_dir);
        self.push_log(webview, format!("Resetting Wine prefix {}...", prefix.display()));
        let proxy = self.proxy.clone();
        let runners_dir = self.paths.runners_dir.clone();
        thread::spawn(move || {
            let mut guard = OpGuard::new(OpKind::Runner, proxy.clone());
            let (ok, message) = match runners::reset_prefix(&prefix) {
                Ok(()) => (
                    true,
                    format!(
                        "Reset Wine prefix {}. It will re-initialize on next launch.",
                        prefix.display()
                    ),
                ),
                Err(err) => (false, format!("Prefix reset failed: {err}")),
            };
            let inv = runners::scan_local_runners(&runners_dir, &prefix);
            guard.disarm();
            let _ = proxy.send_event(UserEvent::Bg(BgEvent::RunnerOpDone {
                ok,
                message,
                inventory: Box::new(inv),
                cleared_runner_id: None,
            }));
        });
    }
}

fn launcher_rel(latest: Option<&ReleaseInfo>, error: Option<&str>) -> ComponentRelPayload {
    let installed_ver = env!("R1_VERSION");
    let installed_git = env!("R1_GIT");
    let dev = is_dev_build();
    let update_available = !dev
        && latest.is_some_and(|l| {
            l.version != installed_ver && l.tag != installed_ver && l.version != installed_git
        });
    ComponentRelPayload {
        installed_version: Some(installed_ver.to_owned()),
        latest_version: latest.map(|l| l.version.clone()),
        latest_tag: latest.map(|l| l.tag.clone()),
        verification_label: latest.map(|l| l.verification.label().to_owned()),
        update_available,
        verify_ok: None,
        verify_message: None,
        error: error.map(str::to_owned),
        disabled_reason: dev.then(|| "Dev build: launcher auto-updater is disabled".to_owned()),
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
        disabled_reason: None,
    }
}

fn build_support_logs_zip(
    paths: &StagingPaths,
    game_dir: &Path,
    logs: &[String],
    zip_path: &Path,
) -> Result<usize, String> {
    use std::io::Write;
    let file = std::fs::File::create(zip_path)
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
        paths.root.display(),
        game_dir.display()
    );
    for line in logs {
        header.push_str(line);
        header.push('\n');
    }
    zip.start_file("launcher.log", opts)
        .map_err(|e| e.to_string())?;
    zip.write_all(header.as_bytes())
        .map_err(|e| e.to_string())?;
    count += 1;

    // 2. Redacted r1xo.ini
    if let Ok(raw_ini) = std::fs::read_to_string(&paths.ini_path) {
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
        zip.start_file("r1xo.ini", opts)
            .map_err(|e| e.to_string())?;
        zip.write_all(redacted.as_bytes())
            .map_err(|e| e.to_string())?;
        count += 1;
    }

    // 3. Backend log (if present)
    for candidate in [
        paths.logs_dir.join("backend.log"),
        paths.client_dir.join("backend").join("backend.log"),
    ] {
        if let Ok(bytes) = std::fs::read(&candidate) {
            zip.start_file("backend.log", opts)
                .map_err(|e| e.to_string())?;
            zip.write_all(&bytes).map_err(|e| e.to_string())?;
            count += 1;
            break;
        }
    }

    // Previous backend session (rotated by launch.rs at startup)
    for candidate in [
        paths.logs_dir.join("backend.log.old"),
        paths.client_dir.join("backend").join("backend.log.old"),
    ] {
        if let Ok(bytes) = std::fs::read(&candidate) {
            zip.start_file("backend.log.old", opts)
                .map_err(|e| e.to_string())?;
            zip.write_all(&bytes).map_err(|e| e.to_string())?;
            count += 1;
            break;
        }
    }

    // 3a. Backend structured event log (JSONL) and its rotated previous file
    for fname in ["local-auth.jsonl", "local-auth.jsonl.1"] {
        let candidate = paths.client_dir.join("backend").join("logs").join(fname);
        if let Ok(bytes) = std::fs::read(&candidate) {
            zip.start_file(fname, opts).map_err(|e| e.to_string())?;
            zip.write_all(&bytes).map_err(|e| e.to_string())?;
            count += 1;
        }
    }

    // 3b. Client session logs (r1xo.log, rotated previous session, proxy/iips logs)
    for fname in [
        "r1xo.log",
        "r1xo.log.old",
        "r1xo-iips.log",
        "r1xo-version.log",
    ] {
        for candidate in [paths.logs_dir.join(fname), paths.client_dir.join(fname)] {
            if let Ok(bytes) = std::fs::read(&candidate) {
                zip.start_file(fname, opts).map_err(|e| e.to_string())?;
                zip.write_all(&bytes).map_err(|e| e.to_string())?;
                count += 1;
                break;
            }
        }
    }

    // 3c. Most recent client crash summary (.txt, not raw .dmp)
    let dumps_dir = paths.client_dir.join("minidumps");
    if let Ok(entries) = std::fs::read_dir(&dumps_dir) {
        let mut newest_txt: Option<(std::time::SystemTime, PathBuf)> = None;
        for ent in entries.flatten() {
            let path = ent.path();
            if path.extension().and_then(|e| e.to_str()) == Some("txt") {
                if let Ok(meta) = std::fs::metadata(&path) {
                    if let Ok(mtime) = meta.modified() {
                        if newest_txt.as_ref().map(|(t, _)| mtime > *t).unwrap_or(true) {
                            newest_txt = Some((mtime, path));
                        }
                    }
                }
            }
        }
        if let Some((_, crash_txt)) = newest_txt {
            if let Ok(bytes) = std::fs::read(&crash_txt) {
                let name = crash_txt
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("latest-crash.txt");
                zip.start_file(format!("minidumps/{name}"), opts)
                    .map_err(|e| e.to_string())?;
                zip.write_all(&bytes).map_err(|e| e.to_string())?;
                count += 1;
            }
        }
    }

    // 4. Most recent server qconsole.log (if present under server/data/home/)
    let home_dir = paths.server_dir.join("data").join("home");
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
                zip.start_file("qconsole.log", opts)
                    .map_err(|e| e.to_string())?;
                zip.write_all(&bytes).map_err(|e| e.to_string())?;
                count += 1;
            }
        }
    }

    zip.finish().map_err(|e| e.to_string())?;
    Ok(count)
}

fn run_stage_job(proxy: &EventLoopProxy<UserEvent>, staging_root: &Path, rel: &ReleaseInfo) {
    let mut guard = OpGuard::new(OpKind::Stage, proxy.clone());
    let mut relaunch_exe: Option<PathBuf> = None;
    let msg = if rel.component == Component::Launcher {
        match apply_launcher_self_update(staging_root, rel, |prog| {
            let _ = proxy.send_event(UserEvent::Bg(BgEvent::Progress(prog)));
        }) {
            Ok(outcome) => {
                relaunch_exe = Some(outcome.exe_path);
                Ok(format!(
                    "updated launcher to {} ({}); restarting...",
                    outcome.version, outcome.tag
                ))
            }
            Err(err) => Err(err.to_string()),
        }
    } else {
        let running = is_client_or_server_running();
        if !running && rel.component == Component::Client {
            // Stop any lingering local_auth python.exe running out of client/python/
            // so atomic_swap_component_dir does not hit os error 5 (Access is denied).
            let _ = stop_client_processes();
        }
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
    guard.disarm();
    let _ = proxy.send_event(UserEvent::Bg(BgEvent::StageDone {
        component: rel.component,
        result: msg,
        relaunch_exe,
    }));
}

fn resolve_game_dir(
    cli: &CliArgs,
    paths: &StagingPaths,
    ini: &R1IniConfig,
    registry: &BuildRegistry,
) -> PathBuf {
    if let Some(dir) = cli.effective_game_dir() {
        let clean = sanitize_user_path(&dir.to_string_lossy());
        if !clean.as_os_str().is_empty() {
            return clean;
        }
    }
    if let Some(ini_dir) = ini.get("game_dir") {
        let candidate = sanitize_user_path(ini_dir);
        if !candidate.as_os_str().is_empty() && candidate.is_dir() {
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
            theme.apply_accent(hex);
        }
    }
    if let Some(r) = prefs.theme_overrides.rounding {
        let clamped = r.clamp(0.0, 12.0);
        theme.metrics.card_rounding = clamped;
        theme.metrics.button_rounding = (clamped * 0.5).max(0.0);
        theme.metrics.input_rounding = clamped;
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
    let log_format_tag = format!("<script>\n{EMBEDDED_LOG_FORMAT_JS}\n</script>");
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

    // wry's with_html page has no file base: every referenced script must be inlined.
    let with_log_format = if with_css.contains("<script src=\"log_format.js\"></script>") {
        with_css.replacen("<script src=\"log_format.js\"></script>", &log_format_tag, 1)
    } else {
        // Older/alternate HTML: keep the parser ahead of app.js.
        if with_css.contains("<script src=\"app.js\"></script>") {
            with_css.replacen("<script src=\"app.js\"></script>", &format!("{log_format_tag}\n<script src=\"app.js\"></script>"), 1)
        } else if with_css.contains("</body>") {
            with_css.replacen("</body>", &format!("{log_format_tag}\n</body>"), 1)
        } else {
            format!("{log_format_tag}\n{with_css}")
        }
    };

    if with_log_format.contains("<script src=\"app.js\"></script>") {
        with_log_format.replacen("<script src=\"app.js\"></script>", &script_tag, 1)
    } else if with_log_format.contains("</body>") {
        with_log_format.replacen("</body>", &format!("{script_tag}\n</body>"), 1)
    } else {
        format!("{with_log_format}\n{script_tag}")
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

fn open_dir_in_os(dir: &Path) {
    #[cfg(target_os = "windows")]
    {
        let _ = std::process::Command::new("explorer.exe").arg(dir).spawn();
    }
    #[cfg(target_os = "macos")]
    {
        let _ = std::process::Command::new("open").arg(dir).spawn();
    }
    #[cfg(all(not(target_os = "windows"), not(target_os = "macos")))]
    {
        let _ = std::process::Command::new("xdg-open").arg(dir).spawn();
    }
}

fn reveal_file_in_os(file_path: &Path, fallback_dir: &Path) {
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        let _ = fallback_dir;
        let escaped = file_path.display().to_string().replace('"', "");
        let _ = std::process::Command::new("explorer.exe")
            .raw_arg(format!("/select,\"{escaped}\""))
            .spawn();
    }
    #[cfg(target_os = "macos")]
    {
        let _ = fallback_dir;
        let _ = std::process::Command::new("open")
            .arg("-R")
            .arg(file_path)
            .spawn();
    }
    #[cfg(all(not(target_os = "windows"), not(target_os = "macos")))]
    {
        let _ = file_path;
        let _ = std::process::Command::new("xdg-open")
            .arg(fallback_dir)
            .spawn();
    }
}

fn send_to_js(webview: &wry::WebView, msg: &OutMsg) {
    if let Ok(json) = serde_json::to_string(msg) {
        let safe_json = json
            .replace('\u{2028}', "\\u2028")
            .replace('\u{2029}', "\\u2029");
        let script = format!("window.__r1xoReceive && window.__r1xoReceive({safe_json});");
        let _ = webview.evaluate_script(&script);
    }
}

const DEFAULT_WIN_W: f64 = 680.0;
const DEFAULT_WIN_H: f64 = 680.0;
const MIN_WIN_W: f64 = 520.0;
const MIN_WIN_H: f64 = 480.0;
const MAX_WIN_W: f64 = 2400.0;
const MAX_WIN_H: f64 = 1600.0;

pub fn run_gui(cli: CliArgs, paths: StagingPaths) -> Result<(), String> {
    let event_loop = EventLoopBuilder::<UserEvent>::with_user_event().build();
    let proxy = event_loop.create_proxy();

    let mut state = LauncherState::new(cli, paths, proxy);
    let init_w = state
        .prefs
        .window_width
        .map(f64::from)
        .unwrap_or(DEFAULT_WIN_W)
        .clamp(MIN_WIN_W, MAX_WIN_W);
    let init_h = state
        .prefs
        .window_height
        .map(f64::from)
        .unwrap_or(DEFAULT_WIN_H)
        .clamp(MIN_WIN_H, MAX_WIN_H);
    let init_theme = if state.theme.dark {
        WindowTheme::Dark
    } else {
        WindowTheme::Light
    };
    let bg = state.theme.colors.bg_top.0;

    let mut wb = WindowBuilder::new()
        .with_title(format!("r1xo launcher {}", env!("R1_VERSION")))
        .with_inner_size(LogicalSize::new(init_w, init_h))
        .with_min_inner_size(LogicalSize::new(MIN_WIN_W, MIN_WIN_H))
        .with_theme(Some(init_theme));
    if let Some(icon) = load_window_icon() {
        wb = wb.with_window_icon(Some(icon));
    }
    let window = wb
        .build(&event_loop)
        .map_err(|e| format!("failed to create window: {e}"))?;

    let webview_data_dir = state.paths.root.join("webview");
    let _ = std::fs::create_dir_all(&webview_data_dir);
    let mut web_context = WebContext::new(Some(webview_data_dir));

    let ipc_proxy = state.proxy.clone();
    let webview_builder = WebViewBuilder::with_web_context(&mut web_context)
        .with_html(build_embedded_html())
        .with_background_color((bg[0], bg[1], bg[2], 255))
        .with_devtools(cfg!(debug_assertions))
        .with_ipc_handler(move |req| {
            let _ = ipc_proxy.send_event(UserEvent::Ipc(req.body().to_string()));
        });

    // On Unix, WebViewBuilder::build only accepts an Xlib RawWindowHandle and fails on
    // Wayland sessions with "the window handle kind is not supported". Building through
    // WebKitGTK's GTK container path works on both Wayland and X11/XWayland.
    #[cfg(any(
        target_os = "linux",
        target_os = "dragonfly",
        target_os = "freebsd",
        target_os = "netbsd",
        target_os = "openbsd"
    ))]
    let webview = {
        use tao::platform::unix::WindowExtUnix;
        use wry::WebViewBuilderExtUnix;

        let vbox = window.default_vbox().ok_or_else(|| {
            "failed to create WebView: window has no default GTK container".to_string()
        })?;
        webview_builder
            .build_gtk(vbox)
            .map_err(|e| format!("failed to create WebView: {e}"))?
    };
    #[cfg(any(target_os = "windows", target_os = "macos"))]
    let webview = webview_builder
        .build(&window)
        .map_err(|e| format!("failed to create WebView: {e}"))?;

    event_loop.run(move |event, _, control_flow| {
        *control_flow = ControlFlow::Wait;

        match event {
            Event::WindowEvent {
                event: WindowEvent::Resized(phys_size),
                ..
            } => {
                let scale = window.scale_factor();
                let logical: LogicalSize<f64> = phys_size.to_logical(scale);
                if logical.width >= MIN_WIN_W && logical.height >= MIN_WIN_H {
                    state.prefs.window_width = Some(logical.width.round() as u32);
                    state.prefs.window_height = Some(logical.height.round() as u32);
                }
            }
            Event::WindowEvent {
                event: WindowEvent::CloseRequested,
                ..
            } => {
                if state.closing {
                    return;
                }
                let _ = state.prefs.save(&state.paths.launcher_json);
                if state.running.client || !is_backend_likely_running() {
                    *control_flow = ControlFlow::Exit;
                } else {
                    // Hide immediately and stop the local backend off the UI thread so the
                    // window never stalls with "Not Responding" while ports release.
                    state.closing = true;
                    window.set_visible(false);
                    let proxy = state.proxy.clone();
                    let client_dir = state.paths.client_dir.clone();
                    thread::spawn(move || {
                        if !detect_running_processes().client {
                            let _ = stop_local_backend_in(Some(&client_dir));
                        }
                        let _ = proxy.send_event(UserEvent::Bg(BgEvent::ShutdownReady));
                    });
                }
            }
            Event::UserEvent(UserEvent::Ipc(raw)) => {
                state.handle_ipc(&window, &webview, &raw);
            }
            Event::UserEvent(UserEvent::Bg(bg)) => {
                if state.handle_bg(&webview, bg) {
                    let _ = state.prefs.save(&state.paths.launcher_json);
                    *control_flow = ControlFlow::Exit;
                }
            }
            _ => {}
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embedded_html_inlines_log_format_before_app() {
        let html = build_embedded_html();
        assert!(!html.contains("src=\"log_format.js\""), "log_format.js left external");
        assert!(!html.contains("src=\"app.js\""), "app.js left external");
        let parser = html
            .find("root.R1LogFormat = api")
            .expect("log_format parser missing from embedded HTML");
        let app = html
            .find("function appendLogLine")
            .expect("app.js missing from embedded HTML");
        assert!(parser < app, "log_format parser must load before app.js");
    }
}
