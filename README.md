# Hushed

Automatically pauses your music when a Valorant round is about to go live, and resumes it when you die, the round ends, or you're back in Buy Phase.

Lightweight, silent in your system tray — no game memory reading, hooks, or DLL injection.

## What It Does

- **Pauses & resumes automatically** — pauses at `0:03` left in Buy Phase (right before the barrier drops), resumes when you die or the round ends, and pauses again if you get revived (Clove, Sage, Phoenix).
- **Works with your music player** — supports **Spotify**, **YouTube Music**, **browser tabs**, [**Prism Music Player**](https://github.com/secondjb/Prism-Music-Player), and any other Windows media app. Prefers Prism if it's running, otherwise picks whatever is currently playing.
- **Respects manual pauses** — if you paused your music yourself, it won't force it back on.
- **Doesn't freak out mid-round** — opening the scoreboard (`Tab`), map (`M`/`CapsLock`), buy menu, getting flashed, or Alt-Tabbing won't accidentally resume your music.
- **Right modes only** — active in **Competitive, Unrated, Swiftplay, Premier, and Spike Rush**. Automatically skips **Deathmatch** and **Team Deathmatch**.
- **HDR & SDR ready** — works out of the box on both HDR and SDR monitors.
- **Basically invisible when idle** — shuts down screen capture whenever Valorant is closed or you're in a menu.

## Quick Start

**Requirements:** Windows 10 or 11, Valorant set to **Windowed Fullscreen** (`16:9`).

1. Download **`val-music.exe`** from the [latest release](https://github.com/secondjb/valorant-hushed/releases).
2. Double-click it to run. It sits quietly in your system tray (bottom-right taskbar).
   - *Windows SmartScreen may show an "untrusted app" warning because we don't pay for a Windows code-signing certificate — click **More info** → **Run anyway**.*
3. Right-click the tray icon to configure everything:
   - **Enabled** — turn Hushed on or off
   - **Pause Timing** — `5s`, `3s`, `1s`, or `0s` (barrier drop) before the round starts
   - **Game Modes** — pick which queues to run in (Competitive, Unrated, Swiftplay, Premier, Spike Rush, TDM, Deathmatch)
   - **Pause Style** — Pause & Resume, Lower Volume (10% / 20%), or Mute (0%)
   - **Resume Delay on Death** — Instant, `0.5s`, `1.0s`, or `2.0s`
   - **Music Player** — Auto (any playing app) or pick a detected player
   - **Keep music paused while spectating** — stay paused after dying until round end
   - **Don't change music when Alt-Tabbed** — leave music as-is while you're tabbed out
   - **Toggle Hotkey** — optional global shortcut (`Ctrl+Shift+M`, `Ctrl+Alt+M`, `F9`, `F10`)
   - **Start with Windows** — launch automatically on login
   - **Benchmark Logging** / **Open Config Folder** / **Reload Config** / **Exit**

## Benchmarks

Measured during a live Valorant match using Hushed's built-in **Benchmark Logging** (`4 Hz` active capture, `0 Hz` when idle or unfocused):

### System Resource Usage

| State | CPU (Total) | CPU (1-Core) | RAM (Working Set) | RAM (Private) | GPU VRAM |
| :--- | :---: | :---: | :---: | :---: | :---: |
| **Idle / Unfocused** | `0.07%` (peak `0.31%`) | `1.05%` (peak `4.92%`) | `7.0 MB` (peak `16.0 MB`) | `16.4 MB` (peak `34.8 MB`) | `0.0 MB` (peak `0.0 MB`) |
| **Active (In-Match)** | `0.59%` (peak `0.72%`) | `9.45%` (peak `11.49%`) | `56.7 MB` (peak `62.1 MB`) | `75.5 MB` (peak `77.1 MB`) | `71.1 MB` (peak `71.1 MB`) |

### Frame Processing Latency (Active In-Match)

| Stage | Avg | Peak |
| :--- | :---: | :---: |
| **Screen Capture (DXGI)** | `27.5 ms` | `85.5 ms` |
| **HUD Detection** | `1.8 ms` | `3.5 ms` |

*Test system: `AMD Ryzen 7 7800X3D`, `NVIDIA GeForce RTX 4070`, `3840×2160 (4K) HDR`, live Swiftplay match (`1,141` active frames across `73` five-second intervals + `43` idle/unfocused intervals).*

> **Disclaimer:** Actual resource usage will vary depending on your CPU, GPU, display resolution, HDR vs. SDR mode, and graphics drivers. These measurements represent the **heaviest-case** configuration (4K HDR FP16 capture + tonemapping)—1080p/1440p or SDR setups typically use less RAM, VRAM, and capture time. Active GPU VRAM (`~71 MB`) is the Windows DXGI desktop duplication surface for 4K HDR and drops to `0 MB` whenever you Alt-Tab, return to menus, or close Valorant. You can measure your own system anytime by enabling **Benchmark Logging** in the tray menu.

## Settings (Optional)

On first run, a config file is created at `%APPDATA%\ValMusicPauser\config.json` (open it via the tray menu). Most users won't need to touch it, but you can tweak:

- `pre_pause_buy_phase_sec` — seconds left in Buy Phase when music pauses (default: `3`).
- `allowed_queues` — game modes where auto-pause is active.
- `preferred_media_apps` — apps to prioritize (default: `["prism"]`).
- `ignored_media_apps` — apps to never pause during fallback.
- `only_when_focused` — don't change music when Alt-Tabbed (default: `true`).

---

## Technical Details

No game memory reading, no hooks, no DLL injection. It only uses read-only Windows Desktop Duplication screen capture (`4 Hz`), the local Riot Client lockfile to check the current queue, and the Windows GSMTC API to pause/resume media.

```text
Riot Lockfile Gate -> 4 Hz DXGI Capture -> Pure-Rust HUD Detection -> Debounced State Machine -> Windows GSMTC
```

### Build from Source

```powershell
cargo build --release --bins
```

- `target\release\val-music.exe` — silent system tray app
- `target\release\val-music-cli.exe` — CLI for dry-runs, snapshots, video replay, and calibration

```powershell
# Live dry-run without controlling media
.\target\release\val-music-cli.exe run --dry-run

# Capture a live frame with diagnostics
.\target\release\val-music-cli.exe snapshot debug_crops\live_snapshot.png

# Replay a match recording against ground truth
.\target\release\val-music-cli.exe replay "C:\path\to\match.mp4" --ground-truth tests\ground_truth.json
```

## License

[MIT](LICENSE)
