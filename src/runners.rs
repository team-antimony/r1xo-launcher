// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 team-antimony / r1xo contributors

//! Managed Linux Wine/Proton runners (Soda, Kron4ek Wine-Proton WoW64, GE-Proton),
//! managed DXVK installation into isolated POSIX Wine prefixes, and detection of
//! system Wine, Steam/GE Proton, `umu-run`, and `SteamLinuxRuntime_sniper`.
//!
//! Hidden and inert on Windows and macOS (`runners_supported() == false`).

use std::collections::HashSet;
use std::env;
use std::fmt;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Component as PathComponent, Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256, Sha512};

use crate::config::WinePrefs;

const GITHUB_API_BASE: &str = "https://api.github.com/repos";
const USER_AGENT: &str = concat!("r1xo-launcher/", env!("R1_VERSION"));
const API_TIMEOUT: Duration = Duration::from_secs(15);
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(600);

pub const REPO_SODA: &str = "bottlesdevs/wine";
pub const REPO_WINE_PROTON: &str = "Kron4ek/Wine-Builds";
pub const REPO_GE_PROTON: &str = "GloriousEggroll/proton-ge-custom";
pub const REPO_DXVK: &str = "doitsujin/dxvk";

/// Standard DXVK Direct3D / DXGI DLLs installed into a Wine prefix.
pub const DXVK_DLLS: &[&str] = &[
    "d3d8.dll",
    "d3d9.dll",
    "d3d10core.dll",
    "d3d11.dll",
    "dxgi.dll",
];

/// Returns `true` on platforms where managed Wine/Proton runners & DXVK are supported.
pub const fn runners_supported() -> bool {
    cfg!(target_os = "linux")
}

/// Returns the current host OS identifier for UI capability gating.
pub const fn host_platform() -> &'static str {
    if cfg!(target_os = "linux") {
        "linux"
    } else if cfg!(target_os = "macos") {
        "macos"
    } else {
        "windows"
    }
}

/// Managed runner / compatibility component family.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunnerKind {
    Soda,
    WineProton,
    GeProton,
    Dxvk,
}

impl RunnerKind {
    pub const ALL: [RunnerKind; 4] = [
        RunnerKind::Soda,
        RunnerKind::WineProton,
        RunnerKind::GeProton,
        RunnerKind::Dxvk,
    ];

    pub const fn id(self) -> &'static str {
        match self {
            Self::Soda => "soda",
            Self::WineProton => "wine_proton",
            Self::GeProton => "ge_proton",
            Self::Dxvk => "dxvk",
        }
    }

    pub const fn display_name(self) -> &'static str {
        match self {
            Self::Soda => "Soda (Bottles Wine)",
            Self::WineProton => "Wine-Proton WoW64 (Kron4ek)",
            Self::GeProton => "GE-Proton (GloriousEggroll)",
            Self::Dxvk => "DXVK (Direct3D → Vulkan)",
        }
    }

    pub const fn repo(self) -> &'static str {
        match self {
            Self::Soda => REPO_SODA,
            Self::WineProton => REPO_WINE_PROTON,
            Self::GeProton => REPO_GE_PROTON,
            Self::Dxvk => REPO_DXVK,
        }
    }

    pub const fn is_proton(self) -> bool {
        matches!(self, Self::GeProton)
    }

    pub const fn is_dxvk(self) -> bool {
        matches!(self, Self::Dxvk)
    }

    pub fn from_id(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "soda" => Some(Self::Soda),
            "wine_proton" | "wine-proton" | "kron4ek" => Some(Self::WineProton),
            "ge_proton" | "ge-proton" | "proton_ge" => Some(Self::GeProton),
            "dxvk" => Some(Self::Dxvk),
            _ => None,
        }
    }
}

impl fmt::Display for RunnerKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.display_name())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ChecksumKind {
    Sha256,
    Sha512,
}

/// Discovered upstream release for one managed runner / DXVK family.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunnerRelease {
    pub kind: RunnerKind,
    pub id: String,
    pub version: String,
    pub asset_name: String,
    pub download_url: String,
    pub size_bytes: u64,
    pub checksum_url: Option<String>,
    pub checksum_kind: Option<ChecksumKind>,
}

/// Catalog of latest upstream releases per family, with per-family errors on offline/rate-limit.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RunnerCatalog {
    pub soda: Option<RunnerRelease>,
    pub wine_proton: Option<RunnerRelease>,
    pub ge_proton: Option<RunnerRelease>,
    pub dxvk: Option<RunnerRelease>,
    pub soda_error: Option<String>,
    pub wine_proton_error: Option<String>,
    pub ge_proton_error: Option<String>,
    pub dxvk_error: Option<String>,
}

impl RunnerCatalog {
    pub fn get(&self, kind: RunnerKind) -> Option<&RunnerRelease> {
        match kind {
            RunnerKind::Soda => self.soda.as_ref(),
            RunnerKind::WineProton => self.wine_proton.as_ref(),
            RunnerKind::GeProton => self.ge_proton.as_ref(),
            RunnerKind::Dxvk => self.dxvk.as_ref(),
        }
    }

    pub fn error(&self, kind: RunnerKind) -> Option<&str> {
        match kind {
            RunnerKind::Soda => self.soda_error.as_deref(),
            RunnerKind::WineProton => self.wine_proton_error.as_deref(),
            RunnerKind::GeProton => self.ge_proton_error.as_deref(),
            RunnerKind::Dxvk => self.dxvk_error.as_deref(),
        }
    }
}

/// Metadata saved inside `<runners_dir>/installed/<id>/runner.json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InstalledRunnerMeta {
    pub id: String,
    pub kind: RunnerKind,
    pub version: String,
    pub entrypoint_rel: String,
    pub installed_unix: u64,
}

/// An installed managed Wine or Proton runner discovered on disk.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstalledRunner {
    pub id: String,
    pub kind: RunnerKind,
    pub version: String,
    pub root_dir: PathBuf,
    pub entrypoint: PathBuf,
}

/// An installed managed DXVK package discovered under `<runners_dir>/dxvk/<id>`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstalledDxvk {
    pub id: String,
    pub version: String,
    pub root_dir: PathBuf,
}

/// An externally installed Steam Proton or compatibility-tool Proton discovered on the host.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExternalProton {
    pub name: String,
    pub script: PathBuf,
    pub source: String,
}

/// Detected system Wine binary on PATH or `/usr/bin`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SystemWineInfo {
    pub bin: PathBuf,
    pub version: Option<String>,
}

/// Complete local runner/environment snapshot on the current host.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct LocalRunnerInventory {
    pub managed: Vec<InstalledRunner>,
    pub dxvk: Vec<InstalledDxvk>,
    pub prefix_dxvk_version: Option<String>,
    pub prefix_initialized: bool,
    pub system_wine: Option<SystemWineInfo>,
    pub external_protons: Vec<ExternalProton>,
    pub umu_run: Option<PathBuf>,
    pub steam_sniper_run: Option<PathBuf>,
}

/// Concrete runtime selected for launching a Windows executable on Linux.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResolvedRunner {
    Wine {
        bin: PathBuf,
        label: String,
        managed: bool,
    },
    Proton {
        script: PathBuf,
        label: String,
        managed: bool,
    },
}

impl ResolvedRunner {
    pub fn label(&self) -> &str {
        match self {
            Self::Wine { label, .. } | Self::Proton { label, .. } => label,
        }
    }

