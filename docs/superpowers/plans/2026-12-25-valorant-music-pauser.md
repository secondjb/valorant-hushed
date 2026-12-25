# Valorant Auto-Music-Pauser (Rust) Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Build a lightweight, zero-resource-when-idle Rust Windows app (`val-music.exe` tray + `val-music-cli.exe`) that automatically pauses and resumes music during live Valorant rounds using Riot lockfile mode filtering, HDR/SDR-safe DXGI capture, pure-Rust HUD detection, and Windows GSMTC, verified offline against a 39.5-minute 4K Insights Capture match recording.

**Architecture:** One shared Rust library crate (`val_music_core` in `src/`) with trait boundaries for `LockfileGate`, `FrameSource`, and `MediaController`, feeding two thin binaries: a silent `#![windows_subsystem = "windows"]` tray executable (`val-music.exe`) and a console CLI (`val-music-cli.exe`) for calibration, dry-run logging, and offline 4 Hz MP4 replay testing. Production drops all DXGI devices, frame buffers, and HTTP clients whenever Valorant is not in an allowed `INGAME` match.

**Tech Stack:** Rust 1.98 (`cargo`), `windows` (WinRT GSMTC, DXGI `DuplicateOutput1`, Win32 foreground window), `tray-icon`, `reqwest` (`rustls-tls`), `tokio`, `serde`/`serde_json`, `base64`, `clap`, `image`, `ffmpeg` (offline video test harness only).

**Spec:** `docs/superpowers/specs/2026-12-25-valorant-music-pauser-design.md`

## Global Constraints

- **Platform:** Windows 10/11, 4K monitor (`3840×2160`, 16:9), Windows HDR enabled (can dynamically switch HDR/SDR), Valorant in Windowed Fullscreen.
- **Toolchain:** Rust `1.98.0`, PowerShell 5.1 (use `;`, never `&&`), `ffmpeg` on PATH.
- **No C++ OpenCV dependency:** Pure-Rust pixel math only over canonical `1920×1080` HUD crops.
- **Anti-cheat / ToS:** Read-only screen capture + read-only localhost Riot lockfile (`https://127.0.0.1:{port}` with TLS verify disabled strictly on that localhost client). Never read game memory or inject DLLs.
- **Play/Pause only:** Windows GSMTC only (no `pycaw` volume ducking). Default `preferred_media_apps = ["prism"]`, fallback to any currently playing session (excluding `ignored_media_apps`).
- **Allowed modes default:** `["competitive", "swiftplay", "unrated", "premier", "spikerush"]` (excludes `"hurm"`/TDM and `"deathmatch"`).
- **Zero-resource idle:** Drop DXGI capture, frame buffers, and HTTP clients when Valorant is not running (sleep 5 s, 0.00% CPU, ~3–5 MB RAM). Drop DXGI capture whenever leaving `Active` state.
- **Alt-Tab hold:** Losing foreground focus during an allowed `INGAME` match stops capture (0 Hz) and holds current music state unchanged.

## Review Focus

1. **DXGI `DXGI_ERROR_ACCESS_LOST` & HDR/SDR format switch:** Monitor mode switches or UAC prompts invalidate DXGI duplication; `DxgiCapture` must cleanly re-acquire and handle both FP16 HDR and BGRA8 SDR without panicking (pinned in Task 8).
2. **Tracked media app closed or manually toggled mid-round:** If Prism closes while paused or the user manually unpauses, `GsmtcController` must clear stale session IDs cleanly without error or unpausing an unrelated paused tab (pinned in Task 4).
3. **Dark smokes / nearsight vs. Tab scoreboard:** Dark neutral frames without the gold/yellow self-row highlight band must NOT trigger `MENU_OVERLAY` (pinned in Task 6).
4. **Death immediately after round start / pre-pause:** Dying within `cooldown_sec` (1.0 s) of pausing music must bypass cooldown via the `LIVE_ALIVE → LIVE_DEAD` fast path so music resumes promptly (pinned in Task 2).
5. **Partial/missing Riot lockfile or absent `queueId`:** Lockfile rewrites during Riot Client startup/shutdown must return `GateStatus::Inactive` without panicking, and unknown/missing `queueId` must be treated as disallowed (pinned in Task 3).

---

## File Map

