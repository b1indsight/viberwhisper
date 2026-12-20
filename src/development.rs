//! Opt-in interfaces for external tools that exercise the desktop recognition pipeline.
//! Enable `dev-tools` on the library dependency.

pub use crate::audio::{
    WavChunk, WavChunkReader, chunk::encode_i16_wav, prepare_for_transcription,
    recorder::InputFault, replay_wav,
};
pub use crate::core::{
    config::{ConfigDocument, ConfigStore, SecretValue, config_dir},
    listener::ListenerConfig,
    orchestrator::{SessionError, SessionOrchestrator},
    recognition::{RecognitionConfig, finish_transcription, memory_path},
};
pub use crate::dictation::{
    DictationResult, INPUT_LAYOUT, MemorySeed, OfflineDictation, Progress, RealtimeEvaluator,
    Replay, SegmentTrace, Snapshot,
    config::{DictationConfig, LongTerm, TermKind, valid_label, valid_term},
    copy_memory,
};
pub use crate::postprocess::{PostProcessConfig, PostProcessor};
pub use crate::session::SessionId;
pub use crate::text::merge_texts;
pub use crate::transcriber::{TranscribeError, Transcriber, TranscriberMetadata};
pub use crate::ui::listener::run_capture;

/// Work moved off the UI thread when raw transcription finishes.
pub type RecordingFinalizer = Box<dyn FnOnce(Result<String, SessionError>) + Send>;

/// Receives raw audio and HTTP transcription instead of displaying or injecting text.
/// Only one recording can be active. A cancelled session never receives a final result.
pub trait RecordingSink {
    fn start(&mut self, id: SessionId) -> anyhow::Result<()>;
    fn push(&mut self, id: SessionId, chunk: WavChunk) -> anyhow::Result<()>;
    fn cancel(&mut self, id: SessionId);
    /// Detach the recording before waiting for recognition on the worker.
    fn take_finalizer(&mut self, id: SessionId) -> RecordingFinalizer;
}
