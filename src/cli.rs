// SPDX-License-Identifier: GPL-3.0-only

use clap::Parser;
use std::path::PathBuf;

/// Cross-platform native launcher for r1xo (Call of Duty: Online 3.19).
///
/// Precedence for path and network overrides is strictly:
/// CLI flag > environment variable > OS default.
#[derive(Parser, Debug, Clone, Default)]
#[command(name = "r1xo", version = env!("R1_VERSION"), about = "r1xo cross-platform launcher")]
pub struct CliArgs {
    /// Override the ProgramData / OS staging directory.
    #[arg(long, env = "R1XO_STAGING_DIR", value_name = "PATH")]
    pub staging_dir: Option<PathBuf>,

    /// Override the retail CoDOL game directory.
    #[arg(long, env = "R1XO_GAME_DIR", value_name = "PATH")]
    pub game_dir: Option<PathBuf>,

    /// Override the staged client payload directory.
    #[arg(long, env = "R1XO_CLIENT_DIR", value_name = "PATH")]
    pub client_dir: Option<PathBuf>,

    /// Override the staged dedicated server directory.
    #[arg(long, env = "R1XO_SERVER_DIR", value_name = "PATH")]
    pub server_dir: Option<PathBuf>,

    /// Override the master server host:port.
    #[arg(long, env = "R1XO_MASTER", value_name = "HOST:PORT")]
    pub master: Option<String>,

    /// Override the signed release manifest URL.
    #[arg(long, env = "R1XO_MANIFEST_URL", value_name = "URL")]
    pub manifest_url: Option<String>,

    /// Release channel override (release, beta, dev).
    #[arg(long, env = "R1XO_CHANNEL", value_name = "CHANNEL")]
    pub channel: Option<String>,

    /// Force-enable automatic updates for this run.
    #[arg(long, conflicts_with = "no_auto_update")]
    pub auto_update: bool,

    /// Disable automatic update checks/downloads for this run.
    #[arg(long, env = "R1XO_NO_AUTO_UPDATE")]
    pub no_auto_update: bool,

    /// Check for client/server updates and exit.
    #[arg(long)]
    pub check_updates: bool,

    /// Download, verify, and apply the latest launcher release in-place, then exit.
    #[arg(long)]
    pub update_launcher: bool,

    /// Download and stage the latest client release, then exit.
    #[arg(long)]
    pub update_client: bool,

    /// Download and stage the latest dedicated server release, then exit.
    #[arg(long)]
    pub update_server: bool,

    /// Launch the staged dedicated server instead of the client.
    #[arg(long)]
    pub launch_server: bool,

    /// Override the Wine/Proton/CrossOver/Whisky executable on Unix.
    #[arg(long, env = "R1XO_WINE", value_name = "PATH")]
    pub wine: Option<PathBuf>,

    /// Override WINEPREFIX on Unix.
    #[arg(long, env = "WINEPREFIX", value_name = "PATH")]
    pub wineprefix: Option<PathBuf>,

    /// Force opening the graphical launcher window.
    #[arg(long, conflicts_with = "cli")]
    pub gui: bool,

    /// Run in CLI mode without opening a window.
    #[arg(long)]
    pub cli: bool,

    /// Active profile name.
    #[arg(long, value_name = "NAME")]
    pub profile: Option<String>,

    /// List available profiles and exit.
    #[arg(long)]
    pub list_profiles: bool,

    /// Set a key=value in r1xo.ini (repeatable).
    #[arg(long = "set", value_name = "KEY=VALUE")]
    pub set_pairs: Vec<String>,

    /// Stage files and run prep without launching the game.
    #[arg(long)]
    pub no_launch: bool,

    /// Skip intro movies for this launch.
    #[arg(long, conflicts_with = "intro")]
    pub skip_intro: bool,

    /// Play intro movies for this launch.
    #[arg(long)]
    pub intro: bool,

    /// Do not wait for child process exit in CLI mode.
    #[arg(long)]
    pub no_wait: bool,
}

impl CliArgs {
    /// Resolve game directory with legacy `R1MOD_GAME_DIR` fallback.
    pub fn effective_game_dir(&self) -> Option<PathBuf> {
        self.game_dir.clone().or_else(|| {
            std::env::var_os("R1MOD_GAME_DIR")
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
        })
    }

    /// Resolve master server with legacy `R1_MASTER` fallback.
    pub fn effective_master(&self) -> Option<String> {
        self.master.clone().or_else(|| {
            std::env::var("R1_MASTER")
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        })
    }

    /// Resolve auto-update enablement given a user preference.
    pub fn effective_auto_update(&self, pref_enabled: bool) -> bool {
        if self.no_auto_update {
            false
        } else if self.auto_update {
            true
        } else {
            pref_enabled
        }
    }

    /// Returns true if the invocation should run headless without opening the GUI.
    pub fn is_headless_action(&self) -> bool {
        if self.gui {
            return false;
        }
        self.cli
            || self.check_updates
            || self.update_client
            || self.update_server
            || self.list_profiles
            || !self.set_pairs.is_empty()
            || self.no_launch
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_parses_overrides_and_legacy_flags() {
        let args = CliArgs::try_parse_from([
            "r1xo",
            "--staging-dir",
            "/tmp/r1xo-stage",
            "--game-dir",
            "/games/codol",
            "--master",
            "127.0.0.1:20810",
            "--no-auto-update",
            "--set",
            "player_name=alice",
            "--set",
            "game_skip_intro=1",
            "--skip-intro",
        ])
        .expect("parse");

        assert_eq!(args.staging_dir, Some(PathBuf::from("/tmp/r1xo-stage")));
        assert_eq!(args.effective_game_dir(), Some(PathBuf::from("/games/codol")));
        assert_eq!(args.effective_master().as_deref(), Some("127.0.0.1:20810"));
        assert!(!args.effective_auto_update(true));
        assert_eq!(args.set_pairs.len(), 2);
        assert!(args.is_headless_action());
    }

    #[test]
    fn default_launch_opens_gui() {
        let args = CliArgs::try_parse_from(["r1xo"]).expect("parse");
        assert!(!args.is_headless_action());
        assert!(args.effective_auto_update(true));
        assert!(!args.effective_auto_update(false));
    }
}
