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
    failure: Arc<Mutex<Option<TranscribeError>>>,
}

struct Job {
    frames: async_mpsc::Receiver<WavChunk>,
    result: mpsc::SyncSender<Result<Transcript, SessionError>>,
    cancelled: CancellationToken,
    failure: Arc<Mutex<Option<TranscribeError>>>,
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
            *failure.lock().unwrap() = Some(TranscribeError::Internal(
                "Realtime worker unavailable".into(),
            ));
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
        match self.sender.try_send(frame) {
            Ok(()) => {}
            Err(async_mpsc::error::TrySendError::Full(_)) => self.fail(TranscribeError::Backlog),
            Err(async_mpsc::error::TrySendError::Closed(_)) => {
                self.fail(TranscribeError::Internal("Realtime worker stopped".into()));
            }
        }
    }

    pub fn recording_error(&self) -> Option<String> {
        self.failure
            .lock()
            .unwrap()
            .as_ref()
            .map(ToString::to_string)
    }

    pub fn fail(&self, error: TranscribeError) {
        self.failure.lock().unwrap().get_or_insert(error);
        self.cancelled.cancel();
    }

    pub fn abort(self) {
        self.cancelled.cancel();
    }

    pub fn finish(self) -> Result<Transcript, SessionError> {
        drop(self.sender); // EOF follows all accepted frames, including the recorder tail.
        let outcome = self.result.recv().unwrap_or_else(|_| {
            Err(SessionError::RecognitionFailure(TranscribeError::Internal(
                "Realtime worker stopped".into(),
            )))
        });
        match (outcome, self.failure.lock().unwrap().take()) {
            (Ok(transcript), Some(error)) => Err(failed(error, 0, transcript.text)),
            (outcome, _) => outcome,
        }
    }
}

fn failed(error: TranscribeError, index: usize, partial_text: String) -> SessionError {
    if partial_text.trim().is_empty() {
        SessionError::RecognitionFailure(error)
    } else {
        SessionError::PartialFailure {
            errors: vec![(index, error)],
            partial_text,
        }
    }
}

