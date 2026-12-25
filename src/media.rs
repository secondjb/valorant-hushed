use std::collections::HashMap;

use windows::Media::Control::{
    GlobalSystemMediaTransportControlsSession, GlobalSystemMediaTransportControlsSessionManager,
    GlobalSystemMediaTransportControlsSessionPlaybackStatus,
};

use crate::audio::{duck_sessions, restore_sessions, SavedVolume};
use crate::config::PauseStyle;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MediaSessionSnapshot {
    pub app_id: String,
    pub is_playing: bool,
}

pub trait MediaController: Send {
    fn pause(&mut self) -> anyhow::Result<bool>;
    fn resume_if_we_paused(&mut self) -> anyhow::Result<bool>;
    fn has_paused_sessions(&self) -> bool;
    fn reconfigure(
        &mut self,
        _pause_style: PauseStyle,
        _duck_volume_pct: u8,
        _preferred_media_apps: Vec<String>,
        _ignored_media_apps: Vec<String>,
    ) {
    }
}

/// Lists currently open Windows GSMTC media sessions (safe to call from tray UI).
pub fn list_media_sessions() -> Vec<MediaSessionSnapshot> {
    enumerate_live_sessions()
        .map(|list| list.into_iter().map(|(_, snap)| snap).collect())
        .unwrap_or_default()
}

fn matches_any(app_id: &str, patterns: &[String]) -> bool {
    let lower_id = app_id.to_ascii_lowercase();
    patterns.iter().any(|pattern| {
        let trimmed = pattern.trim();
        !trimmed.is_empty() && lower_id.contains(&trimmed.to_ascii_lowercase())
    })
}

pub fn select_sessions_to_pause(
    sessions: &[MediaSessionSnapshot],
    preferred: &[String],
    ignored: &[String],
) -> Vec<String> {
    let preferred_playing: Vec<String> = sessions
        .iter()
        .filter(|s| s.is_playing && matches_any(&s.app_id, preferred))
        .map(|s| s.app_id.clone())
        .collect();

    if !preferred_playing.is_empty() {
        return preferred_playing;
    }

    sessions
        .iter()
        .filter(|s| s.is_playing && !matches_any(&s.app_id, ignored))
        .map(|s| s.app_id.clone())
        .collect()
}

pub fn select_sessions_to_resume(
    live_sessions: &[MediaSessionSnapshot],
    tracked_paused_ids: &[String],
) -> Vec<String> {
    live_sessions
        .iter()
        .filter(|s| !s.is_playing && tracked_paused_ids.iter().any(|id| id == &s.app_id))
        .map(|s| s.app_id.clone())
        .collect()
}

fn enumerate_live_sessions() -> anyhow::Result<
    Vec<(
        GlobalSystemMediaTransportControlsSession,
        MediaSessionSnapshot,
    )>,
> {
    let manager = GlobalSystemMediaTransportControlsSessionManager::RequestAsync()?.get()?;
    let sessions = manager.GetSessions()?;
    let count = sessions.Size()?;
    let mut out = Vec::with_capacity(count as usize);

    for i in 0..count {
        let Ok(session) = sessions.GetAt(i) else {
            continue;
        };
        let Ok(app_id) = session.SourceAppUserModelId() else {
            continue;
        };
        let Ok(playback_info) = session.GetPlaybackInfo() else {
            continue;
        };
        let Ok(status) = playback_info.PlaybackStatus() else {
            continue;
        };
        let is_playing = status == GlobalSystemMediaTransportControlsSessionPlaybackStatus::Playing;
        out.push((
            session,
            MediaSessionSnapshot {
                app_id: app_id.to_string_lossy(),
                is_playing,
            },
        ));
    }

    Ok(out)
}

pub struct GsmtcController {
    preferred_media_apps: Vec<String>,
    ignored_media_apps: Vec<String>,
    pause_style: PauseStyle,
    duck_volume_pct: u8,
    paused_session_ids: Vec<String>,
    ducked_volumes: HashMap<u32, SavedVolume>,
}

