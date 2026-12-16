pub mod catalog;
pub mod config;
pub mod decider;
pub mod desktop;
pub mod http;
pub mod instant;
pub mod intent;
pub mod model;
pub mod planner;
#[cfg(test)]
mod tests;
pub mod timing;
pub mod types;

use std::{
    collections::HashMap,
    io::Write,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc, Arc, Mutex,
    },
    time::{Duration, Instant},
};
use tauri::{Emitter, Manager};
use types::*;

pub trait TaskControl {
    fn record_action(&self, _action: &Action) {}
    fn cancelled(&self) -> bool;
    fn update(&self, status: &str, message: &str, observation: Option<&Observation>, steps: usize);
    fn pause(&self, message: &str, confirmation: bool) -> Result<String, String>;
    /// A short reply for the user (overlay, and spoken when enabled).
    fn say(&self, _text: &str) {}
    /// Stage clocks for this request, when measured.
    fn timing(&self) -> Option<&timing::Timing> {
        None
    }
}

/// Measures every observation for the request's clocks.
struct TimedDesktop<'a> {
    inner: &'a mut dyn Desktop,
    timing: Option<&'a timing::Timing>,
}
impl Desktop for TimedDesktop<'_> {
    fn catalog(&self) -> Vec<Application> {
        self.inner.catalog()
    }
    fn observe(&mut self, target: &WindowTarget, screenshot: bool) -> Result<Observation, String> {
        let started = Instant::now();
        let result = self.inner.observe(target, screenshot);
        if let Some(t) = self.timing {
            t.observed(started.elapsed().as_millis() as u64);
        }
        result
    }
    fn observe_window(&mut self, target: &WindowTarget) -> Result<Observation, String> {
        let started = Instant::now();
        let result = self.inner.observe_window(target);
        if let Some(t) = self.timing {
            t.observed(started.elapsed().as_millis() as u64);
        }
        result
    }
    fn execute(&mut self, action: &Action, observation: &Observation) -> Result<WindowTarget, String> {
        if let Some(t) = self.timing {
            t.mark(timing::Stage::FirstAction);
        }
        self.inner.execute(action, observation)
    }
    fn release_keys(&mut self) {
        self.inner.release_keys()
    }
    fn ui_changed_since(&self, observation: &Observation) -> bool {
        self.inner.ui_changed_since(observation)
    }
}
#[derive(Clone, Copy)]
pub struct Limits {
    pub actions: usize,
    pub active_time: Duration,
    pub recoveries: usize,
}
impl Default for Limits {
    fn default() -> Self {
        Self {
            actions: 40,
            active_time: Duration::from_secs(300),
            recoveries: 2,
        }
    }
}

