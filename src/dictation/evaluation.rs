//! Isolated seeded memory and structured observations through the production recording path.
use super::{
    config::{DictationConfig, LongTerm, MemoryConfig},
    engine::Recording,
    memory::{Memory, Observation, Snapshot},
    transport::Connection,
};
use crate::core::config::SecretValue;
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::{HashMap, HashSet},
    path::Path,
};

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct MemorySeed {
    pub long_term: Vec<LongTerm>,
    pub observations: Vec<Observation>,
}

impl MemorySeed {
    /// Reject seeds that production would silently discard or truncate before the first request.
    pub fn validate(&self, at: u64) -> Result<()> {
        MemoryConfig {
            enabled: true,
            long_term: self.long_term.clone(),
        }
        .validate()?;
        let mut counts = HashMap::new();
        let mut origins = HashSet::new();
        for t in &self.long_term {
            *counts.entry(t.context.clone()).or_insert(0usize) += 1;
        }
        ensure!(
            counts.len() <= 4 && counts.values().all(|n| *n <= 16),
            "seed vocabulary exceeds snapshot limits"
        );
        for o in &self.observations {
            ensure!(
                !o.recording.is_empty()
                    && o.recording.len() <= 128
                    && !o.recording.starts_with("sample:")
                    && !o.text.contains('\0')
                    && origins.insert((o.recording.clone(), o.segment)),
                "invalid seed observation"
            );
            counts.entry(o.context.clone()).or_insert(0);
        }
        ensure!(counts.len() <= 4, "seed contexts exceed snapshot limits");
        let memory = self.memory(at);
        // Production owns retention, including expiration and per-context limits.
        ensure!(
            memory.observation_count() == self.observations.len(),
            "seed observations would be discarded by production memory retention"
        );
        // Validate the untrimmed visible snapshot: raising the budget here would change production policy.
        let size = serde_json::to_string(&memory.untrimmed_snapshot(at))?
            .chars()
            .count();
        ensure!(size <= 6000, "seed snapshot exceeds memory budget");
        Ok(())
    }

    pub(super) fn memory(&self, at: u64) -> Memory {
        Memory::seeded(
            MemoryConfig {
                enabled: true,
                long_term: self.long_term.clone(),
            },
            self.observations.clone(),
            at,
        )
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SegmentTrace {
    pub index: usize,
    /// Captured 24 kHz sample count before protocol padding.
    pub source_samples: usize,
    /// Absent in legacy traces that gated history on total duration.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub speech_samples: Option<usize>,
    pub input: Snapshot,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_input: Option<super::memory::PromptInput>,
    pub output: Value,
}

/// Replays recording outputs using production memory, without any file or network access.
pub struct MemoryReplay {
    memory: Memory,
}

impl MemoryReplay {
    pub fn new(seed: &MemorySeed, at: u64) -> Self {
        Self {
            memory: seed.memory(at),
        }
    }
    pub fn snapshot(&self, at: u64) -> Snapshot {
        self.memory.snapshot(at)
    }

    pub fn replay(
        &self,
        id: &str,
        at: u64,
        traces: &[SegmentTrace],
        success: bool,
    ) -> Result<Self> {
        let mut memory = self.memory.clone();
        let stable = memory.stable_prefix();
        let mut previous = None;
        for trace in traces {
            ensure!(
                previous.is_none_or(|index| trace.index > index),
                "segment indices out of order"
            );
            let speech_samples = trace.speech_samples.unwrap_or(trace.source_samples);
            ensure!(
                speech_samples <= trace.source_samples,
                "speech exceeds segment duration"
            );
            let input = trace.prompt_input.as_ref().ok_or_else(|| {
                anyhow::anyhow!("Realtime trace lacks the current prompt input; rerun evaluation")
            })?;
            ensure!(
                *input == memory.prompt_input(&stable, at).for_segment(speech_samples)
                    && trace.input == input.snapshot(),
                "trace prompt input differs from replayed memory"
            );
            let result = super::result::DictationResult::parse(&trace.output.to_string())?;
            memory.learn(&format!("sample:{id}"), trace.index, &result, at);
            previous = Some(trace.index);
        }
        Ok(Self {
            memory: if success { memory } else { self.memory.clone() },
        })
    }
}

/// Owns an ephemeral connection and memory for exactly one explicitly seeded scenario.
pub struct RealtimeEvaluator {
    settings: DictationConfig,
    key: Option<SecretValue>,
    runtime: tokio::runtime::Runtime,
    memory: Memory,
    connection: Option<Connection>,
}

impl RealtimeEvaluator {
    pub fn new(
        settings: DictationConfig,
        key: Option<SecretValue>,
        seed: &MemorySeed,
        at: u64,
    ) -> Result<Self> {
        settings.validate()?;
        seed.validate(at)?;
        Ok(Self {
            settings,
            key,
            runtime: tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?,
            memory: seed.memory(at),
            connection: None,
        })
    }

    pub fn snapshot(&self, at: u64) -> Snapshot {
        self.memory.snapshot(at)
    }

    /// A failed recording rolls back its memory updates and resets its connection, as the live worker does.
    pub fn transcribe(
        &mut self,
        path: &Path,
        id: &str,
        at: u64,
        language: Option<String>,
    ) -> (Result<String>, Vec<SegmentTrace>) {
        let mut recording = Recording::for_evaluation(format!("sample:{id}"), at);
        let mut memory = self.memory.clone();
        let result = self.runtime.block_on(async {
            let reader = crate::audio::WavChunkReader::open(path)?;
            if self.connection.is_none() {
                self.connection = Some(
                    Connection::connect(&self.settings, self.key.as_ref().map(SecretValue::expose))
                        .await?,
                );
            }
            let connection = &mut self.connection;
            for frame in reader {
                recording.push(connection, &mut memory, &frame?).await?;
            }
            recording.finish(connection, &mut memory).await?;
            let text = recording.text(language);
            ensure!(!text.is_empty(), "STT returned empty text");
            Ok(text)
        });
        if result.is_ok() {
            self.memory = memory;
        } else {
            self.connection = None;
        }
        (result, recording.traces())
    }
}

pub use MemoryReplay as Replay;

#[cfg(test)]
mod tests;
