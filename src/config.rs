// SPDX-License-Identifier: GPL-3.0-only

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::paths::{sanitize_filename_stem, sanitize_ini_value};

/// Canonical r1xo Discord application ID and public key.
pub const DISCORD_APP_ID: &str = "1572453547285676072";
pub const DISCORD_PUBLIC_KEY: &str =
    "f1d7e026eef8bf8b91d5e9f23440816bc08976c2f81da57c674a4e41056427e5";

/// Default Steam app id: Call of Duty: Modern Warfare 3 Dedicated Server (free in every Steam library,
/// commonly used as a base app id for mods). Override with `steam_app_id=` (480 = Spacewar dev only).
pub const DEFAULT_STEAM_APP_ID: &str = "42750";

/// Engine-enforced max visible characters for `player_name`
/// (`MAX_NAME_LENGTH = 16` including NUL in `r1xo-server/src/q_shared.h`).
pub const MAX_PLAYER_NAME_LEN: usize = 15;

/// Launcher max visible characters for profile names
/// (`PROFILE_NAME_MAX = 48` including NUL in `src/launcher/launcher.h`).
pub const MAX_PROFILE_NAME_LEN: usize = 47;

/// Launcher-specific preferences stored in `<staging>/launcher.json`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct LauncherPrefs {
    pub theme: String,
    pub auto_update_client: bool,
    pub auto_update_server: bool,
    pub channel: String,
    pub theme_overrides: ThemeOverrides,
    pub show_button_labels: bool,
    pub window_width: Option<u32>,
    pub window_height: Option<u32>,
    pub wine: WinePrefs,
}

/// Linux Wine/Proton runner and DXVK preferences stored in `<staging>/launcher.json`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct WinePrefs {
    /// Active runner selection:
    /// `"auto"` | `"system"` | `"managed:<id>"` | `"proton:<path>"` | `"custom"`.
    pub runner_mode: String,
    /// In `"auto"` mode, prefer system Wine over managed/Steam runners.
    pub prefer_system_wine: bool,
    /// Explicit Wine/Proton binary path when `runner_mode == "custom"`.
    pub custom_wine_bin: Option<String>,
    /// Optional WINEPREFIX / compatdata override (defaults to `<staging>/prefix`).
    pub custom_prefix: Option<String>,
    /// Deploy & enable managed DXVK DLLs for Wine/Soda runners (ignored for Proton).
    pub enable_dxvk: bool,
    /// Enable Wine Esync (`WINEESYNC=1`).
    pub esync: bool,
    /// Enable Wine Fsync (`WINEFSYNC=1`).
    pub fsync: bool,
}

