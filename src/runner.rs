use std::time::{Duration, Instant};

use crate::benchmark::{default_benchmark_path, BenchmarkTracker};
use crate::config::AppConfig;
use crate::detectors::HudDetector;
use crate::frame::{Frame, FrameSource};
use crate::lockfile::{GateStatus, LockfileGate};
use crate::media::MediaController;
use crate::state_machine::{GameState, MusicAction, StateMachine};

fn trim_working_set() {
    #[cfg(windows)]
    unsafe {
        let _ = windows::Win32::System::ProcessStatus::EmptyWorkingSet(
            windows::Win32::System::Threading::GetCurrentProcess(),
        );
    }
}

const SLEEP_DISABLED: Duration = Duration::from_secs(2);
const SLEEP_INACTIVE: Duration = Duration::from_secs(5);
const SLEEP_UNFOCUSED: Duration = Duration::from_secs(1);
const SLEEP_CAPTURE_RETRY: Duration = Duration::from_secs(1);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimeStatus {
    pub enabled: bool,
    pub gate: GateStatus,
    pub state: GameState,
    pub we_paused: bool,
}

pub struct RuntimeLoop<G, M, F>
where
    G: LockfileGate,
    M: MediaController,
    F: FnMut() -> anyhow::Result<Box<dyn FrameSource>>,
{
    cfg: AppConfig,
    gate: G,
    detector: HudDetector,
    sm: StateMachine,
    media: M,
    capture_factory: F,
    capture: Option<Box<dyn FrameSource>>,
    frame_buf: Option<Frame>,
    enabled: bool,
    dry_run: bool,
    last_gate: GateStatus,
    last_action: MusicAction,
    last_now_sec: f64,
    benchmark: BenchmarkTracker,
    last_benchmark_row: Option<String>,
}

