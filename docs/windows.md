# Windows

`melba` and `melbad` build and run natively on Windows 10/11 (`x86_64`); WSL is
not involved. There is no Windows release or installer: build from source.

## What differs from Linux

| Part | Linux | Windows |
|---|---|---|
| Local files | ALSA `hw:` | WASAPI exclusive mode, falling back to the shared mixer |
| Apple Music | `melbad` decodes the stream itself | Apple's own web player, in a hidden WebView2 owned by `melbad` |
| Lossless Apple Music (ALAC) | External wrapper service | Not available |
| Frontend to daemon | D-Bus / MPRIS | A named pipe only the same user can open |
| Media keys and system panel | MPRIS from `melbad` | System media controls from `melba` |

Consequences of using Apple's player for subscription tracks:

- Apple chooses the rendition. It plays through the Windows mixer, so the
  selected exclusive device and the `BITPERFECT` verdict apply to local files only.
- There is no gapless prefetch between subscription tracks.
- The stream-quality and ALAC rows are not shown in Settings.

The terminal UI (`melba-tui`) has not been ported.

## Build

Needs [rustup](https://rustup.rs/), the Visual Studio Build Tools with the
"Desktop development with C++" workload, and the WebView2 runtime (part of
Windows 11). From the repository root:

```powershell
cargo build --release --locked --bin melbad
cargo build --release --locked --manifest-path crates/melba/Cargo.toml
```

The two workspaces have separate output folders. Put
`target\release\melbad.exe` and `crates\melba\target\release\melba.exe` in the
same folder: `melba.exe` starts the `melbad.exe` beside it and stops it on exit.

Neither program is signed, so Smart App Control blocks them while it is on.

## Use

Start `melba.exe` and sign in, or run `melbad auth open`. Sign-in happens on
Apple's page in a WebView2 window; an Apple Music subscription is required.
`melbad doctor` shows what is missing, and `melbad probe` lists output devices.

| Contents | Folder |
|---|---|
| Settings | `%APPDATA%\melba` |
| State, cache, data (including the WebView2 profile) | `%LOCALAPPDATA%\melba` |

`XDG_CONFIG_HOME`, `XDG_STATE_HOME`, `XDG_CACHE_HOME` and `XDG_DATA_HOME`
override these as they do on Linux.
