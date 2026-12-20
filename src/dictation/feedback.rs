//! Single-use feedback keeps UI delivery independent of recognition metadata.
use super::{correction::Prepared, memory::Memory};
use anyhow::Result;
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

#[derive(Debug)]
pub struct Transcript {
    pub text: String,
    pub confirmation: Option<Confirmation>,
}

impl From<String> for Transcript {
    fn from(text: String) -> Self {
        Self {
            text,
            confirmation: None,
        }
    }
}

#[derive(Debug)]
pub struct Confirmation(oneshot::Sender<String>);

impl Confirmation {
    pub(crate) fn channel() -> (Self, oneshot::Receiver<String>) {
        let (sender, receiver) = oneshot::channel();
        (Self(sender), receiver)
    }

    /// Called once, after delivery succeeds, on the finalization worker. Dropping
    /// this handle cancels learning. The serial worker commits before its next job.
    pub fn confirm(self, text: String) -> Result<()> {
        self.0
            .send(text)
            .map_err(|_| anyhow::anyhow!("dictation feedback worker stopped"))
    }
}

pub(super) fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

pub(super) fn recording_id(prefix: &str) -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    format!("{prefix}{}-{nanos}", std::process::id())
}

pub(super) struct PendingFeedback {
    prepared: Prepared,
    receiver: oneshot::Receiver<String>,
}

impl PendingFeedback {
    pub(super) fn new(prepared: Prepared) -> (Transcript, Self) {
        let (confirmation, receiver) = Confirmation::channel();
        let transcript = Transcript {
            text: prepared.text.clone(),
            confirmation: Some(confirmation),
        };
        (transcript, Self { prepared, receiver })
    }

    /// A send racing shutdown must either fail or be persisted before the worker exits.
    pub(super) async fn finish(
        mut self,
        memory: &mut Memory,
        recording: &str,
        stop: &CancellationToken,
    ) {
        let feedback = tokio::select! {
            biased;
            text = &mut self.receiver => text.ok(),
            _ = stop.cancelled() => {
                self.receiver.close();
                self.receiver.try_recv().ok()
            }
        };
        if let Some(text) = feedback {
            memory.confirm(recording, &self.prepared, &text, now());
            if let Err(error) = memory.save() {
                tracing::warn!(%error, "Could not save confirmed dictation memory");
            }
        }
    }
}
