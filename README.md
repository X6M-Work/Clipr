# Clipr

Ultra-lightweight native game replay recorder and clip editor for Windows 11 (~3 MB portable `.exe`, zero telemetry, zero forced accounts, anti-cheat safe).

Keeps the last **N** seconds of gameplay continuously in RAM (or in temporary files on disk) using zero-copy GPU hardware encoding (**H.264 / HEVC / AV1** + **AAC**), and saves instant faststart MP4 clips on a global hotkey (plus an optional **short clip** hotkey that keeps only the last 10–60 s).

## Highlights

- **Zero-copy GPU pipeline**: Windows Graphics Capture (WGC) → D3D11 `ID3D11VideoProcessor` (NV12 + scaling) → Media Foundation hardware encoder (**H.264**, **HEVC / H.265**, or **AV1** with automatic fallback to H.264) at **30 / 60 / 120 fps** → in-memory encoded ring buffer → custom faststart MP4 muxer.
- **Full Session Recording**: record entire matches straight to disk with no RAM buffer cap (2-pass disk-spooled faststart MP4 muxing using <10 MB RAM), toggled from the sidebar, system tray, or a global hotkey.
  - **Chapters**: each clip saved during a session becomes a `Clip N` chapter (starting where that clip starts, never before the previous one ends); the optional **bookmark hotkey** (or tray *Bookmark this moment*) adds `Bookmark N` chapters (from 10 s before the press) without saving a clip
  - Chapters show on the player timeline and in a **◆ Chapters** menu (jump, `PgUp` / `PgDn`, `C` to trim to one, or **export each chapter as a clip**), survive lossless trims, appear in VLC / mpv, and become YouTube chapters when uploaded
  - **Crash recovery**: if Clipr or the PC goes down mid-session, the next start rebuilds the recording (`<game>_Session_Recovered_…mp4`, at most ~1 s lost)
  - A **Sessions** tab in the gallery lists full recordings; cards show their chapter count (`◆ N`)
- **Low footprint by design**: variable frame rate on static screens (a still desktop encodes ~4 frames/s instead of 60, keyframe every second), optional **disk-backed replay buffer** (a few hundred KB of RAM instead of tens of MB), and **session-only mode** where instant replays are read back from the session file instead of a second copy. Saves stream packets one at a time, so they never hold the clip in memory. Measured on a still 720p desktop: about 90 MB private memory and 0.1 % CPU, against about 104 MB and 0.9 % for 0.2.0 (`tools/ramcompare.ps1` reproduces the comparison).
- **Automatic GPU HDR → SDR tone-mapping**: Captures HDR displays in `R16G16B16A16Float` (linear scRGB) and hardware tone-maps to SDR BT.709 in the same GPU pass (including HDR-safe PNG screenshots).
- **Per-game & multi-app audio + full mic control**:
  - Explicit output & microphone device pickers (WASAPI), plus automatic dual-endpoint capture for gaming headsets with separate Game/Chat devices
  - **Game audio only + extra apps** via Windows 11 WASAPI Process Loopback (capture the foreground game plus selected apps like Discord while excluding Spotify/browser)
  - **Push-to-Talk (PTT)** supporting keyboard keys and mouse side buttons (`Mouse3` / `Mouse4` / `Mouse5`) with a 250 ms release tail
  - **Noise gate** (cuts keyboard clacks & background hum between speech)
  - **True Game / Mic separation**: writes 3 synced AAC tracks (`Clipr Audio` main mix, `Clipr Game` game-only, `Clipr Micro` mic-only) so you can **remove your microphone losslessly** or **rebalance Game & Mic volumes** after recording
- **Game detection & discreet overlay**:
  - **Auto-record** when a fullscreen/borderless game is running (with a 5 s Alt-Tab grace period); **Always a game / Never a game** lists for windowed games and fullscreen apps that aren't games, and the tray tooltip names the detected game
  - **Game window capture** (`CreateForWindow`) so desktop & Alt-Tabs never leak into clips
  - Click-through Win32 topmost toast overlay (*Clip saved*, *Session saved*, *Screenshot saved*, *Microphone ON/muted*) — zero DirectX/Vulkan hooking, anti-cheat safe, 0% CPU when idle
