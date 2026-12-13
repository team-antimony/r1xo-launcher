# Changelog

Versions follow SemVer 2.0.0 (`MAJOR.MINOR.PATCH`), tagged `vX.Y.Z`.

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
