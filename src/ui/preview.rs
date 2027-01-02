//! Shared preview protocol, confirmation state and worker-owned text delivery.

use std::sync::{
    atomic::{AtomicBool, Ordering},
    mpsc,
};
use std::time::Instant;

use anyhow::Result;
use tracing::{debug, error};

pub(super) use crate::core::recognition::FinalizedTranscription as PreviewTranscription;
use crate::history::HistoryStore;
use crate::input::typer::TextTyper;
use crate::platform::ValidatedFocus;
use crate::platform::{DeliveryTarget, DestinationRevision, PreviewRect};
use crate::session::SessionId;

#[derive(Debug, Clone)]
pub(super) enum PreviewUpdate {
    Destination {
        revision: DestinationRevision,
        session_id: SessionId,
        destination: String,
        anchor: Option<PreviewRect>,
        warning: Option<String>,
        stopped: bool,
    },
    Ready {
        revision: DestinationRevision,
        session_id: SessionId,
        text: String,
        destination: String,
        anchor: Option<PreviewRect>,
        warning: Option<String>,
        commands: mpsc::Sender<PreviewCommand>,
    },
    HistorySaved(String),
    PermissionRequired,
    DeliveryFailed {
        session_id: SessionId,
        error: String,
        retry_allowed: bool,
    },
}

#[derive(Debug)]
pub(super) enum PreviewCommand {
    Stop,
    SelectAt((f64, f64), Instant),
    Transcribed(Option<PreviewTranscription>),
    Confirm {
        released_at: Instant,
        text: String,
        revision: DestinationRevision,
    },
    Cancel,
}

#[derive(Debug, Clone, Copy)]
pub(super) enum CaptureStage {
    Start,
    Stop,
    Click((f64, f64), Instant),
}

enum ConfirmationPhase {
    Ready,
    Processing,
    RetryBlocked,
}

/// A candidate accepts one confirmation at a time, including queued native callbacks.
pub(super) struct PendingPreview {
    pub(super) session_id: SessionId,
    pub(super) commands: mpsc::Sender<PreviewCommand>,
    phase: ConfirmationPhase,
    error_only: bool,
}

impl PendingPreview {
    pub(super) fn new(session_id: SessionId, commands: mpsc::Sender<PreviewCommand>) -> Self {
        Self {
            session_id,
            commands,
            phase: ConfirmationPhase::Ready,
            error_only: false,
        }
    }

    pub(super) fn new_error_only(
        session_id: SessionId,
        commands: mpsc::Sender<PreviewCommand>,
    ) -> Self {
        Self {
            session_id,
            commands,
            phase: ConfirmationPhase::RetryBlocked,
            error_only: true,
        }
    }

    /// Empty recognition failures hold no editable text, so a new recording trigger
    /// can dismiss them instead of blocking all subsequent recordings until Esc.
    pub(super) fn is_error_only(&self) -> bool {
        self.error_only && !self.is_busy()
    }

    pub(super) fn begin(&mut self, session_id: SessionId) -> bool {
        if self.session_id != session_id || !matches!(self.phase, ConfirmationPhase::Ready) {
            return false;
        }
        self.phase = ConfirmationPhase::Processing;
        true
    }

    /// A blocked retry can still be cancelled; an accepted command must finish first.
    pub(super) fn begin_cancel(&mut self, session_id: SessionId) -> bool {
        if self.session_id != session_id || self.is_busy() {
            return false;
        }
        self.phase = ConfirmationPhase::Processing;
        true
    }

    pub(super) fn accepts_selection(&self) -> bool {
        matches!(self.phase, ConfirmationPhase::Ready)
    }

    pub(super) fn is_busy(&self) -> bool {
        matches!(self.phase, ConfirmationPhase::Processing)
    }

    pub(super) fn failed(&mut self, session_id: SessionId, retry_allowed: bool) -> bool {
        if self.session_id != session_id {
            return false;
        }
        self.phase = if retry_allowed {
            ConfirmationPhase::Ready
        } else {
            ConfirmationPhase::RetryBlocked
        };
        true
    }
}

/// Cancellation is also checked by the typer after its platform focus delay.
pub(super) struct FinalizationGate {
    #[cfg(feature = "diagnostic-logs")]
    sample: Option<crate::training::Sample>,
    cancelled: AtomicBool,
    scene_progress: Option<crate::dictation::Progress>,
}

impl FinalizationGate {
    pub(super) fn new() -> Self {
        Self {
            #[cfg(feature = "diagnostic-logs")]
            sample: None,
            cancelled: AtomicBool::new(false),
            scene_progress: None,
        }
    }

    #[cfg(feature = "diagnostic-logs")]
    pub(super) fn with_sample(mut self, sample: Option<crate::training::Sample>) -> Self {
        self.sample = sample;
        self
    }

    pub(super) fn with_scene(mut self, progress: Option<crate::dictation::Progress>) -> Self {
        self.scene_progress = progress;
        self
    }

    pub(super) fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
    }

    pub(super) fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }

    pub(super) fn type_text_if_active(
        &self,
        typer: &dyn TextTyper<ValidatedFocus>,
        text: &str,
        validate: &dyn Fn() -> Result<ValidatedFocus>,
    ) -> Result<bool> {
        if self.is_cancelled() {
            return Ok(false);
        }
        typer.type_text_checked(text, &|| {
            anyhow::ensure!(!self.is_cancelled(), "Text delivery cancelled");
            validate()
        })?;
        Ok(true)
    }
}

/// Commits only on explicit confirmation. The worker owns its native destination
/// throughout preview, retries and delivery, without moving native objects between threads.
pub(super) fn confirm_delivery(
    typer: &dyn TextTyper<ValidatedFocus>,
    target: &dyn DeliveryTarget,
    text: &str,
    history: Option<&HistoryStore>,
    saved: &mut Option<String>,
    gate: &FinalizationGate,
    notify_saved: impl FnOnce(String),
) -> Result<bool> {
    if gate.is_cancelled() {
        return Ok(false);
    }
    target.restore()?;
    if gate.is_cancelled() {
        return Ok(false);
    }
    // Validate before persisting and once more after the platform's focus delay.
    target.validate()?;
    if saved.as_deref() != Some(text)
        && let Some(history) = history
    {
        match history.append(text) {
            Ok(()) => {
                *saved = Some(text.to_owned());
                notify_saved(text.to_owned());
            }
            Err(error) => tracing::error!(%error, "Failed to persist confirmed transcription"),
        }
    }
    gate.type_text_if_active(typer, text, &|| target.validate_for_write())
}

