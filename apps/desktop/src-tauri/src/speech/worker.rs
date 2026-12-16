use std::path::PathBuf;
use std::collections::{HashMap, HashSet};
use std::sync::mpsc::{sync_channel, SyncSender};
use std::sync::{Arc, Mutex};
use std::thread;

use serde::Serialize;
use tauri::{AppHandle, Emitter};

use super::{vad, SpeechEngine, SpeechError};
use tauri::Manager;

const JOB_QUEUE_CAPACITY: usize = 4;

#[derive(Serialize, Clone)]
struct TranscriptionQueuedPayload {
    recording_path: String,
}

#[derive(Serialize, Clone)]
struct TranscriptionStartedPayload {
    recording_path: String,
}

#[derive(Serialize, Clone)]
struct TranscriptionCompletedPayload {
    recording_path: String,
    transcript: String,
}

#[derive(Serialize, Clone)]
struct TranscriptionFailedPayload {
    recording_path: String,
    error: String,
}

enum Job {
    /// Audio so far, sent when the speaker pauses while still recording.
    Early {
        path: String,
        samples: Arc<Vec<f32>>,
    },
    /// The finished recording.
    Final { path: PathBuf },
}

/// Which jobs are waiting, so stale early jobs can be skipped.
#[derive(Default)]
struct Pending {
    /// Newest early job length per recording.
    early: HashMap<String, usize>,
    /// Recordings whose final job is queued.
    finals: HashSet<String>,
}

/// A single persistent worker thread that owns the (expensive-to-load)
/// speech engine and processes transcription jobs strictly serially, in
/// contrast to `audio::AudioRecorder`'s per-recording capture/worker
/// threads — here the dominant one-time cost is loading the model, not
/// opening a device, so it must only happen once.
pub struct SpeechWorker {
    job_tx: SyncSender<Job>,
    pending: Arc<Mutex<Pending>>,
    app: AppHandle,
}

pub type SpeechWorkerHandle = Arc<SpeechWorker>;

impl SpeechWorker {
    /// Queues a recording for transcription and emits `transcription-queued`.
    pub fn enqueue(&self, wav_path: PathBuf) -> Result<(), SpeechError> {
        let recording_path = wav_path.display().to_string();
        self.pending
            .lock()
            .unwrap()
            .finals
            .insert(recording_path.clone());
        self.job_tx
            .send(Job::Final { path: wav_path })
            .map_err(|_| SpeechError::InitFailed("speech worker thread is not running".into()))?;
        let _ = self.app.emit(
            "transcription-queued",
            TranscriptionQueuedPayload { recording_path },
        );
        Ok(())
    }

    /// Queues audio captured up to a pause, while the key is still held.
    /// Dropped when the queue is busy: the final job covers it anyway.
    pub fn enqueue_early(&self, path: String, samples: Arc<Vec<f32>>) {
        let mut pending = self.pending.lock().unwrap();
        if pending.finals.contains(&path) {
            return;
        }
        let len = samples.len();
        if self.job_tx.try_send(Job::Early { path: path.clone(), samples }).is_ok() {
            pending.early.insert(path, len);
        }
    }
}

/// How to transcribe, read from config.json for every job so Settings
/// changes apply without a restart.
fn voice_config(app: &AppHandle) -> crate::config::VoiceConfig {
    app.path()
        .app_data_dir()
        .map(|dir| crate::config::load(&dir).voice)
        .unwrap_or_default()
}

/// Whether an early transcript of the first `early_len` samples still covers
/// the whole recording: nothing that sounds like speech came after it.
pub(crate) fn early_covers(samples: &[f32], early_len: usize) -> bool {
    if early_len == 0 || early_len > samples.len() {
        return false;
    }
    let threshold = vad::threshold(samples);
    !vad::has_speech(&samples[early_len..], threshold)
}

fn transcribe_final(
    app: &AppHandle,
    engine: &mut dyn SpeechEngine,
    wav_path: &std::path::Path,
    early: Option<(usize, String)>,
) -> Result<String, SpeechError> {
    let voice = voice_config(app);
    let path = wav_path.display().to_string();
    let samples = match crate::audio::take_samples(&path) {
        Some(samples) => samples,
        // Not held in memory (an old recording): read it from disk.
        None => return engine.transcribe(wav_path),
    };
    if let Some(fast) = &voice.fast_voice {
        match super::cloud::transcribe(fast.provider, &fast.model, &samples) {
            Ok(text) => return Ok(text),
            Err(e) => log::warn!("fast voice failed, using local Whisper: {e}"),
        }
    }
    if let Some((len, text)) = early {
        if early_covers(&samples, len) {
            log::info!("reusing early transcript ({} of {} samples)", len, samples.len());
            return Ok(text);
        }
    }
    engine.transcribe_samples(&samples)
}

