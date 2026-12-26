use std::fs;
use std::path::{Path, PathBuf};

use anyhow::Context;
use serde::{Deserialize, Serialize};

use crate::frame::NormRect;

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct HudBoxes {
    pub top_timer: NormRect,
    pub buy_phase_banner: NormRect,
    pub round_end_banner: NormRect,
    pub alive_hud: NormRect,
    pub spectator_banner: NormRect,
    pub scoreboard_overlay: NormRect,
}

impl Default for HudBoxes {
    fn default() -> Self {
        // Calibrated against 4K Insights Capture footage downscaled to 1920x1080.
        Self {
            top_timer: NormRect::new(0.468, 0.015, 0.532, 0.075),
            buy_phase_banner: NormRect::new(0.415, 0.115, 0.585, 0.270),
            round_end_banner: NormRect::new(0.360, 0.115, 0.640, 0.280),
            alive_hud: NormRect::new(0.280, 0.893, 0.720, 0.998),
            // Bottom-left teammate portrait + "< [mouse] > SWITCH PLAYER" card.
            spectator_banner: NormRect::new(0.012, 0.725, 0.160, 0.820),
            scoreboard_overlay: NormRect::new(0.295, 0.296, 0.705, 0.708),
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum PauseStyle {
    #[default]
    Pause,
    Duck,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct AppConfig {
    pub poll_hz: f32,
    pub debounce_frames: u32,
    pub cooldown_sec: f32,
    pub pre_pause_buy_phase_sec: u32,
    pub only_when_focused: bool,
    #[serde(default)]
    pub pause_style: PauseStyle,
    #[serde(default = "default_duck_volume_pct")]
    pub duck_volume_pct: u8,
    #[serde(default)]
    pub death_resume_delay_sec: f32,
    #[serde(default)]
    pub keep_paused_while_spectating: bool,
    #[serde(default)]
    pub toggle_hotkey: String,
    #[serde(default)]
    pub benchmark_logging: bool,
    pub allowed_queues: Vec<String>,
    pub preferred_media_apps: Vec<String>,
    pub ignored_media_apps: Vec<String>,
    pub hud_boxes: HudBoxes,
}

fn default_duck_volume_pct() -> u8 {
    15
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            poll_hz: 4.0,
            debounce_frames: 2,
            cooldown_sec: 1.0,
            pre_pause_buy_phase_sec: 3,
            only_when_focused: true,
            pause_style: PauseStyle::Pause,
            duck_volume_pct: default_duck_volume_pct(),
            death_resume_delay_sec: 0.0,
            keep_paused_while_spectating: false,
            toggle_hotkey: String::new(),
            benchmark_logging: false,
            allowed_queues: vec![
                "competitive".to_string(),
                "swiftplay".to_string(),
                "unrated".to_string(),
                "premier".to_string(),
                "spikerush".to_string(),
                "custom".to_string(),
            ],
            preferred_media_apps: vec!["prism".to_string()],
            ignored_media_apps: Vec::new(),
            hud_boxes: HudBoxes::default(),
        }
    }
}

impl AppConfig {
    pub fn is_queue_allowed(&self, queue_id: &str) -> bool {
        let trimmed = queue_id.trim();
        if trimmed.is_empty() {
            return false;
        }
        self.allowed_queues
            .iter()
            .any(|allowed| allowed.eq_ignore_ascii_case(trimmed))
    }

    pub fn set_queue_allowed(&mut self, queue_id: &str, allowed: bool) {
        if allowed {
            if !self.is_queue_allowed(queue_id) {
                self.allowed_queues.push(queue_id.to_string());
            }
        } else {
            self.allowed_queues
                .retain(|q| !q.eq_ignore_ascii_case(queue_id.trim()));
        }
    }

    pub fn save(&self, path: &Path) -> anyhow::Result<()> {
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            fs::create_dir_all(parent).with_context(|| {
                format!("failed to create config directory {}", parent.display())
            })?;
        }
        let json =
            serde_json::to_string_pretty(self).context("failed to serialize config")?;
        fs::write(path, json)
            .with_context(|| format!("failed to write config to {}", path.display()))?;
        Ok(())
    }

    pub fn load_or_create(path: &Path) -> anyhow::Result<Self> {
        if path.exists() {
            let contents = fs::read_to_string(path)
                .with_context(|| format!("failed to read config from {}", path.display()))?;
            let config: Self = serde_json::from_str(&contents)
                .with_context(|| format!("failed to parse config JSON at {}", path.display()))?;
            return Ok(config);
        }

        let config = Self::default();
        config.save(path)?;
        Ok(config)
    }
}

pub fn default_config_path() -> PathBuf {
    let base = std::env::var_os("APPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    base.join("ValMusicPauser").join("config.json")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn default_config_allows_ranked_and_swiftplay_but_blocks_tdm_and_dm() {
        let cfg = AppConfig::default();
        assert!(cfg.is_queue_allowed("competitive"));
        assert!(cfg.is_queue_allowed("COMPETITIVE"));
        assert!(cfg.is_queue_allowed("swiftplay"));
        assert!(cfg.is_queue_allowed("unrated"));
        assert!(cfg.is_queue_allowed("premier"));
        assert!(cfg.is_queue_allowed("spikerush"));
        assert!(cfg.is_queue_allowed("custom"));
        assert!(!cfg.is_queue_allowed("hurm"));
        assert!(!cfg.is_queue_allowed("deathmatch"));
        assert!(!cfg.is_queue_allowed(""));
        assert!(!cfg.is_queue_allowed("   "));
        assert_eq!(cfg.preferred_media_apps, vec!["prism".to_string()]);
        assert_eq!(cfg.pre_pause_buy_phase_sec, 3);
    }

    #[test]
    fn config_roundtrips_json_on_disk() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "val_music_config_test_{}_{}",
            std::process::id(),
            nanos
        ));
        let path = dir.join("config.json");

        let created = AppConfig::load_or_create(&path).expect("should create default config");
        assert!(path.exists());
        let loaded = AppConfig::load_or_create(&path).expect("should reload existing config");
        assert_eq!(created, loaded);
        assert_eq!(created, AppConfig::default());

        let _ = fs::remove_dir_all(&dir);
    }
}
