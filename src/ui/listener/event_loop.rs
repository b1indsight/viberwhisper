use std::collections::VecDeque;
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::Instant;

use tracing::{debug, error, info, warn};
use winit::application::ApplicationHandler;
use winit::event::WindowEvent;
use winit::event_loop::{ActiveEventLoop, EventLoopProxy};
use winit::window::WindowId;

use super::permission::PermissionGuidance;
use super::platform_session_event;
use crate::audio::{AudioRecorder, RecorderStartOutcome, RecorderStopOutcome};
use crate::core::config::ConfigStore;
use crate::core::orchestrator::SessionOrchestrator;
use crate::core::recognition::finish_transcription;
use crate::core::recording_session::{
    RecordingSessionMachine, RecordingState, SessionEffect, SessionEvent,
};
use crate::dictation::Progress;
use crate::history::HistoryStore;
use crate::input::typer::TextTyper;
use crate::platform::ValidatedFocus;
use crate::platform::{
    DestinationRevision, DisplayedDestination, NativePlatform, NativePreview, NativeTarget,
    PlatformAction, PlatformEvent, PreviewAction, PreviewEvent, PreviewRect,
};
use crate::postprocess::PostProcessor;
use crate::session::SessionId;
use crate::ui::preview::{
    CaptureStage, FinalizationGate, PendingPreview, PreviewCommand, PreviewUpdate,
    run_preview_session,
};

#[derive(Debug, Clone)]
pub(super) enum AppEvent {
    Platform(PlatformEvent),
    AudioChunkAvailable { session_id: SessionId },
    RecognitionProgress { session_id: SessionId },
    FinalizationFinished { session_id: SessionId },
    Preview(PreviewEvent),
    PreviewUpdate(PreviewUpdate),
}

struct FinalizationTask {
    session_id: SessionId,
    gate: Arc<FinalizationGate>,
    stop: Option<mpsc::Sender<()>>,
    commands: Option<mpsc::Sender<PreviewCommand>>,
    selectable_since: Instant,
    stop_captured: bool,
}

struct StreamingPreview {
    session_id: SessionId,
    progress: Progress,
    destination: Option<(DestinationRevision, String, Option<PreviewRect>)>,
    shown: bool,
}

impl StreamingPreview {
    /// Route snapshots to the existing bubble, suppressing only an initially empty one.
    /// The UI owner supplies native window operations; filtering and shown state stay here.
    fn render(
        &mut self,
        text: &str,
        display: impl FnOnce(
            bool,
            DisplayedDestination,
            &str,
            Option<PreviewRect>,
        ) -> anyhow::Result<()>,
    ) {
        let Some((revision, destination, anchor)) = &self.destination else {
            return;
        };
        if text.is_empty() && !self.shown {
            return;
        }
        match display(
            self.shown,
            DisplayedDestination {
                session_id: self.session_id,
                revision: *revision,
            },
            destination,
            *anchor,
        ) {
            Ok(()) => self.shown = true,
            Err(error) => {
                error!(%error, "Could not display streaming recognition");
                // Recognition can still complete into the ordinary final preview.
                self.progress.close();
            }
        }
    }
}

fn finalization_completion_event(
    finalization: &mut Option<FinalizationTask>,
    session_id: SessionId,
) -> SessionEvent {
    if finalization
        .as_ref()
        .is_some_and(|task| task.session_id == session_id)
    {
        *finalization = None;
    }
    SessionEvent::SessionStopped { session_id }
}

