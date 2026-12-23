// SPDX-License-Identifier: GPL-3.0-only
//! r1xo cross-platform launcher entrypoint (CLI + native WebView GUI).
#![cfg_attr(target_os = "windows", windows_subsystem = "windows")]

use std::path::PathBuf;
use std::process::ExitCode;

use clap::Parser;

use r1xo_launcher::cli::CliArgs;
use r1xo_launcher::config::{
    list_profiles, profile_ini_path, sanitize_profile_name, LauncherPrefs, R1IniConfig,
};
use r1xo_launcher::detect::{autodetect_in_dir, BuildRegistry, DetectionResult};
use r1xo_launcher::launch::{
    is_client_or_server_running, launch_client, launch_server, ClientLaunchOptions, ServerLaunchOptions, VideoOptions,
};
use r1xo_launcher::paths::{sanitize_user_path, StagingPaths};
use r1xo_launcher::releases::{
    apply_launcher_self_update, cleanup_stale_self_update_backup, discover_releases,
    download_verify_and_stage, fetch_master_metadata, is_dev_build, load_installed_state,
    Component, ReleaseChannel,
};
use r1xo_launcher::ui;

#[cfg(target_os = "windows")]
fn attach_parent_console_if_cli() {
    const ATTACH_PARENT_PROCESS: u32 = 0xFFFF_FFFF;
    extern "system" {
        fn AttachConsole(dwProcessId: u32) -> i32;
    }
    // Only attach when invoked with CLI arguments (--help, --cli, --list-profiles, etc.);
    // double-clicked GUI launches (argc == 1) never create or attach a console window.
    if std::env::args_os().len() > 1 {
        unsafe {
            let _ = AttachConsole(ATTACH_PARENT_PROCESS);
        }
    }
}

fn main() -> ExitCode {
    #[cfg(target_os = "windows")]
    attach_parent_console_if_cli();
    cleanup_stale_self_update_backup();

    let cli = CliArgs::parse();

    let mut paths = match StagingPaths::resolve(cli.staging_dir.as_deref()) {
        Ok(p) => p,
        Err(err) => {
            eprintln!("r1xo: staging directory error: {err}");
            return ExitCode::from(1);
        }
    };
    paths = paths.with_overrides(cli.client_dir.clone(), cli.server_dir.clone());
    if let Err(err) = paths.ensure_layout() {
        eprintln!("r1xo: failed to initialize staging layout: {err}");
        return ExitCode::from(1);
    }

    if let Err(code) = apply_profile_and_sets(&cli, &paths) {
        return ExitCode::from(code);
    }

    if cli.list_profiles {
        let ini = R1IniConfig::load_or_default(&paths.ini_path);
        let active = ini.profile();
        for name in list_profiles(&paths.profiles_dir) {
            let mark = if name == active { '*' } else { ' ' };
            println!("{mark} {name}");
        }
        return ExitCode::SUCCESS;
    }

    if cli.check_updates {
        return run_check_updates(&cli, &paths);
    }
    if cli.update_launcher {
        return run_update_component(&cli, &paths, Component::Launcher);
    }
    if cli.update_client {
        return run_update_component(&cli, &paths, Component::Client);
    }
    if cli.update_server {
        return run_update_component(&cli, &paths, Component::Server);
    }
    if cli.no_launch {
        return ExitCode::SUCCESS;
    }
    if cli.launch_server {
        return run_cli_server(&cli, &paths);
    }
    if cli.cli || cli.is_headless_action() {
        return run_cli_client(&cli, &paths);
    }

    if let Err(err) = ui::run_gui(cli, paths) {
        eprintln!("r1xo: GUI error: {err}");
        return ExitCode::from(1);
    }
    ExitCode::SUCCESS
}

fn apply_profile_and_sets(cli: &CliArgs, paths: &StagingPaths) -> Result<(), u8> {
    let mut ini = R1IniConfig::load_or_default(&paths.ini_path);
    let mut changed = false;

    if let Some(profile) = cli.profile.as_deref() {
        if is_client_or_server_running() {
            eprintln!("r1xo: cannot switch profiles while client or server is running");
            return Err(1);
        }
        let safe_profile = sanitize_profile_name(profile);
        let prof_path = profile_ini_path(&paths.profiles_dir, &safe_profile);
        if prof_path.exists() {
            ini = R1IniConfig::load_or_default(&prof_path);
            ini.ensure_account(true);
        } else {
            ini.reset_account_for_new_profile();
        }
        ini.set_profile(&safe_profile);
        changed = true;
    }

    for pair in &cli.set_pairs {
        let Some((k, v)) = pair.split_once('=') else {
            eprintln!("r1xo: --set expects KEY=VALUE, got '{pair}'");
            return Err(2);
        };
        let key = k.trim();
        if key.is_empty() {
            eprintln!("r1xo: --set key cannot be empty");
            return Err(2);
        }
        ini.set(key, v);
        changed = true;
    }

    if changed {
        if let Err(err) = ini.save(&paths.ini_path) {
            eprintln!("r1xo: failed to save {}: {err}", paths.ini_path.display());
            return Err(1);
        }
        let prof_path = profile_ini_path(&paths.profiles_dir, ini.profile());
        let _ = ini.save(&prof_path);
    }
    Ok(())
}

