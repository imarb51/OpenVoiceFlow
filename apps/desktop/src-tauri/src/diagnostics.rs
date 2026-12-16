//! Health checks and the "Copy diagnostics" report.
//!
//! A fresh install can fail for reasons the app used to hide: no microphone,
//! a missing speech model, no AI provider, or a blocked application scan.
//! `health_checks` reports each of these with a plain-language fix, and the
//! Settings "Setup" tab shows them. `report` builds a text summary a user can
//! paste into a bug report; it never includes transcripts or API keys.

use serde::Serialize;
use tauri::{AppHandle, Manager};

use crate::ai_config::{self, AiProvider};
use crate::engine::catalog::AppCatalogHandle;

/// Log file name (without `.log`) inside the app log directory.
pub const LOG_FILE_STEM: &str = "openvoiceflow";
const REPORT_LOG_LINES: usize = 80;

#[derive(Serialize, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(rename_all = "snake_case")]
pub enum CheckStatus {
    Ok,
    /// Works, but something deserves attention.
    Warning,
    /// The feature will not work until this is fixed.
    Error,
    /// Not known yet (for example, the application scan is still running).
    Pending,
}

#[derive(Serialize, Clone, Debug)]
pub struct HealthCheck {
    pub id: &'static str,
    pub label: &'static str,
    pub status: CheckStatus,
    pub detail: String,
    /// What the user should do, when the status is not `Ok`.
    pub fix: Option<String>,
}

impl HealthCheck {
    fn new(id: &'static str, label: &'static str, status: CheckStatus, detail: String) -> Self {
        Self {
            id,
            label,
            status,
            detail,
            fix: None,
        }
    }
    fn fix(mut self, fix: impl Into<String>) -> Self {
        self.fix = Some(fix.into());
        self
    }
}

pub fn health_checks(app: &AppHandle) -> Vec<HealthCheck> {
    vec![
        microphone_check(app),
        speech_model_check(app),
        provider_check(app),
        catalog_check(app),
    ]
}

/// True when any check reports a blocking error.
pub fn has_errors(checks: &[HealthCheck]) -> bool {
    checks.iter().any(|c| c.status == CheckStatus::Error)
}

fn selected_input_device(app: &AppHandle) -> Option<String> {
    let dir = app.path().app_data_dir().ok()?;
    crate::config::load(&dir).input_device
}

fn microphone_check(app: &AppHandle) -> HealthCheck {
    const LABEL: &str = "Microphone";
    let devices = crate::audio::list_input_devices();
    if devices.is_empty() {
        return HealthCheck::new("microphone", LABEL, CheckStatus::Error, "No microphone was found.".into())
            .fix("Connect a microphone, or check Windows Settings › System › Sound › Input.");
    }
    let default = crate::audio::default_input_device_name();
    match selected_input_device(app) {
        Some(selected) if !devices.contains(&selected) => HealthCheck::new(
            "microphone",
            LABEL,
            CheckStatus::Warning,
            format!(
                "The selected microphone \"{selected}\" is not connected, so the Windows default ({}) is used.",
                default.as_deref().unwrap_or("none")
            ),
        )
        .fix("Choose a connected microphone below."),
        selected => {
            let using = selected.or(default).unwrap_or_else(|| "default input device".into());
            HealthCheck::new(
                "microphone",
                LABEL,
                CheckStatus::Ok,
                format!("Using \"{using}\". Run the microphone test to confirm Windows lets the app hear it."),
            )
        }
    }
}

fn speech_model_check(app: &AppHandle) -> HealthCheck {
    const LABEL: &str = "Speech model";
    let status = crate::speech::model_status(&crate::models_dir(app));
    if status.available {
        HealthCheck::new("speech_model", LABEL, CheckStatus::Ok, "Installed.".into())
    } else {
        HealthCheck::new(
            "speech_model",
            LABEL,
            CheckStatus::Error,
            format!("The speech model is missing or incomplete at {}.", status.path),
        )
        .fix("Use \"Download model\" at the top of Settings, or reinstall OpenVoiceFlow.")
    }
}