pub fn run_task(
    brain: &mut dyn Brain,
    desktop: &mut dyn Desktop,
    control: &dyn TaskControl,
    transcript: &str,
    original: WindowTarget,
    limits: Limits,
) -> Result<String, String> {
    let mut timed = TimedDesktop {
        inner: desktop,
        timing: control.timing(),
    };
    let result = run_inner(brain, &mut timed, control, transcript, original, limits);
    timed.release_keys();
    result
}
fn run_inner(
    brain: &mut dyn Brain,
    desktop: &mut dyn Desktop,
    control: &dyn TaskControl,
    transcript: &str,
    original: WindowTarget,
    limits: Limits,
) -> Result<String, String> {
    let started = Instant::now();
    let mut paused = Duration::ZERO;
    let mut steps = 0;
    let mut failures = 0;
    let mut turns = 0;
    let mut provider_retries = 0;
    let mut new_tab_just_opened = false;
    let mut observation = desktop.observe(&original, false)?;
    let mut apps = desktop.catalog();
    let mut history = Vec::new();
    loop {
        if control.cancelled() {
            return Err("Cancelled".into());
        }
        if started.elapsed().saturating_sub(paused) >= limits.active_time
            || turns >= limits.actions * 3
        {
            return Err("Task execution limit reached".into());
        }
        control.update(
            "thinking",
            "Deciding next action",
            Some(&observation),
            steps,
        );
        turns += 1;
        if brain.uses_model() {
            if let Some(t) = control.timing() {
                t.ai_call();
            }
        }
        let decided = brain.decide(transcript, &original, &apps, &observation, &history);
        if brain.uses_model() {
            if let Some(t) = control.timing() {
                t.mark(timing::Stage::FirstToken);
            }
        }
        let decision = match decided {
            Ok(d) => {
                provider_retries = 0;
                d
            }
            Err(e) if e.starts_with("RATE_LIMIT:") => {
                provider_retries += 1;
                let retry_info = e.trim_start_matches("RATE_LIMIT:");
                let (retry_seconds, provider_detail) = retry_info
                    .split_once(':')
                    .map(|(seconds, detail)| (seconds, detail))
                    .unwrap_or((retry_info, ""));
                if provider_retries > 2 {
                    let detail = if provider_detail.is_empty() {
                        String::new()
                    } else {
                        format!(" Provider said: {provider_detail}")
                    };
                    return Err(format!("Provider rate limit persisted after two waits. Retry later or use a provider with sufficient quota.{detail}"));
                }
                let seconds = retry_seconds
                    .parse::<u64>()
                    .unwrap_or(15)
                    .clamp(1, 60);
                let detail = if provider_detail.is_empty() { String::new() } else { format!(": {}", provider_detail.chars().take(120).collect::<String>()) };
                control.update(
                    "waiting_provider",
                    &format!("Provider rate limit; retrying in {seconds} seconds{detail}"),
                    Some(&observation),
                    steps,
                );
                let deadline = Instant::now() + Duration::from_secs(seconds);
                while Instant::now() < deadline {
                    if control.cancelled() {
                        return Err("Cancelled".into());
                    }
                    if started.elapsed().saturating_sub(paused) >= limits.active_time {
                        return Err(
                            "Task time limit reached while waiting for provider quota".into()
                        );
                    }
                    std::thread::sleep(Duration::from_millis(100));
                }
                observation =
                    desktop.observe(&observation.window, observation.screenshot.is_some())?;
                continue;
            }
            Err(e) if e.starts_with("NEEDS_CONFIGURATION:") => {
                let start = Instant::now();
                let reply = control.pause(&e, false)?;
                paused += start.elapsed();
                history.push(Turn {
                    decision: None,
                    result: format!("User resumed after configuration: {reply}"),
                });
                observation =
                    desktop.observe(&observation.window, observation.screenshot.is_some())?;
                continue;
            }
            Err(e) => return Err(e),
        };
        if control.cancelled() {
            return Err("Cancelled".into());
        }
        if started.elapsed().saturating_sub(paused) >= limits.active_time {
            return Err("Task execution time limit reached".into());
        }
        match &decision {
            Decision::Dictate => {
                let action = Action::TypeText {
                    observation_id: observation.id,
                    control_id: None,
                    text: transcript.to_string(),
                };
                if steps >= limits.actions {
                    return Err("Task action limit reached".into());
                }
                control.update(
                    "executing",
                    "Inserting the exact transcript",
                    Some(&observation),
                    steps,
                );
                control.record_action(&action);
                steps += 1;
                desktop.execute(&action, &observation)?;
                control.update(
                    "completed",
                    "Transcript inserted; voice task stopped",
                    Some(&observation),
                    steps,
                );
                return Ok("Transcript inserted".into());
            }
            Decision::LaunchApp { app_id, app_name } => {
                if steps >= limits.actions {
                    return Err("Task action limit reached".into());
                }
                let action = Action::OpenApp {
                    app_id: app_id.clone(),
                };
                control.update(
                    "executing",
                    &format!("Opening {app_name}"),
                    Some(&observation),
                    steps,
                );
                control.record_action(&action);
                steps += 1;
                let target = desktop.execute(&action, &observation)?;
                observation = desktop.observe(&target, false)?;
                control.update(
                    "completed",
                    &format!("Opened {app_name}"),
                    Some(&observation),
                    steps,
                );
                return Ok(format!("Opened {app_name}"));
            }
            Decision::Completed { summary, evidence } => {
                if evidence.trim().is_empty() {
                    return Err("Model claimed completion without evidence".into());
                }
                if observation.screenshot.is_none()
                    && !observation
                        .controls
                        .iter()
                        .any(|c| evidence.contains(&c.id))
                {
                    failures += 1;
                    if failures > limits.recoveries {
                        return Err("Completion could not be grounded in the current application observation".into());
                    }
                    history.push(Turn{decision:Some(decision.clone()),result:"Completion rejected: cite current control IDs and their observed state proving the requested outcome. Use screenshot observation if needed.".into()});
                    continue;
                }
                control.update(
                    "completed",
                    &format!("{summary} — {evidence}"),
                    Some(&observation),
                    steps,
                );
                return Ok(summary.clone());
            }
            Decision::Unable { reason } => return Err(reason.clone()),
            Decision::NeedsClarification { question } => {
                let start = Instant::now();
                let reply = control.pause(question, false)?;
                paused += start.elapsed();
                history.push(Turn {
                    decision: Some(decision.clone()),
                    result: format!("User response: {reply}"),
                });
                observation =
                    desktop.observe(&observation.window, observation.screenshot.is_some())?;
            }
            Decision::Act {
                summary,
                consequential,
                action,
            } => {
                if new_tab_just_opened
                    && is_new_tab_shortcut(action)
                    && !requests_multiple_tabs(transcript)
                {
                    history.push(Turn {
                        decision: Some(decision.clone()),
                        result: "A new tab was just opened. Reusing that tab; do not open another one unless the user requested multiple tabs.".into(),
                    });
                    observation = desktop.observe(&observation.window, observation.screenshot.is_some())?;
                    continue;
                }
                let mut approved_action = action.clone();
                if requires_confirmation(action, &observation, *consequential) {
                    let start = Instant::now();
                    control.pause(summary, true)?;
                    paused += start.elapsed();
                    let fresh =
                        desktop.observe(&observation.window, observation.screenshot.is_some())?;
                    approved_action = rebind(action, &observation, &fresh)?;
                    observation = fresh;
                }
                if control.cancelled() {
                    return Err("Cancelled".into());
                }
                if steps >= limits.actions {
                    return Err("Task action limit reached".into());
                }
                control.update("executing", summary, Some(&observation), steps);
                control.record_action(&approved_action);
                steps += 1;
                let screenshot = matches!(approved_action, Action::Observe { screenshot: true });
                match desktop.execute(&approved_action, &observation) {
                    Ok(target) => {
                        match &approved_action {
                            Action::Key { .. } if is_new_tab_shortcut(&approved_action) => {
                                new_tab_just_opened = true;
                            }
                            Action::Observe { .. } | Action::FindControls { .. } => {}
                            _ => new_tab_just_opened = false,
                        }
                        apps = desktop.catalog();
                        history.push(Turn {
                            decision: Some(decision.clone()),
                            result: if let Action::FindApps { query } = &approved_action {
                                serde_json::to_string(
                                    &apps
                                        .iter()
                                        .filter(|a| {
                                            a.name.to_lowercase().contains(&query.to_lowercase())
                                        })
                                        .map(|a| (&a.id, &a.name))
                                        .take(15)
                                        .collect::<Vec<_>>(),
                                )
                                .unwrap_or_default()
                            } else {
                                "Action executed. Inspect the new observation to verify its effect."
                                    .into()
                            },
                        });
                        observation = desktop.observe(&target, screenshot)?;
                        if let Action::FindControls { query } = &approved_action {
                            let query = query.to_lowercase();
                            observation.controls.retain(|c| {
                                c.name.to_lowercase().contains(&query)
                                    || c.value
                                        .as_deref()
                                        .unwrap_or("")
                                        .to_lowercase()
                                        .contains(&query)
                            });
                        }
                        failures = 0;
                    }
                    Err(error) => {
                        failures += 1;
                        history.push(Turn{decision:Some(decision.clone()),result:format!("Action failed or result uncertain: {error}. Inspect before retrying; text may already have been inserted.")});
                        if failures > limits.recoveries {
                            return Err(format!("Action recovery limit reached: {error}"));
                        }
                        observation = desktop.observe(&observation.window, false)?;
                    }
                }
            }
        }
    }
}

