# Valorant Auto-Music-Pauser (`val_music`)

Lightweight Windows Rust app that automatically pauses music during live Valorant rounds and resumes it in buy phase, while dead/spectating, post-round, and in menus.

## Features

- **Auto play/pause by round state** — pauses at `0:03` left in Buy Phase (before the barrier drops), resumes on death or round end, and re-pauses on Clove/Sage/Phoenix resurrection.
- **Smart holds** — ignores Tab scoreboard, Tactical Map (`M`/`CapsLock`), Buy Menu, and flashes; Alt-Tabbing holds the current state (and auto-pauses if Buy Phase ends while alt-tabbed).
- **Preferred player support** — defaults to **Prism Music Player**, automatically falls back to any active Windows GSMTC player (Spotify, YouTube Music, browser tabs), and respects manual pauses.
- **Mode filtering** — uses the local Riot lockfile to run in Ranked, Swiftplay, Unrated, Premier, and Spike Rush while skipping TDM (`hurm`) and Deathmatch.
- **HDR & SDR capture** — dynamic Windows **HDR (FP16)** and **SDR (BGRA8)** Desktop Duplication with automatic SDR white-level scaling.
- **~0% CPU idle** — drops DXGI capture devices, frame buffers, and HTTP clients whenever Valorant is closed or outside an allowed match.
- **Anti-cheat safe** — zero game memory reading, hooks, or DLL injection (pure read-only screen capture + local Riot lockfile).

## How It Works

```text
Riot Lockfile Gate → 4 Hz DXGI Capture → Pure-Rust HUD Detection → Debounced State Machine → Windows GSMTC
```

1. **Riot Lockfile Gate** — checks `%LOCALAPPDATA%\Riot Games\Riot Client\Config\lockfile` and `127.0.0.1` to confirm Valorant is in an allowed queue.
2. **4 Hz DXGI Capture** — captures the Valorant monitor only while active and focused, converting HDR FP16 or SDR BGRA8 to canonical `1920x1080`.
3. **Pure-Rust HUD Detection** — inspects calibrated HUD crops for timer digits, banners, alive/spectator state, and overlays.
4. **Debounced State Machine → Windows GSMTC** — filters transient glitches and only resumes the media session(s) it paused.

## Requirements

- Windows 10 or 11
- Valorant set to **Windowed Fullscreen (Borderless)** (`16:9`)

## Install & Run

### Option A: Prebuilt Binary
Download or copy `val-music.exe` anywhere convenient and double-click it to run silently in the system tray.

### Option B: Build from Source
```powershell
cargo build --release --bins
```
Outputs:
- `target\release\val-music.exe` — silent background system tray app
- `target\release\val-music-cli.exe` — console tool for live dry-runs, snapshots, replay, and calibration

### Auto-Start on Login
1. Press `Win + R`, type `shell:startup`, and press Enter.
2. Create a shortcut to `val-music.exe` inside that folder.

### Tray Menu Controls
Right-click the tray icon for: **Status**, **Enabled** toggle, **Open Config Folder**, **Reload Config**, and **Exit**.

## Configuration

Auto-created on first run at `%APPDATA%\ValMusicPauser\config.json`:

| Field | Default | Description |
| :--- | :--- | :--- |
| `poll_hz` | `4.0` | Screen-capture detection rate while active in an allowed match. |
| `debounce_frames` | `2` | Consecutive matching frames required before switching state. |
| `cooldown_sec` | `1.0` | Minimum time between reverse toggles (bypassed on death for fast resume). |
| `pre_pause_buy_phase_sec` | `3` | Pause music when Buy Phase timer reaches `0:03`. |
| `only_when_focused` | `true` | Stop capture and hold music state unchanged while alt-tabbed. |
| `allowed_queues` | `["competitive", "swiftplay", "unrated", "premier", "spikerush"]` | Allowed Riot lockfile queue IDs (`hurm`/TDM and `deathmatch` skipped by default). |
| `preferred_media_apps` | `["prism"]` | Case-insensitive GSMTC `SourceAppUserModelId` substrings; falls back to any playing app if none match. |
| `ignored_media_apps` | `[]` | Substrings to never auto-pause during fallback. |
| `hud_boxes` | 16:9 defaults | Normalized `[0..1]` HUD crop regions for `1920x1080` canonical scale. |

## CLI & Troubleshooting

```powershell
# Live dry-run (logs gate/state changes and intended actions without controlling media)
.\target\release\val-music-cli.exe run --dry-run

# Capture a single live frame and print DXGI / HDR / detector diagnostics
.\target\release\val-music-cli.exe snapshot debug_crops\live_snapshot.png

# Replay a recorded match video through the detector and state machine
.\target\release\val-music-cli.exe replay "C:\path\to\match.mp4" --ground-truth tests\ground_truth.json

# Extract calibration PNGs with HUD box overlays
.\target\release\val-music-cli.exe calibrate "C:\path\to\match.mp4" --out-dir debug_crops
```
