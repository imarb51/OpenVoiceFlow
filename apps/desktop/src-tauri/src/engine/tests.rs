use super::*;
use serde_json::json;
use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
fn target() -> WindowTarget {
    WindowTarget {
        handle: 1,
        pid: 10,
        title: "Editor".into(),
    }
}
fn observation(id: u64, w: WindowTarget) -> Observation {
    Observation {
        id,
        window: w,
        bounds: Bounds {
            x: -500,
            y: 50,
            width: 1000,
            height: 700,
        },
        scale: 1.5,
        controls: vec![Control {
            id: format!("{id}:edit"),
            name: "Document".into(),
            role: "50004".into(),
            bounds: Bounds {
                x: -480,
                y: 80,
                width: 900,
                height: 500,
            },
            editable: true,
            value: Some(String::new()),
        }],
        accessibility_error: None,
        screenshot: None,
    }
}
struct FakeDesktop {
    sequence: u64,
    actions: Vec<Action>,
    text: String,
    released: bool,
    fail: usize,
}
impl FakeDesktop {
    fn new() -> Self {
        Self {
            sequence: 0,
            actions: vec![],
            text: String::new(),
            released: false,
            fail: 0,
        }
    }
}
impl Desktop for FakeDesktop {
    fn catalog(&self) -> Vec<Application> {
        vec![Application {
            id: "editor".into(),
            name: "Editor".into(),
            executable: "editor.exe".into(),
            arguments: vec![],
        }]
    }
    fn observe(&mut self, w: &WindowTarget, image: bool) -> Result<Observation, String> {
        self.sequence += 1;
        let mut o = observation(self.sequence, w.clone());
        o.controls[0].value = Some(self.text.clone());
        if image {
            o.screenshot = Some("png".into())
        }
        Ok(o)
    }
    fn execute(&mut self, a: &Action, o: &Observation) -> Result<WindowTarget, String> {
        self.actions.push(a.clone());
        if self.fail > 0 {
            self.fail -= 1;
            return Err("Uncertain result".into());
        }
        match a {
            Action::TypeText {
                observation_id,
                text,
                ..
            } => {
                if *observation_id != o.id {
                    return Err("Stale observation".into());
                }
                self.text.push_str(text)
            }
            Action::Key { observation_id, .. } => {
                if *observation_id != o.id {
                    return Err("Stale observation".into());
                }
            }
            _ => {}
        }
        Ok(o.window.clone())
    }
    fn release_keys(&mut self) {
        self.released = true;
    }
}
struct Script {
    decisions: VecDeque<Result<Decision, String>>,
    cancel_on_decide: Option<Arc<AtomicBool>>,
    seen_history: usize,
}
impl Script {
    fn new(d: Vec<Decision>) -> Self {
        Self {
            decisions: d.into_iter().map(Ok).collect(),
            cancel_on_decide: None,
            seen_history: 0,
        }
    }
}
impl Brain for Script {
    fn decide(
        &mut self,
        _: &str,
        _: &WindowTarget,
        _: &[Application],
        o: &Observation,
        h: &[Turn],
    ) -> Result<Decision, String> {
        self.seen_history = h.len();
        if let Some(c) = &self.cancel_on_decide {
            c.store(true, Ordering::SeqCst)
        }
        let mut d = self.decisions.pop_front().ok_or("Script exhausted")??;
        if let Decision::Completed { evidence, .. } = &mut d {
            if evidence == "Observed field contains requested text" {
                *evidence = format!("Control {} contains requested text", o.controls[0].id);
            }
        }
        if let Decision::Act {
            action:
                Action::TypeText {
                    observation_id,
                    control_id,
                    ..
                },
            ..
        } = &mut d
        {
            if *observation_id == u64::MAX {
                *observation_id = o.id;
                *control_id = Some(o.controls[0].id.clone())
            }
        }
        Ok(d)
    }
}
struct ControlStub {
    cancel: Arc<AtomicBool>,
    pauses: Cell<usize>,
    statuses: RefCell<Vec<String>>,
}
impl ControlStub {
    fn new() -> Self {
        Self {
            cancel: Arc::new(AtomicBool::new(false)),
            pauses: Cell::new(0),
            statuses: RefCell::new(vec![]),
        }
    }
}
impl TaskControl for ControlStub {
    fn cancelled(&self) -> bool {
        self.cancel.load(Ordering::SeqCst)
    }
    fn update(&self, s: &str, _: &str, _: Option<&Observation>, _: usize) {
        self.statuses.borrow_mut().push(s.into())
    }
    fn pause(&self, _: &str, _: bool) -> Result<String, String> {
        self.pauses.set(self.pauses.get() + 1);
        Ok("User resumed".into())
    }
}
fn text(s: &str) -> Decision {
    Decision::Act {
        summary: "Type requested text".into(),
        consequential: false,
        action: Action::TypeText {
            observation_id: u64::MAX,
            control_id: None,
            text: s.into(),
        },
    }
}
#[test]
fn dictation_inserts_exact_transcript_once_and_stops() {
    let mut b = Script::new(vec![
        Decision::Dictate,
        Decision::Act {
            summary: "This must not run after dictation".into(),
            consequential: false,
            action: Action::OpenApp {
                app_id: "editor".into(),
            },
        },
    ]);
    let mut d = FakeDesktop::new();
    let c = ControlStub::new();
    assert!(run_task(
        &mut b,
        &mut d,
        &c,
        "Hi there, can you tell me what is happening?",
        target(),
        Limits::default()
    )
    .is_ok());
    assert_eq!(d.text, "Hi there, can you tell me what is happening?");
    assert_eq!(d.actions.len(), 1);
    assert!(matches!(d.actions[0], Action::TypeText { .. }));
    assert_eq!(c.pauses.get(), 0);
}

