use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
use std::thread;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use anyhow::{bail, Context};
use clap::{Parser, Subcommand};
use serde::Deserialize;

use val_music::capture::{format_dxgi_format, DxgiCapture};
use val_music::config::{default_config_path, AppConfig, HudBoxes};
use val_music::detectors::HudDetector;
use val_music::frame::{Frame, FrameSource, NormRect};
use val_music::lockfile::{GateStatus, RiotLockfileGate};
use val_music::media::{GsmtcController, MediaController, MockMediaController};
use val_music::runner::RuntimeLoop;
use val_music::state_machine::{GameState, MusicAction, StateMachine};
use val_music::video_source::FfmpegVideoSource;

#[derive(Parser)]
#[command(name = "val-music-cli", about = "Valorant Auto-Music-Pauser CLI")]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Extract 1080p calibration PNGs (raw + HudBoxes overlay) from a video recording.
    Calibrate {
        /// Path to the video file.
        video: PathBuf,
        /// Directory where extracted PNGs are saved.
        #[arg(long)]
        out_dir: PathBuf,
        /// Comma-separated timestamps in seconds (e.g. "210,222,275").
        #[arg(long)]
        timestamps: Option<String>,
        /// Also save cropped top_timer regions for digit template extraction.
        #[arg(long)]
        extract_digits: bool,
    },
    /// Replay a video recording through HudDetector + StateMachine + MockMediaController.
    Replay {
        /// Path to the video file.
        video: PathBuf,
        /// Optional path to ground-truth JSON file.
        #[arg(long)]
        ground_truth: Option<PathBuf>,
        /// Optional directory to dump debug PNGs for Unknown / mismatched windows.
        #[arg(long)]
        dump_debug: Option<PathBuf>,
        /// Sampling frame rate in Hz.
        #[arg(long, default_value_t = 4.0)]
        fps: f32,
        /// Optional start timestamp in seconds.
        #[arg(long)]
        start_sec: Option<f64>,
        /// Optional duration in seconds.
        #[arg(long)]
        duration_sec: Option<f64>,
    },
    /// Run live against Valorant (use --dry-run to log transitions without controlling media).
    Run {
        /// Log gate/state changes and intended media actions without pausing/resuming media.
        #[arg(long)]
        dry_run: bool,
        /// Enable CPU/RAM/VRAM/latency benchmarking (writes CSV + prints 5s lines to stdout).
        #[arg(long)]
        benchmark: bool,
        /// Optional path to config JSON (defaults to %APPDATA%\ValMusicPauser\config.json).
        #[arg(long)]
        config: Option<PathBuf>,
    },
    /// Capture a single live frame via DxgiCapture and print diagnostics + detector results.
    Snapshot {
        /// Output PNG path (e.g. debug_crops/live_snapshot.png).
        out: PathBuf,
        /// Optional path to config JSON (defaults to %APPDATA%\ValMusicPauser\config.json).
        #[arg(long)]
        config: Option<PathBuf>,
    },
}

#[derive(Debug, Deserialize)]
struct GroundTruth {
    deaths: Vec<TimestampEntry>,
    #[serde(default)]
    survived_rounds: Vec<u32>,
    #[serde(default)]
    alive_kills: Vec<TimestampEntry>,
}

#[derive(Debug, Deserialize)]
struct TimestampEntry {
    round: u32,
    timestamp_sec: f64,
}

#[derive(Debug, Clone, Copy)]
struct TransitionEvent {
    timestamp_sec: f64,
    prev_state: GameState,
    new_state: GameState,
    action: MusicAction,
}

#[derive(Debug, Clone, Copy)]
struct FrameSnapshot {
    timestamp_sec: f64,
    paused_desired: bool,
    confirmed_state: GameState,
    raw_state: GameState,
}

const DEFAULT_TIMESTAMPS: &[f64] = &[15.0, 210.0, 222.0, 270.0, 282.0, 390.0, 462.0, 608.0];

fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();
    match cli.command {
        Commands::Calibrate {
            video,
            out_dir,
            timestamps,
            extract_digits,
        } => cmd_calibrate(video, out_dir, timestamps, extract_digits),
        Commands::Replay {
            video,
            ground_truth,
            dump_debug,
            fps,
            start_sec,
            duration_sec,
        } => cmd_replay(video, ground_truth, dump_debug, fps, start_sec, duration_sec),
        Commands::Run {
            dry_run,
            benchmark,
            config,
        } => cmd_run(dry_run, benchmark, config),
        Commands::Snapshot { out, config } => cmd_snapshot(out, config),
    }
}

fn cmd_snapshot(out: PathBuf, config_path: Option<PathBuf>) -> anyhow::Result<()> {
    let path = config_path.unwrap_or_else(default_config_path);
    let cfg = AppConfig::load_or_create(&path)?;
    let detector = HudDetector::new(cfg.hud_boxes.clone())?;

    let mut capture = DxgiCapture::new()?;
    let snap = capture.capture_snapshot()?;

    if let Some(parent) = out.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent)
            .with_context(|| format!("failed to create output dir {}", parent.display()))?;
    }
    snap.frame.save_png(&out)?;

    println!("=== Live DXGI Snapshot ===");
    println!("Saved: {}", out.display());
    println!("Adapter: {}", snap.adapter_name);
    println!("Selected output index: {}", snap.selected_output_index);
    println!("Outputs ({}):", snap.outputs.len());
    for o in &snap.outputs {
        println!(
            "  [{}] {} attached={} rect=({},{})-({},{}) fg_monitor={} sdr_white_level={:?} sdr_white_scale={:?}",
            o.index,
            o.device_name,
            o.attached_to_desktop,
            o.rect.0,
            o.rect.1,
            o.rect.2,
            o.rect.3,
            o.is_foreground_monitor,
            o.sdr_white_level,
            o.sdr_white_scale
        );
    }
    println!(
        "Raw frame: {}x{} format={} sdr_white_scale_used={:?}",
        snap.raw_width,
        snap.raw_height,
        format_dxgi_format(snap.format),
        snap.sdr_white_scale_used
    );
    if let Some(st) = &snap.fp16_stats {
        println!(
            "FP16 linear stats (n={}): min={:.4} p10={:.4} p50={:.4} p90={:.4} p99={:.4} max={:.4} gt1={:.2}% neg={:.2}% nan={}",
            st.sample_count,
            st.min,
            st.p10,
            st.p50,
            st.p90,
            st.p99,
            st.max,
            st.gt1_frac * 100.0,
            st.neg_frac * 100.0,
            st.nan_count
        );
    }

    let f = &snap.frame;
    println!("=== HudDetector Sub-Results (1080p) ===");
    println!("  is_flashed_or_obscured = {}", detector.is_flashed_or_obscured(f));
    println!("  is_scoreboard_open     = {}", detector.is_scoreboard_open(f));
    println!("  is_buy_menu_open       = {}", detector.is_buy_menu_open(f));
    println!("  is_round_end           = {}", detector.is_round_end(f));
    println!("  is_buy_phase           = {}", detector.is_buy_phase(f));
    println!("  is_spike_planted       = {}", detector.is_spike_planted(f));
    println!("  detect_timer_seconds   = {:?}", detector.detect_timer_seconds(f));
    println!("  is_alive               = {}", detector.is_alive(f));
    println!("  analyze()              = {:?}", detector.analyze(f));

    Ok(())
}

