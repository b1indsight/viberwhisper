use anyhow::{Result, ensure};
use std::{
    path::PathBuf,
    sync::{Arc, Mutex, mpsc},
    time::{SystemTime, UNIX_EPOCH},
};
use tokio::sync::mpsc as async_mpsc;
use tokio_util::sync::CancellationToken;

use super::{
    config::DictationConfig,
    feedback::{Confirmation, Transcript},
    memory::Memory,
    progress::Progress,
    transport::{Connection, SegmentOutcome},
};
use crate::{
    audio::{
        PcmResampler, WavChunk, contains_audible_window,
        segment::{Segmentation, Segmenter},
    },
    core::{config::SecretValue, orchestrator::SessionError},
    transcriber::TranscribeError,
};

// A bounded backlog of 200 ms recorder frames. This is local backpressure, not a server limit.
const FRAME_QUEUE: usize = 300;

/// Per-recording I/O owned by the shared session orchestrator.
pub(crate) struct RealtimeSession {
    sender: async_mpsc::Sender<WavChunk>,
    result: mpsc::Receiver<Result<Transcript, SessionError>>,
    cancelled: CancellationToken,
    failure: Arc<Mutex<Option<String>>>,
}

struct Job {
    frames: async_mpsc::Receiver<WavChunk>,
    result: mpsc::SyncSender<Result<Transcript, SessionError>>,
    cancelled: CancellationToken,
    failure: Arc<Mutex<Option<String>>>,
    progress: Option<Progress>,
}

/// Keeps the Realtime connection and memory alive across recording sessions.
pub(crate) struct DictationWorker {
    jobs: async_mpsc::Sender<Job>,
    shutdown: CancellationToken,
    thread: Mutex<Option<std::thread::JoinHandle<()>>>,
}

impl DictationWorker {
    pub fn new(
        settings: DictationConfig,
        key: Option<SecretValue>,
        memory_path: Option<PathBuf>,
        language: Option<String>,
    ) -> Result<Self> {
        settings.validate()?;
        let memory = Memory::load(memory_path, settings.memory.clone(), now()).unwrap_or_else(|e| {
            tracing::warn!(error=%e, "Dictation memory unavailable; using ephemeral memory without overwriting the file");
            Memory::load(None, settings.memory.clone(), now()).expect("empty memory")
        });
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let (jobs, receiver) = async_mpsc::channel(1);
        let shutdown = CancellationToken::new();
        let worker_shutdown = shutdown.clone();
        let thread = std::thread::Builder::new()
            .name("realtime-dictation".into())
            .spawn(move || {
                runtime.block_on(worker(
                    settings,
                    key,
                    memory,
                    receiver,
                    language,
                    worker_shutdown,
                ));
                // The worker has finished; stalled blocking DNS must not delay thread exit.
                runtime.shutdown_background();
            })?;
        Ok(Self {
            jobs,
            shutdown,
            thread: Mutex::new(Some(thread)),
        })
    }

    /// Close pending previews and finish accepted feedback before the process exits.
    pub fn shutdown(&self) {
        self.shutdown.cancel();
        let mut thread = self.thread.lock().unwrap();
        if let Some(thread) = thread.take()
            && thread.join().is_err()
        {
            tracing::warn!("Realtime dictation worker panicked during shutdown");
        }
    }

    pub fn start_session(&self, progress: Option<Progress>) -> RealtimeSession {
        let (sender, frames) = async_mpsc::channel(FRAME_QUEUE);
        let (result_tx, result) = mpsc::sync_channel(1);
        let cancelled = progress
            .as_ref()
            .map_or_else(CancellationToken::new, |progress| {
                progress.cancelled.clone()
            });
        let failure = Arc::new(Mutex::new(None));
        if self
            .jobs
            .try_send(Job {
                frames,
                result: result_tx,
                cancelled: cancelled.clone(),
                failure: Arc::clone(&failure),
                progress,
            })
            .is_err()
        {
            *failure.lock().unwrap() = Some("Realtime worker unavailable".into());
        }
        RealtimeSession {
            sender,
            result,
            cancelled,
            failure,
        }
    }
}

impl Drop for DictationWorker {
    fn drop(&mut self) {
        self.shutdown();
    }
}

impl RealtimeSession {
    pub fn on_chunk_ready(&self, frame: WavChunk) {
        if self.sender.try_send(frame).is_err() {
            self.fail("Realtime audio backlog exceeded its bounded capacity or worker failed");
        }
    }

    pub fn recording_error(&self) -> Option<String> {
        self.failure.lock().unwrap().clone()
    }