#[test]
fn direct_app_launch_runs_without_approval_or_provider_roundtrip() {
    let mut b = Script::new(vec![
        Decision::LaunchApp {
            app_id: "editor".into(),
            app_name: "Notepad".into(),
        },
        Decision::Unable {
            reason: "This must not be requested after launching".into(),
        },
    ]);
    let mut d = FakeDesktop::new();
    let c = ControlStub::new();
    assert!(run_task(
        &mut b,
        &mut d,
        &c,
        "Open Notepad",
        target(),
        Limits::default()
    )
    .is_ok());
    assert!(matches!(d.actions.as_slice(), [Action::OpenApp { app_id }] if app_id == "editor"));
    assert_eq!(c.pauses.get(), 0);
}

#[test]
fn routine_desktop_command_does_not_wait_for_approval() {
    let mut b = Script::new(vec![
        Decision::Act {
            summary: "Open the browser".into(),
            consequential: false,
            action: Action::OpenApp {
                app_id: "editor".into(),
            },
        },
        done(),
    ]);
    let mut d = FakeDesktop::new();
    let c = ControlStub::new();
    assert!(run_task(
        &mut b,
        &mut d,
        &c,
        "Open the browser",
        target(),
        Limits::default()
    )
    .is_ok());
    assert_eq!(c.pauses.get(), 0);
    assert_eq!(d.actions.len(), 1);
}

fn done() -> Decision {
    Decision::Completed {
        summary: "Finished".into(),
        evidence: "Observed field contains requested text".into(),
    }
}
#[test]
fn ordinary_dictation_and_multiple_actions_are_model_driven() {
    let mut b = Script::new(vec![
        Decision::Act {
            summary: "Open editor".into(),
            consequential: false,
            action: Action::OpenApp {
                app_id: "editor".into(),
            },
        },
        text("Hello"),
        done(),
    ]);
    let mut d = FakeDesktop::new();
    let c = ControlStub::new();
    assert!(run_task(
        &mut b,
        &mut d,
        &c,
        "Open editor and write Hello",
        target(),
        Limits::default()
    )
    .is_ok());
    assert_eq!(d.text, "Hello");
    assert_eq!(d.actions.len(), 2);
    assert_eq!(b.seen_history, 2);
    assert!(d.released);
}
#[test]
fn clarification_resumes_with_history() {
    let mut b = Script::new(vec![
        Decision::NeedsClarification {
            question: "Which track?".into(),
        },
        text("Arzu"),
        done(),
    ]);
    let mut d = FakeDesktop::new();
    let c = ControlStub::new();
    assert!(run_task(&mut b, &mut d, &c, "Play Arzu", target(), Limits::default()).is_ok());
    assert_eq!(c.pauses.get(), 1);
    assert_eq!(d.text, "Arzu");
}
#[test]
fn consequential_action_executes_only_after_exact_action_approval() {
    let action = Decision::Act {
        summary: "Send requested message".into(),
        consequential: true,
        action: Action::Key {
            observation_id: 1,
            keys: vec!["Enter".into()],
        },
    };
    let mut b = Script::new(vec![action, done()]);
    let mut d = FakeDesktop::new();
    let c = ControlStub::new();
    assert!(run_task(&mut b, &mut d, &c, "Send", target(), Limits::default()).is_ok());
    assert_eq!(c.pauses.get(), 1);
    assert_eq!(d.actions.len(), 1);
}
#[test]
fn late_model_response_cannot_act_after_cancel() {
    let c = ControlStub::new();
    let mut b = Script::new(vec![text("no")]);
    b.cancel_on_decide = Some(c.cancel.clone());
    let mut d = FakeDesktop::new();
    assert_eq!(
        run_task(&mut b, &mut d, &c, "dictation", target(), Limits::default()).unwrap_err(),
        "Cancelled"
    );
    assert!(d.actions.is_empty());
    assert!(d.released);
}
#[test]
fn provider_failure_never_pastes_transcript() {
    let mut b = Script::new(vec![]);
    b.decisions.push_back(Err("Provider unavailable".into()));
    let mut d = FakeDesktop::new();
    assert!(run_task(
        &mut b,
        &mut d,
        &ControlStub::new(),
        "open app",
        target(),
        Limits::default()
    )
    .is_err());
    assert!(d.text.is_empty());
    assert!(d.released);
}
#[test]
fn stale_targets_are_reobserved_and_can_be_corrected() {
    let mut b = Script::new(vec![
        Decision::Act {
            summary: "stale".into(),
            consequential: false,
            action: Action::TypeText {
                observation_id: 0,
                control_id: None,
                text: "wrong".into(),
            },
        },
        text("correct"),
        done(),
    ]);
    let mut d = FakeDesktop::new();
    assert!(run_task(
        &mut b,
        &mut d,
        &ControlStub::new(),
        "type",
        target(),
        Limits::default()
    )
    .is_ok());
    assert_eq!(d.text, "correct");
    assert!(d.sequence >= 3);
}
#[test]
fn action_recovery_is_bounded() {
    let mut b = Script::new(vec![text("x"), text("x"), text("x"), text("x")]);
    let mut d = FakeDesktop::new();
    d.fail = 10;
    assert!(run_task(
        &mut b,
        &mut d,
        &ControlStub::new(),
        "type",
        target(),
        Limits::default()
    )
    .unwrap_err()
    .contains("recovery limit"));
    assert_eq!(d.actions.len(), 3);
}
#[test]
fn action_and_time_limits_stop_execution() {
    let mut b = Script::new(vec![text("a"), text("b")]);
    let mut d = FakeDesktop::new();
    assert!(run_task(
        &mut b,
        &mut d,
        &ControlStub::new(),
        "type",
        target(),
        Limits {
            actions: 1,
            ..Limits::default()
        }
    )
    .is_err());
    assert_eq!(d.text, "a");
    let mut b = Script::new(vec![text("never")]);
    assert!(run_task(
        &mut b,
        &mut d,
        &ControlStub::new(),
        "type",
        target(),
        Limits {
            active_time: Duration::ZERO,
            ..Limits::default()
        }
    )
    .is_err());
    assert_eq!(d.text, "a");
}
#[test]
fn completion_requires_evidence() {
    let mut b = Script::new(vec![Decision::Completed {
        summary: "Done".into(),
        evidence: "".into(),
    }]);
    assert!(run_task(
        &mut b,
        &mut FakeDesktop::new(),
        &ControlStub::new(),
        "test",
        target(),
        Limits::default()
    )
    .is_err());
}
#[test]
fn malformed_actions_and_unknown_tools_are_rejected() {
    use crate::ai_config::AiProvider;
    for args in [
        json!({"kind":"act","summary":"test","consequential":false,"action":{"kind":"shell","command":"bad"}}),
        json!({"kind":"act","summary":"test","consequential":false,"action":{"kind":"type_text","observation_id":1,"text":"x","extra":true}}),
    ] {
        let response = json!({"choices":[{"message":{"tool_calls":[{"function":{"name":"engine_decision","arguments":args.to_string()}}]}}]});
        assert!(model::parse(AiProvider::Groq, response).is_err());
    }
}
#[test]
fn adapters_preserve_tool_results_and_images() {
    use crate::ai_config::AiProvider;
    let mut o = observation(1, target());
    o.screenshot = Some("png-base64".into());
    let history = vec![Turn {
        decision: Some(text("Hello")),
        result: "Inserted".into(),
    }];
    for p in [AiProvider::Ollama, AiProvider::Groq, AiProvider::Anthropic] {
        let (_, body) = model::request(p, "model", json!({"task":"test"}), &o, &history).unwrap();
        let s = body.to_string();
        assert!(s.contains("Inserted"));
        assert!(s.contains("png-base64"));
        assert!(s.contains(if p == AiProvider::Anthropic {
            "tool_result"
        } else {
            "tool_call_id"
        }));
    }
    assert!(model::request(AiProvider::Jev, "model", json!({}), &o, &[]).is_err());
}