impl Default for WinePrefs {
    fn default() -> Self {
        Self {
            runner_mode: "auto".to_string(),
            prefer_system_wine: false,
            custom_wine_bin: None,
            custom_prefix: None,
            enable_dxvk: true,
            esync: true,
            fsync: true,
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct ThemeOverrides {
    pub accent_hex: Option<String>,
    pub rounding: Option<f32>,
    pub density: Option<String>,
}

impl Default for LauncherPrefs {
    fn default() -> Self {
        Self {
            theme: "default".to_string(),
            auto_update_client: false,
            auto_update_server: false,
            channel: env!("R1_BUILD_CHANNEL").to_string(),
            theme_overrides: ThemeOverrides::default(),
            show_button_labels: false,
            window_width: None,
            window_height: None,
            wine: WinePrefs::default(),
        }
    }
}

fn atomic_write_string(path: &Path, content: &str) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension(format!(
        "{}.tmp.{}",
        path.extension().and_then(|e| e.to_str()).unwrap_or("dat"),
        std::process::id()
    ));
    fs::write(&tmp, content)?;
    if let Err(err) = fs::rename(&tmp, path) {
        // On Windows, fs::rename can fail if destination exists on some filesystems
        let _ = fs::remove_file(path);
        if let Err(err2) = fs::rename(&tmp, path) {
            let _ = fs::remove_file(&tmp);
            return Err(if err2.kind() == io::ErrorKind::Other {
                err
            } else {
                err2
            });
        }
    }
    Ok(())
}

impl LauncherPrefs {
    pub fn load_or_default(path: &Path) -> Self {
        match fs::read_to_string(path) {
            Ok(raw) => serde_json::from_str(&raw).unwrap_or_default(),
            Err(_) => Self::default(),
        }
    }

    pub fn save(&self, path: &Path) -> io::Result<()> {
        let json = serde_json::to_string_pretty(self)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        atomic_write_string(path, &json)
    }
}

/// Round-trip INI configuration compatible with `r1xo.ini` (`[r1xo] schema=1`)
/// and `profiles/<name>.ini`. Preserves unknown keys and unrelated sections.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct R1IniConfig {
    sections: BTreeMap<String, BTreeMap<String, String>>,
}

impl Default for R1IniConfig {
    fn default() -> Self {
        let mut cfg = Self {
            sections: BTreeMap::new(),
        };
        cfg.set("schema", "1");
        cfg.set("profile", "default");
        cfg.set("player_name", "player");
        cfg.set("game_server", "auto");
        cfg.set("game_args", "");
        cfg.set("game_skip_intro", "0");
        cfg.set("launcher_close", "0");
        cfg.set("discord_app_id", DISCORD_APP_ID);
        cfg.set("steam_app_id", DEFAULT_STEAM_APP_ID);
        cfg.set("master", "master.imaginary.network:20810");
        cfg
    }
}

impl R1IniConfig {
    pub const SECTION: &'static str = "r1xo";

    pub fn load_or_default(path: &Path) -> Self {
        match fs::read_to_string(path) {
            Ok(raw) => Self::parse(&raw),
            Err(_) => Self::default(),
        }
    }

    pub fn parse(raw: &str) -> Self {
        let mut sections: BTreeMap<String, BTreeMap<String, String>> = BTreeMap::new();
        let mut current = Self::SECTION.to_string();

        for line in raw.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.starts_with(';') || trimmed.starts_with('#') {
                continue;
            }
            if trimmed.starts_with('[') && trimmed.ends_with(']') && trimmed.len() >= 2 {
                current = trimmed[1..trimmed.len() - 1].trim().to_string();
                sections.entry(current.clone()).or_default();
                continue;
            }
            if let Some((k, v)) = trimmed.split_once('=') {
                let key = k.trim().to_string();
                let val = v.trim().to_string();
                sections.entry(current.clone()).or_default().insert(key, val);
            }
        }

        let mut cfg = Self { sections };
        if cfg.get("schema").is_none() {
            cfg.set("schema", "1");
        }
        cfg
    }

    pub fn to_ini_string(&self) -> String {
        let mut out = String::new();
        if let Some(main_sec) = self.sections.get(Self::SECTION) {
            out.push_str("[r1xo]\n");
            for (k, v) in main_sec {
                out.push_str(&format!("{k}={v}\n"));
            }
        }
        for (sec, map) in &self.sections {
            if sec == Self::SECTION {
                continue;
            }
            if !out.is_empty() {
                out.push('\n');
            }
            out.push_str(&format!("[{sec}]\n"));
            for (k, v) in map {
                out.push_str(&format!("{k}={v}\n"));
            }
        }
        out
    }

    pub fn save(&self, path: &Path) -> io::Result<()> {
        atomic_write_string(path, &self.to_ini_string())
    }

