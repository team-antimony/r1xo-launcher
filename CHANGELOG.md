# Changelog

Versions follow SemVer 2.0.0 (`MAJOR.MINOR.PATCH`), tagged `vX.Y.Z`.

## 0.10.0 - 2026-12-31

- Added (Dedicated Server Integrity): Added support for the renamed `r1xo_dedrun.exe` dedicated server binary and
  pre-launch `manifest.json` filename, version, and SHA-256 verification before starting local dedicated servers.

## 0.9.1 - 2026-12-23

- Fixed (Dedicated & Custom Servers on Proton & Linux): Forwarded the launcher's resolved managed Linux Wine/Proton
  runner (`R1_WINE`), isolated `WINEPREFIX`, `WINEARCH=win64`, `WINEESYNC`/`WINEFSYNC`, and
  `CUPS_SERVER=/nonexistent.sock` to both the local Demonware backend (for on-demand custom-game servers) and
  `start-server.sh` (for **HOST SERVER**), bypassed Wine/Proton's no-op `powershell.exe` stub when launching
  `codoMP_319.exe` directly under Proton, broadened `--custom-game-launcher` fallback discovery to `start-server.ps1`
  and `bin/codoMP_319(.exe)`, and recognized native `bin/codoMP_319` binaries in server availability detection.
  Verified with 73 Rust unit tests on both Windows and Arch Linux (0 warnings). (`src/launch.rs`, `src/ui/mod.rs`)

## 0.9.0 - 2026-12-23