#[test]
fn ollama_uses_local_openai_compatible_tool_endpoint() {
    use crate::ai_config::{AiProvider, OLLAMA_BASE_URL};

    let (url, body) = model::request(
        AiProvider::Ollama,
        "gemma4:12b",
        json!({"task":"connection test"}),
        &observation(1, target()),
        &[],
    )
    .unwrap();

    assert_eq!(url, format!("{OLLAMA_BASE_URL}/v1/chat/completions"));
    assert_eq!(body["model"], "gemma4:12b");
    assert_eq!(body["tool_choice"], "required");
    assert_eq!(body["parallel_tool_calls"], false);
}

#[test]
#[ignore = "requires local Ollama; set OPENVOICEFLOW_OLLAMA_TEST_MODEL to a local model tag"]
fn ollama_local_connection_acceptance() {
    use crate::ai_config::AiProvider;
    let model = std::env::var("OPENVOICEFLOW_OLLAMA_TEST_MODEL")
        .unwrap_or_else(|_| "gemma4:12b".to_string());
    model::connection_test(AiProvider::Ollama, &model).unwrap();
}
#[test]
fn adapter_http_roundtrip_with_mock_provider() {
    use crate::ai_config::AiProvider;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    for provider in [AiProvider::Ollama, AiProvider::Groq, AiProvider::Anthropic] {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let response=if provider==AiProvider::Anthropic{json!({"content":[{"type":"tool_use","name":"engine_decision","input":{"kind":"unable","reason":"mock"}}]})}else{json!({"choices":[{"message":{"tool_calls":[{"function":{"name":"engine_decision","arguments":"{\"kind\":\"unable\",\"reason\":\"mock\"}"}}]}}]})}.to_string();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buffer = [0u8; 8192];
            let _ = stream.read(&mut buffer).unwrap();
            write!(stream,"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",response.len(),response).unwrap();
        });
        let result = model::post(
            &format!("http://{address}"),
            "test-key",
            provider,
            json!({"model":"mock"}),
        )
        .unwrap();
        assert!(matches!(
            model::parse(provider, result).unwrap(),
            Decision::Unable { .. }
        ));
        server.join().unwrap();
    }
}

/// Explicit opt-in desktop acceptance checks. These use the configured provider
/// and real application context. Never run as part of the default unit suite.
struct LiveBrain;
impl Brain for LiveBrain {
    fn decide(
        &mut self,
        t: &str,
        w: &WindowTarget,
        a: &[Application],
        o: &Observation,
        h: &[Turn],
    ) -> Result<Decision, String> {
        let dir = std::path::PathBuf::from(std::env::var("APPDATA").map_err(|e| e.to_string())?)
            .join("com.openvoiceflow.app");
        let primary: crate::ai_config::AiConfig = serde_json::from_str(
            &std::fs::read_to_string(dir.join("ai-config.json")).map_err(|e| e.to_string())?,
        )
        .map_err(|e| e.to_string())?;
        let engine: config::EngineConfig = std::fs::read_to_string(dir.join("engine-config.json"))
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
        model::decide_with_settings(
            config::ModelSelection {
                provider: primary.provider,
                model: primary.model,
            },
            engine.vision,
            t,
            w,
            a,
            o,
            h,
        )
    }
}
struct LiveControl {
    last: RefCell<Option<Observation>>,
}
impl TaskControl for LiveControl {
    fn record_action(&self, action: &Action) {
        match action {
            Action::FindApps { query } => eprintln!("Application lookup: {query}"),
            Action::OpenApp { app_id } => eprintln!("Opening catalog ID: {app_id}"),
            _ => {}
        }
    }
    fn cancelled(&self) -> bool {
        false
    }
    fn update(&self, status: &str, message: &str, o: Option<&Observation>, steps: usize) {
        eprintln!("{status} ({steps} actions): {message}");
        if let Some(o) = o {
            *self.last.borrow_mut() = Some(o.clone());
        }
    }
    fn pause(&self, message: &str, _: bool) -> Result<String, String> {
        Err(format!("Manual input required: {message}"))
    }
}
fn live(instruction: &str) -> (String, Observation) {
    let apps = desktop::discover(&[]);
    let target = desktop::windows()
        .into_iter()
        .find(|w| w.title.contains("Google Chrome"))
        .or_else(|| {
            desktop::windows()
                .into_iter()
                .find(|w| w.title.contains("Notepad"))
        })
        .or_else(desktop::foreground)
        .expect("An application window is required");
    let control = LiveControl {
        last: RefCell::new(None),
    };
    let mut desktop = desktop::NativeDesktop::new(apps, Arc::new(AtomicBool::new(false))).unwrap();
    let summary = run_task(
        &mut LiveBrain,
        &mut desktop,
        &control,
        instruction,
        target,
        Limits::default(),
    )
    .expect("Live acceptance task did not finish");
    (
        summary,
        control
            .last
            .into_inner()
            .expect("Missing final observation"),
    )
}
#[test]
#[ignore = "uses real desktop and configured paid provider"]
fn live_notepad_acceptance() {
    let marker = format!(
        "OpenVoiceFlow engine acceptance check {}",
        chrono::Utc::now().timestamp_millis()
    );
    let text = format!(
        "{} {marker}",
        std::env::var("OVF_LIVE_INSTRUCTION").unwrap_or_else(|_| "Open Notepad and type".into())
    );
    let clipboard_before = arboard::Clipboard::new().unwrap().get_text().ok();
    let (_, o) = live(&text);
    assert!(
        o.controls
            .iter()
            .any(|c| c.value.as_deref().unwrap_or("").contains(&marker)),
        "Requested text must be observed in Notepad"
    );
    assert!(
        arboard::Clipboard::new().unwrap().get_text().ok() == clipboard_before,
        "Clipboard text must be restored after typing"
    );
}
#[test]
#[ignore = "uses real Chrome, Spotify account and configured paid provider"]
fn live_spotify_acceptance() {
    let(_,o)=live("Open Chrome, open Spotify in Chrome's web player, use my existing signed-in account, and play Arzu. Keep this workflow in Chrome. If the track is ambiguous, search first and ask which artist instead of guessing.");
    let visible = o
        .controls
        .iter()
        .map(|c| format!("{} {}", c.name, c.value.as_deref().unwrap_or("")))
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase();
    assert!(
        desktop::process_path(o.window.pid)
            .to_lowercase()
            .ends_with("\\chrome.exe"),
        "The requested workflow must stay inside Chrome"
    );
    assert!(
        visible.contains("arzu") && visible.contains("pause"),
        "Must observe the matching track and active playback, not merely a successful click"
    );
}

