#[cfg(feature = "diagnostic-logs")]
use crate::core::{config::SecretValue, logging};
use crate::transcriber::TranscribeError;
use anyhow::{Context, Result, bail, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use std::{
    collections::{HashSet, VecDeque},
    time::Duration,
};
use tokio::{
    net::TcpStream,
    time::{Instant, timeout, timeout_at},
};
use tokio_tungstenite::{
    MaybeTlsStream, WebSocketStream,
    tungstenite::{Message, client::IntoClientRequest, protocol::WebSocketConfig},
};

use super::{config::DictationConfig, memory::PromptInput, result::DictationResult};

struct Segment {
    correlation: String,
    prefix: Vec<TextItem>,
    audio: AudioState,
}

struct TextItem {
    text: String,
    state: PrefixState,
}

enum PrefixState {
    Pending { added_id: Option<String> },
    Ready(String),
    Deleting(String),
}

enum AudioState {
    Recording,
    Committing,
    Committed(String),
    Deleting(String),
    Deleted,
}

const RESPONSE_TIMEOUT: Duration = Duration::from_secs(90);
const IDLE_PING_INTERVAL: Duration = Duration::from_secs(25);
const IDLE_PONG_TIMEOUT: Duration = Duration::from_secs(10);

enum IdleDeadline {
    Ping(Instant),
    Writing(IdlePing),
    Reply(Instant),
}

struct IdlePing {
    deadline: Instant,
    queued: bool,
}

impl IdlePing {
    /// A microphone frame can interrupt either sink readiness or the flush.
    /// Resume the same write with its original budget and only enqueue once.
    async fn send<S>(&mut self, socket: &mut WebSocketStream<S>) -> Result<()>
    where
        S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
    {
        timeout_at(self.deadline, async {
            if !self.queued {
                socket.feed(Message::Ping(Vec::new().into())).await?;
                self.queued = true;
            }
            socket.flush().await
        })
        .await
        .context("Realtime idle ping send timeout")??;
        Ok(())
    }
}

pub(super) enum SegmentOutcome {
    Valid(DictationResult),
    /// The server reached `response.done`, so the socket stays synchronized and
    /// its items can still be deleted without aborting later segments.
    InvalidResponse(anyhow::Error),
}

pub(super) struct Connection {
    socket: WebSocketStream<MaybeTlsStream<TcpStream>>,
    instructions: String,
    short_instructions: Option<String>,
    response_id: Option<String>,
    segment: Option<Segment>,
    response_pending: Option<String>,
    pending_events: VecDeque<Value>,
    idle_deadline: Option<IdleDeadline>,
    #[cfg(feature = "diagnostic-logs")]
    diagnostic_model: String,
    #[cfg(feature = "diagnostic-logs")]
    diagnostic_key: Option<SecretValue>,
}

impl Connection {
    pub async fn connect(settings: &DictationConfig, key: Option<&str>) -> Result<Self> {
        settings.validate()?;
        let mut url = reqwest::Url::parse(&settings.url)?;
        url.query_pairs_mut().append_pair("model", &settings.model);
        let mut request = url.as_str().into_client_request()?;
        if let Some(key) = key.filter(|key| !key.is_empty()) {
            request.headers_mut().insert(
                "Authorization",
                format!("Bearer {key}")
                    .parse()
                    .context("invalid Realtime API key")?,
            );
        }
        let limits = WebSocketConfig::default()
            .max_message_size(Some(256 * 1024))
            .max_frame_size(Some(256 * 1024));
        let (socket, _) = timeout(
            Duration::from_secs(10),
            tokio_tungstenite::connect_async_with_config(request, Some(limits), true),
        )
        .await
        .context("Realtime connection timeout")?
        .map_err(|error| match error {
            tokio_tungstenite::tungstenite::Error::Http(response) => TranscribeError::Api {
                status: response.status().as_u16(),
                body: String::new(),
            },
            _ => TranscribeError::Network("Realtime WebSocket handshake failed".into()),
        })?;
        let mut connection = Self {
            socket,
            instructions: settings.prompt(),
            short_instructions: settings.short_prompt(),
            response_id: None,
            segment: None,
            response_pending: None,
            pending_events: VecDeque::new(),
            idle_deadline: None,
            #[cfg(feature = "diagnostic-logs")]
            diagnostic_model: settings.model.clone(),
            #[cfg(feature = "diagnostic-logs")]
            diagnostic_key: key.map(SecretValue::new),
        };
        timeout(Duration::from_secs(10), async {
            connection.wait_type("session.created").await?;
            connection.send(json!({"type":"session.update", "session":{
                "type":"realtime", "model":settings.model, "output_modalities":["text"],
                "instructions":connection.instructions, "max_output_tokens":4096,
                "audio":{"input":{"format":{"type":"audio/pcm","rate":24000},"turn_detection":null}}
            }})).await?;
            connection.wait_type("session.updated").await?;
            Ok::<_, anyhow::Error>(())
        })
        .await
        .context("Realtime session configuration timeout")??;
        Ok(connection)
    }

    async fn send(&mut self, event: Value) -> Result<()> {
        timeout(
            Duration::from_secs(10),
            self.socket.send(Message::text(event.to_string())),
        )
        .await
        .context("Realtime send timeout")??;
        Ok(())
    }

    async fn receive(&mut self) -> Result<Value> {
        if let Some(event) = self.pending_events.pop_front() {
            return Ok(event);
        }
        self.read_event().await
    }

    /// Keep control traffic flowing while waiting for the next microphone frame.
    /// Protocol events remain ordered for the response/commit consumer.
    pub async fn receive_while_recording(&mut self) -> Result<()> {
        let event = self.read_event().await?;
        ensure!(
            self.pending_events.len() < 32,
            "Realtime pending event capacity exceeded"
        );
        self.pending_events.push_back(event);
        Ok(())
    }

    async fn read_event(&mut self) -> Result<Value> {
        loop {
            match self
                .socket
                .next()
                .await
                .ok_or_else(|| TranscribeError::Network("Realtime connection closed".into()))??
            {
                Message::Text(text) => {
                    let event: Value =
                        serde_json::from_str(&text).context("invalid Realtime event JSON")?;
                    if event["type"] == "error" {
                        // Server messages may echo user audio/text or credentials. Log only a bounded code.
                        let code: String = event["error"]["code"]
                            .as_str()
                            .unwrap_or("unknown")
                            .chars()
                            .filter(|c| c.is_ascii_alphanumeric() || *c == '_')
                            .take(80)
                            .collect();
                        bail!(TranscribeError::Service(format!(
                            "Realtime server rejected an operation ({code}); check protocol compatibility"
                        )));
                    }
                    return Ok(event);
                }
                Message::Close(_) => bail!(TranscribeError::Network(
                    "Realtime connection closed".into()
                )),
                Message::Ping(_) => self.socket.flush().await?,
                Message::Pong(_) => {}
                _ => bail!("unsupported Realtime binary event"),
            }
        }
    }

    async fn wait_type(&mut self, kind: &str) -> Result<Value> {
        loop {
            let event = self.receive().await?;
            if event["type"] == kind {
                return Ok(event);
            }
        }
    }

    /// Polls idle sockets so closes/expiry are noticed before a subsequent recording.
    pub async fn idle(&mut self) -> Result<()> {
        self.idle_with(IDLE_PING_INTERVAL, IDLE_PONG_TIMEOUT).await
    }

    async fn idle_with(&mut self, ping_interval: Duration, pong_timeout: Duration) -> Result<()> {
        // A locally buffered VAD candidate interrupts this future on every frame.
        // Keep the active deadline on the socket until network activity or an upload.
        loop {
            let deadline = self
                .idle_deadline
                .get_or_insert_with(|| IdleDeadline::Ping(Instant::now() + ping_interval));
            match deadline {
                IdleDeadline::Ping(at) => {
                    if let Ok(result) = timeout_at(*at, self.read_idle_frame()).await {
                        result?;
                        self.idle_deadline = None;
                        continue;
                    }
                    self.idle_deadline = Some(IdleDeadline::Writing(IdlePing {
                        deadline: Instant::now() + pong_timeout,
                        queued: false,
                    }));
                }
                IdleDeadline::Writing(ping) => {
                    ping.send(&mut self.socket).await?;
                    self.idle_deadline = Some(IdleDeadline::Reply(Instant::now() + pong_timeout));
                }
                IdleDeadline::Reply(at) => {
                    timeout_at(*at, self.read_idle_frame())
                        .await
                        .context("Realtime idle pong timeout")??;
                    self.idle_deadline = None;
                }
            }
        }
    }

    async fn read_idle_frame(&mut self) -> Result<()> {
        if self.pending_events.pop_front().is_some() {
            return Ok(());
        }
        match self
            .socket
            .next()
            .await
            .ok_or_else(|| TranscribeError::Network("Realtime connection closed".into()))??
        {
            Message::Text(text) => {
                let event: Value =
                    serde_json::from_str(&text).context("invalid Realtime event JSON")?;
                if event["type"] == "error" {
                    let code: String = event["error"]["code"]
                        .as_str()
                        .unwrap_or("unknown")
                        .chars()
                        .filter(|c| c.is_ascii_alphanumeric() || *c == '_')
                        .take(80)
                        .collect();
                    bail!(
                        "Realtime server rejected an operation ({code}); check protocol compatibility"
                    );
                }
                Ok(())
            }
            Message::Close(_) => bail!(TranscribeError::Network(
                "Realtime connection closed".into()
            )),
            Message::Ping(_) => {
                self.socket.flush().await?;
                Ok(())
            }
            Message::Pong(_) => Ok(()),
            _ => bail!("unsupported Realtime binary event"),
        }
    }

    /// Local buffering alone does not start a segment on this connection.
    pub(super) fn has_segment(&self) -> bool {
        self.segment.is_some()
    }

    /// Declare the exact model prefix before uploading any part of this segment.
    pub async fn begin(&mut self, input: &PromptInput, correlation: &str) -> Result<()> {
        self.idle_deadline = None;
        ensure!(
            self.segment.is_none(),
            "previous Realtime segment has not been cleaned up"
        );
        self.segment = Some(Segment {
            correlation: correlation.to_owned(),
            prefix: Vec::with_capacity(2),
            audio: AudioState::Recording,
        });
        timeout(Duration::from_secs(10), async {
            // Declare in model order. Cancellation must only drain items already sent.
            for text in [
                input.stable.reference_text(),
                input.dynamic.reference_text(),
            ] {
                let event = json!({"type":"conversation.item.create", "item":{
                    "type":"message", "role":"user", "content":[{"type":"input_text", "text":text}]
                }});
                self.segment.as_mut().unwrap().prefix.push(TextItem {
                    text,
                    state: PrefixState::Pending { added_id: None },
                });
                self.send(event).await?;
                self.confirm_prefix().await?;
            }
            Ok::<_, anyhow::Error>(())
        })
        .await
        .context("Realtime prefix declaration timeout")?
    }

    /// Bind server-assigned IDs only after validating the complete echoed text item.
    /// The created event supports providers using the earlier single-ack protocol.
    async fn confirm_prefix(&mut self) -> Result<()> {
        while matches!(
            self.segment
                .as_ref()
                .and_then(|s| s.prefix.last())
                .map(|i| &i.state),
            Some(PrefixState::Pending { .. })
        ) {
            let event = self.receive().await?;
            let kind = event["type"].as_str().unwrap_or_default();
            if !matches!(
                kind,
                "conversation.item.added" | "conversation.item.done" | "conversation.item.created"
            ) {
                continue;
            }
            let item = &event["item"];
            if item["role"] != "user" {
                continue;
            }
            let segment = self.segment.as_mut().unwrap();
            let (current, previous) = segment.prefix.split_last_mut().unwrap();
            ensure!(
                item["type"] == "message"
                    && item["content"].as_array().is_some_and(|c| c.len() == 1)
                    && item["content"][0]["type"] == "input_text"
                    && item["content"][0]["text"] == current.text,
                "Realtime prefix acknowledgement differs from declared content"
            );
            let id = item["id"]
                .as_str()
                .filter(|id| !id.is_empty())
                .context("missing Realtime prefix item id")?
                .to_owned();
            ensure!(
                !previous
                    .iter()
                    .any(|item| matches!(&item.state, PrefixState::Ready(other) if other == &id)),
                "duplicate Realtime text item id"
            );
            let PrefixState::Pending { added_id } = &mut current.state else {
                unreachable!()
            };
            if kind == "conversation.item.added" {
                ensure!(added_id.is_none(), "duplicate Realtime prefix item");
                *added_id = Some(id);
            } else {
                ensure!(
                    item["status"] == "completed",
                    "Realtime prefix item is not completed"
                );
                ensure!(
                    added_id.as_ref() == Some(&id)
                        || (kind == "conversation.item.created" && added_id.is_none()),
                    "unexpected Realtime prefix completion"
                );
                current.state = PrefixState::Ready(id);
            }
        }
        Ok(())
    }

    pub async fn append(&mut self, pcm: &[i16]) -> Result<()> {
        ensure!(
            self.segment.as_ref().is_some_and(|s| s.prefix.len() == 2
                && s.prefix
                    .iter()
                    .all(|i| matches!(i.state, PrefixState::Ready(_)))
                && matches!(s.audio, AudioState::Recording)),
            "Realtime audio requires an acknowledged prefix"
        );
        for frame in pcm.chunks(4800) {
            let bytes: Vec<_> = frame.iter().flat_map(|s| s.to_le_bytes()).collect();
            self.send(json!({"type":"input_audio_buffer.append","audio":STANDARD.encode(bytes)}))
                .await?;
        }
        Ok(())
    }

    pub async fn clear(&mut self) -> Result<()> {
        timeout(Duration::from_secs(10), async {
            self.send(json!({"type":"input_audio_buffer.clear"}))
                .await?;
            self.wait_type("input_audio_buffer.cleared").await?;
            self.delete_segment().await?;
            Ok::<_, anyhow::Error>(())
        })
        .await
        .context("Realtime clear timeout")?
    }

    pub async fn cancel(&mut self) -> Result<()> {
        timeout(Duration::from_secs(10), async {
            self.confirm_prefix().await?;
            if self
                .segment
                .as_ref()
                .is_some_and(|s| matches!(s.audio, AudioState::Committing))
            {
                let event = self.wait_type("input_audio_buffer.committed").await?;
                self.segment.as_mut().unwrap().audio = AudioState::Committed(
                    event["item_id"]
                        .as_str()
                        .context("missing committed item")?
                        .to_owned(),
                );
            }
            if let Some(correlation) = self.response_pending.take() {
                let event = self.wait_type("response.created").await?;
                ensure!(
                    event["response"]["metadata"]["dictation_id"] == correlation,
                    "unexpected response during cancellation"
                );
                self.response_id = Some(
                    event["response"]["id"]
                        .as_str()
                        .context("missing response id")?
                        .to_owned(),
                );
            }
            if let Some(id) = self.response_id.take() {
                self.send(json!({"type":"response.cancel","response_id":id}))
                    .await?;
                loop {
                    let event = self.wait_type("response.done").await?;
                    if event["response"]["id"] == id {
                        #[cfg(feature = "diagnostic-logs")]
                        if let Some(segment) = &self.segment {
                            logging::model_event(
                                "realtime",
                                &segment.correlation,
                                "response.done",
                                json!({
                                    "id": id, "status": event["response"]["status"].as_str()
                                }),
                                self.diagnostic_key.as_ref().map(SecretValue::expose),
                            );
                        }
                        break;
                    }
                }
            }
            self.delete_segment().await?;
            self.clear().await
        })
        .await
        .context("Realtime cancellation timeout")?
    }

    /// Delete audio, history and vocabulary in reverse order, awaiting each acknowledgement.
    /// Callers retain validated text before awaiting this fallible cleanup.
    pub async fn delete_segment(&mut self) -> Result<()> {
        timeout(Duration::from_secs(10), async {
            let Some(segment) = &self.segment else {
                return Ok(());
            };
            ensure!(
                !segment
                    .prefix
                    .iter()
                    .any(|i| matches!(i.state, PrefixState::Pending { .. })),
                "cannot clean up an unacknowledged Realtime prefix"
            );
            ensure!(
                !matches!(segment.audio, AudioState::Committing),
                "cannot clean up an unacknowledged Realtime audio commit"
            );
            let audio = match &segment.audio {
                AudioState::Committed(id) => Some((id.clone(), false)),
                AudioState::Deleting(id) => Some((id.clone(), true)),
                _ => None,
            };
            if let Some((id, pending)) = audio {
                self.segment.as_mut().unwrap().audio = AudioState::Deleting(id.clone());
                self.delete_item(&id, pending).await?;
                self.segment.as_mut().unwrap().audio = AudioState::Deleted;
            }
            while let Some(item) = self.segment.as_mut().unwrap().prefix.last_mut() {
                let (id, pending) = match &item.state {
                    PrefixState::Ready(id) => (id.clone(), false),
                    PrefixState::Deleting(id) => (id.clone(), true),
                    PrefixState::Pending { .. } => unreachable!(),
                };
                item.state = PrefixState::Deleting(id.clone());
                self.delete_item(&id, pending).await?;
                self.segment.as_mut().unwrap().prefix.pop();
            }
            self.segment = None;
            Ok::<_, anyhow::Error>(())
        })
        .await
        .context("Realtime segment cleanup timeout")?
    }

    /// Resume an interrupted deletion by reading its acknowledgement, never resending its ID.
    async fn delete_item(&mut self, id: &str, pending: bool) -> Result<()> {
        if !pending {
            self.send(json!({"type":"conversation.item.delete","item_id":id}))
                .await?;
        }
        loop {
            let event = self.wait_type("conversation.item.deleted").await?;
            if event["item_id"] == id {
                return Ok(());
            }
        }
    }

    /// Return a validated response independently of item cleanup (see `delete_segment`).
    /// Model input is the accepted prefix, duration-filtered history, then this segment's audio.
    #[cfg(test)]
    pub async fn finish(
        &mut self,
        input: &PromptInput,
        correlation: &str,
        source_samples: usize,
    ) -> Result<DictationResult> {
        match self
            .finish_streaming_checked(input, correlation, source_samples, &mut |_| {})
            .await?
        {
            SegmentOutcome::Valid(result) => Ok(result),
            SegmentOutcome::InvalidResponse(error) => Err(error),
        }
    }

    /// Provisional decoded body text may differ from the authoritative completion.
    /// The observer cannot make a response deliverable before final validation.
    /// Distinguishes completed-response validation errors from transport desync so live
    /// multi-segment recordings can clean up and keep recognizing later segments.
    pub async fn finish_streaming_checked(
        &mut self,
        input: &PromptInput,
        correlation: &str,
        source_samples: usize,
        notify: &mut (dyn FnMut(&str) + Send),
    ) -> Result<SegmentOutcome> {
        timeout(
            RESPONSE_TIMEOUT,
            self.finish_inner(input, correlation, source_samples, notify),
        )
        .await
        .context("Realtime response timeout")?
    }

    async fn finish_inner(
        &mut self,
        input: &PromptInput,
        correlation: &str,
        source_samples: usize,
        notify: &mut (dyn FnMut(&str) + Send),
    ) -> Result<SegmentOutcome> {
        let segment = self
            .segment
            .as_mut()
            .context("no declared Realtime segment")?;
        ensure!(
            segment.correlation == correlation
                && segment.prefix.len() == 2
                && segment.prefix[0].text == input.stable.reference_text(),
            "Realtime response does not match the declared segment prefix"
        );
        let (PrefixState::Ready(prefix_id), PrefixState::Ready(_)) =
            (&segment.prefix[0].state, &segment.prefix[1].state)
        else {
            bail!("Realtime prefix has not been acknowledged");
        };
        let prefix_id = prefix_id.clone();
        ensure!(
            matches!(segment.audio, AudioState::Recording),
            "Realtime audio was already committed"
        );
        segment.audio = AudioState::Committing;
        self.send(json!({"type":"input_audio_buffer.commit"}))
            .await?;
        let committed = self.wait_type("input_audio_buffer.committed").await?;
        let audio_id = committed["item_id"]
            .as_str()
            .context("missing committed audio item")?
            .to_owned();
        self.segment.as_mut().unwrap().audio = AudioState::Committed(audio_id.clone());
        self.response_pending = Some(correlation.to_owned());
        // Use captured 24 kHz source duration, excluding protocol silence padding.
        // Explicit instructions override the speculative session default on short audio.
        // Keep history inline so expiry during capture can override the early snapshot.
        let instructions = if source_samples < 48_000 {
            self.short_instructions
                .as_ref()
                .unwrap_or(&self.instructions)
        } else {
            &self.instructions
        };
        let request = json!({"type":"response.create", "response":{
            "conversation":"none", "output_modalities":["text"], "instructions":instructions,
            "max_output_tokens":4096, "metadata":{"dictation_id":correlation},
            "input":[{"type":"item_reference","id":prefix_id},
                {"type":"message","role":"user","content":[{"type":"input_text",
                    "text":input.dynamic.reference_text()}]},
                {"type":"item_reference","id":audio_id}]
        }});
        #[cfg(feature = "diagnostic-logs")]
        logging::model_event(
            "realtime",
            correlation,
            "request",
            json!({
                "model": self.diagnostic_model, "stable_prefix": input.stable, "request": request
            }),
            self.diagnostic_key.as_ref().map(SecretValue::expose),
        );
        self.send(request).await?;
        let mut response_id = None;
        let mut seen = HashSet::new();
        let mut delta_bytes = 0;
        let mut stream = super::text_stream::TextStream::default();
        let mut done_text = None;
        let complete = loop {
            let event = self.receive().await?;
            if let Some(id) = event["event_id"].as_str() {
                ensure!(seen.len() < 20_000, "too many Realtime events");
                if !seen.insert(id.to_owned()) {
                    continue;
                }
            }
            match event["type"].as_str() {
                Some("response.created") => {
                    ensure!(
                        event["response"]["metadata"]["dictation_id"] == correlation,
                        "unexpected Realtime response correlation"
                    );
                    ensure!(
                        response_id.is_none(),
                        "duplicate Realtime response creation"
                    );
                    response_id = Some(
                        event["response"]["id"]
                            .as_str()
                            .context("missing response id")?
                            .to_owned(),
                    );
                    self.response_id.clone_from(&response_id);
                    self.response_pending = None;
                }
                Some("response.output_text.delta" | "response.output_text.done") => {
                    #[cfg(feature = "diagnostic-logs")]
                    if event["type"] == "response.output_text.done" {
                        logging::model_event(
                            "realtime",
                            correlation,
                            "output_text.done",
                            json!({
                                "response_id": event["response_id"].as_str(), "text": event["text"].as_str(),
                                "output_index": event["output_index"].as_u64(), "content_index": event["content_index"].as_u64()
                            }),
                            self.diagnostic_key.as_ref().map(SecretValue::expose),
                        );
                    }
                    ensure!(
                        response_id.as_deref() == event["response_id"].as_str()
                            && response_id.is_some(),
                        "unexpected Realtime text response"
                    );
                    ensure!(
                        event["output_index"] == 0 && event["content_index"] == 0,
                        "unexpected Realtime content part"
                    );
                    if event["type"] == "response.output_text.delta" {
                        ensure!(done_text.is_none(), "Realtime delta after text completion");
                        let delta = event["delta"].as_str().context("missing text delta")?;
                        delta_bytes += delta.len();
                        ensure!(delta_bytes <= 64 * 1024, "Realtime response too large");
                        if let Some(text) = stream.push(delta) {
                            notify(text);
                        }
                    } else {
                        let text = event["text"].as_str().context("missing final text")?;
                        ensure!(text.len() <= 64 * 1024, "Realtime response too large");
                        done_text = Some(text.to_owned());
                    }
                }
                Some("response.done") => {
                    #[cfg(feature = "diagnostic-logs")]
                    {
                        // A malformed completion may contain audio despite requesting text.
                        // Preserve final text/status without dumping arbitrary protocol fields.
                        let text: Vec<_> = event["response"]["output"]
                            .as_array()
                            .into_iter()
                            .flatten()
                            .flat_map(|item| item["content"].as_array().into_iter().flatten())
                            .filter(|part| part["type"] == "output_text")
                            .filter_map(|part| part["text"].as_str())
                            .collect();
                        logging::model_event(
                            "realtime",
                            correlation,
                            "response.done",
                            json!({
                                "id": event["response"]["id"].as_str(), "status": event["response"]["status"].as_str(), "output_text": text
                            }),
                            self.diagnostic_key.as_ref().map(SecretValue::expose),
                        );
                    }
                    ensure!(
                        response_id.is_some()
                            && response_id.as_deref() == event["response"]["id"].as_str(),
                        "unexpected Realtime completion"
                    );
                    self.response_id = None;
                    let validated = (|| -> Result<DictationResult> {
                        ensure!(
                            event["response"]["status"] == "completed",
                            "Realtime response failed, cancelled or truncated"
                        );
                        let output = event["response"]["output"]
                            .as_array()
                            .context("missing response output")?;
                        ensure!(output.len() == 1, "expected one dictation output");
                        let content = output[0]["content"]
                            .as_array()
                            .context("missing output content")?;
                        ensure!(
                            content.len() == 1 && content[0]["type"] == "output_text",
                            "expected one text part"
                        );
                        let text = content[0]["text"]
                            .as_str()
                            .context("missing completed text")?;
                        ensure!(
                            done_text.as_deref() == Some(text),
                            "Realtime completion/text mismatch"
                        );
                        DictationResult::parse(text)
                    })();
                    break match validated {
                        Ok(result) => SegmentOutcome::Valid(result),
                        Err(error) => SegmentOutcome::InvalidResponse(error),
                    };
                }
                _ => {}
            }
        };
        Ok(complete)
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod prefix_tests;