/// Runs a locally recognised command (no AI call). `switch_target` is the
/// window resolved for `SwitchTo`.
pub fn run_instant(
    desktop: &mut dyn Desktop,
    control: &dyn TaskControl,
    command: &instant::InstantCommand,
    original: WindowTarget,
    switch_target: Option<WindowTarget>,
) -> Result<String, String> {
    use instant::InstantCommand as C;
    let mut d = TimedDesktop {
        inner: desktop,
        timing: control.timing(),
    };
    let result = (|| {
        if control.cancelled() {
            return Err("Cancelled".to_string());
        }
        let label = command.label();
        control.update("executing", &label, None, 0);
        let observation = match command {
            C::Scroll { .. } | C::Keys { .. } | C::Type(_) | C::Window(_) => {
                d.observe_window(&original)?
            }
            _ => Observation {
                id: 0,
                window: original.clone(),
                bounds: Bounds {
                    x: 0,
                    y: 0,
                    width: 0,
                    height: 0,
                },
                scale: 1.0,
                controls: vec![],
                accessibility_error: None,
                screenshot: None,
            },
        };
        let id = observation.id;
        let action = match command {
            C::OpenUrl(url) => Action::OpenUrl { url: url.clone() },
            C::OpenFolder(folder) => Action::OpenFolder {
                folder: folder.clone(),
            },
            C::Scroll { dx, dy } => Action::Scroll {
                observation_id: id,
                dx: *dx,
                dy: *dy,
            },
            C::Keys { keys, .. } => Action::Key {
                observation_id: id,
                keys: keys.clone(),
            },
            C::Type(text) => Action::TypeText {
                observation_id: id,
                control_id: None,
                text: text.clone(),
            },
            C::Window(command) => Action::WindowCommand {
                observation_id: id,
                command: command.clone(),
            },
            C::SwitchTo(name) => Action::FocusWindow {
                window: switch_target
                    .clone()
                    .ok_or_else(|| format!("No open window matches {name}"))?,
            },
            C::Repeat => return Err("Nothing recent to repeat".into()),
        };
        if control.cancelled() {
            return Err("Cancelled".into());
        }
        control.record_action(&action);
        let target = d.execute(&action, &observation)?;
        let done = match command {
            C::Type(_) => "Typed the text".to_string(),
            C::SwitchTo(_) => format!("Switched to {}", target.title),
            _ => label.trim_end_matches("ing").to_string(),
        };
        control.update("completed", &label, None, 1);
        Ok(done)
    })();
    d.release_keys();
    result
}

