//! Local speech-to-text: the speech engine trait plus the Phase 2 implementation
//! (`whisper_engine`), a persistent transcription worker (`worker`), and model
//! download/status handling (`model_manager`). See docs/ARCHITECTURE.md.

use std::path::Path;

pub mod cloud;
mod model_manager;
mod provider;
pub mod vad;
mod whisper_engine;
mod worker;

pub use model_manager::{
    download_model, install_bundled_model, model_path, model_status, ModelDownloadGuard,
    ModelStatus,
};
pub use provider::test_connection;
pub use whisper_engine::WhisperCppEngine;
pub use worker::{spawn_worker, SpeechWorkerHandle};

#[derive(Debug, thiserror::Error)]
pub enum SpeechError {
    #[error("model not found at {0}")]
    ModelNotFound(String),
    #[error("failed to initialize speech engine: {0}")]
    InitFailed(String),
    #[error("transcription failed: {0}")]
    TranscribeFailed(String),
    /// Reserved for `SpeechEngine::stream()`, unused until a later phase
    /// implements real-time transcription.
    #[allow(dead_code)]
    #[error("not supported: {0}")]
    NotSupported(String),
}

/// The local speech-to-text engine (`WhisperCppEngine`). The optional cloud
/// "fast voice" (`cloud`) is separate, opt-in, and falls back to this engine.
pub trait SpeechEngine: Send {
    fn initialize(&mut self) -> Result<(), SpeechError>;
    fn transcribe(&mut self, wav_path: &Path) -> Result<String, SpeechError>;
    /// Transcribes 16 kHz mono samples already in memory.
    fn transcribe_samples(&mut self, samples: &[f32]) -> Result<String, SpeechError>;
    /// Real-time streaming transcription. Not implemented in Phase 2 (batch-only);
    /// returns `SpeechError::NotSupported` until a later phase taps the same
    /// audio worker-thread output used for the batch pipeline. Unused (and
    /// thus not yet called) until that phase.
    #[allow(dead_code)]
    fn stream(&mut self) -> Result<(), SpeechError>;
    /// Releases the loaded model. Unused until a later phase adds
    /// idle-unload or engine-swap behavior.
    #[allow(dead_code)]
    fn unload(&mut self);
}