fn run_check_updates(cli: &CliArgs, paths: &StagingPaths) -> ExitCode {
    let prefs = LauncherPrefs::load_or_default(&paths.launcher_json);
    let ini = R1IniConfig::load_or_default(&paths.ini_path);
    let channel = ReleaseChannel::from_str_lossy(cli.channel.as_deref().unwrap_or(&prefs.channel));
    let discovery = discover_releases(cli.manifest_url.as_deref(), channel);
    let installed = load_installed_state(&paths.root);
    let master = cli
        .effective_master()
        .unwrap_or_else(|| ini.master().to_string());
    let meta = fetch_master_metadata(&master, &paths.root);

    println!(
        "Launcher: installed={} latest={}",
        env!("R1_VERSION"),
        discovery
            .launcher
            .as_ref()
            .map(|r| format!("{} [{}]", r.version, r.verification.label()))
            .or_else(|| discovery.launcher_error.as_ref().map(|e| format!("unavailable ({e})")))
            .unwrap_or_else(|| "unavailable".to_owned())
    );
    println!(
        "Client: installed={} latest={}",
        installed
            .client
            .as_ref()
            .map(|c| c.version.as_str())
            .unwrap_or("none"),
        discovery
            .client
            .as_ref()
            .map(|r| format!("{} [{}]", r.version, r.verification.label()))
            .or_else(|| discovery.client_error.as_ref().map(|e| format!("unavailable ({e})")))
            .unwrap_or_else(|| "unavailable".to_owned())
    );
    println!(
        "Server: installed={} latest={}",
        installed
            .server
            .as_ref()
            .map(|s| s.version.as_str())
            .unwrap_or("none"),
        discovery
            .server
            .as_ref()
            .map(|r| format!("{} [{}]", r.version, r.verification.label()))
            .or_else(|| discovery.server_error.as_ref().map(|e| format!("unavailable ({e})")))
            .unwrap_or_else(|| "unavailable".to_owned())
    );
    println!(
        "Master ({}): {} ({}/{} servers reachable)",
        meta.endpoint, meta.status, meta.reachable_servers, meta.listed_servers
    );
    ExitCode::SUCCESS
}

fn run_update_component(cli: &CliArgs, paths: &StagingPaths, comp: Component) -> ExitCode {
    let prefs = LauncherPrefs::load_or_default(&paths.launcher_json);
    let channel = ReleaseChannel::from_str_lossy(cli.channel.as_deref().unwrap_or(&prefs.channel));
    let discovery = discover_releases(cli.manifest_url.as_deref(), channel);
    let release = match comp {
        Component::Launcher => discovery.launcher,
        Component::Client => discovery.client,
        Component::Server => discovery.server,
    };
    let Some(rel) = release else {
        eprintln!("r1xo: no {comp} release found");
        return ExitCode::from(1);
    };
    if comp == Component::Launcher {
        if is_dev_build() {
            println!(
                "Dev build ({}): ignoring launcher auto-updater (build with R1_RELEASE=1 for release self-updates).",
                env!("R1_VERSION")
            );
            return ExitCode::SUCCESS;
        }
        return match apply_launcher_self_update(&paths.root, &rel, |prog| {
            eprintln!(
                "{comp}: {:?} {} ({} bytes)",
                prog.stage, prog.filename, prog.downloaded_bytes
            );
        }) {
            Ok(outcome) => {
                println!(
                    "Updated launcher to {} ({}) at {}",
                    outcome.version,
                    outcome.tag,
                    outcome.exe_path.display()
                );
                ExitCode::SUCCESS
            }
            Err(err) => {
                eprintln!("r1xo: launcher self-update failed: {err}");
                ExitCode::from(1)
            }
        };
    }

    let running = is_client_or_server_running();
    match download_verify_and_stage(&paths.root, &rel, running, |prog| {
        eprintln!(
            "{comp}: {:?} {} ({} bytes)",
            prog.stage, prog.filename, prog.downloaded_bytes
        );
    }) {
        Ok(inst) => {
            println!(
                "Staged {comp} {} ({}, {})",
                inst.version,
                inst.tag,
                inst.verification.label()
            );
            ExitCode::SUCCESS
        }
        Err(err) => {
            eprintln!("r1xo: update failed: {err}");
            ExitCode::from(1)
        }
    }
}

