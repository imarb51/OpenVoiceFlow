//! Microphone capture -> downmix/resample -> 16kHz mono WAV, per docs/ARCHITECTURE.md.
//!
//! Two dedicated OS threads per recording:
//! - capture thread: owns the cpal::Device/Stream for its whole lifetime (built and
//!   dropped on the same thread, since WASAPI streams are not meant to hop threads).
//!   Its audio callback only copies samples into a bounded channel.
//! - worker thread: downmixes, resamples to 16kHz, encodes to WAV, and emits a
//!   throttled RMS/peak level event for the UI.

use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver as StdReceiver, Sender as StdSender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use crossbeam_channel::{Receiver as CbReceiver, Sender as CbSender};
use rubato::{Resampler, SincFixedIn, SincInterpolationParameters, SincInterpolationType, WindowFunction};
use serde::Serialize;
use tauri::{AppHandle, Emitter};

const TARGET_SAMPLE_RATE: u32 = 16_000;
const RESAMPLE_CHUNK_SIZE: usize = 1024;
const LEVEL_EMIT_INTERVAL: Duration = Duration::from_millis(75);
const CAPTURE_CHANNEL_CAPACITY: usize = 64;
const DEVICE_READY_TIMEOUT: Duration = Duration::from_secs(5);
/// Finished recordings kept in memory for the speech worker.
const RECORDED_KEEP: usize = 4;

/// Called with (recording path, audio so far at 16 kHz, speech end sample)
/// when the speaker pauses while still recording.
pub type EarlySink = Arc<dyn Fn(String, Arc<Vec<f32>>, usize) + Send + Sync>;

/// 16 kHz mono samples of recent recordings, by WAV path. The speech worker
/// takes them from here instead of reading the WAV back from disk.
static RECORDED: Mutex<Vec<(String, Arc<Vec<f32>>)>> = Mutex::new(Vec::new());

/// Takes the in-memory samples of a finished recording, if still held.
pub fn take_samples(path: &str) -> Option<Arc<Vec<f32>>> {
    let mut recorded = RECORDED.lock().unwrap();
    let index = recorded.iter().position(|(p, _)| p == path)?;
    Some(recorded.remove(index).1)
}

fn keep_samples(path: String, samples: Arc<Vec<f32>>) {
    let mut recorded = RECORDED.lock().unwrap();
    recorded.push((path, samples));
    let excess = recorded.len().saturating_sub(RECORDED_KEEP);
    recorded.drain(..excess);
}
/// A recording whose loudest sample stays below this (about -66 dBFS) carried
/// no usable sound. Windows delivers pure silence, without an error, when
/// microphone privacy settings block desktop apps, and a muted or wrong
/// default device looks the same.
pub const SILENT_PEAK: f32 = 0.0005;