#[test]
fn pointer_coordinates_handle_negative_monitors_and_physical_scaling() {
    let o = observation(1, target());
    assert_eq!(
        desktop::screen_point(&o.bounds, 100, 200).unwrap(),
        (-400, 250)
    );
    assert!(desktop::screen_point(&o.bounds, -1, 0).is_err());
    assert!(desktop::screen_point(&o.bounds, 1000, 0).is_err());
    assert!(desktop::screen_point(&o.bounds, 0, 700).is_err());
}
#[test]
fn packaged_apps_match_process_identity_not_window_titles() {
    let app = Application {
        id: "installed-1".into(),
        name: "Notepad".into(),
        executable: "explorer.exe".into(),
        arguments: vec!["shell:AppsFolder\\Microsoft.WindowsNotepad_8wekyb3d8bbwe!App".into()],
    };
    assert!(!desktop::application_matches_process(
        &app,
        r"C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe"
    ));
    assert!(desktop::application_matches_process(
        &app,
        r"C:\Program Files\WindowsApps\Microsoft.WindowsNotepad_11.0_x64__8wekyb3d8bbwe\Notepad\Notepad.exe"
    ));
    assert!(!desktop::application_matches_process(&app, ""));
}
#[test]
fn vision_requires_configuration_before_reading_any_credentials() {
    let mut o = observation(1, target());
    o.screenshot = Some("image".into());
    let error = model::decide_with_settings(
        config::ModelSelection {
            provider: crate::ai_config::AiProvider::Groq,
            model: "text-model".into(),
        },
        None,
        "task",
        &target(),
        &[],
        &o,
        &[],
    )
    .unwrap_err();
    assert!(error.starts_with("NEEDS_CONFIGURATION:"));
}
#[test]
fn flat_tools_decode_without_permissive_extra_arguments() {
    let dictate = json!({"choices":[{"message":{"tool_calls":[{"function":{"name":"dictate","arguments":"{}"}}]}}]});
    assert!(matches!(
        model::parse(crate::ai_config::AiProvider::Groq, dictate).unwrap(),
        Decision::Dictate
    ));
    let response = json!({"choices":[{"message":{"tool_calls":[{"function":{"name":"type_text","arguments":json!({"summary":"Type","consequential":false,"control_id":null,"text":"Hello"}).to_string()}}]}}]});
    assert!(matches!(
        model::parse_for_observation(crate::ai_config::AiProvider::Groq, response, 42).unwrap(),
        Decision::Act {
            action: Action::TypeText {
                observation_id: 42,
                ..
            },
            ..
        }
    ));
    let stale = json!({"choices":[{"message":{"tool_calls":[{"function":{"name":"type_text","arguments":json!({"summary":"Type","consequential":false,"observation_id":1,"text":"Hello"}).to_string()}}]}}]});
    assert!(model::parse_for_observation(crate::ai_config::AiProvider::Groq, stale, 42).is_err());
    let response = json!({"choices":[{"message":{"tool_calls":[{"function":{"name":"unknown_command","arguments":"{}"}}]}}]});
    assert!(model::parse(crate::ai_config::AiProvider::Groq, response).is_err());
}