fn requires_confirmation(action: &Action, observation: &Observation, declared: bool) -> bool {
    if !declared {
        return false;
    }
    match action {
        Action::Key { keys, .. } => {
            let normalized = keys
                .iter()
                .map(|k| k.to_lowercase().replace("control", "ctrl"))
                .collect::<Vec<_>>();
            let navigation = normalized.len() == 1
                && [
                    "tab", "escape", "up", "down", "left", "right", "home", "end",
                ]
                .contains(&normalized[0].as_str());
            let shortcut = normalized.len() == 2
                && ((normalized[0] == "ctrl" && ["l", "f", "a"].contains(&normalized[1].as_str()))
                    || (normalized[0] == "alt" && normalized[1] == "d"));
            !(navigation || shortcut)
        }
        Action::Pointer {
            operation,
            control_id,
            ..
        } => {
            if ["move", "scroll"].contains(&operation.as_str()) {
                return false;
            }
            !control_id.as_ref().is_some_and(|id| {
                observation
                    .controls
                    .iter()
                    .any(|c| c.id == *id && c.role == "50004")
            })
        }
        _ => false,
    }
}
fn is_new_tab_shortcut(action: &Action) -> bool {
    if let Action::Key { keys, .. } = action {
        let keys = keys
            .iter()
            .map(|key| key.to_lowercase().replace("control", "ctrl"))
            .collect::<Vec<_>>();
        return keys == ["ctrl", "t"] || keys == ["t", "ctrl"];
    }
    false
}

fn requests_multiple_tabs(transcript: &str) -> bool {
    let task = transcript.to_lowercase();
    ["two tabs", "2 tabs", "multiple tabs", "several tabs", "another tab", "new tabs"]
        .iter()
        .any(|phrase| task.contains(phrase))
}

fn rebind(action: &Action, old: &Observation, new: &Observation) -> Result<Action, String> {
    if old.window.handle != new.window.handle || old.window.pid != new.window.pid {
        return Err("Approved target window changed".into());
    }
    let mut action = action.clone();
    match &mut action {
        Action::TypeText {
            observation_id,
            control_id,
            ..
        }
        | Action::Pointer {
            observation_id,
            control_id,
            ..
        } => {
            *observation_id = new.id;
            if let Some(id) = control_id {
                let old_control = old
                    .controls
                    .iter()
                    .find(|c| c.id == *id)
                    .ok_or("Approved control is missing")?;
                let matches: Vec<_> = new
                    .controls
                    .iter()
                    .filter(|c| {
                        c.name == old_control.name
                            && c.role == old_control.role
                            && c.bounds == old_control.bounds
                    })
                    .collect();
                if matches.len() != 1 {
                    return Err(
                        "Approved control changed or is ambiguous; request the task again".into(),
                    );
                }
                *id = matches[0].id.clone();
            } else if old.bounds != new.bounds {
                return Err("Approved window geometry changed".into());
            }
        }
        Action::Key { observation_id, .. }
        | Action::Scroll { observation_id, .. }
        | Action::WindowCommand { observation_id, .. } => {
            *observation_id = new.id;
        }
        _ => {}
    }
    Ok(action)
}