/// Runs the same three capture stages for HTTP and Realtime, independently of recognition.
/// Only the owning worker sees native targets; the UI receives destination metadata.
pub(super) fn run_preview_session<T: DeliveryTarget>(
    session_id: SessionId,
    typer: &dyn TextTyper<ValidatedFocus>,
    history: Option<&HistoryStore>,
    gate: &FinalizationGate,
    (commands, receiver): (mpsc::Sender<PreviewCommand>, mpsc::Receiver<PreviewCommand>),
    mut capture: impl FnMut(CaptureStage) -> Result<T>,
    notify: &impl Fn(PreviewUpdate) -> bool,
) {
    let mut session = PreviewSession::new(
        session_id,
        typer,
        history,
        gate,
        capture(CaptureStage::Start),
    );
    if gate.is_cancelled() || !session.publish_destination(false, notify) {
        return;
    }
    let mut stopped = false;
    while let Ok(command) = receiver.recv() {
        if gate.is_cancelled() {
            return;
        }
        match command {
            PreviewCommand::Stop if !stopped => {
                let candidate = capture(CaptureStage::Stop);
                if gate.is_cancelled() {
                    return;
                }
                session.consider(candidate, CaptureStage::Stop);
                stopped = true;
                // Activation must wait for stop capture, even if the target didn't change.
                if !session.publish_destination(true, notify) {
                    return;
                }
            }
            PreviewCommand::SelectAt(point, occurred_at) if session.can_select() => {
                let stage = CaptureStage::Click(point, occurred_at);
                let candidate = capture(stage);
                if gate.is_cancelled() {
                    return;
                }
                if session.consider(candidate, stage)
                    && !session.publish_destination(stopped, notify)
                {
                    return;
                }
            }
            PreviewCommand::Transcribed(Some(transcription))
                if stopped && session.transcription.is_none() =>
            {
                if !session.ready(transcription, commands.clone(), notify) {
                    return;
                }
            }
            PreviewCommand::Transcribed(None) => return,
            command => {
                if session.handle_confirmation(command, notify).is_break() {
                    return;
                }
            }
        }
    }
}

/// The static native demo uses the same confirmation transaction without recording stages.
/// Always acquires its saved target, even if cancellation won the Ready handoff.
#[cfg(any(test, feature = "integration"))]
pub(super) fn wait_for_confirmation<T: DeliveryTarget>(
    session_id: SessionId,
    transcription: PreviewTranscription,
    typer: &dyn TextTyper<ValidatedFocus>,
    history: Option<&HistoryStore>,
    gate: &FinalizationGate,
    capture: impl FnOnce() -> Result<T>,
    notify: &impl Fn(PreviewUpdate) -> bool,
) {
    let mut session = PreviewSession::new(session_id, typer, history, gate, capture());
    let (commands, receiver) = mpsc::channel();
    if session.ready(transcription, commands, notify) {
        while let Ok(command) = receiver.recv() {
            if session.handle_confirmation(command, notify).is_break() {
                break;
            }
        }
    }
}

/// Owns the chosen native destination, confirmation capability and retry transaction.
/// Unsuccessful exits restore the saved destination before publishing session completion.
struct PreviewSession<'a, T: DeliveryTarget> {
    session_id: SessionId,
    typer: &'a dyn TextTyper<ValidatedFocus>,
    history: Option<&'a HistoryStore>,
    gate: &'a FinalizationGate,
    target: Result<T>,
    transcription: Option<PreviewTranscription>,
    saved: Option<String>,
    revision: DestinationRevision,
    last_rejected_click: Option<Instant>,
    retry_allowed: bool,
    delivered: bool,
}

impl<'a, T: DeliveryTarget> PreviewSession<'a, T> {
    fn new(
        session_id: SessionId,
        typer: &'a dyn TextTyper<ValidatedFocus>,
        history: Option<&'a HistoryStore>,
        gate: &'a FinalizationGate,
        target: Result<T>,
    ) -> Self {
        Self {
            session_id,
            typer,
            history,
            gate,
            target,
            transcription: None,
            saved: None,
            revision: DestinationRevision::default(),
            last_rejected_click: None,
            retry_allowed: true,
            delivered: false,
        }
    }

    fn anchor(&self) -> Option<PreviewRect> {
        self.target
            .as_ref()
            .ok()
            .and_then(DeliveryTarget::preview_anchor)
    }

    fn destination(&self) -> String {
        self.target
            .as_ref()
            .map_or_else(|_| "无法确定输入目标".into(), DeliveryTarget::name)
    }

    fn can_confirm(&self) -> bool {
        self.transcription
            .as_ref()
            .is_some_and(|text| !text.text.trim().is_empty())
    }

    fn can_select(&self) -> bool {
        self.retry_allowed && (self.transcription.is_none() || self.can_confirm())
    }

    /// Geometry is advisory. A newly verified editor can legitimately lack coordinates.
    fn consider(&mut self, candidate: Result<T>, stage: CaptureStage) -> bool {
        let candidate = match candidate {
            Ok(target) => target,
            Err(error) => {
                if matches!(stage, CaptureStage::Click(..)) {
                    self.last_rejected_click = Some(Instant::now());
                }
                debug!(%error, "No verified replacement input");
                return false;
            }
        };
        // Only automatic stop capture may reuse a previous position. A click
        // always refreshes the bubble, even if the editor lost its geometry.
        if matches!(stage, CaptureStage::Stop)
            && let Ok(previous) = &self.target
            && candidate.same_input(previous)
            && (candidate.preview_anchor().is_none() || candidate.preview_anchor() == self.anchor())
        {
            return false;
        }
        self.last_rejected_click = None;
        self.target = Ok(candidate);
        self.revision.0 += 1;
        true
    }

    fn warning(&self) -> Option<String> {
        let warning = self
            .transcription
            .as_ref()
            .and_then(|text| text.warning.clone());
        if self.can_confirm() && self.target.is_err() {
            let unavailable = "无法获取输入目标；可复制文字后手动粘贴。";
            Some(warning.map_or_else(
                || unavailable.into(),
                |warning| format!("{warning}\n{unavailable}"),
            ))
        } else {
            warning
        }
    }

    fn publish_destination(&self, stopped: bool, notify: &impl Fn(PreviewUpdate) -> bool) -> bool {
        if let Some(progress) = &self.gate.scene_progress {
            progress.set_destination(
                self.target
                    .as_ref()
                    .ok()
                    .and_then(DeliveryTarget::scene_key),
            );
        }
        notify(PreviewUpdate::Destination {
            revision: self.revision,
            session_id: self.session_id,
            destination: self.destination(),
            anchor: self.anchor(),
            warning: self.warning(),
            stopped,
        })
    }