#[test]
fn instant_commands_run_one_grounded_action_without_a_model() {
    use instant::InstantCommand as C;
    let cases: Vec<(C, fn(&Action) -> bool)> = vec![
        (C::Scroll { dx: 0, dy: 5 }, |a| matches!(a, Action::Scroll { dy: 5, .. })),
        (
            C::Keys { keys: vec!["ctrl".into(), "t".into()], label: "New tab".into(), browser_only: true },
            |a| matches!(a, Action::Key { keys, .. } if keys == &["ctrl", "t"]),
        ),
        (C::Type("Hello, World".into()), |a| matches!(a, Action::TypeText { text, control_id: None, .. } if text == "Hello, World")),
        (C::OpenUrl("https://example.com".into()), |a| matches!(a, Action::OpenUrl { .. })),
        (C::OpenFolder("downloads".into()), |a| matches!(a, Action::OpenFolder { .. })),
        (C::Window("maximize".into()), |a| matches!(a, Action::WindowCommand { .. })),
    ];
    for (command, expected) in cases {
        let mut d = FakeDesktop::new();
        let c = ControlStub::new();
        run_instant(&mut d, &c, &command, target(), None).unwrap();
        assert_eq!(d.actions.len(), 1, "{command:?}");
        assert!(expected(&d.actions[0]), "{command:?} -> {:?}", d.actions[0]);
        assert!(d.released);
        assert_eq!(c.statuses.borrow().last().unwrap(), "completed");
        assert_eq!(c.pauses.get(), 0);
    }
    // Typed text targets the current observation, never a stale one.
    let mut d = FakeDesktop::new();
    run_instant(&mut d, &ControlStub::new(), &C::Type("x".into()), target(), None).unwrap();
    assert_eq!(d.text, "x");
}

#[test]
fn instant_switch_requires_a_resolved_window_and_cancel_stops_it() {
    use instant::InstantCommand as C;
    let mut d = FakeDesktop::new();
    let err = run_instant(&mut d, &ControlStub::new(), &C::SwitchTo("spotify".into()), target(), None)
        .unwrap_err();
    assert!(err.contains("spotify"));
    assert!(d.actions.is_empty());
    let other = WindowTarget { handle: 9, pid: 99, title: "Spotify".into() };
    run_instant(&mut d, &ControlStub::new(), &C::SwitchTo("spotify".into()), target(), Some(other.clone()))
        .unwrap();
    assert!(matches!(&d.actions[0], Action::FocusWindow { window } if *window == other));
    let c = ControlStub::new();
    c.cancel.store(true, Ordering::SeqCst);
    let mut d = FakeDesktop::new();
    assert!(run_instant(&mut d, &c, &C::Scroll { dx: 0, dy: 1 }, target(), None).is_err());
    assert!(d.actions.is_empty());
}

// ───────────── streaming planner (S3) and decider (S4) ─────────────

use planner::{PlanEvent, PlanRequest, PlanStream, Planner};

/// Fake streaming planner: each turn replies with scripted text, delivered in
/// small fragments with an optional delay, like a real token stream.
struct StreamScript {
    turns: VecDeque<Vec<&'static str>>,
    requests: Vec<PlanRequest>,
    delay: Duration,
    fragment: usize,
    /// Model latency before the first token of each turn.
    first_delay: Duration,
}
impl StreamScript {
    fn new(turns: Vec<Vec<&'static str>>) -> Self {
        Self { turns: turns.into(), requests: vec![], delay: Duration::ZERO, fragment: 5, first_delay: Duration::ZERO }
    }
}
impl Planner for StreamScript {
    fn start(&mut self, request: &PlanRequest) -> Result<PlanStream, String> {
        self.requests.push(request.clone());
        let lines = self.turns.pop_front().ok_or("Planner script exhausted")?;
        let (tx, rx) = mpsc::channel();
        let abort = Arc::new(AtomicBool::new(false));
        let stop = abort.clone();
        let (delay, fragment, first_delay) = (self.delay, self.fragment, self.first_delay);
        std::thread::spawn(move || {
            std::thread::sleep(first_delay);
            let text = lines.iter().map(|l| format!("{l}\n")).collect::<String>();
            let chars: Vec<char> = text.chars().collect();
            for piece in chars.chunks(fragment) {
                if stop.load(Ordering::SeqCst) {
                    return;
                }
                std::thread::sleep(delay);
                if tx.send(PlanEvent::Text(piece.iter().collect())).is_err() {
                    return;
                }
            }
            let _ = tx.send(PlanEvent::End);
        });
        Ok(PlanStream { events: rx, abort })
    }
    fn uses_model(&self) -> bool {
        false
    }
}

/// Desktop with a search box, a Send button and a result label.
struct PlanDesktop {
    inner: FakeDesktop,
    changed: bool,
    send_clicked: bool,
}
impl PlanDesktop {
    fn new() -> Self {
        Self { inner: FakeDesktop::new(), changed: false, send_clicked: false }
    }
}
impl Desktop for PlanDesktop {
    fn catalog(&self) -> Vec<Application> {
        self.inner.catalog()
    }
    fn observe(&mut self, w: &WindowTarget, image: bool) -> Result<Observation, String> {
        let mut o = self.inner.observe(w, image)?;
        let id = o.id;
        let bounds = |x| Bounds { x, y: 100, width: 80, height: 30 };
        o.controls.push(Control { id: format!("{id}:send"), name: "Send".into(), role: "50000".into(), bounds: bounds(0), editable: false, value: None });
        o.controls.push(Control { id: format!("{id}:next"), name: "Next".into(), role: "50000".into(), bounds: bounds(100), editable: false, value: None });
        o.controls.push(Control { id: format!("{id}:odd"), name: "Frobnicate".into(), role: "50000".into(), bounds: bounds(200), editable: false, value: None });
        if self.send_clicked {
            o.controls.push(Control { id: format!("{id}:status"), name: "Message sent".into(), role: "50020".into(), bounds: bounds(300), editable: false, value: None });
        }
        self.changed = false;
        Ok(o)
    }
    fn execute(&mut self, a: &Action, o: &Observation) -> Result<WindowTarget, String> {
        if let Action::Pointer { control_id: Some(id), observation_id, .. } = a {
            if *observation_id != o.id || !o.controls.iter().any(|c| &c.id == id) {
                return Err("Stale observation".into());
            }
            if id.ends_with(":send") {
                self.send_clicked = true;
            }
        }
        self.changed = true;
        self.inner.execute(a, o)
    }
    fn release_keys(&mut self) {
        self.inner.release_keys()
    }
    fn ui_changed_since(&self, o: &Observation) -> bool {
        self.changed || o.id != self.inner.sequence
    }
}

