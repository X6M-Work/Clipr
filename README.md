# Clipr

Ultra-lightweight native game replay recorder and clip editor for Windows 11 (~3 MB portable `.exe`, zero telemetry, zero forced accounts, anti-cheat safe).

Keeps the last **N** seconds of gameplay continuously in RAM using zero-copy GPU hardware encoding (**H.264 / HEVC / AV1** + **AAC**), and saves instant faststart MP4 clips on a global hotkey.

## Highlights

- **Zero-copy GPU pipeline**: Windows Graphics Capture (WGC) → D3D11 `ID3D11VideoProcessor` (NV12 + scaling) → Media Foundation hardware encoder (**H.264**, **HEVC / H.265**, or **AV1** with automatic fallback to H.264) at **30 / 60 / 120 fps** → in-memory encoded ring buffer → custom faststart MP4 muxer.
- **Full Session Recording**: Record entire matches continuously straight to disk with no RAM buffer cap (2-pass disk-spooled faststart MP4 muxing using <10 MB RAM), toggled from the sidebar, system tray, or a global hotkey.
- **Automatic GPU HDR → SDR tone-mapping**: Captures HDR displays in `R16G16B16A16Float` (linear scRGB) and hardware tone-maps to SDR BT.709 in the same GPU pass (including HDR-safe PNG screenshots).
- **Per-game & multi-app audio + full mic control**:
  - Explicit output & microphone device pickers (WASAPI), plus automatic dual-endpoint capture for gaming headsets with separate Game/Chat devices
  - **Game audio only + extra apps** via Windows 11 WASAPI Process Loopback (capture the foreground game plus selected apps like Discord while excluding Spotify/browser)
  - **Push-to-Talk (PTT)** supporting keyboard keys and mouse side buttons (`Mouse3` / `Mouse4` / `Mouse5`) with a 250 ms release tail
  - **Noise gate** (cuts keyboard clacks & background hum between speech)
  - **True Game / Mic separation**: writes 3 synced AAC tracks (`Clipr Audio` main mix, `Clipr Game` game-only, `Clipr Micro` mic-only) so you can **remove your microphone losslessly** or **rebalance Game & Mic volumes** after recording
- **Game detection & discreet overlay**:
  - **Auto-record** when a fullscreen/borderless game is running (with a 5 s Alt-Tab grace period)
  - **Game window capture** (`CreateForWindow`) so desktop & Alt-Tabs never leak into clips
  - Click-through Win32 topmost toast overlay (*Clip saved*, *Session saved*, *Screenshot saved*, *Microphone ON/muted*) — zero DirectX/Vulkan hooking, anti-cheat safe, 0% CPU when idle
- **Built-in native clip library & editor** (separate `egui` process — releases 100% of its RAM when closed):
  - Search, game filters, ★ Favorites (NTFS alternate data streams — survive renames), multi-select copy/trash, and **1-click 20 MB Discord compress** right from the gallery card hover
  - **Filmstrip + audio waveform** timeline, lossless **Trim** & **Cut middle / multi-trim** stitching, lossless **Remove mic** / audio track export
  - **Frame-by-frame stepping (`,` / `.`) & Save frame as PNG** (full native resolution, saved and copied to clipboard)
  - **Speed / Slow-motion (`0.25×`–`2×`)**, **independent Game / Mic volume sliders**, and **text / watermark overlay** with live canvas preview and GPU-accelerated export
  - **Native animated GIF export** (median-cut 256-color palette + 4×4 Bayer dithering + LZW, zero external tools)
  - **One-click link upload** via native WinHTTP (**Litterbox**, **Catbox**, **Discord Webhook** with auto < 9.5 MB compression, **YouTube** via OAuth 2.0 + Resumable Upload API v3, or **Custom HTTP POST**) with automatic clipboard link copy

## Build & Usage

```powershell
cargo build --release
.\target\release\clipr.exe
```

Create a portable release package (`dist\Clipr-<version>.zip` with SHA-256 hash):

```powershell
powershell -ExecutionPolicy Bypass -File tools\package.ps1
```

### Quick Start

