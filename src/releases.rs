// SPDX-License-Identifier: GPL-3.0-only
//
// Cloudflare R2 manifest release discovery, master metadata caching, verified
// download, zip-slip-safe extraction, and atomic staging for r1xo-launcher,
// r1xo-client, and r1xo-server.

use std::fmt;
use std::fs::{self, File};
use std::io::{self, BufReader, Read, Write};
use std::path::{Component as PathComponent, Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

pub const DEFAULT_RELEASES_BASE_URL: &str = "https://releases.imaginary.network";
pub const GITHUB_LAUNCHER_REPO: &str = "team-antimony/r1xo-launcher";
pub const GITHUB_CLIENT_REPO: &str = "team-antimony/r1xo-client";
pub const GITHUB_SERVER_REPO: &str = "team-antimony/r1xo-server";
const GITHUB_API_BASE: &str = "https://api.github.com/repos";
const USER_AGENT: &str = concat!("r1xo-launcher/", env!("R1_VERSION"));
const HTTP_TIMEOUT: Duration = Duration::from_secs(15);
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(300);

/// Relative user/runtime state paths preserved verbatim across atomic updates.
const PRESERVED_RELATIVE_PATHS: &[&str] = &[
    "r1xo.ini",
    "client/r1xo.ini",
    "custom_localization.txt",
    "client/custom_localization.txt",
    "profiles",
    "backend/data",
    "backend/state",
    "backend/pki",
    "build/profiles319.sqlite3",
    "steam_api.dll",
    "steam_api64.dll",
    "steam_appid.txt",
    "server/data/local.json",
    "server/data/state/profiles",
    "server/userraw",
    "userraw",
];

/// Base shipped English localization files: when the new release ships
/// `r1xo-english.txt`, the new release copy wins (and legacy `r1_english*.txt`
/// copies are not carried over, migrating existing installs cleanly to one
/// `r1xo-english.txt` file). Only if an incoming archive omits `r1xo-english.txt`
/// altogether is an existing local English file carried over as a fallback.
const PRESERVED_IF_MISSING_PATHS: &[&str] = &[
    "r1xo-english.txt",
    "client/r1xo-english.txt",
    "r1_english_319.txt",
    "r1_english.txt",
    "client/r1_english_319.txt",
    "client/r1_english.txt",
];

/// Mixed shipped+user directories: any file shipped in the new release always
/// replaces the old copy (so changed configs/defaults are never overwritten by
/// stale files), while user-added custom files not present in the new release
/// are carried over.
const PRESERVED_CUSTOM_ONLY_DIRS: &[&str] = &["server/config", "config"];

pub type Result<T> = std::result::Result<T, ReleaseError>;

#[derive(Debug)]
pub enum ReleaseError {
    Http(String),
    Io(io::Error),
    Json(String),
    Zip(String),
    VerificationFailed { expected: String, actual: String },
    ProcessRunning(Component),
    MissingDigest(String),
    InvalidArchivePath(String),
    NotFound(String),
}

impl fmt::Display for ReleaseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Http(msg) => write!(f, "HTTP error: {msg}"),
            Self::Io(err) => write!(f, "I/O error: {err}"),
            Self::Json(msg) => write!(f, "JSON parse error: {msg}"),
            Self::Zip(msg) => write!(f, "Archive error: {msg}"),
            Self::VerificationFailed { expected, actual } => {
                write!(f, "SHA-256 mismatch: expected {expected}, got {actual}")
            }
            Self::ProcessRunning(comp) => {
                write!(f, "Cannot update {comp}: process is currently running")
            }
            Self::MissingDigest(name) => {
                write!(f, "Missing or invalid SHA-256 digest for {name}")
            }
            Self::InvalidArchivePath(path) => {
                write!(f, "Rejected unsafe archive entry path: {path}")
            }
            Self::NotFound(msg) => write!(f, "Not found: {msg}"),
        }
    }
}

impl std::error::Error for ReleaseError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            _ => None,
        }
    }
}

impl From<io::Error> for ReleaseError {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Component {
    Launcher,
    Client,
    Server,
}

impl Component {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Launcher => "launcher",
            Self::Client => "client",
            Self::Server => "server",
        }
    }
}

impl fmt::Display for Component {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Returns the canonical R2 manifest target key for the current OS and architecture.
pub const fn current_platform_target() -> &'static str {
    #[cfg(all(target_os = "windows", target_arch = "x86_64"))]
    {
        "windows-x86_64"
    }
    #[cfg(all(target_os = "windows", target_arch = "x86"))]
    {
        "windows-x86"
    }
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    {
        "linux-x86_64"
    }
    #[cfg(all(target_os = "linux", target_arch = "aarch64"))]
    {
        "linux-aarch64"
    }
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    {
        "macos-aarch64"
    }
    #[cfg(not(any(
        all(target_os = "windows", target_arch = "x86_64"),
        all(target_os = "windows", target_arch = "x86"),
        all(target_os = "linux", target_arch = "x86_64"),
        all(target_os = "linux", target_arch = "aarch64"),
        all(target_os = "macos", target_arch = "aarch64"),
    )))]
    {
        "unknown"
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ReleaseChannel {
    #[default]
    Release,
    Beta,
}

impl ReleaseChannel {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Release => "release",
            Self::Beta => "beta",
        }
    }

    pub fn from_str_lossy(value: &str) -> Self {
        match value.trim().to_ascii_lowercase().as_str() {
            "beta" | "prerelease" | "pre" => Self::Beta,
            _ => Self::Release,
        }
    }
}

impl fmt::Display for ReleaseChannel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Truthful verification status for a release artifact.
///
/// Never report `Ed25519Signed` unless an explicit pinned public key and
/// detached `.sig` have actually been verified.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VerificationLevel {
    Sha256Https,
    Ed25519Signed,
    #[default]
    Unverified,
}

