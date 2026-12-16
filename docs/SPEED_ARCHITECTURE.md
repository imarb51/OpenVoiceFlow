# Speed-first architecture

Status: **implemented (S0–S6)** on branch `claude/optimistic-hawking-fwawfi`;
needs measuring on a real Windows laptop (Settings → Setup → Request speed).
Replaces phases 2–6 of [REDESIGN_PLAN.md](REDESIGN_PLAN.md); Phase 1
(reliability) is done. See [§8](#8-implementation-notes) for what was built.

This redesign takes the ideas that make
[Freefall](https://github.com/walidboulanouar/freefall) (MIT) fast and fits them
to OpenVoiceFlow's Rust/Windows code. We reimplement ideas; we do not copy code
(theirs is Python and Swift).

## 1. Why we are slow today

Measured from the code, not yet from timings (step S0 adds those):

| # | Where | What happens now | Cost (estimate) |
|---|---|---|---|
| 1 | `speech/worker.rs` | Whisper starts only after the key is released and the WAV is written | 0.5–3 s |
| 2 | `speech/whisper_engine.rs` | The 148 MB model loads on the first request | +1–3 s once |
| 3 | `engine/model.rs` `post()` | A new HTTP client (new TLS handshake) for **every** AI call | 0.1–0.3 s per call |
| 4 | `engine/model.rs` | Waits for the whole reply; no streaming | full model time per call |
| 5 | `engine/mod.rs` `run_inner` | **One AI call per action**, then re-observe, then call again | 1–3 s × every step |
| 6 | `engine/desktop.rs:277` | Reads up to 1,500 accessibility elements one cross-process call at a time, after every action | 0.2–2 s per step |
| 7 | `engine/mod.rs` | Completion must be proven by another main-model call | +1 call |
| 8 | `engine/intent.rs` | Only dictation and "open X" skip the AI | everything else pays 4–7 |

A three-step command is roughly 3–5 AI calls plus 3–5 screen reads:
**10–20 s** on a fast hosted model, a minute or more on local Ollama.

## 2. Targets

Measured from the end of speech, with a fast hosted model (for example Groq,
Gemini Flash or Claude Haiku). Freefall's published offline benchmark reaches
about 2 s to first action and 3 s to done for a one-call task.

| Request | Today (est.) | Target |
|---|---|---|
| Dictation | 1–3 s | **≤ 0.6 s** to text in the field |
| Instant command ("scroll down", "new tab", "open youtube.com") | 1–3 s (or AI path) | **≤ 0.4 s** |
| One-step AI command ("click Save") | 3–6 s | **first action ≤ 1.5 s** |
| Three-step AI command | 10–20 s | **first action ≤ 1.5 s, done ≤ 4 s** |

## 3. The new pipeline

```
 hold Ctrl+Space ─┬─► start mic (in memory)          ─┐
                  ├─► warm the AI connection (pre-connect, keep-alive)
                  └─► start reading the target window (element table, cached)
                                                       │
 while you talk:  audio frames ─► VAD ─► on a pause: EARLY transcription
                                                       │
 release ─────────► transcript ready (early result, or finish the last bit)
                                                       ▼
                         ┌──────────── ROUTER (local, ~1 ms) ────────────┐
                         │ dictation → paste, done                       │
                         │ instant command → run, done                   │
                         │ otherwise → planner                           │
                         └───────────────────────┬───────────────────────┘
                                                 ▼
   PLANNER (main model, STREAMING)  writes one command per line:
       open "chrome"
       wait-for window "Chrome"
       type #12 "weather in Delhi"
       press enter
       done "Searched for weather in Delhi"
            │ each line, the moment it is complete
            ▼
   SAFETY GATE (per line, in parallel with streaming)
       local rules first ─► fast DECIDER model only when unsure ─► ask user if risky
            │
            ▼
   EXECUTOR (Windows) runs the line ─► element table refreshed only if the UI changed
            │
            └─► if a line fails or the screen no longer matches: stop the stream,
                send the new state, planner writes the next lines (re-plan)
                                                 ▼
   DONE ─► overlay + (optional) spoken reply ─► timings written to the log
```

### 3.1 Voice in: start early, stay warm

- **Load Whisper at app start**, on a background thread, not on the first request.
- **Keep audio in memory.** The recorder hands 16 kHz samples to the speech side
  directly; the WAV for history is written afterwards, in the background.
- **Energy VAD + early transcription.** When the speaker pauses (~300 ms below the
  room's noise floor), transcribe what was said so far. If the recording then ends
  in silence, that transcript is the answer; if they talk again, discard it and
  transcribe the full recording. This hides almost the whole transcription time
  behind the natural pause before key release.
- **Optional "fast voice" mode (opt-in, clearly labelled):** cloud transcription
  (for example OpenAI `gpt-4o-mini-transcribe` or Groq Whisper) for slow laptops.
  The default stays local, so audio never leaves the computer unless the user
  turns this on.

### 3.2 Router: many more requests never reach the AI

`engine/intent.rs` grows into a small command grammar, run locally in about 1 ms,
through the same safety gate as everything else:

| Say | Runs |
|---|---|
| plain speech | paste the exact transcript (as now) |
| open Spotify / open the Downloads folder | launch app / open folder (as now, plus folders) |
| open youtube.com / go to github.com/trending | open URL in the default browser |
| scroll up / down / a bit; again; a little more | scroll in the target window; repeat last scroll |
| new tab, close tab, next / previous tab, reload, back, forward, find | browser shortcuts (only when a known browser is in front) |
| zoom in / out, undo, redo, copy, paste, select all, save | standard shortcuts |
| press ctrl+shift+t, press enter | the key chord |
| type "hello there" | type the text |
| switch to Chrome / minimize / maximize | window commands |

### 3.3 Planner: one streaming call writes many steps

- **Line protocol instead of one tool call per action.** The model replies in
  plain text, one command per line, from a fixed grammar:
  `open`, `click #N`, `click X Y`, `type #N "text"`, `type "text"`, `press KEYS`,
  `scroll DX DY`, `focus window "title"`, `wait MS`, `say "text"`, `ask "question"`,
  `done "summary"`.
  It works the same way with every provider, including local Ollama, and needs no
  tool-calling support.
- **Streaming.** Read the reply as server-sent events. Parse each completed line
  immediately and hand it to the gate and executor. The first click happens while
  the model is still writing the second line.
- **Elements by number.** Each turn sends the target window's elements as a compact
  numbered table (`#12 Edit "Search" [x,y,w,h]`). The model refers to `#12`; the
  executor re-checks that element right before acting and refuses if it changed.
  This keeps today's grounding guarantees.
- **Re-plan only when needed:** a line fails, a `wait-for` times out, or the
  element table changed in a way the plan did not expect. Then cancel the stream,
  send the new state and the lines already run, and continue. Most tasks need one
  planner call; today they need one per step.
- **The existing loop stays as a fallback** for the first release, behind a setting,
  so we can compare and roll back.

### 3.4 Decider: fast, bounded judgments off the main model

A second, small model answers yes/no and pick-one questions in parallel, typed and
bounded:

- **Is this risky?** (send, delete, buy, credentials): asked only when local rules
  cannot tell.
- **Is the task done?** after the plan's `done` line, using the element table and,
  if configured, a screenshot. Replaces today's extra main-model "prove it" call.
- **Is the plan stale?** when the UI changes in an unexpected way while lines are
  still streaming.

Backends: **Jev** (this is the role Jev is built for; today the app wrongly offers
it as the main planner), structured output on any cheap model, or an offline
heuristic. Settings gets two choices: *Planner model* and *Decision model*.

### 3.5 Safety gate: per line, overlapping the stream

Same rules as today, applied to each line as it arrives:

1. Local rules: password fields never typed; known-safe navigation/typing/search
   pass at once; known-risky verbs (send, delete, buy, pay, sign in) always ask.
2. Decider for the unclear middle.
3. User confirmation in the overlay (and by voice later) for risky lines. The
   target is re-resolved after approval, as `rebind()` does today.

The gate runs while the model is still writing, so it adds little to no wait.

### 3.6 Observation: cheap, cached, change-driven

- **UI Automation cache requests.** Fetch name, role, bounds, value and enabled
  state for the whole subtree in one batched call (`IUIAutomationCacheRequest`),
  instead of several cross-process calls per element. Limit to the control view and
  to interactive roles.
- **Start reading when the hotkey is pressed**, while the user is still talking.
- **Re-read only when needed:** subscribe to UIA structure/focus change events for
  the target window; when nothing changed since the last read, reuse it.
- **Screenshots only for vision**, captured on demand, downscaled, and skipped when
  the frame has not changed.

### 3.7 Warm connections and prompt caching

- One shared `reqwest::Client` for the whole app (connection pooling, keep-alive).
- **Pre-connect** to the planner and decider hosts when the hotkey is pressed.
- Keep the system prompt and command grammar as a **stable prefix** so providers'
  prompt caching applies (Anthropic `cache_control`; OpenAI and Gemini cache stable
  prefixes automatically). Only the task, element table and history change per turn.

### 3.8 Clocks: measure every request

Each request writes one line to `engine-events.jsonl` with stage times:
`speech_end → transcript → route → first_token → first_line → first_action → done`,
plus `ai_calls`, `elements_read_ms` and `observe_count`. Settings → Setup shows
the median of the last 20 requests; "Copy diagnostics" includes them. A benchmark
test (fake model with fixed delays + fake desktop, like today's engine tests)
runs in CI, so a change that makes it slower fails the build.

## 4. What stays

- The safety guarantees: no shell tool, password refusal, approval with
  re-binding, action/time limits, cancel at any point.
- Provider adapters (they gain streaming), Credential Manager keys, the overlay
  design, Phase 1's health checks, logs and CI.
- Local, offline speech recognition as the default.

## 5. Delivery steps

Ordered so every step ships on its own, is measured, and makes the next one easier.

| Step | What | Expected gain | Size |
|---|---|---|---|
| **S0** | Stage clocks in the log + CI speed benchmark with fake model/desktop | Shows where time goes; protects every later step | S |
| **S1** | Warm-up: load Whisper at start, one shared HTTP client, pre-connect on hotkey, start observing on hotkey, UIA cache requests | 1–3 s off the first request; 0.2–2 s off every step | S–M |
| **S2** | Instant command grammar (table in 3.2) | Common requests drop to < 0.4 s, no AI cost | M |
| **S3** | Streaming line planner + per-line gate + executor + re-plan; old loop kept behind a setting | **Biggest:** multi-step tasks from 10–20 s to ~3–4 s | L |
| **S4** | Decider lane (risk / done / stale), Jev in its proper role, Planner + Decision model settings | Removes the "prove it" call; faster, cheaper safety checks | M |
| **S5** | In-memory audio, VAD, early transcription; optional cloud "fast voice" | Dictation ≤ 0.6 s | M |
| **S6** | Change-driven observation (UIA events), spoken replies (TTS) | Fewer re-reads; the "Jarvis" voice | M |

## 6. Risks and decisions

| Topic | Decision needed |
|---|---|
| Line protocol vs tool calls | Line protocol is faster and works with every model, but is parsed text. Mitigation: strict grammar, reject unknown lines, tests per provider. |
| Acting while the model still writes | A later line could reveal that an earlier one was wrong. Mitigation: the gate holds risky lines until the decider/user approves; re-plan on mismatch. |
| Cloud fast voice | Changes the "audio stays on device" promise. Keep it opt-in and labelled. |
| Default models | Recommend a fast hosted planner (Groq / Gemini Flash / Haiku). Local Ollama on a CPU stays slow whatever we do. |
| Rollout | Keep the current engine behind a setting until S3's clocks prove the new path faster and as reliable. |

## 7. First step

Start with **S0 + S1**: they are small, low-risk, and give us real numbers from
your laptop before the big S3 change.

## 8. Implementation notes

| Step | Where | Notes |
|---|---|---|
| S0 | `engine/timing.rs`, `engine/tests.rs` (speed benchmark), CI step summary | Each request logs `request timing …` and appends to `engine-events.jsonl`; Settings → Setup shows medians per path. |
| S1 | `engine/http.rs`, `speech/worker.rs`, `engine/desktop/win.rs` | Whisper loads at start; one pooled HTTP client; the AI host is pre-connected and the target window read while the key is still held; UIA reads use one cached `FindAllBuildCache` call. |
| S2 | `engine/instant.rs`, `engine/intent.rs` | Open URL/folder, scroll, keys (copy, undo, new tab, …), type, switch to window, minimize/maximize, "again". Commands that only make sense in a browser go to the AI elsewhere. |
| S3 | `engine/planner.rs` | Line grammar in `PLANNER_INSTRUCTIONS`; lines run as they stream; re-plan with fresh elements after a mismatch; max 12 turns. Classic engine kept (Engine → Planner). |
| S4 | `engine/decider.rs` | Offline rules by default; optional decision model (any provider, or Jev System One). Errors mean "ask the user" for risk and "offline rules" for done. |
| S5 | `speech/vad.rs`, `audio/mod.rs`, `speech/worker.rs`, `speech/cloud.rs` | Audio kept in memory; a pause while the key is held triggers early transcription, reused on release if nothing was said after it; silence trimmed before Whisper. Fast voice (OpenAI/Groq) is opt-in and falls back to Whisper. |
| S6 | `engine/desktop/win.rs` (UIA structure-changed events), `voice_out.rs` | Cached observations reused until the window changes (max 20 s). Replies spoken with the Windows SAPI voice when Engine → Speak replies is on; the shortcut stops speech. |

Benchmark (fake model 150 ms per call, observe 25 ms; CI runs it on every push):

| Path | First action | Done | AI calls |
|---|---|---|---|
| Classic engine, 3-step task | 175 ms | 711 ms | 4 |
| Streaming planner, same task | 186 ms | 278 ms | 1 |
| Instant command | — | 3 ms | 0 |

Not verified yet on hardware: SAPI voice, UIA change events, early
transcription timings and fast voice against the real APIs. CI type-checks
and tests the Windows build; these need a manual run on a laptop.
