# Valorant Auto-Music-Pauser (Rust) — Design Document

**Date:** 2026-12-25
**Status:** Approved

---

## 1. Intent & Why

Automatically pause and resume music on Windows while playing Valorant—playing music during menus, agent select, buy phase, while dead/spectating, and post-round, and pausing when the round goes live and you are alive—with zero perceptible FPS impact, minimal memory footprint, and zero anti-cheat risk.

Built directly in **Rust** as a single lightweight Windows executable (~5–10 MB, ~10–20 MB RAM, <1% of 1 CPU core), designed from day one with trait-based capture and media abstractions so the entire detection and state-machine pipeline can be developed, calibrated, and regression-tested offline against real 4K Insights Capture match recordings.

---

## 2. Goals, Non-Goals, and Anti-Goals

### Goals
- **Play/Pause only** via Windows Global System Media Transport Controls (GSMTC), supporting a preferred media player filter (defaulting to **Prism Music Player** when open, with automatic fallback to any active playing GSMTC session like Spotify, YouTube Music, or browser tabs).
- **Mode filtering via Riot Lockfile:** Active only in full/round-based modes (default allowlist: `competitive`, `swiftplay`, `unrated`, `premier`, `spikerush`). Automatically inactive in `hurm` (Team Deathmatch), `deathmatch`, menus, or when Valorant is not running.
- **Zero-resource idle mode:** When Valorant is not running (no lockfile / no `VALORANT-Win64-Shipping.exe`), drop DXGI capture devices, frame buffers, and HTTP clients completely and sleep on a lightweight 5-second check (0.00% CPU, ~3–5 MB RAM). Only initialize DXGI capture when entering an allowed `INGAME` match, and drop it immediately when returning to menus or closing Valorant.
- **4K HDR/SDR-safe pure-Rust CV:** Detect round timer, spike planted, buy phase, round end, alive vs. dead/spectating, and Tab/Buy/Flash overlays at 4 Hz with <1–2 ms CPU per poll and zero neural OCR / GPU contention—handling both Windows HDR (FP16) and SDR (8-bit) seamlessly.
- **First-class offline testability:** Replay full 4K match `.mp4` recordings through the exact production detector + state machine and assert transitions against ground-truth match event timestamps.

### Non-Goals
- **Volume ducking (`pycaw`):** Explicitly out of scope; play/pause only.
- **Twitch Helix / live stream harvesting:** Not needed now that a real 40-minute 4K Insights Capture match recording from the user's own setup is available.
- **Cross-platform support:** Windows-only (relies on WinRT GSMTC, Win32/DXGI capture, and Riot Windows lockfile).
- **In-game overlays or memory reading:** Never inject DLLs, hook DirectX, or read game memory.

### Anti-Goals (Failure Conditions)
- **Flickering music mid-round:** Pausing/resuming spuriously during flashes, smokes, Tab scoreboard checks, or Buy menu opens.
- **Fighting the user's manual pause:** Auto-resuming music that the user intentionally paused themselves.
- **Noticeable FPS drops or frame-time spikes** on a 4K monitor during competitive play.
- **Triggering in TDM / Deathmatch** where the user wants uninterrupted music.

---

## 3. Constraints

- **Platform:** Windows 10/11, 4K monitor (`3840×2160`, 16:9), Windows HDR enabled (can dynamically switch between HDR and SDR), Valorant in **Windowed Fullscreen (Borderless)**.
- **Toolchain:** Rust (`rustc 1.98.0` / `cargo 1.98.0` installed), `ffmpeg` on PATH for offline video replay/calibration.
- **Anti-cheat / ToS:** Pure read-only screen capture + read-only localhost Riot lockfile API (`https://127.0.0.1:{port}`).
- **No C++ OpenCV dependency:** Pure-Rust pixel math (luminance/HSV masks, connected components, normalized cross-correlation) over small HUD crops to keep builds fast, self-contained, and zero-DLL.

---

## 4. Approaches Considered

### Approach A — Python Prototype + OpenCV, Port to Rust Later
- Fast initial scripting, ~40–60 MB RAM, requires Python venv or PyInstaller, then a full rewrite into Rust.
- **Rejected:** Duplicates work; user prefers Rust directly, and Rust's toolchain is already installed.

### Approach B — Pure Rust Executable with `FrameSource` / `MediaController` Traits *(Chosen)*
- Single Rust workspace compiling to one `val-music.exe`.
- Pure-Rust CV on downsampled HUD ROIs runs in microseconds with zero external DLLs.
- Trait-based `FrameSource` swaps live Windows capture for an `ffmpeg`-piped 4K MP4 reader or PNG fixtures, giving Python-level iteration speed on calibration and automated regression testing without any rewrite.
- **Trade-off:** Slightly more upfront WinRT/Win32 boilerplate for GSMTC and capture, offset by the official `windows` crate and clean trait isolation.

### Approach C — Hybrid with RapidOCR / DirectML
- Uses neural OCR for timer/banners.
- **Rejected:** Pulls in ONNX/DirectML (~300 MB RAM), touches the GPU while Valorant runs, and is orders of magnitude slower than digit template matching.

