mod ai_config;
mod audio;
mod config;
mod diagnostics;
mod engine;
mod hotkeys;
mod injection;
mod overlay;
mod speech;
mod tray;
mod voice_out;

use audio::{AudioRecorder, AudioRecorderHandle, RecordingInfo};
use hotkeys::{HotkeyManager, HotkeyManagerHandle};
use speech::{ModelDownloadGuard, ModelStatus, SpeechWorkerHandle, WhisperCppEngine};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use tauri::{Emitter, Listener, Manager};

fn recordings_dir(app: &tauri::AppHandle) -> PathBuf {
    app.path()
        .app_data_dir()
        .expect("failed to resolve app data dir")
        .join("recordings")
}

fn models_dir(app: &tauri::AppHandle) -> PathBuf {
    app.path()
        .app_data_dir()
        .expect("failed to resolve app data dir")
        .join("models")
}

#[tauri::command]
fn list_audio_devices() -> Vec<String> {
    audio::list_input_devices()
}

#[tauri::command]
fn get_default_input_device() -> Option<String> {
    audio::default_input_device_name()
}

#[tauri::command]
fn get_input_device(app: tauri::AppHandle) -> Result<Option<String>, String> {
    let dir = app.path().app_data_dir().map_err(|e| e.to_string())?;
    Ok(config::load(&dir).input_device)
}

/// Chooses the microphone (`None` = follow the Windows default) and saves it.
#[tauri::command]
fn set_input_device(app: tauri::AppHandle, device: Option<String>) -> Result<(), String> {
    let device = device.filter(|name| !name.trim().is_empty());
    let dir = app.path().app_data_dir().map_err(|e| e.to_string())?;
    config::update(&dir, |config| config.input_device = device.clone()).map_err(|e| e.to_string())?;
    app.state::<AudioRecorderHandle>()
        .lock()
        .unwrap()
        .set_input_device(device);
    Ok(())
}

#[tauri::command]
fn get_voice_settings(app: tauri::AppHandle) -> Result<config::VoiceConfig, String> {
    let dir = app.path().app_data_dir().map_err(|e| e.to_string())?;
    Ok(config::load(&dir).voice)
}

/// Saves speech-to-text options. Fast voice sends audio to the chosen
/// provider, so it needs that provider's API key saved first.
#[tauri::command]
fn save_voice_settings(
    app: tauri::AppHandle,
    mut voice: config::VoiceConfig,
) -> Result<config::VoiceConfig, String> {
    if let Some(fast) = voice.fast_voice.as_mut() {
        speech::cloud::endpoint(fast.provider)?;
        fast.model = fast.model.trim().to_string();
        if fast.model.is_empty() {
            fast.model = speech::cloud::default_model(fast.provider).to_string();
        }
        if !ai_config::has_api_key(fast.provider)? {
            return Err(format!(
                "Save an API key for {} in AI settings before turning on fast voice",
                fast.provider.id()
            ));
        }
    }
    let dir = app.path().app_data_dir().map_err(|e| e.to_string())?;
    let saved = voice.clone();
    config::update(&dir, |config| config.voice = voice).map_err(|e| e.to_string())?;
    log::info!(
        "voice settings saved: early={} fast_voice={:?}",
        saved.early_transcription,
        saved.fast_voice.as_ref().map(|f| f.provider.id())
    );
    Ok(saved)
}

