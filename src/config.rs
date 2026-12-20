use std::fs;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub server_url: String,
    pub length_minutes: f64,
    pub backfill_hours: f64,
    pub poll_interval_seconds: u64,
    pub presence_timeout_seconds: f64,
    pub min_active_seconds: f64,
    pub enable_lid_events: bool,
    pub appearance: String,
    pub presets: Vec<String>,
    pub keymap_overrides: Option<String>,
    pub seen_events_path: Option<PathBuf>,
    pub snooze_file_path: Option<PathBuf>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            server_url: "http://127.0.0.1:5600".into(),
            length_minutes: 5.0,
            backfill_hours: 24.0,
            poll_interval_seconds: 3,
            presence_timeout_seconds: 300.0,
            min_active_seconds: 0.0,
            enable_lid_events: true,
            appearance: "dark".into(),
            presets: vec![
                "吃饭".into(),
                "休息".into(),
                "外出".into(),
                "运动".into(),
                "开会".into(),
            ],
            keymap_overrides: None,
            seen_events_path: None,
            snooze_file_path: None,
        }
    }
}

impl Config {
    pub fn config_path() -> PathBuf {
        if let Ok(p) = std::env::var("AW_AFK_PROMPT_CONFIG") {
            return PathBuf::from(p);
        }
        dirs::config_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join("aw-afk-prompt")
            .join("config.toml")
    }

    pub fn load() -> Self {
        let path = Self::config_path();
        match fs::read_to_string(&path) {
            Ok(content) => match toml::from_str::<Config>(&content) {
                Ok(cfg) => cfg,
                Err(e) => {
                    eprintln!(
                        "Warning: failed to parse {}: {e}; using defaults",
                        path.display()
                    );
                    Self::default()
                }
            },
            Err(_) => Self::default(),
        }
    }

    /// Reuses existing aw-watcher-afk-prompt seen_events.json by default for seamless migration.
    pub fn resolved_seen_path(&self) -> PathBuf {
        if let Some(p) = &self.seen_events_path {
            return p.clone();
        }
        dirs::config_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join("aw-watcher-afk-prompt")
            .join("seen_events.json")
    }

    pub fn resolved_snooze_path(&self) -> PathBuf {
        if let Some(p) = &self.snooze_file_path {
            return p.clone();
        }
        dirs::cache_dir()
            .unwrap_or_else(|| PathBuf::from("/tmp"))
            .join("aw-afk-prompt")
            .join("snooze_until")
    }

    pub fn resolved_ui_lock_path(&self) -> PathBuf {
        dirs::runtime_dir()
            .or_else(dirs::cache_dir)
            .unwrap_or_else(|| PathBuf::from("/tmp"))
            .join("aw-afk-prompt-ui.lock")
    }
}