fn cmd_run(dry_run: bool, benchmark: bool, config_path: Option<PathBuf>) -> anyhow::Result<()> {
    let path = config_path.unwrap_or_else(default_config_path);
    let mut cfg = AppConfig::load_or_create(&path)?;
    if benchmark {
        cfg.benchmark_logging = true;
    }
    let detector = HudDetector::new(cfg.hud_boxes.clone())?;
    let gate = RiotLockfileGate::default();
    let media = GsmtcController::new(
        cfg.preferred_media_apps.clone(),
        cfg.ignored_media_apps.clone(),
    );
    let capture_factory = || -> anyhow::Result<Box<dyn FrameSource>> {
        Ok(Box::new(DxgiCapture::new()?))
    };

    println!(
        "[{}] Starting val-music-cli (dry_run={dry_run}, config={}, poll_hz={}, queues={:?}, preferred={:?})",
        format_utc_hms(),
        path.display(),
        cfg.poll_hz,
        cfg.allowed_queues,
        cfg.preferred_media_apps
    );

    let mut runtime = RuntimeLoop::new(cfg, gate, detector, media, capture_factory, dry_run);
    let start = Instant::now();
    let mut prev_gate = GateStatus::Inactive;
    let mut prev_state = GameState::Inactive;
    println!(
        "[{}] Gate={} State={:?} Action=None{}",
        format_utc_hms(),
        format_gate(&prev_gate),
        prev_state,
        if dry_run { " (dry-run)" } else { "" }
    );

    loop {
        let sleep_dur = runtime.step(start.elapsed().as_secs_f64())?;
        let status = runtime.status();
        let action = runtime.last_action();

        if status.gate != prev_gate || status.state != prev_state || action != MusicAction::None {
            println!(
                "[{}] Gate={} State={:?} Action={:?}{}",
                format_utc_hms(),
                format_gate(&status.gate),
                status.state,
                action,
                if dry_run { " (dry-run)" } else { "" }
            );
            prev_gate = status.gate;
            prev_state = status.state;
        }
        if benchmark {
            if let Some(row) = runtime.take_benchmark_row() {
                println!("[BENCH] {row}");
            }
        }

        thread::sleep(sleep_dur);
    }
}

fn format_gate(gate: &GateStatus) -> String {
    match gate {
        GateStatus::Inactive => "Inactive".to_string(),
        GateStatus::UnfocusedHold { queue_id } => format!("UnfocusedHold({queue_id})"),
        GateStatus::Active { queue_id } => format!("Active({queue_id})"),
    }
}

fn format_utc_hms() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let h = (secs / 3600) % 24;
    let m = (secs / 60) % 60;
    let s = secs % 60;
    format!("{h:02}:{m:02}:{s:02}")
}