    fn ready(
        &mut self,
        transcription: PreviewTranscription,
        commands: mpsc::Sender<PreviewCommand>,
        notify: &impl Fn(PreviewUpdate) -> bool,
    ) -> bool {
        self.transcription = Some(transcription);
        !self.gate.is_cancelled()
            && notify(PreviewUpdate::Ready {
                revision: self.revision,
                session_id: self.session_id,
                text: self
                    .transcription
                    .as_ref()
                    .expect("just prepared")
                    .text
                    .clone(),
                destination: self.destination(),
                anchor: self.anchor(),
                warning: self.warning(),
                commands,
            })
    }

    fn handle_confirmation(
        &mut self,
        command: PreviewCommand,
        notify: &impl Fn(PreviewUpdate) -> bool,
    ) -> std::ops::ControlFlow<()> {
        use std::ops::ControlFlow::{Break, Continue};
        if self.gate.is_cancelled() {
            return Break(());
        }
        match command {
            PreviewCommand::Cancel => Break(()),
            // An error-only preview cannot acquire delivery capability from a
            // queued native callback carrying arbitrary nonempty text.
            PreviewCommand::Confirm { .. } if !self.can_confirm() || !self.retry_allowed => {
                Continue(())
            }
            PreviewCommand::Confirm {
                text,
                revision,
                released_at,
            } => {
                if text.trim().is_empty() {
                    return Break(());
                }
                // A rejected click keeps the old revision. Enter released before
                // the rejection must not silently deliver to that previous field.
                let warning = if revision != self.revision {
                    if !self.publish_destination(true, notify) {
                        return Break(());
                    }
                    Some("输入目标已更新，请核对气泡位置后再次确认。")
                } else if self
                    .last_rejected_click
                    .is_some_and(|finished| released_at <= finished)
                {
                    Some("未能识别刚点击的输入框。请重新选框，或核对当前目标后再次确认。")
                } else {
                    None
                };
                if let Some(warning) = warning {
                    if !notify(PreviewUpdate::DeliveryFailed {
                        session_id: self.session_id,
                        error: warning.into(),
                        retry_allowed: true,
                    }) {
                        return Break(());
                    }
                    return Continue(());
                }
                #[cfg(feature = "diagnostic-logs")]
                if let Some(sample) = &self.gate.sample
                    && let Some(original) = &self.transcription
                    && original.warning.is_none()
                {
                    sample.confirm(&original.text, &text);
                }
                let result = match &self.target {
                    Ok(target) => confirm_delivery(
                        self.typer,
                        target,
                        &text,
                        self.history,
                        &mut self.saved,
                        self.gate,
                        |text| {
                            notify(PreviewUpdate::HistorySaved(text));
                        },
                    ),
                    Err(error) => Err(anyhow::anyhow!("无法恢复输入目标：{error}")),
                };
                match result {
                    Ok(delivered) => {
                        self.delivered = delivered;
                        if delivered
                            && let Some(confirmation) = self
                                .transcription
                                .as_mut()
                                .and_then(|text| text.confirmation.take())
                            && let Err(error) = confirmation.confirm(text)
                        {
                            error!(%error, "Confirmed text was delivered but dictation learning failed");
                        }
                        Break(())
                    }
                    Err(error) => {
                        if self.gate.is_cancelled() {
                            return Break(());
                        }
                        error!(%error, "Confirmed text delivery failed");
                        if self
                            .target
                            .as_ref()
                            .err()
                            .is_some_and(crate::platform::is_text_delivery_permission_error)
                            || crate::platform::is_text_delivery_permission_error(&error)
                        {
                            notify(PreviewUpdate::PermissionRequired);
                        }
                        self.retry_allowed =
                            !error.is::<crate::input::typer::PartialTextDelivery>();
                        if !notify(PreviewUpdate::DeliveryFailed {
                            session_id: self.session_id,
                            error: if self.retry_allowed {
                                format!("{error}。可重新点击输入框，再回到气泡确认。")
                            } else {
                                error.to_string()
                            },
                            retry_allowed: self.retry_allowed,
                        }) {
                            return Break(());
                        }
                        Continue(())
                    }
                }
            }
            _ => Continue(()),
        }
    }
}