    /// Merges all `[r1xo]` settings from this launcher INI into `<client_dir>/r1xo.ini`
    /// so `r1xo.dll` sees Discord, Steam, master, input, and UI preferences while
    /// preserving any client-written keys (such as `input_chat_keys_default`).
    pub fn sync_to_client_dir(&self, client_dir: &Path) -> io::Result<()> {
        if !client_dir.is_dir() {
            return Ok(());
        }
        let target = client_dir.join("r1xo.ini");
        let mut merged = Self::load_or_default(&target);
        if let Some(src_section) = self.sections.get(Self::SECTION) {
            let dst_section = merged
                .sections
                .entry(Self::SECTION.to_string())
                .or_default();
            for account_key in [
                "launcher_account",
                "launcher_account_from",
                "account",
                "account_from",
            ] {
                dst_section.remove(account_key);
            }
            for (k, v) in src_section {
                dst_section.insert(k.clone(), v.clone());
            }
        }
        merged.save(&target)
    }

    pub fn get(&self, key: &str) -> Option<&str> {
        self.sections
            .get(Self::SECTION)
            .and_then(|m| m.get(key))
            .map(String::as_str)
    }

    pub fn get_or<'a>(&'a self, key: &str, default: &'a str) -> &'a str {
        self.get(key).filter(|s| !s.is_empty()).unwrap_or(default)
    }

    pub fn get_bool(&self, key: &str, default: bool) -> bool {
        match self.get(key) {
            Some("1") | Some("true") | Some("TRUE") => true,
            Some("0") | Some("false") | Some("FALSE") => false,
            _ => default,
        }
    }

    pub fn set(&mut self, key: &str, value: &str) {
        let clean_key = sanitize_ini_value(key).replace('=', "");
        let clean_key = clean_key.trim();
        if clean_key.is_empty() {
            return;
        }
        let clean_val = sanitize_ini_value(value);
        self.sections
            .entry(Self::SECTION.to_string())
            .or_default()
            .insert(clean_key.to_string(), clean_val);
    }

    pub fn set_bool(&mut self, key: &str, value: bool) {
        self.set(key, if value { "1" } else { "0" });
    }

    pub fn remove(&mut self, key: &str) {
        if let Some(sec) = self.sections.get_mut(Self::SECTION) {
            sec.remove(key);
        }
    }

    pub fn profile(&self) -> &str {
        self.get_or("profile", "default")
    }
    pub fn set_profile(&mut self, name: &str) {
        self.set("profile", name);
    }

    /// Stable account key (`launcher_account`, or legacy `account`) mapping this
    /// launcher profile to its persistent backend `user_id` (`xuid`), stats, and classes.
    pub fn launcher_account(&self) -> Option<&str> {
        self.get("launcher_account")
            .filter(|s| is_valid_account_key(s))
            .or_else(|| self.get("account").filter(|s| is_valid_account_key(s)))
    }

    /// Optional pre-account player name (`launcher_account_from`, or legacy `account_from`)
    /// adopted on first login with a newly minted `launcher_account` (`""` = adopt nothing).
    pub fn launcher_account_from(&self) -> Option<&str> {
        self.get("launcher_account_from")
            .or_else(|| self.get("account_from"))
    }

    /// Ensures this profile carries a valid `launcher_account` key.
    /// - When `adopt_current_name` is `true` (existing profile from before account keys),
    ///   records `launcher_account_from = player_name` so existing `name:<player_name>`
    ///   progress/classes are adopted seamlessly.
    /// - When `adopt_current_name` is `false` (brand-new profile), sets
    ///   `launcher_account_from = ""` so the new profile gets fresh independent classes.
    /// Returns `true` if the INI was modified.
    pub fn ensure_account(&mut self, adopt_current_name: bool) -> bool {
        if let Some(existing) = self.launcher_account().map(str::to_owned) {
            let mut changed = false;
            if self.get("launcher_account") != Some(existing.as_str()) {
                self.set("launcher_account", &existing);
                changed = true;
            }
            if self.get("launcher_account_from").is_none() {
                if let Some(from) = self.get("account_from").map(str::to_owned) {
                    self.set("launcher_account_from", &from);
                    changed = true;
                }
            }
            if self.get("account").is_some() {
                self.remove("account");
                changed = true;
            }
            if self.get("account_from").is_some() {
                self.remove("account_from");
                changed = true;
            }
            return changed;
        }

        let adopt = if adopt_current_name {
            self.player_name().to_string()
        } else {
            String::new()
        };
        let key = generate_account_key();
        self.remove("account");
        self.remove("account_from");
        self.set("launcher_account", &key);
        self.set("launcher_account_from", &adopt);
        true
    }