---

## 5. System Architecture

```text
[LockfileGate (Riot /chat/v4/presences + Foreground Window)]
       │  Only when INGAME + allowed queueId + focused
       ▼
[FrameSource trait]  ◄── Prod: LiveCapture (4 Hz, 4K → HUD ROIs @ 1080p scale)
       │             ◄── Test: FfmpegVideoSource (.mp4 @ 4 Hz) / PngFixtureSource
       ▼
[Pure-Rust HUD Detectors]
  • TOP_TIMER (0-9 NCC digit matching + red Spike icon)
  • BUY_PHASE_BANNER
  • ROUND_END_BANNER (teal/red banner)
  • ALIVE_DEAD_HUD (own HUD vs. spectator card/banner)
  • SCOREBOARD_OVERLAY (dark neutral box + gold self-row highlight)
  • FLASH_OR_OBSCURED (bright-white flash / buy-menu hold)
       │
       ▼
[Debounced State Machine]
  • 2-frame confirmation, 1.0s cooldown (fast-path on death)
  • Pre-pause hook at buy-phase timer <= 0:03
  • MENU_OVERLAY / UNKNOWN → hold previous state
  • we_paused_it flag → respect manual pauses
       │
       ▼
[MediaController trait] ◄── Prod: Windows GSMTC Play/Pause
                        ◄── Test: MockMediaController (event log)
```

---

## 6. Key Design Decisions

### 6.1 Coarse Gate, Focus Handling & Mode Filtering (`LockfileGate`)
- Read `%LOCALAPPDATA%\Riot Games\Riot Client\Config\lockfile` (`name:pid:port:password:protocol`).
- Call `GET https://127.0.0.1:{port}/chat/v1/session` (local PUUID) and `GET https://127.0.0.1:{port}/chat/v4/presences` using Basic Auth (`riot:<password>`), with TLS cert verification disabled **strictly** on this localhost-only HTTP client.
- Base64-decode the `private` JSON field for the local player's `"valorant"` presence:
  - `sessionLoopState`: `"MENUS"`, `"PREGAME"`, `"INGAME"`.
  - `queueId`: checked against `allowed_queues` in `config.json` (default: `["competitive", "swiftplay", "unrated", "premier", "spikerush"]`; excludes `"hurm"`/TDM and `"deathmatch"`).
- **3-State Gate (`Active` / `UnfocusedHold` / `Inactive`):**
  - `Active`: `INGAME` + `queueId` in `allowed_queues` + Valorant (`VALORANT-Win64-Shipping.exe`) is the foreground window (when `only_when_focused: true`). Runs 4 Hz capture & detection.
  - `UnfocusedHold`: `INGAME` + allowed queue, but the user Alt-Tabbed away from Valorant. Stops screen capture (0 Hz) and **holds the current music state unchanged** (stays paused if paused, stays playing if playing) until Valorant regains focus.
  - `Inactive`: Valorant closed, in `MENUS` / `PREGAME`, or in a disallowed queue (e.g., `hurm`/TDM, `deathmatch`). Stops screen capture (0 Hz, sleeps 2–5 s) and resumes music if we had paused it (`paused_session_ids` non-empty).

### 6.2 State Machine & Music Rules
| State | Default Action |
| :--- | :--- |
| `NOT_RUNNING` / `MENUS` | Play (only if we paused it) |
| `PREGAME` (Agent Select) | Play (only if we paused it) |
| `BUY_PHASE` (`timer > pre_pause_sec`) | Play (only if we paused it) |
| `BUY_PHASE` (`timer <= pre_pause_sec`, default `3s`) | **Pause** |
| `LIVE_ALIVE` | **Pause** |
| `SPIKE_PLANTED_ALIVE` | **Pause** |
| `LIVE_DEAD` / `SPIKE_PLANTED_DEAD` | Play (only if we paused it) |
| `ROUND_END` | Play (only if we paused it) |
| `MENU_OVERLAY` / `UNKNOWN` (Tab, Buy Menu, Esc, Flash) | **Hold previous state** |

- **Preferred Player + Multi-Session GSMTC Tracking *(builder call for session-ID tracking)*:**
  - `config.json` includes `preferred_media_apps` (default: `["prism"]`, case-insensitive substring match against GSMTC `SourceAppUserModelId`) and `ignored_media_apps` (default: `[]`).
  - **On Pause:** Enumerate all GSMTC sessions via `GetSessions()`:
    1. First check sessions matching `preferred_media_apps` that are currently `Playing`.
    2. If none are open/playing, fall back to all currently `Playing` sessions not matching `ignored_media_apps`.
    3. Call `TryPauseAsync()` on those target session(s) and record their exact `SourceAppUserModelId`s in `paused_session_ids`. If nothing is playing, do nothing (respects manual pauses).
  - **On Play (Resume):** Only if `paused_session_ids` is non-empty, call `TryPlayAsync()` on those exact tracked session(s) and clear `paused_session_ids`. Never unpause an unrelated browser tab or a player the user manually paused.