impl VerificationLevel {
    pub fn label(self) -> &'static str {
        match self {
            Self::Sha256Https => "SHA-256 verified (HTTPS)",
            Self::Ed25519Signed => "Ed25519 signed",
            Self::Unverified => "Unverified",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ReleaseAsset {
    pub name: String,
    pub url: String,
    #[serde(default)]
    pub size: Option<u64>,
    #[serde(default)]
    pub sha256: Option<String>,
    #[serde(default)]
    pub sig_url: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ReleaseInfo {
    pub component: Component,
    pub version: String,
    pub tag: String,
    #[serde(default)]
    pub channel: ReleaseChannel,
    #[serde(default)]
    pub prerelease: bool,
    #[serde(default)]
    pub published_at: Option<String>,
    #[serde(default)]
    pub notes: Option<String>,
    pub asset: ReleaseAsset,
    #[serde(default)]
    pub verification: VerificationLevel,
    #[serde(default)]
    pub source: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SupportedBuildSpec {
    #[serde(default)]
    pub name: Option<String>,
    pub build: String,
    #[serde(default)]
    pub version: Option<String>,
    #[serde(default)]
    pub sha256: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct ReleaseManifest {
    pub schema: u32,
    pub channel: ReleaseChannel,
    pub base_url: Option<String>,
    pub launcher: Option<ReleaseInfo>,
    pub client: Option<ReleaseInfo>,
    pub server: Option<ReleaseInfo>,
    pub compat: Option<u32>,
    pub default_master: Option<String>,
    pub supported_builds: Vec<SupportedBuildSpec>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DiscoveryResult {
    pub launcher: Option<ReleaseInfo>,
    #[serde(default)]
    pub launcher_error: Option<String>,
    pub client: Option<ReleaseInfo>,
    #[serde(default)]
    pub client_error: Option<String>,
    pub server: Option<ReleaseInfo>,
    #[serde(default)]
    pub server_error: Option<String>,
    pub compat: Option<u32>,
    pub default_master: Option<String>,
    pub supported_builds: Vec<SupportedBuildSpec>,
    #[serde(default)]
    pub manifest_error: Option<String>,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MasterServerEntry {
    #[serde(default)]
    pub ip: String,
    #[serde(default)]
    pub port: u16,
    #[serde(default)]
    pub address: String,
    #[serde(default)]
    pub reachable: String,
    #[serde(default)]
    pub hostname: String,
    #[serde(default)]
    pub mapname: String,
    #[serde(default)]
    pub gametype: String,
    #[serde(default)]
    pub clients: u32,
    #[serde(default)]
    pub humans: u32,
    #[serde(default)]
    pub maxclients: u32,
    #[serde(default)]
    pub pswrd: bool,
    #[serde(default)]
    pub gamename: String,
    #[serde(default)]
    pub r1_compat: Option<u32>,
    #[serde(default, rename = "mod")]
    pub is_mod: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MasterMetadata {
    pub endpoint: String,
    pub reachable: bool,
    pub status: String,
    #[serde(default)]
    pub uptime_seconds: Option<f64>,
    pub listed_servers: usize,
    pub reachable_servers: usize,
    #[serde(default)]
    pub servers: Vec<MasterServerEntry>,
    pub fetched_at_unix: u64,
    #[serde(default)]
    pub from_cache: bool,
    #[serde(default)]
    pub error: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DownloadStage {
    Downloading,
    Verifying,
    Extracting,
    Swapping,
    Complete,
}

#[derive(Debug, Clone)]
pub struct DownloadProgress {
    pub component: Component,
    pub filename: String,
    pub downloaded_bytes: u64,
    pub total_bytes: Option<u64>,
    pub stage: DownloadStage,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct InstalledComponent {
    pub version: String,
    pub tag: String,
    #[serde(default)]
    pub channel: ReleaseChannel,
    pub sha256: String,
    #[serde(default)]
    pub verification: VerificationLevel,
    pub installed_at_unix: u64,
    #[serde(default)]
    pub key_files: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct InstalledState {
    #[serde(default)]
    pub client: Option<InstalledComponent>,
    #[serde(default)]
    pub server: Option<InstalledComponent>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct VerificationReport {
    pub component: Component,
    pub ok: bool,
    pub installed_version: Option<String>,
    pub expected_sha256: Option<String>,
    pub missing_files: Vec<String>,
    pub message: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AutoUpdateDecision {
    pub update_client: bool,
    pub update_server: bool,
}

fn unix_timestamp_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn http_agent(timeout: Duration) -> ureq::Agent {
    ureq::AgentBuilder::new()
        .timeout(timeout)
        .user_agent(USER_AGENT)
        .build()
}

fn format_ureq_error(url: &str, err: ureq::Error) -> String {
    match err {
        ureq::Error::Status(404, _) => format!("Manifest or resource not found (HTTP 404): {url}"),
        ureq::Error::Status(code @ (403 | 429), _) => {
            format!("Access denied or rate limited (HTTP {code}): {url}")
        }
        ureq::Error::Status(code, resp) => {
            format!("HTTP {code} ({}) for {url}", resp.status_text())
        }
        ureq::Error::Transport(t) => format!("Offline or unreachable ({t})"),
    }
}

fn http_get_string(url: &str, timeout: Duration) -> Result<String> {
    let resp = http_agent(timeout)
        .get(url)
        .set("Accept", "application/json, text/plain, */*")
        .call()
        .map_err(|e| ReleaseError::Http(format_ureq_error(url, e)))?;
    resp.into_string()
        .map_err(|e| ReleaseError::Http(format!("{url}: {e}")))
}

fn is_https_url(url: &str) -> bool {
    url.trim_start().to_ascii_lowercase().starts_with("https://")
}

fn is_valid_sha256_hex(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Parses a `SHA256SUMS.txt` body into `(lowercase_hex_digest, filename)` pairs.
pub fn parse_sha256sums(text: &str) -> Vec<(String, String)> {
    let mut entries = Vec::new();
    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut parts = line.splitn(2, char::is_whitespace);
        let Some(digest) = parts.next() else {
            continue;
        };
        let Some(rest) = parts.next() else {
            continue;
        };
        let digest = digest.trim();
        if !is_valid_sha256_hex(digest) {
            continue;
        }
        let filename = rest.trim().trim_start_matches('*').trim_start_matches("./");
        if filename.is_empty() {
            continue;
        }
        entries.push((digest.to_ascii_lowercase(), filename.to_string()));
    }
    entries
}

/// Resolves the R2 channel manifest URL from an optional base/manifest override.
pub fn resolve_manifest_url(manifest_url: Option<&str>, channel: ReleaseChannel) -> String {
    let raw = manifest_url
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(DEFAULT_RELEASES_BASE_URL);
    let trimmed = raw.trim_end_matches('/');
    if trimmed.to_ascii_lowercase().ends_with(".json") {
        trimmed.to_string()
    } else {
        format!("{trimmed}/channels/{}.json", channel.as_str())
    }
}

fn url_origin(url: &str) -> Option<String> {
    let scheme_end = url.find("://")?;
    let after_scheme = &url[scheme_end + 3..];
    let host_end = after_scheme.find('/').unwrap_or(after_scheme.len());
    Some(url[..scheme_end + 3 + host_end].to_string())
}

#[derive(Debug, Deserialize)]
struct RawAsset {
    name: String,
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    url: Option<String>,
    #[serde(default)]
    size: Option<u64>,
    #[serde(default)]
    sha256: Option<String>,
    #[serde(default)]
    sig_url: Option<String>,
}

#[derive(Debug, Deserialize)]
struct RawLauncherEntry {
    version: String,
    #[serde(default)]
    tag: Option<String>,
    #[serde(default)]
    published_at: Option<String>,
    #[serde(default)]
    notes: Option<String>,
    #[serde(default)]
    targets: std::collections::BTreeMap<String, RawAsset>,
}

#[derive(Debug, Deserialize)]
struct RawComponentEntry {
    version: String,
    #[serde(default)]
    tag: Option<String>,
    #[serde(default)]
    published_at: Option<String>,
    #[serde(default)]
    notes: Option<String>,
    asset: RawAsset,
}

#[derive(Debug, Deserialize)]
struct RawManifest {
    #[serde(default = "default_schema_version")]
    schema: u32,
    #[serde(default)]
    channel: ReleaseChannel,
    #[serde(default)]
    base_url: Option<String>,
    #[serde(default)]
    compat: Option<u32>,
    #[serde(default)]
    default_master: Option<String>,
    #[serde(default)]
    supported_builds: Vec<SupportedBuildSpec>,
    #[serde(default)]
    launcher: Option<RawLauncherEntry>,
    #[serde(default)]
    client: Option<RawComponentEntry>,
    #[serde(default)]
    server: Option<RawComponentEntry>,
}

fn default_schema_version() -> u32 {
    2
}

fn resolve_raw_asset(raw: RawAsset, base_url: &str) -> Option<ReleaseAsset> {
    let url = if let Some(abs) = raw.url.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        abs.to_string()
    } else {
        let rel = raw
            .path
            .as_deref()
            .map(|s| s.trim().trim_start_matches('/'))
            .filter(|s| !s.is_empty())?;
        format!("{}/{}", base_url.trim_end_matches('/'), rel)
    };

    let sha256 = raw
        .sha256
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| is_valid_sha256_hex(s));

    Some(ReleaseAsset {
        name: raw.name,
        url,
        size: raw.size,
        sha256,
        sig_url: raw.sig_url,
    })
}

fn build_release_info(
    component: Component,
    entry: RawComponentEntry,
    channel: ReleaseChannel,
    base_url: &str,
) -> Option<ReleaseInfo> {
    let asset = resolve_raw_asset(entry.asset, base_url)?;
    let verification = if asset.sha256.is_some() && is_https_url(&asset.url) {
        VerificationLevel::Sha256Https
    } else {
        VerificationLevel::Unverified
    };
    let tag = entry.tag.unwrap_or_else(|| format!("v{}", entry.version));
    Some(ReleaseInfo {
        component,
        version: entry.version,
        tag,
        channel,
        prerelease: channel == ReleaseChannel::Beta,
        published_at: entry.published_at,
        notes: entry.notes,
        asset,
        verification,
        source: "r2-manifest".to_string(),
    })
}

/// Parses an R2 `schema: 2` manifest JSON payload, resolving relative asset paths
/// against `base_url`, `manifest_url` origin, or [`DEFAULT_RELEASES_BASE_URL`].
pub fn parse_manifest_json_with_url(
    json_str: &str,
    manifest_url: Option<&str>,
) -> Result<ReleaseManifest> {
    parse_manifest_for_target(json_str, manifest_url, current_platform_target())
}

/// Parses an R2 `schema: 2` manifest JSON payload using `DEFAULT_RELEASES_BASE_URL`
/// as fallback origin when `base_url` is omitted.
pub fn parse_manifest_json(json_str: &str) -> Result<ReleaseManifest> {
    parse_manifest_json_with_url(json_str, None)
}

fn parse_manifest_for_target(
    json_str: &str,
    manifest_url: Option<&str>,
    target: &str,
) -> Result<ReleaseManifest> {
    let raw: RawManifest =
        serde_json::from_str(json_str).map_err(|e| ReleaseError::Json(e.to_string()))?;

    let effective_base = raw
        .base_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.trim_end_matches('/').to_string())
        .or_else(|| manifest_url.and_then(url_origin))
        .unwrap_or_else(|| DEFAULT_RELEASES_BASE_URL.to_string());

    let launcher = raw.launcher.and_then(|mut entry| {
        let raw_asset = entry.targets.remove(target)?;
        build_release_info(
            Component::Launcher,
            RawComponentEntry {
                version: entry.version,
                tag: entry.tag,
                published_at: entry.published_at,
                notes: entry.notes,
                asset: raw_asset,
            },
            raw.channel,
            &effective_base,
        )
    });

    let client = raw
        .client
        .and_then(|entry| build_release_info(Component::Client, entry, raw.channel, &effective_base));

    let server = raw
        .server
        .and_then(|entry| build_release_info(Component::Server, entry, raw.channel, &effective_base));

    Ok(ReleaseManifest {
        schema: raw.schema,
        channel: raw.channel,
        base_url: raw.base_url,
        launcher,
        client,
        server,
        compat: raw.compat,
        default_master: raw.default_master,
        supported_builds: raw.supported_builds,
    })
}

#[derive(Debug, Deserialize)]
struct GitHubAsset {
    name: String,
    browser_download_url: String,
    #[serde(default)]
    size: Option<u64>,
    #[serde(default)]
    digest: Option<String>,
}

#[derive(Debug, Deserialize)]
struct GitHubRelease {
    tag_name: String,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    prerelease: bool,
    #[serde(default)]
    published_at: Option<String>,
    #[serde(default)]
    body: Option<String>,
    #[serde(default)]
    assets: Vec<GitHubAsset>,
}

fn github_asset_sha256(asset: &GitHubAsset, sums: &[(String, String)]) -> Option<String> {
    if let Some(raw) = asset.digest.as_deref() {
        let hex = raw
            .trim()
            .strip_prefix("sha256:")
            .unwrap_or(raw.trim());
        if is_valid_sha256_hex(hex) {
            return Some(hex.to_ascii_lowercase());
        }
    }
    sums.iter()
        .find(|(_, name)| name.eq_ignore_ascii_case(&asset.name))
        .map(|(h, _)| h.clone())
}

fn build_github_release_info(
    component: Component,
    rel: &GitHubRelease,
    asset: &GitHubAsset,
    sums: &[(String, String)],
    channel: ReleaseChannel,
) -> ReleaseInfo {
    let sha256 = github_asset_sha256(asset, sums);
    let verification = if is_https_url(&asset.browser_download_url) && sha256.is_some() {
        VerificationLevel::Sha256Https
    } else {
        VerificationLevel::Unverified
    };
    let tag = rel.tag_name.trim().to_string();
    let version = tag.strip_prefix('v').unwrap_or(&tag).to_string();
    let notes = rel
        .body
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string());
    ReleaseInfo {
        component,
        version,
        tag,
        channel,
        prerelease: rel.prerelease,
        published_at: rel.published_at.clone(),
        notes,
        asset: ReleaseAsset {
            name: asset.name.clone(),
            url: asset.browser_download_url.clone(),
            size: asset.size,
            sha256,
            sig_url: None,
        },
        verification,
        source: "github-releases".to_string(),
    }
}

fn is_auxiliary_archive_name(low: &str) -> bool {
    low.ends_with("-symbols.zip")
        || low.ends_with("-debug.zip")
        || low.ends_with("-pdb.zip")
        || low.contains("-symbols-")
}

fn parse_github_release_for_components(
    rel: &GitHubRelease,
    sums: &[(String, String)],
    channel: ReleaseChannel,
    target: &str,
) -> (Option<ReleaseInfo>, Option<ReleaseInfo>, Option<ReleaseInfo>) {
    let target_suffix = format!("-{target}.zip").to_ascii_lowercase();
    let launcher = rel
        .assets
        .iter()
        .find(|a| {
            let low = a.name.to_ascii_lowercase();
            low.starts_with("r1xo-launcher-")
                && low.ends_with(&target_suffix)
                && !is_auxiliary_archive_name(&low)
        })
        .map(|a| build_github_release_info(Component::Launcher, rel, a, sums, channel));

    let client = rel
        .assets
        .iter()
        .find(|a| {
            let low = a.name.to_ascii_lowercase();
            low.starts_with("r1xo-client-")
                && low.ends_with(".zip")
                && !is_auxiliary_archive_name(&low)
        })
        .map(|a| build_github_release_info(Component::Client, rel, a, sums, channel));

    let server = rel
        .assets
        .iter()
        .find(|a| {
            let low = a.name.to_ascii_lowercase();
            low.starts_with("r1xo-server-")
                && low.ends_with(".zip")
                && !is_auxiliary_archive_name(&low)
        })
        .map(|a| build_github_release_info(Component::Server, rel, a, sums, channel));

    (launcher, client, server)
}

fn fetch_github_release(repo: &str, channel: ReleaseChannel) -> Result<(GitHubRelease, Vec<(String, String)>)> {
    let url = match channel {
        ReleaseChannel::Release => format!("{GITHUB_API_BASE}/{repo}/releases/latest"),
        ReleaseChannel::Beta => format!("{GITHUB_API_BASE}/{repo}/releases?per_page=10"),
    };
    let resp = http_agent(HTTP_TIMEOUT)
        .get(&url)
        .set("Accept", "application/vnd.github+json")
        .call()
        .map_err(|e| ReleaseError::Http(format_ureq_error(&url, e)))?;
    let body = resp
        .into_string()
        .map_err(|e| ReleaseError::Http(format!("{url}: {e}")))?;

    let rel: GitHubRelease = match channel {
        ReleaseChannel::Release => {
            serde_json::from_str(&body).map_err(|e| ReleaseError::Json(e.to_string()))?
        }
        ReleaseChannel::Beta => {
            let list: Vec<GitHubRelease> =
                serde_json::from_str(&body).map_err(|e| ReleaseError::Json(e.to_string()))?;
            list.into_iter()
                .find(|r| !r.draft)
                .ok_or_else(|| ReleaseError::NotFound(format!("No non-draft release in {repo}")))?
        }
    };

    // Fetch SHA256SUMS.txt only if any zip asset lacks an inline GitHub digest.
    let needs_sums = rel.assets.iter().any(|a| {
        a.name.to_ascii_lowercase().ends_with(".zip")
            && a.digest
                .as_deref()
                .and_then(|d| d.trim().strip_prefix("sha256:"))
                .map_or(true, |h| !is_valid_sha256_hex(h))
    });
    let mut sums = Vec::new();
    if needs_sums {
        if let Some(sums_asset) = rel
            .assets
            .iter()
            .find(|a| a.name.eq_ignore_ascii_case("SHA256SUMS.txt"))
        {
            if let Ok(text) = http_get_string(&sums_asset.browser_download_url, HTTP_TIMEOUT) {
                sums = parse_sha256sums(&text);
            }
        }
    }

    Ok((rel, sums))
}

fn discover_from_r2_manifest(manifest_url: Option<&str>, channel: ReleaseChannel) -> DiscoveryResult {
    let mut out = DiscoveryResult::default();
    let url = resolve_manifest_url(manifest_url, channel);

    match http_get_string(&url, HTTP_TIMEOUT)
        .and_then(|body| parse_manifest_json_with_url(&body, Some(&url)))
    {
        Ok(manifest) => {
            out.launcher = manifest.launcher;
            out.client = manifest.client;
            out.server = manifest.server;
            out.compat = manifest.compat;
            out.default_master = manifest.default_master;
            out.supported_builds = manifest.supported_builds;

            if out.launcher.is_none() {
                let msg = format!(
                    "No launcher build listed for target '{}'",
                    current_platform_target()
                );
                out.launcher_error = Some(msg.clone());
                out.warnings.push(msg);
            }
            if out.client.is_none() {
                let msg = format!("No {channel} client release listed in manifest");
                out.client_error = Some(msg.clone());
                out.warnings.push(msg);
            }
            if out.server.is_none() {
                let msg = format!("No {channel} server release listed in manifest");
                out.server_error = Some(msg.clone());
                out.warnings.push(msg);
            }
        }
        Err(err) => {
            let msg = format!("Manifest fetch failed ({err})");
            out.manifest_error = Some(msg.clone());
            out.launcher_error = Some(msg.clone());
            out.client_error = Some(msg.clone());
            out.server_error = Some(msg.clone());
            out.warnings.push(msg);
        }
    }

    out
}

/// Discovers launcher, client, and server releases from the latest tagged GitHub
/// Releases (`team-antimony/r1xo-launcher`, `team-antimony/r1xo-client`, and
/// `team-antimony/r1xo-server`), falling back to `r1xo-client` for the launcher
/// until `r1xo-launcher` has a tagged release and to the Cloudflare R2 channel
/// manifest if GitHub is unreachable or rate-limited.
/// An explicit `--manifest-url` / `R1XO_MANIFEST_URL` override uses that manifest directly.
/// Offline-safe: never panics if unreachable.
pub fn discover_releases(manifest_url: Option<&str>, channel: ReleaseChannel) -> DiscoveryResult {
    if manifest_url.map(str::trim).is_some_and(|s| !s.is_empty()) {
        return discover_from_r2_manifest(manifest_url, channel);
    }

    let mut out = DiscoveryResult::default();
    let target = current_platform_target();
    let mut gh_ok = false;

    let mut launcher_err: Option<String> = None;
    match fetch_github_release(GITHUB_LAUNCHER_REPO, channel) {
        Ok((rel, sums)) => {
            gh_ok = true;
            let (launcher, _, _) =
                parse_github_release_for_components(&rel, &sums, channel, target);
            out.launcher = launcher;
            if out.launcher.is_none() {
                launcher_err = Some(format!(
                    "No launcher build in {} {} for target '{target}'",
                    GITHUB_LAUNCHER_REPO, rel.tag_name
                ));
            }
        }
        Err(err) => {
            launcher_err = Some(format!("GitHub launcher release check failed ({err})"));
        }
    }

    match fetch_github_release(GITHUB_CLIENT_REPO, channel) {
        Ok((rel, sums)) => {
            gh_ok = true;
            let (client_launcher, client, _) =
                parse_github_release_for_components(&rel, &sums, channel, target);
            if out.launcher.is_none() {
                if let Some(fallback_launcher) = client_launcher {
                    out.launcher = Some(fallback_launcher);
                    launcher_err = None;
                }
            }
            out.client = client;
            if out.client.is_none() {
                let msg = format!(
                    "No client archive in {} {}",
                    GITHUB_CLIENT_REPO, rel.tag_name
                );
                out.client_error = Some(msg.clone());
                out.warnings.push(msg);
            }
        }
        Err(err) => {
            let msg = format!("GitHub client release check failed ({err})");
            out.client_error = Some(msg.clone());
            out.warnings.push(msg);
        }
    }

    if out.launcher.is_none() {
        if let Some(msg) = launcher_err {
            out.launcher_error = Some(msg.clone());
            out.warnings.push(msg);
        }
    }

    match fetch_github_release(GITHUB_SERVER_REPO, channel) {
        Ok((rel, sums)) => {
            gh_ok = true;
            let (_, _, server) =
                parse_github_release_for_components(&rel, &sums, channel, target);
            out.server = server;
            if out.server.is_none() {
                let msg = format!(
                    "No server archive in {} {}",
                    GITHUB_SERVER_REPO, rel.tag_name
                );
                out.server_error = Some(msg.clone());
                out.warnings.push(msg);
            }
        }
        Err(err) => {
            let msg = format!("GitHub server release check failed ({err})");
            out.server_error = Some(msg.clone());
            out.warnings.push(msg);
        }
    }

    if !gh_ok {
        let fallback = discover_from_r2_manifest(None, channel);
        if fallback.launcher.is_some() || fallback.client.is_some() || fallback.server.is_some() {
            return fallback;
        }
    } else if out.launcher.is_none() || out.client.is_none() || out.server.is_none() {
        let fallback = discover_from_r2_manifest(None, channel);
        merge_r2_fallback(&mut out, fallback);
    }

    out
}

fn merge_r2_fallback(out: &mut DiscoveryResult, fallback: DiscoveryResult) {
    if out.launcher.is_none() && fallback.launcher.is_some() {
        out.launcher = fallback.launcher;
        if let Some(err) = out.launcher_error.take() {
            out.warnings.retain(|w| w != &err);
        }
    }
    if out.client.is_none() && fallback.client.is_some() {
        out.client = fallback.client;
        if let Some(err) = out.client_error.take() {
            out.warnings.retain(|w| w != &err);
        }
    }
    if out.server.is_none() && fallback.server.is_some() {
        out.server = fallback.server;
        if let Some(err) = out.server_error.take() {
            out.warnings.retain(|w| w != &err);
        }
    }
    if out.compat.is_none() {
        out.compat = fallback.compat;
    }
    if out.default_master.is_none() {
        out.default_master = fallback.default_master;
    }
    if out.supported_builds.is_empty() {
        out.supported_builds = fallback.supported_builds;
    }
}

#[derive(Debug, Deserialize)]
struct HealthResponse {
    #[serde(default)]
    status: String,
    #[serde(default)]
    uptime_seconds: Option<f64>,
    #[serde(default)]
    servers: Option<HealthServersCounts>,
}

#[derive(Debug, Default, Deserialize)]
struct HealthServersCounts {
    #[serde(default)]
    listed: usize,
    #[serde(default)]
    reachable: usize,
}

#[derive(Debug, Deserialize)]
struct ServersApiResponse {
    #[serde(default)]
    servers: Vec<MasterServerEntry>,
}

fn master_http_candidates(master: &str) -> Vec<String> {
    let trimmed = master.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return Vec::new();
    }
    if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        return vec![trimmed.to_string()];
    }

    let (host, port) = match trimmed.rsplit_once(':') {
        Some((h, p)) if !h.is_empty() && p.chars().all(|c| c.is_ascii_digit()) => (h, Some(p)),
        _ => (trimmed, None),
    };

    let mut urls = vec![format!("https://{host}")];
    if port == Some("20810") {
        urls.push(format!("http://{host}:20811"));
    } else if let Some(p) = port {
        urls.push(format!("http://{host}:{p}"));
    } else {
        urls.push(format!("http://{host}:20811"));
    }
    urls
}

fn master_cache_path(staging_root: &Path) -> PathBuf {
    staging_root.join("metadata").join("master_cache.json")
}

/// Loads previously cached master metadata from `<staging>/metadata/master_cache.json`.
pub fn load_cached_master_metadata(staging_root: &Path) -> Option<MasterMetadata> {
    let path = master_cache_path(staging_root);
    let data = fs::read_to_string(path).ok()?;
    let mut meta: MasterMetadata = serde_json::from_str(&data).ok()?;
    meta.from_cache = true;
    Some(meta)
}

/// Fetches `GET /health` and `GET /api/v1/servers` from the configured master
/// and caches the result in `<staging>/metadata/master_cache.json`.
pub fn fetch_master_metadata(master: &str, staging_root: &Path) -> MasterMetadata {
    let candidates = master_http_candidates(master);
    let mut last_err = String::from("No master endpoint configured");

    for base in &candidates {
        let health_url = format!("{base}/health");
        let servers_url = format!("{base}/api/v1/servers");

        let health_res = http_get_string(&health_url, HTTP_TIMEOUT).and_then(|s| {
            serde_json::from_str::<HealthResponse>(&s).map_err(|e| ReleaseError::Json(e.to_string()))
        });

        let servers_res = http_get_string(&servers_url, HTTP_TIMEOUT).and_then(|s| {
            serde_json::from_str::<ServersApiResponse>(&s)
                .map_err(|e| ReleaseError::Json(e.to_string()))
        });

        match (health_res, servers_res) {
            (Ok(health), Ok(servers_resp)) => {
                let counts = health.servers.unwrap_or_default();
                let meta = MasterMetadata {
                    endpoint: base.clone(),
                    reachable: true,
                    status: if health.status.is_empty() {
                        "ok".to_string()
                    } else {
                        health.status
                    },
                    uptime_seconds: health.uptime_seconds,
                    listed_servers: counts.listed.max(servers_resp.servers.len()),
                    reachable_servers: counts.reachable,
                    servers: servers_resp.servers,
                    fetched_at_unix: unix_timestamp_now(),
                    from_cache: false,
                    error: None,
                };
                if let Some(parent) = master_cache_path(staging_root).parent() {
                    let _ = fs::create_dir_all(parent);
                }
                if let Ok(json) = serde_json::to_string_pretty(&meta) {
                    let _ = fs::write(master_cache_path(staging_root), json);
                }
                return meta;
            }
            (Err(e), _) | (_, Err(e)) => {
                last_err = e.to_string();
            }
        }
    }

    if let Some(mut cached) = load_cached_master_metadata(staging_root) {
        cached.reachable = false;
        cached.from_cache = true;
        cached.error = Some(last_err);
        return cached;
    }

    MasterMetadata {
        endpoint: master.to_string(),
        reachable: false,
        status: "unreachable".to_string(),
        uptime_seconds: None,
        listed_servers: 0,
        reachable_servers: 0,
        servers: Vec::new(),
        fetched_at_unix: unix_timestamp_now(),
        from_cache: false,
        error: Some(last_err),
    }
}

fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        s.push(HEX[(b >> 4) as usize] as char);
        s.push(HEX[(b & 0x0f) as usize] as char);
    }
    s
}

/// Computes the lowercase hex SHA-256 of a file on disk using streaming reads.
pub fn compute_file_sha256(path: &Path) -> Result<String> {
    let file = File::open(path)?;
    let mut reader = BufReader::new(file);
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = reader.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex_encode(&hasher.finalize()))
}

/// Verifies `actual` against `expected_sha256`, deleting `part_path` on mismatch.
pub fn verify_digest_or_delete_part(
    part_path: &Path,
    actual: &str,
    expected_sha256: Option<&str>,
) -> Result<()> {
    if let Some(expected) = expected_sha256 {
        let expected_norm = expected.trim().to_ascii_lowercase();
        if actual != expected_norm {
            let _ = fs::remove_file(part_path);
            return Err(ReleaseError::VerificationFailed {
                expected: expected_norm,
                actual: actual.to_string(),
            });
        }
    }
    Ok(())
}

/// Streams a download to `<part_path>`, verifies `expected_sha256` if provided,
/// and deletes `<part_path>` on mismatch.
pub fn stream_download_and_verify<F>(
    url: &str,
    part_path: &Path,
    component: Component,
    filename: &str,
    expected_sha256: Option<&str>,
    mut on_progress: F,
) -> Result<String>
where
    F: FnMut(DownloadProgress),
{
    if let Some(parent) = part_path.parent() {
        fs::create_dir_all(parent)?;
    }

    let resp = http_agent(DOWNLOAD_TIMEOUT)
        .get(url)
        .call()
        .map_err(|e| ReleaseError::Http(format!("{url}: {e}")))?;

    let total_bytes = resp
        .header("content-length")
        .and_then(|v| v.parse::<u64>().ok());

    let mut reader = resp.into_reader();
    let mut out = File::create(part_path)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    let mut downloaded = 0u64;

    loop {
        let n = match reader.read(&mut buf) {
            Ok(n) => n,
            Err(e) => {
                drop(out);
                let _ = fs::remove_file(part_path);
                return Err(ReleaseError::Io(e));
            }
        };
        if n == 0 {
            break;
        }
        if let Err(e) = out.write_all(&buf[..n]) {
            drop(out);
            let _ = fs::remove_file(part_path);
            return Err(ReleaseError::Io(e));
        }
        hasher.update(&buf[..n]);
        downloaded += n as u64;
        on_progress(DownloadProgress {
            component,
            filename: filename.to_string(),
            downloaded_bytes: downloaded,
            total_bytes,
            stage: DownloadStage::Downloading,
        });
    }
    out.flush()?;
    drop(out);

    on_progress(DownloadProgress {
        component,
        filename: filename.to_string(),
        downloaded_bytes: downloaded,
        total_bytes,
        stage: DownloadStage::Verifying,
    });

    let actual = hex_encode(&hasher.finalize());
    verify_digest_or_delete_part(part_path, &actual, expected_sha256)?;

    Ok(actual)
}

/// Extracts a ZIP archive safely into `dest_dir`, rejecting any zip-slip path
/// traversal (`..`, absolute paths, or Windows prefixes).
pub fn extract_zip_safe(archive_path: &Path, dest_dir: &Path) -> Result<Vec<String>> {
    let file = File::open(archive_path)?;
    let mut archive =
        zip::ZipArchive::new(file).map_err(|e| ReleaseError::Zip(e.to_string()))?;

    if dest_dir.exists() {
        remove_dir_all_with_retry(dest_dir)?;
    }
    fs::create_dir_all(dest_dir)?;

    let mut extracted_files = Vec::new();
    for i in 0..archive.len() {
        let mut entry = archive
            .by_index(i)
            .map_err(|e| ReleaseError::Zip(e.to_string()))?;

        let raw_name = entry.name().to_string();
        let rel_path = entry
            .enclosed_name()
            .ok_or_else(|| ReleaseError::InvalidArchivePath(raw_name.clone()))?;

        if rel_path.components().any(|c| {
            matches!(
                c,
                PathComponent::ParentDir | PathComponent::RootDir | PathComponent::Prefix(_)
            )
        }) {
            return Err(ReleaseError::InvalidArchivePath(raw_name));
        }

        let target_path = dest_dir.join(&rel_path);
        if entry.is_dir() {
            fs::create_dir_all(&target_path)?;
        } else {
            if let Some(parent) = target_path.parent() {
                fs::create_dir_all(parent)?;
            }
            let mut outfile = File::create(&target_path)?;
            io::copy(&mut entry, &mut outfile)?;
            extracted_files.push(rel_path.to_string_lossy().replace('\\', "/"));
        }
    }

    Ok(extracted_files)
}

fn copy_dir_recursive(src: &Path, dst: &Path) -> io::Result<()> {
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let ty = entry.file_type()?;
        let dst_path = dst.join(entry.file_name());
        if ty.is_dir() {
            copy_dir_recursive(&entry.path(), &dst_path)?;
        } else {
            fs::copy(entry.path(), dst_path)?;
        }
    }
    Ok(())
}

fn copy_dir_custom_only(src: &Path, dst: &Path) -> io::Result<()> {
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let ty = entry.file_type()?;
        let dst_path = dst.join(entry.file_name());
        if ty.is_dir() {
            copy_dir_custom_only(&entry.path(), &dst_path)?;
        } else if !dst_path.exists() {
            fs::copy(entry.path(), dst_path)?;
        }
    }
    Ok(())
}

fn remove_dir_all_with_retry(path: &Path) -> io::Result<()> {
    if !path.exists() {
        return Ok(());
    }
    let mut last_err = None;
    for attempt in 0..5 {
        match fs::remove_dir_all(path) {
            Ok(()) => return Ok(()),
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(err) => {
                last_err = Some(err);
                if attempt < 4 {
                    std::thread::sleep(Duration::from_millis(100));
                }
            }
        }
    }
    Err(last_err.unwrap_or_else(|| io::Error::other("failed to remove directory")))
}

fn preserve_user_state(existing_dir: &Path, new_dir: &Path) -> io::Result<()> {
    for rel in PRESERVED_RELATIVE_PATHS {
        let src = existing_dir.join(rel);
        if !src.exists() {
            continue;
        }
        let dst = new_dir.join(rel);
        if dst.exists() {
            if dst.is_dir() {
                fs::remove_dir_all(&dst)?;
            } else {
                fs::remove_file(&dst)?;
            }
        }
        if let Some(parent) = dst.parent() {
            fs::create_dir_all(parent)?;
        }
        if src.is_dir() {
            copy_dir_recursive(&src, &dst)?;
        } else {
            fs::copy(&src, &dst)?;
        }
    }
    let incoming_ships_official_english = new_dir.join("r1xo-english.txt").is_file()
        || new_dir.join("client/r1xo-english.txt").is_file();
    if !incoming_ships_official_english {
        for rel in PRESERVED_IF_MISSING_PATHS {
            let src = existing_dir.join(rel);
            if !src.is_file() {
                continue;
            }
            let dst = new_dir.join(rel);
            if dst.exists() {
                continue;
            }
            if let Some(parent) = dst.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::copy(&src, &dst)?;
        }
    }
    for rel in PRESERVED_CUSTOM_ONLY_DIRS {
        let src = existing_dir.join(rel);
        if !src.is_dir() {
            continue;
        }
        let dst = new_dir.join(rel);
        copy_dir_custom_only(&src, &dst)?;
    }
    Ok(())
}

fn move_dir_contents(src: &Path, dst: &Path) -> io::Result<()> {
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let src_path = entry.path();
        let dst_path = dst.join(entry.file_name());
        if src_path.is_dir() {
            if dst_path.is_dir() {
                move_dir_contents(&src_path, &dst_path)?;
                let _ = fs::remove_dir(&src_path);
            } else {
                if dst_path.exists() {
                    let _ = fs::remove_file(&dst_path);
                }
                if fs::rename(&src_path, &dst_path).is_err() {
                    copy_dir_recursive(&src_path, &dst_path)?;
                    remove_dir_all_with_retry(&src_path)?;
                }
            }
        } else {
            if dst_path.exists() {
                let _ = fs::remove_file(&dst_path);
            }
            if fs::rename(&src_path, &dst_path).is_err() {
                fs::copy(&src_path, &dst_path)?;
                let _ = fs::remove_file(&src_path);
            }
        }
    }
    Ok(())
}

/// Flattens common archive wrapper layouts inside `unpack_dir` so staged
/// components always land at `<staging>/<component>/`:
/// 1. Unwraps any single top-level wrapper folder (e.g. `r1xo-client/`, `r1xo-server/`).
/// 2. For `Server`: hoists nested `server/` when `server/start-server.ps1` or `server/bin/`
///    is present and no `bin/` or `start-server.ps1` exists at the root.
/// 3. For `Client`: merges nested `client/` DLL folder into the root when `client/r1xo.dll`
///    exists and no `r1xo.dll` exists at the root.
pub fn normalize_unpacked_component_dir(unpack_dir: &Path, component: Component) -> io::Result<()> {
    // 1. Strip single-directory wrapper(s) (up to 2 levels defensively).
    for _ in 0..2 {
        let entries: Vec<_> = fs::read_dir(unpack_dir)?
            .filter_map(|e| e.ok())
            .collect();
        if entries.len() == 1 && entries[0].path().is_dir() {
            let wrapper = entries[0].path();
            move_dir_contents(&wrapper, unpack_dir)?;
            let _ = remove_dir_all_with_retry(&wrapper);
        } else {
            break;
        }
    }

    // 2. Drop-in server archives place runtime files under `server/`.
    if component == Component::Server {
        let nested_server = unpack_dir.join("server");
        let root_ready = unpack_dir.join("bin").is_dir()
            || unpack_dir.join("start-server.ps1").is_file()
            || unpack_dir.join("start-server.sh").is_file();
        let nested_ready = nested_server.is_dir()
            && (nested_server.join("bin").is_dir()
                || nested_server.join("start-server.ps1").is_file()
                || nested_server.join("start-server.sh").is_file());
        if !root_ready && nested_ready {
            move_dir_contents(&nested_server, unpack_dir)?;
            let _ = remove_dir_all_with_retry(&nested_server);
        }
    }

    // 3. Drop-in client archives place DLLs under `client/` alongside `backend/` and `python/`.
    if component == Component::Client {
        let nested_client = unpack_dir.join("client");
        let root_has_dll = unpack_dir.join("r1xo.dll").is_file();
        let nested_has_dll = nested_client.join("r1xo.dll").is_file();
        if !root_has_dll && nested_has_dll {
            move_dir_contents(&nested_client, unpack_dir)?;
            let _ = remove_dir_all_with_retry(&nested_client);
        }
    }

    Ok(())
}

/// Validates that a normalized unpacked component directory actually carries its
/// required runtime payload before atomically swapping it over an existing install
/// (preventing a symbols-only or incomplete archive from wiping `<staging>/<component>/`).
pub fn validate_unpacked_component_dir(unpack_dir: &Path, component: Component) -> Result<()> {
    match component {
        Component::Client => {
            if !unpack_dir.join("r1xo.dll").is_file() {
                return Err(ReleaseError::Zip(
                    "invalid client release archive: missing r1xo.dll".to_string(),
                ));
            }
        }
        Component::Server => {
            let has_dedrun = unpack_dir.join("bin").join("r1xo_dedrun.exe").is_file()
                || unpack_dir.join("bin").join("r1xo_dedrun").is_file();
            let has_legacy = unpack_dir.join("bin").join("codoMP_319.exe").is_file()
                || unpack_dir.join("bin").join("codoMP_319").is_file();
            let has_bin = has_dedrun || has_legacy;
            let has_launcher = unpack_dir.join("start-server.ps1").is_file()
                || unpack_dir.join("start-server.sh").is_file();
            if !has_bin || !has_launcher {
                return Err(ReleaseError::Zip(
                    "invalid server release archive: missing bin/r1xo_dedrun(.exe) or start-server script".to_string(),
                ));
            }
            if has_dedrun && !unpack_dir.join("manifest.json").is_file() {
                return Err(ReleaseError::Zip(
                    "invalid server release archive: missing manifest.json for r1xo_dedrun".to_string(),
                ));
            }
        }
        Component::Launcher => {}
    }
    Ok(())
}

fn collect_relative_files(base: &Path, dir: &Path, out: &mut Vec<String>, limit: usize) {
    if out.len() >= limit {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut paths: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
    paths.sort();
    for p in paths {
        if out.len() >= limit {
            break;
        }
        if p.is_dir() {
            collect_relative_files(base, &p, out, limit);
        } else if let Ok(rel) = p.strip_prefix(base) {
            out.push(rel.to_string_lossy().replace('\\', "/"));
        }
    }
}

fn rename_with_retry(src: &Path, dst: &Path) -> io::Result<()> {
    let mut last_err = None;
    for attempt in 0..6 {
        match fs::rename(src, dst) {
            Ok(()) => return Ok(()),
            Err(err) if err.kind() == io::ErrorKind::PermissionDenied => {
                last_err = Some(err);
                if attempt < 5 {
                    std::thread::sleep(Duration::from_millis(150));
                }
            }
            Err(err) => return Err(err),
        }
    }
    Err(last_err.unwrap_or_else(|| io::Error::other("failed to rename directory")))
}

/// Atomically swaps `unpack_dir` into `target_dir` while preserving user/runtime state
/// and discarding all removed or changed files from the previous release.
pub fn atomic_swap_component_dir(unpack_dir: &Path, target_dir: &Path) -> Result<()> {
    if let Some(parent) = target_dir.parent() {
        fs::create_dir_all(parent)?;
    }

    let backup_dir = target_dir.with_extension("bak");
    if backup_dir.exists() {
        remove_dir_all_with_retry(&backup_dir)?;
    }

    if target_dir.exists() {
        preserve_user_state(target_dir, unpack_dir)?;

        match rename_with_retry(target_dir, &backup_dir) {
            Ok(()) => {
                if let Err(err) = rename_with_retry(unpack_dir, target_dir) {
                    let _ = rename_with_retry(&backup_dir, target_dir);
                    return Err(ReleaseError::Io(io::Error::new(
                        err.kind(),
                        format!(
                            "failed to swap {} into {}: {err} (close the game/backend if running)",
                            unpack_dir.display(),
                            target_dir.display()
                        ),
                    )));
                }
                let _ = remove_dir_all_with_retry(&backup_dir);
            }
            Err(err) if err.kind() == io::ErrorKind::PermissionDenied => {
                // On Windows, an open directory handle (Explorer/terminal cwd or AV scan)
                // blocks renaming the folder even when individual files are writable.
                // Fall back to overlaying files in place.
                if let Err(overlay_err) = move_dir_contents(unpack_dir, target_dir) {
                    return Err(ReleaseError::Io(io::Error::new(
                        overlay_err.kind(),
                        format!(
                            "failed to update {}: {overlay_err} (close the game/backend if running)",
                            target_dir.display()
                        ),
                    )));
                }
                let _ = remove_dir_all_with_retry(unpack_dir);
            }
            Err(err) => return Err(ReleaseError::Io(err)),
        }
    } else {
        rename_with_retry(unpack_dir, target_dir)?;
    }

    Ok(())
}

fn installed_json_path(staging_root: &Path) -> PathBuf {
    staging_root.join("metadata").join("installed.json")
}

/// Loads `<staging>/metadata/installed.json`. Returns default if missing or unreadable.
pub fn load_installed_state(staging_root: &Path) -> InstalledState {
    let path = installed_json_path(staging_root);
    fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

/// Persists `<staging>/metadata/installed.json`.
pub fn save_installed_state(staging_root: &Path, state: &InstalledState) -> Result<()> {
    let path = installed_json_path(staging_root);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let json =
        serde_json::to_string_pretty(state).map_err(|e| ReleaseError::Json(e.to_string()))?;
    let tmp_path = path.with_extension("json.tmp");
    fs::write(&tmp_path, json)?;
    if path.exists() {
        fs::remove_file(&path)?;
    }
    fs::rename(tmp_path, path)?;
    Ok(())
}

/// Downloads and SHA-256-verifies a launcher update zip into
/// `<staging>/downloads/<filename>` without overwriting the running binary.
pub fn download_launcher_update<F>(
    staging_root: &Path,
    release: &ReleaseInfo,
    mut on_progress: F,
) -> Result<PathBuf>
where
    F: FnMut(DownloadProgress),
{
    let expected = release
        .asset
        .sha256
        .as_deref()
        .filter(|s| is_valid_sha256_hex(s))
        .ok_or_else(|| ReleaseError::MissingDigest(release.asset.name.clone()))?;

    let safe_name = crate::paths::sanitize_asset_filename(&release.asset.name);
    let downloads_dir = staging_root.join("downloads");
    let part_path = downloads_dir.join(format!("{safe_name}.part"));
    let final_path = downloads_dir.join(&safe_name);

    stream_download_and_verify(
        &release.asset.url,
        &part_path,
        Component::Launcher,
        &safe_name,
        Some(expected),
        &mut on_progress,
    )?;

    if final_path.exists() {
        fs::remove_file(&final_path)?;
    }
    fs::rename(&part_path, &final_path)?;

    on_progress(DownloadProgress {
        component: Component::Launcher,
        filename: safe_name.to_string(),
        downloaded_bytes: release.asset.size.unwrap_or(0),
        total_bytes: release.asset.size,
        stage: DownloadStage::Complete,
    });

    Ok(final_path)
}

/// Result of a verified in-place launcher self-update.
#[derive(Debug, Clone)]
pub struct SelfUpdateOutcome {
    pub version: String,
    pub tag: String,
    pub exe_path: PathBuf,
    pub backup_path: Option<PathBuf>,
}

/// Returns the expected launcher executable filename for the current OS.
pub const fn launcher_exe_filename() -> &'static str {
    #[cfg(windows)]
    {
        "r1xo.exe"
    }
    #[cfg(not(windows))]
    {
        "r1xo"
    }
}

/// Removes a leftover `<current_exe>.old` backup created during a prior Windows
/// in-place self-update. Safe to call unconditionally at startup.
pub fn cleanup_stale_self_update_backup() {
    if let Ok(exe) = std::env::current_exe() {
        let old = self_update_backup_path(&exe);
        if old.is_file() {
            let _ = fs::remove_file(&old);
        }
    }
}

fn self_update_backup_path(exe_path: &Path) -> PathBuf {
    let mut name = exe_path
        .file_name()
        .map(|s| s.to_os_string())
        .unwrap_or_else(|| launcher_exe_filename().into());
    name.push(".old");
    exe_path.with_file_name(name)
}

fn self_update_staged_path(exe_path: &Path) -> PathBuf {
    let mut name = exe_path
        .file_name()
        .map(|s| s.to_os_string())
        .unwrap_or_else(|| launcher_exe_filename().into());
    name.push(".new");
    exe_path.with_file_name(name)
}

fn validate_launcher_binary_header(path: &Path) -> Result<()> {
    let mut file = File::open(path)?;
    let mut magic = [0u8; 4];
    let n = file.read(&mut magic)?;
    if n < 2 {
        return Err(ReleaseError::Zip(format!(
            "extracted launcher binary is empty or truncated: {}",
            path.display()
        )));
    }
    #[cfg(windows)]
    let valid = magic[0] == b'M' && magic[1] == b'Z';
    #[cfg(not(windows))]
    let valid = n == 4
        && (magic == [0x7f, b'E', b'L', b'F']
            || magic == [0xcf, 0xfa, 0xed, 0xfe]
            || magic == [0xfe, 0xed, 0xfa, 0xcf]
            || magic == [0xca, 0xfe, 0xba, 0xbe]);
    if !valid {
        return Err(ReleaseError::Zip(format!(
            "extracted launcher binary has invalid executable header: {}",
            path.display()
        )));
    }
    Ok(())
}

fn find_launcher_binary_in_dir(dir: &Path) -> Option<PathBuf> {
    let expected = launcher_exe_filename();
    let direct = dir.join(expected);
    if direct.is_file() {
        return Some(direct);
    }
    let entries = fs::read_dir(dir).ok()?;
    for entry in entries.flatten() {
        let p = entry.path();
        if p.is_dir() {
            let nested = p.join(expected);
            if nested.is_file() {
                return Some(nested);
            }
        }
    }
    None
}

/// Atomically replaces `target_exe` with `new_bin` on the same filesystem.
///
/// On Windows, a running executable cannot be overwritten or deleted, but it
/// *can* be renamed; we rename `target_exe` to `<target_exe>.old`, move the new
/// binary into place, and roll back if the second rename fails.
pub fn swap_executable_in_place(new_bin: &Path, target_exe: &Path) -> Result<Option<PathBuf>> {
    validate_launcher_binary_header(new_bin)?;

    let staged_new = self_update_staged_path(target_exe);
    if staged_new.exists() {
        let _ = fs::remove_file(&staged_new);
    }
    fs::copy(new_bin, &staged_new)?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let perms = fs::Permissions::from_mode(0o755);
        fs::set_permissions(&staged_new, perms)?;
    }

    #[cfg(windows)]
    {
        let backup = self_update_backup_path(target_exe);
        if backup.exists() {
            let _ = fs::remove_file(&backup);
        }
        if target_exe.exists() {
            if let Err(err) = fs::rename(target_exe, &backup) {
                let _ = fs::remove_file(&staged_new);
                return Err(err.into());
            }
        }
        if let Err(err) = fs::rename(&staged_new, target_exe) {
            // Roll back the original executable so the installation is never broken.
            if backup.exists() && !target_exe.exists() {
                let _ = fs::rename(&backup, target_exe);
            }
            let _ = fs::remove_file(&staged_new);
            return Err(err.into());
        }
        Ok(backup.exists().then_some(backup))
    }

    #[cfg(not(windows))]
    {
        if let Err(err) = fs::rename(&staged_new, target_exe) {
            let _ = fs::remove_file(&staged_new);
            return Err(err.into());
        }
        Ok(None)
    }
}

/// Downloads, SHA-256 verifies, safely extracts, and swaps the running launcher
/// executable in-place.
pub fn apply_launcher_self_update<F>(
    staging_root: &Path,
    release: &ReleaseInfo,
    mut on_progress: F,
) -> Result<SelfUpdateOutcome>
where
    F: FnMut(DownloadProgress),
{
    let zip_path = download_launcher_update(staging_root, release, &mut on_progress)?;
    let safe_name = crate::paths::sanitize_asset_filename(&release.asset.name);
    let unpack_dir = staging_root.join("downloads").join("unpack_launcher");

    on_progress(DownloadProgress {
        component: Component::Launcher,
        filename: safe_name.clone(),
        downloaded_bytes: release.asset.size.unwrap_or(0),
        total_bytes: release.asset.size,
        stage: DownloadStage::Extracting,
    });

    if let Err(err) = extract_zip_safe(&zip_path, &unpack_dir) {
        let _ = remove_dir_all_with_retry(&unpack_dir);
        return Err(err);
    }

    let Some(new_bin) = find_launcher_binary_in_dir(&unpack_dir) else {
        let _ = remove_dir_all_with_retry(&unpack_dir);
        return Err(ReleaseError::NotFound(format!(
            "Launcher archive '{}' did not contain '{}'",
            release.asset.name,
            launcher_exe_filename()
        )));
    };

    let current_exe = std::env::current_exe()?;

    on_progress(DownloadProgress {
        component: Component::Launcher,
        filename: safe_name.clone(),
        downloaded_bytes: release.asset.size.unwrap_or(0),
        total_bytes: release.asset.size,
        stage: DownloadStage::Swapping,
    });

    let backup_path = match swap_executable_in_place(&new_bin, &current_exe) {
        Ok(b) => b,
        Err(err) => {
            let _ = remove_dir_all_with_retry(&unpack_dir);
            return Err(err);
        }
    };

    let _ = remove_dir_all_with_retry(&unpack_dir);
    let _ = fs::remove_file(&zip_path);

    on_progress(DownloadProgress {
        component: Component::Launcher,
        filename: safe_name,
        downloaded_bytes: release.asset.size.unwrap_or(0),
        total_bytes: release.asset.size,
        stage: DownloadStage::Complete,
    });

    Ok(SelfUpdateOutcome {
        version: release.version.clone(),
        tag: release.tag.clone(),
        exe_path: current_exe,
        backup_path,
    })
}

/// Spawns the newly updated launcher binary with the current process arguments
/// (excluding `--update-launcher`).
pub fn relaunch_current_exe(exe_path: &Path) -> io::Result<()> {
    let args: Vec<std::ffi::OsString> = std::env::args_os()
        .skip(1)
        .filter(|a| a != "--update-launcher")
        .collect();
    std::process::Command::new(exe_path).args(args).spawn()?;
    Ok(())
}

/// Downloads, SHA-256 verifies, safely extracts, and atomically stages a release.
pub fn download_verify_and_stage<F>(
    staging_root: &Path,
    release: &ReleaseInfo,
    is_process_running: bool,
    mut on_progress: F,
) -> Result<InstalledComponent>
where
    F: FnMut(DownloadProgress),
{
    if is_process_running {
        return Err(ReleaseError::ProcessRunning(release.component));
    }
    if release.component == Component::Launcher {
        return Err(ReleaseError::NotFound(
            "Use download_launcher_update for launcher self-updates".to_string(),
        ));
    }

    let safe_name = crate::paths::sanitize_asset_filename(&release.asset.name);
    let downloads_dir = staging_root.join("downloads");
    let part_path = downloads_dir.join(format!("{safe_name}.part"));
    let unpack_dir = downloads_dir.join(format!("unpack_{}", release.component));
    let target_dir = staging_root.join(release.component.as_str());

    let actual_sha256 = stream_download_and_verify(
        &release.asset.url,
        &part_path,
        release.component,
        &safe_name,
        release.asset.sha256.as_deref(),
        &mut on_progress,
    )?;

    on_progress(DownloadProgress {
        component: release.component,
        filename: safe_name.clone(),
        downloaded_bytes: release.asset.size.unwrap_or(0),
        total_bytes: release.asset.size,
        stage: DownloadStage::Extracting,
    });

    if let Err(err) = extract_zip_safe(&part_path, &unpack_dir) {
        let _ = remove_dir_all_with_retry(&unpack_dir);
        return Err(err);
    }
    let _ = fs::remove_file(&part_path);

    if let Err(err) = normalize_unpacked_component_dir(&unpack_dir, release.component) {
        let _ = remove_dir_all_with_retry(&unpack_dir);
        return Err(err.into());
    }
    if let Err(err) = validate_unpacked_component_dir(&unpack_dir, release.component) {
        let _ = remove_dir_all_with_retry(&unpack_dir);
        return Err(err);
    }
    let mut key_files = Vec::new();
    collect_relative_files(&unpack_dir, &unpack_dir, &mut key_files, 16);

    on_progress(DownloadProgress {
        component: release.component,
        filename: safe_name.to_string(),
        downloaded_bytes: release.asset.size.unwrap_or(0),
        total_bytes: release.asset.size,
        stage: DownloadStage::Swapping,
    });

    if let Err(err) = atomic_swap_component_dir(&unpack_dir, &target_dir) {
        let _ = remove_dir_all_with_retry(&unpack_dir);
        return Err(err);
    }

    let installed = InstalledComponent {
        version: release.version.clone(),
        tag: release.tag.clone(),
        channel: release.channel,
        sha256: actual_sha256,
        verification: if release.asset.sha256.is_some() {
            release.verification
        } else {
            VerificationLevel::Unverified
        },
        installed_at_unix: unix_timestamp_now(),
        key_files,
    };

    let mut state = load_installed_state(staging_root);
    match release.component {
        Component::Client => state.client = Some(installed.clone()),
        Component::Server => state.server = Some(installed.clone()),
        Component::Launcher => {}
    }
    save_installed_state(staging_root, &state)?;

    on_progress(DownloadProgress {
        component: release.component,
        filename: safe_name.to_string(),
        downloaded_bytes: release.asset.size.unwrap_or(0),
        total_bytes: release.asset.size,
        stage: DownloadStage::Complete,
    });

    Ok(installed)
}

/// Re-checks `<staging>/metadata/installed.json` and key staged files on disk.
pub fn verify_installed(staging_root: &Path, component: Component) -> VerificationReport {
    if component == Component::Launcher {
        return VerificationReport {
            component,
            ok: true,
            installed_version: Some(env!("R1_VERSION").to_string()),
            expected_sha256: None,
            missing_files: Vec::new(),
            message: format!("launcher {} running", env!("R1_VERSION")),
        };
    }

    let state = load_installed_state(staging_root);
    let entry = match component {
        Component::Client => state.client,
        Component::Server => state.server,
        Component::Launcher => None,
    };

    let Some(installed) = entry else {
        return VerificationReport {
            component,
            ok: false,
            installed_version: None,
            expected_sha256: None,
            missing_files: Vec::new(),
            message: format!("No installed {component} metadata found"),
        };
    };

    let comp_dir = staging_root.join(component.as_str());
    if !comp_dir.is_dir() {
        return VerificationReport {
            component,
            ok: false,
            installed_version: Some(installed.version),
            expected_sha256: Some(installed.sha256),
            missing_files: installed.key_files,
            message: format!("Staged directory missing: {}", comp_dir.display()),
        };
    }

    let missing_files: Vec<String> = installed
        .key_files
        .iter()
        .filter(|rel| !comp_dir.join(rel).exists())
        .cloned()
        .collect();

    if !missing_files.is_empty() {
        return VerificationReport {
            component,
            ok: false,
            installed_version: Some(installed.version),
            expected_sha256: Some(installed.sha256),
            missing_files: missing_files.clone(),
            message: format!("{} staged file(s) missing", missing_files.len()),
        };
    }

    VerificationReport {
        component,
        ok: true,
        installed_version: Some(installed.version.clone()),
        expected_sha256: Some(installed.sha256),
        missing_files: Vec::new(),
        message: format!("{component} {} verified on disk", installed.version),
    }
}

/// Returns true when a build channel represents a local/development build
/// rather than a tagged CI release (`R1_RELEASE=1` sets `R1_BUILD_CHANNEL=release`).
pub fn is_dev_build_channel(channel: &str) -> bool {
    !channel.trim().eq_ignore_ascii_case("release")
}

/// Returns true when this launcher binary was compiled as a dev build.
/// Dev builds ignore launcher self-updates and background auto-updates so
/// local work is never overwritten by older tagged releases.
pub fn is_dev_build() -> bool {
    is_dev_build_channel(env!("R1_BUILD_CHANNEL"))
}

/// Evaluates whether client/server should auto-update given user prefs and overrides.
pub fn evaluate_auto_update(
    auto_update_client: bool,
    auto_update_server: bool,
    no_auto_update_override: bool,
    installed: &InstalledState,
    discovered: &DiscoveryResult,
) -> AutoUpdateDecision {
    if no_auto_update_override {
        return AutoUpdateDecision {
            update_client: false,
            update_server: false,
        };
    }

    let needs_update = |cur: Option<&InstalledComponent>, remote: Option<&ReleaseInfo>| -> bool {
        match (cur, remote) {
            (_, None) => false,
            (None, Some(_)) => true,
            (Some(c), Some(r)) => c.version != r.version || c.tag != r.tag,
        }
    };

    AutoUpdateDecision {
        update_client: auto_update_client
            && needs_update(installed.client.as_ref(), discovered.client.as_ref()),
        update_server: auto_update_server
            && needs_update(installed.server.as_ref(), discovered.server.as_ref()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_test_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "r1xo_releases_test_{}_{}_{}",
            name,
            std::process::id(),
            unix_timestamp_now()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn test_parse_sha256sums() {
        let input = "\
# comment line
0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef  ./r1xo-client.zip
FEDCBA9876543210FEDCBA9876543210FEDCBA9876543210FEDCBA9876543210 *r1xo-server.zip
short_bad_hash  ignored.zip
";
        let parsed = parse_sha256sums(input);
        assert_eq!(parsed.len(), 2);
        assert_eq!(
            parsed[0],
            (
                "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef".to_string(),
                "r1xo-client.zip".to_string()
            )
        );
        assert_eq!(
            parsed[1],
            (
                "fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210".to_string(),
                "r1xo-server.zip".to_string()
            )
        );
    }

    #[test]
    fn test_resolve_manifest_url() {
        assert_eq!(
            resolve_manifest_url(None, ReleaseChannel::Release),
            "https://releases.imaginary.network/channels/release.json"
        );
        assert_eq!(
            resolve_manifest_url(Some("https://cdn.example.com/"), ReleaseChannel::Beta),
            "https://cdn.example.com/channels/beta.json"
        );
        assert_eq!(
            resolve_manifest_url(
                Some("https://cdn.example.com/custom.json"),
                ReleaseChannel::Release
            ),
            "https://cdn.example.com/custom.json"
        );
    }

    #[test]
    fn test_parse_r2_schema2_manifest_and_target_selection() {
        let json = r#"{
            "schema": 2,
            "channel": "release",
            "base_url": "https://releases.imaginary.network",
            "compat": 1,
            "default_master": "master.imaginary.network:20810",
            "supported_builds": [{"name": "CoDOL 3.19", "build": "1649370"}],
            "launcher": {
                "version": "0.5.0",
                "published_at": "2026-12-07T00:00:00Z",
                "notes": "Launcher update",
                "targets": {
                    "windows-x86_64": {
                        "name": "r1xo-launcher-0.5.0-windows-x86_64.zip",
                        "path": "launcher/0.5.0/r1xo-launcher-0.5.0-windows-x86_64.zip",
                        "size": 2048092,
                        "sha256": "1111111111111111111111111111111111111111111111111111111111111111"
                    },
                    "windows-x86": {
                        "name": "r1xo-launcher-0.5.0-windows-x86.zip",
                        "path": "launcher/0.5.0/r1xo-launcher-0.5.0-windows-x86.zip",
                        "size": 1755046,
                        "sha256": "2222222222222222222222222222222222222222222222222222222222222222"
                    }
                }
            },
            "client": {
                "version": "0.5.1",
                "asset": {
                    "name": "r1xo-client-0.5.1.zip",
                    "path": "client/0.5.1/r1xo-client-0.5.1.zip",
                    "size": 31296672,
                    "sha256": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
                }
            },
            "server": {
                "version": "0.5.2",
                "asset": {
                    "name": "r1xo-server-0.5.2.zip",
                    "url": "https://mirror.example.com/r1xo-server-0.5.2.zip",
                    "size": 10972971,
                    "sha256": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
                }
            }
        }"#;

        let manifest = parse_manifest_for_target(json, None, "windows-x86").expect("valid manifest");
        assert_eq!(manifest.schema, 2);
        assert_eq!(manifest.compat, Some(1));
        assert_eq!(
            manifest.default_master.as_deref(),
            Some("master.imaginary.network:20810")
        );
        assert_eq!(manifest.supported_builds.len(), 1);

        let launcher = manifest.launcher.expect("launcher entry");
        assert_eq!(launcher.version, "0.5.0");
        assert_eq!(
            launcher.asset.url,
            "https://releases.imaginary.network/launcher/0.5.0/r1xo-launcher-0.5.0-windows-x86.zip"
        );
        assert_eq!(launcher.verification, VerificationLevel::Sha256Https);

        let client = manifest.client.expect("client entry");
        assert_eq!(client.version, "0.5.1");
        assert_eq!(
            client.asset.url,
            "https://releases.imaginary.network/client/0.5.1/r1xo-client-0.5.1.zip"
        );
        assert_eq!(client.verification, VerificationLevel::Sha256Https);

        let server = manifest.server.expect("server entry");
        assert_eq!(server.version, "0.5.2");
        assert_eq!(
            server.asset.url,
            "https://mirror.example.com/r1xo-server-0.5.2.zip"
        );
        assert_eq!(server.verification, VerificationLevel::Sha256Https);
    }

    #[test]
    fn test_parse_manifest_origin_fallback_when_base_url_omitted() {
        let json = r#"{
            "schema": 2,
            "channel": "beta",
            "client": {
                "version": "0.6.0-beta.1",
                "asset": {
                    "name": "r1xo-client-0.6.0-beta.1.zip",
                    "path": "/client/0.6.0-beta.1/r1xo-client-0.6.0-beta.1.zip",
                    "sha256": "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc"
                }
            }
        }"#;
        let manifest = parse_manifest_json_with_url(
            json,
            Some("https://staging.example.org/channels/beta.json"),
        )
        .expect("valid manifest");
        let client = manifest.client.expect("client");
        assert_eq!(
            client.asset.url,
            "https://staging.example.org/client/0.6.0-beta.1/r1xo-client-0.6.0-beta.1.zip"
        );
        assert!(client.prerelease);
    }

    #[test]
    fn test_zip_slip_rejection() {
        let root = temp_test_dir("zip_slip");
        let zip_path = root.join("evil.zip");
        let unpack_dir = root.join("unpack");

        {
            let f = File::create(&zip_path).unwrap();
            let mut zw = zip::ZipWriter::new(f);
            let opts = zip::write::SimpleFileOptions::default();
            zw.start_file("../escaped.txt", opts).unwrap();
            zw.write_all(b"pwned").unwrap();
            zw.finish().unwrap();
        }

        let res = extract_zip_safe(&zip_path, &unpack_dir);
        assert!(matches!(res, Err(ReleaseError::InvalidArchivePath(_))));
        assert!(!root.join("escaped.txt").exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn test_sha256_mismatch_rejection_and_cleanup() {
        let root = temp_test_dir("sha_mismatch");
        let part_path = root.join("sample.zip.part");
        fs::write(&part_path, b"hello world").unwrap();
        let actual = compute_file_sha256(&part_path).unwrap();
        assert_eq!(
            actual,
            "b94d27b9934d3e08a52e52d7da7dabfac484efe37a5380ee9088f7ace2efcde9"
        );

        let res = verify_digest_or_delete_part(
            &part_path,
            &actual,
            Some("0000000000000000000000000000000000000000000000000000000000000000"),
        );
        assert!(matches!(res, Err(ReleaseError::VerificationFailed { .. })));
        assert!(!part_path.exists(), ".part file must be deleted on mismatch");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn test_atomic_swap_preserves_user_state() {
        let root = temp_test_dir("atomic_swap");
        let target = root.join("client");
        let unpack = root.join("unpack_client");

        fs::create_dir_all(target.join("profiles")).unwrap();
        fs::create_dir_all(target.join("backend/data")).unwrap();
        fs::create_dir_all(target.join("backend/state")).unwrap();
        fs::create_dir_all(target.join("build")).unwrap();
        fs::write(target.join("r1xo.ini"), b"[r1xo]\nname=User\n").unwrap();
        fs::write(target.join("profiles/default.ini"), b"fov=90\n").unwrap();
        fs::write(target.join("backend/data/profiles.sqlite3"), b"sqlite-data").unwrap();
        fs::write(target.join("backend/state/tokens.json"), b"{}").unwrap();
        fs::write(target.join("build/profiles319.sqlite3"), b"sqlite").unwrap();
        fs::write(target.join("old_bin.dll"), b"old").unwrap();

        fs::create_dir_all(&unpack).unwrap();
        fs::write(unpack.join("r1xo.ini"), b"[r1xo]\nname=Default\n").unwrap();
        fs::write(unpack.join("new_bin.dll"), b"new").unwrap();

        atomic_swap_component_dir(&unpack, &target).unwrap();

        assert_eq!(
            fs::read_to_string(target.join("r1xo.ini")).unwrap(),
            "[r1xo]\nname=User\n"
        );
        assert_eq!(
            fs::read_to_string(target.join("profiles/default.ini")).unwrap(),
            "fov=90\n"
        );
        assert!(target.join("backend/data/profiles.sqlite3").exists());
        assert!(target.join("backend/state/tokens.json").exists());
        assert!(target.join("build/profiles319.sqlite3").exists());
        assert!(target.join("new_bin.dll").exists());
        assert!(!target.join("old_bin.dll").exists());
        assert!(!unpack.exists());
        assert!(!target.with_extension("bak").exists());

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn test_atomic_swap_replaces_changed_shipped_files_and_cleans_stale_ones() {
        let root = temp_test_dir("atomic_swap_cleanup");
        let target = root.join("server");
        let unpack = root.join("unpack_server");

        // Old server install with a shipped config, a user custom config, stale pre-0.4.0 IWD,
        // and runtime user state.
        fs::create_dir_all(target.join("server/config")).unwrap();
        fs::create_dir_all(target.join("server/data/base/main")).unwrap();
        fs::create_dir_all(target.join("server/data/state/profiles")).unwrap();
        fs::write(target.join("server/config/codomp319.cfg"), b"old default cfg\n").unwrap();
        fs::write(target.join("server/config/custom_admin.cfg"), b"set sv_hostname \"Mine\"\n")
            .unwrap();
        fs::write(target.join("server/data/base/main/iw_model_00.iwd"), b"stale").unwrap();
        fs::write(target.join("server/data/local.json"), b"{\"GameDir\":\"D:\\\\game\"}").unwrap();
        fs::write(target.join("server/data/state/profiles/p1.json"), b"{\"xp\":999}").unwrap();

        // New release updates codomp319.cfg, adds 319ref, and drops iw_model_00.iwd.
        fs::create_dir_all(unpack.join("server/config")).unwrap();
        fs::create_dir_all(unpack.join("server/data/319ref/mp")).unwrap();
        fs::write(unpack.join("server/config/codomp319.cfg"), b"new default cfg\n").unwrap();
        fs::write(
            unpack.join("server/data/319ref/mp/constConfigStrings_mp.csv"),
            b"4289,damage_feedback\n",
        )
        .unwrap();

        atomic_swap_component_dir(&unpack, &target).unwrap();

        // Changed shipped file MUST be updated, not overwritten by old copy.
        assert_eq!(
            fs::read_to_string(target.join("server/config/codomp319.cfg")).unwrap(),
            "new default cfg\n"
        );
        // Custom user config MUST survive.
        assert_eq!(
            fs::read_to_string(target.join("server/config/custom_admin.cfg")).unwrap(),
            "set sv_hostname \"Mine\"\n"
        );
        // Stale removed file MUST be gone; new file MUST be present.
        assert!(!target.join("server/data/base/main/iw_model_00.iwd").exists());
        assert!(target.join("server/data/319ref/mp/constConfigStrings_mp.csv").exists());
        // Server user state MUST survive.
        assert!(target.join("server/data/local.json").exists());
        assert!(target.join("server/data/state/profiles/p1.json").exists());
        assert!(!target.with_extension("bak").exists());
        assert!(!unpack.exists());

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn test_verify_installed_and_auto_update_policy() {
        let root = temp_test_dir("verify_installed");
        fs::create_dir_all(root.join("client")).unwrap();
        fs::write(root.join("client/r1xo.dll"), b"dll").unwrap();

        let state = InstalledState {
            client: Some(InstalledComponent {
                version: "1.0.0".to_string(),
                tag: "v1.0.0".to_string(),
                channel: ReleaseChannel::Release,
                sha256: "abc".to_string(),
                verification: VerificationLevel::Sha256Https,
                installed_at_unix: 1,
                key_files: vec!["r1xo.dll".to_string()],
            }),
            server: None,
        };
        save_installed_state(&root, &state).unwrap();

        let ok_report = verify_installed(&root, Component::Client);
        assert!(ok_report.ok);

        let discovered = DiscoveryResult {
            client: Some(ReleaseInfo {
                component: Component::Client,
                version: "1.1.0".to_string(),
                tag: "v1.1.0".to_string(),
                channel: ReleaseChannel::Release,
                prerelease: false,
                published_at: None,
                notes: None,
                asset: ReleaseAsset {
                    name: "r1xo-client.zip".to_string(),
                    url: "https://example.com/c.zip".to_string(),
                    size: None,
                    sha256: None,
                    sig_url: None,
                },
                verification: VerificationLevel::Sha256Https,
                source: "r2-manifest".to_string(),
            }),
            ..Default::default()
        };

        let d1 = evaluate_auto_update(true, false, false, &state, &discovered);
        assert_eq!(
            d1,
            AutoUpdateDecision {
                update_client: true,
                update_server: false
            }
        );

        let d2 = evaluate_auto_update(true, true, true, &state, &discovered);
        assert_eq!(
            d2,
            AutoUpdateDecision {
                update_client: false,
                update_server: false
            }
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn test_is_dev_build_channel() {
        assert!(is_dev_build_channel("dev"));
        assert!(is_dev_build_channel("ptb"));
        assert!(is_dev_build_channel(""));
        assert!(!is_dev_build_channel("release"));
        assert!(!is_dev_build_channel("RELEASE"));
    }

    #[test]
    fn test_atomic_swap_stages_flat_archive_directly() {
        let root = temp_test_dir("flat_zip");
        let zip_path = root.join("flat.zip");
        let unpack = root.join("unpack_server");
        let target = root.join("server");

        {
            let f = File::create(&zip_path).unwrap();
            let mut zw = zip::ZipWriter::new(f);
            let opts = zip::write::SimpleFileOptions::default();
            zw.start_file("codoMP_319.exe", opts).unwrap();
            zw.write_all(b"exe").unwrap();
            zw.start_file("server/config/server.cfg", opts).unwrap();
            zw.write_all(b"cfg").unwrap();
            zw.finish().unwrap();
        }

        let files = extract_zip_safe(&zip_path, &unpack).unwrap();
        atomic_swap_component_dir(&unpack, &target).unwrap();

        assert!(target.join("codoMP_319.exe").is_file());
        assert!(target.join("server/config/server.cfg").is_file());
        assert!(!unpack.exists());
        assert_eq!(files, vec!["codoMP_319.exe", "server/config/server.cfg"]);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn test_parse_github_release_for_components() {
        let client_json = r#"{
            "tag_name": "v0.6.1",
            "draft": false,
            "prerelease": false,
            "published_at": "2026-12-09T09:35:26Z",
            "body": "Release 0.6.1",
            "assets": [
                {
                    "name": "r1xo-client-0.6.1.zip",
                    "browser_download_url": "https://github.com/team-antimony/r1xo-client/releases/download/v0.6.1/r1xo-client-0.6.1.zip",
                    "size": 26705145,
                    "digest": "sha256:0be616b9f3975caf26c13ddfab377319acd3efcbe95f69ca3e0ae73d74451839"
                },
                {
                    "name": "r1xo-launcher-0.6.1-windows-x86_64.zip",
                    "browser_download_url": "https://github.com/team-antimony/r1xo-client/releases/download/v0.6.1/r1xo-launcher-0.6.1-windows-x86_64.zip",
                    "size": 2135737
                }
            ]
        }"#;
        let rel: GitHubRelease = serde_json::from_str(client_json).unwrap();
        let sums = parse_sha256sums(
            "a4f8d27533ac141b885f833d0e8bc27546c766839ca73cd4a6b7e538cb9f47eb  r1xo-launcher-0.6.1-windows-x86_64.zip\n",
        );
        let (launcher, client, server) = parse_github_release_for_components(
            &rel,
            &sums,
            ReleaseChannel::Release,
            "windows-x86_64",
        );
        let launcher = launcher.expect("launcher asset");
        let client = client.expect("client asset");
        assert!(server.is_none());
        assert_eq!(launcher.version, "0.6.1");
        assert_eq!(launcher.source, "github-releases");
        assert_eq!(launcher.verification, VerificationLevel::Sha256Https);
        assert_eq!(
            launcher.asset.sha256.as_deref(),
            Some("a4f8d27533ac141b885f833d0e8bc27546c766839ca73cd4a6b7e538cb9f47eb")
        );
        assert_eq!(client.version, "0.6.1");
        assert_eq!(client.verification, VerificationLevel::Sha256Https);
        assert_eq!(
            client.asset.sha256.as_deref(),
            Some("0be616b9f3975caf26c13ddfab377319acd3efcbe95f69ca3e0ae73d74451839")
        );
    }

    #[test]
    fn test_merge_r2_fallback_fills_missing_component_and_clears_error() {
        let mk = |component, version: &str, source: &str| ReleaseInfo {
            component,
            version: version.to_string(),
            tag: format!("v{version}"),
            channel: ReleaseChannel::Release,
            prerelease: false,
            published_at: None,
            notes: None,
            source: source.to_string(),
            verification: VerificationLevel::Sha256Https,
            asset: ReleaseAsset {
                name: format!("r1xo-{}.zip", component.as_str()),
                url: "https://releases.imaginary.network/test.zip".to_string(),
                size: Some(123),
                sha256: Some("0".repeat(64)),
                sig_url: None,
            },
        };

        let launcher_err = "GitHub launcher release check failed (HTTP 404)".to_string();
        let mut out = DiscoveryResult {
            launcher: None,
            launcher_error: Some(launcher_err.clone()),
            client: Some(mk(Component::Client, "0.6.1", "github-releases")),
            server: Some(mk(Component::Server, "0.6.1", "github-releases")),
            warnings: vec![launcher_err],
            ..DiscoveryResult::default()
        };
        let fallback = DiscoveryResult {
            launcher: Some(mk(Component::Launcher, "89aaa92", "r2-manifest")),
            client: Some(mk(Component::Client, "0.5.1", "r2-manifest")),
            server: Some(mk(Component::Server, "0.5.1", "r2-manifest")),
            compat: Some(1),
            default_master: Some("master.imaginary.network:20810".to_string()),
            ..DiscoveryResult::default()
        };

        merge_r2_fallback(&mut out, fallback);

        assert_eq!(out.launcher.as_ref().unwrap().version, "89aaa92");
        assert_eq!(out.launcher.as_ref().unwrap().source, "r2-manifest");
        assert!(out.launcher_error.is_none());
        assert!(out.warnings.is_empty());
        // Existing GitHub client/server releases must not be overwritten by R2 fallback
        assert_eq!(out.client.as_ref().unwrap().version, "0.6.1");
        assert_eq!(out.server.as_ref().unwrap().version, "0.6.1");
        assert_eq!(out.compat, Some(1));
        assert_eq!(
            out.default_master.as_deref(),
            Some("master.imaginary.network:20810")
        );
    }

    #[test]
    fn test_swap_executable_in_place_replaces_binary_and_rejects_invalid_header() {
        let dir = temp_test_dir("self_update_swap");
        let target = dir.join(launcher_exe_filename());
        let new_bin = dir.join("extracted_new");
        let bad_bin = dir.join("extracted_bad");

        #[cfg(windows)]
        let (old_bytes, new_bytes) = (b"MZold-launcher".as_slice(), b"MZnew-launcher".as_slice());
        #[cfg(not(windows))]
        let (old_bytes, new_bytes) = (
            b"\x7fELFold-launcher".as_slice(),
            b"\x7fELFnew-launcher".as_slice(),
        );

        fs::write(&target, old_bytes).unwrap();
        fs::write(&new_bin, new_bytes).unwrap();
        fs::write(&bad_bin, b"not-an-exe").unwrap();

        assert!(swap_executable_in_place(&bad_bin, &target).is_err());
        assert_eq!(fs::read(&target).unwrap(), old_bytes);

        let backup = swap_executable_in_place(&new_bin, &target).unwrap();
        assert_eq!(fs::read(&target).unwrap(), new_bytes);
        #[cfg(windows)]
        {
            let b = backup.expect("windows backup path");
            assert_eq!(fs::read(&b).unwrap(), old_bytes);
        }
        #[cfg(not(windows))]
        {
            assert!(backup.is_none());
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_normalize_unpacked_component_dir_flattens_dropin_client_and_server() {
        // Nested client archive: r1xo-client/{client/r1xo.dll, backend/local_auth/server.py, python/python.exe}
        let client_unpack = temp_test_dir("norm_client");
        fs::create_dir_all(client_unpack.join("r1xo-client/client")).unwrap();
        fs::create_dir_all(client_unpack.join("r1xo-client/backend/local_auth")).unwrap();
        fs::create_dir_all(client_unpack.join("r1xo-client/python")).unwrap();
        fs::write(client_unpack.join("r1xo-client/client/r1xo.dll"), b"dll").unwrap();
        fs::write(client_unpack.join("r1xo-client/backend/local_auth/server.py"), b"py").unwrap();
        fs::write(client_unpack.join("r1xo-client/python/python.exe"), b"MZ").unwrap();

        normalize_unpacked_component_dir(&client_unpack, Component::Client).unwrap();
        assert!(client_unpack.join("r1xo.dll").is_file());
        assert!(client_unpack.join("backend/local_auth/server.py").is_file());
        assert!(client_unpack.join("python/python.exe").is_file());
        assert!(!client_unpack.join("r1xo-client").exists());

        // Nested server archive: r1xo-server/{host.cmd, server/{start-server.ps1, bin/codoMP_319.exe}}
        let server_unpack = temp_test_dir("norm_server");
        fs::create_dir_all(server_unpack.join("r1xo-server/server/bin")).unwrap();
        fs::write(server_unpack.join("r1xo-server/host.cmd"), b"cmd").unwrap();
        fs::write(server_unpack.join("r1xo-server/server/start-server.ps1"), b"ps1").unwrap();
        fs::write(server_unpack.join("r1xo-server/server/bin/codoMP_319.exe"), b"MZ").unwrap();

        normalize_unpacked_component_dir(&server_unpack, Component::Server).unwrap();
        assert!(server_unpack.join("start-server.ps1").is_file());
        assert!(server_unpack.join("bin/codoMP_319.exe").is_file());
        assert!(!server_unpack.join("r1xo-server").exists());

        let _ = fs::remove_dir_all(&client_unpack);
        let _ = fs::remove_dir_all(&server_unpack);
    }

    #[test]
    fn test_preserve_user_state_updates_shipped_english_and_keeps_custom_localization() {
        let existing = temp_test_dir("loc_existing");
        let incoming_with_en = temp_test_dir("loc_incoming_with_en");
        let incoming_without_en = temp_test_dir("loc_incoming_without_en");

        fs::write(existing.join("r1xo-english.txt"), b"MENU_PLAY\tOld Official Play\n").unwrap();
        fs::write(existing.join("r1_english_319.txt"), b"MENU_PLAY\tLegacy Play\n").unwrap();
        fs::write(existing.join("custom_localization.txt"), b"MENU_PLAY\tUser Spanish Jugar\n").unwrap();

        // 1. Incoming release ships r1xo-english.txt -> new shipped copy wins, legacy
        //    r1_english_319.txt is retired cleanly, and user's custom_localization.txt persists.
        fs::write(incoming_with_en.join("r1xo-english.txt"), b"MENU_PLAY\tNew Official Play\n").unwrap();
        preserve_user_state(&existing, &incoming_with_en).unwrap();
        assert_eq!(
            fs::read(incoming_with_en.join("r1xo-english.txt")).unwrap(),
            b"MENU_PLAY\tNew Official Play\n"
        );
        assert!(!incoming_with_en.join("r1_english_319.txt").exists());
        assert_eq!(
            fs::read(incoming_with_en.join("custom_localization.txt")).unwrap(),
            b"MENU_PLAY\tUser Spanish Jugar\n"
        );

        // 2. Incoming archive omits r1xo-english.txt -> existing copy is kept as fallback.
        preserve_user_state(&existing, &incoming_without_en).unwrap();
        assert_eq!(
            fs::read(incoming_without_en.join("r1xo-english.txt")).unwrap(),
            b"MENU_PLAY\tOld Official Play\n"
        );

        let _ = fs::remove_dir_all(&existing);
        let _ = fs::remove_dir_all(&incoming_with_en);
        let _ = fs::remove_dir_all(&incoming_without_en);
    }

    #[test]
    fn test_parse_github_release_skips_symbols_and_debug_archives() {
        let rel = GitHubRelease {
            tag_name: "v0.7.4".to_string(),
            draft: false,
            prerelease: false,
            published_at: None,
            body: None,
            assets: vec![
                GitHubAsset {
                    name: "r1xo-client-0.7.4-symbols.zip".to_string(),
                    browser_download_url: "https://example.com/r1xo-client-0.7.4-symbols.zip".to_string(),
                    size: Some(100),
                    digest: None,
                },
                GitHubAsset {
                    name: "r1xo-client-0.7.4.zip".to_string(),
                    browser_download_url: "https://example.com/r1xo-client-0.7.4.zip".to_string(),
                    size: Some(200),
                    digest: None,
                },
                GitHubAsset {
                    name: "r1xo-server-0.7.4-symbols.zip".to_string(),
                    browser_download_url: "https://example.com/r1xo-server-0.7.4-symbols.zip".to_string(),
                    size: Some(300),
                    digest: None,
                },
                GitHubAsset {
                    name: "r1xo-server-0.7.4.zip".to_string(),
                    browser_download_url: "https://example.com/r1xo-server-0.7.4.zip".to_string(),
                    size: Some(400),
                    digest: None,
                },
            ],
        };

        let (_, client, server) =
            parse_github_release_for_components(&rel, &[], ReleaseChannel::Release, "windows-x86_64");
        assert_eq!(client.expect("client asset").asset.name, "r1xo-client-0.7.4.zip");
        assert_eq!(server.expect("server asset").asset.name, "r1xo-server-0.7.4.zip");
    }

    #[test]
    fn test_validate_unpacked_component_dir_rejects_symbols_only_archive() {
        let sym_dir = temp_test_dir("sym_only");
        fs::write(sym_dir.join("codoMP_319_debug.exe"), b"MZ").unwrap();
        fs::write(sym_dir.join("codoMP_319_debug.map"), b"map").unwrap();
        assert!(validate_unpacked_component_dir(&sym_dir, Component::Server).is_err());
        assert!(validate_unpacked_component_dir(&sym_dir, Component::Client).is_err());

        let valid_server = temp_test_dir("valid_server");
        fs::create_dir_all(valid_server.join("bin")).unwrap();
        fs::write(valid_server.join("bin/codoMP_319.exe"), b"MZ").unwrap();
        fs::write(valid_server.join("start-server.ps1"), b"ps1").unwrap();
        assert!(validate_unpacked_component_dir(&valid_server, Component::Server).is_ok());

        let _ = fs::remove_dir_all(&sym_dir);
        let _ = fs::remove_dir_all(&valid_server);
    }
}
