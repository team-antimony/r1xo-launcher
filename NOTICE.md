# Notice — r1xo Launcher

## Pre-release software disclaimer

`r1xo-launcher` is unfinished pre-release software under active development. It is provided "as is", without warranty of
any kind. Features, update formats, configuration keys, and compatibility with client or server builds may be incomplete,
unstable, or change without notice between releases. Use at your own risk.

## Non-affiliation and scope

`r1xo` is an independent community preservation and interoperability project for *Call of Duty: Online* (`3.19.26.22`,
build `1649370`). It is not affiliated with, authorized, sponsored, or endorsed by Activision Publishing, Inc., Tencent
Holdings Ltd., Raven Software, or any of their affiliates. All *Call of Duty* trademarks and game copyrights belong to
their respective owners.

This package contains only the standalone desktop launcher executable (`r1xo.exe` on Windows, `r1xo` on Linux and
macOS), `LICENSE`, and this notice. It contains no game executables, fastfiles, IIPS archives, cryptographic keys, or
extracted retail assets, and it includes no tools to circumvent copy protection. Running the game requires your own
local installation of *Call of Duty: Online* `3.19.26.22`.

When requested by the user, `r1xo-launcher` downloads and verifies separate `r1xo-client` (`GPL-3.0`) and `r1xo-server`
(`AGPL-3.0-or-later`) release archives, each governed by its own `LICENSE` and `NOTICE.md`.

## License

`r1xo-launcher` is licensed under the GNU General Public License v3.0 only (`GPL-3.0-only`). See `LICENSE` for the full
text, and https://github.com/team-antimony/r1xo-launcher for the source code.

## Third-party components

The compiled `r1xo` launcher binary statically links the following open-source Rust crates (and their transitive
dependencies):

| Component | Upstream | License |
|---|---|---|
| `tao` & `wry` | https://github.com/tauri-apps/tao, https://github.com/tauri-apps/wry | Apache-2.0 / MIT |
| `ureq` & `rustls` | https://github.com/algesten/ureq, https://github.com/rustls/rustls | MIT / Apache-2.0 / ISC |
| `zip` | https://github.com/zip-rs/zip2 | MIT |
| `pelite` | https://github.com/CasualX/pelite | MIT |
| `png` | https://github.com/image-rs/image-png | MIT / Apache-2.0 |
| `rfd` | https://github.com/PolyMeilex/rfd | MIT |
| `clap` | https://github.com/clap-rs/clap | MIT / Apache-2.0 |
| `serde`, `serde_json` & `toml` | https://github.com/serde-rs/serde, https://github.com/toml-rs/toml | MIT / Apache-2.0 |
| `sha2` | https://github.com/RustCrypto/hashes | MIT / Apache-2.0 |

At runtime, the graphical interface uses the host operating system's webview runtime (Microsoft Edge WebView2 on
Windows, WebKitGTK / GTK3 on Linux, and WebKit on macOS), which are provided by the host system and not bundled in this
archive.