fn provider_check(app: &AppHandle) -> HealthCheck {
    const LABEL: &str = "AI provider";
    let config = match ai_config::load(app) {
        Ok(config) => config,
        Err(e) => {
            return HealthCheck::new("ai_provider", LABEL, CheckStatus::Error, format!("Could not read AI settings: {e}"))
                .fix("Open the AI Provider tab and save your provider again.")
        }
    };
    if config.provider == AiProvider::Jev {
        return HealthCheck::new(
            "ai_provider",
            LABEL,
            CheckStatus::Error,
            "No AI provider is chosen, so voice commands cannot run. Dictation still works.".into(),
        )
        .fix("Open the AI Provider tab, choose a provider and model, save, then press Test connection.");
    }
    if config.provider != AiProvider::Ollama {
        match ai_config::has_api_key(config.provider) {
            Ok(true) => {}
            Ok(false) => {
                return HealthCheck::new(
                    "ai_provider",
                    LABEL,
                    CheckStatus::Error,
                    format!("No API key is saved for {}.", config.provider.id()),
                )
                .fix("Open the AI Provider tab, paste your API key, save, then press Test connection.")
            }
            Err(e) => {
                return HealthCheck::new(
                    "ai_provider",
                    LABEL,
                    CheckStatus::Error,
                    format!("Could not read the saved API key: {e}"),
                )
                .fix("Open the AI Provider tab and save your API key again.")
            }
        }
    }
    HealthCheck::new(
        "ai_provider",
        LABEL,
        CheckStatus::Ok,
        format!("{} · {}", config.provider.id(), config.model),
    )
}

fn catalog_check(app: &AppHandle) -> HealthCheck {
    const LABEL: &str = "Installed apps";
    let status = app.state::<AppCatalogHandle>().status();
    match (status.installed_count, status.scanning, status.last_error) {
        (Some(count), scanning, _) => HealthCheck::new(
            "app_catalog",
            LABEL,
            CheckStatus::Ok,
            if scanning {
                format!("{count} apps found; refreshing the list.")
            } else {
                format!("{count} apps found.")
            },
        ),
        (None, true, _) => HealthCheck::new(
            "app_catalog",
            LABEL,
            CheckStatus::Pending,
            "Scanning installed apps…".into(),
        ),
        (None, false, error) => HealthCheck::new(
            "app_catalog",
            LABEL,
            CheckStatus::Error,
            format!(
                "Installed apps could not be listed{}.",
                error.map(|e| format!(": {e}")).unwrap_or_default()
            ),
        )
        .fix("Commands like \"open Spotify\" need this list. Make sure Windows PowerShell is allowed to run on this PC, then press Re-check."),
    }
}

fn log_file(app: &AppHandle) -> Option<std::path::PathBuf> {
    Some(app.path().app_log_dir().ok()?.join(format!("{LOG_FILE_STEM}.log")))
}

/// Replaces the user's profile folder with a placeholder, so the report does
/// not reveal the Windows account name.
fn redact_profile(text: &str) -> String {
    match std::env::var("USERPROFILE") {
        Ok(profile) if !profile.is_empty() => text.replace(&profile, "%USERPROFILE%"),
        _ => text.to_string(),
    }
}

/// The last `lines` lines of `text`.
fn tail(text: &str, lines: usize) -> String {
    let all: Vec<&str> = text.lines().collect();
    all[all.len().saturating_sub(lines)..].join("\n")
}