- **Double-click `clipr.exe`**: starts the background recorder (if not already running) and opens the UI.
- **`Alt+F10`** (default): saves the last 30 seconds to `%USERPROFILE%\Videos\Clipr\`.
- **`Alt+F11`** (default): captures a full-resolution PNG screenshot next to your clips (~50 ms, HDR-safe).
- **Tray icon**: left-click opens the UI; right-click opens quick actions (Latest clip, Save clip, Screenshot, Pause, Microphone toggle, Open folder, Quit).
- `clipr.exe --background`: starts the recorder only (used for Windows autostart).
- `clipr.exe --ui [clip.mp4]`: opens the UI directly (optionally on a specific clip).
- `clipr.exe --quit`: cleanly stops the running recorder.
- Log file: `%APPDATA%\Clipr\clipr.log` (set `CLIPR_LOG=debug` for verbose logging).

### Player Keyboard Shortcuts

`Space` / `K` Play/Pause · `←` / `→` (`J` / `L`) ±5 s · `,` / `.` Step ±1 frame · `I` / `O` Set trim start/end · `X` Cut middle section · `F` Toggle favorite · `Ctrl+C` Copy file · `Del` Move to Recycle Bin · `Esc` Close trim / back to Library.

## Configuration — `%APPDATA%\Clipr\config.toml`

All settings can be edited live in the **Settings** tab (hot-reloaded without restarting Clipr):

| Key | Default | Description |
|---|---|---|
| `buffer_seconds` | `30` | Replay buffer duration in seconds (`5`–`300`) |
| `fps` | `60` | Frame rate (`30`, `60`, or `120`) |
| `output_height` | `0` | Encoded height (`0` = native screen height; GPU downscale) |
| `video_bitrate_kbps` | `12000` | Average video bitrate (peak-constrained VBR at 1.5×) |
| `video_codec` | `"h264"` | Hardware video codec: `"h264"`, `"hevc"`, or `"av1"` |
| `monitor` | `""` | Target display device name (e.g. `\\.\DISPLAY2`; empty = primary) |
| `auto_record_games` | `false` | Record automatically only while a game is running (5 s Alt-Tab grace) |
| `game_window_capture` | `false` | Capture only the active game window instead of the full display |
| `overlay_notifications` | `true` | Show discreet click-through top-right Win32 toast notifications |
| `hotkey` | `"Alt+F10"` | Global hotkey to save a replay clip |
| `screenshot_hotkey` | `"Alt+F11"` | Global hotkey for PNG screenshots (`""` = disabled) |
| `mic_hotkey` | `""` | Global hotkey to toggle microphone on/off |
| `record_hotkey` | `""` | Global hotkey to start/stop Full Session Recording |
| `output_dir` | `Videos\Clipr` | Clips output folder |
| `system_audio` | `true` | Capture system/game audio |
| `audio_output_device` | `""` | WASAPI output device ID (`""` = Windows default + Communications endpoint) |
| `game_audio_only` | `false` | Capture only the foreground game's audio (Windows 11 Process Loopback) |
| `extra_audio_apps` | `[]` | Extra app executables (e.g. `["Discord.exe"]`) to include when `game_audio_only` is enabled |
| `microphone` | `false` | Capture microphone into clips |
| `mic_device` | `""` | WASAPI microphone device ID (`""` = Windows default) |
| `mic_ptt_key` | `""` | Push-to-Talk key or mouse button (`"V"`, `"Mouse4"`, `"LeftAlt"`, …) |
| `mic_noise_gate` | `false` | Microphone noise gate (−40 dBFS threshold, 250 ms hold) |
| `separate_mic_track` | `false` | Save separate `Clipr Game` + `Clipr Micro` tracks for lossless mic removal |
| `system_volume` / `mic_volume` | `100` | Source gain in percent (`0`–`300`), applied live |
| `audio_bitrate_kbps` | `160` | AAC-LC stereo 48 kHz bitrate (`96`, `128`, `160`, or `192`) |
| `sound_on_save` | `true` | Confirmation beep on save/toggle |
| `name_by_game` | `false` | Prefix filenames with the foreground game name |
| `max_storage_gb` | `0` | Max clips folder size in GB (`0` = unlimited; recycles oldest non-favorite clips) |
| `upload_provider` | `"litterbox"` | Link upload target: `"litterbox"`, `"catbox"`, `"discord"`, `"youtube"`, or `"custom"` |
| `upload_expiry` | `"24h"` | Litterbox retention (`"1h"`, `"12h"`, `"24h"`, `"72h"`) |
| `upload_url` | `""` | Discord Webhook URL or custom multipart POST URL |
| `upload_userhash` | `""` | Optional Catbox account userhash |
| `youtube_client_id` / `youtube_client_secret` | `""` | Google Cloud Desktop OAuth credentials for direct YouTube upload |
| `youtube_privacy` | `"unlisted"` | Default YouTube privacy (`"unlisted"`, `"private"`, or `"public"`) |

## Architecture

```
Main thread: Win32 message loop (tray-icon, global-hotkey, IPC, game detection)
       │ Save                                        ┌──── Ring buffer (Mutex) ─────┐
       ▼                                             │ Encoded H.264/HEVC/AV1 + AAC │
WGC FrameArrived (free-threaded, 3 buffers, SDR/HDR) │ Arc<[u8]>, QPC timestamps    │
  └ VideoProcessorBlt (BGRA/FP16 → NV12 SDR on GPU)  │ Whole GOPs starting on IDR   │
clipr-video: fixed-fps timer → HW MFT Encoder ──────►│                              │
clipr-audio: WASAPI loopback/process-loopback + mic  │                              │
  → QPC timeline mixer (+ PTT/gate) → MFT AAC ──────►│                              │
                                                     └──────────────┬───────────────┘
                                  instant snapshot (Arc clone ~0.2ms)│
                                                                    ▼
                              clipr-mux: pure-Rust faststart MP4 muxer → atomic rename
```

- **Minimal footprint**: Recorder uses ~0.6–1.6% CPU and ~40–60 MB working set at 1080p60; UI runs in a separate process and uses 0 bytes when closed.
- **No external binaries**: No FFmpeg, no WebView/Electron, no `rc.exe` (`build.rs` emits the Windows `.res` icon, manifest, and version info directly).
- **Safety discipline**: All `unsafe` Win32/COM interop is isolated inside `src/sys/` with documented safety invariants.

## Tests & Benchmarks

```powershell
cargo test                                         # unit tests (mux/demux, HEVC/AV1, multi-trim, GIF, upload, PTT, audio mix…)
.\target\release\clipr.exe --capture-test 10       # WGC capture FPS diagnostic
.\target\release\clipr.exe --encode-test 10        # hardware encoder diagnostic
.\target\release\clipr.exe --save-test 10          # end-to-end replay save test
.\target\release\clipr.exe --loopback-test 5       # WASAPI loopback diagnostic
.\target\release\clipr.exe --verify clip.mp4       # full Media Foundation decode verification
.\target\release\clipr.exe --trim clip.mp4 12 18   # lossless CLI trim
.\target\release\clipr.exe --compress clip.mp4 10  # hardware re-encode under 10 MB
.\target\release\clipr.exe --monitors              # list connected displays & HDR status
```

See [CHANGELOG.md](CHANGELOG.md) for version history.