impl GsmtcController {
    pub fn new(preferred_media_apps: Vec<String>, ignored_media_apps: Vec<String>) -> Self {
        Self {
            preferred_media_apps,
            ignored_media_apps,
            pause_style: PauseStyle::Pause,
            duck_volume_pct: 15,
            paused_session_ids: Vec::new(),
            ducked_volumes: HashMap::new(),
        }
    }

    pub fn with_style(mut self, pause_style: PauseStyle, duck_volume_pct: u8) -> Self {
        self.pause_style = pause_style;
        self.duck_volume_pct = duck_volume_pct.min(100);
        self
    }

    fn take_resume_targets(&mut self, live_snapshots: &[MediaSessionSnapshot]) -> Vec<String> {
        let targets = select_sessions_to_resume(live_snapshots, &self.paused_session_ids);
        self.paused_session_ids.clear();
        targets
    }
}

impl MediaController for GsmtcController {
    fn pause(&mut self) -> anyhow::Result<bool> {
        let live = enumerate_live_sessions()?;
        let snapshots: Vec<MediaSessionSnapshot> =
            live.iter().map(|(_, snap)| snap.clone()).collect();
        let targets = select_sessions_to_pause(
            &snapshots,
            &self.preferred_media_apps,
            &self.ignored_media_apps,
        );
        if targets.is_empty() {
            return Ok(false);
        }

        if self.pause_style == PauseStyle::Duck {
            let saved = duck_sessions(&targets, self.duck_volume_pct)?;
            if !saved.is_empty() {
                for (pid, vol) in saved {
                    self.ducked_volumes.entry(pid).or_insert(vol);
                }
                return Ok(true);
            }
            return Ok(false);
        }

        let mut paused_any = false;
        for (session, snap) in live {
            if !snap.is_playing || !targets.iter().any(|id| id == &snap.app_id) {
                continue;
            }
            if let Ok(op) = session.TryPauseAsync() {
                if matches!(op.get(), Ok(true)) {
                    if !self.paused_session_ids.iter().any(|id| id == &snap.app_id) {
                        self.paused_session_ids.push(snap.app_id);
                    }
                    paused_any = true;
                }
            }
        }

        Ok(paused_any)
    }

    fn resume_if_we_paused(&mut self) -> anyhow::Result<bool> {
        let mut resumed_any = false;

        if !self.ducked_volumes.is_empty() {
            let saved = std::mem::take(&mut self.ducked_volumes);
            let _ = restore_sessions(&saved);
            resumed_any = true;
        }

        if self.paused_session_ids.is_empty() {
            return Ok(resumed_any);
        }

        let live = enumerate_live_sessions()?;
        let snapshots: Vec<MediaSessionSnapshot> =
            live.iter().map(|(_, snap)| snap.clone()).collect();
        let targets = self.take_resume_targets(&snapshots);
        if targets.is_empty() {
            return Ok(resumed_any);
        }

        for (session, snap) in live {
            if snap.is_playing || !targets.iter().any(|id| id == &snap.app_id) {
                continue;
            }
            if let Ok(op) = session.TryPlayAsync() {
                if matches!(op.get(), Ok(true)) {
                    resumed_any = true;
                }
            }
        }

        Ok(resumed_any)
    }

    fn has_paused_sessions(&self) -> bool {
        !self.paused_session_ids.is_empty() || !self.ducked_volumes.is_empty()
    }

    fn reconfigure(
        &mut self,
        pause_style: PauseStyle,
        duck_volume_pct: u8,
        preferred_media_apps: Vec<String>,
        ignored_media_apps: Vec<String>,
    ) {
        self.pause_style = pause_style;
        self.duck_volume_pct = duck_volume_pct.min(100);
        self.preferred_media_apps = preferred_media_apps;
        self.ignored_media_apps = ignored_media_apps;
    }
}

#[derive(Debug, Default)]
pub struct MockMediaController {
    pub actions: Vec<bool>,
    paused: bool,
}