    pub fn is_proton(&self) -> bool {
        matches!(self, Self::Proton { .. })
    }

    pub fn path(&self) -> &Path {
        match self {
            Self::Wine { bin, .. } => bin,
            Self::Proton { script, .. } => script,
        }
    }
}

/// Progress update emitted during runner/DXVK download, verification, and extraction.
#[derive(Debug, Clone)]
pub struct RunnerProgress {
    pub kind: RunnerKind,
    pub stage: &'static str,
    pub filename: String,
    pub downloaded_bytes: u64,
    pub total_bytes: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PrefixDxvkMarker {
    version: String,
    installed_unix: u64,
}

#[derive(Debug, Deserialize)]
struct GhRelease {
    tag_name: String,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    assets: Vec<GhAsset>,
}

#[derive(Debug, Deserialize)]
struct GhAsset {
    name: String,
    browser_download_url: String,
    #[serde(default)]
    size: u64,
}

/// Returns the host architecture token used by upstream runner tarballs (`x86_64` or `aarch64`).
pub const fn host_arch() -> &'static str {
    if cfg!(target_arch = "aarch64") {
        "aarch64"
    } else {
        "x86_64"
    }
}

/// Resolves the effective Wine prefix / Proton compatdata directory on Linux.
/// Always defaults to `<staging>/prefix` (POSIX path) rather than inside `game_dir`.
pub fn effective_prefix_dir(prefs: &WinePrefs, default_prefix: &Path) -> PathBuf {
    prefs
        .custom_prefix
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| default_prefix.to_path_buf())
}

/// Queries GitHub Releases for all managed runner families (Soda, Kron4ek Wine-Proton,
/// GE-Proton, and DXVK). Safe to run on a background thread; records per-family errors
/// cleanly without failing the whole catalog.
pub fn fetch_runner_catalog() -> RunnerCatalog {
    let arch = host_arch();
    let mut cat = RunnerCatalog::default();

    match fetch_github_releases(REPO_SODA, 15) {
        Ok(rels) => match pick_soda_release(&rels, arch) {
            Some(r) => cat.soda = Some(r),
            None => cat.soda_error = Some(format!("No Soda build found for {arch}")),
        },
        Err(e) => cat.soda_error = Some(e),
    }

    match fetch_github_releases(REPO_WINE_PROTON, 15) {
        Ok(rels) => match pick_kron4ek_release(&rels, arch) {
            Some(r) => cat.wine_proton = Some(r),
            None => {
                cat.wine_proton_error = Some(format!(
                    "No Kron4ek Wine-Proton WoW64 build available for {arch}"
                ))
            }
        },
        Err(e) => cat.wine_proton_error = Some(e),
    }

    match fetch_github_releases(REPO_GE_PROTON, 10) {
        Ok(rels) => match pick_ge_proton_release(&rels, arch) {
            Some(r) => cat.ge_proton = Some(r),
            None => cat.ge_proton_error = Some(format!("No GE-Proton build found for {arch}")),
        },
        Err(e) => cat.ge_proton_error = Some(e),
    }

    match fetch_github_releases(REPO_DXVK, 10) {
        Ok(rels) => match pick_dxvk_release(&rels) {
            Some(r) => cat.dxvk = Some(r),
            None => cat.dxvk_error = Some("No DXVK tarball found".to_string()),
        },
        Err(e) => cat.dxvk_error = Some(e),
    }

    cat
}

fn http_agent(timeout: Duration) -> ureq::Agent {
    ureq::AgentBuilder::new().timeout(timeout).build()
}

fn fetch_github_releases(repo: &str, per_page: usize) -> Result<Vec<GhRelease>, String> {
    let url = format!("{GITHUB_API_BASE}/{repo}/releases?per_page={per_page}");
    let resp = http_agent(API_TIMEOUT)
        .get(&url)
        .set("User-Agent", USER_AGENT)
        .set("Accept", "application/vnd.github+json")
        .call()
        .map_err(|e| format!("GitHub API error for {repo}: {e}"))?;
    resp.into_json::<Vec<GhRelease>>()
        .map_err(|e| format!("invalid GitHub releases JSON for {repo}: {e}"))
}

fn pick_soda_release(releases: &[GhRelease], arch: &str) -> Option<RunnerRelease> {
    let suffix = format!("-{arch}.tar.xz");
    for rel in releases.iter().filter(|r| !r.draft) {
        let tag_lower = rel.tag_name.to_ascii_lowercase();
        if !tag_lower.starts_with("soda-") {
            continue;
        }
        let asset = rel.assets.iter().find(|a| {
            let lower = a.name.to_ascii_lowercase();
            lower.starts_with("soda-")
                && lower.ends_with(&suffix)
                && !lower.contains("symbols")
        })?;
        let checksum_url = rel
            .assets
            .iter()
            .find(|a| a.name.eq_ignore_ascii_case("SHA256SUMS"))
            .map(|a| a.browser_download_url.clone());
        return Some(RunnerRelease {
            kind: RunnerKind::Soda,
            id: sanitize_runner_id(&rel.tag_name),
            version: rel.tag_name.clone(),
            asset_name: asset.name.clone(),
            download_url: asset.browser_download_url.clone(),
            size_bytes: asset.size,
            checksum_kind: checksum_url.as_ref().map(|_| ChecksumKind::Sha256),
            checksum_url,
        });
    }
    None
}

fn pick_kron4ek_release(releases: &[GhRelease], arch: &str) -> Option<RunnerRelease> {
    if arch != "x86_64" {
        return None;
    }
    for rel in releases.iter().filter(|r| !r.draft) {
        if !rel.tag_name.to_ascii_lowercase().starts_with("proton-") {
            continue;
        }
        let asset = rel.assets.iter().find(|a| {
            let lower = a.name.to_ascii_lowercase();
            lower.starts_with("wine-proton-") && lower.ends_with("-amd64-wow64.tar.xz")
        });
        let Some(asset) = asset else {
            continue;
        };
        let checksum_url = rel
            .assets
            .iter()
            .find(|a| a.name.eq_ignore_ascii_case("sha256sums.txt"))
            .map(|a| a.browser_download_url.clone());
        return Some(RunnerRelease {
            kind: RunnerKind::WineProton,
            id: sanitize_runner_id(&format!("wine-{}", rel.tag_name)),
            version: rel.tag_name.clone(),
            asset_name: asset.name.clone(),
            download_url: asset.browser_download_url.clone(),
            size_bytes: asset.size,
            checksum_kind: checksum_url.as_ref().map(|_| ChecksumKind::Sha256),
            checksum_url,
        });
    }
    None
}

fn pick_ge_proton_release(releases: &[GhRelease], arch: &str) -> Option<RunnerRelease> {
    let arch_suffix = format!("-{arch}.tar.gz");
    for rel in releases.iter().filter(|r| !r.draft) {
        let asset = rel
            .assets
            .iter()
            .find(|a| a.name.ends_with(&arch_suffix))
            .or_else(|| {
                if arch == "x86_64" {
                    rel.assets.iter().find(|a| {
                        a.name.starts_with("GE-Proton")
                            && a.name.ends_with(".tar.gz")
                            && !a.name.contains("aarch64")
                    })
                } else {
                    None
                }
            });
        let Some(asset) = asset else {
            continue;
        };
        let expected_sum = asset.name.replace(".tar.gz", ".sha512sum");
        let checksum_url = rel
            .assets
            .iter()
            .find(|a| a.name == expected_sum)
            .map(|a| a.browser_download_url.clone());
        return Some(RunnerRelease {
            kind: RunnerKind::GeProton,
            id: sanitize_runner_id(&rel.tag_name),
            version: rel.tag_name.clone(),
            asset_name: asset.name.clone(),
            download_url: asset.browser_download_url.clone(),
            size_bytes: asset.size,
            checksum_kind: checksum_url.as_ref().map(|_| ChecksumKind::Sha512),
            checksum_url,
        });
    }
    None
}

