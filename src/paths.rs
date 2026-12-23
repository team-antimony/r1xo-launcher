// SPDX-License-Identifier: GPL-3.0-only

use std::env;
use std::fmt;
use std::fs::{self, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};

/// Resolved ProgramData / OS staging directory layout.
#[derive(Debug, Clone)]
pub struct StagingPaths {
    pub root: PathBuf,
    pub client_dir: PathBuf,
    pub server_dir: PathBuf,
    pub metadata_dir: PathBuf,
    pub themes_dir: PathBuf,
    pub downloads_dir: PathBuf,
    pub logs_dir: PathBuf,
    pub runners_dir: PathBuf,
    pub wine_prefix_dir: PathBuf,
    pub launcher_json: PathBuf,
    pub ini_path: PathBuf,
    pub profiles_dir: PathBuf,
    pub used_fallback: bool,
}

#[derive(Debug)]
pub enum PathError {
    NoHomeDir,
    ExplicitStagingNotWritable { path: PathBuf, source: io::Error },
    DefaultStagingUnavailable { tried: Vec<(PathBuf, io::Error)> },
}

impl fmt::Display for PathError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PathError::NoHomeDir => write!(f, "unable to determine user home/data directory"),
            PathError::ExplicitStagingNotWritable { path, source } => write!(
                f,
                "explicit staging directory '{}' is not writable: {source}",
                path.display()
            ),
            PathError::DefaultStagingUnavailable { tried } => {
                write!(f, "no writable staging directory found; tried:")?;
                for (p, err) in tried {
                    write!(f, " '{}' ({err});", p.display())?;
                }
                Ok(())
            }
        }
    }
}

impl std::error::Error for PathError {}

impl StagingPaths {
    /// Resolve the staging root and construct all standard paths.
    ///
    /// - If `explicit_root` is `Some`, it MUST be writable; non-writable explicit paths fail
    ///   immediately with `PathError::ExplicitStagingNotWritable` (never silently falling back).
    /// - If `explicit_root` is `None`, probes the OS ProgramData location first and falls back
    ///   to the per-user data directory if ProgramData is missing or blocked by ACLs.
    pub fn resolve(explicit_root: Option<&Path>) -> Result<Self, PathError> {
        if let Some(root) = explicit_root {
            probe_writable_dir(root).map_err(|source| PathError::ExplicitStagingNotWritable {
                path: root.to_path_buf(),
                source,
            })?;
            return Ok(Self::from_root(root.to_path_buf(), false));
        }

        let candidates = default_candidates()?;
        let mut tried = Vec::new();

        for (idx, candidate) in candidates.into_iter().enumerate() {
            let require_existing = should_require_existing_system_dir(idx);
            if require_existing && !candidate.exists() {
                tried.push((
                    candidate,
                    io::Error::new(io::ErrorKind::NotFound, "system dir not pre-created"),
                ));
                continue;
            }
            match probe_writable_dir(&candidate) {
                Ok(()) => return Ok(Self::from_root(candidate, idx > 0)),
                Err(err) => tried.push((candidate, err)),
            }
        }

        Err(PathError::DefaultStagingUnavailable { tried })
    }

    /// Construct `StagingPaths` from an already-selected root and optional dir overrides.
    pub fn from_root(root: PathBuf, used_fallback: bool) -> Self {
        Self {
            client_dir: root.join("client"),
            server_dir: root.join("server"),
            metadata_dir: root.join("metadata"),
            themes_dir: root.join("themes"),
            downloads_dir: root.join("downloads"),
            logs_dir: root.join("logs"),
            runners_dir: root.join("runners"),
            wine_prefix_dir: root.join("prefix"),
            launcher_json: root.join("launcher.json"),
            ini_path: root.join("r1xo.ini"),
            profiles_dir: root.join("profiles"),
            root,
            used_fallback,
        }
    }

    /// Apply optional CLI/env overrides for staged client/server directories.
    pub fn with_overrides(
        mut self,
        client_dir: Option<PathBuf>,
        server_dir: Option<PathBuf>,
    ) -> Self {
        if let Some(c) = client_dir {
            self.client_dir = c;
        }
        if let Some(s) = server_dir {
            self.server_dir = s;
        }
        self
    }

