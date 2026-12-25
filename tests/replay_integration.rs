use std::fs;
use std::path::PathBuf;
use std::time::Instant;

use serde::Deserialize;
use val_music::config::AppConfig;
use val_music::detectors::HudDetector;
use val_music::frame::FrameSource;
use val_music::media::{MediaController, MockMediaController};
use val_music::state_machine::{GameState, MusicAction, StateMachine};
use val_music::video_source::FfmpegVideoSource;

#[derive(Debug, Deserialize)]
struct GroundTruth {
    video_path: String,
    deaths: Vec<TimestampEntry>,
    survived_rounds: Vec<u32>,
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

fn format_mmss(sec: f64) -> String {
    let total = sec.max(0.0);
    let mins = (total / 60.0).floor() as u64;
    let rem = total - (mins as f64) * 60.0;
    format!("{mins:02}:{rem:05.2}")
}

#[test]
#[ignore = "runs full 39.5-minute 4K MP4 replay through HudDetector + StateMachine"]
fn replay_26_round_4k_match_meets_ground_truth() {
    let gt_path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("ground_truth.json");
    let gt_text = fs::read_to_string(&gt_path).expect("read tests/ground_truth.json");
    let gt: GroundTruth = serde_json::from_str(&gt_text).expect("parse tests/ground_truth.json");

    let video_path = PathBuf::from(&gt.video_path);
    assert!(
        video_path.exists(),
        "4K match recording not found at {}",
        video_path.display()
    );

    let cfg = AppConfig::default();
    let detector = HudDetector::new(cfg.hud_boxes.clone()).expect("init HudDetector");
    let mut sm = StateMachine::new(
        cfg.debounce_frames,
        cfg.cooldown_sec,
        cfg.pre_pause_buy_phase_sec,
    );
    let mut media = MockMediaController::new();
    let mut source = FfmpegVideoSource::open(&video_path, 4.0, None, None).expect("open video");

    let mut total_frames: u64 = 0;
    let mut total_detect_secs: f64 = 0.0;
    let mut pause_count: u32 = 0;
    let mut resume_count: u32 = 0;
    let mut transitions: Vec<TransitionEvent> = Vec::new();
    let mut snapshots: Vec<FrameSnapshot> = Vec::new();
    let mut prev_confirmed = sm.current_state();

    while let Some(frame) = source.next_frame().expect("decode frame") {
        let t0 = Instant::now();
        let det = detector.analyze(&frame);
        total_detect_secs += t0.elapsed().as_secs_f64();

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
            println!(
                "[{}] {:?} -> {:?} | MusicAction::{:?} (raw={:?} timer={:?})",
                format_mmss(frame.timestamp_sec),
                prev_confirmed,
                new_confirmed,
                action,
                det.state,
                det.timer_sec
            );
            transitions.push(TransitionEvent {
                timestamp_sec: frame.timestamp_sec,
                prev_state: prev_confirmed,
                new_state: new_confirmed,
                action,
            });
            prev_confirmed = new_confirmed;
        }

        total_frames += 1;
        snapshots.push(FrameSnapshot {
            timestamp_sec: frame.timestamp_sec,
            paused_desired: sm.is_music_paused_desired(),
            confirmed_state: new_confirmed,
            raw_state: det.state,
        });
    }

    let avg_ms = (total_detect_secs * 1000.0) / (total_frames.max(1) as f64);
    println!(
        "\nSummary: {total_frames} frames | avg {avg_ms:.3} ms/frame | {pause_count} pauses | {resume_count} resumes | survived_rounds={:?}",
        gt.survived_rounds
    );

    // 1. Check every death triggers dead transition + resume within [-1.0s, +3.5s].
    let mut missed_deaths = Vec::new();
    let mut latencies = Vec::new();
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
                println!(
                    "  [DEATH PASS] R{:02} @ {} -> {:?} -> {:?} | {:?} (delta {:+.2}s)",
                    d.round,
                    format_mmss(d.timestamp_sec),
                    ev.prev_state,
                    ev.new_state,
                    ev.action,
                    lat
                );
            }
            None => {
                println!(
                    "  [DEATH MISS] R{:02} @ {}",
                    d.round,
                    format_mmss(d.timestamp_sec)
                );
                missed_deaths.push((d.round, d.timestamp_sec));
            }
        }
    }

    if !latencies.is_empty() {
        latencies.sort_by(|a, b| a.total_cmp(b));
        let median = latencies[latencies.len() / 2];
        let max_lat = *latencies.last().unwrap();
        let min_lat = *latencies.first().unwrap();
        println!(
            "Death latency: min={min_lat:+.2}s median={median:+.2}s max={max_lat:+.2}s ({}/{})",
            latencies.len(),
            gt.deaths.len()
        );
    }

    // 2. Check every alive-kill timestamp has music paused.
    let mut unpaused_kills = Vec::new();
    for k in &gt.alive_kills {
        let snap = snapshots.iter().min_by(|a, b| {
            (a.timestamp_sec - k.timestamp_sec)
                .abs()
                .total_cmp(&(b.timestamp_sec - k.timestamp_sec).abs())
        });
        match snap {
            Some(s) if s.paused_desired => {
                println!(
                    "  [KILL PASS]  R{:02} @ {} paused=true (state={:?}, raw={:?})",
                    k.round,
                    format_mmss(k.timestamp_sec),
                    s.confirmed_state,
                    s.raw_state
                );
            }
            Some(s) => {
                println!(
                    "  [KILL FAIL]  R{:02} @ {} paused=FALSE (state={:?}, raw={:?})",
                    k.round,
                    format_mmss(k.timestamp_sec),
                    s.confirmed_state,
                    s.raw_state
                );
                unpaused_kills.push((k.round, k.timestamp_sec));
            }
            None => {
                unpaused_kills.push((k.round, k.timestamp_sec));
            }
        }
    }

    assert!(
        missed_deaths.is_empty(),
        "missed deaths: {missed_deaths:?}"
    );
    assert!(
        unpaused_kills.is_empty(),
        "alive kills where music was NOT paused: {unpaused_kills:?}"
    );
    assert!(
        (20..=45).contains(&pause_count),
        "unexpected pause count {pause_count} for 26-round match (expected 20..=45)"
    );
    assert!(
        (20..=45).contains(&resume_count),
        "unexpected resume count {resume_count} for 26-round match (expected 20..=45)"
    );
}
