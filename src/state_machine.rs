#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GameState {
    Inactive,
    BuyPhase,
    LiveAlive,
    LiveDead,
    SpikePlantedAlive,
    SpikePlantedDead,
    RoundEnd,
    MenuOverlay,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RawDetection {
    pub state: GameState,
    pub timer_sec: Option<u32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MusicAction {
    None,
    Pause,
    Resume,
}

pub struct StateMachine {
    debounce_frames: u32,
    cooldown_sec: f32,
    pre_pause_sec: u32,
    death_resume_delay_sec: f32,
    keep_paused_while_spectating: bool,
    confirmed_state: GameState,
    pending_state: Option<GameState>,
    pending_count: u32,
    music_paused_desired: bool,
    last_toggle_sec: Option<f64>,
    last_buy_timer_sec: Option<u32>,
    buy_phase_pause_at_sec: Option<f64>,
    death_resume_at_sec: Option<f64>,
}

impl StateMachine {
    pub fn new(debounce_frames: u32, cooldown_sec: f32, pre_pause_sec: u32) -> Self {
        Self {
            debounce_frames: debounce_frames.max(1),
            cooldown_sec: cooldown_sec.max(0.0),
            pre_pause_sec,
            death_resume_delay_sec: 0.0,
            keep_paused_while_spectating: false,
            confirmed_state: GameState::Inactive,
            pending_state: None,
            pending_count: 0,
            music_paused_desired: false,
            last_toggle_sec: None,
            last_buy_timer_sec: None,
            buy_phase_pause_at_sec: None,
            death_resume_at_sec: None,
        }
    }

    pub fn with_behavior(
        mut self,
        death_resume_delay_sec: f32,
        keep_paused_while_spectating: bool,
    ) -> Self {
        self.death_resume_delay_sec = death_resume_delay_sec.max(0.0);
        self.keep_paused_while_spectating = keep_paused_while_spectating;
        self
    }

    pub fn update(&mut self, mut det: RawDetection, now_sec: f64) -> MusicAction {
        if matches!(det.state, GameState::MenuOverlay | GameState::Unknown) {
            return MusicAction::None;
        }

        // Monotonic BuyPhase guard: if the "BUY PHASE" banner fades out or is glared out
        // while the buy-phase countdown timer is still running (1..=45s and non-increasing),
        // treat LiveAlive as BuyPhase so music keeps playing until pre_pause_sec.
        if self.confirmed_state == GameState::BuyPhase && det.state == GameState::LiveAlive {
            if let Some(t) = det.timer_sec {
                if (1..=45).contains(&t)
                    && self.last_buy_timer_sec.is_none_or(|last| t <= last + 1)
                {
                    det = RawDetection {
                        state: GameState::BuyPhase,
                        timer_sec: Some(t),
                    };
                }
            }
        }

        // RoundEnd guard: ignore post-round celebration LiveAlive flickers at low/missing timers.
        if self.confirmed_state == GameState::RoundEnd
            && det.state == GameState::LiveAlive
            && det.timer_sec.is_none_or(|t| t <= 6)
        {
            return MusicAction::None;
        }

        let prev_state = if det.state != self.confirmed_state {
            if self.pending_state == Some(det.state) {
                self.pending_count += 1;
            } else {
                self.pending_state = Some(det.state);
                self.pending_count = 1;
            }

            if self.pending_count < self.debounce_frames {
                return MusicAction::None;
            }

            let prev = self.confirmed_state;
            self.confirmed_state = det.state;
            self.pending_state = None;
            self.pending_count = 0;
            prev
        } else {
            self.pending_state = None;
            self.pending_count = 0;
            self.confirmed_state
        };

        if self.confirmed_state != GameState::BuyPhase {
            self.last_buy_timer_sec = None;
            self.buy_phase_pause_at_sec = None;
        }

        if !matches!(
            self.confirmed_state,
            GameState::LiveDead | GameState::SpikePlantedDead
        ) {
            self.death_resume_at_sec = None;
        }

        let action = self.apply_desired_music_state(prev_state, det, now_sec);

        if self.confirmed_state == GameState::BuyPhase {
            if let Some(t) = det.timer_sec {
                self.last_buy_timer_sec = Some(t);
                if !self.music_paused_desired && t > self.pre_pause_sec {
                    self.buy_phase_pause_at_sec =
                        Some(now_sec + (t - self.pre_pause_sec) as f64);
                } else {
                    self.buy_phase_pause_at_sec = None;
                }
            }
        }

        action
    }

    pub fn on_gate_inactive(&mut self, now_sec: f64) -> MusicAction {
        self.confirmed_state = GameState::Inactive;
        self.pending_state = None;
        self.pending_count = 0;
        self.last_buy_timer_sec = None;
        self.buy_phase_pause_at_sec = None;
        self.death_resume_at_sec = None;

        if self.music_paused_desired {
            self.music_paused_desired = false;
            self.last_toggle_sec = Some(now_sec);
            MusicAction::Resume
        } else {
            MusicAction::None
        }
    }

    pub fn on_unfocused_hold(&mut self) {
        self.pending_state = None;
        self.pending_count = 0;
    }

    pub fn poll_unfocused_hold(&mut self, now_sec: f64) -> MusicAction {
        self.on_unfocused_hold();
        if self.confirmed_state == GameState::BuyPhase
            && !self.music_paused_desired
            && self
                .buy_phase_pause_at_sec
                .is_some_and(|deadline| now_sec >= deadline)
        {
            self.music_paused_desired = true;
            self.last_toggle_sec = Some(now_sec);
            self.buy_phase_pause_at_sec = None;
            return MusicAction::Pause;
        }
        MusicAction::None
    }

    pub fn current_state(&self) -> GameState {
        self.confirmed_state
    }

    pub fn is_music_paused_desired(&self) -> bool {
        self.music_paused_desired
    }

    fn desired_paused(&self, det: RawDetection) -> bool {
        match det.state {
            GameState::LiveAlive | GameState::SpikePlantedAlive => true,
            GameState::BuyPhase => match det.timer_sec {
                Some(t) => t <= self.pre_pause_sec,
                None => self.confirmed_state == GameState::BuyPhase && self.music_paused_desired,
            },
            GameState::LiveDead | GameState::SpikePlantedDead => self.keep_paused_while_spectating,
            GameState::Inactive | GameState::RoundEnd => false,
            GameState::MenuOverlay | GameState::Unknown => self.music_paused_desired,
        }
    }

    fn apply_desired_music_state(
        &mut self,
        prev_state: GameState,
        det: RawDetection,
        now_sec: f64,
    ) -> MusicAction {
        let desired = self.desired_paused(det);
        if desired == self.music_paused_desired {
            self.death_resume_at_sec = None;
            return MusicAction::None;
        }

        let is_death_fast_path = matches!(
            (prev_state, self.confirmed_state),
            (
                GameState::LiveAlive | GameState::SpikePlantedAlive,
                GameState::LiveDead | GameState::SpikePlantedDead
            )
        );

        let is_dead_state = matches!(
            self.confirmed_state,
            GameState::LiveDead | GameState::SpikePlantedDead
        );

        // Optional delay before resuming music on death.
        if !desired && is_dead_state && self.death_resume_delay_sec > 0.0 {
            let deadline = *self
                .death_resume_at_sec
                .get_or_insert(now_sec + f64::from(self.death_resume_delay_sec));
            if now_sec < deadline {
                return MusicAction::None;
            }
            self.death_resume_at_sec = None;
            self.music_paused_desired = false;
            self.last_toggle_sec = Some(now_sec);
            return MusicAction::Resume;
        }

        self.death_resume_at_sec = None;

        let cooldown_elapsed = self
            .last_toggle_sec
            .is_none_or(|last| (now_sec - last) >= f64::from(self.cooldown_sec));

        if !is_death_fast_path && !cooldown_elapsed {
            return MusicAction::None;
        }

        self.music_paused_desired = desired;
        self.last_toggle_sec = Some(now_sec);

        if desired {
            MusicAction::Pause
        } else {
            MusicAction::Resume
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn det(state: GameState, timer_sec: Option<u32>) -> RawDetection {
        RawDetection { state, timer_sec }
    }

    #[test]
    fn single_bad_frame_is_ignored_by_debounce() {
        let mut sm = StateMachine::new(2, 1.0, 3);

        // Confirm BuyPhase (playing)
        assert_eq!(sm.update(det(GameState::BuyPhase, Some(20)), 0.0), MusicAction::None);
        assert_eq!(sm.update(det(GameState::BuyPhase, Some(20)), 0.25), MusicAction::None);
        assert_eq!(sm.current_state(), GameState::BuyPhase);
        assert!(!sm.is_music_paused_desired());

        // Single spurious LiveAlive frame is ignored
        assert_eq!(sm.update(det(GameState::LiveAlive, Some(100)), 0.50), MusicAction::None);
        assert_eq!(sm.current_state(), GameState::BuyPhase);
        assert!(!sm.is_music_paused_desired());

        // Returning to BuyPhase clears pending confirmation
        assert_eq!(sm.update(det(GameState::BuyPhase, Some(19)), 0.75), MusicAction::None);
        assert_eq!(sm.update(det(GameState::LiveAlive, Some(99)), 1.00), MusicAction::None);
        assert_eq!(sm.current_state(), GameState::BuyPhase);

        // Second consecutive LiveAlive frame confirms and pauses
        assert_eq!(sm.update(det(GameState::LiveAlive, Some(99)), 1.25), MusicAction::Pause);
        assert_eq!(sm.current_state(), GameState::LiveAlive);
        assert!(sm.is_music_paused_desired());
    }

    #[test]
    fn buy_phase_pre_pause_triggers_at_3_seconds() {
        let mut sm = StateMachine::new(2, 1.0, 3);

        // Confirm BuyPhase with timer > 3
        assert_eq!(sm.update(det(GameState::BuyPhase, Some(10)), 0.0), MusicAction::None);
        assert_eq!(sm.update(det(GameState::BuyPhase, Some(5)), 0.25), MusicAction::None);
        assert!(!sm.is_music_paused_desired());

        // Reaching timer == 3 while confirmed in BuyPhase pauses immediately
        assert_eq!(sm.update(det(GameState::BuyPhase, Some(3)), 2.25), MusicAction::Pause);
        assert_eq!(sm.current_state(), GameState::BuyPhase);
        assert!(sm.is_music_paused_desired());

        // Entering BuyPhase already at timer <= 3 pauses on confirmation frame
        let mut sm2 = StateMachine::new(2, 1.0, 3);
        assert_eq!(sm2.update(det(GameState::BuyPhase, Some(2)), 0.0), MusicAction::None);
        assert_eq!(sm2.update(det(GameState::BuyPhase, Some(2)), 0.25), MusicAction::Pause);
        assert_eq!(sm2.current_state(), GameState::BuyPhase);
        assert!(sm2.is_music_paused_desired());
    }

    #[test]
    fn buy_phase_pre_pause_stays_latched_when_timer_temporarily_none() {
        let mut sm = StateMachine::new(2, 1.0, 3);

        // Confirm BuyPhase and pre-pause at 3s
        assert_eq!(sm.update(det(GameState::BuyPhase, Some(5)), 0.0), MusicAction::None);
        assert_eq!(sm.update(det(GameState::BuyPhase, Some(4)), 0.25), MusicAction::None);
        assert_eq!(sm.update(det(GameState::BuyPhase, Some(3)), 2.0), MusicAction::Pause);
        assert!(sm.is_music_paused_desired());

        // Timer briefly becomes unreadable (e.g. bright sky behind 0:01) -> stays paused
        assert_eq!(sm.update(det(GameState::BuyPhase, None), 4.0), MusicAction::None);
        assert!(sm.is_music_paused_desired());

        // If timer jumps back above pre_pause_sec (e.g. next round 0:29), it resumes
        assert_eq!(sm.update(det(GameState::BuyPhase, Some(29)), 6.0), MusicAction::Resume);
        assert!(!sm.is_music_paused_desired());
    }

    #[test]
    fn menu_overlay_and_unfocused_hold_never_toggle_music() {
        let mut sm = StateMachine::new(2, 1.0, 3);

        // Pause in LiveAlive
        assert_eq!(sm.update(det(GameState::LiveAlive, Some(90)), 0.0), MusicAction::None);
        assert_eq!(sm.update(det(GameState::LiveAlive, Some(90)), 0.25), MusicAction::Pause);
        assert!(sm.is_music_paused_desired());

        // MenuOverlay and Unknown hold paused state and don't change confirmed state
        assert_eq!(sm.update(det(GameState::MenuOverlay, None), 1.0), MusicAction::None);
        assert_eq!(sm.update(det(GameState::MenuOverlay, None), 1.25), MusicAction::None);
        assert_eq!(sm.update(det(GameState::Unknown, None), 1.5), MusicAction::None);
        assert_eq!(sm.update(det(GameState::Unknown, None), 1.75), MusicAction::None);
        assert_eq!(sm.current_state(), GameState::LiveAlive);
        assert!(sm.is_music_paused_desired());

        // Pending frame before alt-tab is cleared by on_unfocused_hold
        assert_eq!(sm.update(det(GameState::RoundEnd, None), 2.0), MusicAction::None);
        sm.on_unfocused_hold();
        assert_eq!(sm.current_state(), GameState::LiveAlive);
        assert!(sm.is_music_paused_desired());
        // Single RoundEnd after refocus must not combine with pre-alt-tab frame
        assert_eq!(sm.update(det(GameState::RoundEnd, None), 5.0), MusicAction::None);
        assert_eq!(sm.current_state(), GameState::LiveAlive);
        assert!(sm.is_music_paused_desired());

        // While playing in BuyPhase, MenuOverlay/Unknown/unfocused hold stay playing
        let mut sm_playing = StateMachine::new(2, 1.0, 3);
        assert_eq!(sm_playing.update(det(GameState::BuyPhase, Some(20)), 0.0), MusicAction::None);
        assert_eq!(sm_playing.update(det(GameState::BuyPhase, Some(20)), 0.25), MusicAction::None);
        assert_eq!(sm_playing.update(det(GameState::MenuOverlay, None), 0.5), MusicAction::None);
        assert_eq!(sm_playing.update(det(GameState::Unknown, None), 0.75), MusicAction::None);
        sm_playing.on_unfocused_hold();
        assert_eq!(sm_playing.current_state(), GameState::BuyPhase);
        assert!(!sm_playing.is_music_paused_desired());
    }

    #[test]
    fn death_bypasses_cooldown_for_fast_resume() {
        let mut sm = StateMachine::new(2, 1.0, 3);

        // Pause at t = 10.0
        assert_eq!(sm.update(det(GameState::LiveAlive, Some(99)), 9.75), MusicAction::None);
        assert_eq!(sm.update(det(GameState::LiveAlive, Some(99)), 10.0), MusicAction::Pause);
        assert!(sm.is_music_paused_desired());

        // Die within 1.0s cooldown (t = 10.25, 10.50) -> fast-path bypasses cooldown
        assert_eq!(sm.update(det(GameState::LiveDead, Some(98)), 10.25), MusicAction::None);
        assert_eq!(sm.update(det(GameState::LiveDead, Some(98)), 10.50), MusicAction::Resume);
        assert_eq!(sm.current_state(), GameState::LiveDead);
        assert!(!sm.is_music_paused_desired());

        // Also works for SpikePlantedAlive -> SpikePlantedDead
        let mut sm_spike = StateMachine::new(2, 1.0, 3);
        assert_eq!(
            sm_spike.update(det(GameState::SpikePlantedAlive, None), 20.0),
            MusicAction::None
        );
        assert_eq!(
            sm_spike.update(det(GameState::SpikePlantedAlive, None), 20.25),
            MusicAction::Pause
        );
        assert_eq!(
            sm_spike.update(det(GameState::SpikePlantedDead, None), 20.50),
            MusicAction::None
        );
        assert_eq!(
            sm_spike.update(det(GameState::SpikePlantedDead, None), 20.75),
            MusicAction::Resume
        );
        assert_eq!(sm_spike.current_state(), GameState::SpikePlantedDead);
        assert!(!sm_spike.is_music_paused_desired());
    }

    #[test]
    fn sage_or_clove_resurrection_re_pauses_music() {
        let mut sm = StateMachine::new(2, 1.0, 3);

        // Alive (paused) -> Dead (resumed)
        assert_eq!(sm.update(det(GameState::LiveAlive, Some(60)), 0.0), MusicAction::None);
        assert_eq!(sm.update(det(GameState::LiveAlive, Some(60)), 0.25), MusicAction::Pause);
        assert_eq!(sm.update(det(GameState::LiveDead, Some(59)), 1.0), MusicAction::None);
        assert_eq!(sm.update(det(GameState::LiveDead, Some(59)), 1.25), MusicAction::Resume);
        assert!(!sm.is_music_paused_desired());

        // Resurrected within cooldown -> waits until cooldown elapses
        assert_eq!(sm.update(det(GameState::LiveAlive, Some(58)), 1.50), MusicAction::None);
        assert_eq!(sm.update(det(GameState::LiveAlive, Some(58)), 1.75), MusicAction::None);
        assert_eq!(sm.current_state(), GameState::LiveAlive);
        assert!(!sm.is_music_paused_desired());

        // After cooldown (t = 2.25 >= 1.25 + 1.0) -> re-pauses
        assert_eq!(sm.update(det(GameState::LiveAlive, Some(57)), 2.25), MusicAction::Pause);
        assert!(sm.is_music_paused_desired());
    }

    #[test]
    fn gate_inactive_resumes_only_if_paused() {
        let mut sm = StateMachine::new(2, 1.0, 3);

        // When not paused, gate inactive returns None
        assert_eq!(sm.on_gate_inactive(1.0), MusicAction::None);
        assert_eq!(sm.current_state(), GameState::Inactive);
        assert!(!sm.is_music_paused_desired());

        // Pause in LiveAlive, then leave gate
        assert_eq!(sm.update(det(GameState::LiveAlive, Some(80)), 2.0), MusicAction::None);
        assert_eq!(sm.update(det(GameState::LiveAlive, Some(80)), 2.25), MusicAction::Pause);
        assert!(sm.is_music_paused_desired());

        assert_eq!(sm.on_gate_inactive(2.5), MusicAction::Resume);
        assert_eq!(sm.current_state(), GameState::Inactive);
        assert!(!sm.is_music_paused_desired());

        // Calling again returns None
        assert_eq!(sm.on_gate_inactive(3.0), MusicAction::None);
    }

    #[test]
    fn buy_phase_ignores_live_alive_while_countdown_timer_still_running() {
        let mut sm = StateMachine::new(2, 1.0, 3);

        // Confirm BuyPhase at 12s
        assert_eq!(sm.update(det(GameState::BuyPhase, Some(12)), 0.0), MusicAction::None);
        assert_eq!(sm.update(det(GameState::BuyPhase, Some(12)), 0.25), MusicAction::None);
        assert_eq!(sm.current_state(), GameState::BuyPhase);
        assert!(!sm.is_music_paused_desired());

        // BUY PHASE banner fades out while countdown timer is still running -> treated as BuyPhase
        assert_eq!(sm.update(det(GameState::LiveAlive, Some(11)), 1.0), MusicAction::None);
        assert_eq!(sm.update(det(GameState::LiveAlive, Some(10)), 2.0), MusicAction::None);
        assert_eq!(sm.current_state(), GameState::BuyPhase);
        assert!(!sm.is_music_paused_desired());

        // Reaches pre_pause_sec (3s) while still misclassified as LiveAlive -> pauses right on schedule
        assert_eq!(sm.update(det(GameState::LiveAlive, Some(3)), 9.0), MusicAction::Pause);
        assert_eq!(sm.current_state(), GameState::BuyPhase);
        assert!(sm.is_music_paused_desired());

        // Round starts (clock jumps up to 99s) -> cleanly transitions to LiveAlive
        assert_eq!(sm.update(det(GameState::LiveAlive, Some(99)), 12.0), MusicAction::None);
        assert_eq!(sm.update(det(GameState::LiveAlive, Some(99)), 12.25), MusicAction::None);
        assert_eq!(sm.current_state(), GameState::LiveAlive);
        assert!(sm.is_music_paused_desired());
    }

    #[test]
    fn round_end_ignores_celebration_live_alive_flicker_at_low_timer() {
        let mut sm = StateMachine::new(2, 1.0, 3);

        // Confirm RoundEnd
        assert_eq!(sm.update(det(GameState::RoundEnd, None), 0.0), MusicAction::None);
        assert_eq!(sm.update(det(GameState::RoundEnd, None), 0.25), MusicAction::None);
        assert_eq!(sm.current_state(), GameState::RoundEnd);
        assert!(!sm.is_music_paused_desired());

        // Post-round celebration LiveAlive flicker with low or missing timer is ignored
        assert_eq!(sm.update(det(GameState::LiveAlive, Some(2)), 0.5), MusicAction::None);
        assert_eq!(sm.update(det(GameState::LiveAlive, Some(2)), 0.75), MusicAction::None);
        assert_eq!(sm.update(det(GameState::LiveAlive, None), 1.0), MusicAction::None);
        assert_eq!(sm.update(det(GameState::LiveAlive, None), 1.25), MusicAction::None);
        assert_eq!(sm.current_state(), GameState::RoundEnd);
        assert!(!sm.is_music_paused_desired());
    }

    #[test]
    fn alt_tab_during_buy_phase_auto_pauses_when_countdown_expires() {
        let mut sm = StateMachine::new(2, 1.0, 3);

        // Confirm BuyPhase at t=10.0 with timer=12 (pre_pause deadline = 10.0 + (12 - 3) = 19.0)
        assert_eq!(sm.update(det(GameState::BuyPhase, Some(12)), 9.75), MusicAction::None);
        assert_eq!(sm.update(det(GameState::BuyPhase, Some(12)), 10.0), MusicAction::None);
        assert_eq!(sm.current_state(), GameState::BuyPhase);
        assert!(!sm.is_music_paused_desired());

        // Alt-tabbed before deadline -> holds
        assert_eq!(sm.poll_unfocused_hold(15.0), MusicAction::None);
        assert!(!sm.is_music_paused_desired());

        // At deadline -> auto-pauses
        assert_eq!(sm.poll_unfocused_hold(19.0), MusicAction::Pause);
        assert!(sm.is_music_paused_desired());

        // Subsequent polls do not re-trigger
        assert_eq!(sm.poll_unfocused_hold(20.0), MusicAction::None);
    }

    #[test]
    fn alt_tab_while_dead_or_live_still_holds_without_toggling() {
        let mut sm = StateMachine::new(2, 1.0, 3);

        // Confirm LiveAlive (paused)
        assert_eq!(sm.update(det(GameState::LiveAlive, Some(80)), 0.0), MusicAction::None);
        assert_eq!(sm.update(det(GameState::LiveAlive, Some(80)), 0.25), MusicAction::Pause);
        assert!(sm.is_music_paused_desired());
        assert_eq!(sm.poll_unfocused_hold(10.0), MusicAction::None);
        assert!(sm.is_music_paused_desired());

        // Confirm LiveDead (playing)
        assert_eq!(sm.update(det(GameState::LiveDead, Some(70)), 11.0), MusicAction::None);
        assert_eq!(sm.update(det(GameState::LiveDead, Some(70)), 11.25), MusicAction::Resume);
        assert!(!sm.is_music_paused_desired());
        assert_eq!(sm.poll_unfocused_hold(100.0), MusicAction::None);
        assert!(!sm.is_music_paused_desired());
    }

    #[test]
    fn keep_paused_while_spectating_holds_pause_until_round_end() {
        let mut sm = StateMachine::new(2, 1.0, 3).with_behavior(0.0, true);

        // Confirm LiveAlive -> Pause
        assert_eq!(sm.update(det(GameState::LiveAlive, Some(80)), 0.0), MusicAction::None);
        assert_eq!(sm.update(det(GameState::LiveAlive, Some(80)), 0.25), MusicAction::Pause);
        assert!(sm.is_music_paused_desired());

        // Die -> stays paused while spectating
        assert_eq!(sm.update(det(GameState::LiveDead, Some(70)), 1.0), MusicAction::None);
        assert_eq!(sm.update(det(GameState::LiveDead, Some(70)), 1.25), MusicAction::None);
        assert_eq!(sm.current_state(), GameState::LiveDead);
        assert!(sm.is_music_paused_desired());

        // RoundEnd -> resumes
        assert_eq!(sm.update(det(GameState::RoundEnd, None), 3.0), MusicAction::None);
        assert_eq!(sm.update(det(GameState::RoundEnd, None), 3.25), MusicAction::Resume);
        assert!(!sm.is_music_paused_desired());
    }

    #[test]
    fn death_resume_delay_waits_before_resuming() {
        let mut sm = StateMachine::new(2, 1.0, 3).with_behavior(1.0, false);

        // Confirm LiveAlive -> Pause
        assert_eq!(sm.update(det(GameState::LiveAlive, Some(80)), 0.0), MusicAction::None);
        assert_eq!(sm.update(det(GameState::LiveAlive, Some(80)), 0.25), MusicAction::Pause);
        assert!(sm.is_music_paused_desired());

        // Die at t=2.25 -> schedules resume for t=3.25
        assert_eq!(sm.update(det(GameState::LiveDead, Some(70)), 2.0), MusicAction::None);
        assert_eq!(sm.update(det(GameState::LiveDead, Some(70)), 2.25), MusicAction::None);
        assert!(sm.is_music_paused_desired());

        // Before deadline -> still paused
        assert_eq!(sm.update(det(GameState::LiveDead, Some(69)), 3.0), MusicAction::None);
        assert!(sm.is_music_paused_desired());

        // At/after deadline -> resumes
        assert_eq!(sm.update(det(GameState::LiveDead, Some(69)), 3.25), MusicAction::Resume);
        assert!(!sm.is_music_paused_desired());
    }
}