/// Decider that records questions and answers from a script.
struct ScriptDecider {
    risky_answers: VecDeque<bool>,
    done_answers: VecDeque<bool>,
    risky_asked: Vec<String>,
    done_asked: usize,
}
impl ScriptDecider {
    fn new(risky: Vec<bool>, done: Vec<bool>) -> Self {
        Self { risky_answers: risky.into(), done_answers: done.into(), risky_asked: vec![], done_asked: 0 }
    }
}
impl decider::Decider for ScriptDecider {
    fn name(&self) -> String {
        "script".into()
    }
    fn uses_model(&self) -> bool {
        true
    }
    fn risky(&mut self, _: &str, step: &str, _: &str) -> Result<bool, String> {
        self.risky_asked.push(step.to_string());
        Ok(self.risky_answers.pop_front().unwrap_or(false))
    }
    fn done(&mut self, _: &decider::DoneEvidence) -> Result<decider::Verdict, String> {
        self.done_asked += 1;
        let done = self.done_answers.pop_front().unwrap_or(true);
        Ok(decider::Verdict { done, reason: if done { "ok".into() } else { "result not visible".into() } })
    }
}

fn plan(planner: &mut StreamScript, d: &mut PlanDesktop, c: &ControlStub, task: &str) -> Result<String, String> {
    planner::run_plan(planner, &mut decider::LocalDecider, d, c, task, target(), Limits::default())
}

#[test]
fn one_planner_call_runs_several_streamed_steps() {
    let mut p = StreamScript::new(vec![vec![
        "type #1 \"weather in Delhi\"",
        "press enter",
        "click #3",
        "done \"Searched for the weather\"",
    ]]);
    let mut d = PlanDesktop::new();
    let c = ControlStub::new();
    let summary = plan(&mut p, &mut d, &c, "search the weather in Delhi").unwrap();
    assert_eq!(summary, "Searched for the weather");
    assert_eq!(p.requests.len(), 1, "one model call for the whole task");
    assert_eq!(d.inner.actions.len(), 3);
    assert!(matches!(&d.inner.actions[0], Action::TypeText { control_id: Some(id), text, .. } if id.ends_with(":edit") && text == "weather in Delhi"));
    assert!(matches!(&d.inner.actions[1], Action::Key { keys, .. } if keys == &["enter"]));
    assert!(matches!(&d.inner.actions[2], Action::Pointer { control_id: Some(id), .. } if id.ends_with(":next")));
    assert_eq!(c.pauses.get(), 0);
    assert!(d.inner.released);
    let request = &p.requests[0];
    assert!(request.elements.contains("#1 edit \"Document\""), "{}", request.elements);
    assert!(request.elements.contains("#2 button \"Send\""));
}

#[test]
fn risky_steps_wait_for_approval_and_are_rebound() {
    // "Send" is risky by local rules; approval re-reads the window first.
    let mut p = StreamScript::new(vec![vec!["click #2", "done \"Sent\""]]);
    let mut d = PlanDesktop::new();
    let c = ControlStub::new();
    plan(&mut p, &mut d, &c, "send it").unwrap();
    assert_eq!(c.pauses.get(), 1);
    assert!(c.statuses.borrow().iter().any(|s| s == "executing"));
    match &d.inner.actions[0] {
        Action::Pointer { observation_id, control_id: Some(id), .. } => {
            assert!(id.ends_with(":send"));
            assert!(id.starts_with(&format!("{observation_id}:")), "rebound to the fresh read");
        }
        other => panic!("unexpected {other:?}"),
    }
    // The planner's own ! mark asks too, even for a harmless-looking button.
    let mut p = StreamScript::new(vec![vec!["click! #3", "done"]]);
    let c = ControlStub::new();
    plan(&mut p, &mut PlanDesktop::new(), &c, "next").unwrap();
    assert_eq!(c.pauses.get(), 1);
}

#[test]
fn unclear_steps_go_to_the_decider_only_when_one_is_configured() {
    let mut p = StreamScript::new(vec![vec!["click #4", "done"]]);
    let mut d = PlanDesktop::new();
    let c = ControlStub::new();
    let mut decider = ScriptDecider::new(vec![true], vec![true]);
    planner::run_plan(&mut p, &mut decider, &mut d, &c, "frobnicate", target(), Limits::default()).unwrap();
    assert_eq!(decider.risky_asked, vec!["click #4"]);
    assert_eq!(c.pauses.get(), 1, "decider said risky → user asked");
    // Clear cases never reach the decider.
    let mut p = StreamScript::new(vec![vec!["click #3", "press tab", "done"]]);
    let mut decider = ScriptDecider::new(vec![], vec![true]);
    planner::run_plan(&mut p, &mut decider, &mut PlanDesktop::new(), &ControlStub::new(), "next", target(), Limits::default()).unwrap();
    assert!(decider.risky_asked.is_empty());
    // Offline: unclear steps run without asking (the planner's ! is trusted).
    let mut p = StreamScript::new(vec![vec!["click #4", "done"]]);
    let c = ControlStub::new();
    plan(&mut p, &mut PlanDesktop::new(), &c, "frobnicate").unwrap();
    assert_eq!(c.pauses.get(), 0);
}

#[test]
fn done_is_checked_by_the_decider_and_rejection_replans() {
    let mut p = StreamScript::new(vec![
        vec!["press tab", "done \"Finished\""],
        vec!["click #3", "done \"Finished now\""],
    ]);
    let mut d = PlanDesktop::new();
    let mut decider = ScriptDecider::new(vec![], vec![false, true]);
    let summary = planner::run_plan(&mut p, &mut decider, &mut d, &ControlStub::new(), "task", target(), Limits::default()).unwrap();
    assert_eq!(summary, "Finished now");
    assert_eq!(decider.done_asked, 2);
    assert_eq!(p.requests.len(), 2);
    assert!(p.requests[1].log.iter().any(|l| l.contains("not accepted: result not visible")), "{:?}", p.requests[1].log);
    // Offline: a done with nothing run is rejected once, then accepted.
    let mut p = StreamScript::new(vec![vec!["done"], vec!["done \"Nothing to do\""]]);
    assert_eq!(plan(&mut p, &mut PlanDesktop::new(), &ControlStub::new(), "t").unwrap(), "Nothing to do");
}