pub fn spawn_worker(app: AppHandle, mut engine: impl SpeechEngine + 'static) -> SpeechWorkerHandle {
    let (job_tx, job_rx) = sync_channel::<Job>(JOB_QUEUE_CAPACITY);
    let pending = Arc::new(Mutex::new(Pending::default()));

    let worker_app = app.clone();
    let worker_pending = pending.clone();
    thread::spawn(move || {
        // Load the model now, not on the first request: that first request
        // would otherwise wait 1–3 s for a 148 MB model to load.
        let started = std::time::Instant::now();
        match engine.initialize() {
            Ok(()) => log::info!("speech model loaded in {} ms", started.elapsed().as_millis()),
            Err(e) => log::warn!("speech model not preloaded (will retry on first use): {e}"),
        }
        // Early transcripts by recording: (samples covered, text).
        let mut early_results: HashMap<String, (usize, String)> = HashMap::new();
        while let Ok(job) = job_rx.recv() {
            let wav_path = match job {
                Job::Early { path, samples } => {
                    let stale = {
                        let mut pending = worker_pending.lock().unwrap();
                        let newest = pending.early.get(&path).copied().unwrap_or(0);
                        let stale = pending.finals.contains(&path) || newest > samples.len();
                        if newest == samples.len() {
                            pending.early.remove(&path);
                        }
                        stale
                    };
                    let voice = voice_config(&worker_app);
                    if stale || !voice.early_transcription || voice.fast_voice.is_some() {
                        continue;
                    }
                    let started = std::time::Instant::now();
                    match engine.transcribe_samples(&samples) {
                        Ok(text) => {
                            log::info!(
                                "early transcription of {} ms audio in {} ms",
                                samples.len() / 16,
                                started.elapsed().as_millis()
                            );
                            // One recording is in flight at a time.
                            early_results.retain(|k, _| k == &path);
                            early_results.insert(path, (samples.len(), text));
                        }
                        Err(e) => log::warn!("early transcription failed: {e}"),
                    }
                    continue;
                }
                Job::Final { path } => path,
            };
            let recording_path = wav_path.display().to_string();
            {
                let mut pending = worker_pending.lock().unwrap();
                pending.finals.remove(&recording_path);
                pending.early.remove(&recording_path);
            }
            let _ = worker_app.emit(
                "transcription-started",
                TranscriptionStartedPayload {
                    recording_path: recording_path.clone(),
                },
            );

            let early = early_results.remove(&recording_path);
            match transcribe_final(&worker_app, &mut engine, &wav_path, early) {
                Ok(transcript) => {
                    if let Err(e) = write_transcript_sidecar(&wav_path, &transcript) {
                        log::error!("failed to write transcript sidecar for {wav_path:?}: {e}");
                    }

                    // An empty result means no usable speech was recognized.
                    // Do not launch the intent router or action engine for it.
                    if !transcript.trim().is_empty() {
                        // Local intent routing preserves direct dictation and
                        // handles exact app launches before using the selected
                        // provider for complex desktop commands.
                        if let Err(e) = worker_app
                            .state::<crate::engine::EngineHandle>()
                            .submit_recording(&recording_path, transcript.clone())
                        {
                            log::error!("failed to enqueue engine task: {e}");
                        }
                    }

                    let _ = worker_app.emit(
                        "transcription-completed",
                        TranscriptionCompletedPayload {
                            recording_path,
                            transcript,
                        },
                    );
                }
                Err(e) => {
                    let _ = worker_app.emit(
                        "transcription-failed",
                        TranscriptionFailedPayload {
                            recording_path,
                            error: e.to_string(),
                        },
                    );
                }
            }

            // Extends the overlay's visibility a little so the result is
            // seen, then lets it fade on the usual idle timer.
            crate::overlay::schedule_hide(&worker_app);
        }
    });

    Arc::new(SpeechWorker {
        job_tx,
        pending,
        app,
    })
}

fn write_transcript_sidecar(wav_path: &std::path::Path, transcript: &str) -> std::io::Result<()> {
    std::fs::write(wav_path.with_extension("txt"), transcript)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tone(len: usize, amp: f32) -> Vec<f32> {
        (0..len).map(|i| amp * ((i as f32) * 0.3).sin()).collect()
    }

    #[test]
    fn early_transcript_reused_only_when_tail_is_silent() {
        let mut samples = vec![0.0005; 8000];
        samples.extend(tone(16000, 0.3));
        samples.extend(vec![0.0005; 8000]);
        let early_len = samples.len();
        // Only silence after the pause.
        let mut silent_tail = samples.clone();
        silent_tail.extend(vec![0.0005; 6000]);
        assert!(early_covers(&silent_tail, early_len));
        // The speaker went on talking.
        let mut spoken_tail = samples.clone();
        spoken_tail.extend(tone(8000, 0.3));
        assert!(!early_covers(&spoken_tail, early_len));
        assert!(!early_covers(&samples, 0));
        assert!(!early_covers(&samples, samples.len() + 1));
    }
}
