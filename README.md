# r1xo-launcher

Cross-platform native WebView launcher (`tao` + `wry`) for **r1xo** (**Call of Duty: Online** `3.19.26.22`, build `1649370`).

> [!IMPORTANT]
> r1xo ships **no game files**. Supply your own clean retail Call of Duty: Online `3.19.26.22` installation.
> r1xo is an independent open-source project and is not affiliated with, authorized, or endorsed by Activision or Tencent.

**Pre-release status:** `r1xo-launcher` is unfinished pre-release software under active development, provided "as is"
without warranty. Features, configuration formats, and compatibility with client or server releases may change between
versions. See [CHANGELOG.md](CHANGELOG.md) and [NOTICE.md](NOTICE.md).

## Related repositories

- **Launcher (this repo):** [team-antimony/r1xo-launcher](https://github.com/team-antimony/r1xo-launcher) (`GPL-3.0-only`)
- **Client mod & local backend:** [team-antimony/r1xo-client](https://github.com/team-antimony/r1xo-client) (`GPL-3.0`)
- **Dedicated server:** [team-antimony/r1xo-server](https://github.com/team-antimony/r1xo-server) (`AGPL-3.0-or-later`)
- **Website & documentation:** [r1xo.imaginary.network](https://r1xo.imaginary.network) ([team-antimony/r1xo-hub](https://github.com/team-antimony/r1xo-hub))

## Features

- **Zero-console native WebView UI** on Windows (`x86_64`, `x86`), Linux (`x86_64`, `aarch64`), and macOS (`aarch64`).
- **Independent release management**: checks the latest tagged GitHub Releases on `team-antimony/r1xo-launcher`, `team-antimony/r1xo-client`, and `team-antimony/r1xo-server` (with SHA-256 verification and Cloudflare R2 fallback; overrideable via `--manifest-url` / `R1XO_MANIFEST_URL`).
- **Retail verification**: pure-Rust PE32 inspection (`pelite`) verifies `codoMP_client_shipRetail.exe` (build `1649370`) before launch.
- **Staging & profiles**: stages client and server payloads under OS ProgramData (`C:\ProgramData\r1xo` on Windows, with `%LOCALAPPDATA%\r1xo` fallback; `/var/lib/r1xo` or `$XDG_DATA_HOME/r1xo` on Linux; `/Library/Application Support/r1xo` or `~/Library/Application Support/r1xo` on macOS) and manages named profiles (`r1xo.ini`, `profiles/*.ini`).
- **Support log export**: one-click redacted `r1xo-support-logs.zip` bundling `launcher.log`, redacted `r1xo.ini`, `r1xo.log`, `r1xo.log.old`, `r1xo-iips.log`, `r1xo-version.log`, latest `minidumps/*.txt`, `backend.log`, and `qconsole.log`.
- **Theme packs**: built-in themes plus user TOML themes in `<staging>/themes/*.toml` with live accent/rounding/density controls and WCAG contrast checks.

## Building

Requires **Rust 1.80+**.

### Windows (`x86_64` / `x86`)

```powershell
cargo test
cargo build --release                                  # target\release\r1xo.exe
cargo build --release --target i686-pc-windows-msvc    # 32-bit x86 build
```

### Linux (`x86_64` / `aarch64`)

Install GTK3 and WebKit2GTK development packages (Debian/Ubuntu example):

```bash
sudo apt-get install -y pkg-config libgtk-3-dev libwebkit2gtk-4.1-dev libxdo-dev
cargo test
cargo build --release                                  # target/release/r1xo
```

### macOS (`aarch64`)

```bash
cargo test
cargo build --release                                  # target/release/r1xo
```

## CLI options & environment variables

| Option / Env | Purpose |
|---|---|
| `--staging-dir` / `R1XO_STAGING_DIR` | Override the staging root directory |
| `--game-dir` / `R1XO_GAME_DIR` | Override the retail `3.19.26.22` game directory |
| `--client-dir` / `R1XO_CLIENT_DIR` | Override the staged client payload directory |
| `--server-dir` / `R1XO_SERVER_DIR` | Override the staged dedicated server directory |
| `--master` / `R1XO_MASTER` | Override master server `host:port` |
| `--manifest-url` / `R1XO_MANIFEST_URL` | Override release manifest URL |
| `--channel` / `R1XO_CHANNEL` | Release channel (`release` or `beta`) |
| `--check-updates` / `--update-launcher` / `--update-client` / `--update-server` | Check or apply launcher, client, or server updates headlessly |
| `--launch-server` | Launch the staged dedicated server |
| `--gui` / `--cli` | Force WebView GUI or headless CLI mode |
| `--profile <name>` / `--list-profiles` | Switch or list profiles |
| `--wine` / `R1XO_WINE`, `--wineprefix` / `WINEPREFIX` | Override Wine binary or prefix on Linux/macOS |

## License

Licensed under [GPL-3.0-only](LICENSE). See [NOTICE.md](NOTICE.md) for third-party notices.