impl MockMediaController {
    pub fn new() -> Self {
        Self::default()
    }
}

impl MediaController for MockMediaController {
    fn pause(&mut self) -> anyhow::Result<bool> {
        self.paused = true;
        self.actions.push(true);
        Ok(true)
    }

    fn resume_if_we_paused(&mut self) -> anyhow::Result<bool> {
        if !self.paused {
            return Ok(false);
        }
        self.paused = false;
        self.actions.push(false);
        Ok(true)
    }

    fn has_paused_sessions(&self) -> bool {
        self.paused
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snap(app_id: &str, is_playing: bool) -> MediaSessionSnapshot {
        MediaSessionSnapshot {
            app_id: app_id.to_string(),
            is_playing,
        }
    }

    #[test]
    fn prefers_prism_over_other_playing_sessions() {
        let sessions = vec![
            snap("com.prism.MusicPlayer", true),
            snap("Chrome.exe", true),
            snap("Spotify.exe", true),
        ];
        let selected = select_sessions_to_pause(&sessions, &["prism".to_string()], &[]);
        assert_eq!(selected, vec!["com.prism.MusicPlayer".to_string()]);
    }

    #[test]
    fn falls_back_to_other_playing_sessions_when_prism_closed_or_paused() {
        let sessions = vec![
            snap("com.prism.MusicPlayer", false),
            snap("Spotify.exe", true),
            snap("VLC.exe", true),
        ];
        let selected = select_sessions_to_pause(
            &sessions,
            &["prism".to_string()],
            &["vlc".to_string()],
        );
        assert_eq!(selected, vec!["Spotify.exe".to_string()]);

        // Prism closed completely -> still falls back to non-ignored playing sessions.
        let without_prism = vec![snap("Spotify.exe", true), snap("VLC.exe", true)];
        let selected_closed = select_sessions_to_pause(
            &without_prism,
            &["prism".to_string()],
            &["vlc".to_string()],
        );
        assert_eq!(selected_closed, vec!["Spotify.exe".to_string()]);
    }

    #[test]
    fn returns_empty_when_user_manually_paused_all_sessions() {
        let sessions = vec![
            snap("com.prism.MusicPlayer", false),
            snap("Chrome.exe", false),
        ];
        let selected = select_sessions_to_pause(&sessions, &["prism".to_string()], &[]);
        assert!(selected.is_empty());
    }

    #[test]
    fn resume_only_targets_tracked_ids_and_clears_if_app_closed() {
        let mut controller = GsmtcController::new(vec!["prism".to_string()], vec![]);
        controller
            .paused_session_ids
            .push("com.prism.MusicPlayer".to_string());
        assert!(controller.has_paused_sessions());

        // Prism closed; an unrelated paused Chrome tab is present -> must NOT unpause Chrome,
        // and must clear tracked paused_session_ids.
        let live_after_close = vec![snap("Chrome.exe", false), snap("Spotify.exe", true)];
        let targets = controller.take_resume_targets(&live_after_close);
        assert!(targets.is_empty());
        assert!(!controller.has_paused_sessions());

        // Tracked session still open & paused alongside unrelated paused session -> only Prism.
        controller
            .paused_session_ids
            .push("com.prism.MusicPlayer".to_string());
        let live_with_prism = vec![
            snap("com.prism.MusicPlayer", false),
            snap("Chrome.exe", false),
        ];
        let targets_with_prism = controller.take_resume_targets(&live_with_prism);
        assert_eq!(
            targets_with_prism,
            vec!["com.prism.MusicPlayer".to_string()]
        );
        assert!(!controller.has_paused_sessions());

        // Tracked session manually resumed already -> must NOT be returned.
        let live_already_playing = vec![snap("com.prism.MusicPlayer", true)];
        assert!(select_sessions_to_resume(
            &live_already_playing,
            &["com.prism.MusicPlayer".to_string()],
        )
        .is_empty());
    }
}