    /// Create all staging subdirectories on disk.
    pub fn ensure_layout(&self) -> io::Result<()> {
        for dir in [
            &self.root,
            &self.client_dir,
            &self.server_dir,
            &self.metadata_dir,
            &self.themes_dir,
            &self.downloads_dir,
            &self.logs_dir,
            &self.profiles_dir,
        ] {
            fs::create_dir_all(dir)?;
        }
        #[cfg(target_os = "linux")]
        {
            fs::create_dir_all(&self.runners_dir)?;
            fs::create_dir_all(&self.wine_prefix_dir)?;
        }
        Ok(())
    }
}

fn should_require_existing_system_dir(candidate_index: usize) -> bool {
    // On Unix, `/var/lib/r1xo` and `/Library/Application Support/r1xo` are root-owned unless
    // pre-created by a package/admin with user write ACLs. On Windows, `%PROGRAMDATA%\r1xo`
    // can be created directly by standard users.
    !cfg!(target_os = "windows") && candidate_index == 0
}

fn default_candidates() -> Result<Vec<PathBuf>, PathError> {
    #[cfg(target_os = "windows")]
    {
        let mut out = Vec::new();
        if let Some(pd) = env::var_os("PROGRAMDATA").filter(|v| !v.is_empty()) {
            out.push(PathBuf::from(pd).join("r1xo"));
        } else {
            out.push(PathBuf::from(r"C:\ProgramData\r1xo"));
        }
        if let Some(local) = env::var_os("LOCALAPPDATA").filter(|v| !v.is_empty()) {
            out.push(PathBuf::from(local).join("r1xo"));
        }
        Ok(out)
    }

    #[cfg(target_os = "macos")]
    {
        let home = env::var_os("HOME")
            .filter(|v| !v.is_empty())
            .ok_or(PathError::NoHomeDir)?;
        Ok(vec![
            PathBuf::from("/Library/Application Support/r1xo"),
            PathBuf::from(home).join("Library/Application Support/r1xo"),
        ])
    }

    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        let xdg = env::var_os("XDG_DATA_HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from);
        let user_dir = match xdg {
            Some(dir) => dir.join("r1xo"),
            None => {
                let home = env::var_os("HOME")
                    .filter(|v| !v.is_empty())
                    .ok_or(PathError::NoHomeDir)?;
                PathBuf::from(home).join(".local/share/r1xo")
            }
        };
        Ok(vec![PathBuf::from("/var/lib/r1xo"), user_dir])
    }
}

fn probe_writable_dir(dir: &Path) -> io::Result<()> {
    fs::create_dir_all(dir)?;
    let probe = dir.join(format!(".r1xo_write_probe_{}", std::process::id()));
    OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(&probe)?;
    let _ = fs::remove_file(&probe);
    Ok(())
}

/// Returns `true` if `stem` (or the portion before the first `.`) is a Windows
/// reserved device filename (`CON`, `PRN`, `AUX`, `NUL`, `COM1`..`COM9`, `LPT1`..`LPT9`).
pub fn is_windows_reserved_name(name: &str) -> bool {
    let base = name.split('.').next().unwrap_or(name).trim();
    let upper = base.to_ascii_uppercase();
    matches!(
        upper.as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    )
}

fn is_invisible_or_control(c: char) -> bool {
    c.is_control() || matches!(c, '\u{200B}'..='\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2060}'..='\u{206F}' | '\u{FEFF}')
}

/// Sanitizes a user-supplied identifier intended for use as a filename stem
/// (e.g., profile names, custom theme IDs).
///
/// - Strips control/zero-width characters.
/// - Keeps only ASCII alphanumeric, `_`, and `-` (replacing spaces/other chars with `_`
///   and collapsing repeated `_`).
/// - Trims leading/trailing `_` and `-`.
/// - Prefixes `_` if the result would collide with a Windows reserved device name.
/// - Truncates to `max_len` characters and falls back to `fallback` if empty.
pub fn sanitize_filename_stem(raw: &str, fallback: &str, max_len: usize) -> String {
    let mut out = String::with_capacity(raw.len().min(max_len));
    let mut prev_underscore = false;

    for c in raw.chars() {
        if is_invisible_or_control(c) {
            continue;
        }
        if c.is_ascii_alphanumeric() || c == '-' {
            out.push(c);
            prev_underscore = false;
        } else if !prev_underscore && !out.is_empty() {
            out.push('_');
            prev_underscore = true;
        }
    }

    let trimmed = out.trim_matches(['_', '-']).to_string();
    let mut safe = if trimmed.is_empty() {
        fallback.to_string()
    } else {
        trimmed
    };

    if !safe.is_empty() && is_windows_reserved_name(&safe) {
        safe.insert(0, '_');
    }

    if safe.len() > max_len {
        safe.truncate(max_len);
        safe = safe.trim_end_matches(['_', '-']).to_string();
        if safe.is_empty() {
            safe = fallback.to_string();
        }
    }
    safe
}

