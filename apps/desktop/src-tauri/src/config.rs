//! A tiny persisted settings file (`<app_data_dir>/config.json`) for the
//! push-to-talk shortcut and the selected microphone. Deliberately minimal —
//! this is not a general settings store.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::hotkeys::DEFAULT_SHORTCUT;

#[derive(Serialize, Deserialize, Clone)]
#[serde(default)]
pub struct AppConfig {
    pub hotkey: String,
    /// Name of the chosen input device. `None` follows the Windows default
    /// microphone. A saved name that is no longer connected also falls back
    /// to the default (see `audio::open_input_device`).
    pub input_device: Option<String>,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            hotkey: DEFAULT_SHORTCUT.to_string(),
            input_device: None,
        }
    }
}

fn config_path(app_data_dir: &Path) -> PathBuf {
    app_data_dir.join("config.json")
}

pub fn load(app_data_dir: &Path) -> AppConfig {
    let path = config_path(app_data_dir);
    std::fs::read_to_string(&path)
        .ok()
        .and_then(|contents| serde_json::from_str(&contents).ok())
        .unwrap_or_default()
}

pub fn save(app_data_dir: &Path, config: &AppConfig) -> std::io::Result<()> {
    std::fs::create_dir_all(app_data_dir)?;
    let contents = serde_json::to_string_pretty(config).unwrap_or_default();
    std::fs::write(config_path(app_data_dir), contents)
}

/// Loads the current settings, applies `change`, and saves them, so updating
/// one setting never resets the others.
pub fn update(app_data_dir: &Path, change: impl FnOnce(&mut AppConfig)) -> std::io::Result<()> {
    let mut config = load(app_data_dir);
    change(&mut config);
    save(app_data_dir, &config)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn older_config_without_input_device_still_loads() {
        let config: AppConfig = serde_json::from_str(r#"{"hotkey":"F8"}"#).unwrap();
        assert_eq!(config.hotkey, "F8");
        assert_eq!(config.input_device, None);
    }

    #[test]
    fn update_keeps_other_settings() {
        let dir = std::env::temp_dir().join(format!("ovf-config-test-{}", std::process::id()));
        save(
            &dir,
            &AppConfig {
                hotkey: "F8".into(),
                input_device: Some("USB Mic".into()),
            },
        )
        .unwrap();
        update(&dir, |config| config.hotkey = "Ctrl+Space".into()).unwrap();
        let config = load(&dir);
        assert_eq!(config.hotkey, "Ctrl+Space");
        assert_eq!(config.input_device.as_deref(), Some("USB Mic"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
