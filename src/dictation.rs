//! Realtime audio dictation with locally owned context and memory.

#[cfg(feature = "dev-tools")]
pub const INPUT_LAYOUT: &str = "stable-prefix-dynamic-audio-v5";
pub(crate) const UNKNOWN_CONTEXT: &str = "未知语境";

pub(crate) mod config;
mod correction;
mod engine;
mod feedback;
mod learning;
mod memory;
mod progress;
mod result;
mod text_stream;
mod transport;
pub(crate) use engine::{DictationWorker, RealtimeSession};
pub(crate) use feedback::{Confirmation, Transcript};
pub(crate) use learning::LearningWorker;
pub use progress::Progress;
mod offline;
pub use offline::OfflineDictation;
#[cfg(any(test, feature = "dev-tools"))]
mod evaluation;
#[cfg(feature = "dev-tools")]
pub use evaluation::{MemorySeed, RealtimeEvaluator, Replay, SegmentTrace};
pub use memory::Snapshot;
#[cfg(feature = "dev-tools")]
pub use memory::copy_memory;
pub use result::DictationResult;

#[cfg(test)]
mod tests;

#[cfg(test)]
mod test_support;
