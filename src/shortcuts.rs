// SPDX-License-Identifier: GPL-3.0-only

use std::path::{Path, PathBuf};

/// Destination where a launcher shortcut can be created.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShortcutTarget {
    Desktop,
    StartMenu,
}

impl ShortcutTarget {
    pub fn label(self) -> &'static str {
        match self {
            ShortcutTarget::Desktop => "Desktop",
            ShortcutTarget::StartMenu => "Start Menu",
        }
    }
}

/// Creates a Desktop or Start Menu shortcut pointing to the currently running launcher binary.
pub fn create_shortcut(target: ShortcutTarget) -> Result<PathBuf, String> {
    let exe = std::env::current_exe()
        .map_err(|e| format!("cannot locate current launcher executable: {e}"))?;
    create_shortcut_for_exe(target, &exe)
}

/// Creates a Desktop or Start Menu shortcut pointing to `exe_path`.
pub fn create_shortcut_for_exe(target: ShortcutTarget, exe_path: &Path) -> Result<PathBuf, String> {
    if !exe_path.is_file() {
        return Err(format!(
            "launcher executable not found at {}",
            exe_path.display()
        ));
    }
    #[cfg(windows)]
    {
        create_windows_shortcut(target, exe_path)
    }
    #[cfg(not(windows))]
    {
        create_linux_shortcut(target, exe_path)
    }
}

/// Wraps a string in single quotes for PowerShell, doubling any embedded single quotes.
pub fn ps_single_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

/// Builds the PowerShell command that creates `r1xo.lnk` in Desktop or Start Menu Programs.
pub fn build_windows_shortcut_script(target: ShortcutTarget, exe_path: &Path) -> String {
    let folder_enum = match target {
        ShortcutTarget::Desktop => "Desktop",
        ShortcutTarget::StartMenu => "Programs",
    };
    let target_str = exe_path.to_string_lossy();
    let work_dir = exe_path
        .parent()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();
    let icon_loc = format!("{target_str},0");

    format!(
        "$ErrorActionPreference = 'Stop'; \
         $dir = [Environment]::GetFolderPath('{folder_enum}'); \
         if (-not $dir) {{ throw 'Could not resolve {folder_enum} folder' }}; \
         if (-not (Test-Path -LiteralPath $dir)) {{ New-Item -ItemType Directory -Force -Path $dir | Out-Null }}; \
         $lnk = Join-Path $dir 'r1xo.lnk'; \
         $ws = New-Object -ComObject WScript.Shell; \
         $sc = $ws.CreateShortcut($lnk); \
         $sc.TargetPath = {target_q}; \
         $sc.WorkingDirectory = {work_q}; \
         $sc.IconLocation = {icon_q}; \
         $sc.Description = 'r1xo Launcher - Call of Duty: Online 3.19.26.22'; \
         $sc.Save(); \
         Write-Output $lnk",
        target_q = ps_single_quote(&target_str),
        work_q = ps_single_quote(&work_dir),
        icon_q = ps_single_quote(&icon_loc),
    )
}

#[cfg(windows)]
fn create_windows_shortcut(target: ShortcutTarget, exe_path: &Path) -> Result<PathBuf, String> {
    use std::os::windows::process::CommandExt;
    use std::process::Command;

    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let script = build_windows_shortcut_script(target, exe_path);
    let output = Command::new("powershell.exe")
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-WindowStyle",
            "Hidden",
            "-Command",
            &script,
        ])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map_err(|e| format!("failed to launch powershell.exe: {e}"))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(if stderr.is_empty() {
            format!(
                "PowerShell shortcut creation exited with {}",
                output.status
            )
        } else {
            stderr
        });
    }

    let created = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if created.is_empty() {
        return Err("PowerShell did not report created shortcut path".to_string());
    }
    Ok(PathBuf::from(created))
}

/// Formats a FreeDesktop `.desktop` entry for Linux Desktop / Application Menu shortcuts.
pub fn format_desktop_entry(exe_path: &Path) -> String {
    let exe_str = exe_path.to_string_lossy();
    let work_dir = exe_path
        .parent()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();
    format!(
        "[Desktop Entry]\n\
         Type=Application\n\
         Name=r1xo Launcher\n\
         Comment=r1xo Launcher for Call of Duty: Online 3.19.26.22\n\
         Exec=\"{exe_str}\"\n\
         Path={work_dir}\n\
         Terminal=false\n\
         Categories=Game;\n"
    )
}

#[cfg(not(windows))]
fn create_linux_shortcut(target: ShortcutTarget, exe_path: &Path) -> Result<PathBuf, String> {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .ok_or_else(|| "HOME environment variable is not set".to_string())?;
    let dir = match target {
        ShortcutTarget::Desktop => std::env::var_os("XDG_DESKTOP_DIR")
            .map(PathBuf::from)
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| home.join("Desktop")),
        ShortcutTarget::StartMenu => std::env::var_os("XDG_DATA_HOME")
            .map(PathBuf::from)
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| home.join(".local").join("share"))
            .join("applications"),
    };
    fs::create_dir_all(&dir)
        .map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
    let dest = dir.join("r1xo.desktop");
    fs::write(&dest, format_desktop_entry(exe_path))
        .map_err(|e| format!("cannot write {}: {e}", dest.display()))?;
    if target == ShortcutTarget::Desktop {
        let _ = fs::set_permissions(&dest, fs::Permissions::from_mode(0o755));
    }
    Ok(dest)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_ps_single_quote_escapes_apostrophes() {
        assert_eq!(ps_single_quote(r"D:\O'Brien\r1xo.exe"), r"'D:\O''Brien\r1xo.exe'");
    }

    #[test]
    fn test_windows_shortcut_script_targets_desktop_and_programs() {
        let exe = Path::new(r"D:\r1xo\r1xo.exe");
        let desktop = build_windows_shortcut_script(ShortcutTarget::Desktop, exe);
        assert!(desktop.contains("GetFolderPath('Desktop')"));
        assert!(desktop.contains("'D:\\r1xo\\r1xo.exe'"));
        assert!(desktop.contains("'D:\\r1xo\\r1xo.exe,0'"));

        let start = build_windows_shortcut_script(ShortcutTarget::StartMenu, exe);
        assert!(start.contains("GetFolderPath('Programs')"));
        assert!(start.contains("r1xo.lnk"));
    }

    #[test]
    fn test_format_desktop_entry_contains_exec_and_name() {
        let entry = format_desktop_entry(Path::new("/opt/r1xo/r1xo"));
        assert!(entry.contains("Name=r1xo Launcher"));
        assert!(entry.contains("Exec=\"/opt/r1xo/r1xo\""));
        assert!(entry.contains("Path=/opt/r1xo"));
    }
}