struct TaskEntry {
    snapshot: TaskSnapshot,
    cancel: Arc<AtomicBool>,
    reply: mpsc::Sender<String>,
}
pub struct Engine {
    app: tauri::AppHandle,
    queue: mpsc::Sender<Msg>,
    tasks: Mutex<Vec<TaskEntry>>,
    sequence: AtomicU64,
    capture: Mutex<Option<WindowTarget>>,
    recordings: Mutex<HashMap<String, WindowTarget>>,
    /// When the push-to-talk key was last released: the origin of the next
    /// recording's clocks.
    speech_end: Mutex<Option<Instant>>,
    timings: timing::RecentTimings,
}
pub type EngineHandle = Arc<Engine>;
enum Msg {
    Job(Job),
    /// Start reading the target window while the user is still talking.
    Prefetch(WindowTarget),
}
struct Job {
    id: u64,
    transcript: String,
    target: WindowTarget,
    replies: mpsc::Receiver<String>,
    cancel: Arc<AtomicBool>,
    timing: Arc<timing::Timing>,
}
struct FixedBrain(Decision);
impl Brain for FixedBrain {
    fn decide(
        &mut self,
        _: &str,
        _: &WindowTarget,
        _: &[Application],
        _: &Observation,
        _: &[Turn],
    ) -> Result<Decision, String> {
        Ok(self.0.clone())
    }
}

/// State owned by the engine thread. The desktop (UI Automation, input) is
/// created once and kept, so its COM setup and the window read started on
/// hotkey press carry over into the task.
struct Worker {
    app: tauri::AppHandle,
    catalog: catalog::AppCatalogHandle,
    desktop: Option<desktop::NativeDesktop>,
    /// Last repeatable instant command, for "again" / "more".
    last_instant: Option<(instant::InstantCommand, Instant)>,
}
impl Worker {
    fn desktop(&mut self, cancel: Arc<AtomicBool>) -> Result<&mut desktop::NativeDesktop, String> {
        if self.desktop.is_none() {
            self.desktop = Some(desktop::NativeDesktop::new(Vec::new(), cancel.clone())?);
        }
        let desktop = self.desktop.as_mut().unwrap();
        desktop.set_cancel(cancel);
        Ok(desktop)
    }
    fn prefetch(&mut self, target: &WindowTarget) {
        let started = Instant::now();
        match self.desktop(Arc::new(AtomicBool::new(false))) {
            Ok(desktop) => match desktop.prefetch(target) {
                Ok(count) => log::info!(
                    "pre-read {count} elements of '{}' in {} ms",
                    target.title,
                    started.elapsed().as_millis()
                ),
                Err(e) => log::debug!("pre-read of target window skipped: {e}"),
            },
            Err(e) => log::warn!("desktop unavailable for pre-read: {e}"),
        }
    }
    fn run(&mut self, engine: EngineHandle, job: Job) {
        let control = LiveControl {
            engine: engine.clone(),
            id: job.id,
            cancel: job.cancel.clone(),
            replies: Mutex::new(job.replies),
            timing: job.timing.clone(),
            speak: AtomicBool::new(false),
            spoke: AtomicBool::new(false),
        };
        let app = self.app.clone();
        let catalog = self.catalog.clone();
        let last_instant = self.last_instant.clone();
        let mut new_instant = None;
        // Only AI-planned requests get a spoken result; dictation, app
        // launches and instant commands show their effect on screen.
        let mut reasoning = false;
        let result = (|| {
            if control.cancelled() {
                return Err("Cancelled".into());
            }
            let config = config::load(&app)?;
            control.speak.store(config.speak_replies, Ordering::SeqCst);
            control.update("starting", "Preparing", None, 0);
            let apps = catalog.apps(&config.applications);
            let desktop = self.desktop(job.cancel.clone())?;
            desktop.set_apps(apps);
            let mut route = intent::route(&job.transcript, &desktop.catalog());
            job.timing.mark(timing::Stage::Route);
            if let intent::Route::Instant(command) = &route {
                let command = if *command == instant::InstantCommand::Repeat {
                    match &last_instant {
                        Some((c, at)) if at.elapsed() < Duration::from_secs(120) => c.clone(),
                        _ => return Err("Nothing recent to repeat".into()),
                    }
                } else {
                    command.clone()
                };
                let browser_only =
                    matches!(&command, instant::InstantCommand::Keys { browser_only: true, .. });
                let switch_target = match &command {
                    instant::InstantCommand::SwitchTo(name) => {
                        let windows: Vec<(WindowTarget, String)> = desktop::windows()
                            .into_iter()
                            .filter(|w| w.pid != std::process::id())
                            .map(|w| {
                                let path = desktop::process_path(w.pid);
                                (w, path)
                            })
                            .collect();
                        instant::pick_window(name, &windows).cloned()
                    }
                    _ => None,
                };
                let unresolved = matches!(&command, instant::InstantCommand::SwitchTo(_))
                    && switch_target.is_none();
                if (browser_only && !instant::is_browser(&desktop::process_path(job.target.pid)))
                    || unresolved
                {
                    // Not applicable here (no browser in front, no such window):
                    // let the AI work it out.
                    route = intent::Route::Reasoning;
                } else {
                    job.timing.set_path("instant");
                    let result =
                        run_instant(desktop, &control, &command, job.target.clone(), switch_target);
                    if result.is_ok() && command.repeatable() {
                        new_instant = Some(command);
                    }
                    return result;
                }
            }
            let mut brain: Box<dyn Brain> = match route {
                intent::Route::Instant(_) => unreachable!("handled above"),
                intent::Route::Dictate => {
                    job.timing.set_path("dictation");
                    Box::new(FixedBrain(Decision::Dictate))
                }
                intent::Route::LaunchApp(application) => {
                    job.timing.set_path("launch");
                    Box::new(FixedBrain(Decision::LaunchApp {
                        app_id: application.id,
                        app_name: application.name,
                    }))
                }
                intent::Route::Reasoning => {
                    let ai = crate::ai_config::load(&app)?;
                    if ai.provider == crate::ai_config::AiProvider::Jev {
                        return Err("Jev answers yes/no decisions only. Choose a planner model in AI Provider settings (Jev can be the decision model in Engine settings)".into());
                    }
                    crate::ai_config::api_key(ai.provider)?;
                    reasoning = true;
                    if config.planner == config::PlannerMode::Streaming {
                        job.timing.set_path("planner");
                        let mut planner = planner::ProviderPlanner { app: app.clone() };
                        let mut decider = decider::from_selection(config.decision.as_ref());
                        log::info!("planning with decider {}", decider.name());
                        return planner::run_plan(
                            &mut planner,
                            decider.as_mut(),
                            desktop,
                            &control,
                            &job.transcript,
                            job.target,
                            Limits::default(),
                        );
                    }
                    job.timing.set_path("classic");
                    Box::new(model::ProviderBrain { app: app.clone() })
                }
            };
            run_task(
                brain.as_mut(),
                desktop,
                &control,
                &job.transcript,
                job.target,
                Limits::default(),
            )
        })();
        if let Some(command) = new_instant {
            self.last_instant = Some((command, Instant::now()));
        }
        let outcome = match &result {
            Ok(_) => "completed",
            Err(_) if control.cancelled() => "cancelled",
            Err(_) => "failed",
        };
        if let Err(e) = &result {
            control.update(outcome, e, None, usize::MAX)
        }
        if reasoning
            && control.speak.load(Ordering::SeqCst)
            && !control.spoke.load(Ordering::SeqCst)
            && outcome != "cancelled"
        {
            match &result {
                Ok(summary) => crate::voice_out::speak(summary),
                Err(e) => crate::voice_out::speak(&format!("I couldn't finish. {e}")),
            }
        }
        engine.record_timing(job.timing.finish(outcome));
    }
}