fn pick_dxvk_release(releases: &[GhRelease]) -> Option<RunnerRelease> {
    for rel in releases.iter().filter(|r| !r.draft) {
        let asset = rel.assets.iter().find(|a| {
            let lower = a.name.to_ascii_lowercase();
            lower.starts_with("dxvk-")
                && !lower.starts_with("dxvk-native-")
                && lower.ends_with(".tar.gz")
        });
        let Some(asset) = asset else {
            continue;
        };
        return Some(RunnerRelease {
            kind: RunnerKind::Dxvk,
            id: sanitize_runner_id(&format!("dxvk-{}", rel.tag_name.trim_start_matches('v'))),
            version: rel.tag_name.clone(),
            asset_name: asset.name.clone(),
            download_url: asset.browser_download_url.clone(),
            size_bytes: asset.size,
            checksum_url: None,
            checksum_kind: None,
        });
    }
    None
}

/// Sanitizes a runner directory identifier so it can never escape `<runners_dir>`.
pub fn sanitize_runner_id(raw: &str) -> String {
    let cleaned: String = raw
        .trim()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                c
            } else {
                '-'
            }
        })
        .collect();
    let trimmed = cleaned.trim_matches('.');
    if trimmed.is_empty() {
        "runner".to_string()
    } else {
        trimmed.to_string()
    }
}

/// Parses a standard `sha256sum` / `sha512sum` manifest file (`<hex>  <filename>`)
/// and returns the expected lowercase hex digest for `target_filename`.
pub fn parse_checksum_file(text: &str, target_filename: &str) -> Option<String> {
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let mut parts = trimmed.split_whitespace();
        let Some(hex) = parts.next() else {
            continue;
        };
        let Some(file_part) = parts.next() else {
            continue;
        };
        let name = file_part.trim_start_matches('*');
        let base = name.rsplit(['/', '\\']).next().unwrap_or(name);
        if base == target_filename && hex.len() >= 64 && hex.chars().all(|c| c.is_ascii_hexdigit())
        {
            return Some(hex.to_ascii_lowercase());
        }
    }
    None
}

/// Validates every tar archive path entry to prevent path traversal (`..` or absolute paths).
pub fn validate_tar_entries(entries: &[String]) -> Result<(), String> {
    if entries.is_empty() {
        return Err("archive is empty".to_string());
    }
    for entry in entries {
        let trimmed = entry.trim();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed.starts_with('/') || trimmed.starts_with('\\') {
            return Err(format!("rejected absolute archive path: {trimmed}"));
        }
        for comp in Path::new(trimmed).components() {
            match comp {
                PathComponent::ParentDir | PathComponent::RootDir | PathComponent::Prefix(_) => {
                    return Err(format!("rejected unsafe archive path: {trimmed}"));
                }
                PathComponent::CurDir | PathComponent::Normal(_) => {}
            }
        }
    }
    Ok(())
}

/// Scans `<runners_dir>`, `<prefix_dir>`, system Wine, external Steam/GE Proton,
/// `umu-run`, and `SteamLinuxRuntime_sniper`.
pub fn scan_local_runners(runners_dir: &Path, prefix_dir: &Path) -> LocalRunnerInventory {
    let mut inv = LocalRunnerInventory::default();

    // 1. Installed managed Wine / Proton runners.
    let installed_root = runners_dir.join("installed");
    if let Ok(entries) = fs::read_dir(&installed_root) {
        for entry in entries.flatten() {
            let root = entry.path();
            if !root.is_dir() {
                continue;
            }
            let id = entry.file_name().to_string_lossy().into_owned();
            if id.starts_with('.') {
                continue;
            }
            if let Some(runner) = load_installed_runner(&id, &root) {
                inv.managed.push(runner);
            }
        }
    }
    inv.managed.sort_by(|a, b| b.id.cmp(&a.id));

    // 2. Installed DXVK packages.
    let dxvk_root = runners_dir.join("dxvk");
    if let Ok(entries) = fs::read_dir(&dxvk_root) {
        for entry in entries.flatten() {
            let root = entry.path();
            if !root.is_dir() {
                continue;
            }
            let id = entry.file_name().to_string_lossy().into_owned();
            if id.starts_with('.') {
                continue;
            }
            if root.join("x32").join("d3d9.dll").is_file() {
                let version = id.strip_prefix("dxvk-").unwrap_or(&id).to_string();
                inv.dxvk.push(InstalledDxvk {
                    id,
                    version: format!("v{}", version.trim_start_matches('v')),
                    root_dir: root,
                });
            }
        }
    }
    inv.dxvk.sort_by(|a, b| b.id.cmp(&a.id));

    // 3. Prefix initialization & DXVK status.
    inv.prefix_initialized = prefix_dir
        .join("drive_c")
        .join("windows")
        .join("system32")
        .is_dir();
    let marker_path = prefix_dir.join(".r1xo-dxvk.json");
    if let Ok(raw) = fs::read_to_string(&marker_path) {
        if let Ok(marker) = serde_json::from_str::<PrefixDxvkMarker>(&raw) {
            if prefix_dir
                .join("drive_c")
                .join("windows")
                .join("syswow64")
                .join("d3d9.dll")
                .is_file()
            {
                inv.prefix_dxvk_version = Some(marker.version);
            }
        }
    }

    // 4. Host Linux tools (only probed on Linux).
    #[cfg(target_os = "linux")]
    {
        inv.system_wine = detect_system_wine();
        inv.external_protons = detect_external_protons();
        inv.umu_run = detect_umu_run();
        inv.steam_sniper_run = detect_steam_sniper_run();
    }

    inv
}

fn load_installed_runner(id: &str, root: &Path) -> Option<InstalledRunner> {
    let meta_path = root.join("runner.json");
    if let Ok(raw) = fs::read_to_string(&meta_path) {
        if let Ok(meta) = serde_json::from_str::<InstalledRunnerMeta>(&raw) {
            let ep = root.join(&meta.entrypoint_rel);
            if ep.is_file() {
                return Some(InstalledRunner {
                    id: meta.id,
                    kind: meta.kind,
                    version: meta.version,
                    root_dir: root.to_path_buf(),
                    entrypoint: ep,
                });
            }
        }
    }
    // Fallback detection if runner.json is missing.
    let proton = root.join("proton");
    if proton.is_file() {
        return Some(InstalledRunner {
            id: id.to_string(),
            kind: RunnerKind::GeProton,
            version: id.to_string(),
            root_dir: root.to_path_buf(),
            entrypoint: proton,
        });
    }
    for rel in ["bin/wine", "bin/wine64"] {
        let candidate = root.join(rel);
        if candidate.is_file() {
            let kind = if id.to_ascii_lowercase().starts_with("soda") {
                RunnerKind::Soda
            } else {
                RunnerKind::WineProton
            };
            return Some(InstalledRunner {
                id: id.to_string(),
                kind,
                version: id.to_string(),
                root_dir: root.to_path_buf(),
                entrypoint: candidate,
            });
        }
    }
    None
}

