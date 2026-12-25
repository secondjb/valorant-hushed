# Valorant Auto-Music-Pauser (`val_music`)

Lightweight, read-only Windows utility that automatically pauses your music when a live Valorant round starts (or at `0:03` left in Buy Phase) and resumes it when you die, the round ends, or you leave the match.

- **Zero-resource idle:** Drops DXGI capture devices, frame buffers, and HTTP clients whenever Valorant isn't running, isn't in an allowed queue, or is alt-tabbed.
- **Anti-cheat safe:** Read-only DXGI Desktop Duplication (HDR FP16 + SDR BGRA8) + read-only localhost Riot lockfile (`127.0.0.1`) + Windows GSMTC play/pause. No memory reading, hooks, or DLL injection.
- **Respects manual pauses:** Only resumes the exact media session(s) it paused.

## Binaries

| Binary | Subsystem | Purpose |
| :--- | :--- | :--- |
| `target\release\val-music.exe` | GUI (silent) | Background Windows system tray app (`Enabled`, live status, `Open Config Folder`, `Reload Config`, `Exit`). |
| `target\release\val-music-cli.exe` | Console | CLI for live dry-run logging, offline `.mp4` replay verification, and HUD calibration. |

## Build

```powershell
cargo test
cargo build --release --bins
```

## Configuration

Auto-created on first run at `%APPDATA%\ValMusicPauser\config.json`:

| Field | Default | Description |
| :--- | :--- | :--- |
| `poll_hz` | `4.0` | Screen-capture detection rate while active in an allowed match. |
| `debounce_frames` | `2` | Consecutive matching frames required before switching state. |
| `cooldown_sec` | `1.0` | Minimum time between reverse toggles (bypassed on death for fast resume). |
| `pre_pause_buy_phase_sec` | `3` | Pause music when Buy Phase timer reaches `0:03`. |
| `only_when_focused` | `true` | Stop capture and hold music state unchanged while alt-tabbed. |
| `allowed_queues` | `["competitive", "swiftplay", "unrated", "premier", "spikerush"]` | Queue allowlist from Riot lockfile (`hurm`/TDM and `deathmatch` excluded by default). |
| `preferred_media_apps` | `["prism"]` | Case-insensitive substrings matched against GSMTC `SourceAppUserModelId`; falls back to any playing session if none match. |
| `ignored_media_apps` | `[]` | Substrings to never auto-pause during fallback. |
| `hud_boxes` | 16:9 calibrated defaults | Normalized `[0..1]` HUD crop regions for `1920x1080` canonical scale. |

## CLI Usage

```powershell
# Live dry-run (logs gate/state changes without controlling media)
.\target\release\val-music-cli.exe run --dry-run

# Live run with a custom config file
.\target\release\val-music-cli.exe run --config .\config.json

# Offline replay against a recorded match video
.\target\release\val-music-cli.exe replay "C:\path\to\match.mp4" --ground-truth tests\ground_truth.json

# Extract calibration PNGs with HUD box overlays
.\target\release\val-music-cli.exe calibrate "C:\path\to\match.mp4" --out-dir debug_crops
```

## Start with Windows

1. Press `Win + R`, enter `shell:startup`, and press Enter.
2. Create a shortcut to `target\release\val-music.exe` inside the Startup folder.
3. Launch it once — it runs silently in the system tray with no console window.