#[test]
fn failures_replan_with_the_error_and_stop_at_the_limit() {
    // #9 does not exist: the turn ends and the error goes back to the planner.
    let mut p = StreamScript::new(vec![
        vec!["click #9", "press enter"],
        vec!["click #3", "done"],
    ]);
    let mut d = PlanDesktop::new();
    plan(&mut p, &mut d, &ControlStub::new(), "t").unwrap();
    assert_eq!(p.requests.len(), 2);
    assert!(p.requests[1].log[0].contains("click #9 → failed"), "{:?}", p.requests[1].log);
    assert_eq!(d.inner.actions.len(), 1, "press enter after the failure never ran");
    // Repeated failures stop the task.
    let mut p = StreamScript::new(vec![vec!["click #9"], vec!["click #9"], vec!["click #9"], vec!["click #9"]]);
    let err = plan(&mut p, &mut PlanDesktop::new(), &ControlStub::new(), "t").unwrap_err();
    assert!(err.contains("recovery limit"), "{err}");
    // Invalid lines are rejected, not executed.
    let mut p = StreamScript::new(vec![vec!["Sure, here you go:", "rm -rf /"], vec!["press tab", "done"]]);
    let mut d = PlanDesktop::new();
    plan(&mut p, &mut d, &ControlStub::new(), "t").unwrap();
    assert!(p.requests[1].log[0].contains("rejected"));
    assert_eq!(d.inner.actions.len(), 1);
}

#[test]
fn elements_are_refound_after_the_window_changes() {
    // After `press tab` the fake window reports a change; #3 is re-found in a
    // new read by identity (new observation id) before clicking.
    let mut p = StreamScript::new(vec![vec!["press tab", "click #3", "done"]]);
    let mut d = PlanDesktop::new();
    plan(&mut p, &mut d, &ControlStub::new(), "t").unwrap();
    match (&d.inner.actions[0], &d.inner.actions[1]) {
        (Action::Key { observation_id: first, .. }, Action::Pointer { observation_id: second, control_id: Some(id), .. }) => {
            assert!(second > first, "re-read before the element step");
            assert!(id.ends_with(":next"));
        }
        other => panic!("unexpected {other:?}"),
    }
}

#[test]
fn ask_say_look_and_find_end_turns_correctly() {
    let mut p = StreamScript::new(vec![
        vec!["say \"Looking\"", "find \"Next\""],
        vec!["ask \"Which one?\""],
        vec!["look", "click #9"],
        vec!["click #1", "done"],
    ]);
    let mut d = PlanDesktop::new();
    let c = ControlStub::new();
    plan(&mut p, &mut d, &c, "t").unwrap();
    assert_eq!(p.requests.len(), 4);
    assert!(p.requests[1].elements.contains("only elements matching \"Next\""));
    assert_eq!(p.requests[1].elements.lines().count(), 2);
    assert_eq!(p.requests[2].replies, vec!["User resumed".to_string()]);
    assert_eq!(c.pauses.get(), 1);
    assert_eq!(d.inner.actions.len(), 1, "click #9 after look never ran");
}

#[test]
fn planner_cancel_and_limits() {
    let mut p = StreamScript::new(vec![vec!["press tab", "press tab", "press tab"]]);
    p.delay = Duration::from_millis(5);
    let c = ControlStub::new();
    c.cancel.store(true, Ordering::SeqCst);
    let mut d = PlanDesktop::new();
    assert_eq!(plan(&mut p, &mut d, &c, "t").unwrap_err(), "Cancelled");
    assert!(d.inner.actions.is_empty());
    let mut p = StreamScript::new(vec![vec!["press tab"; 6]]);
    let limits = Limits { actions: 2, ..Limits::default() };
    let err = planner::run_plan(&mut p, &mut decider::LocalDecider, &mut PlanDesktop::new(), &ControlStub::new(), "t", target(), limits).unwrap_err();
    assert!(err.contains("action limit"));
    // A planner that keeps returning nothing is stopped.
    let mut p = StreamScript::new(vec![vec![], vec![]]);
    assert!(plan(&mut p, &mut PlanDesktop::new(), &ControlStub::new(), "t").unwrap_err().contains("no commands"));
}

#[test]
fn streaming_http_roundtrip_with_mock_sse_provider() {
    use crate::ai_config::AiProvider;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    for provider in [AiProvider::Groq, AiProvider::Anthropic] {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let events: Vec<String> = if provider == AiProvider::Anthropic {
            vec![
                r#"event: message_start"#.into(),
                r#"data: {"type":"message_start"}"#.into(),
                r#"data: {"type":"content_block_delta","delta":{"type":"text_delta","text":"press ta"}}"#.into(),
                r#"data: {"type":"content_block_delta","delta":{"type":"text_delta","text":"b\ndone \"ok\""}}"#.into(),
                r#"data: {"type":"message_stop"}"#.into(),
            ]
        } else {
            vec![
                r#"data: {"choices":[{"delta":{"role":"assistant"}}]}"#.into(),
                r#"data: {"choices":[{"delta":{"content":"press ta"}}]}"#.into(),
                r#"data: {"choices":[{"delta":{"content":"b\ndone \"ok\""}}]}"#.into(),
                "data: [DONE]".into(),
            ]
        };
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buffer = [0u8; 16384];
            let _ = stream.read(&mut buffer).unwrap();
            write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n").unwrap();
            for e in events {
                write!(stream, "{e}\n\n").unwrap();
                stream.flush().unwrap();
                std::thread::sleep(Duration::from_millis(5));
            }
        });
        let stream = planner::spawn_stream(format!("http://{address}"), "k".into(), provider, json!({"model":"m"}));
        let mut text = String::new();
        loop {
            match stream.events.recv_timeout(Duration::from_secs(10)).unwrap() {
                PlanEvent::Text(t) => text.push_str(&t),
                PlanEvent::End => break,
                PlanEvent::Error(e) => panic!("{e}"),
            }
        }
        assert_eq!(text, "press tab\ndone \"ok\"", "{provider:?}");
        server.join().unwrap();
    }
}