/// Cross-platform sanitizer for a remote/archive asset filename.
///
/// Strips any directory components (both `/` and `\`), removes control/zero-width
/// and Windows-illegal filename characters (`< > : " / \ | ? *`), trims trailing
/// dots/spaces, and guards Windows reserved device names.
pub fn sanitize_asset_filename(raw: &str) -> String {
    let cleaned: String = raw.chars().filter(|c| !is_invisible_or_control(*c)).collect();
    let last_seg = cleaned
        .rsplit(['/', '\\'])
        .find(|s| !s.is_empty())
        .unwrap_or("");

    let mut out = String::with_capacity(last_seg.len());
    for c in last_seg.chars() {
        if matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*') {
            out.push('_');
        } else {
            out.push(c);
        }
    }

    let trimmed = out.trim().trim_end_matches(['.', ' ']).trim_start_matches('.');
    if trimmed.is_empty() || trimmed == "." || trimmed == ".." {
        return "release.zip".to_string();
    }
    if is_windows_reserved_name(trimmed) {
        return format!("_{trimmed}");
    }
    trimmed.to_string()
}

/// Sanitizes a user-supplied filesystem path (from GUI paste, CLI, or `r1xo.ini`).
///
/// - Strips BOM, zero-width/bidi characters, NUL bytes, and ASCII control characters.
/// - Strips matching surrounding single or double quotes (e.g. Explorer "Copy as path").
/// - Normalizes `\\?\` extended-length prefixes cleanly (`\\?\UNC\...` -> `\\...`).
/// - Trims redundant trailing path separators while preserving drive roots (`C:\`, `/`).
/// - If the path points to an existing file (e.g. a pasted `.exe` path), resolves to its
///   containing parent directory.
pub fn sanitize_user_path(raw: &str) -> PathBuf {
    let mut s: String = raw
        .chars()
        .filter(|c| !is_invisible_or_control(*c))
        .collect();
    let mut slice = s.trim();

    // Strip matching outer quotes (handles repeated quoting from copy-paste)
    loop {
        if slice.len() >= 2
            && ((slice.starts_with('"') && slice.ends_with('"'))
                || (slice.starts_with('\'') && slice.ends_with('\'')))
        {
            slice = slice[1..slice.len() - 1].trim();
        } else {
            break;
        }
    }

    if slice.is_empty() {
        return PathBuf::new();
    }

    // Strip Windows extended-length prefix if present
    let normalized = if let Some(rest) = slice.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{rest}")
    } else if let Some(rest) = slice.strip_prefix(r"\\?\") {
        rest.to_string()
    } else {
        slice.to_string()
    };

    s = normalized;

    // Normalize slashes on Windows so displayed paths stay consistent
    #[cfg(target_os = "windows")]
    {
        s = s.replace('/', "\\");
    }

    // Trim trailing separators while preserving roots ("/", "\", "C:\", "\\server\share\")
    while s.len() > 1 && (s.ends_with('\\') || s.ends_with('/')) {
        // Preserve Windows drive root like "C:\" or "D:\"
        let bytes = s.as_bytes();
        if bytes.len() == 3 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
            break;
        }
        s.pop();
    }

    let path = PathBuf::from(&s);
    if path.is_file() {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                return parent.to_path_buf();
            }
        }
    }
    path
}