/// Resolves the Wine/Proton runtime to use on Linux according to precedence:
/// 1. Explicit CLI `--wine` / `R1XO_WINE`
/// 2. Explicit `prefs.runner_mode` (`custom` / `system` / `managed:<id>` / `proton:<path>`)
/// 3. `"auto"` mode:
///    - `prefer_system_wine = true`: System Wine -> Managed (Soda > WineProton > GeProton) -> Steam/GE Proton
///    - `prefer_system_wine = false`: Managed (Soda > WineProton > GeProton) -> Steam/GE Proton -> System Wine
pub fn resolve_linux_runner(
    cli_wine: Option<&Path>,
    prefs: &WinePrefs,
    inv: &LocalRunnerInventory,
) -> Result<ResolvedRunner, String> {
    if let Some(explicit) = cli_wine {
        return classify_explicit_runner(explicit, "CLI --wine");
    }

    let mode = prefs.runner_mode.trim();
    if mode.eq_ignore_ascii_case("custom") {
        let raw = prefs
            .custom_wine_bin
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                "Custom runner mode selected, but no Wine/Proton binary path is configured."
                    .to_string()
            })?;
        return classify_explicit_runner(Path::new(raw), "Custom runner");
    }

    if mode.eq_ignore_ascii_case("system") {
        let sys = inv.system_wine.as_ref().ok_or_else(|| {
            "System Wine selected, but no `wine` or `wine64` binary was found on PATH."
                .to_string()
        })?;
        let label = match &sys.version {
            Some(v) => format!("System Wine ({v})"),
            None => format!("System Wine ({})", sys.bin.display()),
        };
        return Ok(ResolvedRunner::Wine {
            bin: sys.bin.clone(),
            label,
            managed: false,
        });
    }

    if let Some(id) = mode.strip_prefix("managed:") {
        if let Some(r) = inv.managed.iter().find(|r| r.id == id) {
            return Ok(managed_to_resolved(r));
        }
    }

    if let Some(path_str) = mode.strip_prefix("proton:") {
        let p = PathBuf::from(path_str);
        if p.is_file() {
            let label = inv
                .external_protons
                .iter()
                .find(|ep| ep.script == p)
                .map(|ep| ep.name.clone())
                .unwrap_or_else(|| p.display().to_string());
            return Ok(ResolvedRunner::Proton {
                script: p,
                label,
                managed: false,
            });
        }
    }

    // Auto mode (also fallback if a previously selected runner was uninstalled).
    if prefs.prefer_system_wine {
        if let Some(sys) = &inv.system_wine {
            return Ok(system_to_resolved(sys));
        }
        if let Some(r) = pick_best_managed(&inv.managed) {
            return Ok(managed_to_resolved(r));
        }
        if let Some(p) = inv.external_protons.first() {
            return Ok(ResolvedRunner::Proton {
                script: p.script.clone(),
                label: p.name.clone(),
                managed: false,
            });
        }
    } else {
        if let Some(r) = pick_best_managed(&inv.managed) {
            return Ok(managed_to_resolved(r));
        }
        if let Some(p) = inv.external_protons.first() {
            return Ok(ResolvedRunner::Proton {
                script: p.script.clone(),
                label: p.name.clone(),
                managed: false,
            });
        }
        if let Some(sys) = &inv.system_wine {
            return Ok(system_to_resolved(sys));
        }
    }

    Err(
        "No Wine or Proton runner found. Open the Runners tab to install Soda or Wine-Proton, install Steam Proton, or install system Wine."
            .to_string(),
    )
}

fn classify_explicit_runner(path: &Path, source_label: &str) -> Result<ResolvedRunner, String> {
    if !path.is_file() {
        return Err(format!(
            "{source_label} does not exist: {}",
            path.display()
        ));
    }
    let is_proton = path
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.eq_ignore_ascii_case("proton"));
    if is_proton {
        Ok(ResolvedRunner::Proton {
            script: path.to_path_buf(),
            label: format!("{source_label} ({})", path.display()),
            managed: false,
        })
    } else {
        Ok(ResolvedRunner::Wine {
            bin: path.to_path_buf(),
            label: format!("{source_label} ({})", path.display()),
            managed: false,
        })
    }
}

/// Returns `true` when the Linux host has a 32-bit ELF dynamic linker (`lib32-glibc`),
/// required by multilib Wine builds such as Bottles Soda (`i386-unix`).
pub fn host_has_32bit_loader() -> bool {
    #[cfg(target_os = "linux")]
    {
        Path::new("/lib/ld-linux.so.2").exists() || Path::new("/lib32/ld-linux.so.2").exists()
    }
    #[cfg(not(target_os = "linux"))]
    {
        true
    }
}

fn pick_best_managed(managed: &[InstalledRunner]) -> Option<&InstalledRunner> {
    // Prefer pure-WoW64 Kron4ek Wine-Proton first (zero 32-bit host library dependencies),
    // then Soda (only when 32-bit multilib loader exists, or as last resort), then GE-Proton.
    let order: &[RunnerKind] = if host_has_32bit_loader() {
        &[RunnerKind::WineProton, RunnerKind::Soda, RunnerKind::GeProton]
    } else {
        &[RunnerKind::WineProton, RunnerKind::GeProton, RunnerKind::Soda]
    };
    for &kind in order {
        if let Some(r) = managed.iter().find(|m| m.kind == kind) {
            return Some(r);
        }
    }
    managed.first()
}

fn managed_to_resolved(r: &InstalledRunner) -> ResolvedRunner {
    if r.kind.is_proton() {
        ResolvedRunner::Proton {
            script: r.entrypoint.clone(),
            label: format!("{} ({})", r.kind.display_name(), r.version),
            managed: true,
        }
    } else {
        ResolvedRunner::Wine {
            bin: r.entrypoint.clone(),
            label: format!("{} ({})", r.kind.display_name(), r.version),
            managed: true,
        }
    }
}

fn system_to_resolved(sys: &SystemWineInfo) -> ResolvedRunner {
    let label = match &sys.version {
        Some(v) => format!("System Wine ({v})"),
        None => format!("System Wine ({})", sys.bin.display()),
    };
    ResolvedRunner::Wine {
        bin: sys.bin.clone(),
        label,
        managed: false,
    }
}