    /// Mints a fresh independent `launcher_account` (adopting no existing name) when
    /// creating a new profile cloned from another profile's settings.
    pub fn reset_account_for_new_profile(&mut self) {
        self.remove("launcher_account");
        self.remove("launcher_account_from");
        self.remove("account");
        self.remove("account_from");
        self.ensure_account(false);
    }

    pub fn player_name(&self) -> &str {
        self.get_or("player_name", "player")
    }
    pub fn set_player_name(&mut self, name: &str) {
        let clean = sanitize_player_name(name);
        self.set("player_name", &clean);
    }

    pub fn game_server(&self) -> &str {
        self.get_or("game_server", "auto")
    }
    pub fn set_game_server(&mut self, server: &str) {
        self.set("game_server", server);
    }

    pub fn game_args(&self) -> &str {
        self.get("game_args").unwrap_or("")
    }
    pub fn set_game_args(&mut self, args: &str) {
        self.set("game_args", args);
    }

    pub fn skip_intro(&self) -> bool {
        self.get_bool("game_skip_intro", false)
    }
    pub fn set_skip_intro(&mut self, skip: bool) {
        self.set_bool("game_skip_intro", skip);
    }

    pub fn close_on_launch(&self) -> bool {
        self.get_bool("launcher_close", false)
    }
    pub fn set_close_on_launch(&mut self, close: bool) {
        self.set_bool("launcher_close", close);
    }

    pub fn video_resolution(&self) -> &str {
        self.get("video_resolution").unwrap_or("")
    }
    pub fn set_video_resolution(&mut self, res: &str) {
        self.set("video_resolution", res);
    }

    pub fn video_window_mode(&self) -> &str {
        self.get("video_window_mode").unwrap_or("")
    }
    pub fn set_video_window_mode(&mut self, mode: &str) {
        self.set("video_window_mode", mode);
    }

    pub fn video_refresh(&self) -> &str {
        self.get("video_refresh").unwrap_or("")
    }
    pub fn set_video_refresh(&mut self, hz: &str) {
        self.set("video_refresh", hz);
    }

    pub fn master(&self) -> &str {
        self.get_or("master", "master.imaginary.network:20810")
    }
    pub fn set_master(&mut self, master: &str) {
        self.set("master", master);
    }

    pub fn lang(&self) -> &str {
        self.get("lang").unwrap_or("")
    }
    pub fn set_lang(&mut self, lang: &str) {
        self.set("lang", lang);
    }

    pub fn theme(&self) -> &str {
        self.get_or("skin", "default")
    }
    pub fn set_theme(&mut self, theme: &str) {
        self.set("skin", theme);
    }

    pub fn steam(&self) -> &str {
        self.get_or("steam", "auto")
    }
    pub fn set_steam(&mut self, val: &str) {
        self.set("steam", val);
    }

    pub fn steam_app_id(&self) -> &str {
        match self.get("steam_app_id") {
            Some(value) if !value.trim().is_empty() => value,
            _ => DEFAULT_STEAM_APP_ID,
        }
    }
    pub fn set_steam_app_id(&mut self, val: &str) {
        self.set("steam_app_id", val);
    }

    pub fn steam_sdk_dir(&self) -> &str {
        self.get("steam_sdk_dir").unwrap_or("")
    }

    pub fn steam_tcls(&self) -> bool {
        self.get_bool("steam_tcls", true)
    }
    pub fn set_steam_tcls(&mut self, val: bool) {
        self.set_bool("steam_tcls", val);
    }