/// Listens to a microphone for a moment and reports how loud it was.
#[tauri::command]
async fn test_microphone(
    app: tauri::AppHandle,
    device: Option<String>,
) -> Result<audio::InputLevel, String> {
    if app.state::<AudioRecorderHandle>().lock().unwrap().state() != audio::RecordingState::Idle {
        return Err("Finish the current recording first".into());
    }
    let device = device.filter(|name| !name.trim().is_empty());
    tauri::async_runtime::spawn_blocking(move || {
        audio::measure_input_level(device, std::time::Duration::from_millis(MIC_TEST_MS))
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(|e| e.user_message())
}

#[tauri::command]
async fn run_health_check(app: tauri::AppHandle) -> Result<Vec<diagnostics::HealthCheck>, String> {
    tauri::async_runtime::spawn_blocking(move || diagnostics::health_checks(&app))
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
fn refresh_app_catalog(app: tauri::AppHandle) {
    app.state::<engine::catalog::AppCatalogHandle>()
        .refresh_in_background();
}

#[tauri::command]
async fn get_diagnostics(app: tauri::AppHandle) -> Result<String, String> {
    tauri::async_runtime::spawn_blocking(move || diagnostics::report(&app))
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
fn open_logs_folder(app: tauri::AppHandle) -> Result<(), String> {
    diagnostics::open_logs_folder(&app)
}

#[tauri::command]
fn get_recordings_dir(app: tauri::AppHandle) -> String {
    recordings_dir(&app).display().to_string()
}

#[tauri::command]
fn list_recordings(app: tauri::AppHandle) -> Vec<RecordingInfo> {
    audio::list_recordings(&recordings_dir(&app))
}

#[tauri::command]
fn delete_recording(path: String) -> Result<(), String> {
    let wav_path = PathBuf::from(&path);
    // Best-effort: a recording with no transcript yet has no sidecar to remove.
    let _ = std::fs::remove_file(wav_path.with_extension("txt"));
    std::fs::remove_file(&wav_path).map_err(|e| e.to_string())
}

#[tauri::command]
fn get_model_status(app: tauri::AppHandle) -> ModelStatus {
    speech::model_status(&models_dir(&app))
}

#[tauri::command]
async fn download_model(app: tauri::AppHandle) -> Result<(), String> {
    let guard = app.state::<ModelDownloadGuard>().inner().clone();
    let dir = models_dir(&app);
    speech::download_model(app.clone(), dir, guard).await
}

#[tauri::command]
fn transcribe_recording(app: tauri::AppHandle, path: String) -> Result<(), String> {
    app.state::<SpeechWorkerHandle>()
        .enqueue(PathBuf::from(path))
        .map_err(|e| e.to_string())
}

#[tauri::command]
fn get_hotkey(app: tauri::AppHandle) -> String {
    app.state::<HotkeyManagerHandle>()
        .lock()
        .unwrap()
        .shortcut()
        .to_string()
}

#[tauri::command]
fn set_hotkey(app: tauri::AppHandle, shortcut: String) -> Result<(), String> {
    let manager = app.state::<HotkeyManagerHandle>().inner().clone();
    hotkeys::set_shortcut(&app, &manager, &shortcut)
}

#[tauri::command]
fn get_ai_settings(app: tauri::AppHandle) -> Result<ai_config::AiSettings, String> {
    ai_config::settings(&app, ai_config::load(&app)?)
}

#[tauri::command]
fn has_ai_api_key(provider: ai_config::AiProvider) -> Result<bool, String> {
    ai_config::has_api_key(provider)
}

#[tauri::command]
fn get_ai_api_key(provider: ai_config::AiProvider) -> Result<Option<String>, String> {
    ai_config::saved_api_key(provider)
}

#[tauri::command]
fn save_ai_settings(
    app: tauri::AppHandle,
    provider: ai_config::AiProvider,
    model: String,
    api_key: Option<String>,
) -> Result<ai_config::AiSettings, String> {
    ai_config::save(
        &app,
        ai_config::UpdateAiSettings {
            provider,
            model,
            api_key,
        },
    )
}

#[tauri::command]
fn remove_ai_api_key(provider: ai_config::AiProvider) -> Result<(), String> {
    ai_config::remove_api_key(provider)
}

#[tauri::command]
async fn test_ai_connection(provider: ai_config::AiProvider, model: String) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || speech::test_connection(provider, &model))
        .await
        .map_err(|e| e.to_string())?
}

#[tauri::command]
async fn list_ollama_models() -> Result<Vec<String>, String> {
    let url = format!("{}/api/tags", ai_config::OLLAMA_BASE_URL);
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(5))
        .build()
        .map_err(|e| format!("Could not create Ollama client: {e}"))?;
    let response = client.get(&url).send().await.map_err(|e| {
        format!(
            "Could not reach local Ollama at {}: {e}",
            ai_config::OLLAMA_BASE_URL
        )
    })?;
    if !response.status().is_success() {
        return Err(format!(
            "Ollama returned HTTP {} while listing models",
            response.status()
        ));
    }
    let body: serde_json::Value = response
        .json()
        .await
        .map_err(|e| format!("Ollama returned an invalid model list: {e}"))?;
    let models = body["models"]
        .as_array()
        .ok_or("Ollama response did not contain a models list")?;
    Ok(models
        .iter()
        .filter_map(|model| model["name"].as_str().map(str::to_string))
        .collect())
}

#[tauri::command]
async fn open_settings_window(app: tauri::AppHandle) -> Result<(), String> {
    overlay::open_settings_window(&app).map_err(|e| e.to_string())
}

#[tauri::command]
fn get_engine_tasks(app: tauri::AppHandle) -> Vec<engine::types::TaskSnapshot> {
    app.state::<engine::EngineHandle>().tasks()
}
#[tauri::command]
fn cancel_engine_task(app: tauri::AppHandle, task_id: u64) -> Result<(), String> {
    app.state::<engine::EngineHandle>().cancel(task_id)
}
#[tauri::command]
fn resume_engine_task(
    app: tauri::AppHandle,
    task_id: u64,
    message: String,
    approved: bool,
) -> Result<(), String> {
    app.state::<engine::EngineHandle>()
        .resume(task_id, message, approved)
}
#[tauri::command]
fn submit_engine_task(app: tauri::AppHandle, transcript: String) -> Result<u64, String> {
    let target = engine::desktop::foreground().ok_or("No foreground window")?;
    app.state::<engine::EngineHandle>()
        .submit(transcript, target)
}
#[tauri::command]
fn get_engine_config(app: tauri::AppHandle) -> Result<engine::config::EngineConfig, String> {
    engine::config::load(&app)
}
#[tauri::command]
fn save_engine_config(
    app: tauri::AppHandle,
    config: engine::config::EngineConfig,
) -> Result<(), String> {
    engine::config::save(&app, config)
}

/// How long the setup screen's microphone test listens.
const MIC_TEST_MS: u64 = 2500;

/// Mirrors the JSON shape of the (private) recording payloads emitted by
/// `audio` — decoding the event's wire format, not reaching into `audio`'s
/// internals. `recording-started` carries only `path`.
#[derive(serde::Deserialize)]
struct RecordingStoppedEvent {
    path: String,
    #[serde(default)]
    peak: Option<f32>,
    #[serde(default)]
    device: Option<String>,
}

#[derive(serde::Serialize, Clone)]
struct RecordingSilentPayload {
    recording_path: String,
    message: String,
}

fn silent_recording_message(device: Option<&str>) -> String {
    let device = device
        .map(|name| format!(" from \"{name}\""))
        .unwrap_or_default();
    format!(
        "No sound reached OpenVoiceFlow{device}. Check that the microphone isn't muted, \
         that the right one is chosen in Settings › Setup, and that Windows lets desktop apps \
         use it (Settings › Privacy & security › Microphone)."
    )
}

#[derive(serde::Serialize)]
struct RequestTimings {
    recent: Vec<engine::timing::TimingRecord>,
    summary: Vec<engine::timing::TimingSummary>,
}

/// Stage clocks of recent voice requests and their medians per path.
#[tauri::command]
fn get_request_timings(engine: tauri::State<'_, engine::EngineHandle>) -> RequestTimings {
    let (recent, summary) = engine.timings();
    RequestTimings { recent, summary }
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    // Release builds have no console, so stderr logging alone is invisible on
    // users' machines. Log to a rotating file in the app log directory
    // (%LOCALAPPDATA%\com.openvoiceflow.app\logs on Windows) as well.
    let log_plugin = tauri_plugin_log::Builder::new()
        .clear_targets()
        .targets([
            tauri_plugin_log::Target::new(tauri_plugin_log::TargetKind::LogDir {
                file_name: Some(diagnostics::LOG_FILE_STEM.into()),
            }),
            tauri_plugin_log::Target::new(tauri_plugin_log::TargetKind::Stderr),
        ])
        .level(log::LevelFilter::Info)
        .max_file_size(2_000_000)
        .rotation_strategy(tauri_plugin_log::RotationStrategy::KeepSome(3))
        .build();

    // Release builds abort on panic; record the panic first so the log file
    // explains a crash instead of the app silently disappearing.
    let default_panic_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        log::error!("panic: {info}");
        log::logger().flush();
        default_panic_hook(info);
    }));

    tauri::Builder::default()
        // Must be the first plugin registered. Without it, launching the app
        // while an instance is already running starts a second process that
        // fails to register the same global hotkey (Windows only allows one
        // owner per combination) — the new process runs, but silently never
        // responds to the hotkey. This makes a relaunch just refocus the
        // existing instance's overlay instead.
        .plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| {
            overlay::show(app);
            overlay::schedule_hide(app);
        }))
        .plugin(log_plugin)
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_global_shortcut::Builder::new().build())
        .invoke_handler(tauri::generate_handler![
            list_audio_devices,
            get_default_input_device,
            get_input_device,
            set_input_device,
            test_microphone,
            run_health_check,
            refresh_app_catalog,
            get_diagnostics,
            open_logs_folder,
            get_recordings_dir,
            list_recordings,
            delete_recording,
            get_model_status,
            download_model,
            transcribe_recording,
            get_hotkey,
            set_hotkey,
            get_ai_settings,
            has_ai_api_key,
            get_ai_api_key,
            save_ai_settings,
            remove_ai_api_key,
            test_ai_connection,
            list_ollama_models,
            open_settings_window,
            get_engine_tasks,
            cancel_engine_task,
            resume_engine_task,
            submit_engine_task,
            get_engine_config,
            save_engine_config,
            get_request_timings,
            get_voice_settings,
            save_voice_settings,
        ])
        .setup(|app| {
            let handle = app.handle().clone();
            let app_data_dir = handle
                .path()
                .app_data_dir()
                .expect("failed to resolve app data dir");
            let persisted_config = config::load(&app_data_dir);
            log::info!(
                "OpenVoiceFlow {} starting; data in {}",
                handle.package_info().version,
                app_data_dir.display()
            );

            let mut audio_recorder = AudioRecorder::new(recordings_dir(&handle));
            audio_recorder.set_input_device(persisted_config.input_device.clone());
            let recorder: AudioRecorderHandle = Arc::new(Mutex::new(audio_recorder));
            app.manage(recorder);

            tray::build(&handle)?;

            app.manage(overlay::OverlayState::default());

            // Scan installed apps once in the background instead of on every
            // voice command; the cached list is used meanwhile.
            if let Err(e) = std::fs::create_dir_all(&app_data_dir) {
                log::error!("could not create app data dir: {e}");
            }
            let catalog = engine::catalog::AppCatalog::new(app_data_dir.join("app-catalog.json"));
            catalog.refresh_in_background();
            app.manage(catalog.clone());
            app.manage(engine::Engine::start(handle.clone(), catalog));
            let capture_app = handle.clone();
            handle.listen("recording-started", move |event| {
                if let Ok(payload) = serde_json::from_str::<RecordingStoppedEvent>(event.payload())
                {
                    capture_app
                        .state::<engine::EngineHandle>()
                        .associate_recording(payload.path);
                }
            });

            let hotkey_manager: HotkeyManagerHandle =
                Arc::new(Mutex::new(HotkeyManager::new(persisted_config.hotkey)));
            hotkeys::register(&handle, &hotkey_manager)?;
            app.manage(hotkey_manager);

            if let Err(error) = speech::install_bundled_model(&handle, &models_dir(&handle)) {
                log::error!("could not install bundled speech model: {error}");
            }
            let whisper_engine = WhisperCppEngine::new(speech::model_path(&models_dir(&handle)));
            let speech_worker: SpeechWorkerHandle =
                speech::spawn_worker(handle.clone(), whisper_engine);
            app.manage(speech_worker.clone());
            app.manage(ModelDownloadGuard::default());
            // Transcribe at speech pauses while the key is still held, so a
            // finished sentence is ready the moment the key is released.
            let early_worker = speech_worker.clone();
            app.state::<AudioRecorderHandle>()
                .lock()
                .unwrap()
                .set_early_sink(Some(Arc::new(move |path, samples, _speech_end| {
                    early_worker.enqueue_early(path, samples);
                })));

            // Decoupled from `audio`: rather than audio/mod.rs knowing about
            // transcription, it just emits `recording-stopped` as it always
            // has, and this listener bridges to the speech worker.
            let stopped_app = handle.clone();
            handle.listen("recording-stopped", move |event| {
                let Ok(payload) = serde_json::from_str::<RecordingStoppedEvent>(event.payload())
                else {
                    return;
                };
                // Pure silence means Windows (privacy settings), a muted or
                // wrong device blocked the sound. Say so instead of running
                // Whisper and reporting "No speech recognized".
                if payload.peak.is_some_and(audio::is_silent) {
                    stopped_app
                        .state::<engine::EngineHandle>()
                        .forget_recording(&payload.path);
                    let _ = stopped_app.emit(
                        "recording-silent",
                        RecordingSilentPayload {
                            recording_path: payload.path,
                            message: silent_recording_message(payload.device.as_deref()),
                        },
                    );
                    overlay::schedule_hide(&stopped_app);
                    return;
                }
                if let Err(e) = speech_worker.enqueue(PathBuf::from(payload.path)) {
                    log::error!("failed to enqueue transcription job: {e}");
                }
            });

            // Show the overlay once at launch so its position is visible,
            // then let the usual idle timer fade it if untouched.
            overlay::show(&handle);
            overlay::schedule_hide(&handle);

            // On a fresh or broken install, open Settings on the Setup tab so
            // the user sees what to fix instead of a silent failure.
            let health_app = handle.clone();
            tauri::async_runtime::spawn(async move {
                let check_app = health_app.clone();
                let Ok(checks) = tauri::async_runtime::spawn_blocking(move || {
                    diagnostics::health_checks(&check_app)
                })
                .await
                else {
                    return;
                };
                for check in &checks {
                    if check.status != diagnostics::CheckStatus::Ok {
                        log::warn!("health check {}: {:?} — {}", check.id, check.status, check.detail);
                    }
                }
                if diagnostics::has_errors(&checks) {
                    if let Err(e) = overlay::open_settings_window(&health_app) {
                        log::error!("could not open settings for setup: {e}");
                    }
                }
            });

            Ok(())
        })
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}