- **Built-in native clip library & editor** (separate `egui` process — releases 100% of its RAM when closed):
  - Search (by name or game), game filters (renamed clips keep their game folder's filter), ★ Favorites (NTFS alternate data streams — survive renames), multi-select copy/trash/favorite/**merge** (lossless, one chapter per clip), rename from the card menu (`F2`), and **1-click 20 MB Discord compress** right from the gallery card hover
  - **Automatic cleanup** by folder size and/or clip age (favorites are never touched; cards warn 3 days before), a safe fallback to `Videos\Clipr` when the clips folder is unplugged, and free disk space in the footer (notifications warn below 2 GB)
  - **Hover preview**: rest the pointer on a video card and move it across the thumbnail to skim through the clip; hovering the player's timeline shows the frame at that point
  - `N` / `P` step through clips from the player; deleting a clip opens the next one; long recordings (2 min+) **resume where you stopped** (position kept in an NTFS stream of the clip, like favorites, and shown as a progress bar on its card)
  - **Filmstrip + audio waveform** timeline, lossless **Trim** & **Cut middle / multi-trim** stitching, lossless **Remove mic** / audio track export
  - **Screenshot viewer** with zoom (wheel, drag, double-click 100 %), animated GIF playback (Space pauses), and **crop** to a new PNG copied to the clipboard
  - **Frame-by-frame stepping (`,` / `.`) & Save frame** (full native resolution, PNG or JPG like screenshots, saved and copied to clipboard)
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

Measure CPU and memory of each running Clipr process (recorder and window separately):

```powershell
powershell -ExecutionPolicy Bypass -File tools\mem.ps1 -Seconds 30
```

Measure the library window's own memory (off-screen window on a test folder; config, log and thumbnail cache stay inside it, the breakdown is written to `<dir>\clipr.log`):

```powershell
.\target\release\clipr.exe --ui-probe $env:TEMP\clipr-probe 20
```

Compare the recorder's memory and CPU between an older build and the current one (temporary copies in `--save-test` mode, stopped before any clip is saved; the running Clipr is not touched, and the old build is skipped if the microphone is on in your config):

```powershell
powershell -ExecutionPolicy Bypass -File tools\ramcompare.ps1 -Old dist\Clipr-0.2.0\clipr.exe -Seconds 60
```

### Quick Start

- **Double-click `clipr.exe`**: starts the background recorder (if not already running) and opens the UI.
- **`Alt+F10`** (default): saves the last 30 seconds to `%USERPROFILE%\Videos\Clipr\`.
- **`Alt+F11`** (default): captures a full-resolution PNG (or JPG) screenshot next to your clips (~50 ms, HDR-safe).
- **Tray icon**: left-click opens the UI; right-click opens quick actions (Latest clip, Save clip, Screenshot, Pause, Microphone toggle, Open folder, Quit).
- `clipr.exe --background`: starts the recorder only (used for Windows autostart).
- `clipr.exe --ui [clip.mp4]`: opens the UI directly (optionally on a specific clip).
- `clipr.exe --quit`: cleanly stops the running recorder.
- `clipr.exe <clip.mp4 | screenshot.png>`: opens that file in the library window, even one already open (Settings → Windows integration → *Show Clipr in "Open with"* adds it to File Explorer's *Open with* menu; dropping a file on the exe works too); `clipr.exe --help` lists every option.
- Log file: `%APPDATA%\Clipr\clipr.log` (set `CLIPR_LOG=debug` for verbose logging).
- Locking Windows does not pause recording: the last image keeps being encoded (2 frames/s) with system audio. Turn on **Settings → Recording → Pause the replay while Windows is locked** (`pause_when_locked`) to skip that time; a full recording in progress keeps going.
- Static screens are encoded at a variable frame rate (at least 2 frames/s, a keyframe every second); set `CLIPR_CFR=1` to force a fixed frame rate.

### Player Keyboard Shortcuts

`F1` anywhere in the library window lists all these shortcuts.

`Space` / `K` Play/Pause · `←` / `→` (`J` / `L`) ±5 s (`Shift` ±1 s) · `Home` / `End` Start/end (of the trim, if any) · `↑` / `↓` Volume ±10 % · `M` Mute · `R` Loop (the trim, if any) · `,` / `.` Step ±1 frame · `PgUp` / `PgDn` Previous/next session chapter · `C` Trim to current chapter · `I` / `O` Set trim start/end · `X` Cut middle section · `N` / `P` Next/previous clip (as listed in the gallery) · `F` Toggle favorite · `F2` Rename · `Ctrl+C` Copy file · `Del` Move to Recycle Bin · `Esc` Close trim / back to Library.

### Screenshot Viewer

`←` / `→` Previous/next screenshot · `Home` / `End` First/last · mouse wheel (or `+` / `-`) Zoom · drag Pan · double-click Fit / 100 % · `0` Fit · `1` Real size · `C` Crop (drag an area, `Enter` saves `<name>_crop.png` and copies it, `Esc` cancels) · `Space` Pause/resume a GIF · `F` Favorite · `F2` Rename · `Ctrl+C` Copy · `Del` Move to Recycle Bin · `Esc` Back.

### Gallery Keyboard Shortcuts

`←` `→` `↑` `↓` Move between clips · `Home` / `End` First/last clip · `Enter` Open · `Space` Select · `Ctrl+click` Add to selection · `Shift+click` Select a range · `Ctrl+A` Select all shown · with a selection (or on the framed clip when nothing is selected): `Ctrl+C` Copy the files (paste in Discord, Explorer…) · `F` Toggle favorite · `F2` Rename (one clip selected) · `Del` Move to Recycle Bin · `Esc` Clear selection. Right-click a card for *Rename…*, upload, compress and more.

Everywhere: `F1` Keyboard shortcuts · `Ctrl` `+` / `Ctrl` `-` Interface zoom (remembered) · `Ctrl` `0` Reset zoom.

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
| `always_games` | `[]` | Executables always treated as games, even windowed (e.g. `["Minecraft"]`) |
| `never_games` | `[]` | Executables never treated as games, even fullscreen (e.g. `["PotPlayerMini64"]`) |
| `auto_session_games` | `false` | Start a full session recording when a game launches; save it when the game process exits (Alt-Tabs don't end it) |
| `pause_when_locked` | `false` | Pauses the replay while Windows is locked and resumes on unlock (never interrupts a full recording or a manual pause) |
| `game_window_capture` | `false` | Capture only the active game window instead of the full display |
| `overlay_notifications` | `true` | Show discreet click-through top-right Win32 toast notifications |
| `hotkey` | `"Alt+F10"` | Global hotkey to save a replay clip |
| `screenshot_hotkey` | `"Alt+F11"` | Global hotkey for screenshots (`""` = disabled) |
| `screenshot_format` | `"png"` | Screenshot file format: `"png"` (lossless) or `"jpg"` (quality 92; much smaller for game scenes, larger for plain desktop or text) |
| `copy_screenshots` | `false` | Also copy each screenshot file to the clipboard (paste with `Ctrl+V` in Discord, Explorer…) |
| `mic_hotkey` | `""` | Global hotkey to toggle microphone on/off |
| `record_hotkey` | `""` | Global hotkey to start/stop Full Session Recording |
| `bookmark_hotkey` | `""` | Global hotkey that adds a `Bookmark N` chapter to the current full session (no clip file) |
| `short_clip_hotkey` | `""` | Saves only the last `short_clip_seconds` of the replay (starting on the keyframe just before); empty = disabled (the tray's *Save last N s* still works) |
| `short_clip_seconds` | `15` | Length of a short clip (5–300 s; Settings offers 10 / 15 / 30 / 60 s) |
| `clip_after_seconds` | `0` | Post-roll: clips also include this many seconds after the hotkey (0–30; Settings offers 3 / 5 / 10 s). The whole replay before the press is kept |
| `pause_hotkey` | `""` | Global hotkey that pauses / resumes recording (shows a *Recording paused* / *resumed* notification; pausing ends a full recording) |
| `replay_during_session` | `true` | Keep a separate replay buffer during a full session (`false` = replays are read back from the session file; almost no replay memory) |
| `replay_on_disk` | `false` | Keep the replay buffer in temp segment files instead of RAM (few hundred KB of RAM, continuous disk writes) |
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
| `folder_per_game` | `false` | Saves clips, screenshots and full recordings to `<output_dir>\<game>`; the library, cleanup and *Play latest clip* include those subfolders |
| `max_storage_gb` | `0` | Max clips folder size in GB (`0` = unlimited; recycles oldest non-favorite clips) |
| `max_age_days` | `0` | Clips older than this many days (favorites excluded) go to the Recycle Bin, checked at startup, after each save and every 6 h; `0` = keep forever |
| `upload_provider` | `"litterbox"` | Link upload target: `"litterbox"`, `"catbox"`, `"discord"`, `"youtube"`, or `"custom"` |
| `upload_expiry` | `"24h"` | Litterbox retention (`"1h"`, `"12h"`, `"24h"`, `"72h"`) |
| `upload_url` | `""` | Discord Webhook URL or custom multipart POST URL (stored DPAPI-encrypted; a plain value typed by hand is accepted) |
| `upload_userhash` | `""` | Optional Catbox account userhash (stored DPAPI-encrypted) |
| `youtube_client_id` / `youtube_client_secret` | `""` | Google Cloud Desktop OAuth credentials for direct YouTube upload (the secret is stored DPAPI-encrypted) |
| `youtube_privacy` | `"unlisted"` | Default YouTube privacy (`"unlisted"`, `"private"`, or `"public"`) |
| `youtube_refresh_token` | `""` | Written by **Settings → Storage & Share → Sign in with Google**; stored encrypted with Windows DPAPI (`dpapi:…`, readable only by your Windows account on this PC). Cleared by *Sign out* |

## Architecture

```
Main thread: Win32 message loop (tray-icon, global-hotkey, IPC, game detection)
       │ Save                                        ┌──── Ring buffer (Mutex) ─────┐
       ▼                                             │ Encoded H.264/HEVC/AV1 + AAC │
WGC FrameArrived (free-threaded, 3 buffers, SDR/HDR) │ Arc<[u8]>, QPC timestamps    │
  └ VideoProcessorBlt (BGRA/FP16 → NV12 SDR on GPU)  │ Whole GOPs starting on IDR   │
clipr-video: fps timer (VFR) → HW MFT Encoder ──────►│                              │
clipr-audio: WASAPI loopback/process-loopback + mic  │                              │
  → QPC timeline mixer (+ PTT/gate) → MFT AAC ──────►│                              │
                                                     └──────────────┬───────────────┘
                                  instant snapshot (Arc clone ~0.2ms)│
                                                                    ▼
                              clipr-mux: pure-Rust faststart MP4 muxer → atomic rename
```

- **Minimal footprint**: Recorder uses ~0.6–1.6% CPU and ~40–60 MB working set at 1080p60; UI runs in a separate process (about 13 MB in Task Manager on an idle gallery) and uses 0 bytes when closed.
- **No external binaries**: No FFmpeg, no WebView/Electron, no `rc.exe` (`build.rs` emits the Windows `.res` icon, manifest, and version info directly).
- **Safety discipline**: All `unsafe` Win32/COM interop is isolated inside `src/sys/` with documented safety invariants.

## Tests & Benchmarks

```powershell
cargo test                                         # unit tests (mux/demux, HEVC/AV1, multi-trim, GIF, upload, PTT, audio mix…)
.\target\release\clipr.exe --capture-test 10       # WGC capture FPS diagnostic
.\target\release\clipr.exe --encode-test 10        # hardware encoder diagnostic
.\target\release\clipr.exe --save-test 10          # end-to-end replay save test
.\target\release\clipr.exe --session-test 8        # full session to disk with replay off
.\target\release\clipr.exe --recover-test          # remux spools left in %TEMP%\Clipr-tests by a killed --session-test
$env:CLIPR_CODEC='hevc'; .\target\release\clipr.exe --save-test 6   # same with another codec (h264 / hevc / av1)
$env:CLIPR_SHORT_CLIP='5'; .\target\release\clipr.exe --save-test 12  # short clip: only the last 5 s
$env:CLIPR_AFTER='3'; .\target\release\clipr.exe --save-test 8   # post-roll: 8 s before + 3 s after the save
$env:CLIPR_SHOTS='4'; .\target\release\clipr.exe --screenshot-test   # screenshot burst (default 1; CLIPR_SHOT_FORMAT=jpg for JPG)
cargo test --release encoder_qvs_bench -- --ignored --nocapture   # encoder quality/speed bench (needs ffmpeg; CLIPR_CODEC=hevc)
cargo test --release sys::player -- --ignored     # headless player checks: playback, resume seek, loop, marking a playing clip (needs ffmpeg + GPU)
cargo test --release gifplay -- --ignored          # animated GIF frames vs ffmpeg's decoder (needs ffmpeg)
$env:CLIPR_QVS='100'; .\target\release\clipr.exe   # try another encoder quality/speed setting (0..100, default 33)
$env:CLIPR_WGC_BUFFERS='2'; .\target\release\clipr.exe   # try a smaller capture frame pool (2..4, default 3)
.\target\release\clipr.exe --loopback-test 5       # WASAPI loopback diagnostic
.\target\release\clipr.exe --verify clip.mp4       # full Media Foundation decode verification
.\target\release\clipr.exe --trim clip.mp4 12 18   # lossless CLI trim
.\target\release\clipr.exe --compress clip.mp4 10  # hardware re-encode under 10 MB
.\target\release\clipr.exe --gif clip.mp4 12 18     # animated GIF (480 px, 15 fps)
.\target\release\clipr.exe --merge a.mp4 b.mp4      # lossless merge (a_merged.mp4, one chapter per clip)
.\target\release\clipr.exe --edit clip.mp4 12 18 0.5 # edited re-encode (0.5 = slow motion)
.\target\release\clipr.exe --monitors              # list connected displays & HDR status
```

See [CHANGELOG.md](CHANGELOG.md) for version history.