/// Preserve typed transport failures without forwarding provider text to the UI.
fn realtime_error(error: anyhow::Error) -> TranscribeError {
    if let Some(failure) = error.downcast_ref::<TranscribeError>() {
        failure.clone()
    } else if error.is::<tokio::time::error::Elapsed>() {
        TranscribeError::Timeout
    } else if error.is::<tokio_tungstenite::tungstenite::Error>() {
        TranscribeError::Network(error.to_string())
    } else {
        TranscribeError::InvalidResponse(error.to_string())
    }
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// Service heartbeats while waiting for local work. A dead idle socket can
/// be discarded without interrupting the wait or replaying any audio.
async fn while_idle<T>(connection: &mut Option<Connection>, wait: impl Future<Output = T>) -> T {
    tokio::pin!(wait);
    if let Some(socket) = connection {
        tokio::select! {
            result = &mut wait => return result,
            _ = socket.idle() => *connection = None,
        }
    }
    wait.await
}

/// Wait for the first frame that may contain speech, or EOF on a silent stop.
async fn first_audible_frame(
    connection: &mut Option<Connection>,
    frames: &mut async_mpsc::Receiver<WavChunk>,
) -> Option<WavChunk> {
    // Keep one idle wait across all leading frames so local silence cannot
    // reset either the Ping interval or the deadline for its reply.
    while_idle(connection, async {
        while let Some(frame) = frames.recv().await {
            if !matches!(contains_audible_window(&frame), Ok(false)) {
                return Some(frame);
            }
        }
        None
    })
    .await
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
        let next = tokio::select! {
            biased;
            _ = shutdown.cancelled() => break,
            job = while_idle(&mut connection, jobs.recv()) => job,
        };
        let Some(mut job) = next else {
            break;
        };
        let mut working_memory = memory.clone();
        let mut recording = Recording::new(Segmentation::PauseAware);
        recording.live = Some((&settings, key.as_ref().map(SecretValue::expose)));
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
                loop {
                    let frame = if recording.resampler.is_none() {
                        first_audible_frame(&mut connection, &mut job.frames).await
                    } else if let Some(socket) = connection.as_mut()
                        && !recording.segment.is_empty()
                    {
                        tokio::select! {
                            frame = job.frames.recv() => frame,
                            event = socket.receive_while_recording() => {
                                event?;
                                continue;
                            }
                        }
                    } else {
                        while_idle(&mut connection, job.frames.recv()).await
                    };
                    let Some(frame) = frame else { break };
                    recording.push(&mut connection, &mut working_memory, &frame).await?;
                }
                recording.finish(&mut connection, &mut working_memory).await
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
                *job.failure.lock().unwrap() =
                    Some(TranscribeError::InvalidResponse(summary.clone()));
                Err(SessionError::PartialFailure {
                    errors: errors
                        .into_iter()
                        .map(|(index, error)| (index, TranscribeError::InvalidResponse(error)))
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
                if job.cancelled.is_cancelled() && failure.is_none() {
                    Err(SessionError::Cancelled)
                } else {
                    let error = match failure {
                        Some(failure) => failure,
                        None => {
                            realtime_error(other.expect_err("successful recording handled above"))
                        }
                    };
                    tracing::warn!(%error, "Realtime dictation failed");
                    *job.failure.lock().unwrap() = Some(error.clone());
                    Err(failed(
                        error,
                        recording.index,
                        recording.text(language.clone()),
                    ))
                }
            }
        };
        let _ = job.result.send(result);
        if let Some((prepared, mut receiver)) = pending {
            // Keep answering control traffic while the user edits, without accepting
            // another recording until this result has been confirmed or discarded.
            let feedback = tokio::select! {
                biased;
                feedback = while_idle(&mut connection, &mut receiver) => feedback.ok(),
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

pub(super) struct Recording<'a> {
    id: String,
    resampler: Option<PcmResampler>,
    segmenter: Segmenter,
    segment: Vec<i16>,
    results: Vec<super::result::DictationResult>,
    segment_errors: Vec<(usize, String)>,
    /// Only live dictation can retire a failed socket and continue with a fresh segment.
    live: Option<(&'a DictationConfig, Option<&'a str>)>,
    index: usize,
    #[cfg(any(test, feature = "dev-tools"))]
    evaluation: Option<(u64, Vec<super::evaluation::SegmentTrace>)>,
    stable: Option<super::memory::StablePrefix>,
    progress: Option<(Progress, Option<String>)>,
}

impl Recording<'_> {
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
            live: None,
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

    pub async fn push(
        &mut self,
        connection: &mut Option<Connection>,
        memory: &mut Memory,
        frame: &WavChunk,
    ) -> Result<()> {
        let pcm = self
            .decode_frame(frame)
            .map_err(|error| TranscribeError::Internal(error.to_string()))?;
        self.push_pcm(connection, memory, &pcm).await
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

    pub async fn finish(
        &mut self,
        connection: &mut Option<Connection>,
        memory: &mut Memory,
    ) -> Result<()> {
        if let Some(mut filter) = self.resampler.take() {
            let tail = filter.push(&[], true)?;
            self.push_pcm(connection, memory, &tail).await?;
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
        connection: &mut Option<Connection>,
        memory: &mut Memory,
        pcm: &[i16],
    ) -> Result<()> {
        let cuts = self.segmenter.push(pcm);
        let mut start = 0;
        for (end, reason, speech) in cuts
            .into_iter()
            .map(|cut| (cut.offset, Some(cut.reason), cut.speech))
            .chain(std::iter::once((pcm.len(), None, None)))
        {
            if start < end {
                let slice = &pcm[start..end];
                if self.segment.is_empty() || connection.is_none() {
                    // A cleanup failure can leave a silent tail in this very packet.
                    // Keep its timing locally until another sound requires a new socket.
                    if connection.is_some()
                        || self.index == 0
                        || crate::audio::audible_pcm(slice, 24_000)
                    {
                        self.begin_segment(connection, memory).await?;
                    }
                }
                if let Some(socket) = connection {
                    socket.append(slice).await?;
                }
                self.segment.extend_from_slice(slice);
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

    /// A missing or stale connection can be replaced before the first append.
    /// Once any audio has been sent we must never replay an ambiguous upload.
    async fn begin_segment(
        &mut self,
        connection: &mut Option<Connection>,
        memory: &Memory,
    ) -> Result<()> {
        let prefix = self.stable.get_or_insert_with(|| memory.stable_prefix());
        let id = format!("{}-{}", self.id, self.index);
        if let Some(socket) = connection {
            match socket.begin(prefix, &id).await {
                Ok(()) => return Ok(()),
                Err(error) if self.live.is_some() => {
                    tracing::warn!(%error, "Realtime prefix setup failed before upload; reconnecting");
                }
                Err(error) => return Err(error),
            }
        }
        let (settings, key) = self.live.expect("offline recognition starts connected");
        let socket = connection.insert(Connection::connect(settings, key).await?);
        socket.begin(prefix, &id).await?;
        if !self.segment.is_empty() {
            socket.append(&self.segment).await?;
        }
        Ok(())
    }

    /// Only cleanup after silence or a terminal response is recoverable. Retire
    /// the entire socket so no stale audio or context can reach the next request.
    async fn cleanup(&self, connection: &mut Option<Connection>, silent: bool) -> Result<()> {
        let Some(socket) = connection else {
            return Ok(());
        };
        let result = if silent {
            socket.clear().await
        } else {
            socket.delete_segment().await
        };
        if let Err(error) = result {
            if self.live.is_none() {
                return Err(error);
            }
            tracing::warn!(%error, "Retiring Realtime socket after segment cleanup failed");
            *connection = None;
        }
        Ok(())
    }

    async fn finish_segment(
        &mut self,
        socket: &mut Option<Connection>,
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
            return self.cleanup(socket, true).await;
        }
        if socket.is_none() {
            self.begin_segment(socket, memory).await?;
        }
        let connection = socket
            .as_mut()
            .expect("voiced segment has an active socket");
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
                if self.live.is_none() {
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
                self.cleanup(socket, false).await?;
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
        self.cleanup(socket, false).await?;
        memory.learn(&self.id, self.index, self.results.last().unwrap(), at);
        Ok(())
    }
}

#[cfg(test)]
mod tests;
