//! Energy-based voice activity detection for 16 kHz mono audio.
//!
//! Used to (1) start transcribing early, when the speaker pauses while still
//! holding the key, (2) decide whether that early transcript is still the
//! whole answer when the key is released, and (3) trim leading and trailing
//! silence so Whisper processes less audio.

/// 20 ms frames at 16 kHz.
pub const FRAME: usize = 320;
pub const SAMPLE_RATE: usize = 16_000;
/// Silence after speech that counts as a pause (400 ms).
const PAUSE_FRAMES: usize = 20;
/// Speech needed before a pause is worth an early transcription (240 ms).
const MIN_SPEECH_FRAMES: usize = 12;
/// Absolute floor for "speech" energy, for very quiet rooms.
const MIN_THRESHOLD: f32 = 0.004;
/// Consecutive loud frames that count as speech in the tail check (60 ms).
const TAIL_SPEECH_FRAMES: usize = 3;
/// Whisper refuses inputs shorter than one second.
const MIN_WHISPER_SAMPLES: usize = SAMPLE_RATE + SAMPLE_RATE / 10;

pub fn rms(frame: &[f32]) -> f32 {
    if frame.is_empty() {
        return 0.0;
    }
    (frame.iter().map(|s| s * s).sum::<f32>() / frame.len() as f32).sqrt()
}

fn frame_levels(samples: &[f32]) -> Vec<f32> {
    samples.chunks(FRAME).map(rms).collect()
}

/// Speech threshold for a recording: three times its noise floor (the 10th
/// percentile of frame energy), never below `MIN_THRESHOLD`.
pub fn threshold(samples: &[f32]) -> f32 {
    let mut levels = frame_levels(samples);
    if levels.is_empty() {
        return MIN_THRESHOLD;
    }
    levels.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let floor = levels[levels.len() / 10];
    (floor * 3.0).max(MIN_THRESHOLD)
}

/// True if `samples` contain at least 60 ms of continuous speech-level energy.
pub fn has_speech(samples: &[f32], threshold: f32) -> bool {
    let mut run = 0;
    for level in frame_levels(samples) {
        if level > threshold {
            run += 1;
            if run >= TAIL_SPEECH_FRAMES {
                return true;
            }
        } else {
            run = 0;
        }
    }
    false
}

/// Cuts silence before the first and after the last speech, keeping 300 ms
/// of padding, and pads to Whisper's one-second minimum.
pub fn trim_for_transcription(samples: &[f32]) -> Vec<f32> {
    let threshold = threshold(samples);
    let levels = frame_levels(samples);
    let first = levels.iter().position(|l| *l > threshold);
    let last = levels.iter().rposition(|l| *l > threshold);
    let mut out = match (first, last) {
        (Some(first), Some(last)) => {
            let pad = 15; // frames = 300 ms
            let start = first.saturating_sub(pad) * FRAME;
            let end = ((last + 1 + pad) * FRAME).min(samples.len());
            samples[start..end].to_vec()
        }
        _ => samples.to_vec(),
    };
    if out.len() < MIN_WHISPER_SAMPLES {
        out.resize(MIN_WHISPER_SAMPLES, 0.0);
    }
    out
}

/// Streaming pause detector fed with the recording as it is captured.
pub struct PauseDetector {
    pending: Vec<f32>,
    noise: Option<f32>,
    speech_frames: usize,
    silence_frames: usize,
    consumed: usize,
    last_speech_end: usize,
}

impl Default for PauseDetector {
    fn default() -> Self {
        Self::new()
    }
}

impl PauseDetector {
    pub fn new() -> Self {
        Self {
            pending: Vec::new(),
            noise: None,
            speech_frames: 0,
            silence_frames: 0,
            consumed: 0,
            last_speech_end: 0,
        }
    }

    /// Feeds captured samples. Returns the sample position where speech
    /// stopped when a pause after enough speech has just been detected.
    pub fn push(&mut self, samples: &[f32]) -> Option<usize> {
        self.pending.extend_from_slice(samples);
        let mut fired = None;
        while self.pending.len() >= FRAME {
            let frame: Vec<f32> = self.pending.drain(..FRAME).collect();
            self.consumed += FRAME;
            let level = rms(&frame);
            let noise = *self.noise.get_or_insert(level);
            // Track the noise floor: fall fast, rise slowly.
            self.noise = Some(if level < noise { level } else { noise * 0.995 + level * 0.005 });
            let threshold = (noise * 3.0).max(MIN_THRESHOLD);
            if level > threshold {
                self.speech_frames += 1;
                self.silence_frames = 0;
                self.last_speech_end = self.consumed;
            } else {
                self.silence_frames += 1;
                if self.silence_frames == PAUSE_FRAMES && self.speech_frames >= MIN_SPEECH_FRAMES {
                    // One early transcription per pause; new speech re-arms.
                    self.speech_frames = 0;
                    fired = Some(self.last_speech_end);
                }
            }
        }
        fired
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tone(ms: usize, amplitude: f32) -> Vec<f32> {
        (0..SAMPLE_RATE * ms / 1000)
            .map(|i| amplitude * (i as f32 * 0.07).sin())
            .collect()
    }
    fn noise(ms: usize, amplitude: f32) -> Vec<f32> {
        // Deterministic low-level hiss.
        (0..SAMPLE_RATE * ms / 1000)
            .map(|i| amplitude * (((i * 7919) % 1000) as f32 / 500.0 - 1.0))
            .collect()
    }

    #[test]
    fn pause_after_speech_fires_once_and_rearms() {
        let mut d = PauseDetector::new();
        assert_eq!(d.push(&noise(300, 0.001)), None);
        assert_eq!(d.push(&tone(600, 0.2)), None, "no pause while speaking");
        let fired = d.push(&noise(500, 0.001));
        let end = fired.expect("pause detected");
        assert!((SAMPLE_RATE * 880 / 1000..=SAMPLE_RATE * 920 / 1000).contains(&end), "{end}");
        assert_eq!(d.push(&noise(500, 0.001)), None, "only once per pause");
        d.push(&tone(400, 0.2));
        assert!(d.push(&noise(500, 0.001)).is_some(), "new speech re-arms");
    }

    #[test]
    fn short_blips_are_not_speech() {
        let mut d = PauseDetector::new();
        d.push(&noise(300, 0.001));
        d.push(&tone(100, 0.2));
        assert_eq!(d.push(&noise(600, 0.001)), None);
    }

    #[test]
    fn tail_check_and_trimming() {
        let mut recording = noise(1000, 0.001);
        recording.extend(tone(800, 0.2));
        recording.extend(noise(1500, 0.001));
        let t = threshold(&recording);
        assert!(t < 0.05);
        assert!(has_speech(&recording, t));
        assert!(!has_speech(&recording[SAMPLE_RATE * 2..], t), "silent tail");
        let trimmed = trim_for_transcription(&recording);
        assert!(trimmed.len() < recording.len());
        assert!(trimmed.len() >= SAMPLE_RATE * 1400 / 1000, "speech plus padding kept");
        // Short input is padded to Whisper's minimum.
        assert!(trim_for_transcription(&tone(200, 0.2)).len() >= SAMPLE_RATE);
        assert!(!has_speech(&noise(1000, 0.001), threshold(&noise(1000, 0.001))));
    }
}
