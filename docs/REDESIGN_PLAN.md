# OpenVoiceFlow redesign plan

Status: Phase 1 (reliability: CI, logging, health checks, setup screen,
microphone choice and test, silent-audio handling, app catalog cache) is done.
**Phases 2–6 below are superseded by the speed-first redesign in
[SPEED_ARCHITECTURE.md](SPEED_ARCHITECTURE.md)**, which reorders the work around
latency. This document is kept for the overall goals and Phase 1 record.

## 1. Goal

Press `Ctrl+Space`, say what you want, and the computer does it. Then it tells
you, out loud, what it did. The experience we are aiming for:

- **Instant:** simple requests (dictation, "open Spotify", "go to YouTube") finish
  in about a second, with no AI round trip.
- **Capable:** multi-step requests ("open Chrome, search for flights to Delhi and
  open the first result") complete reliably.
- **Conversational:** it speaks back, asks when unsure, takes approvals by voice,
  and understands follow-ups ("now close it", "do that again").
- **Safe:** risky actions (send, delete, buy) always need approval, passwords
  are never typed, and audio stays on the device.
- **Reliable when installed:** a fresh install on any Windows laptop either works
  or says clearly what is wrong.

## 2. Current architecture (as built today)

### 2.1 Diagram

```
 Ctrl+Space (hotkeys/mod.rs)
      │ press: show overlay, remember foreground window, start recorder
      ▼
 AudioRecorder (audio/mod.rs)
   cpal callback ─► bounded channel ─► worker: mono → resample 16 kHz → WAV file
      │ release: stop → "recording-stopped" {path}
      ▼
 lib.rs listener ─► Speech worker (speech/worker.rs, 1 thread, queue of 4)
   loads ggml-base.en.bin once → whisper.cpp transcribes the WAV → writes .txt
      │
      ▼
 Engine::submit_recording (engine/mod.rs, 1 worker thread, one task at a time)
   ├─ desktop::discover()  ← PowerShell app scan, runs on EVERY task
   ├─ intent::route()
   │    ├─ Dictate   → paste exact transcript (clipboard + Ctrl+V)       [local]
   │    ├─ LaunchApp → open the single matching app                       [local]
   │    └─ Reasoning → ProviderBrain (engine/model.rs)                    [AI]
   └─ run_task loop: observe (UI Automation) → AI picks ONE action →
                     validate → execute → observe again … until done
      │
      ▼
 "engine-task" events ─► Overlay (App.tsx) / Settings → Engine (EnginePanel.tsx)
```

### 2.2 Components

| Area | Where | What it does |
|---|---|---|
| Hotkey | `hotkeys/mod.rs` | Push-to-talk, guarded against key repeat |
| Audio | `audio/mod.rs` | cpal capture → WAV on disk, level events for the waveform |
| Speech | `speech/*` | whisper.cpp (CPU, English base model), lazy load, `.txt` sidecars |
| Intent | `engine/intent.rs` | Rule-based: dictate / launch app / send to AI |
| Engine | `engine/mod.rs` | Observe-decide-act loop, limits, approvals, cancel |
| Brain | `engine/model.rs` | Tool-calling adapters for Ollama, OpenAI-compatible APIs, Anthropic |
| Desktop | `engine/desktop.rs` | App catalog (PowerShell), UI Automation, input, screenshots |
| Injection | `injection/mod.rs` | Clipboard paste, restores previous clipboard |
| UI | `src/*.tsx` | Overlay chat bubbles, Settings (hotkey, provider, engine, transcripts) |
| Config | `config.rs`, `ai_config.rs`, `engine/config.rs` | JSON files + Windows Credential Manager |
| Build | `scripts/fetch-whisper-model.mjs`, `release.yml` | Bundles model + WebView2 into an NSIS installer |

### 2.3 What is good and should be kept

- The `Brain` / `Desktop` / `TaskControl` traits and the scripted-model tests.
- Safety rules: evidence-backed completion, approval with target re-binding,
  password-field refusal, no shell tool, action/time/recovery limits.
- Local fast paths for dictation and exact app launches.
- Multi-provider tool-calling adapters and key storage in Credential Manager.
- The approved overlay design (`docs/OVERLAY_DESIGN.md`).

### 2.4 What holds it back

| Problem | Effect | Evidence |
|---|---|---|
| Strictly sequential, batch pipeline | Nothing starts until the key is released and the WAV is written | `audio/mod.rs`, `speech/worker.rs` |
| One AI round trip per action | Multi-step tasks feel slow | `engine/mod.rs` `run_inner` |
| App catalog rescanned per task via PowerShell | Seconds of delay; empty catalog on locked-down PCs | `engine/mod.rs:505` |
| UI Automation is the main way to act | Fragile in browsers and web apps | `engine/desktop.rs` |
| Orchestration spread across `lib.rs` listeners, worker and engine | Hard to add voice-out, follow-ups, interruption | `lib.rs` setup |
| No log file, no health check, silent-audio not detected | Installed builds fail invisibly | `main.rs` (windows subsystem), `env_logger` |
| Default provider (Jev) cannot run commands | First run dead-ends for commands | `ai_config.rs` |
| Speech-to-text only | No spoken feedback | — |
| CI only builds the installer | Regressions reach users | `.github/workflows/release.yml` |
| Logic tied to Tauri + Windows | Hard to test core, hard to port | whole backend |

## 3. Target architecture

### 3.1 Diagram

```
┌─────────────────────────── UI shell (Tauri + React) ───────────────────────────┐
│  Overlay (chat bubbles)  ·  Settings  ·  First-run setup  ·  Diagnostics       │
└──────────────────────────────────▲─────────────────────────────────────────────┘
                                   │ one event stream (session state + messages)
┌──────────────────────────────────┴─────────────────────────────────────────────┐
│                         SESSION ORCHESTRATOR  (ovf-core)                        │
│   Idle → Listening → Understanding → Planning → Acting → Speaking → Idle        │
│   • owns the conversation (recent turns, last app/page, pending approvals)      │
│   • cancel / interrupt at any state ("stop", hotkey while speaking)             │
│   • permission gate for every tool call                                         │
└───┬───────────────────┬─────────────────────┬────────────────────┬─────────────┘
    │                   │                     │                    │
┌───▼─────────┐  ┌──────▼────────────┐  ┌─────▼──────────────┐  ┌──▼────────────┐
│  VOICE IN   │  │     PLANNER       │  │    TOOL LAYER      │  │   VOICE OUT   │
│ ovf-audio   │  │    ovf-agent      │  │    ovf-tools       │  │   ovf-tts     │
│ ovf-speech  │  │                   │  │                    │  │               │
│ in-memory   │  │ Tier 0: local     │  │ 1 direct (launch,  │  │ Windows voices│
│ ring buffer │  │   skills (instant)│  │   URL, files, OS)  │  │ (offline) →   │
│ + VAD       │  │ Tier 1: AI writes │  │ 2 browser connector│  │ Piper/hosted  │
│ + streaming │  │   a short plan    │  │ 3 UI Automation    │  │ later         │
│   Whisper   │  │ Tier 2: step loop │  │ 4 vision (last)    │  │ earcons       │
│ silence     │  │   (today's loop)  │  │ each tool declares │  │ barge-in      │
│ detection   │  │ provider adapters │  │ read/safe/approve  │  │               │
└─────────────┘  └───────────────────┘  └─────────┬──────────┘  └───────────────┘
                                                  │
                                     ┌────────────▼─────────────┐
                                     │ PLATFORM  (traits)       │
                                     │ ovf-platform-windows     │
                                     │ UIA, input, clipboard,   │
                                     │ credentials, app catalog │
                                     │ (macOS later)            │
                                     └──────────────────────────┘
       Cross-cutting: file logging · health checks · diagnostics export · settings store
```

### 3.2 End-to-end flow

```
press Ctrl+Space
  └─ Orchestrator: Listening. Overlay shows waveform. Earcon "listening".
     Audio frames → ring buffer → VAD → Whisper transcribes chunks WHILE you talk.
release (or VAD detects end of speech)
  └─ Final transcript ready in ~0.3–0.8 s (target), not after a full WAV pass.
  └─ Understanding:
       Tier 0 match?  ("open X", "go to youtube", "volume up", plain dictation)
          → run the skill directly → speak "Opened Spotify." → Idle
       Otherwise → Tier 1: one AI call returns a short plan, e.g.
          [open_app chrome] [browser.navigate url] [browser.type field "flights"]
          [browser.press Enter] [checkpoint: results visible]
          → execute steps with the best tool for each
          → at each checkpoint, observe and confirm
          → if a checkpoint fails or the screen is unfamiliar → Tier 2 loop
       Risky step → pause, overlay + voice: "Send this email to Sam?" → yes/no by
          voice or click → continue
  └─ Speaking: short summary, e.g. "Done. I opened the first flight result."
     Pressing the hotkey while it speaks stops speech and starts listening.
  └─ Session memory keeps this turn, so "now close it" works next.
```

### 3.3 Key design decisions

1. **One orchestrator, one event stream.** Every component reports to the
   orchestrator; the UI and the voice-out both just subscribe. This removes the
   scattered `lib.rs` listeners and makes interruption and follow-ups possible.
2. **Cheapest path first.** Tier 0 skills handle common requests with no AI.
   Tier 1 asks the AI for a whole short plan instead of one click at a time.
   Tier 2 (today's loop) is kept for hard or unfamiliar screens.
3. **Best tool per step.** Prefer direct actions (launch, open URL, file ops),
   then the browser connector, then UI Automation, and vision only as a last
   resort. Most voice tasks are in the browser, where clicking by accessibility
   is the weakest option.
4. **Permissions belong to tools, not to the model.** Each tool declares
   `read`, `safe` or `needs_approval`. The model can still flag extra risk, but
   it can no longer downgrade a risky tool.
5. **Streaming audio in memory.** The WAV is still saved for history, but in
   the background; transcription no longer waits for it.
6. **Core logic has no Tauri or Windows dependency.** It can be unit tested on
   any machine and ported later.
7. **Observable by default.** A log file, a health check and a "copy
   diagnostics" button exist from the first run.
8. **Works on first run.** A setup flow forces a tested provider choice and a
   microphone test; there is no dead-end default.

### 3.4 Code layout

Use the existing `packages/` idea, as a Rust workspace:

```
crates/
  ovf-core/              orchestrator, session state, event types, permission gate
  ovf-audio/             capture, ring buffer, VAD, level metering, silence detection
  ovf-speech/            SpeechEngine trait, whisper.cpp engine, streaming wrapper
  ovf-agent/             planner tiers, Brain trait, provider adapters (from engine/model.rs)
  ovf-tools/             tool registry + direct / browser / UIA / vision tools
  ovf-tts/               TextToSpeech trait, Windows voice engine, earcons
  ovf-platform/          traits: Desktop, Input, Clipboard, Credentials, AppCatalog
  ovf-platform-windows/  Windows implementations (from engine/desktop.rs, ai_config.rs)
apps/desktop/            Tauri shell: commands, windows, tray; no business logic
extensions/browser/      Chrome/Edge extension + native-messaging host (Phase 5)
```

## 4. Delivery plan

Each phase ships on its own and leaves the app working.

### Phase 1: Foundations and installer reliability
Fixes the "breaks after install" problem and makes every later phase debuggable.

- File logging to `<app_data>/logs/` with rotation (replace stderr-only logging).
- Health check command: microphone (live level), model present and valid,
  provider configured and tested, app catalog non-empty.
- First-run setup window built on the health check; provider choice required.
- Silent or very quiet recording → clear overlay message, not "No speech recognized".
- App catalog scanned once at startup, cached to disk, refreshed in the background
  (remove the per-task PowerShell scan).
- Microphone picker in Settings (wire up the existing `list_audio_devices`).
- "Copy diagnostics" button (versions, devices, health results, last log lines;
  no transcripts or keys).
- CI: `cargo test` + `tsc` on `windows-latest` for every push; keep the
  installer build on tags. Clean-VM smoke-test checklist for releases.
- Plan code signing for the installer.

**Done when:** a fresh install on a second laptop either works or shows exactly
which check failed, and the logs explain why.

### Phase 2: Voice out (the "Jarvis" step)
- `TextToSpeech` trait; first engine uses the built-in Windows voices (offline,
  free, nothing added to the installer).
- Speak on: task completed, failed, needs clarification, needs approval.
  Dictation stays silent.
- Hotkey press while speaking stops speech immediately.
- Earcons for listening / working / done.
- Settings: on/off, voice, rate, volume.

**Done when:** "open Notepad and type hello" ends with a spoken "Done", and the
hotkey interrupts speech.

### Phase 3: Orchestrator extraction
- Create the workspace and `ovf-core` with the session state machine and event
  stream.
- Move the `lib.rs` listeners, speech-worker hand-off and engine queue behind
  the orchestrator; keep `run_task` and its tests unchanged at first.
- Overlay and Settings subscribe to one `session` event type.

**Done when:** all existing tests pass, behaviour is unchanged, and `ovf-core`
tests run without Tauri.

### Phase 4: Speed
- In-memory ring buffer and voice activity detection; WAV saved in the background.
- Chunked/streaming Whisper so the transcript is ready at key release.
- Model choice in Settings (base.en, small.en, a quantized larger model) plus an
  optional hosted speech-to-text for weak hardware.
- More Tier 0 skills: open URL/site, switch window, media keys, volume,
  common Windows settings, "new tab", "close this".
- Tier 1 planner: one AI call returns a short plan with checkpoints; fall back
  to Tier 2 on failure. Prompt caching where providers support it.

**Done when:** dictation and Tier 0 commands complete in about a second after
release, and a three-step browser task makes at most two AI calls when nothing
goes wrong.

### Phase 5: Tool layer and browser connector
- Tool registry with declared permission levels; permission gate in `ovf-core`.
- Browser connector: Chrome/Edge extension with a native-messaging host
  (navigate, read page, click/type by element, tabs).
- Direct OS tools: open URL, open file/folder, clipboard, simple file operations.
- Optional MCP client so users can add tools such as mail and calendar.

**Done when:** common web tasks run through the connector instead of UI
Automation, and approvals are enforced by tool level.

### Phase 6: Conversation
- Session memory: recent turns, last app/page/result.
- Follow-ups ("do that again", "close it", "send it to Sam").
- Voice answers to approval and clarification prompts.
- Saying "stop" cancels the running task.

### Phase 7: Platform and distribution
- Finish moving Windows code behind `ovf-platform` traits.
- Signed installer and auto-update.
- macOS feasibility spike (audio, accessibility, input).

## 5. Risks and open decisions

| Topic | Decision needed |
|---|---|
| Default AI provider | Hosted service you operate vs. guided bring-your-own-key. Affects first-run experience and cost. |
| Speech-to-text latency | Local streaming on weak CPUs may be slow; decide whether a hosted option is acceptable for opted-in users. |
| Browser connector | Requires users to install an extension; decide Chrome-only first or Chrome + Edge. |
| Voice quality | Built-in Windows voices are robotic; Piper adds ~20–60 MB per voice; hosted TTS costs money and sends text out. |
| Privacy promise | Hosted STT/TTS would change "audio never leaves the device"; keep it opt-in and clearly labelled. |
| Elevated apps | Windows blocks input to admin apps from a normal app; document this rather than run elevated. |
| Scope of the restructure | Phase 3 moves code; keep it behaviour-neutral and land it separately from features. |

## 6. Recommended next step

Start Phase 1. It fixes the installer problem, and every later phase depends on
logs and health checks to be debuggable on real laptops.