pub fn report(app: &AppHandle) -> String {
    use std::fmt::Write;
    let mut out = String::new();
    let _ = writeln!(out, "OpenVoiceFlow diagnostics");
    let _ = writeln!(out, "Generated: {}", chrono::Local::now().to_rfc3339());
    let _ = writeln!(out, "Version: {}", app.package_info().version);
    let _ = writeln!(out, "System: {} {}", std::env::consts::OS, std::env::consts::ARCH);

    let _ = writeln!(out, "\n## Health checks");
    for check in health_checks(app) {
        let _ = writeln!(out, "- {}: {:?} — {}", check.label, check.status, check.detail);
    }

    let _ = writeln!(out, "\n## Microphones");
    let _ = writeln!(out, "Windows default: {}", crate::audio::default_input_device_name().unwrap_or_else(|| "none".into()));
    let _ = writeln!(out, "Selected in OpenVoiceFlow: {}", selected_input_device(app).unwrap_or_else(|| "Windows default".into()));
    for device in crate::audio::list_input_devices() {
        let _ = writeln!(out, "- {device}");
    }

    let _ = writeln!(out, "\n## AI");
    match ai_config::load(app) {
        Ok(config) => {
            let key = if config.provider == AiProvider::Ollama {
                "not needed".to_string()
            } else {
                match ai_config::has_api_key(config.provider) {
                    Ok(true) => "saved".into(),
                    Ok(false) => "missing".into(),
                    Err(e) => format!("unreadable ({e})"),
                }
            };
            let _ = writeln!(out, "Provider: {} · model {} · API key {key}", config.provider.id(), config.model);
        }
        Err(e) => {
            let _ = writeln!(out, "Provider settings unreadable: {e}");
        }
    }
    if let Ok(engine) = crate::engine::config::load(app) {
        let _ = writeln!(
            out,
            "Vision model: {} · registered apps: {}",
            engine
                .vision
                .map(|v| format!("{} · {}", v.provider.id(), v.model))
                .unwrap_or_else(|| "not configured".into()),
            engine.applications.len()
        );
    }

    let catalog = app.state::<AppCatalogHandle>().status();
    let _ = writeln!(
        out,
        "Installed apps: {} (scanning: {}){}",
        catalog.installed_count.map(|n| n.to_string()).unwrap_or_else(|| "unknown".into()),
        catalog.scanning,
        catalog.last_error.map(|e| format!(" · last error: {e}")).unwrap_or_default()
    );

    let _ = writeln!(out, "\n## Request speed (median of recent requests, ms from end of speech)");
    let (recent, summary) = app.state::<crate::engine::EngineHandle>().timings();
    if summary.is_empty() {
        let _ = writeln!(out, "No voice requests yet in this session.");
    }
    for s in &summary {
        let ms = |v: Option<u64>| v.map(|v| v.to_string()).unwrap_or_else(|| "—".into());
        let _ = writeln!(
            out,
            "- {}: {} requests · transcript {} · first action {} · done {} · AI calls {}",
            s.path,
            s.requests,
            ms(s.median_transcript_ms),
            ms(s.median_first_action_ms),
            ms(s.median_done_ms),
            ms(s.median_ai_calls)
        );
    }
    for r in recent.iter().rev().take(5) {
        let _ = writeln!(out, "  · {}", serde_json::to_string(r).unwrap_or_default());
    }

    let _ = writeln!(out, "\n## Recent log");
    match log_file(app) {
        Some(path) => match std::fs::read_to_string(&path) {
            Ok(text) => {
                let _ = writeln!(out, "{}", tail(&text, REPORT_LOG_LINES));
            }
            Err(e) => {
                let _ = writeln!(out, "(could not read {}: {e})", path.display());
            }
        },
        None => {
            let _ = writeln!(out, "(log folder unavailable)");
        }
    }
    redact_profile(&out)
}

pub fn open_logs_folder(app: &AppHandle) -> Result<(), String> {
    let dir = app.path().app_log_dir().map_err(|e| e.to_string())?;
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    tauri_plugin_opener::open_path(&dir, None::<&str>).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tail_keeps_last_lines() {
        assert_eq!(tail("a\nb\nc", 2), "b\nc");
        assert_eq!(tail("a", 5), "a");
        assert_eq!(tail("", 5), "");
    }

    #[test]
    fn errors_are_detected() {
        let ok = HealthCheck::new("a", "A", CheckStatus::Ok, String::new());
        let pending = HealthCheck::new("b", "B", CheckStatus::Pending, String::new());
        let error = HealthCheck::new("c", "C", CheckStatus::Error, String::new());
        assert!(!has_errors(&[ok.clone(), pending.clone()]));
        assert!(has_errors(&[ok, pending, error]));
    }
}