impl Engine {
    pub fn start(app: tauri::AppHandle, catalog: catalog::AppCatalogHandle) -> EngineHandle {
        let (tx, rx) = mpsc::channel::<Msg>();
        let engine = Arc::new(Self {
            app: app.clone(),
            queue: tx,
            tasks: Mutex::new(Vec::new()),
            sequence: AtomicU64::new(chrono::Utc::now().timestamp_millis() as u64),
            capture: Mutex::new(None),
            recordings: Mutex::new(HashMap::new()),
            speech_end: Mutex::new(None),
            timings: timing::RecentTimings::default(),
        });
        let owner = Arc::downgrade(&engine);
        std::thread::spawn(move || {
            let mut worker = Worker {
                app,
                catalog,
                desktop: None,
                last_instant: None,
            };
            for msg in rx {
                let Some(engine) = owner.upgrade() else { break };
                match msg {
                    Msg::Prefetch(target) => worker.prefetch(&target),
                    Msg::Job(job) => worker.run(engine, job),
                }
            }
        });
        engine
    }
    fn record_timing(&self, record: timing::TimingRecord) {
        log::info!(
            "request timing task={} path={} outcome={} transcript_ms={:?} first_action_ms={:?} done_ms={:?} ai_calls={} observe_count={} elements_read_ms={}",
            record.task_id,
            record.path,
            record.outcome,
            record.transcript_ms,
            record.first_action_ms,
            record.done_ms,
            record.ai_calls,
            record.observe_count,
            record.elements_read_ms
        );
        if let Ok(dir) = self.app.path().app_data_dir() {
            if let Ok(mut f) = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(dir.join("engine-events.jsonl"))
            {
                let _ = writeln!(
                    f,
                    "{}",
                    serde_json::json!({"task_id":record.task_id,"timing":&record,"at":chrono::Utc::now().to_rfc3339()})
                );
            }
        }
        self.timings.push(record);
    }
    /// Recent request clocks (newest last) and their per-path medians.
    pub fn timings(&self) -> (Vec<timing::TimingRecord>, Vec<timing::TimingSummary>) {
        (self.timings.all(), self.timings.summary())
    }
    /// Push-to-talk released: the user finished speaking.
    pub fn mark_speech_end(&self) {
        *self.speech_end.lock().unwrap() = Some(Instant::now());
    }
    /// Push-to-talk pressed: remember the target window, and warm up while
    /// the user talks — read the window's elements and open a connection to
    /// the AI provider.
    pub fn capture_target(&self) {
        let target = desktop::foreground();
        *self.capture.lock().unwrap() = target.clone();
        if let Some(target) = target {
            if target.pid != std::process::id() {
                let _ = self.queue.send(Msg::Prefetch(target));
            }
        }
        if let Ok(ai) = crate::ai_config::load(&self.app) {
            http::preconnect(ai.provider);
        }
        if let Ok(Some(decision)) = config::load(&self.app).map(|c| c.decision) {
            http::preconnect(decision.provider);
        }
    }
    pub fn associate_recording(&self, path: String) {
        if let Some(target) = self
            .capture
            .lock()
            .unwrap()
            .take()
            .or_else(desktop::foreground)
        {
            self.recordings.lock().unwrap().insert(path, target);
        }
    }
    /// Drops the window captured for a recording that will not be transcribed.
    pub fn forget_recording(&self, path: &str) {
        self.recordings.lock().unwrap().remove(path);
    }
    pub fn submit_recording(&self, path: &str, transcript: String) -> Result<u64, String> {
        let target = self
            .recordings
            .lock()
            .unwrap()
            .remove(path)
            .or_else(desktop::foreground)
            .ok_or("No target application window")?;
        let origin = self
            .speech_end
            .lock()
            .unwrap()
            .take()
            .filter(|t| t.elapsed() < Duration::from_secs(120))
            .unwrap_or_else(Instant::now);
        self.submit_at(transcript, target, origin)
    }
    pub fn submit(&self, transcript: String, target: WindowTarget) -> Result<u64, String> {
        self.submit_at(transcript, target, Instant::now())
    }
    fn submit_at(
        &self,
        transcript: String,
        target: WindowTarget,
        origin: Instant,
    ) -> Result<u64, String> {
        if transcript.trim().is_empty() {
            return Err("Empty instruction".into());
        }
        let id = self.sequence.fetch_add(1, Ordering::SeqCst);
        let timing = Arc::new(timing::Timing::new(id, origin));
        timing.mark(timing::Stage::Transcript);
        let (tx, rx) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let snapshot = TaskSnapshot {
            id,
            transcript: transcript.clone(),
            status: "queued".into(),
            message: "Waiting for the desktop executor".into(),
            application: Some(target.title.clone()),
            steps: 0,
        };
        self.tasks.lock().unwrap().push(TaskEntry {
            snapshot: snapshot.clone(),
            cancel: cancel.clone(),
            reply: tx,
        });
        let _ = self.app.emit("engine-task", snapshot);
        self.queue
            .send(Msg::Job(Job {
                id,
                transcript,
                target,
                replies: rx,
                cancel,
                timing,
            }))
            .map_err(|_| "Engine worker stopped".to_string())?;
        Ok(id)
    }
    pub fn tasks(&self) -> Vec<TaskSnapshot> {
        self.tasks
            .lock()
            .unwrap()
            .iter()
            .rev()
            .take(100)
            .map(|t| t.snapshot.clone())
            .collect()
    }
    pub fn cancel(&self, id: u64) -> Result<(), String> {
        let mut tasks = self.tasks.lock().unwrap();
        let t = tasks
            .iter_mut()
            .find(|t| t.snapshot.id == id)
            .ok_or("Unknown task")?;
        t.cancel.store(true, Ordering::SeqCst);
        t.snapshot.status = "cancelled".into();
        t.snapshot.message = "Cancelled; no further actions will execute".into();
        let _ = self.app.emit("engine-task", &t.snapshot);
        Ok(())
    }
    pub fn resume(&self, id: u64, message: String, approved: bool) -> Result<(), String> {
        let mut tasks = self.tasks.lock().unwrap();
        let t = tasks
            .iter_mut()
            .find(|t| t.snapshot.id == id)
            .ok_or("Unknown task")?;
        if t.snapshot.status != "needs_clarification"
            && t.snapshot.status != "awaiting_confirmation"
        {
            return Err("Task is not paused".into());
        }
        if t.snapshot.status == "awaiting_confirmation" && !approved {
            return Err("Explicit approval is required".into());
        }
        t.reply
            .send(message)
            .map_err(|_| "Task is no longer waiting".to_string())?;
        t.snapshot.status = "resuming".into();
        let _ = self.app.emit("engine-task", &t.snapshot);
        Ok(())
    }
}
struct LiveControl {
    engine: EngineHandle,
    id: u64,
    cancel: Arc<AtomicBool>,
    replies: Mutex<mpsc::Receiver<String>>,
    timing: Arc<timing::Timing>,
    /// Speak replies aloud (Engine settings).
    speak: AtomicBool,
    /// A reply was already spoken for this request.
    spoke: AtomicBool,
}

