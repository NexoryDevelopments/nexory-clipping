<p align="center">
  <img src="assets/icons/nexory.webp" width="88" alt="Nexory Clipping">
</p>

# Nexory Clipping

A lightweight, native game clipping, screen recording, and screenshot tool for Windows.

## What's included

- **Hardware-accelerated replay & recording** — Captures games via Windows Graphics Capture and Media Foundation (NVENC, AMF, QSV) in H.264, HEVC, or AV1. Buffer 15 seconds to 10 minutes in RAM (up to 512 MiB) or rotate keyframe-aligned segments on disk, or record any display manually without a game running.
- **Multi-track audio** — Capture all system audio or **Selected apps** (per-process WASAPI loopback on Windows build 20348+) alongside your microphone. MP4s put the stereo playback mix first and keep every source as a separate AAC track.
- **Built-in player & timeline editor** — Scrub multi-track clips with live per-track mute, volume, and fades, split and remove segments, keyframe-snapped trim, and copy files directly to Explorer or Discord.
- **Screenshots & region snips** — Capture the active game or freeze multi-DPI desktops to select a region, saving to WebP, PNG, or JPEG and copying straight to the clipboard.
- **Automatic game detection** — Matches the focused executable offline against a bundled game catalog, with optional daily Discord catalog refresh and per-app capture/ignore rules.
- **Cloud uploads & storage caps** — Optional DPAPI-encrypted uploads to FiveManage, Cloudflare R2, S3-compatible buckets, or custom HTTPS endpoints, plus library storage limits with oldest-first cleanup suggestions.
- **Lightweight & native** — Pure Rust + GPUI desktop app with no Electron, Node.js, or WebView2 runtime. Runs quietly from the system tray and exits its capture worker as soon as the game closes.

## Getting started

1. Download **`Nexory-Clipping-<version>-x64-setup.exe`** (installer) or **`Nexory-Clipping-<version>-x64-portable.zip`** (portable) from [Releases](https://github.com/NexoryDevelopments/nexory-clipping/releases).
2. Open **Nexory Clipping** from the Start menu — closing or minimizing the library leaves it running in the system tray.
3. When Windows asks to hide the yellow capture border, choose **Allow** (or enable it later in Windows **Settings → Privacy & security → Screenshot borders**).

Settings live in `%LOCALAPPDATA%\Nexory\config.toml`, per-app rules in `games.toml`, and upload settings in `uploads.json`. Saved media defaults to `%USERPROFILE%\Videos\nexory-clips` (an existing `%USERPROFILE%\Videos\Nexory` folder is preserved). Language packs live beside the executable in `languages/` — see [TRANSLATIONS.md](TRANSLATIONS.md) to add a translation.

### Default shortcuts

Rebind any shortcut in **Settings → Shortcuts** (one key with optional Ctrl, Alt, Shift, or Win):

| Shortcut | Action |
| --- | --- |
| `Ctrl+Alt+F8` | Save the last 30 seconds (starting at the nearest earlier keyframe) |
| `Ctrl+Alt+F9` | Screenshot the active game (or primary display outside a game) |
| `Ctrl+Alt+F10` | Freeze the desktop, snip a region, copy to clipboard, and save |
| `Ctrl+Alt+F11` | Pick a display to record, or stop the active recording |

If you want to bind `Print Screen`, turn off **Use the Print Screen key to open screen capture** in Windows **Settings → Accessibility → Keyboard**.

## How it works

One executable (`Nexory Clipping.exe`) handles all roles:

- **Library & tray (default / `--tray`)** — Native GPUI (`gpui-kit`) library, player, timeline editor, settings, snip overlay, and system tray. Closing the library window releases its UI/GPU resources while the tray stays resident.
- **Capture worker (`--capture-worker`)** — Spawned on demand while a game or manual recording is active, isolating D3D11/WGC capture, Media Foundation encoding, and WASAPI audio. Finalizes pending saves and exits cleanly when the game closes.
- **Elevated hotkey helper (`--hotkey-helper`)** — Optional user-approved relay so shortcuts keep working while an administrator-elevated game has focus.
- **Game catalog refresh (`--refresh-games`)** — Off by default. When enabled in Settings, checks Discord's public detectable-games list at most once every 24 hours and caches results locally.
- **Media probe (`--probe-media`)** — Out-of-process MP4 probing so malformed files never affect the library UI.

No DLL injection, no graphics API hooks, and no game memory reading. Focus tracking uses an out-of-context WinEvent notification with `PROCESS_QUERY_LIMITED_INFORMATION`, hotkeys use Win32 `RegisterHotKey`, upload credentials are encrypted at rest with Windows DPAPI, and diagnostic bundles (**Settings → Logs**) are opt-in and locally redacted.

## Building from source

Requires Windows (x64), `rustup` (toolchain pinned in `rust-toolchain.toml`), and LLVM-MinGW on `PATH` — no Node.js or WebView2 runtime required:

```powershell
cargo build --release --locked
cargo test --workspace --locked
```

To build the Windows installer locally (requires [Inno Setup 6](https://jrsoftware.org/isinfo.php)):

```powershell
.\installer\build-installer.ps1
```

Pass `-SkipBuild` if `target\release\nexory-gpui.exe` is already built.

## Disclaimer

- **Built with AI:** This project was built with heavy AI assistance. I prefer to be open and upfront about that — feel free to read the code, audit it, open issues, or contribute improvements.
- **Anti-cheat / capture:** Nexory Clipping uses standard Windows Graphics Capture without DLL injection, graphics API hooks, or game memory reading, though some competitive titles or anti-cheat policies may still restrict screen capture.
