# Changelog

## Unreleased

### Added
- **Direct YouTube upload**: native OAuth 2.0 loopback sign-in + YouTube Data API v3 Resumable Upload (streaming in 64 KB chunks with progress & cancel, configurable `Unlisted` / `Private` / `Public` privacy, automatic `https://youtu.be/…` clipboard copy).
- **120 fps capture**: selectable alongside 30 and 60 fps in **Settings → Recording**.
- **Multi-app audio selection**: when **Game audio only** is enabled, pick additional apps (such as `Discord.exe`) from running windows or by executable name so they are mixed alongside the foreground game via Windows 11 WASAPI Process Loopback while keeping Spotify/browsers excluded.
- **Full Session Recording**: continuous recording straight to disk with no RAM buffer limit (2-pass disk-spooled faststart MP4 muxing using <10 MB RAM), controllable via the sidebar dock, system tray, or a configurable global hotkey (`record_hotkey`).
- **Frame-by-frame stepping & Save frame as PNG**: step ±1 frame in the player with `,` / `.` (or `<|` / `|>` buttons) and export the current frame at full native resolution as a PNG (saved and copied to clipboard).
- **Speed / Slow-motion (`0.25×`–`2×`), Game/Mic volume mix, & Text / Watermark overlay**: live playback speed selector + collapsible **Edit** panel in the player with speed export, independent **Game vol** & **Mic vol** sliders (for clips with separate tracks), and live-previewed customizable text/watermark burn-in.
- **Hardware HEVC (H.265) & AV1 encoding**: selectable in **Settings → Recording → Video codec** with automatic GPU capability detection, full MP4 mux/demux (`hvc1`/`hvcC` and `av01`/`av1C`), lossless trim support, and automatic fallback to H.264.
- **Per-game audio (Windows 11 Process Loopback)** & explicit **Output / Microphone device pickers** in **Settings → Audio** (with live **Refresh devices**).
- **Push-to-Talk (PTT)** microphone gating supporting keyboard keys and mouse side buttons (`Mouse3`/`Mouse4`/`Mouse5`) with a 250 ms release tail.
- **True Game / Mic audio separation**: saves synced `Clipr Audio` (main mix), `Clipr Game` (game-only), and `Clipr Micro` (mic-only) tracks, with a 1-click **Remove mic** button in the player and **Game only (no mic)** export option.
- **Auto game detection & game window capture**: automatically starts/stops replay around fullscreen/borderless games (5 s Alt-Tab grace period) and optionally captures only the active game window (`CreateForWindow`).
- **Automatic GPU HDR → SDR tone-mapping**: WGC `R16G16B16A16Float` capture + D3D11 `ID3D11VideoContext1` scRGB → BT.709 NV12 hardware tone-mapping + HDR-safe PNG screenshots.
- **Discreet in-game toast overlay**: click-through, no-activate Win32 layered topmost notifications (*Clip saved*, *Screenshot saved*, *Microphone ON/muted*) with zero game hooking.
- **Enhanced clip editor**: filmstrip preview + normalized audio waveform timeline, **Cut middle / multi-trim** lossless stitching (`X` shortcut), and **native animated GIF export** (median-cut 256-color palette + 4×4 Bayer dithering + LZW).
- **One-click gallery compression**: hover pill (`⚡ 20 MB`) and context menu options (**20 MB Discord free**, **25 MB email**, **1 GB Discord Nitro**) directly on gallery cards with live progress & cancel banner.
- **Link sharing (WinHTTP upload)**: 1-click upload from the player or gallery to **Litterbox**, **Catbox**, **Discord Webhook** (auto-compresses > 9.5 MB), or a **Custom HTTP POST** endpoint, copying the returned URL to the clipboard automatically.
- **Redesigned UI**: Medal.tv-inspired layout with WinRust Plus monochrome dark theme, fully in English.

### Fixed
- Fixed `clipr-audio` `capacity overflow` panic when WASAPI loopback packets carried timestamps earlier than the mixer start during slow Bluetooth microphone initialization.
- Fixed modifier hotkey capture (e.g. `Alt+F9`) terminating prematurely on modifier key press in `egui 0.37`.

## 0.2.0

### Added
- **Screenshots** (`Alt+F11`): full-resolution PNG capture from the active WGC stream with built-in image viewer.
- **Compression** (`10` / `25` / `50` / `100 MB`) via hardware Media Foundation transcoding, cancellable, never larger than source.
- **Favorites ★**: stored in NTFS alternate data streams (survives renames), protected from auto-cleanup.
- **Storage quota**: automatically recycles oldest non-favorite Clipr clips when over limit.
- **Gallery**: multi-selection (batch copy / Recycle Bin), per-game filter pills, lazy thumbnail loading & cache pruning.
- **Audio controls**: independent system/mic volumes, microphone noise gate, mic toggle hotkey, optional separate mic track.
- **Quality presets** (Light / Balanced / High quality), monitor selector, Windows Start Menu & autostart integration with automatic path repair, and portable packaging script (`tools/package.ps1`).

### Fixed
- External B-frame videos now fall back cleanly to GPU re-encoding during trim.
- Bounded MP4 sample allocations against corrupted/truncated files.
- Automatic pipeline recovery on monitor disconnect or GPU reset with exponential backoff.

## 0.1.0
- Initial replay recorder (zero-copy WGC → D3D11 → QuickSync H.264, WASAPI → AAC, custom faststart MP4 muxer), global hotkey, tray icon, and separate `egui` UI with lossless trim.