| File | Responsibility |
| :--- | :--- |
| `Cargo.toml` | Package `val_music`, lib + `val-music` (GUI) + `val-music-cli` (console) bins |
| `src/lib.rs` | Public module exports |
| `src/config.rs` | `AppConfig`, `HudBoxes`, `%APPDATA%\ValMusicPauser\config.json` load/save |
| `src/frame.rs` | `Frame` (BGRA8), `NormRect`, `FrameSource` trait, `PngFixtureSource`, 4K→1080p crop/downsample |
| `src/state_machine.rs` | `RawDetection`, `GameState`, `MusicAction`, `StateMachine` |
| `src/lockfile.rs` | `LockfileInfo`, `PresenceInfo`, `GateStatus`, `LockfileGate` trait, `RiotLockfileGate` + foreground check |
| `src/media.rs` | `MediaSession`, `MediaController` trait, `GsmtcController`, `MockMediaController` |
| `src/video_source.rs` | `FfmpegVideoSource` (`FrameSource` over `.mp4` at 4 Hz scaled to `1920×1080`) |
| `src/detectors.rs` | Pure-Rust `HudDetector` (NCC timer digits, spike, buy phase, round end, alive/dead, scoreboard, flash) |
| `src/capture.rs` | `DxgiCapture` (`DuplicateOutput1` FP16 HDR + BGRA8 SDR, `tonemap_fp16_to_bgra8`) |
| `src/runner.rs` | `RuntimeLoop` (zero-resource idle, lazy capture lifecycle, gate + detector + SM + media) |
| `src/bin/val-music.rs` | `#![windows_subsystem = "windows"]` system tray app |
| `src/bin/val-music-cli.rs` | Console CLI: `run --dry-run`, `replay`, `calibrate` |
| `tests/ground_truth.json` | 21 death timestamps + 5 survived rounds for the 4K Insights Capture match |
| `tests/replay_integration.rs` | Offline 26-round regression test against the 4K `.mp4` (`#[ignore]` by default) |

---

### Task 1: Project Scaffolding, Config & Canonical Frame Types

**Files:**
- Create: `.gitignore`
- Create: `Cargo.toml`
- Create: `src/lib.rs`
- Create: `src/config.rs`
- Create: `src/frame.rs`

**Interfaces:**
- Produces (`src/config.rs`):
  - `pub struct AppConfig` (`poll_hz: f32`, `debounce_frames: u32`, `cooldown_sec: f32`, `pre_pause_buy_phase_sec: u32`, `only_when_focused: bool`, `allowed_queues: Vec<String>`, `preferred_media_apps: Vec<String>`, `ignored_media_apps: Vec<String>`, `hud_boxes: HudBoxes`)
  - `pub struct HudBoxes` (normalized `NormRect` fields for `top_timer`, `buy_phase_banner`, `round_end_banner`, `alive_hud`, `spectator_banner`, `scoreboard_overlay`)
  - `AppConfig::default() -> Self`, `AppConfig::is_queue_allowed(&self, queue_id: &str) -> bool`, `AppConfig::load_or_create(path: &Path) -> anyhow::Result<Self>`, `default_config_path() -> PathBuf`
- Produces (`src/frame.rs`):
  - `pub struct NormRect { pub x1: f32, pub y1: f32, pub x2: f32, pub y2: f32 }`
  - `pub struct Frame { pub width: u32, pub height: u32, pub bgra: Vec<u8>, pub timestamp_sec: f64 }`
  - `Frame::crop_norm(&self, rect: NormRect) -> Frame`, `Frame::pixel_bgra(&self, x: u32, y: u32) -> [u8; 4]`, `Frame::downsample_to_1080p(&self) -> Frame`
  - `pub trait FrameSource: Send { fn next_frame(&mut self) -> anyhow::Result<Option<Frame>>; }`
  - `pub struct PngFixtureSource`

- [ ] **Step 1: Initialize git repo, `.gitignore`, and `Cargo.toml`**

Initialize git (`git init`), add `.gitignore` ignoring `/target`, `debug_crops/`, `*.mp4`. Create `Cargo.toml` for package `val_music` with `lib` (`src/lib.rs`) and dependencies: `anyhow`, `base64`, `clap` (`derive`), `image`, `reqwest` (`json`, `rustls-tls`, no default features), `serde` (`derive`), `serde_json`, `tokio` (`rt`, `time`, `macros`), `tray-icon`, `windows` (features: `Media_Control`, `Foundation`, `Foundation_Collections`, `Win32_Foundation`, `Win32_UI_WindowsAndMessaging`, `Win32_System_Threading`, `Win32_Graphics_Direct3D`, `Win32_Graphics_Direct3D11`, `Win32_Graphics_Dxgi`, `Win32_Graphics_Dxgi_Common`).

- [ ] **Step 2: Write failing unit tests in `src/config.rs` and `src/frame.rs`**