fn run_cli_client(cli: &CliArgs, paths: &StagingPaths) -> ExitCode {
    let mut ini = R1IniConfig::load_or_default(&paths.ini_path);
    let registry = BuildRegistry::new();
    let game_dir = cli
        .effective_game_dir()
        .map(|p| sanitize_user_path(&p.to_string_lossy()))
        .filter(|p| !p.as_os_str().is_empty())
        .or_else(|| {
            ini.get("game_dir")
                .map(sanitize_user_path)
                .filter(|p| !p.as_os_str().is_empty() && p.is_dir())
        })
        .or_else(|| {
            std::env::current_exe()
                .ok()
                .and_then(|p| p.parent().map(PathBuf::from))
                .filter(|p| matches!(autodetect_in_dir(p, &registry), DetectionResult::Verified { .. }))
        })
        .or_else(|| {
            std::env::current_dir()
                .ok()
                .filter(|p| matches!(autodetect_in_dir(p, &registry), DetectionResult::Verified { .. }))
        })
        .unwrap_or_else(|| paths.client_dir.clone());
    let exe_path = match autodetect_in_dir(&game_dir, &registry) {
        DetectionResult::Verified { selected, spec, .. } => {
            println!(
                "Verified retail {} ({}) at {}",
                spec.version_label,
                spec.build_number,
                selected.display()
            );
            selected
        }
        DetectionResult::RejectedOnly { rejected } => {
            for r in rejected {
                eprintln!("r1xo: rejected {}: {}", r.path.display(), r.reason);
            }
            return ExitCode::from(1);
        }
        DetectionResult::NotFound => {
            eprintln!(
                "r1xo: retail 3.19.26.22 executable not found in '{}' (pass --game-dir or R1XO_GAME_DIR)",
                game_dir.display()
            );
            return ExitCode::from(1);
        }
    };

    let prefs = LauncherPrefs::load_or_default(&paths.launcher_json);
    let opts = ClientLaunchOptions {
        game_dir,
        client_dir: paths.client_dir.clone(),
        exe_path,
        player_name: ini.player_name().to_string(),
        game_server: ini.game_server().to_string(),
        master: Some(
            cli.effective_master()
                .unwrap_or_else(|| ini.master().to_string()),
        ),
        skip_intro: if cli.skip_intro {
            true
        } else if cli.intro {
            false
        } else {
            ini.skip_intro()
        },
        video: VideoOptions {
            resolution: non_empty(ini.video_resolution()),
            window_mode: non_empty(ini.video_window_mode()),
            refresh_hz: ini.video_refresh().trim().parse::<u32>().ok(),
        },
        extra_args: ini
            .game_args()
            .split_whitespace()
            .map(str::to_string)
            .collect(),
        wine_bin: cli.wine.clone(),
        wine_prefix: cli.wineprefix.clone(),
        wine_prefs: prefs.wine,
        runners_dir: Some(paths.runners_dir.clone()),
        default_prefix_dir: Some(paths.wine_prefix_dir.clone()),
        steam: ini.steam().to_string(),
        steam_app_id: ini.steam_app_id().to_string(),
        steam_sdk_dir: ini.steam_sdk_dir().to_string(),
        disable_cef: ini.client_disable_cef(),
        wait: !cli.no_wait,
    };

    if ini.ensure_account(true) {
        let _ = ini.save(&paths.ini_path);
        let _ = ini.save(&profile_ini_path(&paths.profiles_dir, ini.profile()));
    }
    let _ = ini.sync_to_client_dir(&paths.client_dir);

    match launch_client(&opts) {
        Ok(outcome) => {
            for l in outcome.logs {
                println!("{l}");
            }
            if let Some(code) = outcome.exit_code {
                ExitCode::from((code & 0xff) as u8)
            } else {
                ExitCode::SUCCESS
            }
        }
        Err(err) => {
            eprintln!("r1xo: launch failed: {err}");
            ExitCode::from(1)
        }
    }
}

fn run_cli_server(cli: &CliArgs, paths: &StagingPaths) -> ExitCode {
    let ini = R1IniConfig::load_or_default(&paths.ini_path);
    let game_dir = cli
        .effective_game_dir()
        .map(|p| sanitize_user_path(&p.to_string_lossy()))
        .filter(|p| !p.as_os_str().is_empty() && p.is_dir())
        .or_else(|| {
            ini.get("game_dir")
                .map(sanitize_user_path)
                .filter(|p| !p.as_os_str().is_empty() && p.is_dir())
        });
    let master = cli
        .effective_master()
        .or_else(|| non_empty(ini.master()));
    let prefs = LauncherPrefs::load_or_default(&paths.launcher_json);
    let opts = ServerLaunchOptions {
        server_dir: paths.server_dir.clone(),
        game_dir,
        master,
        exe_name: None,
        extra_args: Vec::new(),
        wine_bin: cli.wine.clone(),
        wine_prefix: cli.wineprefix.clone(),
        wine_prefs: prefs.wine,
        runners_dir: Some(paths.runners_dir.clone()),
        default_prefix_dir: Some(paths.wine_prefix_dir.clone()),
        wait: !cli.no_wait,
    };
    match launch_server(&opts) {
        Ok(outcome) => {
            for l in outcome.logs {
                println!("{l}");
            }
            ExitCode::SUCCESS
        }
        Err(err) => {
            eprintln!("r1xo: server launch failed: {err}");
            ExitCode::from(1)
        }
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
