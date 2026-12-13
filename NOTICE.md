# Notice

## Project scope

r1xo is a client modification and launcher. It is not affiliated with, authorized, or endorsed by Activision or
Tencent; Call of Duty Online and its assets are their property. This repository ships no game executables, zones,
fastfiles, Scaleform movies or extracted assets; the small name/value tables under `tools/data` and `tools/net`
are derived data (dvar names, field layouts), not game code.

This repository does **not** include tools to decrypt, unpack, or otherwise circumvent the protection of any game,
and it does not distribute game content. Running r1xo requires a copy of the Call of Duty: Online 3.19.26.22 client
that you supply yourself; preparing that copy is outside the scope of this project.

What the tools here do:

- `tools/data` reads tables and settings from the memory of your own running client (with frida) and writes them to
  `data\`, which is not in git.
- `tools/net` decodes the client-server network protocol (packets, snapshots, rcon) for debugging.
- `backend/` is a local stand-in for the online services the client talks to; its certificates and keys are
  generated on your PC.

Release packages include the official English localization overlay (`r1xo-english.txt`, kept out of this git repository);
files you may add yourself include user-supplied localization overrides or third-party language packs (`custom_localization.txt`,
read by `cx_loc`), inspect animations from your own 3.19.26.22 install (`r1_xanims_319.bin`), and the tables in `data\`.

## Third-party code

| Component | Where | License |
|---|---|---|
| [Dear ImGui](https://github.com/ocornut/imgui) 1.92.7, with its DX9 and Win32 backends | `deps/imgui` | MIT ([deps/imgui/LICENSE.txt](deps/imgui/LICENSE.txt)) |
| [premake](https://premake.github.io/) 5, which includes Lua 5.3 | `tools/premake5.exe` | BSD-3-Clause ([tools/premake-license.txt](tools/premake-license.txt)); Lua: MIT |
| The movement dvars, a port of [iw4x](https://github.com/iw4x/iw4x-client)'s `PlayerMovement` | `src/client/component/movement.c` | GPL-3.0 |
| The controller support, a C reimplementation of [iw4x](https://github.com/iw4x/iw4x-client)'s `Gamepad` design (deadzones, turn rates, button and menu handling) | `src/client/component/gamepad.c` | GPL-3.0 |

The 3.19 platform services in `backend/local_auth` were reconstructed from clean-room protocol analysis and the
client's own readers.

Everything else is r1xo's own and licensed under GPL-3.0 ([LICENSE](LICENSE)).