    pub fn fail(&self, error: &str) {
        *self.failure.lock().unwrap() = Some(error.into());
        self.cancelled.cancel();
    }

    pub fn abort(self) {
        self.cancelled.cancel();
    }

    pub fn finish(self) -> Result<Transcript, SessionError> {
        drop(self.sender); // EOF follows all accepted frames, including the recorder tail.
        let outcome = self
            .result
            .recv()
            .unwrap_or_else(|_| Err(failed("Realtime worker stopped".into(), String::new())));
        if let Some(error) = self.failure.lock().unwrap().take()
            && outcome.is_ok()
        {
            return Err(failed(error, String::new()));
        }
        outcome
    }
}

fn failed(error: String, partial_text: String) -> SessionError {
    SessionError::PartialFailure {
        errors: vec![(0, TranscribeError::Network(error))],
        partial_text,
    }
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// Keep the socket idle until a recorder frame contains potential speech.
/// Only discard proven silence. After this frame, pauses belong to the segment timeline.
async fn first_audible_frame(
    frames: &mut async_mpsc::Receiver<WavChunk>,
    connection: &mut Option<Connection>,
) -> Option<WavChunk> {
    let audible = async {
        while let Some(frame) = frames.recv().await {
            if !matches!(contains_audible_window(&frame), Ok(false)) {
                return Some(frame);
            }
        }
        None
    };
    tokio::pin!(audible);
    if let Some(socket) = connection {
        tokio::select! {
            frame = &mut audible => return frame,
            _ = socket.idle() => *connection = None,
        }
    }
    audible.await
}

async fn worker(
    settings: DictationConfig,
    key: Option<SecretValue>,
    mut memory: Memory,
    mut jobs: async_mpsc::Receiver<Job>,
    language: Option<String>,
    shutdown: CancellationToken,
) {
    let mut connection: Option<Connection> = None;
    loop {
        let next = if let Some(socket) = &mut connection {
            tokio::select! {
                biased;
                _ = shutdown.cancelled() => break,
                job = jobs.recv() => job,
                _ = socket.idle() => { connection = None; continue; }
            }
        } else {
            tokio::select! {
                biased;
                _ = shutdown.cancelled() => break,
                job = jobs.recv() => job,
            }
        };
        let Some(mut job) = next else {
            break;
        };
        let mut working_memory = memory.clone();
        let mut recording = Recording::new(Segmentation::PauseAware);
        recording.isolate_segment_failures = true;
        recording.progress = job
            .progress
            .take()
            .map(|progress| (progress, language.clone()));
        let mut pending = None;
        let result = tokio::select! {
            biased;
            _ = shutdown.cancelled() => break,
            _ = job.cancelled.cancelled() => Err(anyhow::anyhow!("dictation cancelled")),
            result = async {
                let mut first_frame = first_audible_frame(&mut job.frames, &mut connection).await;
                if first_frame.is_none() {
                    return Ok(());
                }
                let mut reused_connection = connection.is_some();
                if connection.is_none() {
                    connection = Some(Connection::connect(&settings, key.as_ref().map(SecretValue::expose)).await?);
                }
                loop {
                    let socket = connection.as_mut().unwrap();
                    let frame = if first_frame.is_some() {
                        first_frame.take()
                    } else {
                        tokio::select! {
                            frame = job.frames.recv() => frame,
                            event = socket.receive_while_recording() => {
                                if let Err(error) = event {
                                    // An idle connection that died before any audio upload can safely reconnect once.
                                    if reused_connection && recording.has_not_uploaded() {
                                        tracing::warn!(%error, "Reused idle Realtime connection closed before upload; reconnecting");
                                        reused_connection = false;
                                        connection = Some(Connection::connect(&settings, key.as_ref().map(SecretValue::expose)).await?);
                                        continue;
                                    }
                                    return Err(error);
                                }
                                continue;
                            }
                        }
                    };
                    let Some(frame) = frame else { break; };
                    if reused_connection && recording.has_not_uploaded() {
                        recording
                            .push_with_reconnect(
                                connection.as_mut().unwrap(),
                                &mut working_memory,
                                &frame,
                                &settings,
                                key.as_ref().map(SecretValue::expose),
                                &mut reused_connection,
                            )
                            .await?;
                    } else {
                        recording
                            .push(connection.as_mut().unwrap(), &mut working_memory, &frame)
                            .await?;
                    }
                }
                if reused_connection && recording.has_not_uploaded() {
                    recording
                        .finish_with_reconnect(
                            connection.as_mut().unwrap(),
                            &mut working_memory,
                            &settings,
                            key.as_ref().map(SecretValue::expose),
                            &mut reused_connection,
                        )
                        .await
                } else {
                    recording
                        .finish(connection.as_mut().unwrap(), &mut working_memory)
                        .await
                }
            } => result,
        };
        let result = match result {
            Ok(()) if !job.cancelled.is_cancelled() && recording.segment_errors.is_empty() => {
                let prepared =
                    memory.prepare(std::mem::take(&mut recording.results), language.clone());
                let (confirmation, receiver) = Confirmation::channel();
                let text = prepared.text.clone();
                pending = Some((prepared, receiver));
                Ok(Transcript {
                    text,
                    confirmation: Some(confirmation),
                })
            }
            Ok(()) if !job.cancelled.is_cancelled() => {
                let errors = std::mem::take(&mut recording.segment_errors);
                // The preceding success arm handles recordings without segment errors.
                let (index, summary) = &errors[0];
                tracing::warn!(
                    failed_segments = errors.len(),
                    first_failed_request_id = %format_args!("{}-{index}", recording.id),
                    error = %summary,
                    "Realtime dictation completed with segment failures"
                );
                *job.failure.lock().unwrap() = Some(summary.clone());
                Err(SessionError::PartialFailure {
                    errors: errors
                        .into_iter()
                        .map(|(index, error)| (index, TranscribeError::Network(error)))
                        .collect(),
                    partial_text: recording.text(language.clone()),
                })
            }
            other => {
                if job.cancelled.is_cancelled()
                    && let Some(socket) = &mut connection
                {
                    // Cancellation is sent using the standard event before retiring an interrupted connection.
                    tokio::select! {
                        biased;
                        _ = shutdown.cancelled() => break,
                        result = socket.cancel() => {
                            if let Err(error) = result {
                                tracing::debug!(%error, "Retiring Realtime connection after cancellation cleanup failed");
                            }
                        }
                    }
                }
                connection = None; // Never replay an ambiguous audio commit after a connection failure.
                let failure = job.failure.lock().unwrap().clone();
                // Overflow/recorder failures also cancel the worker to stop intake.
                // Only a cancellation without a fault suppresses completed text.
                let user_cancelled = job.cancelled.is_cancelled() && failure.is_none();
                let error = failure.unwrap_or_else(|| {
                    other
                        .err()
                        .map_or_else(|| "dictation cancelled".into(), |e| e.to_string())
                });
                tracing::warn!(error=%error, "Realtime dictation failed");
                *job.failure.lock().unwrap() = Some(error.clone());
                Err(failed(
                    error,
                    if user_cancelled {
                        String::new()
                    } else {
                        recording.text(language.clone())
                    },
                ))
            }
        };
        let _ = job.result.send(result);
        if let Some((prepared, mut receiver)) = pending {
            // Keep answering control traffic while the user edits, without accepting
            // another recording until this result has been confirmed or discarded.
            let feedback = tokio::select! {
                biased;
                feedback = async {
                    loop {
                        if let Some(socket) = &mut connection {
                            tokio::select! {
                                feedback = &mut receiver => break feedback,
                                _ = socket.idle() => { connection = None; }
                            }
                        } else {
                            break (&mut receiver).await;
                        }
                    }
                } => feedback.ok(),
                _ = shutdown.cancelled() => {
                    // Close first: a sender racing shutdown either fails or leaves
                    // a value that must be persisted before this thread is joined.
                    receiver.close();
                    receiver.try_recv().ok()
                }
            };
            if let Some(feedback) = feedback {
                memory.confirm(&recording.id, &prepared, &feedback, now());
                if let Err(error) = memory.save() {
                    tracing::warn!(%error, "Could not save confirmed dictation memory");
                }
            }
        }
    }
}

pub(super) struct Recording {
    id: String,
    resampler: Option<PcmResampler>,
    segmenter: Segmenter,
    segment: Vec<i16>,
    results: Vec<super::result::DictationResult>,
    segment_errors: Vec<(usize, String)>,
    isolate_segment_failures: bool,
    index: usize,
    #[cfg(any(test, feature = "dev-tools"))]
    evaluation: Option<(u64, Vec<super::evaluation::SegmentTrace>)>,
    stable: Option<super::memory::StablePrefix>,
    progress: Option<(Progress, Option<String>)>,
}

impl Recording {
    pub fn new(mode: Segmentation) -> Self {
        let limit = crate::audio::max_frames_per_chunk(hound::WavSpec {
            channels: 1,
            sample_rate: 24_000,
            bits_per_sample: 16,
            sample_format: hound::SampleFormat::Int,
        })
        .expect("valid Realtime PCM format") as usize;
        Self {
            id: format!(
                "{}-{}",
                std::process::id(),
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_nanos()
            ),
            resampler: None,
            segmenter: Segmenter::new(24_000, limit, mode),
            segment: Vec::new(),
            results: Vec::new(),
            segment_errors: Vec::new(),
            isolate_segment_failures: false,
            index: 0,
            #[cfg(any(test, feature = "dev-tools"))]
            evaluation: None,
            stable: None,
            progress: None,
        }
    }

    #[cfg(any(test, feature = "dev-tools"))]
    pub(super) fn for_evaluation(id: String, at: u64) -> Self {
        let mut recording = Self::new(Segmentation::Fixed);
        recording.id = id;
        recording.evaluation = Some((at, Vec::new()));
        recording
    }

    #[cfg(any(test, feature = "dev-tools"))]
    pub(super) fn traces(&self) -> Vec<super::evaluation::SegmentTrace> {
        self.evaluation
            .as_ref()
            .map(|(_, traces)| traces.clone())
            .unwrap_or_default()
    }

    pub fn text(&self, language: Option<String>) -> String {
        crate::text::merge_texts(
            &self
                .results
                .iter()
                .map(|r| r.text.clone())
                .collect::<Vec<_>>(),
            language,
        )
    }
    fn has_not_uploaded(&self) -> bool {
        self.index == 0 && self.segment.is_empty()
    }

    pub async fn push(
        &mut self,
        connection: &mut Connection,
        memory: &mut Memory,
        frame: &WavChunk,
    ) -> Result<()> {
        let pcm = self.decode_frame(frame)?;
        self.push_pcm(connection, memory, &pcm, None).await
    }

    async fn push_with_reconnect(
        &mut self,
        connection: &mut Connection,
        memory: &mut Memory,
        frame: &WavChunk,
        settings: &DictationConfig,
        key: Option<&str>,
        reused_connection: &mut bool,
    ) -> Result<()> {
        let pcm = self.decode_frame(frame)?;
        self.push_pcm(
            connection,
            memory,
            &pcm,
            Some((settings, key, reused_connection)),
        )
        .await
    }

    fn decode_frame(&mut self, frame: &WavChunk) -> Result<Vec<i16>> {
        let (rate, samples) = crate::audio::decode_mono(frame)?;
        if self.resampler.is_none() {
            self.resampler = Some(PcmResampler::new(rate, 24_000)?);
        }
        let filter = self.resampler.as_mut().unwrap();
        ensure!(filter.rate() == rate, "audio rate changed during recording");
        filter.push(&samples, false)
    }

    pub async fn finish(&mut self, connection: &mut Connection, memory: &mut Memory) -> Result<()> {
        self.finish_inner(connection, memory, None).await
    }

    async fn finish_with_reconnect(
        &mut self,
        connection: &mut Connection,
        memory: &mut Memory,
        settings: &DictationConfig,
        key: Option<&str>,
        reused_connection: &mut bool,
    ) -> Result<()> {
        self.finish_inner(connection, memory, Some((settings, key, reused_connection)))
            .await
    }

    async fn finish_inner(
        &mut self,
        connection: &mut Connection,
        memory: &mut Memory,
        reconnect: Option<(&DictationConfig, Option<&str>, &mut bool)>,
    ) -> Result<()> {
        if let Some(mut filter) = self.resampler.take() {
            let tail = filter.push(&[], true)?;
            self.push_pcm(connection, memory, &tail, reconnect).await?;
        }
        if let Some(cut) = self.segmenter.finish() {
            self.finish_segment(connection, memory, cut.speech).await?;
            self.segment.clear();
            self.index += 1;
        }
        Ok(())
    }

    async fn push_pcm(
        &mut self,
        connection: &mut Connection,
        memory: &mut Memory,
        pcm: &[i16],
        mut reconnect: Option<(&DictationConfig, Option<&str>, &mut bool)>,
    ) -> Result<()> {
        let cuts = self.segmenter.push(pcm);
        let mut start = 0;
        for (end, reason, speech) in cuts
            .into_iter()
            .map(|cut| (cut.offset, Some(cut.reason), cut.speech))
            .chain(std::iter::once((pcm.len(), None, None)))
        {
            if start < end {
                if self.segment.is_empty() {
                    let not_uploaded = self.has_not_uploaded();
                    let stable = self.stable.get_or_insert_with(|| memory.stable_prefix());
                    let correlation = format!("{}-{}", self.id, self.index);
                    if let Err(error) = connection.begin(stable, &correlation).await {
                        if let Some((settings, key, reused)) = reconnect.as_mut()
                            && **reused
                            && not_uploaded
                        {
                            tracing::warn!(%error, "Reused Realtime connection failed during prefix setup; reconnecting");
                            **reused = false;
                            *connection = Connection::connect(settings, *key).await?;
                            connection.begin(stable, &correlation).await?;
                        } else {
                            return Err(error);
                        }
                    } else if let Some((_, _, reused)) = reconnect.as_mut() {
                        **reused = false;
                    }
                }
                connection.append(&pcm[start..end]).await?;
                self.segment.extend_from_slice(&pcm[start..end]);
            }
            if let Some(reason) = reason {
                tracing::debug!(
                    ?reason,
                    index = self.index,
                    samples = self.segment.len(),
                    "Closing Realtime recognition segment"
                );
                self.finish_segment(connection, memory, speech).await?;
                self.segment.clear();
                self.index += 1;
            }
            start = end;
        }
        Ok(())
    }

    async fn finish_segment(
        &mut self,
        connection: &mut Connection,
        memory: &mut Memory,
        speech: Option<bool>,
    ) -> Result<()> {
        // Silence is uploaded to preserve the stream timeline, but cannot invent a final transcript.
        let source_samples = self.segment.len();
        let wav = crate::audio::chunk::encode_i16_wav(&self.segment, 24_000)?.with_speech(speech);
        let speech = crate::audio::contains_speech_for_dictation(&wav).unwrap_or_else(|error| {
            tracing::warn!(%error, "Speech classification failed; preserving dictation audio");
            true
        });
        if !speech {
            return connection.clear().await;
        }
        // Preserve a short voiced tail rather than discarding it; padding is silence, not source audio.
        if self.segment.len() < 2400 {
            connection
                .append(&vec![0; 2400 - self.segment.len()])
                .await?;
        }
        #[cfg(any(test, feature = "dev-tools"))]
        let at = self
            .evaluation
            .as_ref()
            .map(|(at, _)| *at)
            .unwrap_or_else(now);
        #[cfg(not(any(test, feature = "dev-tools")))]
        let at = now();
        let input = memory
            .prompt_input(
                self.stable.as_ref().expect("uploaded audio has a prefix"),
                at,
            )
            .for_segment(source_samples);
        let correlation = format!("{}-{}", self.id, self.index);
        let outcome = if let Some((progress, language)) = &self.progress {
            let prefix = self.text(language.clone());
            connection
                .finish_streaming_checked(&input, &correlation, source_samples, &mut |text| {
                    progress.publish(crate::text::merge_texts(
                        &[prefix.clone(), text.into()],
                        language.clone(),
                    ));
                })
                .await?
        } else {
            connection
                .finish_streaming_checked(&input, &correlation, source_samples, &mut |_| {})
                .await?
        };
        let result = match outcome {
            SegmentOutcome::Valid(result) => result,
            SegmentOutcome::InvalidResponse(error) => {
                if !self.isolate_segment_failures {
                    return Err(error);
                }
                tracing::warn!(
                    index = self.index,
                    request_id = %correlation,
                    %error,
                    "Realtime segment response failed validation; cleaning up and continuing recording"
                );
                if let Some((progress, language)) = &self.progress {
                    progress.publish(self.text(language.clone()));
                }
                self.segment_errors.push((self.index, error.to_string()));
                connection.delete_segment().await?;
                return Ok(());
            }
        };
        // Log lengths without exposing dictation contents.
        tracing::debug!(
            request_id = %correlation,
            final_chars = result.text.chars().count(),
            "Dictation completed"
        );
        #[cfg(any(test, feature = "dev-tools"))]
        if let Some((_, traces)) = &mut self.evaluation {
            traces.push(super::evaluation::SegmentTrace {
                index: self.index,
                source_samples,
                input: input.snapshot(),
                prompt_input: Some(input),
                output: result.raw.clone(),
            });
        }
        self.results.push(result);
        if let Some((progress, language)) = &self.progress {
            progress.publish(self.text(language.clone()));
        }
        // Cleanup is fallible even after the model has completed and passed validation.
        // Keep the text for partial delivery, but learn only once cleanup succeeds.
        connection.delete_segment().await?;
        memory.learn(&self.id, self.index, self.results.last().unwrap(), at);
        Ok(())
    }
}

#[cfg(test)]
mod tests;