fn cmd_replay(
    video: PathBuf,
    ground_truth_path: Option<PathBuf>,
    dump_debug: Option<PathBuf>,
    fps: f32,
    start_sec: Option<f64>,
    duration_sec: Option<f64>,
) -> anyhow::Result<()> {
    let cfg = AppConfig::default();
    let detector = HudDetector::new(cfg.hud_boxes.clone())?;
    let mut sm = StateMachine::new(
        cfg.debounce_frames,
        cfg.cooldown_sec,
        cfg.pre_pause_buy_phase_sec,
    );
    let mut media = MockMediaController::new();

    let ground_truth: Option<GroundTruth> = match ground_truth_path {
        Some(path) => {
            let text = fs::read_to_string(&path)
                .with_context(|| format!("failed to read ground truth {}", path.display()))?;
            let gt: GroundTruth = serde_json::from_str(&text)
                .with_context(|| format!("failed to parse ground truth {}", path.display()))?;
            Some(gt)
        }
        None => None,
    };

    if let Some(dir) = &dump_debug {
        fs::create_dir_all(dir)
            .with_context(|| format!("failed to create dump_debug dir {}", dir.display()))?;
    }

    let mut source = FfmpegVideoSource::open(&video, fps, start_sec, duration_sec)?;

    let mut total_frames: u64 = 0;
    let mut total_detect_secs: f64 = 0.0;
    let mut max_detect_ms: f64 = 0.0;
    let mut pause_count: u32 = 0;
    let mut resume_count: u32 = 0;
    let mut raw_counts: BTreeMap<String, u64> = BTreeMap::new();
    let mut transitions: Vec<TransitionEvent> = Vec::new();
    let mut snapshots: Vec<FrameSnapshot> = Vec::new();
    let mut prev_raw_unknown = false;
    let mut dumped_unknown: u32 = 0;
    let mut dumped_mismatch: u32 = 0;
    const MAX_DUMP_UNKNOWN: u32 = 40;
    const MAX_DUMP_MISMATCH: u32 = 80;

    let mut prev_confirmed = sm.current_state();

    while let Some(frame) = source.next_frame()? {
        let t0 = Instant::now();
        let det = detector.analyze(&frame);
        let dt = t0.elapsed().as_secs_f64();
        total_detect_secs += dt;
        let dt_ms = dt * 1000.0;
        if dt_ms > max_detect_ms {
            max_detect_ms = dt_ms;
        }

        let action = sm.update(det, frame.timestamp_sec);
        match action {
            MusicAction::Pause => {
                pause_count += 1;
                let _ = media.pause();
            }
            MusicAction::Resume => {
                resume_count += 1;
                let _ = media.resume_if_we_paused();
            }
            MusicAction::None => {}
        }

        let new_confirmed = sm.current_state();
        if new_confirmed != prev_confirmed || action != MusicAction::None {
            let ev = TransitionEvent {
                timestamp_sec: frame.timestamp_sec,
                prev_state: prev_confirmed,
                new_state: new_confirmed,
                action,
            };
            println!(
                "[{}] {:?} -> {:?} | MusicAction::{:?} (raw={:?} timer={:?})",
                format_mmss(ev.timestamp_sec),
                ev.prev_state,
                ev.new_state,
                ev.action,
                det.state,
                det.timer_sec
            );
            transitions.push(ev);
            prev_confirmed = new_confirmed;
        }

        *raw_counts.entry(format!("{:?}", det.state)).or_insert(0) += 1;
        total_frames += 1;
        snapshots.push(FrameSnapshot {
            timestamp_sec: frame.timestamp_sec,
            paused_desired: sm.is_music_paused_desired(),
            confirmed_state: new_confirmed,
            raw_state: det.state,
        });

        if let Some(dir) = &dump_debug {
            let is_unknown = det.state == GameState::Unknown;
            if is_unknown && !prev_raw_unknown && dumped_unknown < MAX_DUMP_UNKNOWN {
                let p = dir.join(format!(
                    "unknown_{}.png",
                    format_ts_file(frame.timestamp_sec)
                ));
                let _ = frame.save_png(&p);
                dumped_unknown += 1;
            }
            prev_raw_unknown = is_unknown;

            if let Some(gt) = &ground_truth {
                let in_alive_window = gt
                    .alive_kills
                    .iter()
                    .any(|k| (frame.timestamp_sec - k.timestamp_sec).abs() <= 0.6);
                if in_alive_window && !sm.is_music_paused_desired() && dumped_mismatch < MAX_DUMP_MISMATCH
                {
                    let p = dir.join(format!(
                        "alive_unpaused_{}.png",
                        format_ts_file(frame.timestamp_sec)
                    ));
                    let _ = frame.save_png(&p);
                    dumped_mismatch += 1;
                }
            }
        }
    }

    let avg_ms = if total_frames > 0 {
        (total_detect_secs * 1000.0) / (total_frames as f64)
    } else {
        0.0
    };

    println!("\n=== Replay Summary ===");
    println!("Video: {}", video.display());
    println!("Frames: {total_frames} (fps={fps})");
    println!("Detector time: avg {avg_ms:.3} ms/frame | max {max_detect_ms:.3} ms/frame");
    println!("Music toggles: {pause_count} pauses | {resume_count} resumes");
    println!("Raw state counts: {raw_counts:?}");
    if dump_debug.is_some() {
        println!(
            "Debug dumps: {dumped_unknown} unknown | {dumped_mismatch} alive-unpaused"
        );
    }

    if let Some(gt) = ground_truth {
        println!(
            "\n=== Ground-Truth Verification (survived_rounds={:?}) ===",
            gt.survived_rounds
        );

        let mut death_hits = 0usize;
        let mut death_misses = 0usize;
        let mut latencies: Vec<f64> = Vec::new();

        for d in &gt.deaths {
            let matched = transitions.iter().find(|ev| {
                let delta = ev.timestamp_sec - d.timestamp_sec;
                let is_dead_trans = matches!(
                    ev.new_state,
                    GameState::LiveDead | GameState::SpikePlantedDead
                ) && matches!(
                    ev.prev_state,
                    GameState::LiveAlive | GameState::SpikePlantedAlive
                );
                let is_resume = ev.action == MusicAction::Resume;
                (-1.0..=3.5).contains(&delta) && (is_dead_trans || is_resume)
            });

            match matched {
                Some(ev) => {
                    let lat = ev.timestamp_sec - d.timestamp_sec;
                    latencies.push(lat);
                    death_hits += 1;
                    println!(
                        "  [PASS] R{:02} death @ {} -> {:?} -> {:?} | {:?} at {} (delta {:+.2}s)",
                        d.round,
                        format_mmss(d.timestamp_sec),
                        ev.prev_state,
                        ev.new_state,
                        ev.action,
                        format_mmss(ev.timestamp_sec),
                        lat
                    );
                }
                None => {
                    death_misses += 1;
                    println!(
                        "  [MISS] R{:02} death @ {} (no dead/resume transition in [-1.0s, +3.5s])",
                        d.round,
                        format_mmss(d.timestamp_sec)
                    );
                }
            }
        }

        if !latencies.is_empty() {
            latencies.sort_by(|a, b| a.total_cmp(b));
            let median = latencies[latencies.len() / 2];
            let max_lat = *latencies.last().unwrap();
            let min_lat = *latencies.first().unwrap();
            println!(
                "Deaths matched: {death_hits}/{} (misses={death_misses}) | latency min={min_lat:+.2}s median={median:+.2}s max={max_lat:+.2}s",
                gt.deaths.len()
            );
        } else {
            println!("Deaths matched: 0/{}", gt.deaths.len());
        }

        let mut alive_ok = 0usize;
        let mut alive_bad = 0usize;
        for k in &gt.alive_kills {
            let snap = snapshots
                .iter()
                .min_by(|a, b| {
                    (a.timestamp_sec - k.timestamp_sec)
                        .abs()
                        .total_cmp(&(b.timestamp_sec - k.timestamp_sec).abs())
                });
            match snap {
                Some(s) if s.paused_desired => {
                    alive_ok += 1;
                    println!(
                        "  [PASS] R{:02} alive_kill @ {} -> paused=true (state={:?}, raw={:?} at {})",
                        k.round,
                        format_mmss(k.timestamp_sec),
                        s.confirmed_state,
                        s.raw_state,
                        format_mmss(s.timestamp_sec)
                    );
                }
                Some(s) => {
                    alive_bad += 1;
                    println!(
                        "  [FAIL] R{:02} alive_kill @ {} -> paused=FALSE (state={:?}, raw={:?} at {})",
                        k.round,
                        format_mmss(k.timestamp_sec),
                        s.confirmed_state,
                        s.raw_state,
                        format_mmss(s.timestamp_sec)
                    );
                }
                None => {
                    alive_bad += 1;
                    println!(
                        "  [FAIL] R{:02} alive_kill @ {} -> no frame found",
                        k.round,
                        format_mmss(k.timestamp_sec)
                    );
                }
            }
        }
        println!(
            "Alive-kills paused: {alive_ok}/{} (failures={alive_bad})",
            gt.alive_kills.len()
        );

        if death_misses > 0 || alive_bad > 0 {
            bail!(
                "ground-truth check failed: {death_misses} missed deaths, {alive_bad} unpaused alive-kills"
            );
        }
    }

    Ok(())
}

