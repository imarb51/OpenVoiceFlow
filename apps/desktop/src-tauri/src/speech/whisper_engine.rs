use std::path::{Path, PathBuf};

use whisper_rs::{
    FullParams, SamplingStrategy, WhisperContext, WhisperContextParameters, WhisperState,
};

use super::{SpeechEngine, SpeechError};

/// `SpeechEngine` implementation backed by whisper.cpp via `whisper-rs`.
/// CPU-only (no GPU feature flags enabled), so it runs on any machine with
/// no required cloud dependency. Loads the model lazily on first use so a
/// missing/not-yet-downloaded model doesn't block anything until it's
/// actually needed.
pub struct WhisperCppEngine {
    model_path: PathBuf,
    context: Option<WhisperContext>,
    /// Decoder state, reused between requests instead of re-allocated.
    state: Option<WhisperState>,
    threads: i32,
}

impl WhisperCppEngine {
    pub fn new(model_path: PathBuf) -> Self {
        let threads = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(4)
            .clamp(1, 8) as i32;
        Self {
            model_path,
            context: None,
            state: None,
            threads,
        }
    }
}

impl SpeechEngine for WhisperCppEngine {
    fn initialize(&mut self) -> Result<(), SpeechError> {
        if self.context.is_some() {
            return Ok(());
        }
        if !self.model_path.is_file() {
            return Err(SpeechError::ModelNotFound(
                self.model_path.display().to_string(),
            ));
        }
        let model_path_str = self
            .model_path
            .to_str()
            .ok_or_else(|| SpeechError::InitFailed("model path is not valid UTF-8".into()))?;

        let context =
            WhisperContext::new_with_params(model_path_str, WhisperContextParameters::default())
                .map_err(|e| SpeechError::InitFailed(e.to_string()))?;

        let state = context
            .create_state()
            .map_err(|e| SpeechError::InitFailed(e.to_string()))?;
        self.context = Some(context);
        self.state = Some(state);
        Ok(())
    }

    fn transcribe(&mut self, wav_path: &Path) -> Result<String, SpeechError> {
        let samples =
            read_wav_as_f32_mono(wav_path).map_err(|e| SpeechError::TranscribeFailed(e.to_string()))?;
        self.transcribe_samples(&samples)
    }

    fn transcribe_samples(&mut self, samples: &[f32]) -> Result<String, SpeechError> {
        self.initialize()?;
        let started = std::time::Instant::now();
        // Boost quiet microphones first, so their speech is not mistaken
        // for silence; then drop the silence around the speech (less audio
        // is less work).
        let mut boosted = samples.to_vec();
        let gain = normalize_quiet_audio(&mut boosted);
        if gain > 1.0 {
            log::info!("boosted quiet recording by {gain:.1}x before transcription");
        }
        let samples = super::vad::trim_for_transcription(&boosted);
        let threads = self.threads;
        let state = self.state.as_mut().expect("state is Some after initialize()");

        let mut params = FullParams::new(SamplingStrategy::Greedy { best_of: 1 });
        params.set_print_progress(false);
        params.set_print_special(false);
        params.set_print_realtime(false);
        params.set_print_timestamps(false);
        params.set_n_threads(threads);
        params.set_language(Some("en"));
        params.set_no_context(true);
        params.set_no_timestamps(true);

        state
            .full(params, &samples)
            .map_err(|e| SpeechError::TranscribeFailed(e.to_string()))?;

        let num_segments = state.full_n_segments();

        let mut transcript = String::new();
        for i in 0..num_segments {
            let Some(segment) = state.get_segment(i) else {
                continue;
            };
            // Whisper can occasionally produce a plausible phrase from room
            // noise or a recording where the user never spoke. Discard
            // segments it classifies as non-speech before they reach routing.
            if segment.no_speech_probability() >= 0.6 {
                continue;
            }
            let text = segment
                .to_str()
                .map_err(|e| SpeechError::TranscribeFailed(e.to_string()))?;
            let text = text.trim();
            if text.is_empty() {
                continue;
            }
            if !transcript.is_empty() {
                transcript.push(' ');
            }
            transcript.push_str(text);
        }

        log::info!(
            "transcribed {:.1} s of audio in {} ms",
            samples.len() as f32 / 16_000.0,
            started.elapsed().as_millis()
        );
        Ok(transcript)
    }

    fn stream(&mut self) -> Result<(), SpeechError> {
        Err(SpeechError::NotSupported(
            "streaming transcription is not implemented until a later phase".into(),
        ))
    }

    fn unload(&mut self) {
        self.state = None;
        self.context = None;
    }
}

fn read_wav_as_f32_mono(path: &Path) -> Result<Vec<f32>, hound::Error> {
    let mut reader = hound::WavReader::open(path)?;
    let spec = reader.spec();

    let samples: Vec<f32> = match spec.sample_format {
        hound::SampleFormat::Int => reader
            .samples::<i16>()
            .map(|s| s.map(|v| v as f32 / i16::MAX as f32))
            .collect::<Result<_, _>>()?,
        hound::SampleFormat::Float => reader.samples::<f32>().collect::<Result<_, _>>()?,
    };

    Ok(samples)
}

/// Quiet laptop microphones can record speech so softly that Whisper marks it
/// as non-speech and drops it. Raise the level of quiet (but not silent)
/// recordings so their loudest sample reaches `TARGET_PEAK`, with the boost
/// capped at `MAX_GAIN` so background hiss is not turned into "speech".
/// Returns the gain applied (1.0 when unchanged).
fn normalize_quiet_audio(samples: &mut [f32]) -> f32 {
    const TARGET_PEAK: f32 = 0.5;
    const MAX_GAIN: f32 = 20.0;
    let peak = samples.iter().fold(0.0f32, |peak, s| peak.max(s.abs()));
    if crate::audio::is_silent(peak) || peak >= TARGET_PEAK {
        return 1.0;
    }
    let gain = (TARGET_PEAK / peak).min(MAX_GAIN);
    for sample in samples.iter_mut() {
        *sample = (*sample * gain).clamp(-1.0, 1.0);
    }
    gain
}

#[cfg(test)]
mod tests {
    use super::normalize_quiet_audio;

    #[test]
    fn quiet_audio_is_boosted_to_target_peak() {
        let mut samples = vec![0.05, -0.1, 0.02];
        let gain = normalize_quiet_audio(&mut samples);
        assert!((gain - 5.0).abs() < 1e-4);
        assert!((samples[1] + 0.5).abs() < 1e-4);
    }

    #[test]
    fn boost_is_capped_and_silence_untouched() {
        let mut quiet = vec![0.001, -0.001];
        assert_eq!(normalize_quiet_audio(&mut quiet), 20.0);
        let mut silent = vec![0.0, 0.0001];
        assert_eq!(normalize_quiet_audio(&mut silent), 1.0);
        assert_eq!(silent, vec![0.0, 0.0001]);
        let mut loud = vec![0.9, -0.2];
        assert_eq!(normalize_quiet_audio(&mut loud), 1.0);
    }
}