/// Downloads, verifies (when upstream publishes a checksum file), safely validates,
/// and installs a managed runner or DXVK package into `<runners_dir>`.
pub fn install_runner_release<F>(
    rel: &RunnerRelease,
    runners_dir: &Path,
    downloads_dir: &Path,
    mut on_progress: F,
) -> Result<PathBuf, String>
where
    F: FnMut(RunnerProgress),
{
    fs::create_dir_all(runners_dir)
        .map_err(|e| format!("failed to create {}: {e}", runners_dir.display()))?;
    fs::create_dir_all(downloads_dir)
        .map_err(|e| format!("failed to create {}: {e}", downloads_dir.display()))?;

    let safe_id = sanitize_runner_id(&rel.id);
    let archive_path = downloads_dir.join(format!("{}.part", rel.asset_name));

    on_progress(RunnerProgress {
        kind: rel.kind,
        stage: "Downloading",
        filename: rel.asset_name.clone(),
        downloaded_bytes: 0,
        total_bytes: (rel.size_bytes > 0).then_some(rel.size_bytes),
    });

    // Fetch expected checksum first if upstream provides one.
    let expected_checksum = match (&rel.checksum_url, rel.checksum_kind) {
        (Some(url), Some(kind)) => {
            let text = http_agent(API_TIMEOUT)
                .get(url)
                .set("User-Agent", USER_AGENT)
                .call()
                .map_err(|e| format!("failed to fetch checksum manifest: {e}"))?
                .into_string()
                .map_err(|e| format!("failed to read checksum manifest: {e}"))?;
            let parsed = parse_checksum_file(&text, &rel.asset_name).ok_or_else(|| {
                format!(
                    "checksum manifest did not contain an entry for {}",
                    rel.asset_name
                )
            })?;
            Some((kind, parsed))
        }
        _ => None,
    };

    // Stream download while computing checksum on the fly.
    let resp = http_agent(DOWNLOAD_TIMEOUT)
        .get(&rel.download_url)
        .set("User-Agent", USER_AGENT)
        .call()
        .map_err(|e| format!("download failed for {}: {e}", rel.asset_name))?;
    let total = resp
        .header("Content-Length")
        .and_then(|v| v.parse::<u64>().ok())
        .or_else(|| (rel.size_bytes > 0).then_some(rel.size_bytes));

    let mut reader = resp.into_reader();
    let mut out = File::create(&archive_path)
        .map_err(|e| format!("failed to create {}: {e}", archive_path.display()))?;
    let mut sha256 = Sha256::new();
    let mut sha512 = Sha512::new();
    let mut buf = vec![0u8; 64 * 1024];
    let mut downloaded: u64 = 0;
    let mut last_emit: u64 = 0;

    loop {
        let n = reader
            .read(&mut buf)
            .map_err(|e| format!("download interrupted for {}: {e}", rel.asset_name))?;
        if n == 0 {
            break;
        }
        out.write_all(&buf[..n])
            .map_err(|e| format!("disk write failed for {}: {e}", archive_path.display()))?;
        match expected_checksum.as_ref().map(|(k, _)| *k) {
            Some(ChecksumKind::Sha256) => sha256.update(&buf[..n]),
            Some(ChecksumKind::Sha512) => sha512.update(&buf[..n]),
            None => {}
        }
        downloaded += n as u64;
        if downloaded.saturating_sub(last_emit) >= 512 * 1024 || total == Some(downloaded) {
            last_emit = downloaded;
            on_progress(RunnerProgress {
                kind: rel.kind,
                stage: "Downloading",
                filename: rel.asset_name.clone(),
                downloaded_bytes: downloaded,
                total_bytes: total,
            });
        }
    }
    out.flush()
        .map_err(|e| format!("flush failed for {}: {e}", archive_path.display()))?;
    drop(out);

    if let Some((kind, expected)) = expected_checksum {
        on_progress(RunnerProgress {
            kind: rel.kind,
            stage: "Verifying",
            filename: rel.asset_name.clone(),
            downloaded_bytes: downloaded,
            total_bytes: total,
        });
        let actual = match kind {
            ChecksumKind::Sha256 => hex_lower(&sha256.finalize()),
            ChecksumKind::Sha512 => hex_lower(&sha512.finalize()),
        };
        if actual != expected {
            let _ = fs::remove_file(&archive_path);
            return Err(format!(
                "checksum mismatch for {}: expected {expected}, got {actual}",
                rel.asset_name
            ));
        }
    }

    on_progress(RunnerProgress {
        kind: rel.kind,
        stage: "Extracting",
        filename: rel.asset_name.clone(),
        downloaded_bytes: downloaded,
        total_bytes: total,
    });

    let result = extract_tar_archive_safely(&archive_path, runners_dir, rel, &safe_id);
    let _ = fs::remove_file(&archive_path);

    let final_dir = result?;
    on_progress(RunnerProgress {
        kind: rel.kind,
        stage: "Complete",
        filename: rel.asset_name.clone(),
        downloaded_bytes: downloaded,
        total_bytes: total,
    });
    Ok(final_dir)
}

fn extract_tar_archive_safely(
    archive_path: &Path,
    runners_dir: &Path,
    rel: &RunnerRelease,
    safe_id: &str,
) -> Result<PathBuf, String> {
    // Validate archive entries BEFORE extraction.
    let list_out = Command::new("tar")
        .arg("-tf")
        .arg(archive_path)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("failed to run `tar -tf` (ensure `tar` and `xz` are installed): {e}"))?;
    if !list_out.status.success() {
        let stderr = String::from_utf8_lossy(&list_out.stderr);
        return Err(format!(
            "`tar -tf` failed on {}: {}",
            rel.asset_name,
            stderr.trim()
        ));
    }
    let entries: Vec<String> = String::from_utf8_lossy(&list_out.stdout)
        .lines()
        .map(str::to_string)
        .collect();
    validate_tar_entries(&entries)?;

    let parent_bucket = if rel.kind.is_dxvk() {
        runners_dir.join("dxvk")
    } else {
        runners_dir.join("installed")
    };
    fs::create_dir_all(&parent_bucket)
        .map_err(|e| format!("failed to create {}: {e}", parent_bucket.display()))?;

    let tmp_dir = runners_dir.join(format!(".tmp-{safe_id}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp_dir);
    fs::create_dir_all(&tmp_dir)
        .map_err(|e| format!("failed to create {}: {e}", tmp_dir.display()))?;

    let extract_out = Command::new("tar")
        .arg("-xf")
        .arg(archive_path)
        .arg("--no-same-owner")
        .arg("-C")
        .arg(&tmp_dir)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| {
            let _ = fs::remove_dir_all(&tmp_dir);
            format!("failed to run `tar -xf`: {e}")
        })?;
    if !extract_out.status.success() {
        let stderr = String::from_utf8_lossy(&extract_out.stderr);
        let _ = fs::remove_dir_all(&tmp_dir);
        return Err(format!(
            "extraction failed for {}: {}",
            rel.asset_name,
            stderr.trim()
        ));
    }

    // Unwrap single top-level directory if present.
    let extracted_root = unwrap_single_subdir(&tmp_dir);

    // Verify expected layout inside extracted archive.
    let entrypoint_rel = verify_extracted_runner_layout(rel.kind, &extracted_root).inspect_err(
        |_| {
            let _ = fs::remove_dir_all(&tmp_dir);
        },
    )?;

    if !rel.kind.is_dxvk() {
        let meta = InstalledRunnerMeta {
            id: safe_id.to_string(),
            kind: rel.kind,
            version: rel.version.clone(),
            entrypoint_rel,
            installed_unix: unix_now(),
        };
        if let Ok(json) = serde_json::to_string_pretty(&meta) {
            let _ = fs::write(extracted_root.join("runner.json"), json);
        }
    }

    let final_dir = parent_bucket.join(safe_id);
    if final_dir.exists() {
        let _ = fs::remove_dir_all(&final_dir);
    }
    if extracted_root == tmp_dir {
        fs::rename(&tmp_dir, &final_dir).map_err(|e| {
            let _ = fs::remove_dir_all(&tmp_dir);
            format!("failed to move runner into {}: {e}", final_dir.display())
        })?;
    } else {
        fs::rename(&extracted_root, &final_dir).map_err(|e| {
            let _ = fs::remove_dir_all(&tmp_dir);
            format!("failed to move runner into {}: {e}", final_dir.display())
        })?;
        let _ = fs::remove_dir_all(&tmp_dir);
    }

    Ok(final_dir)
}