fn format_mmss(sec: f64) -> String {
    let total = sec.max(0.0);
    let mins = (total / 60.0).floor() as u64;
    let rem = total - (mins as f64) * 60.0;
    format!("{mins:02}:{rem:05.2}")
}

fn format_ts_file(sec: f64) -> String {
    format!("{sec:07.2}").replace('.', "_")
}

fn cmd_calibrate(
    video: PathBuf,
    out_dir: PathBuf,
    timestamps_arg: Option<String>,
    extract_digits: bool,
) -> anyhow::Result<()> {
    fs::create_dir_all(&out_dir)
        .with_context(|| format!("failed to create out_dir {}", out_dir.display()))?;

    let timestamps: Vec<f64> = match timestamps_arg {
        Some(csv) => csv
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| {
                s.parse::<f64>()
                    .with_context(|| format!("invalid timestamp '{s}'"))
            })
            .collect::<anyhow::Result<Vec<_>>>()?,
        None => DEFAULT_TIMESTAMPS.to_vec(),
    };

    if timestamps.is_empty() {
        bail!("no timestamps provided");
    }

    let boxes = HudBoxes::default();

    for ts in timestamps {
        let frame = FfmpegVideoSource::grab_single_frame(&video, ts)
            .with_context(|| format!("failed to extract frame at {ts}s"))?;

        let label = format_ts(ts);
        let raw_path = out_dir.join(format!("frame_{label}.png"));
        frame.save_png(&raw_path)?;

        let mut annotated = frame.clone();
        draw_hud_boxes(&mut annotated, &boxes);
        let annotated_path = out_dir.join(format!("annotated_{label}.png"));
        annotated.save_png(&annotated_path)?;

        if extract_digits {
            let timer_crop = frame.crop_norm(boxes.top_timer);
            let crop_path = out_dir.join(format!("top_timer_{label}.png"));
            timer_crop.save_png(&crop_path)?;
        }

        println!("saved {} ({}s)", raw_path.display(), ts);
    }

    Ok(())
}

