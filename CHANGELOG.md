# Changelog

Versions follow SemVer 2.0.0 (`MAJOR.MINOR.PATCH`), tagged `vX.Y.Z`.

## Unreleased

- Extracted `r1xo-launcher` from `team-antimony/r1xo-client` into its own standalone repository
  (`team-antimony/r1xo-launcher`), preserving full git history and bundling icons, license, and cross-platform
  GitHub Actions release workflows.
- Updated release discovery to query the latest tagged GitHub Releases on `team-antimony/r1xo-launcher`,
  `team-antimony/r1xo-client`, and `team-antimony/r1xo-server` with SHA-256 verification and Cloudflare R2 fallback.
- Polished WebView UI, hardened path/filename/INI sanitization with atomic writes, added live client/server stop
  controls, persistent window sizing, rich-text Activity Log drawer, `R1MOD_LOG_DIR` forwarding, and client/crash log
  bundling in support log exports.