fn unwrap_single_subdir(dir: &Path) -> PathBuf {
    let Ok(entries) = fs::read_dir(dir) else {
        return dir.to_path_buf();
    };
    let items: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
    if items.len() == 1 && items[0].is_dir() {
        items[0].clone()
    } else {
        dir.to_path_buf()
    }
}

fn verify_extracted_runner_layout(kind: RunnerKind, root: &Path) -> Result<String, String> {
    if kind.is_dxvk() {
        if root.join("x32").join("d3d9.dll").is_file() {
            return Ok("x32/d3d9.dll".to_string());
        }
        return Err("extracted DXVK archive is missing x32/d3d9.dll".to_string());
    }
    if kind.is_proton() {
        if root.join("proton").is_file() {
            return Ok("proton".to_string());
        }
        return Err("extracted Proton archive is missing `proton` script".to_string());
    }
    for rel in ["bin/wine", "bin/wine64"] {
        if root.join(rel).is_file() {
            return Ok(rel.to_string());
        }
    }
    Err("extracted Wine runner archive is missing bin/wine".to_string())
}

/// Removes an installed managed runner or DXVK package from `<runners_dir>`.
pub fn remove_installed_runner(
    runners_dir: &Path,
    id: &str,
    is_dxvk: bool,
) -> Result<(), String> {
    let safe_id = sanitize_runner_id(id);
    if safe_id != id || id.contains('/') || id.contains('\\') || id.contains("..") {
        return Err(format!("invalid runner id: {id}"));
    }
    let bucket = if is_dxvk { "dxvk" } else { "installed" };
    let target = runners_dir.join(bucket).join(&safe_id);
    if !target.is_dir() {
        return Err(format!("runner '{safe_id}' is not installed"));
    }
    fs::remove_dir_all(&target)
        .map_err(|e| format!("failed to remove {}: {e}", target.display()))
}

/// Ensures `<prefix_dir>` has been initialized with `wineboot --init` when needed.
pub fn ensure_prefix_initialized(wine_bin: &Path, prefix_dir: &Path) -> Result<(), String> {
    let sys32 = prefix_dir.join("drive_c").join("windows").join("system32");
    if sys32.is_dir() {
        return Ok(());
    }
    fs::create_dir_all(prefix_dir)
        .map_err(|e| format!("failed to create prefix {}: {e}", prefix_dir.display()))?;

    let mut cmd = Command::new(wine_bin);
    cmd.arg("wineboot")
        .arg("--init")
        .env("WINEPREFIX", prefix_dir)
        .env("WINEARCH", "win64")
        .env("WINEDLLOVERRIDES", "mscoree,mshtml=")
        .env("WINEDEBUG", "-all")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    if env::var_os("CUPS_SERVER").is_none() {
        cmd.env("CUPS_SERVER", "/nonexistent.sock");
    }

    let out = cmd
        .output()
        .map_err(|e| format!("failed to initialize Wine prefix via {}: {e}", wine_bin.display()))?;
    if !sys32.is_dir() && !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        return Err(format!(
            "wineboot --init failed ({}): {}",
            out.status,
            stderr.trim()
        ));
    }
    Ok(())
}

/// Copies DXVK `x32` and `x64` DLLs into `<prefix_dir>/drive_c/windows/{syswow64,system32}`
/// and records the installed version in `<prefix_dir>/.r1xo-dxvk.json`.
pub fn apply_dxvk_to_prefix(
    dxvk: &InstalledDxvk,
    prefix_dir: &Path,
    wine_bin: Option<&Path>,
) -> Result<usize, String> {
    if let Some(wb) = wine_bin {
        ensure_prefix_initialized(wb, prefix_dir)?;
    }
    let syswow64 = prefix_dir.join("drive_c").join("windows").join("syswow64");
    let system32 = prefix_dir.join("drive_c").join("windows").join("system32");
    fs::create_dir_all(&syswow64)
        .map_err(|e| format!("failed to create {}: {e}", syswow64.display()))?;
    fs::create_dir_all(&system32)
        .map_err(|e| format!("failed to create {}: {e}", system32.display()))?;

    let mut copied = 0usize;
    for dll in DXVK_DLLS {
        let src32 = dxvk.root_dir.join("x32").join(dll);
        if src32.is_file() {
            fs::copy(&src32, syswow64.join(dll))
                .map_err(|e| format!("failed to install 32-bit {dll}: {e}"))?;
            copied += 1;
        }
        let src64 = dxvk.root_dir.join("x64").join(dll);
        if src64.is_file() {
            fs::copy(&src64, system32.join(dll))
                .map_err(|e| format!("failed to install 64-bit {dll}: {e}"))?;
            copied += 1;
        }
    }
    if copied == 0 {
        return Err(format!(
            "no DXVK DLLs found under {}",
            dxvk.root_dir.display()
        ));
    }

    let marker = PrefixDxvkMarker {
        version: dxvk.version.clone(),
        installed_unix: unix_now(),
    };
    if let Ok(json) = serde_json::to_string_pretty(&marker) {
        let _ = fs::write(prefix_dir.join(".r1xo-dxvk.json"), json);
    }
    Ok(copied)
}

/// Ensures DXVK is deployed into `<prefix_dir>` if an installed DXVK version exists
/// and has not already been applied at the current version. Returns `true` if DXVK is
/// active in the prefix.
pub fn ensure_dxvk_in_prefix(
    inv: &LocalRunnerInventory,
    prefix_dir: &Path,
    wine_bin: &Path,
    logs: &mut Vec<String>,
) -> Result<bool, String> {
    let Some(dxvk) = inv.dxvk.first() else {
        return Ok(false);
    };
    let already_applied = inv.prefix_dxvk_version.as_deref() == Some(dxvk.version.as_str())
        && prefix_dir
            .join("drive_c")
            .join("windows")
            .join("syswow64")
            .join("d3d9.dll")
            .is_file();
    if already_applied {
        return Ok(true);
    }
    let copied = apply_dxvk_to_prefix(dxvk, prefix_dir, Some(wine_bin))?;
    logs.push(format!(
        "installed DXVK {} ({copied} DLLs) into {}",
        dxvk.version,
        prefix_dir.display()
    ));
    Ok(true)
}

/// Safely resets (deletes and recreates) a managed Wine prefix directory.
pub fn reset_prefix(prefix_dir: &Path) -> Result<(), String> {
    if prefix_dir.as_os_str().is_empty()
        || prefix_dir == Path::new("/")
        || env::var_os("HOME").is_some_and(|h| Path::new(&h) == prefix_dir)
    {
        return Err(format!(
            "refusing to reset unsafe prefix path: {}",
            prefix_dir.display()
        ));
    }
    if prefix_dir.exists() {
        fs::remove_dir_all(prefix_dir)
            .map_err(|e| format!("failed to remove prefix {}: {e}", prefix_dir.display()))?;
    }
    fs::create_dir_all(prefix_dir)
        .map_err(|e| format!("failed to recreate prefix {}: {e}", prefix_dir.display()))
}

/// Parses Steam's `libraryfolders.vdf` to extract additional library root paths.
pub fn parse_steam_library_folders(vdf: &str) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for line in vdf.lines() {
        let trimmed = line.trim();
        // Format: "path"		"/mnt/games/SteamLibrary"
        let parts: Vec<&str> = trimmed.split('"').collect();
        if parts.len() >= 4 && parts[1].eq_ignore_ascii_case("path") {
            let raw = parts[3].replace("\\\\", "\\");
            if !raw.is_empty() && seen.insert(raw.clone()) {
                out.push(PathBuf::from(raw));
            }
        }
    }
    out
}