/// Sanitizes a string before writing it into an INI file so it cannot inject
/// newlines, carriage returns, NUL bytes, or invisible bidi/BOM characters.
pub fn sanitize_ini_value(raw: &str) -> String {
    raw.chars()
        .filter(|c| !is_invisible_or_control(*c))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_test_dir(name: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        env::temp_dir().join(format!("r1xo_paths_test_{name}_{}_{}", std::process::id(), nanos))
    }

    #[test]
    fn explicit_writable_staging_dir_succeeds_and_creates_layout() {
        let dir = temp_test_dir("ok");
        let paths = StagingPaths::resolve(Some(&dir)).expect("resolve explicit dir");
        assert!(!paths.used_fallback);
        assert_eq!(paths.root, dir);
        paths.ensure_layout().expect("ensure layout");
        assert!(paths.client_dir.is_dir());
        assert!(paths.server_dir.is_dir());
        assert!(paths.metadata_dir.is_dir());
        assert!(paths.themes_dir.is_dir());
        assert!(paths.downloads_dir.is_dir());
        assert!(paths.logs_dir.is_dir());
        assert!(paths.profiles_dir.is_dir());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn explicit_non_writable_file_as_dir_fails_without_fallback() {
        let file = temp_test_dir("not_a_dir");
        fs::write(&file, b"occupied").expect("write marker file");
        let err = StagingPaths::resolve(Some(&file)).expect_err("must fail without fallback");
        match err {
            PathError::ExplicitStagingNotWritable { path, .. } => assert_eq!(path, file),
            other => panic!("unexpected error variant: {other}"),
        }
        let _ = fs::remove_file(&file);
    }

    #[test]
    fn sanitize_filename_stem_blocks_traversal_and_reserved_names() {
        assert_eq!(sanitize_filename_stem("  My Profile!! ", "default", 47), "My_Profile");
        assert_eq!(sanitize_filename_stem("../../etc/passwd", "default", 47), "etc_passwd");
        assert_eq!(sanitize_filename_stem("...", "default", 47), "default");
        assert_eq!(sanitize_filename_stem("CON", "default", 47), "_CON");
        assert_eq!(sanitize_filename_stem("nul", "default", 47), "_nul");
        assert_eq!(sanitize_filename_stem("COM1", "default", 47), "_COM1");
        assert_eq!(sanitize_filename_stem("lpt9", "default", 47), "_lpt9");
        assert_eq!(sanitize_filename_stem("a\0b\r\nc", "default", 47), "abc");
        assert_eq!(sanitize_filename_stem("abcdef", "default", 4), "abcd");
    }

    #[test]
    fn sanitize_asset_filename_handles_slashes_illegal_chars_and_reserved() {
        assert_eq!(sanitize_asset_filename("r1xo-client-0.6.1.zip"), "r1xo-client-0.6.1.zip");
        assert_eq!(sanitize_asset_filename(r"..\..\evil.zip"), "evil.zip");
        assert_eq!(sanitize_asset_filename("../../evil.zip"), "evil.zip");
        assert_eq!(sanitize_asset_filename("bad:name*?.zip... "), "bad_name__.zip");
        assert_eq!(sanitize_asset_filename("CON.zip"), "_CON.zip");
        assert_eq!(sanitize_asset_filename("..."), "release.zip");
        assert_eq!(sanitize_asset_filename(""), "release.zip");
    }

    #[test]
    fn sanitize_user_path_strips_quotes_controls_and_resolves_exe_parent() {
        let dir = temp_test_dir("user_path");
        fs::create_dir_all(&dir).expect("create dir");
        let exe = dir.join("codoMP_client_shipRetail.exe");
        fs::write(&exe, b"stub").expect("write stub");

        let quoted = format!("\u{FEFF}  \"{}\" \r\n", exe.display());
        let resolved = sanitize_user_path(&quoted);
        assert_eq!(resolved, dir);

        let unc_stripped = sanitize_user_path(r#"  "\\?\C:\Games\CODOL\"  "#);
        #[cfg(target_os = "windows")]
        assert_eq!(unc_stripped, PathBuf::from(r"C:\Games\CODOL"));
        #[cfg(not(target_os = "windows"))]
        assert_eq!(unc_stripped, PathBuf::from(r"C:\Games\CODOL"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn sanitize_ini_value_strips_newlines_and_nul() {
        assert_eq!(sanitize_ini_value("alice\r\n[evil]\nkey=val\0"), "alice[evil]key=val");
    }
}