    pub fn discord(&self) -> bool {
        self.get_bool("discord", false)
    }
    pub fn set_discord(&mut self, val: bool) {
        self.set_bool("discord", val);
        self.set("discord_app_id", DISCORD_APP_ID);
    }

    pub fn discord_app_id(&self) -> &str {
        DISCORD_APP_ID
    }
    pub fn set_discord_app_id(&mut self, _val: &str) {
        self.set("discord_app_id", DISCORD_APP_ID);
    }

    pub fn discord_invite(&self) -> bool {
        self.get_bool("discord_invite", true)
    }
    pub fn set_discord_invite(&mut self, val: bool) {
        self.set_bool("discord_invite", val);
    }

    pub fn ui_hide_unsupported(&self) -> bool {
        self.get_bool("ui_hide_unsupported", true)
    }
    pub fn set_ui_hide_unsupported(&mut self, val: bool) {
        self.set_bool("ui_hide_unsupported", val);
    }

    pub fn ui_theme(&self) -> &str {
        self.get("ui_theme").unwrap_or("")
    }
    pub fn set_ui_theme(&mut self, val: &str) {
        self.set("ui_theme", val);
    }

    pub fn client_disable_cef(&self) -> bool {
        self.get_bool("client_disable_cef", false)
    }
    pub fn set_client_disable_cef(&mut self, val: bool) {
        self.set_bool("client_disable_cef", val);
    }

    pub fn input_raw(&self) -> bool {
        self.get_bool("input_raw", true)
    }
    pub fn set_input_raw(&mut self, val: bool) {
        self.set_bool("input_raw", val);
    }

    pub fn input_gamepad(&self) -> bool {
        self.get_bool("input_gamepad", true)
    }
    pub fn set_input_gamepad(&mut self, val: bool) {
        self.set_bool("input_gamepad", val);
    }
}

/// List saved profile names under `<staging>/profiles/*.ini` (always includes `"default"`).
pub fn list_profiles(profiles_dir: &Path) -> Vec<String> {
    let mut names = vec!["default".to_string()];
    if let Ok(entries) = fs::read_dir(profiles_dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) == Some("ini") {
                if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
                    if !names.iter().any(|n| n == stem) {
                        names.push(stem.to_string());
                    }
                }
            }
        }
    }
    names.sort();
    names
}

pub fn sanitize_player_name(name: &str) -> String {
    let clean = sanitize_ini_value(name);
    let trimmed = clean.trim();
    if trimmed.is_empty() {
        return "player".to_string();
    }
    trimmed.chars().take(MAX_PLAYER_NAME_LEN).collect()
}

pub fn sanitize_profile_name(name: &str) -> String {
    sanitize_filename_stem(name, "default", MAX_PROFILE_NAME_LEN)
}

pub fn profile_ini_path(profiles_dir: &Path, name: &str) -> PathBuf {
    let stem = sanitize_profile_name(name);
    profiles_dir.join(format!("{stem}.ini"))
}

/// Validates an account key against `backend/local_auth/profiles.py` (`[A-Za-z0-9_.-]{1,64}`).
pub fn is_valid_account_key(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 64
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
}