/// Merges `WINEDLLOVERRIDES` entries cleanly without duplicating existing keys.
pub fn merge_dll_overrides(existing: Option<&str>, required: &[(&str, &str)]) -> String {
    let mut parts: Vec<String> = existing
        .map(|s| {
            s.split(';')
                .map(str::trim)
                .filter(|p| !p.is_empty())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();

    let existing_keys: HashSet<String> = parts
        .iter()
        .filter_map(|p| p.split_once('=').map(|(k, _)| k))
        .flat_map(|k| k.split(','))
        .map(|k| k.trim().to_ascii_lowercase())
        .collect();

    for &(dll, mode) in required {
        if !existing_keys.contains(&dll.to_ascii_lowercase()) {
            parts.push(format!("{dll}={mode}"));
        }
    }
    parts.join(";")
}

/// Finds the Steam root directory associated with a Proton script, if any.
pub fn find_steam_root_for_proton(proton_path: &Path) -> Option<PathBuf> {
    if let Ok(explicit) = env::var("STEAM_COMPAT_CLIENT_INSTALL_PATH") {
        let p = PathBuf::from(explicit.trim());
        if p.is_dir() {
            return Some(p);
        }
    }
    for ancestor in proton_path.ancestors() {
        if matches!(
            ancestor.file_name().and_then(|n| n.to_str()),
            Some("steamapps") | Some("compatibilitytools.d")
        ) {
            if let Some(root) = ancestor.parent() {
                return Some(root.to_path_buf());
            }
        }
    }
    steam_roots().into_iter().find(|root| root.is_dir())
}

fn steam_roots() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    if let Ok(home) = env::var("HOME") {
        let h = PathBuf::from(home);
        roots.push(h.join(".local/share/Steam"));
        roots.push(h.join(".steam/steam"));
        roots.push(h.join(".var/app/com.valvesoftware.Steam/.local/share/Steam"));
    }
    roots
}

#[cfg(target_os = "linux")]
fn steam_libraries() -> Vec<PathBuf> {
    let mut libs = Vec::new();
    let mut seen = HashSet::new();
    for root in steam_roots() {
        if !root.is_dir() {
            continue;
        }
        let canon = fs::canonicalize(&root).unwrap_or_else(|_| root.clone());
        if seen.insert(canon) {
            libs.push(root.clone());
        }
        let vdf = root.join("steamapps/libraryfolders.vdf");
        if let Ok(raw) = fs::read_to_string(&vdf) {
            for extra in parse_steam_library_folders(&raw) {
                if extra.is_dir() {
                    let c = fs::canonicalize(&extra).unwrap_or_else(|_| extra.clone());
                    if seen.insert(c) {
                        libs.push(extra);
                    }
                }
            }
        }
    }
    libs
}

#[cfg(target_os = "linux")]
fn detect_system_wine() -> Option<SystemWineInfo> {
    let bin = find_on_path("wine64")
        .or_else(|| find_on_path("wine"))
        .or_else(|| {
            ["/usr/bin/wine64", "/usr/bin/wine", "/usr/local/bin/wine"]
                .into_iter()
                .map(PathBuf::from)
                .find(|p| p.is_file())
        })?;
    let version = Command::new(&bin)
        .arg("--version")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .filter(|s| !s.is_empty());
    Some(SystemWineInfo { bin, version })
}

#[cfg(target_os = "linux")]
fn detect_external_protons() -> Vec<ExternalProton> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();

    // 1. User compatibilitytools.d (GE-Proton, Proton-Sarek, etc.)
    for root in steam_roots() {
        let compat = root.join("compatibilitytools.d");
        if let Ok(entries) = fs::read_dir(&compat) {
            for entry in entries.flatten() {
                let script = entry.path().join("proton");
                if script.is_file() {
                    let canon = fs::canonicalize(&script).unwrap_or_else(|_| script.clone());
                    if seen.insert(canon) {
                        out.push(ExternalProton {
                            name: entry.file_name().to_string_lossy().into_owned(),
                            script,
                            source: "compatibilitytools.d".to_string(),
                        });
                    }
                }
            }
        }
    }

    // 2. Steam libraries (`steamapps/common/Proton*`)
    for lib in steam_libraries() {
        let common = lib.join("steamapps/common");
        if let Ok(entries) = fs::read_dir(&common) {
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                if !name.starts_with("Proton") {
                    continue;
                }
                let script = entry.path().join("proton");
                if script.is_file() {
                    let canon = fs::canonicalize(&script).unwrap_or_else(|_| script.clone());
                    if seen.insert(canon) {
                        out.push(ExternalProton {
                            name,
                            script,
                            source: "Steam".to_string(),
                        });
                    }
                }
            }
        }
    }

    out.sort_by(|a, b| b.name.cmp(&a.name));
    out
}

#[cfg(target_os = "linux")]
fn detect_umu_run() -> Option<PathBuf> {
    if let Some(p) = find_on_path("umu-run") {
        return Some(p);
    }
    if let Ok(home) = env::var("HOME") {
        let local = PathBuf::from(home).join(".local/bin/umu-run");
        if local.is_file() {
            return Some(local);
        }
    }
    ["/usr/bin/umu-run", "/usr/local/bin/umu-run"]
        .into_iter()
        .map(PathBuf::from)
        .find(|p| p.is_file())
}

#[cfg(target_os = "linux")]
fn detect_steam_sniper_run() -> Option<PathBuf> {
    for lib in steam_libraries() {
        let run = lib.join("steamapps/common/SteamLinuxRuntime_sniper/run");
        if run.is_file() {
            return Some(run);
        }
    }
    None
}