- Added (Linux Runners): Added a Linux-only **Runners** tab (hidden on Windows/macOS) to download, checksum-verify,
  and manage Kron4ek Wine-Proton WoW64 (`Kron4ek/Wine-Builds`, recommended pure-WoW64 default), Soda
  (`bottlesdevs/wine`, multilib-checked), GE-Proton (`GloriousEggroll/proton-ge-custom`), and DXVK (`doitsujin/dxvk`)
  into `<staging>/runners` with an isolated POSIX Wine prefix (`<staging>/prefix`), optional `Prefer system Wine`
  toggle, automatic DXVK DLL deployment (and explicit builtin override when unchecked), `CUPS_SERVER` workaround for
  Wine's `WINSPOOL.DRV` `libcups` hang, `ace-drv32=d;vsddrvdll=d` override preventing `TP (13, 131079, 63)` under
  Wine/Proton, `umu-run` / `SteamLinuxRuntime_sniper` / `compatibilitytools.d` / Flatpak Steam detection, and `Z:\`
  translation of `R1MOD_STEAM_SDK_DIR`. Verified end-to-end in Arch WSL2/WSLg with Kron4ek `wine-proton-11.0-3` +
  DXVK `v3.2.1` + retail 3.19.26.22. (`src/runners.rs`, `src/launch.rs`, `src/paths.rs`, `src/config.rs`,
  `src/ui/mod.rs`, `assets/ui/index.html`, `assets/ui/app.js`)
- Fixed (Backend & Proton): Replaced `tasklist`/`netstat`/`taskkill`/`lsof` subprocess polling with native OS process
  enumeration and TCP listener lookups (`CreateToolhelp32Snapshot`/`GetExtendedTcpTable` on Windows, `/proc` on Linux),
  added graceful backend shutdown and readiness checks via `local_auth.control`, extended backend startup headroom under
  Wine/Proton, failed fast with `backend.log` diagnostics instead of launching into Error 100, fixed backend log-tailer
  thread leaks, auto-injected `WINEDLLOVERRIDES=version=n,b;ace-drv32=d;vsddrvdll=d` when running under Wine/Proton,
  and fixed wrapper-exit backend lifetime tracking. (`src/process.rs`, `src/launch.rs`, `src/lib.rs`)
- Fixed (UI): Moved game-folder detection/hashing, folder picker, support-log export, process checks, and window-close
  backend shutdown off the `tao`/`wry` event loop, and replaced the single `busy` flag with panic-safe in-flight
  operation tracking to prevent UI lockups. (`src/ui/mod.rs`)

## 0.8.1 - 2026-12-18

- Fixed (Linux): The launcher GUI now opens on Wayland sessions (including Steam Deck Desktop Mode) instead of exiting
  with `failed to create WebView: the window handle kind is not supported`. The WebKitGTK view is embedded into tao's
  GTK container with `build_gtk`, so both Wayland and X11/XWayland work and `GDK_BACKEND=x11` is no longer needed.
  Built and unit-tested; not yet run on a Wayland desktop. (`src/ui/mod.rs`)
- Changed (Steam): `steam_app_id` now defaults to `42750` (Call of Duty: Modern Warfare 3 Dedicated Server, free in
  every Steam library) instead of being empty; an empty saved value also resolves to `42750`, while `steam=0`
  remains the off switch. The Steam App ID field placeholder shows the new default. Unit-tested.
  (`src/config.rs`, `src/launch.rs`, `assets/ui/index.html`)

- Fixed (Logs): Local `backend.log` rotates to `backend.log.old` on each launch instead of growing forever; backend
  events already carrying their timestamp, level and `[backend]` tag are shown once in the activity log with level
  colours instead of being double-prefixed, and support log exports include `backend.log.old` plus the backend's
  `local-auth.jsonl` and `.1` files. Built and unit-tested, not yet checked in the launcher window.
  (`src/launch.rs`, `src/ui/mod.rs`)
- Changed (Logs): The drawer's structured/raw line parser lives in `assets/ui/log_format.js` with a Node test, and
  the backend-log tail thread has an end-to-end Rust test for partial lines, structured passthrough and raw prefixing;
  both are exercised by `tools/logging_rig.py`.
  (`assets/ui/log_format.js`, `assets/ui/app.js`, `assets/ui/index.html`, `tests/log_format.test.cjs`)
- Fixed (UI): `log_format.js` is now inlined into the embedded HTML ahead of `app.js`, matching the launcher's
  `with_html` page (which has no file base URL). Leaving it external broke `R1LogFormat` initialization and the
  activity-log level colours. Covered by `embedded_html_inlines_log_format_before_app`.
  (`src/ui/mod.rs`)

## 0.8.0 - 2026-12-17

- Fixed (Linux/macOS): Local backend now launches natively using bundled Python, host `uv`, or system Python instead of
  falling back to Wine. (`src/launch.rs`)
- Added (Shortcuts & dev safety): Added Desktop and Start Menu shortcut creation in Settings, and disabled automatic
  self-updates on development builds (`R1_BUILD_CHANNEL != "release"`). (`src/shortcuts.rs`, `src/releases.rs`)
- Fixed (Accounts & updates): Persisted `launcher_account` and `launcher_account_from` in `r1xo.ini`, forwarded
  `R1MOD_ACCOUNT` / `R1MOD_ADOPT_NAME` to the local backend, and preserved `backend/data` across client updates.
  (`src/config.rs`, `src/launch.rs`, `src/releases.rs`)
- Fixed (Release staging): Excluded `*-symbols.zip`, `*-debug.zip`, and `*-pdb.zip` archives from release asset
  selection, validated unpacked component directories before atomic swap, and migrated shipped English localization to
  `r1xo-english.txt` (retiring stale `r1_english*.txt` while preserving `custom_localization.txt`). (`src/releases.rs`)
- Changed (Documentation & packaging): Updated `NOTICE.md` with a pre-release disclaimer and bundled `README.md` and
  `CHANGELOG.md` inside release archives. (`NOTICE.md`, `.github/workflows/release.yml`)

## 0.7.4 - 2026-12-13

- Updated atomic client staging (`preserve_user_state`) so newly shipped `r1_english_319.txt` / `r1_english.txt`
  files replace stale copies cleanly (falling back to any existing local copy only if an archive omits it), while
  preserving user `custom_localization.txt` overrides across updates. (`src/releases.rs`)
- Extracted release notes from `CHANGELOG.md` during tagged `v*` GitHub Releases. (`.github/workflows/release.yml`)

## 0.6.4 - 2026-12-09

- Normalized unpacked client and server archives (`normalize_unpacked_component_dir`) so drop-in zips with wrapper
  folders (`r1xo-client/client/*`, `r1xo-server/server/*`) always stage cleanly into `<staging>/client/` and
  `<staging>/server/` alongside flat archives.
- Synced launcher `r1xo.ini` settings into `<client_dir>/r1xo.ini` on save, profile switch, and launch (preserving
  client-written keys) so `r1xo.dll` receives Discord Rich Presence, Steam, master, input, and UI settings.
- Preserved `steam_api.dll`, `steam_api64.dll`, `steam_appid.txt`, and `backend/pki` across client updates.

## 0.6.3 - 2026-12-09

- Redirected the local Python backend's `stdout`/`stderr` directly to `backend.log` instead of an in-process pipe
  (with non-blocking log tailing for the UI), permanently preventing orphaned backend processes from stalling and
  causing Error 100 lobby connection failures after the launcher exits.
- Renamed the primary launch button from `PLAY CLIENT` to `PLAY GAME`.

## 0.6.2 - 2026-12-09

- Added in-place launcher self-updating (`apply_launcher_self_update`, `--update-launcher`, and GUI relaunch) with
  SHA-256 verification, executable header validation, atomic swap + rollback, and `.old` cleanup on next startup.
- Added per-component R2 manifest fallback when any single repo's GitHub Release is unavailable.
- Fixed Linux local backend Python discovery (skipping bundled Windows `python.exe`, keeping user `cryptography`
  visible on system `python3`) and Unix `--custom-game-launcher` (`start-server.sh`).
- Fixed tagged release version reporting in `build.rs` so SemVer tags (`0.6.2`) match GitHub Releases cleanly.
- Extracted `r1xo-launcher` from `team-antimony/r1xo-client` into its own standalone repository
  (`team-antimony/r1xo-launcher`), preserving full git history and bundling icons, license, and cross-platform
  GitHub Actions release workflows.
- Updated release discovery to query the latest tagged GitHub Releases on `team-antimony/r1xo-launcher`,
  `team-antimony/r1xo-client`, and `team-antimony/r1xo-server` with SHA-256 verification and Cloudflare R2 fallback.
- Polished WebView UI, hardened path/filename/INI sanitization with atomic writes, added live client/server stop
  controls, persistent window sizing, rich-text Activity Log drawer, `R1MOD_LOG_DIR` forwarding, and client/crash log
  bundling in support log exports.