fn generate_account_key() -> String {
    static SEQ: AtomicU64 = AtomicU64::new(1);
    let mut entropy = [0u8; 16];
    #[cfg(target_os = "windows")]
    {
        #[link(name = "advapi32")]
        extern "system" {
            fn SystemFunction036(random_buffer: *mut u8, random_buffer_length: u32) -> u8;
        }
        // SAFETY: `entropy` is a valid writable 16-byte stack buffer.
        unsafe {
            let _ = SystemFunction036(entropy.as_mut_ptr(), entropy.len() as u32);
        }
    }
    #[cfg(not(target_os = "windows"))]
    {
        if let Ok(mut f) = fs::File::open("/dev/urandom") {
            let _ = io::Read::read_exact(&mut f, &mut entropy);
        }
    }

    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let mut hasher = Sha256::new();
    hasher.update(entropy);
    hasher.update(nanos.to_le_bytes());
    hasher.update(std::process::id().to_le_bytes());
    hasher.update(seq.to_le_bytes());
    let digest = hasher.finalize();
    let mut out = String::with_capacity(16);
    for b in &digest[..8] {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

/// Delete a custom profile INI file. Refuses to delete `"default"`.
pub fn delete_profile(profiles_dir: &Path, name: &str) -> io::Result<bool> {
    let stem = sanitize_profile_name(name);
    if stem.eq_ignore_ascii_case("default") {
        return Ok(false);
    }
    let path = profiles_dir.join(format!("{stem}.ini"));
    if path.is_file() {
        fs::remove_file(path)?;
        Ok(true)
    } else {
        Ok(false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::env;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_file(name: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        env::temp_dir().join(format!("r1xo_cfg_test_{name}_{}_{}", std::process::id(), nanos))
    }

    #[test]
    fn ini_roundtrip_preserves_unknown_keys_and_sections() {
        let raw = "\
; comment
[r1xo]
schema=1
player_name=ghost
custom_unknown_key=preserve_me

[extra]
foo=bar
";
        let mut cfg = R1IniConfig::parse(raw);
        assert_eq!(cfg.player_name(), "ghost");
        assert_eq!(cfg.get("custom_unknown_key"), Some("preserve_me"));
        cfg.set_skip_intro(true);

        let serialized = cfg.to_ini_string();
        let reparsed = R1IniConfig::parse(&serialized);
        assert_eq!(reparsed.player_name(), "ghost");
        assert!(reparsed.skip_intro());
        assert_eq!(reparsed.get("custom_unknown_key"), Some("preserve_me"));
        assert_eq!(
            reparsed.sections.get("extra").and_then(|m| m.get("foo")).map(String::as_str),
            Some("bar")
        );
    }

    #[test]
    fn steam_discord_and_player_toggles_roundtrip() {
        let mut cfg = R1IniConfig::default();
        assert_eq!(cfg.steam(), "auto");
        assert_eq!(cfg.steam_app_id(), "42750");
        assert!(cfg.steam_tcls());
        assert!(!cfg.discord());
        assert!(cfg.discord_invite());
        assert!(cfg.ui_hide_unsupported());
        assert_eq!(cfg.ui_theme(), "");
        assert!(!cfg.client_disable_cef());
        assert!(cfg.input_raw());
        assert!(cfg.input_gamepad());

        cfg.set_steam("1");
        cfg.set_steam_app_id("480");
        cfg.set_steam_tcls(false);
        cfg.set_discord(true);
        cfg.set_discord_app_id("12345");
        cfg.set_discord_invite(false);
        cfg.set_ui_hide_unsupported(false);
        cfg.set_ui_theme("3");
        cfg.set_client_disable_cef(true);
        cfg.set_input_raw(false);
        cfg.set_input_gamepad(false);

        let reparsed = R1IniConfig::parse(&cfg.to_ini_string());
        assert_eq!(reparsed.steam(), "1");
        assert_eq!(reparsed.steam_app_id(), "480");
        assert_eq!(R1IniConfig::parse("steam_app_id=\n").steam_app_id(), "42750");
        assert!(!reparsed.steam_tcls());
        assert!(reparsed.discord());
        assert_eq!(reparsed.discord_app_id(), "1572453547285676072");
        assert_eq!(reparsed.get("discord_app_id"), Some("1572453547285676072"));
        assert!(!reparsed.discord_invite());
        assert!(!reparsed.ui_hide_unsupported());
        assert_eq!(reparsed.ui_theme(), "3");
        assert!(reparsed.client_disable_cef());
        assert!(!reparsed.input_raw());
        assert!(!reparsed.input_gamepad());
    }

    #[test]
    fn sync_to_client_dir_propagates_discord_and_preserves_client_keys() {
        let dir = std::env::temp_dir().join(format!("r1xo-ini-sync-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let client_ini = dir.join("r1xo.ini");
        fs::write(&client_ini, "[r1xo]\ninput_chat_keys_default=1\n").unwrap();

        let mut launcher_ini = R1IniConfig::default();
        launcher_ini.set_discord(true);
        launcher_ini.set_master("master.imaginary.network:20810");
        launcher_ini.sync_to_client_dir(&dir).unwrap();

        let synced = R1IniConfig::load_or_default(&client_ini);
        assert!(synced.discord());
        assert_eq!(synced.get("discord_app_id"), Some(DISCORD_APP_ID));
        assert_eq!(synced.get("input_chat_keys_default"), Some("1"));
        assert_eq!(synced.master(), "master.imaginary.network:20810");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn launcher_prefs_json_roundtrip() {
        let path = temp_file("prefs.json");
        let prefs = LauncherPrefs {
            theme: "anon".to_string(),
            auto_update_client: true,
            auto_update_server: false,
            channel: "beta".to_string(),
            theme_overrides: ThemeOverrides {
                accent_hex: Some("#2f80ff".to_string()),
                rounding: Some(6.0),
                density: Some("compact".to_string()),
            },
            show_button_labels: true,
            window_width: Some(720),
            window_height: Some(680),
            wine: WinePrefs {
                runner_mode: "managed:soda-11.0-39-experimental".to_string(),
                prefer_system_wine: true,
                custom_wine_bin: Some("/usr/bin/wine".to_string()),
                custom_prefix: Some("/home/deck/.local/share/r1xo/prefix".to_string()),
                enable_dxvk: true,
                esync: true,
                fsync: false,
            },
        };
        prefs.save(&path).expect("save prefs");
        let loaded = LauncherPrefs::load_or_default(&path);
        assert_eq!(loaded, prefs);
        let _ = fs::remove_file(&path);
    }

    #[test]
    fn ini_set_sanitizes_newlines_and_profiles_block_reserved_names() {
        let mut cfg = R1IniConfig::default();
        cfg.set_player_name("ghost\r\nmaster=evil.com");
        let reparsed = R1IniConfig::parse(&cfg.to_ini_string());
        assert_eq!(reparsed.master(), "master.imaginary.network:20810");
        assert_eq!(reparsed.player_name(), "ghostmaster=evi");
        assert!(reparsed.player_name().chars().count() <= MAX_PLAYER_NAME_LEN);

        assert_eq!(sanitize_profile_name("CON"), "_CON");
        assert_eq!(sanitize_profile_name("  My Profile! "), "My_Profile");
        assert_eq!(sanitize_profile_name("../.."), "default");
    }

    #[test]
    fn ensure_account_preserves_imported_key_and_isolates_new_profiles() {
        let mut imported = R1IniConfig::parse(
            "[r1xo]\nlauncher_account=31af3413829affb4\nlauncher_account_from=^:root\nplayer_name=^5root\nprofile=root\n",
        );
        assert!(!imported.ensure_account(true));
        assert_eq!(imported.launcher_account(), Some("31af3413829affb4"));
        assert_eq!(imported.launcher_account_from(), Some("^:root"));

        // New profile cloned from imported gets its own distinct 16-hex account key and empty adopt_from.
        let mut cloned = imported.clone();
        cloned.set_profile("alt");
        cloned.reset_account_for_new_profile();
        let alt_key = cloned.launcher_account().expect("minted account").to_string();
        assert_eq!(alt_key.len(), 16);
        assert_ne!(alt_key, "31af3413829affb4");
        assert_eq!(cloned.launcher_account_from(), Some(""));

        // Pre-account profile adopts its current player_name once.
        let mut legacy = R1IniConfig::parse("[r1xo]\nplayer_name=^1rootedplayer\n");
        assert!(legacy.ensure_account(true));
        assert_eq!(legacy.launcher_account().unwrap().len(), 16);
        assert_eq!(legacy.launcher_account_from(), Some("^1rootedplayer"));
    }
}