- **Anti-flicker:**
  - Require `debounce_frames` (default `2` at 4 Hz = `0.5 s`) consecutive matching detections before switching state (allow `1`–`2` for buy-phase pre-pause).
  - `cooldown_sec` (default `1.0 s`) after a toggle before allowing a reverse toggle, with a fast-path exemption for `LIVE_ALIVE → LIVE_DEAD` so music resumes promptly upon death.

### 6.3 Live Capture (HDR/SDR) & Pure-Rust HUD Detection
- **HDR/SDR-aware live capture:** Use DXGI Desktop Duplication (`IDXGIOutput5::DuplicateOutput1`) requesting both `DXGI_FORMAT_R16G16B16A16_FLOAT` (HDR scRGB) and `DXGI_FORMAT_B8G8R8A8_UNORM` (SDR). Inspect the captured surface format per frame: if FP16 HDR, tonemap the small HUD ROI crops to SDR 8-bit BGRA (linear scRGB → Reinhard/white-point clamp → sRGB gamma) so all color and luminance thresholds match the SDR Insights Capture `.mp4` whether Windows is currently in HDR or SDR.
- Normalize all incoming frames/ROIs to a canonical 1920×1080 coordinate space so 4K live capture and 1080p-scaled test frames share identical boxes and templates.
- **Timer digits (`0`–`9`):** Extracted once from real frames of the user's 4K Insights Capture video and embedded (via `include_bytes!`) into the binary. Matched via normalized cross-correlation (NCC) so brightness/tonemapping shifts don't break recognition.
- **Alive vs. Dead:** Calibrated directly on the user's 4K video to distinguish the player's own live HUD from the teammate spectator layout/banner (so spectating a teammate with visible HP/abilities is never misclassified as alive), while naturally handling Sage res / Clove self-res / Phoenix ult.
- **Scoreboard overlay:** Require both dark neutral panel coverage **and** the gold/yellow self-row highlight band (matching the proven pattern in `valorant-recast`) to avoid false holds inside dark smokes.

### 6.4 Binaries, System Tray & Config *(builder call for 2-binary layout)*
Two thin binaries sharing one Rust library crate (`val_music_core`) to avoid Windows console-window flashing while keeping clean PowerShell stdout/piping:
- `val-music.exe` (`#![windows_subsystem = "windows"]`): silent background system tray app (Enable/Disable, current state & queue label, Reload Config, Exit).
- `val-music-cli.exe` (console subsystem):
  - `val-music-cli run --dry-run`: runs live against Valorant and logs state transitions to stdout without controlling media.
  - `val-music-cli replay <mp4> [--ground-truth <json>] [--dump-debug <dir>]`: replays a recorded match at 4 Hz through the detector + state machine and prints a timeline + accuracy report.
  - `val-music-cli calibrate <mp4_or_png>`: helper to dump annotated HUD boxes and crop digit templates.
- Config path: `%APPDATA%\ValMusicPauser\config.json` (auto-generated with defaults on first run).

### 6.5 Verification & Ground-Truth Test Dataset
- **Unit tests (`cargo test`):**
  - State machine tests: debounce, cooldown, `0:03` pre-pause, `MENU_OVERLAY` hold, `we_paused_it` manual-pause respect, Sage/Clove res.
  - Lockfile parser & `queueId` allowlist/denylist tests.
  - Detector tests on small committed PNG fixtures cropped from the user's recording (one per state + edge cases).
- **Full-match offline regression test:**
  - Runs against `C:\Users\b1a7e\Videos\Insights Capture\VALORANT - 2026-12-20T22-15-51.mp4` (3840×2160, 60 fps, 39.5 min, 26-round 14:12 OT match).
  - Ground-truth death timestamps from Insights Capture (21 deaths across 26 rounds):
    - R3 `3:36`, R4 `4:35`, R5 `6:37`, R6 `7:35`, R8 `10:01`, R9 `12:17`, R10 `13:36`, R11 `15:47`, R12 `16:55`, R13 `18:23`, R14 `20:04`, R15 `20:56`, R16 `23:32`, R17 `24:49`, R18 `26:15`, R19 `28:11`, R20 `30:02`, R21 `31:15`, R23 `33:41`, R25 `36:56`, R26 `39:08`.
  - Survived rounds: R1, R2, R7, R22, R24 (must remain `LIVE_ALIVE` through round end without false `LIVE_DEAD` toggles).
  - Acceptance bar: every death triggers `LIVE_ALIVE → LIVE_DEAD` within ~1.5 s of timestamp, zero false resumes during alive combat, and clean pre-pause transitions on buy phases across both halves and overtime.

---

## 7. Left to the Builder

- Exact Rust crate selections and versions (`windows`, `tray-icon`, `reqwest`, `serde`, `clap`, `image`, `tokio`).
- Exact DXGI HDR→SDR tonemapping curve parameters and staging-texture ROI copy strategy.
- Exact normalized HUD crop rectangles and detector thresholds tuned during calibration against the user's 4K Insights Capture video.
- Optional global emergency hotkey (e.g., `Ctrl+Alt+M`) if trivial to wire into the tray event loop.
