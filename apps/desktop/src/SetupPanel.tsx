import { useCallback, useEffect, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { emit } from "@tauri-apps/api/event";
import { SETUP_UPDATED_EVENT, type CheckStatus, type HealthCheck, type InputLevel } from "./types";

/** Settings tab a health check's fix points to, if any. */
const FIX_TAB: Record<string, "ai" | "engine" | undefined> = { ai_provider: "ai" };

const STATUS_STYLE: Record<CheckStatus, { label: string; className: string }> = {
  ok: { label: "OK", className: "bg-emerald-100 text-emerald-800 dark:bg-emerald-950 dark:text-emerald-300" },
  warning: { label: "Check", className: "bg-amber-100 text-amber-800 dark:bg-amber-950 dark:text-amber-300" },
  error: { label: "Fix needed", className: "bg-red-100 text-red-800 dark:bg-red-950 dark:text-red-300" },
  pending: { label: "Checking", className: "bg-neutral-100 text-neutral-600 dark:bg-neutral-800 dark:text-neutral-300" },
};

/** Below this peak a recording is audible but too quiet for reliable recognition. */
const QUIET_PEAK = 0.05;
const MIC_TEST_SECONDS = 2.5;

interface TimingSummary {
  path: string; requests: number;
  median_first_action_ms: number | null; median_done_ms: number | null;
  median_transcript_ms: number | null; median_ai_calls: number | null;
}
const PATH_LABEL: Record<string, string> = {
  instant: "Instant commands", dictation: "Dictation", launch: "App launches", planner: "AI tasks (streaming)", classic: "AI tasks (classic)",
};
const ms = (value: number | null) => value === null ? "–" : value < 1000 ? `${value} ms` : `${(value / 1000).toFixed(1)} s`;

const button = "rounded-lg border border-neutral-300 px-3 py-1.5 text-xs font-medium hover:bg-neutral-100 disabled:opacity-50 dark:border-neutral-700 dark:hover:bg-neutral-800";
const primaryButton = "rounded-lg bg-blue-600 px-3 py-1.5 text-xs font-medium text-white hover:bg-blue-700 disabled:opacity-50";

function micVerdict(level: InputLevel): { tone: "ok" | "warning" | "error"; text: string } {
  if (level.silent) {
    return {
      tone: "error",
      text: `No sound came from "${level.device}". Check that it isn't muted, try another microphone above, and make sure Windows Settings › Privacy & security › Microphone has both "Microphone access" and "Let desktop apps access your microphone" turned on.`,
    };
  }
  if (level.peak < QUIET_PEAK) {
    return {
      tone: "warning",
      text: `"${level.device}" works but is very quiet. Speak closer, or raise its input volume in Windows Settings › System › Sound › Input. OpenVoiceFlow boosts quiet audio, but a louder signal recognizes better.`,
    };
  }
  return { tone: "ok", text: `"${level.device}" is working.` };
}

export default function SetupPanel({ onNavigate }: { onNavigate: (tab: "ai" | "engine") => void }) {
  const [checks, setChecks] = useState<HealthCheck[] | null>(null);
  const [checking, setChecking] = useState(false);
  const [devices, setDevices] = useState<string[]>([]);
  const [defaultDevice, setDefaultDevice] = useState<string | null>(null);
  const [selectedDevice, setSelectedDevice] = useState<string>("");
  const [testing, setTesting] = useState(false);
  const [level, setLevel] = useState<InputLevel | null>(null);
  const [message, setMessage] = useState<string | null>(null);
  const [error, setError] = useState<string | null>(null);
  const pollRef = useRef<number | null>(null);
  const [timings, setTimings] = useState<TimingSummary[]>([]);

  const refresh = useCallback(async () => {
    setChecking(true);
    try {
      const [results, deviceList, defaultName, selected] = await Promise.all([
        invoke<HealthCheck[]>("run_health_check"),
        invoke<string[]>("list_audio_devices"),
        invoke<string | null>("get_default_input_device"),
        invoke<string | null>("get_input_device"),
      ]);
      setChecks(results);
      invoke<{ summary: TimingSummary[] }>("get_request_timings").then(t => setTimings(t.summary)).catch(() => {});
      setDevices(deviceList);
      setDefaultDevice(defaultName);
      setSelectedDevice(selected ?? "");
      void emit(SETUP_UPDATED_EVENT, results);
      // Keep polling while something (the app scan) is still being checked.
      if (pollRef.current !== null) window.clearTimeout(pollRef.current);
      pollRef.current = results.some(check => check.status === "pending")
        ? window.setTimeout(() => void refresh(), 3000)
        : null;
    } catch (err) {
      setError(String(err));
    } finally {
      setChecking(false);
    }
  }, []);

  useEffect(() => {
    void refresh();
    return () => {
      if (pollRef.current !== null) window.clearTimeout(pollRef.current);
    };
  }, [refresh]);

  const recheck = async () => {
    setMessage(null);
    setError(null);
    if (checks?.some(check => check.id === "app_catalog" && check.status === "error")) {
      await invoke("refresh_app_catalog").catch(() => {});
    }
    await refresh();
  };

  const chooseDevice = async (device: string) => {
    setError(null);
    setLevel(null);
    try {
      await invoke("set_input_device", { device: device || null });
      setSelectedDevice(device);
      await refresh();
    } catch (err) {
      setError(String(err));
    }
  };

  const testMicrophone = async () => {
    setError(null);
    setLevel(null);
    setTesting(true);
    try {
      setLevel(await invoke<InputLevel>("test_microphone", { device: selectedDevice || null }));
    } catch (err) {
      setError(String(err));
    } finally {
      setTesting(false);
    }
  };

  const copyDiagnostics = async () => {
    setError(null);
    try {
      const report = await invoke<string>("get_diagnostics");
      await navigator.clipboard.writeText(report);
      setMessage("Diagnostics copied. Paste them into your bug report or message.");
    } catch (err) {
      setError(`Could not copy diagnostics: ${err}`);
    }
  };

  const openLogs = async () => {
    setError(null);
    try {
      await invoke("open_logs_folder");
    } catch (err) {
      setError(`Could not open the logs folder: ${err}`);
    }
  };

  const verdict = level ? micVerdict(level) : null;
  const problems = checks?.filter(check => check.status === "error").length ?? 0;

  return (
    <div className="flex flex-col gap-5">
      <div>
        <h2 className="text-xs font-semibold uppercase tracking-wide text-neutral-500 dark:text-neutral-400">Setup</h2>
        <p className="mt-1 text-xs text-neutral-400 dark:text-neutral-500">
          {checks === null
            ? "Checking this computer…"
            : problems === 0
              ? "Everything OpenVoiceFlow needs is in place."
              : `${problems} ${problems === 1 ? "item needs" : "items need"} attention before OpenVoiceFlow works fully.`}
        </p>
      </div>

      <section className="flex flex-col gap-2" aria-label="Health checks">
        {(checks ?? []).map(check => {
          const style = STATUS_STYLE[check.status];
          const tab = FIX_TAB[check.id];
          return (
            <article key={check.id} className="flex flex-col gap-1 rounded-xl border border-neutral-200 bg-white p-3 dark:border-neutral-800 dark:bg-neutral-900">
              <div className="flex items-center justify-between gap-2">
                <strong className="text-sm">{check.label}</strong>
                <span className={`rounded-full px-2 py-0.5 text-[10px] font-semibold ${style.className}`}>{style.label}</span>
              </div>
              <p className="break-words text-xs text-neutral-600 dark:text-neutral-300">{check.detail}</p>
              {check.fix && check.status !== "ok" && <p className="break-words text-xs text-neutral-500">{check.fix}</p>}
              {tab && check.status === "error" && (
                <button type="button" className={`${primaryButton} self-start`} onClick={() => onNavigate(tab)}>
                  Open AI Provider
                </button>
              )}
            </article>
          );
        })}
        <button type="button" className={`${button} self-start`} disabled={checking} onClick={() => void recheck()}>
          {checking ? "Checking…" : "Re-check"}
        </button>
      </section>

      <section className="flex flex-col gap-3 border-t border-neutral-200 pt-4 dark:border-neutral-800" aria-label="Microphone">
        <div>
          <h3 className="text-sm font-semibold">Microphone</h3>
          <p className="mt-1 text-xs text-neutral-500">
            Choose the microphone to dictate with, then test it. Windows can block desktop apps from the microphone without
            showing an error, so the test is the reliable way to know it works.
          </p>
        </div>
        <label className="flex flex-col gap-1 text-xs font-medium">
          Input device
          <select
            value={selectedDevice}
            onChange={event => void chooseDevice(event.target.value)}
            className="rounded-lg border border-neutral-300 bg-white px-3 py-2 text-sm dark:border-neutral-700 dark:bg-neutral-900"
          >
            <option value="">Windows default{defaultDevice ? ` (${defaultDevice})` : ""}</option>
            {devices.map(device => <option key={device} value={device}>{device}</option>)}
            {selectedDevice && !devices.includes(selectedDevice) && (
              <option value={selectedDevice}>{selectedDevice} (not connected)</option>
            )}
          </select>
        </label>
        <div className="flex items-center gap-3">
          <button type="button" className={primaryButton} disabled={testing} onClick={() => void testMicrophone()}>
            {testing ? `Speak now… (${MIC_TEST_SECONDS}s)` : "Test microphone"}
          </button>
          {level && (
            <div className="h-2 flex-1 overflow-hidden rounded-full bg-neutral-200 dark:bg-neutral-800" aria-label="Microphone level">
              <div
                className={`h-full rounded-full ${verdict?.tone === "ok" ? "bg-emerald-500" : verdict?.tone === "warning" ? "bg-amber-500" : "bg-red-500"}`}
                style={{ width: `${Math.max(2, Math.min(100, Math.round(level.peak * 100)))}%` }}
              />
            </div>
          )}
        </div>
        {verdict && (
          <p role="status" className={`text-xs ${verdict.tone === "ok" ? "text-emerald-600 dark:text-emerald-400" : verdict.tone === "warning" ? "text-amber-600 dark:text-amber-400" : "text-red-600 dark:text-red-400"}`}>
            {verdict.text}
          </p>
        )}
      </section>

      {timings.length > 0 && (
        <section className="flex flex-col gap-2 border-t border-neutral-200 pt-4 dark:border-neutral-800" aria-label="Request speed">
          <h3 className="text-sm font-semibold">Request speed</h3>
          <p className="text-xs text-neutral-500">Medians of recent voice requests, timed from releasing the key.</p>
          <table className="text-xs">
            <thead><tr className="text-left text-neutral-500"><th className="font-medium">Kind</th><th className="font-medium">Requests</th><th className="font-medium">Text ready</th><th className="font-medium">First action</th><th className="font-medium">Done</th><th className="font-medium">AI calls</th></tr></thead>
            <tbody>
              {timings.map(t => (
                <tr key={t.path}>
                  <td>{PATH_LABEL[t.path] ?? t.path}</td><td>{t.requests}</td><td>{ms(t.median_transcript_ms)}</td>
                  <td>{ms(t.median_first_action_ms)}</td><td>{ms(t.median_done_ms)}</td><td>{t.median_ai_calls ?? "–"}</td>
                </tr>
              ))}
            </tbody>
          </table>
        </section>
      )}

      <section className="flex flex-col gap-3 border-t border-neutral-200 pt-4 dark:border-neutral-800" aria-label="Help">
        <div>
          <h3 className="text-sm font-semibold">Something not working?</h3>
          <p className="mt-1 text-xs text-neutral-500">
            Diagnostics include these checks, your microphones, AI provider (never the API key) and recent log lines. They
            never include transcripts.
          </p>
        </div>
        <div className="flex flex-wrap gap-2">
          <button type="button" className={button} onClick={() => void copyDiagnostics()}>Copy diagnostics</button>
          <button type="button" className={button} onClick={() => void openLogs()}>Open logs folder</button>
        </div>
      </section>

      {message && <p role="status" className="text-xs text-emerald-600 dark:text-emerald-400">{message}</p>}
      {error && <p role="alert" className="text-xs text-red-600 dark:text-red-400">{error}</p>}
    </div>
  );
}