// ───────────── speed benchmark (S0) ─────────────
//
// Fake model and desktop with fixed delays, so the numbers measure the
// engine's own overhead and how many model calls and window reads each path
// needs. A change that makes the fast paths slower fails the build.

const MODEL_LATENCY: Duration = Duration::from_millis(150);
const TOKEN_GAP: Duration = Duration::from_millis(10);
const OBSERVE_COST: Duration = Duration::from_millis(25);

struct SlowDesktop(PlanDesktop);
impl Desktop for SlowDesktop {
    fn catalog(&self) -> Vec<Application> {
        self.0.catalog()
    }
    fn observe(&mut self, w: &WindowTarget, image: bool) -> Result<Observation, String> {
        std::thread::sleep(OBSERVE_COST);
        self.0.observe(w, image)
    }
    fn observe_window(&mut self, w: &WindowTarget) -> Result<Observation, String> {
        self.0.observe(w, false) // geometry only: no element read cost
    }
    fn execute(&mut self, a: &Action, o: &Observation) -> Result<WindowTarget, String> {
        std::thread::sleep(Duration::from_millis(3));
        self.0.execute(a, o)
    }
    fn release_keys(&mut self) {
        self.0.release_keys()
    }
    fn ui_changed_since(&self, o: &Observation) -> bool {
        self.0.ui_changed_since(o)
    }
}

/// The classic engine's model: one decision per call, each after MODEL_LATENCY.
struct SlowBrain {
    step: usize,
}
impl Brain for SlowBrain {
    fn decide(&mut self, _: &str, _: &WindowTarget, _: &[Application], o: &Observation, _: &[Turn]) -> Result<Decision, String> {
        std::thread::sleep(MODEL_LATENCY);
        self.step += 1;
        Ok(if self.step <= 3 {
            Decision::Act {
                summary: "step".into(),
                consequential: false,
                action: Action::Pointer {
                    observation_id: o.id,
                    control_id: Some(format!("{}:next", o.id)),
                    x: None,
                    y: None,
                    operation: "click".into(),
                    amount: None,
                },
            }
        } else {
            Decision::Completed { summary: "done".into(), evidence: format!("{} shows it", o.controls[0].id) }
        })
    }
    fn uses_model(&self) -> bool {
        true
    }
}

struct TimedControl {
    inner: ControlStub,
    timing: timing::Timing,
}
impl TaskControl for TimedControl {
    fn cancelled(&self) -> bool {
        self.inner.cancelled()
    }
    fn update(&self, s: &str, m: &str, o: Option<&Observation>, n: usize) {
        self.inner.update(s, m, o, n)
    }
    fn pause(&self, m: &str, c: bool) -> Result<String, String> {
        self.inner.pause(m, c)
    }
    fn timing(&self) -> Option<&timing::Timing> {
        Some(&self.timing)
    }
}
fn timed() -> TimedControl {
    TimedControl { inner: ControlStub::new(), timing: timing::Timing::new(1, Instant::now()) }
}

struct CountingPlanner(StreamScript);
impl Planner for CountingPlanner {
    fn start(&mut self, request: &PlanRequest) -> Result<PlanStream, String> {
        self.0.start(request)
    }
}

#[test]
fn speed_benchmark_planner_beats_classic_and_meets_budgets() {
    // Classic: three clicks and a grounded completion, one model call each.
    let c = timed();
    run_task(&mut SlowBrain { step: 0 }, &mut SlowDesktop(PlanDesktop::new()), &c, "three steps", target(), Limits::default()).unwrap();
    let classic = c.timing.finish("completed");

    // Streaming planner: the same three clicks in one streamed reply.
    let mut script = StreamScript::new(vec![vec!["click #3", "click #3", "click #3", "done \"ok\""]]);
    script.first_delay = MODEL_LATENCY;
    script.delay = TOKEN_GAP;
    script.fragment = 12;
    let c = timed();
    planner::run_plan(&mut CountingPlanner(script), &mut decider::LocalDecider, &mut SlowDesktop(PlanDesktop::new()), &c, "three steps", target(), Limits::default()).unwrap();
    let streamed = c.timing.finish("completed");

    // Instant command: no model at all.
    let c = timed();
    run_instant(&mut SlowDesktop(PlanDesktop::new()), &c, &instant::InstantCommand::Scroll { dx: 0, dy: 5 }, target(), None).unwrap();
    let instant_run = c.timing.finish("completed");

    let report = format!(
        "speed benchmark (fake model {} ms, observe {} ms)\n  classic : first action {:?} ms, done {:?} ms, AI calls {}, reads {}\n  planner : first action {:?} ms, done {:?} ms, AI calls {}, reads {}\n  instant : done {:?} ms, AI calls {}",
        MODEL_LATENCY.as_millis(), OBSERVE_COST.as_millis(),
        classic.first_action_ms, classic.done_ms, classic.ai_calls, classic.observe_count,
        streamed.first_action_ms, streamed.done_ms, streamed.ai_calls, streamed.observe_count,
        instant_run.done_ms, instant_run.ai_calls,
    );
    println!("{report}");
    if let Ok(path) = std::env::var("OVF_BENCH_OUT") {
        let _ = std::fs::write(path, &report);
    }

    assert_eq!(classic.ai_calls, 4);
    assert_eq!(streamed.ai_calls, 1, "one planner call for the whole task");
    assert_eq!(instant_run.ai_calls, 0);
    let (c_done, p_done) = (classic.done_ms.unwrap(), streamed.done_ms.unwrap());
    let p_first = streamed.first_action_ms.unwrap();
    // Budgets with generous slack for slow CI machines: model latency plus
    // engine overhead, not multiples of it.
    assert!(p_first <= MODEL_LATENCY.as_millis() as u64 + 250, "{report}");
    assert!(p_done * 10 <= c_done * 7, "planner must be at least 30% faster: {report}");
    assert!(instant_run.done_ms.unwrap() <= 150, "{report}");
}