impl<G, M, F> RuntimeLoop<G, M, F>
where
    G: LockfileGate,
    M: MediaController,
    F: FnMut() -> anyhow::Result<Box<dyn FrameSource>>,
{
    pub fn new(
        cfg: AppConfig,
        gate: G,
        detector: HudDetector,
        media: M,
        capture_factory: F,
        dry_run: bool,
    ) -> Self {
        let sm = StateMachine::new(
            cfg.debounce_frames,
            cfg.cooldown_sec,
            cfg.pre_pause_buy_phase_sec,
        )
        .with_behavior(cfg.death_resume_delay_sec, cfg.keep_paused_while_spectating);
        let benchmark = BenchmarkTracker::new(cfg.benchmark_logging, default_benchmark_path());
        Self {
            cfg,
            gate,
            detector,
            sm,
            media,
            capture_factory,
            capture: None,
            frame_buf: None,
            enabled: true,
            dry_run,
            last_gate: GateStatus::Inactive,
            last_action: MusicAction::None,
            last_now_sec: 0.0,
            benchmark,
            last_benchmark_row: None,
        }
    }

    pub fn set_benchmark_enabled(&mut self, enabled: bool) {
        self.benchmark.set_enabled(enabled, self.last_now_sec);
    }

    pub fn benchmark_enabled(&self) -> bool {
        self.benchmark.enabled()
    }

    pub fn take_benchmark_row(&mut self) -> Option<String> {
        self.last_benchmark_row.take()
    }

    pub fn set_enabled(&mut self, enabled: bool) {
        self.enabled = enabled;
        if !enabled {
            let had_resources = self.capture.is_some() || self.frame_buf.is_some();
            self.capture = None;
            self.frame_buf = None;
            if had_resources {
                trim_working_set();
            }
            self.last_gate = GateStatus::Inactive;
            let action = self.sm.on_gate_inactive(self.last_now_sec);
            self.last_action = action;
            if action == MusicAction::Resume && !self.dry_run {
                let _ = self.media.resume_if_we_paused();
            }
        }
    }

    pub fn reload_config(&mut self, new_cfg: AppConfig) -> anyhow::Result<()> {
        let new_detector = HudDetector::new(new_cfg.hud_boxes.clone())?;
        let new_sm = StateMachine::new(
            new_cfg.debounce_frames,
            new_cfg.cooldown_sec,
            new_cfg.pre_pause_buy_phase_sec,
        )
        .with_behavior(
            new_cfg.death_resume_delay_sec,
            new_cfg.keep_paused_while_spectating,
        );
        if !self.dry_run && self.media.has_paused_sessions() {
            let _ = self.media.resume_if_we_paused();
        }
        self.media.reconfigure(
            new_cfg.pause_style,
            new_cfg.duck_volume_pct,
            new_cfg.preferred_media_apps.clone(),
            new_cfg.ignored_media_apps.clone(),
        );
        self.cfg = new_cfg;
        self.detector = new_detector;
        self.sm = new_sm;
        self.capture = None;
        self.frame_buf = None;
        self.last_gate = GateStatus::Inactive;
        self.last_action = MusicAction::None;
        Ok(())
    }

    pub fn shutdown(&mut self) {
        self.capture = None;
        self.frame_buf = None;
        self.last_gate = GateStatus::Inactive;
        let action = self.sm.on_gate_inactive(self.last_now_sec);
        self.last_action = action;
        if self.benchmark.enabled() {
            let _ = self.benchmark.write_summary();
        }
        if !self.dry_run && (action == MusicAction::Resume || self.media.has_paused_sessions()) {
            let _ = self.media.resume_if_we_paused();
        }
    }

    pub fn status(&self) -> RuntimeStatus {
        let we_paused = if self.dry_run {
            self.sm.is_music_paused_desired()
        } else {
            self.media.has_paused_sessions()
        };
        RuntimeStatus {
            enabled: self.enabled,
            gate: self.last_gate.clone(),
            state: self.sm.current_state(),
            we_paused,
        }
    }

    pub fn last_action(&self) -> MusicAction {
        self.last_action
    }

    pub fn config(&self) -> &AppConfig {
        &self.cfg
    }

    pub fn step(&mut self, now_sec: f64) -> anyhow::Result<Duration> {
        self.last_now_sec = now_sec;
        self.last_action = MusicAction::None;

        if !self.enabled {
            self.capture = None;
            self.frame_buf = None;
            self.last_gate = GateStatus::Inactive;
            self.last_benchmark_row = self.benchmark.record(
                now_sec,
                &GateStatus::Inactive,
                self.sm.current_state(),
                None,
                None,
            );
            return Ok(SLEEP_DISABLED);
        }

        let gate = self.gate.poll(&self.cfg);
        self.last_gate = gate.clone();

        match gate {
            GateStatus::Inactive => {
                // Zero-resource idle: release DXGI device & staging buffers immediately.
                let had_resources = self.capture.is_some() || self.frame_buf.is_some();
                self.capture = None;
                self.frame_buf = None;
                if had_resources {
                    trim_working_set();
                }
                let action = self.sm.on_gate_inactive(now_sec);
                self.last_action = action;
                if action == MusicAction::Resume && !self.dry_run {
                    let _ = self.media.resume_if_we_paused();
                }
                self.last_benchmark_row = self.benchmark.record(
                    now_sec,
                    &self.last_gate,
                    self.sm.current_state(),
                    None,
                    None,
                );
                Ok(SLEEP_INACTIVE)
            }
            GateStatus::UnfocusedHold { .. } => {
                // Release capture while alt-tabbed; auto-pause if a buy-phase countdown expires.
                let had_resources = self.capture.is_some() || self.frame_buf.is_some();
                self.capture = None;
                self.frame_buf = None;
                if had_resources {
                    trim_working_set();
                }
                let action = self.sm.poll_unfocused_hold(now_sec);
                self.last_action = action;
                if action == MusicAction::Pause && !self.dry_run {
                    let _ = self.media.pause();
                }
                self.last_benchmark_row = self.benchmark.record(
                    now_sec,
                    &self.last_gate,
                    self.sm.current_state(),
                    None,
                    None,
                );
                Ok(SLEEP_UNFOCUSED)
            }
            GateStatus::Active { .. } => {
                if self.capture.is_none() {
                    match (self.capture_factory)() {
                        Ok(source) => self.capture = Some(source),
                        Err(_) => return Ok(SLEEP_CAPTURE_RETRY),
                    }
                }

                let buf = self.frame_buf.get_or_insert_with(|| Frame {
                    width: 0,
                    height: 0,
                    bgra: Vec::new(),
                    timestamp_sec: now_sec,
                });

                let t_cap = Instant::now();
                let has_frame = match self.capture.as_mut() {
                    Some(source) => match source.next_frame_into(buf) {
                        Ok(ok) => ok,
                        Err(_) => {
                            self.capture = None;
                            return Ok(SLEEP_CAPTURE_RETRY);
                        }
                    },
                    None => return Ok(SLEEP_CAPTURE_RETRY),
                };
                let capture_ms = t_cap.elapsed().as_secs_f64() * 1000.0;

                if has_frame {
                    let t_det = Instant::now();
                    let det = self.detector.analyze(buf);
                    let detect_ms = t_det.elapsed().as_secs_f64() * 1000.0;
                    let action = self.sm.update(det, now_sec);
                    self.last_action = action;
                    if !self.dry_run {
                        match action {
                            MusicAction::Pause => {
                                let _ = self.media.pause();
                            }
                            MusicAction::Resume => {
                                let _ = self.media.resume_if_we_paused();
                            }
                            MusicAction::None => {}
                        }
                    }
                    self.last_benchmark_row = self.benchmark.record(
                        now_sec,
                        &self.last_gate,
                        self.sm.current_state(),
                        Some(capture_ms),
                        Some(detect_ms),
                    );
                } else {
                    self.last_benchmark_row = self.benchmark.record(
                        now_sec,
                        &self.last_gate,
                        self.sm.current_state(),
                        None,
                        None,
                    );
                }

                Ok(Duration::from_secs_f64(
                    1.0 / (self.cfg.poll_hz.max(0.5) as f64),
                ))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    use super::*;
    use crate::frame::Frame;
    use crate::media::MockMediaController;

    struct SharedGate {
        status: Arc<Mutex<GateStatus>>,
    }

    impl LockfileGate for SharedGate {
        fn poll(&mut self, _cfg: &AppConfig) -> GateStatus {
            self.status.lock().unwrap().clone()
        }
    }

    struct CountingFrameSource {
        frame: Frame,
        drops: Arc<AtomicUsize>,
    }

    impl FrameSource for CountingFrameSource {
        fn next_frame(&mut self) -> anyhow::Result<Option<Frame>> {
            Ok(Some(self.frame.clone()))
        }
    }

    impl Drop for CountingFrameSource {
        fn drop(&mut self) {
            self.drops.fetch_add(1, Ordering::SeqCst);
        }
    }

    fn load_fixture_frame(name: &str) -> Frame {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests")
            .join("fixtures")
            .join(name);
        let img = image::open(&path)
            .unwrap_or_else(|e| panic!("failed to load fixture {}: {e}", path.display()))
            .to_rgba8();
        let (width, height) = img.dimensions();
        let mut bgra = Vec::with_capacity((width * height * 4) as usize);
        for px in img.pixels() {
            bgra.extend_from_slice(&[px[2], px[1], px[0], px[3]]);
        }
        Frame {
            width,
            height,
            bgra,
            timestamp_sec: 0.0,
        }
    }

    #[test]
    fn zero_capture_allocated_while_inactive_and_dropped_on_match_end() {
        let cfg = AppConfig::default();
        let detector = HudDetector::new(cfg.hud_boxes.clone()).unwrap();
        let gate_state = Arc::new(Mutex::new(GateStatus::Inactive));
        let gate = SharedGate {
            status: Arc::clone(&gate_state),
        };
        let media = MockMediaController::new();
        let allocs = Arc::new(AtomicUsize::new(0));
        let drops = Arc::new(AtomicUsize::new(0));
        let live_frame = load_fixture_frame("live_alive.png");

        let factory_allocs = Arc::clone(&allocs);
        let factory_drops = Arc::clone(&drops);
        let factory = move || -> anyhow::Result<Box<dyn FrameSource>> {
            factory_allocs.fetch_add(1, Ordering::SeqCst);
            Ok(Box::new(CountingFrameSource {
                frame: live_frame.clone(),
                drops: Arc::clone(&factory_drops),
            }))
        };

        let mut runner = RuntimeLoop::new(cfg, gate, detector, media, factory, false);

        // Idle -> 0 allocations, 5s sleep.
        assert_eq!(runner.step(0.0).unwrap(), Duration::from_secs(5));
        assert_eq!(runner.step(5.0).unwrap(), Duration::from_secs(5));
        assert_eq!(allocs.load(Ordering::SeqCst), 0);
        assert_eq!(drops.load(Ordering::SeqCst), 0);
        assert_eq!(runner.status().gate, GateStatus::Inactive);
        assert!(!runner.status().we_paused);

        // Enter Active competitive match -> 1 allocation, 250ms sleep, pauses after 2 frames.
        *gate_state.lock().unwrap() = GateStatus::Active {
            queue_id: "competitive".to_string(),
        };
        assert_eq!(runner.step(10.0).unwrap(), Duration::from_millis(250));
        assert_eq!(allocs.load(Ordering::SeqCst), 1);
        assert_eq!(drops.load(Ordering::SeqCst), 0);
        assert!(!runner.status().we_paused);

        assert_eq!(runner.step(10.25).unwrap(), Duration::from_millis(250));
        assert_eq!(allocs.load(Ordering::SeqCst), 1);
        assert_eq!(runner.status().state, GameState::LiveAlive);
        assert!(runner.status().we_paused);
        assert_eq!(runner.last_action(), MusicAction::Pause);

        // Return to Inactive -> immediate drop + resume_if_we_paused + 5s sleep.
        *gate_state.lock().unwrap() = GateStatus::Inactive;
        assert_eq!(runner.step(11.0).unwrap(), Duration::from_secs(5));
        assert_eq!(drops.load(Ordering::SeqCst), 1);
        assert!(!runner.status().we_paused);
        assert_eq!(runner.status().state, GameState::Inactive);
        assert_eq!(runner.last_action(), MusicAction::Resume);
        assert_eq!(runner.media.actions, vec![true, false]);
    }

    #[test]
    fn unfocused_hold_drops_capture_without_toggling_music() {
        let cfg = AppConfig::default();
        let detector = HudDetector::new(cfg.hud_boxes.clone()).unwrap();
        let gate_state = Arc::new(Mutex::new(GateStatus::Active {
            queue_id: "competitive".to_string(),
        }));
        let gate = SharedGate {
            status: Arc::clone(&gate_state),
        };
        let media = MockMediaController::new();
        let allocs = Arc::new(AtomicUsize::new(0));
        let drops = Arc::new(AtomicUsize::new(0));
        let live_frame = load_fixture_frame("live_alive.png");

        let factory_allocs = Arc::clone(&allocs);
        let factory_drops = Arc::clone(&drops);
        let factory = move || -> anyhow::Result<Box<dyn FrameSource>> {
            factory_allocs.fetch_add(1, Ordering::SeqCst);
            Ok(Box::new(CountingFrameSource {
                frame: live_frame.clone(),
                drops: Arc::clone(&factory_drops),
            }))
        };

        let mut runner = RuntimeLoop::new(cfg, gate, detector, media, factory, false);

        // Confirm LiveAlive and pause music.
        assert_eq!(runner.step(0.0).unwrap(), Duration::from_millis(250));
        assert_eq!(runner.step(0.25).unwrap(), Duration::from_millis(250));
        assert_eq!(allocs.load(Ordering::SeqCst), 1);
        assert_eq!(drops.load(Ordering::SeqCst), 0);
        assert!(runner.status().we_paused);
        assert_eq!(runner.media.actions, vec![true]);

        // Alt-Tab -> drops capture, sleeps 1s, does NOT resume music.
        *gate_state.lock().unwrap() = GateStatus::UnfocusedHold {
            queue_id: "competitive".to_string(),
        };
        assert_eq!(runner.step(1.0).unwrap(), Duration::from_secs(1));
        assert_eq!(drops.load(Ordering::SeqCst), 1);
        assert!(runner.status().we_paused);
        assert_eq!(runner.status().state, GameState::LiveAlive);
        assert_eq!(runner.media.actions, vec![true]);

        // Refocus -> cleanly re-acquires capture.
        *gate_state.lock().unwrap() = GateStatus::Active {
            queue_id: "competitive".to_string(),
        };
        assert_eq!(runner.step(2.0).unwrap(), Duration::from_millis(250));
        assert_eq!(allocs.load(Ordering::SeqCst), 2);
        assert_eq!(drops.load(Ordering::SeqCst), 1);
        assert!(runner.status().we_paused);
    }

    #[test]
    fn disabling_drops_capture_and_resumes_music() {
        let cfg = AppConfig::default();
        let detector = HudDetector::new(cfg.hud_boxes.clone()).unwrap();
        let gate_state = Arc::new(Mutex::new(GateStatus::Active {
            queue_id: "swiftplay".to_string(),
        }));
        let gate = SharedGate {
            status: Arc::clone(&gate_state),
        };
        let media = MockMediaController::new();
        let drops = Arc::new(AtomicUsize::new(0));
        let live_frame = load_fixture_frame("live_alive.png");

        let factory_drops = Arc::clone(&drops);
        let factory = move || -> anyhow::Result<Box<dyn FrameSource>> {
            Ok(Box::new(CountingFrameSource {
                frame: live_frame.clone(),
                drops: Arc::clone(&factory_drops),
            }))
        };

        let mut runner = RuntimeLoop::new(cfg, gate, detector, media, factory, false);
        let _ = runner.step(0.0).unwrap();
        let _ = runner.step(0.25).unwrap();
        assert!(runner.status().we_paused);

        runner.set_enabled(false);
        assert_eq!(drops.load(Ordering::SeqCst), 1);
        assert!(!runner.status().enabled);
        assert!(!runner.status().we_paused);
        assert_eq!(runner.media.actions, vec![true, false]);
        assert_eq!(runner.step(1.0).unwrap(), Duration::from_secs(2));
    }

    #[test]
    fn unfocused_hold_pauses_when_buy_phase_timer_expires() {
        let cfg = AppConfig::default();
        let detector = HudDetector::new(cfg.hud_boxes.clone()).unwrap();
        let gate_state = Arc::new(Mutex::new(GateStatus::UnfocusedHold {
            queue_id: "swiftplay".to_string(),
        }));
        let gate = SharedGate {
            status: Arc::clone(&gate_state),
        };
        let media = MockMediaController::new();
        let live_frame = load_fixture_frame("live_alive.png");

        let factory = move || -> anyhow::Result<Box<dyn FrameSource>> {
            Ok(Box::new(CountingFrameSource {
                frame: live_frame.clone(),
                drops: Arc::new(AtomicUsize::new(0)),
            }))
        };

        let mut runner = RuntimeLoop::new(cfg, gate, detector, media, factory, false);

        // Put state machine into confirmed BuyPhase at t=10.0 with timer=12 (pre_pause=3 -> deadline=19.0).
        let det = crate::state_machine::RawDetection {
            state: GameState::BuyPhase,
            timer_sec: Some(12),
        };
        assert_eq!(runner.sm.update(det, 9.75), MusicAction::None);
        assert_eq!(runner.sm.update(det, 10.0), MusicAction::None);

        // Before deadline: no pause.
        assert_eq!(runner.step(15.0).unwrap(), Duration::from_secs(1));
        assert_eq!(runner.last_action(), MusicAction::None);
        assert!(!runner.status().we_paused);
        assert!(runner.media.actions.is_empty());

        // At deadline: auto-pauses.
        assert_eq!(runner.step(19.0).unwrap(), Duration::from_secs(1));
        assert_eq!(runner.last_action(), MusicAction::Pause);
        assert!(runner.status().we_paused);
        assert_eq!(runner.media.actions, vec![true]);
    }
}
