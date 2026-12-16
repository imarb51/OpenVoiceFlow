//! Opt-in cloud transcription ("fast voice"), for computers where local
//! Whisper is slow. Off by default: audio leaves the computer only when the
//! user turns this on in Settings. Any failure falls back to local Whisper.
use crate::ai_config::{self, AiProvider};
use std::time::Duration;

/// Providers with an OpenAI-compatible `/audio/transcriptions` endpoint.
pub fn endpoint(provider: AiProvider) -> Result<&'static str, String> {
    match provider {
        AiProvider::OpenAi => Ok("https://api.openai.com/v1/audio/transcriptions"),
        AiProvider::Groq => Ok("https://api.groq.com/openai/v1/audio/transcriptions"),
        _ => Err("Fast voice supports OpenAI and Groq".into()),
    }
}

pub fn default_model(provider: AiProvider) -> &'static str {
    match provider {
        AiProvider::Groq => "whisper-large-v3-turbo",
        _ => "gpt-4o-mini-transcribe",
    }
}

/// 16 kHz mono 16-bit WAV bytes.
pub fn wav_bytes(samples: &[f32]) -> Result<Vec<u8>, String> {
    let spec = hound::WavSpec {
        channels: 1,
        sample_rate: 16_000,
        bits_per_sample: 16,
        sample_format: hound::SampleFormat::Int,
    };
    let mut cursor = std::io::Cursor::new(Vec::new());
    {
        let mut writer = hound::WavWriter::new(&mut cursor, spec).map_err(|e| e.to_string())?;
        for s in samples {
            writer
                .write_sample((s.clamp(-1.0, 1.0) * i16::MAX as f32) as i16)
                .map_err(|e| e.to_string())?;
        }
        writer.finalize().map_err(|e| e.to_string())?;
    }
    Ok(cursor.into_inner())
}

/// Transcribes with the given provider and model. Blocking; call from the
/// speech worker thread.
pub fn transcribe(provider: AiProvider, model: &str, samples: &[f32]) -> Result<String, String> {
    let url = endpoint(provider)?;
    let key = ai_config::api_key(provider)?;
    let trimmed = super::vad::trim_for_transcription(samples);
    let wav = wav_bytes(&trimmed)?;
    let model = if model.trim().is_empty() {
        default_model(provider).to_string()
    } else {
        model.to_string()
    };
    let started = std::time::Instant::now();
    let text = tauri::async_runtime::block_on(async move {
        let file = reqwest::multipart::Part::bytes(wav)
            .file_name("speech.wav")
            .mime_str("audio/wav")
            .map_err(|e| e.to_string())?;
        let form = reqwest::multipart::Form::new()
            .text("model", model)
            .text("response_format", "json")
            .part("file", file);
        let response = crate::engine::http::client()
            .post(url)
            .bearer_auth(&key)
            .timeout(Duration::from_secs(15))
            .multipart(form)
            .send()
            .await
            .map_err(|e| format!("fast voice request failed: {e}"))?;
        let status = response.status();
        let body: serde_json::Value = response
            .json()
            .await
            .map_err(|_| "fast voice returned invalid JSON".to_string())?;
        if !status.is_success() {
            let message = body["error"]["message"]
                .as_str()
                .unwrap_or("request rejected")
                .replace(&key, "[redacted]");
            return Err(format!("fast voice HTTP {}: {}", status.as_u16(), message));
        }
        body["text"]
            .as_str()
            .map(|t| t.trim().to_string())
            .ok_or_else(|| "fast voice reply has no text".to_string())
    })?;
    log::info!(
        "cloud transcription provider={} in {} ms",
        provider.id(),
        started.elapsed().as_millis()
    );
    Ok(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wav_encoding_and_endpoints() {
        let bytes = wav_bytes(&[0.0, 0.5, -0.5, 1.5]).unwrap();
        assert_eq!(&bytes[..4], b"RIFF");
        assert_eq!(bytes.len(), 44 + 4 * 2);
        let reader = hound::WavReader::new(std::io::Cursor::new(bytes)).unwrap();
        assert_eq!(reader.spec().sample_rate, 16_000);
        assert!(endpoint(AiProvider::Groq).unwrap().contains("groq.com"));
        assert!(endpoint(AiProvider::Anthropic).is_err());
        assert_eq!(default_model(AiProvider::OpenAi), "gpt-4o-mini-transcribe");
    }
}