fn format_ts(ts: f64) -> String {
    if (ts.fract()).abs() < 1e-6 {
        format!("{:04}", ts.round() as i64)
    } else {
        format!("{:06.1}", ts).replace('.', "_")
    }
}

fn draw_hud_boxes(frame: &mut Frame, boxes: &HudBoxes) {
    // BGRA colors
    draw_rect_outline(frame, boxes.top_timer, [0, 255, 255, 255], 2); // yellow
    draw_rect_outline(frame, boxes.buy_phase_banner, [255, 255, 0, 255], 2); // cyan
    draw_rect_outline(frame, boxes.round_end_banner, [255, 0, 255, 255], 2); // magenta
    draw_rect_outline(frame, boxes.alive_hud, [0, 255, 0, 255], 2); // green
    draw_rect_outline(frame, boxes.spectator_banner, [0, 140, 255, 255], 2); // orange
    draw_rect_outline(frame, boxes.scoreboard_overlay, [255, 100, 0, 255], 2); // blue
}

fn draw_rect_outline(frame: &mut Frame, rect: NormRect, bgra: [u8; 4], thickness: u32) {
    if frame.width == 0 || frame.height == 0 {
        return;
    }
    let x1 = ((rect.x1.clamp(0.0, 1.0) * frame.width as f32).round() as u32)
        .min(frame.width.saturating_sub(1));
    let y1 = ((rect.y1.clamp(0.0, 1.0) * frame.height as f32).round() as u32)
        .min(frame.height.saturating_sub(1));
    let x2 = ((rect.x2.clamp(0.0, 1.0) * frame.width as f32).round() as u32)
        .clamp(x1, frame.width.saturating_sub(1));
    let y2 = ((rect.y2.clamp(0.0, 1.0) * frame.height as f32).round() as u32)
        .clamp(y1, frame.height.saturating_sub(1));

    let w = frame.width as usize;
    let h = frame.height as usize;

    let mut set_px = |x: u32, y: u32| {
        if (x as usize) < w && (y as usize) < h {
            let idx = ((y as usize) * w + (x as usize)) * 4;
            frame.bgra[idx..idx + 4].copy_from_slice(&bgra);
        }
    };

    for t in 0..thickness {
        let yt = y1.saturating_add(t).min(y2);
        let yb = y2.saturating_sub(t).max(y1);
        for x in x1..=x2 {
            set_px(x, yt);
            set_px(x, yb);
        }
        let xl = x1.saturating_add(t).min(x2);
        let xr = x2.saturating_sub(t).max(x1);
        for y in y1..=y2 {
            set_px(xl, y);
            set_px(xr, y);
        }
    }
}