#[derive(serde::Serialize, Clone)]
struct SayPayload<'a> {
    task_id: u64,
    text: &'a str,
}

impl TaskControl for LiveControl {
    fn say(&self, text: &str) {
        if self.cancelled() {
            return;
        }
        let _ = self.engine.app.emit(
            "engine-say",
            SayPayload {
                task_id: self.id,
                text,
            },
        );
        self.update("running", text, None, usize::MAX);
        if self.speak.load(Ordering::SeqCst) {
            self.spoke.store(true, Ordering::SeqCst);
            crate::voice_out::speak(text);
        }
    }
    fn timing(&self) -> Option<&timing::Timing> {
        Some(&self.timing)
    }
    fn record_action(&self, action: &Action) {
        let serialized = serde_json::to_value(action).unwrap_or_default();
        if let Ok(dir) = self.engine.app.path().app_data_dir() {
            if let Ok(mut f) = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(dir.join("engine-events.jsonl"))
            {
                let _ = writeln!(
                    f,
                    "{}",
                    serde_json::json!({"task_id":self.id,"action":serialized["kind"],"text_characters":serialized.get("text").and_then(|v|v.as_str()).map(|s|s.chars().count()),"at":chrono::Utc::now().to_rfc3339()})
                );
            }
        }
    }
    fn cancelled(&self) -> bool {
        self.cancel.load(Ordering::SeqCst)
    }
    fn update(&self, status: &str, message: &str, o: Option<&Observation>, steps: usize) {
        if self.cancelled() && status != "cancelled" {
            return;
        }
        let mut tasks = self.engine.tasks.lock().unwrap();
        if let Some(t) = tasks.iter_mut().find(|t| t.snapshot.id == self.id) {
            t.snapshot.status = status.into();
            t.snapshot.message = message.into();
            if let Some(o) = o {
                t.snapshot.application = Some(o.window.title.clone())
            }
            if steps != usize::MAX {
                t.snapshot.steps = steps
            }
            let _ = self.engine.app.emit("engine-task", &t.snapshot);
            crate::overlay::show(&self.engine.app);
            if ["completed", "failed", "cancelled"].contains(&status) {
                crate::overlay::schedule_hide(&self.engine.app);
            }
            if let Ok(dir) = self.engine.app.path().app_data_dir() {
                if let Ok(mut f) = std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(dir.join("engine-events.jsonl"))
                {
                    let _ = writeln!(
                        f,
                        "{}",
                        serde_json::json!({"task_id":self.id,"status":status,"steps":t.snapshot.steps,"at":chrono::Utc::now().to_rfc3339()})
                    );
                }
            }
        }
    }
    fn pause(&self, message: &str, confirmation: bool) -> Result<String, String> {
        self.update(
            if confirmation {
                "awaiting_confirmation"
            } else {
                "needs_clarification"
            },
            message,
            None,
            usize::MAX,
        );
        // The overlay presents approvals and clarification prompts in place;
        // keep Settings out of the task interaction flow.
        crate::overlay::show(&self.engine.app);
        let _ = self.engine.app.emit("engine-needs-attention", self.id);
        loop {
            if self.cancelled() {
                return Err("Cancelled".into());
            }
            match self
                .replies
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_millis(100))
            {
                Ok(s) => return Ok(s),
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(_) => return Err("Task reply channel closed".into()),
            }
        }
    }
}
