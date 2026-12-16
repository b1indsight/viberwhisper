pub mod api;
#[cfg(test)]
pub use api::MockTranscriber;
#[cfg(feature = "dev-tools")]
pub use api::TranscriberMetadata;
pub use api::{ApiTranscriber, Transcriber, TranscriberConfig};

use std::fmt;

/// Structured failure for a single transcription request.
///
/// Producers construct the variant directly instead of encoding the failure in
/// an error string, so downstream layers (retry logic, the session orchestrator)
/// can match on it without parsing messages.
#[derive(Debug, Clone)]
pub enum TranscribeError {
    /// The API returned an HTTP error response (4xx or 5xx).
    Api { status: u16, body: String },
    /// A network or I/O error.
    Network(String),
    /// The provider rejected a Realtime operation without an HTTP status.
    Service(String),
    /// The provider sent a malformed or unusable result.
    InvalidResponse(String),
    /// Audio arrived faster than the bounded recognition queue could drain.
    Backlog,
    /// Local audio processing or worker failure.
    Internal(String),
    /// A request or convergence deadline elapsed.
    Timeout,
}

impl fmt::Display for TranscribeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            TranscribeError::Api { status, body } => {
                write!(f, "API error {}: {}", status, body)
            }
            TranscribeError::Network(msg) => write!(f, "Network error: {}", msg),
            TranscribeError::Service(msg) => write!(f, "Service error: {msg}"),
            TranscribeError::InvalidResponse(msg) => write!(f, "Invalid response: {msg}"),
            TranscribeError::Backlog => write!(f, "Audio backlog exceeded its bounded capacity"),
            TranscribeError::Internal(msg) => write!(f, "Internal error: {msg}"),
            TranscribeError::Timeout => write!(f, "Transcription timeout"),
        }
    }
}

impl std::error::Error for TranscribeError {}