#[cfg(target_os = "linux")]
fn find_on_path(bin: &str) -> Option<PathBuf> {
    let path_var = env::var_os("PATH")?;
    for dir in env::split_paths(&path_var) {
        let candidate = dir.join(bin);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

fn hex_lower(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write;
        let _ = write!(&mut s, "{b:02x}");
    }
    s
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_asset(name: &str, size: u64) -> GhAsset {
        GhAsset {
            name: name.to_string(),
            browser_download_url: format!("https://example.invalid/{name}"),
            size,
        }
    }

    #[test]
    fn picks_soda_release_skipping_symbols_and_matching_arch() {
        let rels = vec![GhRelease {
            tag_name: "soda-11.0-39-experimental".to_string(),
            draft: false,
            assets: vec![
                mk_asset("SHA256SUMS", 400),
                mk_asset("soda-11.0-39-experimental-x86_64-symbols.tar.xz", 250_000_000),
                mk_asset("soda-11.0-39-experimental-x86_64.tar.xz", 212_000_000),
                mk_asset("soda-11.0-39-experimental-aarch64.tar.xz", 219_000_000),
            ],
        }];
        let x64 = pick_soda_release(&rels, "x86_64").expect("x86_64 soda");
        assert_eq!(x64.asset_name, "soda-11.0-39-experimental-x86_64.tar.xz");
        assert_eq!(x64.checksum_kind, Some(ChecksumKind::Sha256));
        let arm = pick_soda_release(&rels, "aarch64").expect("aarch64 soda");
        assert_eq!(arm.asset_name, "soda-11.0-39-experimental-aarch64.tar.xz");
    }

    #[test]
    fn picks_kron4ek_wow64_and_dxvk_skipping_native() {
        let kron = vec![
            GhRelease {
                tag_name: "11.23".to_string(),
                draft: false,
                assets: vec![mk_asset("wine-11.23-amd64-wow64.tar.xz", 90_000_000)],
            },
            GhRelease {
                tag_name: "proton-11.0-3".to_string(),
                draft: false,
                assets: vec![
                    mk_asset("sha256sums.txt", 300),
                    mk_asset("wine-proton-11.0-3-amd64-wow64.tar.xz", 75_000_000),
                ],
            },
        ];
        let picked = pick_kron4ek_release(&kron, "x86_64").expect("kron4ek proton");
        assert_eq!(picked.id, "wine-proton-11.0-3");
        assert_eq!(picked.asset_name, "wine-proton-11.0-3-amd64-wow64.tar.xz");
        assert!(pick_kron4ek_release(&kron, "aarch64").is_none());

        let dxvk_rels = vec![GhRelease {
            tag_name: "v3.2.1".to_string(),
            draft: false,
            assets: vec![
                mk_asset("dxvk-native-3.2.1-steamrt-sniper.tar.gz", 18_000_000),
                mk_asset("dxvk-3.2.1.tar.gz", 17_800_000),
            ],
        }];
        let dxvk = pick_dxvk_release(&dxvk_rels).expect("dxvk");
        assert_eq!(dxvk.id, "dxvk-3.2.1");
        assert_eq!(dxvk.asset_name, "dxvk-3.2.1.tar.gz");
    }

    #[test]
    fn picks_ge_proton_with_sha512() {
        let rels = vec![GhRelease {
            tag_name: "GE-Proton11-19".to_string(),
            draft: false,
            assets: vec![
                mk_asset("GE-Proton11-19-x86_64.sha512sum", 150),
                mk_asset("GE-Proton11-19-x86_64.tar.gz", 571_000_000),
            ],
        }];
        let ge = pick_ge_proton_release(&rels, "x86_64").expect("ge");
        assert_eq!(ge.checksum_kind, Some(ChecksumKind::Sha512));
        assert!(ge.checksum_url.is_some());
    }

    #[test]
    fn parses_checksum_manifests() {
        let sum = "2183f6b5789c3c19b8aa6d843b7fdcf427261ac2973f1a012c9eb9502162b120  soda-11.0-39-experimental-x86_64.tar.xz\n";
        assert_eq!(
            parse_checksum_file(sum, "soda-11.0-39-experimental-x86_64.tar.xz").as_deref(),
            Some("2183f6b5789c3c19b8aa6d843b7fdcf427261ac2973f1a012c9eb9502162b120")
        );
        assert!(parse_checksum_file(sum, "other.tar.xz").is_none());
    }

    #[test]
    fn validates_tar_entries_against_traversal() {
        assert!(validate_tar_entries(&[
            "soda-11.0/bin/wine".to_string(),
            "soda-11.0/lib64/wine/x86_64-unix/ntdll.so".to_string()
        ])
        .is_ok());
        assert!(validate_tar_entries(&["/etc/passwd".to_string()]).is_err());
        assert!(validate_tar_entries(&["soda/../escape".to_string()]).is_err());
        assert!(validate_tar_entries(&[]).is_err());
    }

    #[test]
    fn parses_steam_library_folders_vdf() {
        let vdf = r#"
"libraryfolders"
{
    "0"
    {
        "path"		"/home/deck/.local/share/Steam"
    }
    "1"
    {
        "path"		"/run/media/mmcblk0p1"
    }
}
"#;
        let libs = parse_steam_library_folders(vdf);
        assert_eq!(
            libs,
            vec![
                PathBuf::from("/home/deck/.local/share/Steam"),
                PathBuf::from("/run/media/mmcblk0p1")
            ]
        );
    }

    #[test]
    fn resolves_runner_precedence_and_prefer_system_wine() {
        let inv = LocalRunnerInventory {
            managed: vec![InstalledRunner {
                id: "soda-11.0-39".to_string(),
                kind: RunnerKind::Soda,
                version: "soda-11.0-39".to_string(),
                root_dir: PathBuf::from("/r/soda"),
                entrypoint: PathBuf::from("/r/soda/bin/wine"),
            }],
            system_wine: Some(SystemWineInfo {
                bin: PathBuf::from("/usr/bin/wine"),
                version: Some("wine-10.0".to_string()),
            }),
            external_protons: vec![ExternalProton {
                name: "Proton 9.0".to_string(),
                script: PathBuf::from("/steam/Proton 9.0/proton"),
                source: "Steam".to_string(),
            }],
            ..Default::default()
        };

        // Default auto: prefers managed Soda over system Wine.
        let mut prefs = WinePrefs::default();
        let chosen = resolve_linux_runner(None, &prefs, &inv).unwrap();
        assert_eq!(chosen.path(), Path::new("/r/soda/bin/wine"));

        // Auto with prefer_system_wine = true: prefers system Wine first.
        prefs.prefer_system_wine = true;
        let chosen_sys = resolve_linux_runner(None, &prefs, &inv).unwrap();
        assert_eq!(chosen_sys.path(), Path::new("/usr/bin/wine"));

        // Explicit system mode overrides even when prefer_system_wine = false.
        prefs.prefer_system_wine = false;
        prefs.runner_mode = "system".to_string();
        let chosen_exp = resolve_linux_runner(None, &prefs, &inv).unwrap();
        assert_eq!(chosen_exp.path(), Path::new("/usr/bin/wine"));
    }

    #[test]
    fn merge_dll_overrides_preserves_existing_and_adds_missing() {
        let out = merge_dll_overrides(
            Some("d3d9=b;foo=n"),
            &[("version", "n,b"), ("d3d9", "n,b"), ("dxgi", "n,b")],
        );
        assert_eq!(out, "d3d9=b;foo=n;version=n,b;dxgi=n,b");
    }

    #[test]
    fn apply_dxvk_copies_32_and_64_dlls_and_writes_marker() {
        let base = env::temp_dir().join(format!("r1xo_dxvk_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let dxvk_dir = base.join("dxvk-3.2.1");
        let prefix = base.join("prefix");
        fs::create_dir_all(dxvk_dir.join("x32")).unwrap();
        fs::create_dir_all(dxvk_dir.join("x64")).unwrap();
        fs::write(dxvk_dir.join("x32/d3d9.dll"), b"32bit").unwrap();
        fs::write(dxvk_dir.join("x64/d3d9.dll"), b"64bit").unwrap();
        fs::write(dxvk_dir.join("x32/dxgi.dll"), b"32dxgi").unwrap();

        let dxvk = InstalledDxvk {
            id: "dxvk-3.2.1".to_string(),
            version: "v3.2.1".to_string(),
            root_dir: dxvk_dir,
        };
        let copied = apply_dxvk_to_prefix(&dxvk, &prefix, None).unwrap();
        assert_eq!(copied, 3);
        assert_eq!(
            fs::read(prefix.join("drive_c/windows/syswow64/d3d9.dll")).unwrap(),
            b"32bit"
        );
        assert_eq!(
            fs::read(prefix.join("drive_c/windows/system32/d3d9.dll")).unwrap(),
            b"64bit"
        );
        assert!(prefix.join(".r1xo-dxvk.json").is_file());
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn reset_prefix_rejects_root_path() {
        assert!(reset_prefix(Path::new("/")).is_err());
    }
}