fn spawn_finalization_worker(
    session_id: SessionId,
    finish: impl FnOnce() + Send + 'static,
    notify: impl FnOnce(SessionId) + Send + 'static,
) -> thread::JoinHandle<()> {
    thread::spawn(move || {
        finish();
        notify(session_id);
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PendingRestart {
    Hold,
    Toggle,
}

fn take_pending_restart_event(
    state: &RecordingState,
    pending_restart: &mut Option<PendingRestart>,
    mic_gain_open: bool,
) -> Option<SessionEvent> {
    if matches!(state, RecordingState::Idle) && pending_restart.take().is_some() && !mic_gain_open {
        Some(SessionEvent::StartRequested)
    } else {
        None
    }
}

pub(super) struct ListenerApplication {
    #[cfg(feature = "diagnostic-logs")]
    archives: crate::training::Archives,
    machine: RecordingSessionMachine,
    recorder: AudioRecorder,
    orchestrator: Arc<SessionOrchestrator>,
    platform: NativePlatform,
    output: ListenerOutput,
    proxy: EventLoopProxy<AppEvent>,
    finalization: Option<FinalizationTask>,
    permission_guidance: PermissionGuidance,
    preview: NativePreview,
    start_error: Option<SessionId>,
    pending_preview: Option<PendingPreview>,
    streaming_preview: Option<StreamingPreview>,
    pending_restart: Option<PendingRestart>,
}

pub(super) enum ListenerOutput {
    Delivery {
        typer: Arc<dyn TextTyper<ValidatedFocus>>,
        post_processor: Arc<PostProcessor>,
        history: Option<HistoryStore>,
    },
    #[cfg(feature = "dev-tools")]
    Capture(Box<dyn crate::development::RecordingSink>),
}

impl ListenerOutput {
    pub(super) fn delivery(
        typer: Arc<dyn TextTyper<ValidatedFocus>>,
        post_processor: PostProcessor,
        history: Option<HistoryStore>,
    ) -> Self {
        Self::Delivery {
            typer,
            post_processor: Arc::new(post_processor),
            history,
        }
    }

    #[cfg(feature = "dev-tools")]
    fn archive_chunk(&mut self, session_id: SessionId, chunk: &crate::audio::WavChunk) {
        if let Self::Capture(sink) = self
            && let Err(error) = sink.push(session_id, chunk.clone())
        {
            error!(session_id = session_id.0, error = %error, "Failed to archive audio chunk");
        }
    }

    #[cfg(feature = "dev-tools")]
    fn cancel_session(&mut self, session_id: SessionId) {
        if let Self::Capture(sink) = self {
            sink.cancel(session_id);
        }
    }
}

impl ListenerApplication {
    pub(super) fn new(
        recorder: AudioRecorder,
        orchestrator: Arc<SessionOrchestrator>,
        mut platform: NativePlatform,
        output: ListenerOutput,
        proxy: EventLoopProxy<AppEvent>,
    ) -> Self {
        let preview_proxy = proxy.clone();
        platform.tray.set_mic_gain(recorder.gain, false);
        Self {
            #[cfg(feature = "diagnostic-logs")]
            archives: Default::default(),
            machine: RecordingSessionMachine::new(),
            recorder,
            orchestrator,
            platform,
            output,
            proxy,
            finalization: None,
            permission_guidance: PermissionGuidance::default(),
            preview: NativePreview::new(Box::new(move |event| {
                let _ = preview_proxy.send_event(AppEvent::Preview(event));
            })),
            pending_preview: None,
            start_error: None,
            streaming_preview: None,
            pending_restart: None,
        }
    }

    pub(super) fn refresh_input_devices(&mut self) {
        let devices = crate::audio::recorder::input_device_names()
            .inspect_err(|error| warn!(%error, "Could not enumerate input devices"));
        if let Err(error) = self
            .platform
            .tray
            .set_input_devices(devices, self.recorder.input_device())
        {
            error!(%error, "Could not update input device menu");
        }
    }

    fn select_input_device(&mut self, device: Option<String>) {
        let saved =
            ConfigStore::discover().and_then(|store| store.set_input_device(device.as_deref()));
        if saved.is_ok() {
            self.recorder.set_input_device(device);
            info!(device = ?self.recorder.input_device(), "Selected input for the next recording");
        }
        self.platform
            .tray
            .set_selected_input_device(self.recorder.input_device());
        if let Err(error) = saved {
            error!(%error, "Could not save input device; keeping the previous selection");
            if let Err(error) = crate::platform::show_input_device_error() {
                error!(%error, "Could not display input device error");
            }
        }
    }

    fn select_mic_gain(&mut self, gain: f32) {
        let saved = ConfigStore::discover().and_then(|store| store.set_mic_gain(gain));
        if saved.is_ok() {
            self.recorder.gain = gain;
            info!(gain, "Selected microphone gain for the next recording");
        }
        self.platform
            .tray
            .set_mic_gain(self.recorder.gain, saved.is_err());
        if let Err(error) = saved {
            error!(%error, "Could not save microphone gain; keeping the previous value");
        }
    }

    fn handle_app_event(&mut self, event_loop: &ActiveEventLoop, event: AppEvent) {
        match event {
            AppEvent::Platform(event) => {
                if let Some(action) = self.platform.handle_event(event) {
                    if let PlatformAction::SelectMicGain(gain) = action {
                        self.select_mic_gain(gain);
                        return;
                    }
                    if let PlatformAction::SelectInputDevice(device) = action {
                        self.select_input_device(device);
                        return;
                    }
                    if action == PlatformAction::RefreshInputDevices {
                        self.refresh_input_devices();
                        return;
                    }
                    if self.platform.tray.mic_gain_is_open()
                        && matches!(self.machine.state(), RecordingState::Idle)
                        && matches!(
                            action,
                            PlatformAction::HoldPressed | PlatformAction::ToggleRecording
                        )
                    {
                        // The settings control must never become a new dictation destination.
                        return;
                    }
                    if let PlatformAction::PointerReleased { point, occurred_at } = action {
                        if let RecordingState::Recording { session_id }
                        | RecordingState::Stopping { session_id } = self.machine.state()
                            && let Some(task) = &self.finalization
                            && *session_id == task.session_id
                            && occurred_at >= task.selectable_since
                            && self
                                .pending_preview
                                .as_ref()
                                .is_none_or(PendingPreview::accepts_selection)
                            && !task.gate.is_cancelled()
                            && let Some(commands) = &task.commands
                            && !self.preview.hit_test(point)
                        {
                            let _ = commands.send(PreviewCommand::SelectAt(point, occurred_at));
                        }
                        return;
                    }
                    if action == PlatformAction::HoldReleased
                        && self.pending_restart == Some(PendingRestart::Hold)
                    {
                        self.pending_restart = None;
                    }
                    if !self.platform.tray.mic_gain_is_open()
                        && self
                            .pending_preview
                            .as_ref()
                            .is_some_and(PendingPreview::is_error_only)
                        && matches!(
                            action,
                            PlatformAction::HoldPressed | PlatformAction::ToggleRecording
                        )
                    {
                        self.pending_restart = Some(match action {
                            PlatformAction::HoldPressed => PendingRestart::Hold,
                            PlatformAction::ToggleRecording => PendingRestart::Toggle,
                            _ => unreachable!(),
                        });
                        self.cancel_finalization();
                        return;
                    }
                    if (self.pending_preview.is_some()
                        || self.streaming_preview.is_some()
                            && matches!(self.machine.state(), RecordingState::Stopping { .. }))
                        && matches!(
                            action,
                            PlatformAction::HoldPressed | PlatformAction::ToggleRecording
                        )
                    {
                        if !self
                            .pending_preview
                            .as_ref()
                            .is_some_and(|pending| pending.is_busy())
                            && self
                                .finalization
                                .as_ref()
                                .is_some_and(|task| task.stop_captured)
                        {
                            self.preview.focus();
                        }
                        return;
                    }
                    if let Some(event) = platform_session_event(action, self.machine.state()) {
                        self.drive_session(event_loop, event);
                    }
                }
            }
            AppEvent::AudioChunkAvailable { session_id } => {
                self.drain_audio_chunks(event_loop, session_id);
            }
            AppEvent::FinalizationFinished { session_id } => {
                if self
                    .streaming_preview
                    .as_ref()
                    .is_some_and(|stream| stream.session_id == session_id)
                {
                    self.streaming_preview.take().unwrap().progress.close();
                    self.preview.close();
                }
                if self
                    .pending_preview
                    .as_ref()
                    .is_some_and(|p| p.session_id == session_id)
                {
                    self.preview.close();
                    self.pending_preview = None;
                }
                let event = finalization_completion_event(&mut self.finalization, session_id);
                self.drive_session(event_loop, event);
                if let Some(restart) = take_pending_restart_event(
                    self.machine.state(),
                    &mut self.pending_restart,
                    self.platform.tray.mic_gain_is_open(),
                ) {
                    self.drive_session(event_loop, restart);
                }
            }
            AppEvent::RecognitionProgress { session_id } => self.render_progress(session_id),
            AppEvent::Preview(event) => self.handle_preview_event(event_loop, event),
            AppEvent::PreviewUpdate(update) => self.handle_preview_update(update),
        }
    }

    fn handle_preview_update(&mut self, update: PreviewUpdate) {
        match update {
            PreviewUpdate::HistorySaved(text) => self.platform.tray.push_history(text),
            PreviewUpdate::PermissionRequired => self.show_permission_guidance_if_needed(),
            PreviewUpdate::Destination {
                revision,
                session_id,
                destination,
                anchor,
                warning,
                stopped,
            } => {
                let Some(task) = self
                    .finalization
                    .as_mut()
                    .filter(|task| task.session_id == session_id && !task.gate.is_cancelled())
                else {
                    return;
                };
                let stopped_now = stopped && !task.stop_captured;
                task.stop_captured |= stopped;
                let shown = self
                    .streaming_preview
                    .as_ref()
                    .is_some_and(|stream| stream.session_id == session_id && stream.shown)
                    || self
                        .pending_preview
                        .as_ref()
                        .is_some_and(|pending| pending.session_id == session_id);
                if shown
                    && let Err(error) = self.preview.relocate(
                        DisplayedDestination {
                            session_id,
                            revision,
                        },
                        &destination,
                        anchor,
                        warning.as_deref(),
                    )
                {
                    error!(%error, "Could not relocate confirmation preview");
                }
                if let Some(stream) = &mut self.streaming_preview
                    && stream.session_id == session_id
                {
                    stream.destination = Some((revision, destination, anchor));
                }
                if stopped_now && shown {
                    self.preview.focus();
                }
                self.render_progress(session_id);
            }
            PreviewUpdate::Ready {
                revision,
                session_id,
                text,
                destination,
                anchor,
                warning,
                commands,
            } => {
                if !self
                    .finalization
                    .as_ref()
                    .is_some_and(|task| task.session_id == session_id && !task.gate.is_cancelled())
                {
                    return;
                }
                let shown = self.streaming_preview.take().is_some_and(|stream| {
                    stream.progress.close();
                    stream.session_id == session_id && stream.shown
                });
                let can_confirm = !text.trim().is_empty();
                let displayed = DisplayedDestination {
                    session_id,
                    revision,
                };
                let display = if shown {
                    self.preview
                        .update_text(&text, can_confirm, warning.as_deref())
                } else if can_confirm {
                    self.preview
                        .show(displayed, &text, &destination, anchor, warning.as_deref())
                } else {
                    self.preview
                        .show_streaming(displayed, &text, &destination, anchor, true)
                };
                if let Err(error) = display {
                    error!(%error, "Could not open confirmation preview");
                    let _ = commands.send(PreviewCommand::Cancel);
                    return;
                }
                let pending = if can_confirm {
                    PendingPreview::new(session_id, commands)
                } else {
                    if let Some(warning) = warning.as_deref() {
                        self.preview.show_error(warning, false);
                    }
                    PendingPreview::new_error_only(session_id, commands)
                };
                self.pending_preview = Some(pending);
            }
            PreviewUpdate::DeliveryFailed {
                session_id,
                error,
                retry_allowed,
            } => {
                if let Some(pending) = &mut self.pending_preview
                    && pending.failed(session_id, retry_allowed)
                {
                    self.preview.show_error(&error, retry_allowed);
                    if let Some(task) = &mut self.finalization {
                        task.selectable_since = Instant::now();
                    }
                }
            }
        }
    }

    fn render_progress(&mut self, session_id: SessionId) {
        let Some(task) = self
            .finalization
            .as_ref()
            .filter(|task| task.session_id == session_id && !task.gate.is_cancelled())
        else {
            return;
        };
        let activate = task.stop_captured;
        let Some(stream) = self
            .streaming_preview
            .as_mut()
            .filter(|stream| stream.session_id == session_id)
        else {
            return;
        };
        let text = stream.progress.latest();
        stream.render(&text, |shown, displayed, destination, anchor| {
            if shown {
                self.preview.update_text(&text, false, None)
            } else {
                self.preview
                    .show_streaming(displayed, &text, destination, anchor, activate)
            }
        });
    }

    fn handle_preview_event(&mut self, event_loop: &ActiveEventLoop, event: PreviewEvent) {
        if self.start_error == Some(event.session_id)
            && matches!(event.action, PreviewAction::Cancel)
        {
            self.preview.close();
            self.start_error = None;
            return;
        }
        if matches!(event.action, PreviewAction::Cancel)
            && self
                .streaming_preview
                .as_ref()
                .is_some_and(|stream| stream.session_id == event.session_id)
        {
            info!(
                session_id = event.session_id.0,
                "Recognition cancelled from streaming preview"
            );
            self.cancel_finalization();
            self.drive_session(
                event_loop,
                SessionEvent::CancelRequested {
                    session_id: event.session_id,
                },
            );
            return;
        }
        let (Some(pending), Some(task)) = (&mut self.pending_preview, &self.finalization) else {
            return;
        };
        // Queued callbacks cannot undo or race an already confirmed transaction.
        match event.action {
            PreviewAction::Confirm { text, released_at }
                if task.session_id == event.session_id && pending.begin(event.session_id) =>
            {
                self.preview.hide();
                if pending
                    .commands
                    .send(PreviewCommand::Confirm {
                        released_at,
                        text,
                        revision: event.revision,
                    })
                    .is_err()
                {
                    pending.failed(event.session_id, false);
                    self.preview
                        .show_error("处理线程已退出，可复制文字后取消。", false);
                }
            }
            PreviewAction::Cancel if pending.begin_cancel(event.session_id) => {
                info!(session_id = event.session_id.0, "Final preview dismissed");
                self.pending_restart = None;
                self.cancel_finalization();
            }
            _ => {}
        }
    }

    fn show_permission_guidance_if_needed(&mut self) {
        if matches!(self.output, ListenerOutput::Delivery { .. })
            && self
                .permission_guidance
                .request(crate::platform::text_delivery_permission_available())
            && let Err(error) = crate::platform::show_text_delivery_permission_guidance()
        {
            error!(%error, "Failed to show Accessibility permission guidance");
        }
    }

    fn drain_audio_chunks(&mut self, event_loop: &ActiveEventLoop, session_id: SessionId) {
        if !matches!(
            self.machine.state(),
            RecordingState::Recording { session_id: active } if *active == session_id
        ) {
            return;
        }

        loop {
            if self.recorder.input_interrupted() {
                // Stop collects pending audio and checks the final fault after teardown.
                self.drive_session(event_loop, SessionEvent::StopRequested);
                return;
            }
            if let Some(error) = self.orchestrator.recording_error(session_id) {
                error!(session_id = session_id.0, %error, "Stopping failed recording");
                self.drive_session(event_loop, SessionEvent::StopRequested);
                return;
            }
            let Some(chunk) = self.recorder.take_ready_chunk() else {
                break;
            };
            self.drive_session(
                event_loop,
                SessionEvent::ChunkReady {
                    session_id: chunk.session_id,
                    chunk: chunk.chunk,
                },
            );
        }
    }

    fn drive_session(&mut self, event_loop: &ActiveEventLoop, initial_event: SessionEvent) {
        if matches!(initial_event, SessionEvent::ShutdownRequested) {
            self.pending_restart = None;
            self.cancel_finalization();
            #[cfg(feature = "diagnostic-logs")]
            self.archives.cancel();
        }

        let mut events = VecDeque::from([initial_event]);
        while let Some(event) = events.pop_front() {
            for effect in self.machine.handle(event) {
                match effect {
                    SessionEffect::StartSession { session_id } => {
                        events.push_back(self.start_session(session_id));
                    }
                    SessionEffect::StopSession { session_id } => {
                        if let Some(event) = self.stop_session(session_id) {
                            events.push_back(event);
                        }
                    }
                    SessionEffect::SubmitChunk { session_id, chunk } => {
                        #[cfg(feature = "dev-tools")]
                        self.output.archive_chunk(session_id, &chunk);
                        self.orchestrator.on_chunk_ready(session_id, chunk);
                    }
                    SessionEffect::CancelRecorder { session_id } => {
                        #[cfg(feature = "dev-tools")]
                        self.output.cancel_session(session_id);
                        let outcome = self.recorder.cancel_recording(session_id);
                        debug!(
                            session_id = session_id.0,
                            ?outcome,
                            "Recorder cancellation handled"
                        );
                    }
                    SessionEffect::AbortOrchestrator { session_id } => {
                        if let Err(error) = self.orchestrator.abort_session(session_id) {
                            debug!(session_id = session_id.0, error = %error, "No matching orchestrator session to abort");
                        }
                    }
                    SessionEffect::SetTrayRecording(recording) => {
                        self.platform.tray.set_recording(recording);
                    }
                    SessionEffect::ReadyToExit => event_loop.exit(),
                }
            }
        }
    }

    /// Start resources in order, cleaning up the matching sessions when a step fails.
    fn start_session(&mut self, session_id: SessionId) -> SessionEvent {
        let selectable_since = Instant::now();
        if self.start_error.take().is_some() {
            self.preview.close();
        }
        let session_id = match self.recorder.start_recording(session_id) {
            RecorderStartOutcome::Started { session_id } => session_id,
            RecorderStartOutcome::AlreadyRecording {
                requested_session_id,
                active_session_id,
            } => {
                #[cfg(feature = "dev-tools")]
                self.output.cancel_session(active_session_id);
                self.cancel_recorder(active_session_id);
                self.abort_orchestrator(active_session_id);
                let error = format!("recorder session {} is already active", active_session_id.0);
                error!(
                    requested_session_id = requested_session_id.0,
                    active_session_id = active_session_id.0,
                    "Failed to start recording session"
                );
                return SessionEvent::SessionStartFailed {
                    session_id: requested_session_id,
                    error,
                };
            }
            RecorderStartOutcome::Failed { session_id, error } => {
                error!(
                    session_id = session_id.0,
                    error, "Failed to start recording session"
                );
                // No delivery worker exists yet. Esc or the next hotkey dismisses this bubble.
                if matches!(self.output, ListenerOutput::Delivery { .. }) {
                    match self
                        .preview
                        .show_streaming(session_id.into(), "", "", None, true)
                    {
                        Ok(()) => {
                            self.start_error = Some(session_id);
                            self.preview.show_error("无法启动录音，请检查麦克风和录音权限。\n按 Esc 关闭或重新开始录音。", false);
                        }
                        Err(error) => error!(%error, "Could not display microphone startup error"),
                    }
                }
                return SessionEvent::SessionStartFailed { session_id, error };
            }
        };

        // HTTP publishes no provisional text, but shares cancellation after stop/detachment.
        let progress = if matches!(self.output, ListenerOutput::Delivery { .. }) {
            let proxy = self.proxy.clone();
            Some(Progress::new(move || {
                let _ = proxy.send_event(AppEvent::RecognitionProgress { session_id });
            }))
        } else {
            None
        };
        #[cfg(feature = "diagnostic-logs")]
        let progress = progress.map(|mut progress| {
            progress.sample = self.archives.begin();
            progress
        });
        // Fail closed until the preview worker captures a destination. Headless
        // evaluation deliberately keeps its separate, time-based policy.
        let scene_progress = progress.clone().filter(|_| self.orchestrator.is_realtime());
        if let Some(progress) = &scene_progress {
            progress.set_destination(None);
        }
        let started = self
            .orchestrator
            .start_session_with_progress(session_id, progress.clone());
        if let Err(error) = started {
            // The new recorder and the existing orchestrator may belong to different sessions.
            self.cancel_recorder(session_id);
            #[cfg(feature = "dev-tools")]
            self.output.cancel_session(error.active);
            self.abort_orchestrator(error.active);
            error!(
                session_id = session_id.0,
                error = %error,
                "Failed to start recording session"
            );
            return SessionEvent::SessionStartFailed {
                session_id,
                error: error.to_string(),
            };
        }

        #[cfg(feature = "dev-tools")]
        if let ListenerOutput::Capture(sink) = &mut self.output {
            if let Err(error) = sink.start(session_id) {
                self.cancel_recorder(session_id);
                self.abort_orchestrator(session_id);
                error!(session_id = session_id.0, %error, "Failed to start raw recording");
                return SessionEvent::SessionStartFailed {
                    session_id,
                    error: error.to_string(),
                };
            }
            return SessionEvent::SessionStarted { session_id };
        }
        let gate = FinalizationGate::new().with_scene(scene_progress);
        #[cfg(feature = "diagnostic-logs")]
        let gate = gate.with_sample(progress.as_ref().and_then(|p| p.sample.clone()));
        if let Some(progress) = progress {
            self.streaming_preview = Some(StreamingPreview {
                session_id,
                progress,
                destination: None,
                shown: false,
            });
        }
        let (stop, receiver) = mpsc::channel();
        let (commands, events) = mpsc::channel();
        let gate = Arc::new(gate);
        self.finalization = Some(FinalizationTask {
            session_id,
            gate: gate.clone(),
            stop: Some(stop.clone()),
            commands: Some(commands.clone()),
            selectable_since,
            stop_captured: false,
        });
        self.spawn_delivery_worker(session_id, gate, (stop, receiver), (commands, events));
        SessionEvent::SessionStarted { session_id }
    }

    fn cancel_recorder(&mut self, session_id: SessionId) {
        let cancel_outcome = self.recorder.cancel_recording(session_id);
        debug!(
            session_id = session_id.0,
            ?cancel_outcome,
            "Recorder startup rollback handled"
        );
    }

    fn abort_orchestrator(&self, session_id: SessionId) {
        if let Err(error) = self.orchestrator.abort_session(session_id) {
            debug!(
                session_id = session_id.0,
                error = %error,
                "Orchestrator startup rollback had no matching session"
            );
        }
    }

    /// Stop the recorder immediately and leave the state machine in `Stopping`
    /// while convergence, cleanup, and delivery run away from the native event loop.
    fn stop_session(&mut self, session_id: SessionId) -> Option<SessionEvent> {
        match self.recorder.stop_recording(session_id) {
            RecorderStopOutcome::Stopped {
                session_id,
                chunks,
                warning,
            } => {
                if let Some(warning) = warning {
                    warn!(session_id = session_id.0, %warning, "Recorder stopped with a warning");
                    // Raw capture retains its log-only recorder warnings.
                    if matches!(self.output, ListenerOutput::Delivery { .. }) {
                        self.orchestrator.mark_input_incomplete(session_id, warning);
                    }
                }
                for chunk in chunks {
                    #[cfg(feature = "dev-tools")]
                    self.output.archive_chunk(session_id, &chunk);
                    self.orchestrator.on_chunk_ready(session_id, chunk);
                }
                self.spawn_finalization(session_id);
                None
            }
            RecorderStopOutcome::StillRecording { session_id, error } => {
                error!(session_id = session_id.0, error, "Failed to stop recorder");
                Some(SessionEvent::SessionStopFailed { session_id, error })
            }
            RecorderStopOutcome::NotRecording {
                requested_session_id,
            } => {
                self.spawn_finalization(requested_session_id);
                None
            }
        }
    }

    fn spawn_finalization(&mut self, session_id: SessionId) {
        if let Some(task) = &mut self.finalization
            && task.session_id == session_id
            && let Some(stop) = task.stop.take()
        {
            if let Some(commands) = &task.commands {
                let _ = commands.send(PreviewCommand::Stop);
            }
            let _ = stop.send(());
            return;
        }
        match &mut self.output {
            ListenerOutput::Delivery { .. } => {
                unreachable!("delivery worker starts with recording")
            }
            #[cfg(feature = "dev-tools")]
            ListenerOutput::Capture(sink) => {
                self.finalization = Some(FinalizationTask {
                    session_id,
                    gate: Arc::new(FinalizationGate::new()),
                    stop: None,
                    commands: None,
                    selectable_since: Instant::now(),
                    stop_captured: false,
                });
                let finalize = sink.take_finalizer(session_id);
                let orchestrator = Arc::clone(&self.orchestrator);
                let proxy = self.proxy.clone();
                spawn_finalization_worker(
                    session_id,
                    move || finalize(orchestrator.finish_session(session_id)),
                    move |session_id| {
                        let _ = proxy.send_event(AppEvent::FinalizationFinished { session_id });
                    },
                );
            }
        }
    }

    /// Keep native targets on one owner while recognition waits independently.
    /// Cancellation wakes both workers; completion follows native restoration and recognition cleanup.
    fn spawn_delivery_worker(
        &mut self,
        session_id: SessionId,
        gate: Arc<FinalizationGate>,
        (wake, stop): (mpsc::Sender<()>, mpsc::Receiver<()>),
        (commands, events): (mpsc::Sender<PreviewCommand>, mpsc::Receiver<PreviewCommand>),
    ) {
        let (typer, post_processor, history) = match &self.output {
            ListenerOutput::Delivery {
                typer,
                post_processor,
                history,
            } => (typer, post_processor, history),
            #[cfg(feature = "dev-tools")]
            ListenerOutput::Capture(_) => return,
        };
        let orchestrator = Arc::clone(&self.orchestrator);
        let post_processor = Arc::clone(post_processor);
        let typer = Arc::clone(typer);
        let history = history.clone();
        let proxy = self.proxy.clone();
        let preview_proxy = self.proxy.clone();
        spawn_finalization_worker(
            session_id,
            move || {
                let recognition_gate = Arc::clone(&gate);
                let recognition_commands = commands.clone();
                let recognition = thread::spawn(move || {
                    if stop.recv().is_ok() && !recognition_gate.is_cancelled() {
                        let transcription = finish_transcription(
                            orchestrator.finish_for_delivery(session_id),
                            &post_processor,
                        );
                        let _ =
                            recognition_commands.send(PreviewCommand::Transcribed(transcription));
                    }
                });
                let notify = |update| {
                    preview_proxy
                        .send_event(AppEvent::PreviewUpdate(update))
                        .is_ok()
                };
                run_preview_session(
                    session_id,
                    typer.as_ref(),
                    history.as_ref(),
                    &gate,
                    (commands, events),
                    |stage| match stage {
                        CaptureStage::Start => NativeTarget::capture(),
                        CaptureStage::Stop => NativeTarget::capture_at_stop(),
                        CaptureStage::Click(point, occurred_at) => {
                            NativeTarget::capture_after_click(point, occurred_at)
                        }
                    },
                    &notify,
                );
                gate.cancel();
                let _ = wake.send(());
                if recognition.join().is_err() {
                    error!(
                        session_id = session_id.0,
                        "Recognition finalization worker panicked"
                    );
                }
            },
            move |session_id| {
                let _ = proxy.send_event(AppEvent::FinalizationFinished { session_id });
            },
        );
    }

    fn cancel_finalization(&mut self) {
        self.preview.close();
        self.pending_preview = None;
        if let Some(stream) = self.streaming_preview.take() {
            stream.progress.cancel();
        }
        if let Some(task) = &mut self.finalization {
            task.gate.cancel();
            task.stop.take();
            if let Some(commands) = &task.commands {
                let _ = commands.send(PreviewCommand::Cancel);
            }
        }
    }
}

impl ApplicationHandler<AppEvent> for ListenerApplication {
    fn resumed(&mut self, _event_loop: &ActiveEventLoop) {
        self.show_permission_guidance_if_needed();
    }

    fn window_event(
        &mut self,
        _event_loop: &ActiveEventLoop,
        _window_id: WindowId,
        _event: WindowEvent,
    ) {
    }

    fn user_event(&mut self, event_loop: &ActiveEventLoop, event: AppEvent) {
        self.handle_app_event(event_loop, event);
    }

    fn exiting(&mut self, _event_loop: &ActiveEventLoop) {
        self.pending_restart = None;
        self.cancel_finalization();
        #[cfg(feature = "diagnostic-logs")]
        self.archives.shutdown();
        self.orchestrator.shutdown();
        match &self.output {
            ListenerOutput::Delivery { post_processor, .. } => post_processor.shutdown(),
            #[cfg(feature = "dev-tools")]
            ListenerOutput::Capture(_) => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Barrier, mpsc};
    use std::thread;
    use std::time::{Duration, Instant};

    use crate::core::recording_session::{RecordingSessionMachine, RecordingState, SessionEvent};
    use crate::input::typer::TextTyper;
    use crate::platform::ValidatedFocus;
    use crate::session::SessionId;
    use crate::transcriber::TranscribeError;

    use super::{
        DestinationRevision, FinalizationGate, FinalizationTask, PendingRestart, StreamingPreview,
        finalization_completion_event, spawn_finalization_worker, take_pending_restart_event,
    };

    #[test]
    fn error_only_restart_waits_for_idle_and_skips_when_gain_popup_is_open() {
        let mut pending = Some(PendingRestart::Toggle);
        assert_eq!(
            take_pending_restart_event(
                &RecordingState::Stopping {
                    session_id: SessionId(1)
                },
                &mut pending,
                false
            ),
            None
        );
        assert_eq!(pending, Some(PendingRestart::Toggle));
        assert_eq!(
            take_pending_restart_event(&RecordingState::Idle, &mut pending, true),
            None
        );
        assert_eq!(pending, None);

        let mut pending = Some(PendingRestart::Hold);
        assert_eq!(
            take_pending_restart_event(&RecordingState::Idle, &mut pending, false),
            Some(SessionEvent::StartRequested)
        );
        assert_eq!(pending, None);
        assert_eq!(
            take_pending_restart_event(&RecordingState::Idle, &mut pending, false),
            None
        );
    }

    #[test]
    fn listener_progress_retracts_and_resumes_without_opening_an_initially_empty_bubble() {
        let mut stream = StreamingPreview {
            session_id: SessionId(1),
            progress: crate::dictation::Progress::new(|| {}),
            destination: Some((DestinationRevision::default(), "saved editor".into(), None)),
            shown: false,
        };
        let mut visible = None;
        let mut operations = Vec::new();
        // A validated empty aggregate retracts a previously streamed draft while
        // recording continues. Exercise the listener's routing, not NativePreview directly.
        for (snapshot, expected) in [
            ("", None),
            ("暂定正文", Some("暂定正文")),
            ("", Some("")),
            ("后续识别正文", Some("后续识别正文")),
        ] {
            stream.render(snapshot, |shown, _, destination, anchor| {
                assert_eq!(
                    shown,
                    visible.is_some(),
                    "updates must reuse the visible bubble"
                );
                assert_eq!(destination, "saved editor");
                assert!(anchor.is_none());
                operations.push(shown);
                visible = Some(snapshot.to_owned());
                Ok(())
            });
            assert_eq!(visible.as_deref(), expected);
        }
        assert_eq!(operations, [false, true, true]); // Show once, then two updates.
    }

    #[test]
    fn http_finalization_keeps_feedback_and_guards_failed_or_untrusted_results() {
        use crate::core::{config::ConfigDocument, listener::ListenerConfig};
        use crate::postprocess::{PostProcessor, test_support::stub};
        use serde_json::json;

        // Exercise the actual desktop finalization adapter: returning a clean
        // string but losing its confirmation handle would silently disable learning.
        let wrong = "使用维伯耳语。";
        let response = |context: &str| {
            json!({
                "text":wrong, "context":context,
                "memory_candidates":["维伯耳语"]
            })
            .to_string()
        };
        let (endpoint, requests) = stub(vec![
            response("项目"),
            response("项目"),
            response("项目"),
            response("其他"),
            json!({"text":wrong,"context":"项目","memory_candidates":[]}).to_string(),
            "invalid JSON".into(),
            response("项目"),
        ]);
        let mut document = ConfigDocument::default();
        document.apply_bundled_prompts();
        document.dictation.url = "unused invalid Realtime URL".into();
        document.post_process.enabled = true;
        document.post_process.preheat_enabled = false;
        document.inference.api.post_process.api_url = Some(endpoint.to_string());
        document.inference.api.post_process.model = Some("fixture".into());
        let config = ListenerConfig::from_config(&document).unwrap();
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("dictation-memory.json");
        let processor = PostProcessor::new_desktop(
            config.post_process,
            config.memory,
            Some(path.clone()),
            config.language,
        )
        .unwrap();
        let finish =
            || super::finish_transcription(Ok(wrong.to_owned().into()), &processor).unwrap();
        drop(finish()); // Cancel the first preview before confirming any edit.
        let first = finish();
        assert!(!path.exists());
        first
            .confirmation
            .unwrap()
            .confirm("使用ViberWhisper。".into())
            .unwrap();
        let corrected = finish();
        assert_eq!(corrected.text, "使用ViberWhisper。");
        drop(corrected);
        for _ in 0..2 {
            let unchanged = finish();
            assert_eq!(
                unchanged.text, wrong,
                "different context or missing candidate must not trigger replacement"
            );
            drop(unchanged);
        }
        let fallback = finish();
        assert_eq!(fallback.text, wrong);
        assert!(fallback.confirmation.is_none());
        assert_eq!(processor.process_text(wrong).unwrap(), wrong); // CLI/setup stay isolated.
        processor.shutdown();

        let inputs: Vec<serde_json::Value> = (0..7)
            .map(|_| {
                let request = requests.recv_timeout(Duration::from_secs(5)).unwrap();
                serde_json::from_str(request.body["messages"][1]["content"].as_str().unwrap())
                    .unwrap()
            })
            .collect();
        assert_eq!(inputs[0]["contexts"], json!([]));
        assert_eq!(
            inputs[1]["contexts"],
            json!([]),
            "cancelled output must not supply context"
        );
        assert_eq!(
            inputs[6]["contexts"],
            json!([]),
            "plain-text entry must not upload personal memory"
        );
        let stored: serde_json::Value =
            serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        assert_eq!(stored["observations"].as_array().unwrap().len(), 1);
        assert_eq!(stored["observations"][0]["text"], "使用ViberWhisper。");
        assert_eq!(stored["corrections"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn empty_failures_keep_visible_warnings_but_empty_success_stays_quiet() {
        use crate::core::orchestrator::SessionError;
        use crate::postprocess::{PostProcessConfig, PostProcessor};

        // A failed request with no usable prefix used to disappear alongside its
        // empty text. Keep its warning without turning silence into a failure.
        let processor = PostProcessor::new(PostProcessConfig::Disabled);
        for partial in ["", " \n", "有效部分"] {
            for failure in [
                SessionError::PartialFailure {
                    errors: vec![(0, TranscribeError::Network("private-provider-error".into()))],
                    partial_text: partial.into(),
                },
                SessionError::ConvergenceTimeout {
                    pending_count: 1,
                    partial_text: partial.into(),
                },
                SessionError::InputFailure {
                    error: crate::audio::recorder::InputFault::Processing(
                        "private-provider-error".into(),
                    ),
                    partial_text: partial.into(),
                },
            ] {
                let prepared = super::finish_transcription(Err(failure), &processor)
                    .expect("recognition failures must remain visible");
                let empty = partial.trim().is_empty();
                assert_eq!(prepared.text, if empty { "" } else { partial });
                assert!(prepared.confirmation.is_none());
                let warning = prepared.warning.expect("failure warning");
                assert_eq!(warning.contains("Esc"), empty);
                assert!(!warning.contains("private-provider-error"));
            }
        }
        for result in [
            Ok(String::new().into()),
            Ok(" \n".to_owned().into()),
            Err(SessionError::NoChunks),
            Err(SessionError::Cancelled),
        ] {
            assert!(super::finish_transcription(result, &processor).is_none());
        }

        // A rejected key and a broken network need different next steps.
        // No provider-supplied body may appear in the native error bubble.
        for (error, hint) in [
            (
                TranscribeError::Api {
                    status: 401,
                    body: "secret".into(),
                },
                "API 密钥",
            ),
            (TranscribeError::Network("secret".into()), "网络"),
            (
                TranscribeError::InvalidResponse("secret".into()),
                "无法解析",
            ),
        ] {
            let prepared = super::finish_transcription(
                Err(SessionError::RecognitionFailure(error)),
                &processor,
            )
            .unwrap();
            let warning = prepared.warning.unwrap();
            assert!(warning.contains(hint));
            assert!(!warning.contains("secret"));
        }
    }

    struct CountingTyper(AtomicUsize);

    impl TextTyper<ValidatedFocus> for CountingTyper {
        fn type_text(&self, _text: &str) -> anyhow::Result<()> {
            self.0.fetch_add(1, Ordering::Relaxed);
            Ok(())
        }
    }

    struct BlockingTyper {
        entered: Arc<Barrier>,
        release: Arc<Barrier>,
    }

    impl TextTyper<ValidatedFocus> for BlockingTyper {
        fn type_text(&self, _text: &str) -> anyhow::Result<()> {
            self.entered.wait();
            self.release.wait();
            Ok(())
        }
    }

    #[test]
    fn shutdown_does_not_wait_for_in_flight_text_delivery() {
        // Platform injection may already be in progress when the user exits. Cancellation
        // must return promptly while preventing any later delivery attempt.
        let gate = Arc::new(FinalizationGate::new());
        let entered = Arc::new(Barrier::new(2));
        let release = Arc::new(Barrier::new(2));
        let typer = Arc::new(BlockingTyper {
            entered: Arc::clone(&entered),
            release: Arc::clone(&release),
        });

        let delivery_gate = Arc::clone(&gate);
        let delivery = thread::spawn(move || {
            delivery_gate
                .type_text_if_active(typer.as_ref(), "ready result", &|| Ok(Default::default()))
                .unwrap()
        });
        entered.wait();

        let cancel_gate = Arc::clone(&gate);
        let (cancelled_tx, cancelled_rx) = mpsc::channel();
        let cancellation = thread::spawn(move || {
            cancel_gate.cancel();
            cancelled_tx.send(()).unwrap();
        });
        let cancellation_completed = cancelled_rx.recv_timeout(Duration::from_secs(1)).is_ok();

        release.wait();
        assert!(delivery.join().unwrap());
        cancellation.join().unwrap();
        assert!(cancellation_completed);

        let late_typer = CountingTyper(AtomicUsize::new(0));
        assert!(
            !gate
                .type_text_if_active(&late_typer, "late result", &|| Ok(Default::default()))
                .unwrap()
        );
        assert_eq!(late_typer.0.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn finalization_worker_returns_before_completion_and_delivers_session_id() {
        let session_id = SessionId(11);
        let (started_tx, started_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let (finished_tx, finished_rx) = mpsc::channel();

        let worker = spawn_finalization_worker(
            session_id,
            move || {
                started_tx.send(()).unwrap();
                release_rx.recv().unwrap();
            },
            move |finished_session_id| finished_tx.send(finished_session_id).unwrap(),
        );

        started_rx.recv().unwrap();
        assert_eq!(finished_rx.try_recv(), Err(mpsc::TryRecvError::Empty));
        release_tx.send(()).unwrap();
        assert_eq!(
            finished_rx.recv_timeout(Duration::from_secs(1)).unwrap(),
            session_id
        );
        worker.join().unwrap();
    }

    #[test]
    fn cancelled_preview_handoffs_restore_before_finalization_completes() {
        use crate::dictation::Confirmation;
        use crate::history::HistoryStore;
        use crate::platform::DeliveryTarget;
        use crate::ui::preview::{
            PreviewCommand, PreviewTranscription, PreviewUpdate, wait_for_confirmation,
        };

        struct RestoreTarget(Arc<AtomicUsize>);
        impl DeliveryTarget for RestoreTarget {
            fn name(&self) -> String {
                "saved editor".into()
            }
            fn restore(&self) -> anyhow::Result<()> {
                self.0.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }
            fn validate(&self) -> anyhow::Result<()> {
                panic!("an abandoned preview must not validate for injection")
            }
        }

        #[derive(Clone, Copy, Debug)]
        enum Handoff {
            BeforeCapture,
            DuringCapture,
            RejectedReady,
            DisconnectedReady,
            CancelledCommand,
        }
        // Esc can win before Ready, while it is queued, or before its command is
        // consumed. Dropping Ready also disconnects the worker without a command.
        for handoff in [
            Handoff::BeforeCapture,
            Handoff::DuringCapture,
            Handoff::RejectedReady,
            Handoff::DisconnectedReady,
            Handoff::CancelledCommand,
        ] {
            let directory = tempfile::tempdir().unwrap();
            let history = HistoryStore::at(directory.path().join("history.jsonl"), 4096);
            let worker_history = history.clone();
            let restores = Arc::new(AtomicUsize::new(0));
            let restored = Arc::clone(&restores);
            let typer = Arc::new(CountingTyper(AtomicUsize::new(0)));
            let worker_typer = Arc::clone(&typer);
            let (confirmation, feedback) = Confirmation::channel();
            let (completed, completion) = mpsc::channel();
            let worker = spawn_finalization_worker(
                SessionId(11),
                move || {
                    let gate = FinalizationGate::new();
                    let target = RestoreTarget(restores); // Already captured by streaming.
                    if matches!(handoff, Handoff::BeforeCapture) {
                        gate.cancel();
                    }
                    wait_for_confirmation(
                        SessionId(11),
                        PreviewTranscription {
                            text: "candidate".into(),
                            warning: None,
                            confirmation: Some(confirmation),
                        },
                        worker_typer.as_ref(),
                        Some(&worker_history),
                        &gate,
                        || {
                            if matches!(handoff, Handoff::DuringCapture) {
                                gate.cancel();
                            }
                            Ok(target)
                        },
                        &|update| {
                            let PreviewUpdate::Ready { commands, .. } = update else {
                                panic!("an abandoned preview must not save or learn");
                            };
                            if matches!(handoff, Handoff::CancelledCommand) {
                                gate.cancel();
                                commands
                                    .send(PreviewCommand::Confirm {
                                        released_at: Instant::now(),
                                        text: "stale".into(),
                                        revision: DestinationRevision::default(),
                                    })
                                    .unwrap();
                            }
                            !matches!(handoff, Handoff::RejectedReady)
                        },
                    );
                },
                move |session_id| {
                    assert_eq!(restored.load(Ordering::SeqCst), 1, "{handoff:?}");
                    completed.send(session_id).unwrap();
                },
            );
            assert_eq!(
                completion.recv_timeout(Duration::from_secs(1)).unwrap(),
                SessionId(11)
            );
            worker.join().unwrap();
            assert_eq!(typer.0.load(Ordering::Relaxed), 0);
            assert!(history.load_recent().unwrap().is_empty());
            assert!(feedback.blocking_recv().is_err());
        }
    }

    #[test]
    fn matching_finalization_completion_reaches_idle_and_stale_completion_is_rejected() {
        let session_id = SessionId(1);
        let stale_session_id = SessionId(2);
        let mut machine = RecordingSessionMachine::new();
        machine.handle(SessionEvent::StartRequested);
        machine.handle(SessionEvent::SessionStarted { session_id });
        machine.handle(SessionEvent::StopRequested);
        assert_eq!(machine.state(), &RecordingState::Stopping { session_id });

        let mut finalization = Some(FinalizationTask {
            session_id,
            gate: Arc::new(FinalizationGate::new()),
            stop: None,
            commands: None,
            selectable_since: Instant::now(),
            stop_captured: false,
        });
        let stale_event = finalization_completion_event(&mut finalization, stale_session_id);
        machine.handle(stale_event);
        assert!(finalization.is_some());
        assert_eq!(machine.state(), &RecordingState::Stopping { session_id });
        let matching_event = finalization_completion_event(&mut finalization, session_id);
        machine.handle(matching_event);
        assert!(finalization.is_none());
        assert_eq!(machine.state(), &RecordingState::Idle);
    }
}
