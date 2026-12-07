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
}