```rust
// src/config.rs #[cfg(test)]
#[test]
fn default_config_allows_ranked_and_swiftplay_but_blocks_tdm_and_dm() {
    let cfg = AppConfig::default();
    assert!(cfg.is_queue_allowed("competitive"));
    assert!(cfg.is_queue_allowed("swiftplay"));
    assert!(cfg.is_queue_allowed("unrated"));
    assert!(!cfg.is_queue_allowed("hurm"));
    assert!(!cfg.is_queue_allowed("deathmatch"));
    assert!(!cfg.is_queue_allowed(""));
    assert_eq!(cfg.preferred_media_apps, vec!["prism".to_string()]);
    assert_eq!(cfg.pre_pause_buy_phase_sec, 3);
}

#[test]
fn config_roundtrips_json_on_disk() { /* temp dir load_or_create twice, assert equality */ }

// src/frame.rs #[cfg(test)]
#[test]
fn crop_norm_and_downsample_4k_to_1080p_preserves_pixel_colors() {
    // 3840x2160 solid BGRA frame -> downsample_to_1080p -> 1920x1080, crop_norm(0.5,0.5,1.0,1.0) -> 960x540
}
```

- [ ] **Step 3: Run `cargo test` to verify compilation fails before implementation**

Run: `cargo test`
Expected: FAIL (unimplemented items).

- [ ] **Step 4: Implement `src/lib.rs`, `src/config.rs`, and `src/frame.rs`**

Implement `AppConfig` (case-insensitive `is_queue_allowed`), `HudBoxes` with 16:9 normalized defaults, `Frame::crop_norm` (clamped bounds), `Frame::downsample_to_1080p` (fast 2×2 box filter for 3840×2160→1920×1080, nearest/bilinear fallback for other sizes, zero-copy clone if already 1920×1080), and `PngFixtureSource::from_paths`.

- [ ] **Step 5: Run `cargo test` to verify all Task 1 tests pass**

Run: `cargo test`
Expected: PASS (all unit tests in `config` and `frame`).

- [ ] **Step 6: Commit**

```powershell
git add .gitignore Cargo.toml src/lib.rs src/config.rs src/frame.rs
git commit -m "feat: scaffold Rust crate with config and canonical frame types"
```

---

### Task 2: Debounced State Machine (`src/state_machine.rs`)

**Files:**
- Create: `src/state_machine.rs`
- Modify: `src/lib.rs` (export `pub mod state_machine;`)

**Interfaces:**
- Consumes: `AppConfig` (`debounce_frames`, `cooldown_sec`, `pre_pause_buy_phase_sec`)
- Produces (`src/state_machine.rs`):
  - `pub enum GameState { Inactive, BuyPhase, LiveAlive, LiveDead, SpikePlantedAlive, SpikePlantedDead, RoundEnd, MenuOverlay, Unknown }`
  - `pub struct RawDetection { pub state: GameState, pub timer_sec: Option<u32> }`
  - `pub enum MusicAction { None, Pause, Resume }`
  - `pub struct StateMachine`
  - `StateMachine::new(debounce_frames: u32, cooldown_sec: f32, pre_pause_sec: u32) -> Self`
  - `StateMachine::update(&mut self, det: RawDetection, now_sec: f64) -> MusicAction`
  - `StateMachine::on_gate_inactive(&mut self, now_sec: f64) -> MusicAction`
  - `StateMachine::on_unfocused_hold(&mut self)`
  - `StateMachine::current_state(&self) -> GameState`

- [ ] **Step 1: Write failing unit tests in `src/state_machine.rs`**