impl<T: DeliveryTarget> Drop for PreviewSession<'_, T> {
    fn drop(&mut self) {
        if !self.delivered
            && let Ok(target) = &self.target
            && let Err(error) = target.restore()
        {
            debug!(%error, "Could not restore abandoned preview destination");
        }
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use anyhow::{Result, bail};
    use tempfile::tempdir;

    use super::*;
    use crate::dictation::Confirmation;
    use crate::platform::DeliveryTarget;

    struct Target(Cell<bool>);

    impl DeliveryTarget for Target {
        fn name(&self) -> String {
            "Test editor".into()
        }
        fn restore(&self) -> Result<()> {
            if self.0.get() {
                Ok(())
            } else {
                bail!("destination closed")
            }
        }
        fn validate(&self) -> Result<()> {
            self.restore()
        }
    }

    fn confirm_initial(text: &str) -> PreviewCommand {
        PreviewCommand::Confirm {
            released_at: Instant::now(),
            text: text.into(),
            revision: DestinationRevision::default(),
        }
    }

    struct RetryingTyper(std::sync::Mutex<usize>, HistoryStore);

    #[test]
    fn recording_stages_follow_the_last_verified_input_and_deliver_once() {
        use std::rc::Rc;
        use std::sync::{Arc, Mutex};
        use std::time::Duration;

        struct Positioned {
            name: &'static str,
            anchor: Option<PreviewRect>,
            focus: Arc<Mutex<Option<&'static str>>>,
            _owner: Rc<()>,
        }
        impl DeliveryTarget for Positioned {
            fn same_input(&self, other: &Self) -> bool {
                self.name == other.name
            }
            fn name(&self) -> String {
                self.name.into()
            }
            fn preview_anchor(&self) -> Option<PreviewRect> {
                self.anchor
            }
            fn restore(&self) -> Result<()> {
                *self.focus.lock().unwrap() = Some(self.name);
                Ok(())
            }
            fn validate(&self) -> Result<()> {
                anyhow::ensure!(*self.focus.lock().unwrap() == Some(self.name));
                Ok(())
            }
        }
        struct RecordingTyper {
            focus: Arc<Mutex<Option<&'static str>>>,
            delivered: Arc<Mutex<Vec<(&'static str, String)>>>,
        }
        impl TextTyper<ValidatedFocus> for RecordingTyper {
            fn type_text(&self, text: &str) -> Result<()> {
                self.delivered
                    .lock()
                    .unwrap()
                    .push((self.focus.lock().unwrap().unwrap(), text.into()));
                Ok(())
            }
        }

        let a = PreviewRect::new(125.0, 241.0, 1.0, 19.0).unwrap();
        let b = PreviewRect::new(-913.0, 57.0, 2.0, 23.0).unwrap();
        let c = PreviewRect::new(713.0, -216.0, 0.0, 17.0).unwrap();
        // A already had geometry, so both the recording click and the later
        // switch in the editable preview used to be discarded.
        for (start, stop, click_before_ready) in [
            (Some(Some(a)), Some(("B", Some(b))), true),
            (Some(Some(a)), None, false),
            (None, Some(("B", None)), false),
            (Some(None), Some(("C", None)), true),
        ] {
            let directory = tempdir().unwrap();
            let history = HistoryStore::at(directory.path().join("history.jsonl"), 4096);
            let worker_history = history.clone();
            let delivered = Arc::new(Mutex::new(Vec::new()));
            let output = Arc::clone(&delivered);
            let (commands, receiver) = mpsc::channel();
            let worker_commands = commands.clone();
            let (notify, events) = mpsc::channel();
            let worker = std::thread::spawn(move || {
                let focus = Arc::new(Mutex::new(None));
                let typer = RecordingTyper {
                    focus: Arc::clone(&focus),
                    delivered: output,
                };
                run_preview_session(
                    SessionId(27),
                    &typer,
                    Some(&worker_history),
                    &FinalizationGate::new(),
                    (worker_commands, receiver),
                    |stage| {
                        let (name, anchor) = match stage {
                            CaptureStage::Start => ("A", start),
                            CaptureStage::Stop => {
                                let (name, anchor) = stop.ok_or_else(|| anyhow::anyhow!("tray"))?;
                                (name, Some(anchor))
                            }
                            CaptureStage::Click((1.0, 2.0), _) => ("C", Some(Some(c))),
                            CaptureStage::Click((3.0, 4.0), _) => ("D", Some(Some(b))),
                            CaptureStage::Click((5.0, 6.0), _) => ("D", Some(None)),
                            CaptureStage::Click(..) => bail!("not an input click"),
                        };
                        Ok(Positioned {
                            name,
                            anchor: anchor.ok_or_else(|| anyhow::anyhow!("no target"))?,
                            focus: Arc::clone(&focus),
                            _owner: Rc::new(()),
                        })
                    },
                    &|event| notify.send(event).is_ok(),
                );
            });
            assert!(matches!(
                events.recv_timeout(Duration::from_secs(1)).unwrap(),
                PreviewUpdate::Destination { stopped: false, .. }
            ));
            let next = || events.recv_timeout(Duration::from_secs(2)).unwrap();
            commands
                .send(PreviewCommand::SelectAt((1.0, 2.0), Instant::now()))
                .unwrap();
            commands.send(PreviewCommand::Stop).unwrap();
            let PreviewUpdate::Destination {
                stopped,
                anchor,
                destination,
                ..
            } = next()
            else {
                panic!()
            };
            assert!(!stopped, "recording click must relocate before stop");
            assert_eq!((destination.as_str(), anchor), ("C", Some(c)));
            let PreviewUpdate::Destination {
                stopped,
                anchor,
                destination,
                ..
            } = next()
            else {
                panic!()
            };
            assert!(stopped);
            let at_stop = match stop {
                None | Some(("C", None)) => ("C", Some(c)),
                Some(target) => target,
            };
            assert_eq!((destination.as_str(), anchor), at_stop);

            let queue_clicks = || {
                commands
                    .send(PreviewCommand::SelectAt((3.0, 4.0), Instant::now()))
                    .unwrap();
                commands
                    .send(PreviewCommand::SelectAt((-1.0, -1.0), Instant::now()))
                    .unwrap();
            };
            let receive_selection = || {
                let PreviewUpdate::Destination {
                    destination,
                    anchor,
                    warning,
                    revision,
                    ..
                } = next()
                else {
                    panic!()
                };
                assert_eq!((destination.as_str(), anchor), ("D", Some(b)));
                if !click_before_ready {
                    assert_eq!(warning.as_deref(), Some("recognition warning"));
                }
                revision
            };
            if click_before_ready {
                queue_clicks();
                receive_selection();
            }
            commands
                .send(PreviewCommand::Transcribed(Some(
                    (
                        "recognition draft".into(),
                        Some("recognition warning".into()),
                    )
                        .into(),
                )))
                .unwrap();
            let PreviewUpdate::Ready {
                destination,
                anchor,
                warning,
                text,
                revision,
                ..
            } = next()
            else {
                panic!()
            };
            assert_eq!(text, "recognition draft");
            assert_eq!(warning.as_deref(), Some("recognition warning"));
            assert_eq!(
                (destination.as_str(), anchor),
                if click_before_ready {
                    ("D", Some(b))
                } else {
                    at_stop
                }
            );
            let revision = if click_before_ready {
                revision
            } else {
                // The D update is ahead of Enter in the UI queue, but the native
                // callback ran while the bubble still displayed the earlier selection.
                use crate::platform::{DisplayedDestination, PreviewAction};
                let displayed = DisplayedDestination {
                    session_id: SessionId(27),
                    revision,
                };
                queue_clicks();
                let selected = receive_selection();
                let release = displayed.event(PreviewAction::Confirm {
                    released_at: Instant::now(),
                    text: "unseen".into(),
                });
                let PreviewAction::Confirm { text, released_at } = release.action else {
                    panic!()
                };
                commands
                    .send(PreviewCommand::Confirm {
                        released_at,
                        text,
                        revision: release.revision,
                    })
                    .unwrap();
                assert!(
                    matches!(next(), PreviewUpdate::Destination { revision, .. } if revision == selected)
                );
                assert!(matches!(
                    next(),
                    PreviewUpdate::DeliveryFailed {
                        retry_allowed: true,
                        ..
                    }
                ));
                assert!(delivered.lock().unwrap().is_empty());
                assert!(history.load_recent().unwrap().is_empty());
                selected
            };
            // The same editor was scrolled and no longer exposes geometry.
            // A fresh click must clear the old position and any retry error.
            commands
                .send(PreviewCommand::SelectAt((5.0, 6.0), Instant::now()))
                .unwrap();
            let PreviewUpdate::Destination {
                destination,
                anchor,
                warning,
                revision: reselected,
                ..
            } = next()
            else {
                panic!("reselection must refresh the bubble");
            };
            assert_eq!(destination, "D");
            assert_eq!(anchor, None);
            assert_eq!(warning.as_deref(), Some("recognition warning"));
            assert_ne!(reselected, revision);
            commands
                .send(PreviewCommand::Confirm {
                    released_at: Instant::now(),
                    text: "edited final 🎙️".into(),
                    revision: reselected,
                })
                .unwrap();
            assert!(matches!(next(), PreviewUpdate::HistorySaved(_)));
            worker.join().unwrap();
            assert_eq!(
                *delivered.lock().unwrap(),
                [("D", "edited final 🎙️".into())]
            );
            assert_eq!(history.load_recent().unwrap(), ["edited final 🎙️"]);
        }
    }

    #[test]
    fn confirmation_during_failed_click_requires_another_release() {
        let directory = tempdir().unwrap();
        let history = HistoryStore::at(directory.path().join("history.jsonl"), 4096);
        let (commands, receiver) = mpsc::channel();
        commands.send(PreviewCommand::Stop).unwrap();
        commands
            .send(PreviewCommand::Transcribed(Some(
                ("draft".into(), None).into(),
            )))
            .unwrap();
        let warned = Cell::new(false);
        run_preview_session(
            SessionId(32),
            &crate::input::typer::MockTyper,
            Some(&history),
            &FinalizationGate::new(),
            (commands.clone(), receiver),
            |stage| match stage {
                CaptureStage::Start => Ok(Target(Cell::new(true))),
                CaptureStage::Stop => bail!("no replacement"),
                CaptureStage::Click(..) => bail!("preview already regained focus"),
            },
            &|event| {
                match event {
                    PreviewUpdate::Ready { .. } => {
                        // Field B lost focus before the worker sampled it. Enter
                        // was already released while that click was pending.
                        commands
                            .send(PreviewCommand::SelectAt((1.0, 2.0), Instant::now()))
                            .unwrap();
                        commands.send(confirm_initial("unseen")).unwrap();
                    }
                    PreviewUpdate::DeliveryFailed { retry_allowed, .. } => {
                        assert!(retry_allowed && !warned.replace(true));
                        assert!(history.load_recent().unwrap().is_empty());
                        commands.send(confirm_initial("confirmed")).unwrap();
                        commands.send(PreviewCommand::Cancel).unwrap();
                    }
                    _ => {}
                }
                true
            },
        );
        assert!(warned.get());
        assert_eq!(history.load_recent().unwrap(), ["confirmed"]);
    }

    #[test]
    fn only_a_failed_unsent_confirmation_allows_reselection() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        #[derive(Clone, Copy, Debug)]
        enum Case {
            Empty,
            Cancelled,
            CancelledDuringClick,
            ClosedTarget,
            ConfirmationFailed,
            PartialDelivery,
        }
        struct Destination<'a> {
            name: &'static str,
            anchor: Option<PreviewRect>,
            closed: bool,
            focused: &'a Cell<&'static str>,
        }
        impl DeliveryTarget for Destination<'_> {
            fn name(&self) -> String {
                self.name.into()
            }
            fn preview_anchor(&self) -> Option<PreviewRect> {
                self.anchor
            }
            fn restore(&self) -> Result<()> {
                self.focused.set(self.name);
                anyhow::ensure!(!self.closed, "original target closed");
                Ok(())
            }
            fn validate(&self) -> Result<()> {
                anyhow::ensure!(!self.closed);
                Ok(())
            }
        }
        struct RetryTyper(AtomicUsize, Case);
        impl TextTyper<ValidatedFocus> for RetryTyper {
            fn type_text(&self, _: &str) -> Result<()> {
                self.0.fetch_add(1, Ordering::Relaxed);
                if matches!(self.1, Case::PartialDelivery) {
                    Err(crate::input::typer::PartialTextDelivery.into())
                } else {
                    Ok(())
                }
            }
        }
        // A later valid input click cannot turn an error/cancelled preview into a
        // deliverable one or repeat a partial paste. A closed target is safe to replace.
        for case in [
            Case::Empty,
            Case::Cancelled,
            Case::CancelledDuringClick,
            Case::ClosedTarget,
            Case::ConfirmationFailed,
            Case::PartialDelivery,
        ] {
            let gate = FinalizationGate::new();
            let focused = Cell::new("none");
            let typer = RetryTyper(AtomicUsize::new(0), case);
            let (commands, receiver) = mpsc::channel();
            commands.send(PreviewCommand::Stop).unwrap();
            commands
                .send(PreviewCommand::Transcribed(Some(
                    (
                        if matches!(case, Case::Empty) {
                            ""
                        } else {
                            "draft"
                        }
                        .into(),
                        None,
                    )
                        .into(),
                )))
                .unwrap();
            if matches!(
                case,
                Case::ClosedTarget | Case::ConfirmationFailed | Case::PartialDelivery
            ) {
                commands
                    .send(PreviewCommand::Confirm {
                        released_at: Instant::now(),
                        text: "first confirmation".into(),
                        revision: DestinationRevision(1),
                    })
                    .unwrap();
            }
            commands
                .send(PreviewCommand::SelectAt((1.0, 2.0), Instant::now()))
                .unwrap();
            commands
                .send(PreviewCommand::Confirm {
                    released_at: Instant::now(),
                    text: "retry".into(),
                    revision: DestinationRevision(2),
                })
                .unwrap();
            commands.send(PreviewCommand::Cancel).unwrap();
            run_preview_session(
                SessionId(31),
                &typer,
                None,
                &gate,
                (commands, receiver),
                |stage| {
                    let clicked = matches!(stage, CaptureStage::Click(..));
                    if clicked && matches!(case, Case::CancelledDuringClick) {
                        gate.cancel();
                    }
                    Ok(Destination {
                        name: if clicked {
                            "late input"
                        } else {
                            "original input"
                        },
                        anchor: (clicked || matches!(case, Case::ClosedTarget))
                            .then(|| PreviewRect::new(113.0, 217.0, 1.0, 19.0).unwrap()),
                        closed: !clicked
                            && matches!(case, Case::ClosedTarget | Case::ConfirmationFailed),
                        focused: &focused,
                    })
                },
                &|event| {
                    if matches!(case, Case::Cancelled)
                        && matches!(event, PreviewUpdate::Ready { .. })
                    {
                        gate.cancel();
                    }
                    true
                },
            );
            let replaced = matches!(case, Case::ClosedTarget | Case::ConfirmationFailed);
            assert_eq!(
                focused.get(),
                if replaced {
                    "late input"
                } else {
                    "original input"
                },
                "{case:?}"
            );
            assert_eq!(
                typer.0.load(Ordering::Relaxed),
                usize::from(replaced || matches!(case, Case::PartialDelivery)),
                "{case:?}"
            );
        }
    }

    #[test]
    fn preview_receives_captured_coordinates_before_focus_restoration() {
        use crate::platform::PreviewRect;
        struct Positioned<'a>(&'a Cell<bool>, PreviewRect);
        impl DeliveryTarget for Positioned<'_> {
            fn name(&self) -> String {
                "Test editor".into()
            }
            fn preview_anchor(&self) -> Option<PreviewRect> {
                Some(self.1)
            }
            fn restore(&self) -> Result<()> {
                self.0.set(true);
                Ok(())
            }
            fn validate(&self) -> Result<()> {
                Ok(())
            }
        }
        struct UnusedTyper;
        impl TextTyper<ValidatedFocus> for UnusedTyper {
            fn type_text(&self, _: &str) -> Result<()> {
                panic!("cancel must not type")
            }
        }
        // The UI must receive coordinates while the original caret still owns
        // focus; only plain geometry crosses the worker/UI boundary.
        let restored = Cell::new(false);
        let anchor = PreviewRect::new(100.0, 200.0, 0.0, 18.0).unwrap();
        wait_for_confirmation(
            SessionId(23),
            ("candidate".into(), None).into(),
            &UnusedTyper,
            None,
            &FinalizationGate::new(),
            || Ok(Positioned(&restored, anchor)),
            &|event| {
                if let PreviewUpdate::Ready {
                    anchor: captured,
                    commands,
                    ..
                } = event
                {
                    assert_eq!(captured, Some(anchor));
                    assert!(!restored.get());
                    commands.send(PreviewCommand::Cancel).unwrap();
                }
                true
            },
        );
        assert!(restored.get());
    }

    impl TextTyper<ValidatedFocus> for RetryingTyper {
        fn type_text(&self, _: &str) -> Result<()> {
            assert!(
                !self.1.load_recent().unwrap().is_empty(),
                "confirmed text must be recoverable before injection"
            );
            let mut calls = self.0.lock().unwrap();
            *calls += 1;
            if *calls == 1 {
                bail!("temporary delivery failure")
            }
            Ok(())
        }
    }

    #[test]
    fn failed_confirmation_retry_saves_history_once() {
        // A user retries after the destination rejected the first paste; history must
        // retain the confirmed text without adding it again on that retry.
        let directory = tempdir().unwrap();
        let history = HistoryStore::at(directory.path().join("history.jsonl"), 4096);
        let target = Target(Cell::new(true));
        let typer = RetryingTyper(std::sync::Mutex::new(0), history.clone());
        let gate = FinalizationGate::new();
        let mut saved = None;
        let saves = Cell::new(0);
        let notify = |_| saves.set(saves.get() + 1);

        assert!(
            confirm_delivery(
                &typer,
                &target,
                "待确认文字",
                Some(&history),
                &mut saved,
                &gate,
                notify
            )
            .is_err()
        );
        assert!(
            confirm_delivery(
                &typer,
                &target,
                "待确认文字",
                Some(&history),
                &mut saved,
                &gate,
                notify
            )
            .unwrap()
        );
        assert_eq!(saves.get(), 1);
        assert_eq!(history.load_recent().unwrap(), ["待确认文字"]);
        assert_eq!(*typer.0.lock().unwrap(), 2);
    }

    #[tokio::test]
    async fn failed_delivery_learns_only_the_successful_final_revision() {
        // A user edits again after a failed paste. Only the revision accepted by
        // the destination may train recognition, although both confirmations are recoverable.
        let directory = tempdir().unwrap();
        let history = HistoryStore::at(directory.path().join("history.jsonl"), 4096);
        let worker_history = history.clone();
        let (confirmation, mut feedback) = Confirmation::channel();
        let gate = FinalizationGate::new();
        #[cfg(feature = "diagnostic-logs")]
        let (sample, read) = crate::training::fixture();
        #[cfg(feature = "diagnostic-logs")]
        let gate = {
            sample.realtime(0, vec![1, 2]);
            gate.with_sample(Some(sample))
        };
        let (notify, events) = mpsc::channel();
        let worker = std::thread::spawn(move || {
            wait_for_confirmation(
                SessionId(8),
                PreviewTranscription {
                    text: "识别原稿".into(),
                    warning: None,
                    confirmation: Some(confirmation),
                },
                &RetryingTyper(std::sync::Mutex::new(0), worker_history.clone()),
                Some(&worker_history),
                &gate,
                || Ok(Target(Cell::new(true))),
                &|event| notify.send(event).is_ok(),
            );
        });
        let PreviewUpdate::Ready { commands, .. } = events
            .recv_timeout(std::time::Duration::from_secs(1))
            .unwrap()
        else {
            panic!("expected preview");
        };
        commands.send(confirm_initial("首次修改")).unwrap();
        while !matches!(
            events
                .recv_timeout(std::time::Duration::from_secs(1))
                .unwrap(),
            PreviewUpdate::DeliveryFailed { .. }
        ) {}
        assert!(matches!(
            feedback.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty)
        ));
        commands
            .send(confirm_initial("最终修改 🎙️\nViberWhisper"))
            .unwrap();
        let feedback = tokio::time::timeout(std::time::Duration::from_secs(1), &mut feedback)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(feedback, "最终修改 🎙️\nViberWhisper");
        worker.join().unwrap();
        #[cfg(feature = "diagnostic-logs")]
        read("识别原稿", "首次修改");
        assert_eq!(
            history.load_recent().unwrap(),
            ["最终修改 🎙️\nViberWhisper", "首次修改"]
        );
    }

    #[test]
    fn edited_retry_saves_revised_text() {
        // After a failed paste, a user can correct the bubble before retrying;
        // that newly confirmed revision must also be available in history.
        let directory = tempdir().unwrap();
        let history = HistoryStore::at(directory.path().join("history.jsonl"), 4096);
        let target = Target(Cell::new(true));
        let typer = RetryingTyper(std::sync::Mutex::new(0), history.clone());
        let gate = FinalizationGate::new();
        let mut saved = None;
        assert!(
            confirm_delivery(
                &typer,
                &target,
                "原稿",
                Some(&history),
                &mut saved,
                &gate,
                |_| {}
            )
            .is_err()
        );
        assert!(
            confirm_delivery(
                &typer,
                &target,
                "修正后",
                Some(&history),
                &mut saved,
                &gate,
                |_| {}
            )
            .unwrap()
        );
        assert_eq!(history.load_recent().unwrap(), ["修正后", "原稿"]);
    }

    #[test]
    fn cancelled_or_missing_destination_never_saves_or_types() {
        // Closing a destination or exiting while a candidate is pending must not
        // paste the text into whichever unrelated application gains focus next.
        let directory = tempdir().unwrap();
        let history = HistoryStore::at(directory.path().join("history.jsonl"), 4096);
        let typer = RetryingTyper(std::sync::Mutex::new(0), history.clone());
        let target = Target(Cell::new(false));
        let gate = FinalizationGate::new();
        let mut saved = None;
        assert!(
            confirm_delivery(
                &typer,
                &target,
                "text",
                Some(&history),
                &mut saved,
                &gate,
                |_| {}
            )
            .is_err()
        );
        gate.cancel();
        target.0.set(true);
        assert!(
            !confirm_delivery(
                &typer,
                &target,
                "text",
                Some(&history),
                &mut saved,
                &gate,
                |_| {}
            )
            .unwrap()
        );
        assert!(saved.is_none());
        assert!(history.load_recent().unwrap().is_empty());
        assert_eq!(*typer.0.lock().unwrap(), 0);
    }

    #[test]
    fn duplicate_and_stale_confirmation_events_are_rejected() {
        // Native keyboard and close callbacks can queue before the worker replies.
        let (commands, _) = mpsc::channel();
        let mut cancelled = PendingPreview::new(SessionId(7), commands.clone());
        assert!(cancelled.begin_cancel(SessionId(7)));
        assert!(cancelled.is_busy());
        assert!(!cancelled.begin(SessionId(7)));
        let mut pending = PendingPreview::new(SessionId(7), commands);
        assert!(!pending.begin(SessionId(6)));
        assert!(!pending.begin_cancel(SessionId(6)));
        assert!(pending.begin(SessionId(7)));
        assert!(!pending.accepts_selection());
        assert!(!pending.begin(SessionId(7)));
        assert!(!pending.begin_cancel(SessionId(7)));
        pending.failed(SessionId(6), true);
        assert!(!pending.begin(SessionId(7)));
        pending.failed(SessionId(7), true);
        assert!(pending.accepts_selection());
        assert!(pending.begin(SessionId(7)));
        pending.failed(SessionId(7), false);
        assert!(!pending.accepts_selection());
        assert!(!pending.begin(SessionId(7)));
        assert!(!pending.begin_cancel(SessionId(6)));
        assert!(pending.begin_cancel(SessionId(7)));
        assert!(pending.is_busy());
        assert!(!pending.begin_cancel(SessionId(7)));
        assert!(!pending.is_error_only());

        let (error_commands, _) = mpsc::channel();
        let mut error_only = PendingPreview::new_error_only(SessionId(8), error_commands);
        assert!(error_only.is_error_only());
        assert!(!error_only.accepts_selection());
        assert!(!error_only.begin(SessionId(8)));
        assert!(error_only.begin_cancel(SessionId(8)));
        assert!(!error_only.is_error_only());
    }

    #[test]
    fn cancellation_during_platform_focus_delay_prevents_injection() {
        // The user exits after confirmation while the native writer is settling
        // focus. Validation must recheck cancellation immediately before typing.
        struct SettlingTyper<'a> {
            gate: &'a FinalizationGate,
            calls: std::sync::atomic::AtomicUsize,
        }
        impl TextTyper<ValidatedFocus> for SettlingTyper<'_> {
            fn type_text(&self, _: &str) -> Result<()> {
                self.calls
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                Ok(())
            }
            fn type_text_checked(
                &self,
                text: &str,
                validate: &dyn Fn() -> Result<ValidatedFocus>,
            ) -> Result<()> {
                self.gate.cancel(); // Mock the exit received during the native focus delay.
                validate()?;
                self.type_text(text)
            }
        }
        let gate = FinalizationGate::new();
        let typer = SettlingTyper {
            gate: &gate,
            calls: std::sync::atomic::AtomicUsize::new(0),
        };
        let mut saved = None;
        assert!(
            confirm_delivery(
                &typer,
                &Target(Cell::new(true)),
                "text",
                None,
                &mut saved,
                &gate,
                |_| {}
            )
            .is_err()
        );
        assert_eq!(typer.calls.load(std::sync::atomic::Ordering::Relaxed), 0);
    }

    #[test]
    fn worker_requires_confirmation_and_cancel_does_not_commit() {
        // The actual command loop must wait after publishing a preview, even when
        // recognition is ready; cancelling that preview must leave history untouched.
        use std::sync::{Arc, Mutex};
        struct CountingTyper(Mutex<Vec<String>>);
        impl TextTyper<ValidatedFocus> for CountingTyper {
            fn type_text(&self, text: &str) -> Result<()> {
                self.0.lock().unwrap().push(text.to_owned());
                Ok(())
            }
        }
        // A corrected bubble must deliver and save the edit, never the original STT text.
        // An error-only bubble has no deliverable text, even if a stale or forged
        // callback supplies a nonempty edit. Only cancellation may finish it.
        for (candidate, command) in [
            ("candidate", PreviewCommand::Cancel),
            ("candidate", confirm_initial("修改后的文字 🎙️")),
            ("candidate", confirm_initial(" \n")),
            ("", PreviewCommand::Cancel),
            ("", confirm_initial("不能投递的提示")),
            (" \n", confirm_initial("不能投递的提示")),
        ] {
            let directory = tempdir().unwrap();
            let history = HistoryStore::at(directory.path().join("history.jsonl"), 4096);
            let worker_history = history.clone();
            let typer = Arc::new(CountingTyper(Mutex::new(Vec::new())));
            let worker_typer = Arc::clone(&typer);
            let (notify, events) = mpsc::channel();
            let (confirmation, feedback) = Confirmation::channel();
            let worker = std::thread::spawn(move || {
                wait_for_confirmation(
                    SessionId(8),
                    PreviewTranscription {
                        text: candidate.into(),
                        warning: candidate.trim().is_empty().then(|| "按 Esc 关闭。".into()),
                        confirmation: Some(confirmation),
                    },
                    worker_typer.as_ref(),
                    Some(&worker_history),
                    &FinalizationGate::new(),
                    || Ok(Target(Cell::new(true))),
                    &|event| notify.send(event).is_ok(),
                );
            });
            let PreviewUpdate::Ready { commands, .. } = events
                .recv_timeout(std::time::Duration::from_secs(1))
                .unwrap()
            else {
                panic!("expected preview");
            };
            assert!(typer.0.lock().unwrap().is_empty());
            assert!(history.load_recent().unwrap().is_empty());
            let expected = match &command {
                PreviewCommand::Confirm { text, .. }
                    if !candidate.trim().is_empty() && !text.trim().is_empty() =>
                {
                    vec![text.clone()]
                }
                _ => Vec::new(),
            };
            commands.send(command).unwrap();
            if candidate.trim().is_empty() {
                let _ = commands.send(PreviewCommand::Cancel);
            }
            let learned = feedback.blocking_recv().ok().inspect(|feedback| {
                assert_eq!(
                    typer.0.lock().unwrap().as_slice(),
                    std::slice::from_ref(feedback)
                );
            });
            worker.join().unwrap();
            assert_eq!(*typer.0.lock().unwrap(), expected);
            assert_eq!(history.load_recent().unwrap(), expected);
            assert_eq!(learned.into_iter().collect::<Vec<_>>(), expected);
        }
    }

    #[test]
    fn unrelated_errors_and_canceled_confirmation_do_not_request_permission_guidance() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        struct FailingTyper(AtomicUsize);
        impl TextTyper<ValidatedFocus> for FailingTyper {
            fn type_text(&self, _: &str) -> Result<()> {
                self.0.fetch_add(1, Ordering::Relaxed);
                bail!("Accessibility permission is required")
            }
        }
        // An unrelated failure can mention Accessibility. Only a typed denial warrants
        // guidance; a confirmation queued just before cancellation must not type at all.
        for (capture_fails, cancelled) in [(false, false), (true, false), (false, true)] {
            let typer = FailingTyper(AtomicUsize::new(0));
            let gate = FinalizationGate::new();
            let guidance = Cell::new(0);
            let failures = Cell::new(0);
            wait_for_confirmation(
                SessionId(9),
                ("candidate".into(), None).into(),
                &typer,
                None,
                &gate,
                || {
                    if capture_fails {
                        bail!("Accessibility permission is required");
                    }
                    Ok(Target(Cell::new(true)))
                },
                &|event| {
                    match event {
                        PreviewUpdate::Ready { commands, .. } => {
                            commands.send(confirm_initial("candidate")).unwrap();
                            if cancelled {
                                gate.cancel();
                            }
                        }
                        PreviewUpdate::PermissionRequired => guidance.set(guidance.get() + 1),
                        PreviewUpdate::DeliveryFailed { .. } => {
                            failures.set(failures.get() + 1);
                            return false;
                        }
                        _ => panic!("unexpected event"),
                    }
                    true
                },
            );
            assert_eq!(guidance.get(), 0);
            assert_eq!(failures.get(), usize::from(!cancelled));
            assert_eq!(
                typer.0.load(Ordering::Relaxed),
                usize::from(!capture_fails && !cancelled)
            );
        }
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn permission_revocation_in_target_operations_requests_guidance() {
        use crate::platform::NativeTarget;
        struct RevokedTarget {
            during_restore: bool,
        }
        impl DeliveryTarget for RevokedTarget {
            fn name(&self) -> String {
                "Test editor".into()
            }
            fn restore(&self) -> Result<()> {
                if self.during_restore {
                    return Err(NativeTarget::permission_denied_error_for_test()
                        .context("target restoration"));
                }
                Ok(())
            }
            fn validate(&self) -> Result<()> {
                Err(NativeTarget::permission_denied_error_for_test().context("target validation"))
            }
        }
        struct MustNotType;
        impl TextTyper<ValidatedFocus> for MustNotType {
            fn type_text(&self, _: &str) -> Result<()> {
                panic!("permission denial must prevent injection");
            }
        }
        // AX permission may disappear before preview capture or while the user edits
        // the bubble. Exercise the production worker with the native typed denial.
        for (during_capture, during_restore) in [(true, false), (false, true), (false, false)] {
            let directory = tempdir().unwrap();
            let history = HistoryStore::at(directory.path().join("history.jsonl"), 4096);
            let guidance = Cell::new(0);
            let failures = Cell::new(0);
            wait_for_confirmation(
                SessionId(9),
                ("candidate".into(), None).into(),
                &MustNotType,
                Some(&history),
                &FinalizationGate::new(),
                || {
                    if during_capture {
                        Err(NativeTarget::permission_denied_error_for_test())
                    } else {
                        Ok(RevokedTarget { during_restore })
                    }
                },
                &|event| {
                    match event {
                        PreviewUpdate::Ready { commands, .. } => {
                            commands.send(confirm_initial("candidate")).unwrap();
                        }
                        PreviewUpdate::PermissionRequired => guidance.set(guidance.get() + 1),
                        PreviewUpdate::DeliveryFailed { .. } => {
                            failures.set(failures.get() + 1);
                            return false;
                        }
                        _ => panic!("unexpected event"),
                    }
                    true
                },
            );
            assert_eq!(guidance.get(), 1);
            assert_eq!(failures.get(), 1);
            assert!(history.load_recent().unwrap().is_empty());
        }
    }

    #[test]
    fn focus_changed_during_platform_delay_prevents_injection() {
        // Switching applications during the writer's focus delay must be caught
        // by its final validation, even if the destination was valid when confirmed.
        use std::sync::{
            Arc,
            atomic::{AtomicBool, AtomicUsize, Ordering},
        };
        struct FocusTarget(Arc<AtomicBool>);
        impl DeliveryTarget for FocusTarget {
            fn name(&self) -> String {
                "editor".into()
            }
            fn restore(&self) -> Result<()> {
                Ok(())
            }
            fn validate(&self) -> Result<()> {
                anyhow::ensure!(self.0.load(Ordering::Relaxed), "focus changed");
                Ok(())
            }
        }
        struct SwitchingTyper {
            focused: Arc<AtomicBool>,
            calls: AtomicUsize,
        }
        impl TextTyper<ValidatedFocus> for SwitchingTyper {
            fn type_text(&self, _: &str) -> Result<()> {
                self.calls.fetch_add(1, Ordering::Relaxed);
                Ok(())
            }
            fn type_text_checked(
                &self,
                text: &str,
                validate: &dyn Fn() -> Result<ValidatedFocus>,
            ) -> Result<()> {
                self.focused.store(false, Ordering::Relaxed);
                validate()?;
                self.type_text(text)
            }
        }
        let focused = Arc::new(AtomicBool::new(true));
        let target = FocusTarget(Arc::clone(&focused));
        let typer = SwitchingTyper {
            focused,
            calls: AtomicUsize::new(0),
        };
        assert!(
            confirm_delivery(
                &typer,
                &target,
                "text",
                None,
                &mut None,
                &FinalizationGate::new(),
                |_| {}
            )
            .is_err()
        );
        assert_eq!(typer.calls.load(Ordering::Relaxed), 0);
    }
}