/// Whether a recording's peak level means no sound reached the app.
pub fn is_silent(peak: f32) -> bool {
    peak < SILENT_PEAK
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecordingState {
    Idle,
    Initializing,
    Recording,
    FinalizingWav,
}

#[derive(Debug, thiserror::Error)]
pub enum AudioError {
    #[error("invalid recording state transition (currently {0:?})")]
    InvalidTransition(RecordingState),
    #[error("audio device error: {0}")]
    Device(String),
    #[error("io error: {0}")]
    Io(String),
}

#[derive(Serialize, Clone)]
pub struct RecordingErrorPayload {
    pub message: String,
}

impl AudioError {
    /// A short, user-facing message for the overlay — the raw error text
    /// (WASAPI HRESULTs, etc.) isn't meaningful to someone dictating.
    pub fn user_message(&self) -> String {
        match self {
            AudioError::Device(reason) if reason.contains("0x8889000A") => {
                "Another application is using the microphone".to_string()
            }
            AudioError::Device(reason) if reason.contains("no input device available") => {
                "No microphone input device was found. Check Windows Settings > System > Sound > Input.".to_string()
            }
            AudioError::Device(reason)
                if reason.contains("0x80070005")
                    || reason.to_ascii_lowercase().contains("access denied") =>
            {
                "Windows denied microphone access. Turn on Microphone access and Let desktop apps access your microphone in Privacy & security > Microphone.".to_string()
            }
            AudioError::Device(reason) if reason.contains("unsupported sample format:") => {
                format!("The selected microphone format is not supported: {reason}")
            }
            AudioError::Device(reason) => format!("Microphone startup failed: {reason}"),
            AudioError::InvalidTransition(_) => "Already recording".to_string(),
            AudioError::Io(_) => "Couldn't save the recording".to_string(),
        }
    }
}

#[derive(Serialize, Clone)]
struct RecordingStartedPayload {
    path: String,
}

#[derive(Serialize, Clone)]
struct RecordingStoppedPayload {
    path: String,
    /// Loudest absolute sample over the whole recording (0.0–1.0).
    peak: f32,
    /// Name of the input device actually used.
    device: String,
}

#[derive(Serialize, Clone)]
struct AudioLevelPayload {
    rms: f32,
    peak: f32,
}

struct CaptureReady {
    channels: u16,
    sample_rate: u32,
    device: String,
}

/// Result of a short microphone test capture.
#[derive(Serialize, Clone, Debug)]
pub struct InputLevel {
    pub device: String,
    pub peak: f32,
    pub rms: f32,
    pub silent: bool,
}

/// Owns the state machine and threads for a single in-progress recording.
/// Wrap in `Arc<Mutex<AudioRecorder>>` and manage via Tauri state so the
/// hotkey handler, tray menu, and (future) UI commands can all drive it.
pub struct AudioRecorder {
    state: Arc<Mutex<RecordingState>>,
    stop_tx: Option<StdSender<()>>,
    capture_thread: Option<JoinHandle<()>>,
    worker_thread: Option<JoinHandle<()>>,
    recordings_dir: PathBuf,
    input_device: Option<String>,
    early_sink: Option<EarlySink>,
}

impl AudioRecorder {
    pub fn new(recordings_dir: PathBuf) -> Self {
        Self {
            state: Arc::new(Mutex::new(RecordingState::Idle)),
            stop_tx: None,
            capture_thread: None,
            worker_thread: None,
            recordings_dir,
            input_device: None,
            early_sink: None,
        }
    }

    /// Receives audio at speech pauses for early transcription.
    pub fn set_early_sink(&mut self, sink: Option<EarlySink>) {
        self.early_sink = sink;
    }

    /// Chooses the microphone for future recordings (`None` = Windows default).
    pub fn set_input_device(&mut self, device: Option<String>) {
        self.input_device = device;
    }

    pub fn state(&self) -> RecordingState {
        *self.state.lock().unwrap()
    }

    /// Begins recording. Blocks briefly (bounded by `DEVICE_READY_TIMEOUT`) while the
    /// capture thread opens the input device, so callers know immediately whether the
    /// device is usable, then returns while the recording continues in the background.
    pub fn start(&mut self, app: AppHandle) -> Result<(), AudioError> {
        {
            let mut state = self.state.lock().unwrap();
            if *state != RecordingState::Idle {
                return Err(AudioError::InvalidTransition(*state));
            }
            *state = RecordingState::Initializing;
        }

        if let Err(error) = std::fs::create_dir_all(&self.recordings_dir) {
            *self.state.lock().unwrap() = RecordingState::Idle;
            return Err(AudioError::Io(error.to_string()));
        }
        let filename = format!(
            "{}.wav",
            chrono::Local::now().format("%Y%m%d_%H%M%S%3f")
        );
        let output_path = self.recordings_dir.join(filename);

        let (raw_tx, raw_rx) = crossbeam_channel::bounded::<Vec<f32>>(CAPTURE_CHANNEL_CAPACITY);
        let (stop_tx, stop_rx) = std::sync::mpsc::channel::<()>();
        let (ready_tx, ready_rx) = std::sync::mpsc::channel::<Result<CaptureReady, String>>();

        let capture_thread =
            spawn_capture_thread(self.input_device.clone(), raw_tx, stop_rx, ready_tx);

        let ready = match ready_rx.recv_timeout(DEVICE_READY_TIMEOUT) {
            Ok(Ok(ready)) => ready,
            Ok(Err(reason)) => {
                *self.state.lock().unwrap() = RecordingState::Idle;
                let _ = capture_thread.join();
                return Err(AudioError::Device(reason));
            }
            Err(_) => {
                *self.state.lock().unwrap() = RecordingState::Idle;
                return Err(AudioError::Device(
                    "timed out waiting for audio device to initialize".into(),
                ));
            }
        };

        let worker_thread = {
            let state_for_worker = Arc::clone(&self.state);
            let app_for_worker = app.clone();
            let output_path_for_worker = output_path.clone();
            let early_sink = self.early_sink.clone();
            log::info!(
                "recording from '{}' ({} ch, {} Hz)",
                ready.device,
                ready.channels,
                ready.sample_rate
            );
            thread::spawn(move || {
                run_worker(
                    raw_rx,
                    ready.channels,
                    ready.sample_rate,
                    ready.device,
                    output_path_for_worker,
                    app_for_worker,
                    state_for_worker,
                    early_sink,
                );
            })
        };

        self.stop_tx = Some(stop_tx);
        self.capture_thread = Some(capture_thread);
        self.worker_thread = Some(worker_thread);
        *self.state.lock().unwrap() = RecordingState::Recording;

        let _ = app.emit(
            "recording-started",
            RecordingStartedPayload {
                path: output_path.display().to_string(),
            },
        );

        Ok(())
    }

    /// Signals the capture thread to stop and waits for it to release the device.
    /// The worker thread keeps running in the background to flush/encode the WAV
    /// file; it flips the state back to `Idle` and emits `recording-stopped` itself
    /// once finalization completes, so this call does not block on that.
    pub fn stop(&mut self) -> Result<(), AudioError> {
        {
            let mut state = self.state.lock().unwrap();
            if *state != RecordingState::Recording {
                return Err(AudioError::InvalidTransition(*state));
            }
            // Enter finalization before closing the capture stream. The WAV
            // worker can drain and finish while we join the capture thread;
            // setting this state after join could overwrite its final Idle.
            *state = RecordingState::FinalizingWav;
        }

        if let Some(tx) = self.stop_tx.take() {
            let _ = tx.send(());
        }
        if let Some(handle) = self.capture_thread.take() {
            let _ = handle.join();
        }

        // Dropping the handle without joining lets the worker finish in the
        // background; it owns the app handle it needs to emit completion.
        self.worker_thread = None;

        Ok(())
    }
}

pub type AudioRecorderHandle = Arc<Mutex<AudioRecorder>>;

/// Opens the named input device, falling back to the system default when no
/// name is given or the named device is not connected any more.
fn open_input_device(host: &cpal::Host, name: Option<&str>) -> Result<(cpal::Device, String), String> {
    if let Some(wanted) = name {
        let found = host
            .input_devices()
            .ok()
            .and_then(|mut devices| devices.find(|d| d.name().ok().as_deref() == Some(wanted)));
        match found {
            Some(device) => return Ok((device, wanted.to_string())),
            None => log::warn!("selected microphone '{wanted}' not found; using the default input device"),
        }
    }
    let device = host
        .default_input_device()
        .ok_or_else(|| "no input device available".to_string())?;
    let name = device.name().unwrap_or_else(|_| "default input device".into());
    Ok((device, name))
}

fn spawn_capture_thread(
    device_name: Option<String>,
    raw_tx: CbSender<Vec<f32>>,
    stop_rx: StdReceiver<()>,
    ready_tx: StdSender<Result<CaptureReady, String>>,
) -> JoinHandle<()> {
    thread::spawn(move || {
        let host = cpal::default_host();
        let (device, device_name) = match open_input_device(&host, device_name.as_deref()) {
            Ok(found) => found,
            Err(reason) => {
                let _ = ready_tx.send(Err(reason));
                return;
            }
        };

        let supported_config = match device.default_input_config() {
            Ok(config) => config,
            Err(e) => {
                let _ = ready_tx.send(Err(format!("failed to read input config: {e}")));
                return;
            }
        };

        let channels = supported_config.channels();
        let sample_rate = supported_config.sample_rate().0;
        let sample_format = supported_config.sample_format();
        let stream_config: cpal::StreamConfig = supported_config.into();

        let stream_result = match sample_format {
            cpal::SampleFormat::I8 => build_input_stream::<i8>(&device, &stream_config, raw_tx),
            cpal::SampleFormat::I16 => build_input_stream::<i16>(&device, &stream_config, raw_tx),
            cpal::SampleFormat::I32 => build_input_stream::<i32>(&device, &stream_config, raw_tx),
            cpal::SampleFormat::I64 => build_input_stream::<i64>(&device, &stream_config, raw_tx),
            cpal::SampleFormat::U8 => build_input_stream::<u8>(&device, &stream_config, raw_tx),
            cpal::SampleFormat::U16 => build_input_stream::<u16>(&device, &stream_config, raw_tx),
            cpal::SampleFormat::U32 => build_input_stream::<u32>(&device, &stream_config, raw_tx),
            cpal::SampleFormat::U64 => build_input_stream::<u64>(&device, &stream_config, raw_tx),
            cpal::SampleFormat::F32 => build_input_stream::<f32>(&device, &stream_config, raw_tx),
            cpal::SampleFormat::F64 => build_input_stream::<f64>(&device, &stream_config, raw_tx),
            other => {
                let _ = ready_tx.send(Err(format!("unsupported sample format: {other:?}")));
                return;
            }
        };

        let stream = match stream_result {
            Ok(stream) => stream,
            Err(e) => {
                let _ = ready_tx.send(Err(format!("failed to build input stream: {e}")));
                return;
            }
        };

        if let Err(e) = stream.play() {
            let _ = ready_tx.send(Err(format!("failed to start input stream: {e}")));
            return;
        }

        let _ = ready_tx.send(Ok(CaptureReady {
            channels,
            sample_rate,
            device: device_name,
        }));

        // Block until told to stop; the stream (and its device handle) is then
        // dropped on this same thread when the function returns.
        let _ = stop_rx.recv();
    })
}

fn build_input_stream<T>(
    device: &cpal::Device,
    config: &cpal::StreamConfig,
    raw_tx: CbSender<Vec<f32>>,
) -> Result<cpal::Stream, cpal::BuildStreamError>
where
    T: cpal::SizedSample + 'static,
    f32: cpal::FromSample<T>,
{
    device.build_input_stream(
        config,
        move |data: &[T], _: &cpal::InputCallbackInfo| {
            let converted = data
                .iter()
                .map(|&sample| <f32 as cpal::Sample>::from_sample(sample))
                .collect();
            let _ = raw_tx.try_send(converted);
        },
        |err| log::error!("cpal input stream error: {err}"),
        None,
    )
}

fn downmix_to_mono(interleaved: &[f32], channels: u16) -> Vec<f32> {
    if channels <= 1 {
        return interleaved.to_vec();
    }
    let channels = channels as usize;
    interleaved
        .chunks_exact(channels)
        .map(|frame| frame.iter().sum::<f32>() / channels as f32)
        .collect()
}

fn build_resampler(input_rate: u32, output_rate: u32) -> Option<SincFixedIn<f32>> {
    if input_rate == output_rate {
        return None;
    }
    let params = SincInterpolationParameters {
        sinc_len: 256,
        f_cutoff: 0.95,
        interpolation: SincInterpolationType::Linear,
        oversampling_factor: 256,
        window: WindowFunction::BlackmanHarris2,
    };
    SincFixedIn::<f32>::new(
        output_rate as f64 / input_rate as f64,
        2.0,
        params,
        RESAMPLE_CHUNK_SIZE,
        1,
    )
    .ok()
}

fn write_mono_f32_as_i16(writer: &mut hound::WavWriter<std::io::BufWriter<std::fs::File>>, samples: &[f32]) {
    for &sample in samples {
        let clamped = sample.clamp(-1.0, 1.0);
        let value = (clamped * i16::MAX as f32) as i16;
        let _ = writer.write_sample(value);
    }
}

fn run_worker(
    raw_rx: CbReceiver<Vec<f32>>,
    channels: u16,
    input_sample_rate: u32,
    device: String,
    output_path: PathBuf,
    app: AppHandle,
    state: Arc<Mutex<RecordingState>>,
    early_sink: Option<EarlySink>,
) {
    let spec = hound::WavSpec {
        channels: 1,
        sample_rate: TARGET_SAMPLE_RATE,
        bits_per_sample: 16,
        sample_format: hound::SampleFormat::Int,
    };

    let mut writer = match hound::WavWriter::create(&output_path, spec) {
        Ok(writer) => writer,
        Err(e) => {
            log::error!("failed to create WAV writer for {output_path:?}: {e}");
            *state.lock().unwrap() = RecordingState::Idle;
            return;
        }
    };

    let mut resampler = build_resampler(input_sample_rate, TARGET_SAMPLE_RATE);
    let mut pending_mono: Vec<f32> = Vec::new();

    let mut level_sum_sq: f64 = 0.0;
    let mut level_peak: f32 = 0.0;
    let mut level_count: usize = 0;
    let mut last_emit = Instant::now();
    let mut recording_peak: f32 = 0.0;
    // The 16 kHz recording, kept in memory for the speech worker, and the
    // pause detector that triggers early transcription.
    let mut recorded: Vec<f32> = Vec::new();
    let mut pauses = crate::speech::vad::PauseDetector::new();
    let path_string = output_path.display().to_string();
    let mut take = |samples: &[f32], writer: &mut hound::WavWriter<std::io::BufWriter<std::fs::File>>| {
        write_mono_f32_as_i16(writer, samples);
        recorded.extend_from_slice(samples);
        if let Some(speech_end) = pauses.push(samples) {
            if let Some(sink) = &early_sink {
                sink(path_string.clone(), Arc::new(recorded.clone()), speech_end);
            }
        }
    };

    while let Ok(chunk) = raw_rx.recv() {
        let mono = downmix_to_mono(&chunk, channels);

        for &sample in &mono {
            level_sum_sq += (sample as f64) * (sample as f64);
            level_peak = level_peak.max(sample.abs());
        }
        recording_peak = recording_peak.max(level_peak);
        level_count += mono.len();

        if last_emit.elapsed() >= LEVEL_EMIT_INTERVAL && level_count > 0 {
            let rms = (level_sum_sq / level_count as f64).sqrt() as f32;
            let _ = app.emit(
                "audio-level",
                AudioLevelPayload {
                    rms,
                    peak: level_peak,
                },
            );
            level_sum_sq = 0.0;
            level_peak = 0.0;
            level_count = 0;
            last_emit = Instant::now();
        }

        pending_mono.extend_from_slice(&mono);

        if let Some(resampler) = resampler.as_mut() {
            while pending_mono.len() >= RESAMPLE_CHUNK_SIZE {
                let in_chunk: Vec<f32> = pending_mono.drain(..RESAMPLE_CHUNK_SIZE).collect();
                match resampler.process(&[in_chunk], None) {
                    Ok(out) => take(&out[0], &mut writer),
                    Err(e) => log::error!("resample error: {e}"),
                }
            }
        } else {
            take(&pending_mono, &mut writer);
            pending_mono.clear();
        }
    }

    if let Some(resampler) = resampler.as_mut() {
        if !pending_mono.is_empty() {
            match resampler.process_partial(Some(&[pending_mono.clone()]), None) {
                Ok(out) => take(&out[0], &mut writer),
                Err(e) => log::error!("resample flush error: {e}"),
            }
            pending_mono.clear();
        }
        if let Ok(out) = resampler.process_partial::<Vec<f32>>(None, None) {
            if let Some(tail) = out.first() {
                take(tail, &mut writer);
            }
        }
    }
    drop(take);
    keep_samples(output_path.display().to_string(), Arc::new(recorded));

    if let Err(e) = writer.finalize() {
        log::error!("failed to finalize WAV file {output_path:?}: {e}");
    }

    if is_silent(recording_peak) {
        log::warn!("recording from '{device}' was silent (peak {recording_peak:.6})");
    }
    *state.lock().unwrap() = RecordingState::Idle;
    let _ = app.emit(
        "recording-stopped",
        RecordingStoppedPayload {
            path: output_path.display().to_string(),
            peak: recording_peak,
            device,
        },
    );
}

/// Records from the given (or default) microphone for `duration` without
/// saving anything, and reports how loud it was. Used by the setup screen's
/// microphone test. Must not run while a recording is in progress.
pub fn measure_input_level(device: Option<String>, duration: Duration) -> Result<InputLevel, AudioError> {
    let (raw_tx, raw_rx) = crossbeam_channel::bounded::<Vec<f32>>(CAPTURE_CHANNEL_CAPACITY);
    let (stop_tx, stop_rx) = std::sync::mpsc::channel::<()>();
    let (ready_tx, ready_rx) = std::sync::mpsc::channel::<Result<CaptureReady, String>>();
    let capture_thread = spawn_capture_thread(device, raw_tx, stop_rx, ready_tx);

    let ready = match ready_rx.recv_timeout(DEVICE_READY_TIMEOUT) {
        Ok(Ok(ready)) => ready,
        Ok(Err(reason)) => {
            let _ = capture_thread.join();
            return Err(AudioError::Device(reason));
        }
        Err(_) => {
            let _ = stop_tx.send(());
            return Err(AudioError::Device(
                "timed out waiting for audio device to initialize".into(),
            ));
        }
    };

    let deadline = Instant::now() + duration;
    let (mut peak, mut sum_sq, mut count) = (0.0f32, 0.0f64, 0usize);
    while let Some(remaining) = deadline.checked_duration_since(Instant::now()) {
        match raw_rx.recv_timeout(remaining) {
            Ok(chunk) => {
                for sample in downmix_to_mono(&chunk, ready.channels) {
                    peak = peak.max(sample.abs());
                    sum_sq += (sample as f64) * (sample as f64);
                    count += 1;
                }
            }
            Err(_) => break,
        }
    }
    let _ = stop_tx.send(());
    let _ = capture_thread.join();

    let rms = if count > 0 { (sum_sq / count as f64).sqrt() as f32 } else { 0.0 };
    log::info!("microphone test on '{}': peak {peak:.4}, rms {rms:.4}", ready.device);
    Ok(InputLevel {
        device: ready.device,
        peak,
        rms,
        silent: is_silent(peak),
    })
}

/// Name of the Windows default input device, if any.
pub fn default_input_device_name() -> Option<String> {
    cpal::default_host()
        .default_input_device()
        .and_then(|device| device.name().ok())
}

pub fn list_input_devices() -> Vec<String> {
    let host = cpal::default_host();
    match host.input_devices() {
        Ok(devices) => devices.filter_map(|d| d.name().ok()).collect(),
        Err(e) => {
            log::error!("failed to enumerate input devices: {e}");
            Vec::new()
        }
    }
}

#[derive(Serialize)]
pub struct RecordingInfo {
    pub name: String,
    pub path: String,
    pub created_at: String,
    pub size_bytes: u64,
    /// Populated from a `<timestamp>.txt` sidecar written by the speech
    /// worker (see `speech::worker`), if transcription has completed.
    pub transcript: Option<String>,
}

pub fn list_recordings(recordings_dir: &Path) -> Vec<RecordingInfo> {
    let entries = match std::fs::read_dir(recordings_dir) {
        Ok(entries) => entries,
        Err(_) => return Vec::new(),
    };

    let mut recordings: Vec<RecordingInfo> = entries
        .filter_map(|entry| entry.ok())
        .filter(|entry| entry.path().extension().and_then(|e| e.to_str()) == Some("wav"))
        .filter_map(|entry| {
            let metadata = entry.metadata().ok()?;
            let created = metadata
                .created()
                .or_else(|_| metadata.modified())
                .ok()?;
            let created_at: chrono::DateTime<chrono::Local> = created.into();
            let transcript = std::fs::read_to_string(entry.path().with_extension("txt")).ok();
            Some(RecordingInfo {
                name: entry.file_name().to_string_lossy().to_string(),
                path: entry.path().display().to_string(),
                created_at: created_at.to_rfc3339(),
                size_bytes: metadata.len(),
                transcript,
            })
        })
        .collect();

    recordings.sort_by(|a, b| b.created_at.cmp(&a.created_at));
    recordings
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn digital_silence_is_detected() {
        assert!(is_silent(0.0));
        assert!(is_silent(0.0001));
        assert!(!is_silent(0.01));
    }

    #[test]
    fn downmix_averages_channels() {
        assert_eq!(downmix_to_mono(&[0.5, -0.5, 1.0, 0.0], 2), vec![0.0, 0.5]);
        assert_eq!(downmix_to_mono(&[0.25, 0.5], 1), vec![0.25, 0.5]);
    }
}