Write tests covering:
1. `single_bad_frame_is_ignored_by_debounce`: 1 frame of `LiveAlive` during `BuyPhase` returns `MusicAction::None`; 2nd consecutive frame returns `MusicAction::Pause`.
2. `buy_phase_pre_pause_triggers_at_3_seconds`: `BuyPhase` with `timer_sec: Some(5)` → `None`; `Some(3)` → `Pause`.
3. `menu_overlay_and_unfocused_hold_never_toggle_music`: while `LiveAlive` (paused), `MenuOverlay` / `Unknown` / `on_unfocused_hold()` returns `None` and keeps paused state; while `BuyPhase` (playing), returns `None`.
4. `death_bypasses_cooldown_for_fast_resume` *(Review Focus #4)*: pause at `t = 10.0`, then 2 frames of `LiveDead` at `t = 10.25, 10.50` (< `1.0 s` cooldown) → returns `MusicAction::Resume`.
5. `sage_or_clove_resurrection_re_pauses_music`: `LiveDead` → 2 frames of `LiveAlive` after cooldown → returns `MusicAction::Pause`.
6. `gate_inactive_resumes_only_if_paused`: `on_gate_inactive` returns `Resume` when currently paused, `None` when already playing.

- [ ] **Step 2: Run `cargo test state_machine` to verify failure**

Run: `cargo test state_machine`
Expected: FAIL.

- [ ] **Step 3: Implement `StateMachine` in `src/state_machine.rs`**

Track `confirmed_state`, `pending_state`, `pending_count`, `music_paused_desired: bool`, and `last_toggle_sec: Option<f64>`. Treat `MenuOverlay` and `Unknown` as pure hold (do not advance `pending_state`). On `BuyPhase` with `timer_sec <= Some(pre_pause_sec)`, target desired action = `Pause`. Exempt `LiveAlive`/`SpikePlantedAlive` → `LiveDead`/`SpikePlantedDead` from `cooldown_sec`.

- [ ] **Step 4: Run `cargo test state_machine` to verify pass**

Run: `cargo test state_machine`
Expected: PASS (6 tests).

- [ ] **Step 5: Commit**

```powershell
git add src/lib.rs src/state_machine.rs
git commit -m "feat: add debounced state machine with pre-pause, hold, and fast-death resume"
```

---

### Task 3: Riot Lockfile Gate & Foreground Window Check (`src/lockfile.rs`)

**Files:**
- Create: `src/lockfile.rs`
- Modify: `src/lib.rs` (export `pub mod lockfile;`)

**Interfaces:**
- Consumes: `AppConfig::is_queue_allowed`
- Produces (`src/lockfile.rs`):
  - `pub struct LockfileInfo { pub name: String, pub pid: u32, pub port: u16, pub password: String, pub protocol: String }`
  - `pub struct PresenceInfo { pub session_loop_state: String, pub queue_id: String }`
  - `pub enum GateStatus { Inactive, UnfocusedHold { queue_id: String }, Active { queue_id: String } }`
  - `pub trait LockfileGate: Send { fn poll(&mut self, cfg: &AppConfig) -> GateStatus; }`
  - `pub fn parse_lockfile(raw: &str) -> Option<LockfileInfo>`
  - `pub fn parse_valorant_presence(presences_json: &serde_json::Value, my_puuid: &str) -> Option<PresenceInfo>`
  - `pub fn evaluate_gate(presence: Option<&PresenceInfo>, is_focused: bool, cfg: &AppConfig) -> GateStatus`
  - `pub struct RiotLockfileGate` (implements `LockfileGate`, lazily creates localhost-only `reqwest::blocking::Client` with `danger_accept_invalid_certs(true)` and drops it immediately when lockfile is absent)

- [ ] **Step 1: Write failing unit tests in `src/lockfile.rs`**

Write tests covering:
1. `parse_lockfile_valid_and_malformed` *(Review Focus #5)*: valid 5-field line parses; truncated/empty/non-numeric port returns `None`.
2. `parse_valorant_presence_decodes_base64_private_json`: matching PUUID + `product == "valorant"` extracts `sessionLoopState` and `queueId`; missing `queueId` yields empty string.
3. `evaluate_gate_handles_3_states_and_queue_filter` *(Review Focus #5)*:
   - `INGAME` + `"competitive"` + focused → `Active`
   - `INGAME` + `"competitive"` + unfocused (`only_when_focused: true`) → `UnfocusedHold`
   - `INGAME` + `"hurm"` (TDM) + focused → `Inactive`
   - `INGAME` + `""` (missing `queueId`) + focused → `Inactive`
   - `MENUS` / `PREGAME` / `None` → `Inactive`

- [ ] **Step 2: Run `cargo test lockfile` to verify failure**

Run: `cargo test lockfile`
Expected: FAIL.

- [ ] **Step 3: Implement `src/lockfile.rs`**

Implement `parse_lockfile`, `parse_valorant_presence`, `evaluate_gate`, Win32 `is_valorant_foreground()` (`GetForegroundWindow` + `GetWindowThreadProcessId` + `OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION)` + `QueryFullProcessImageNameW` checking filename ends with `VALORANT-Win64-Shipping.exe`), and `RiotLockfileGate` (drops its cached HTTP client whenever the lockfile file does not exist).

- [ ] **Step 4: Run `cargo test lockfile` to verify pass**

Run: `cargo test lockfile`
Expected: PASS.

- [ ] **Step 5: Commit**

```powershell
git add src/lib.rs src/lockfile.rs
git commit -m "feat: add Riot lockfile 3-state gate with queueId filtering and foreground check"
```

---

### Task 4: Media Controller — Preferred App + GSMTC Session Tracking (`src/media.rs`)

**Files:**
- Create: `src/media.rs`
- Modify: `src/lib.rs` (export `pub mod media;`)

**Interfaces:**
- Consumes: `AppConfig` (`preferred_media_apps`, `ignored_media_apps`)
- Produces (`src/media.rs`):
  - `pub struct MediaSessionSnapshot { pub app_id: String, pub is_playing: bool }`
  - `pub trait MediaController: Send { fn pause(&mut self) -> anyhow::Result<bool>; fn resume_if_we_paused(&mut self) -> anyhow::Result<bool>; fn has_paused_sessions(&self) -> bool; }`
  - `pub fn select_sessions_to_pause(sessions: &[MediaSessionSnapshot], preferred: &[String], ignored: &[String]) -> Vec<String>`
  - `pub struct GsmtcController` (implements `MediaController`)
  - `pub struct MockMediaController` (implements `MediaController`, records `(bool /* paused */)` events)

- [ ] **Step 1: Write failing unit tests in `src/media.rs`**

Write tests covering:
1. `prefers_prism_over_other_playing_sessions`: Prism `Playing` + Chrome `Playing` → selects only Prism.
2. `falls_back_to_other_playing_sessions_when_prism_closed_or_paused`: Prism `Paused` + Spotify `Playing` + ignored app `Playing` → selects only Spotify.
3. `returns_empty_when_user_manually_paused_all_sessions`: all `is_playing == false` → selects `[]`.
4. `resume_only_targets_tracked_ids_and_clears_if_app_closed` *(Review Focus #2)*: stateful helper test where Prism was paused and later disappears from active sessions → `resume_if_we_paused` does not error, does not unpause a paused Chrome tab, and clears `paused_session_ids`.

- [ ] **Step 2: Run `cargo test media` to verify failure**

Run: `cargo test media`
Expected: FAIL.

- [ ] **Step 3: Implement `src/media.rs`**

Implement pure `select_sessions_to_pause`, `MockMediaController`, and `GsmtcController` backed by `windows::Media::Control::GlobalSystemMediaTransportControlsSessionManager::RequestAsync()?.get()?`. Track `paused_session_ids: Vec<String>` inside `GsmtcController`; on `resume_if_we_paused()`, iterate live sessions, call `TryPlayAsync()` only on sessions whose `SourceAppUserModelId()` is in `paused_session_ids`, then clear `paused_session_ids`.

- [ ] **Step 4: Run `cargo test media` to verify pass**

Run: `cargo test media`
Expected: PASS.

- [ ] **Step 5: Commit**

```powershell
git add src/lib.rs src/media.rs
git commit -m "feat: add GSMTC media controller with Prism preference and exact session tracking"
```

---

### Task 5: Offline Video Harness (`src/video_source.rs`) & Calibration CLI (`calibrate`)

**Files:**
- Create: `src/video_source.rs`
- Create: `src/bin/val-music-cli.rs`
- Modify: `Cargo.toml` (register `[[bin]] name = "val-music-cli"`)
- Modify: `src/lib.rs` (export `pub mod video_source;`)
- Create: `assets/templates/*.png` (generated from the user's 4K Insights Capture video)
- Create: `tests/fixtures/*.png` (representative 1080p frames for every HUD state)

**Interfaces:**
- Consumes: `Frame`, `FrameSource`, `HudBoxes`
- Produces (`src/video_source.rs`):
  - `pub struct FfmpegVideoSource` (implements `FrameSource`)
  - `FfmpegVideoSource::open(video_path: &Path, fps: f32, start_sec: Option<f64>, duration_sec: Option<f64>) -> anyhow::Result<Self>`

- [ ] **Step 1: Write failing unit test in `src/video_source.rs`**

Test `FfmpegVideoSource::open` on a 1.0-second slice (`start_sec: Some(210.0), duration_sec: Some(1.0)`) of `C:\Users\b1a7e\Videos\Insights Capture\VALORANT - 2026-12-20T22-15-51.mp4` at `fps = 4.0` (skip gracefully if file missing on CI) asserting 4 frames of `1920×1080` with `bgra.len() == 1920 * 1080 * 4` and monotonically increasing `timestamp_sec`.

- [ ] **Step 2: Run `cargo test video_source` to verify failure**

Run: `cargo test video_source`
Expected: FAIL.

- [ ] **Step 3: Implement `src/video_source.rs` and initial `src/bin/val-music-cli.rs` (`calibrate` subcommand)**

`FfmpegVideoSource` spawns `ffmpeg -hide_banner -loglevel error [-ss <start>] [-t <dur>] -i <path> -vf fps=<fps>,scale=1920:1080 -f rawvideo -pix_fmt bgra -` and reads exact `1920 * 1080 * 4` byte chunks from stdout.
`val-music-cli calibrate <mp4> --out-dir <dir>` extracts frames at key timestamps (around buy phase, `0:03`, live alive, right after deaths like `3:38`, `4:37`, `10:03`, spike planted, round end, Tab scoreboard, buy menu), draws `HudBoxes` overlays onto debug PNGs, and saves clean fixtures + `0`–`9` timer digit templates.

- [ ] **Step 4: Run `cargo test video_source` and run `calibrate` on the user's 4K recording**

Run: `cargo test video_source`
Run: `cargo run --bin val-music-cli -- calibrate "C:\Users\b1a7e\Videos\Insights Capture\VALORANT - 2026-12-20T22-15-51.mp4" --out-dir debug_crops`
Inspect the generated `debug_crops/` overlays to verify exact 16:9 normalized `HudBoxes` coordinates (especially `alive_hud` vs. `spectator_banner`, `top_timer`, `buy_phase_banner`, `round_end_banner`, and `scoreboard_overlay`), update defaults in `src/config.rs`, and save clean `0`–`9` templates in `assets/templates/` + labeled fixtures in `tests/fixtures/`.

- [ ] **Step 5: Commit**

```powershell
git add Cargo.toml src/lib.rs src/config.rs src/video_source.rs src/bin/val-music-cli.rs assets/templates tests/fixtures
git commit -m "feat: add ffmpeg 4K video source, calibrate CLI, digit templates, and HUD fixtures"
```

---

### Task 6: Pure-Rust HUD Detectors (`src/detectors.rs`)

**Files:**
- Create: `src/detectors.rs`
- Modify: `src/lib.rs` (export `pub mod detectors;`)

**Interfaces:**
- Consumes: `Frame`, `HudBoxes`, `GameState`, `RawDetection`, embedded `assets/templates/digit_0.png`..`digit_9.png`
- Produces (`src/detectors.rs`):
  - `pub struct HudDetector`
  - `HudDetector::new(boxes: HudBoxes) -> anyhow::Result<Self>`
  - `HudDetector::analyze(&self, frame: &Frame) -> RawDetection`
  - Pure sub-detectors (pub for targeted tests): `detect_timer_seconds`, `is_spike_planted`, `is_buy_phase`, `is_round_end`, `is_alive`, `is_scoreboard_open`, `is_flashed_or_obscured`

- [ ] **Step 1: Write failing unit tests in `src/detectors.rs`**

Write tests covering:
1. Each fixture in `tests/fixtures/` (`buy_phase`, `buy_phase_003`, `live_alive`, `live_dead_spectating`, `spike_planted`, `round_won`, `round_lost`, `scoreboard_open`, `buy_menu`, `flashed`) asserts exact `RawDetection.state` and `timer_sec` where applicable.
2. `dark_smoke_does_not_trigger_scoreboard` *(Review Focus #3)*: synthetic dark neutral `1920×1080` frame without gold self-row highlight → `is_scoreboard_open == false`.
3. `bright_white_flash_triggers_menu_overlay_hold`: synthetic bright-white `1920×1080` frame → `RawDetection.state == GameState::MenuOverlay`.

- [ ] **Step 2: Run `cargo test detectors` to verify failure**

Run: `cargo test detectors`
Expected: FAIL.

- [ ] **Step 3: Implement `HudDetector` in `src/detectors.rs`**

- Load `0`–`9` templates via `include_bytes!` into normalized grayscale buffers.
- `detect_timer_seconds`: threshold bright foreground in `top_timer`, segment 3 digits around colon `:`, compute normalized cross-correlation (NCC) against `0`–`9`, validate `0 <= sec <= 105`.
- `is_spike_planted`: high-saturation red pixel fraction in `top_timer` (HSV `H <= 12 || H >= 168`, `S >= 150`, `V >= 130`).
- `is_scoreboard_open`: dark neutral ratio >= 0.45 in `scoreboard_overlay` **AND** horizontal gold/yellow self-row band (`H in 15..=38`, `S >= 55`, `V >= 85`, row fraction >= 0.25) matching `valorant-recast`.
- `is_alive`: check calibrated own-HUD vs. spectator-banner visual signature from Task 5.
- `is_buy_phase` & `is_round_end`: bright centered white text band / teal-or-red banner ratios in calibrated regions.
- Priority order in `analyze`: `flashed/scoreboard/buy_menu → MenuOverlay`, `round_end → RoundEnd`, `buy_phase → BuyPhase`, `spike_planted → SpikePlantedAlive/Dead`, `timer valid → LiveAlive/Dead`, else `Unknown`.

- [ ] **Step 4: Run `cargo test detectors` to verify pass**

Run: `cargo test detectors`
Expected: PASS (100% accuracy across all fixtures + synthetic edge cases).

- [ ] **Step 5: Commit**

```powershell
git add src/lib.rs src/detectors.rs
git commit -m "feat: implement pure-Rust HUD detectors with NCC timer and alive/spectator checks"
```

---

### Task 7: 26-Round Ground-Truth Replay CLI & Integration Test

**Files:**
- Create: `tests/ground_truth.json`
- Create: `tests/replay_integration.rs`
- Modify: `src/bin/val-music-cli.rs` (add `replay` subcommand)

**Interfaces:**
- Consumes: `FfmpegVideoSource`, `HudDetector`, `StateMachine`, `MockMediaController`
- Produces: `val-music-cli replay <mp4> [--ground-truth <json>] [--dump-debug <dir>]`

- [ ] **Step 1: Create `tests/ground_truth.json` and failing `tests/replay_integration.rs`**

Populate `tests/ground_truth.json` with all 21 death timestamps (`216, 275, 397, 455, 601, 737, 816, 947, 1015, 1103, 1204, 1256, 1412, 1489, 1575, 1691, 1802, 1875, 2021, 2216, 2348` seconds) and 5 survived rounds (R1, R2, R7, R22, R24) from the Insights Capture match. Write `#[ignore]` integration test in `tests/replay_integration.rs` asserting every death triggers `LiveAlive -> LiveDead` (or `SpikePlantedAlive -> SpikePlantedDead`) within `[-0.5s, +2.0s]` of ground truth and zero spurious `Resume` actions occur during survived rounds before round end.

- [ ] **Step 2: Implement `replay` subcommand in `src/bin/val-music-cli.rs`**

Stream frames from `FfmpegVideoSource` at 4 Hz through `HudDetector` + `StateMachine` + `MockMediaController`, print timestamped transitions, optional `--dump-debug` PNGs for `Unknown`/mismatched windows, and summary accuracy report against `--ground-truth`.

- [ ] **Step 3: Run full 39.5-minute 4K replay benchmark and tune any edge cases**

Run: `cargo test --release --test replay_integration -- --ignored --nocapture`
Expected: PASS (21/21 deaths detected within tolerance, 0 false resumes during alive combat across all 26 rounds including halftime and OT). If any frame fails, inspect its debug crop, refine `src/detectors.rs` or `HudBoxes`, and re-run until green.

- [ ] **Step 4: Commit**

```powershell
git add tests/ground_truth.json tests/replay_integration.rs src/bin/val-music-cli.rs src/detectors.rs src/config.rs
git commit -m "test: add 26-round 4K Insights Capture replay harness and ground-truth regression test"
```

---

### Task 8: HDR/SDR DXGI Desktop Duplication Live Capture (`src/capture.rs`)

**Files:**
- Create: `src/capture.rs`
- Modify: `src/lib.rs` (export `pub mod capture;`)

**Interfaces:**
- Consumes: `Frame`, `FrameSource`
- Produces (`src/capture.rs`):
  - `pub fn tonemap_fp16_to_bgra8(fp16_rgba: &[u16], width: u32, height: u32) -> Vec<u8>`
  - `pub struct DxgiCapture` (implements `FrameSource` and `Drop`)
  - `DxgiCapture::new() -> anyhow::Result<Self>`

- [ ] **Step 1: Write failing unit tests in `src/capture.rs`**

Write tests covering:
1. `tonemap_fp16_to_bgra8_maps_black_sdr_white_hdr_peak_and_nan` *(Review Focus #1)*: linear FP16 `(0.0, 0.0, 0.0)` → `(0, 0, 0, 255)`; SDR white `(1.0, 1.0, 1.0)` → bright white `>= 235`; HDR specular `(4.0, 4.0, 4.0)` → clamped `<= 255`; negative/NaN values → clamped `0` without panicking.
2. `should_reacquire_on_access_lost_hresult` *(Review Focus #1)*: verify helper classifies `DXGI_ERROR_ACCESS_LOST` as recoverable re-acquire vs. `DXGI_ERROR_WAIT_TIMEOUT` as reuse-last-frame.

- [ ] **Step 2: Run `cargo test capture` to verify failure**

Run: `cargo test capture`
Expected: FAIL.

- [ ] **Step 3: Implement `src/capture.rs`**

Implement `DxgiCapture` using `D3D11CreateDevice` + `IDXGIOutput5::DuplicateOutput1` with supported formats `[DXGI_FORMAT_R16G16B16A16_FLOAT, DXGI_FORMAT_B8G8R8A8_UNORM]`. Copy acquired desktop texture to a reusable CPU staging texture, detect format per frame (`B8G8R8A8_UNORM` direct copy or `R16G16B16A16_FLOAT` → `tonemap_fp16_to_bgra8`), downsample to `1920×1080`, and automatically re-acquire on `DXGI_ERROR_ACCESS_LOST`. All D3D11/DXGI COM handles release cleanly on `Drop`.

- [ ] **Step 4: Run `cargo test capture` to verify pass**

Run: `cargo test capture`
Expected: PASS.

- [ ] **Step 5: Commit**

```powershell
git add src/lib.rs src/capture.rs
git commit -m "feat: add HDR/SDR-aware DXGI Desktop Duplication capture with FP16 tonemapping"
```

---

### Task 9: Runtime Loop, Zero-Resource Idle Mode & Silent Tray Binary

**Files:**
- Create: `src/runner.rs`
- Create: `src/bin/val-music.rs`
- Modify: `src/bin/val-music-cli.rs` (add `run --dry-run` subcommand)
- Modify: `src/lib.rs` (export `pub mod runner;`)
- Modify: `Cargo.toml` (register `[[bin]] name = "val-music"`)

**Interfaces:**
- Consumes: `AppConfig`, `LockfileGate`, `FrameSource`, `HudDetector`, `StateMachine`, `MediaController`, `DxgiCapture`, `GsmtcController`
- Produces (`src/runner.rs`):
  - `pub struct RuntimeStatus { pub enabled: bool, pub gate: GateStatus, pub state: GameState, pub we_paused: bool }`
  - `pub struct RuntimeLoop<G, M, F>` where `F: FnMut() -> anyhow::Result<Box<dyn FrameSource>>` (lazy capture factory!)
  - `RuntimeLoop::step(&mut self, now_sec: f64) -> anyhow::Result<Duration>` (returns next sleep duration: `5s` when idle, `250ms` when active, `1s` when unfocused)

- [ ] **Step 1: Write failing unit tests in `src/runner.rs`**

Write tests covering:
1. `zero_capture_allocated_while_inactive_and_dropped_on_match_end`: mock factory counts allocations & drops; while `GateStatus::Inactive`, allocations == 0 and sleep == 5 s; on `Active`, allocates 1 capture and sleeps 250 ms; on transition back to `Inactive`, drops capture immediately and resumes music if paused.
2. `unfocused_hold_drops_or_skips_capture_without_toggling_music`: while `Active` (paused), `UnfocusedHold` skips frame reads and does not call `resume_if_we_paused`.

- [ ] **Step 2: Run `cargo test runner` to verify failure**

Run: `cargo test runner`
Expected: FAIL.

- [ ] **Step 3: Implement `src/runner.rs`, `src/bin/val-music.rs`, and `val-music-cli run --dry-run`**

- `RuntimeLoop` holds `capture: Option<Box<dyn FrameSource>>`; only calls factory when `GateStatus::Active`, sets `self.capture = None` immediately when leaving `Active`.
- `src/bin/val-music.rs`: `#![windows_subsystem = "windows"]`, Win32 message loop + `tray-icon` (menu items: `Enabled` checkbox, live status text, `Reload Config`, `Exit`), background thread running `RuntimeLoop` with `RiotLockfileGate`, lazy `DxgiCapture`, and `GsmtcController`.
- `src/bin/val-music-cli.rs`: `run [--dry-run]` subcommand printing state transitions to stdout.

- [ ] **Step 4: Build both release binaries and run full test suite**

Run: `cargo test`
Run: `cargo build --release --bins`
Expected: PASS on all unit tests, and both `target/release/val-music.exe` and `target/release/val-music-cli.exe` build cleanly with zero warnings.

- [ ] **Step 5: Commit**

```powershell
git add Cargo.toml src/lib.rs src/runner.rs src/bin/val-music.rs src/bin/val-music-cli.rs
git commit -m "feat: add zero-resource runtime loop, silent tray binary, and CLI dry-run"
```
