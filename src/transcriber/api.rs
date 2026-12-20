use crate::audio::{WavChunk, prepare_for_transcription};
use crate::core::config::{ApiAuth, ConfigDocument, fields};
#[cfg(feature = "diagnostic-logs")]
use crate::core::logging;
use crate::transcriber::TranscribeError;
use anyhow::Context;
use std::io::Cursor;
use std::time::Duration;
use tracing::{info, instrument, warn};

/// Two attempts plus the retry backoff stay below the 30-second session budget.
const STT_REQUEST_TIMEOUT: Duration = Duration::from_secs(12);
const STT_MAX_RETRIES: u32 = 1;

pub trait Transcriber: Send + Sync {
    fn transcribe(&self, chunk: &WavChunk) -> Result<String, TranscribeError>;

    fn transcribe_observed(
        &self,
        chunk: &WavChunk,
        _submitted: &dyn Fn(WavChunk),
    ) -> Result<String, TranscribeError> {
        self.transcribe(chunk)
    }
}

#[cfg(test)]
pub struct MockTranscriber;

#[cfg(test)]
impl Transcriber for MockTranscriber {
    #[instrument(name = "mock_stt", skip(self, _chunk))]
    fn transcribe(&self, _chunk: &WavChunk) -> Result<String, TranscribeError> {
        info!("Starting transcription");
        let text = "This is mock transcribed text".to_string();
        info!(chars = text.chars().count(), "Transcription complete");
        Ok(text)
    }
}

#[derive(Debug)]
pub struct TranscriberConfig {
    endpoint: reqwest::Url,
    auth: ApiAuth,
    model: String,
    language: Option<String>,
    prompt: Option<String>,
    temperature: f32,
}

#[derive(Debug, Clone, PartialEq)]
pub struct TranscriberMetadata {
    pub endpoint: String,
    pub model: String,
    pub language: Option<String>,
    pub prompt: Option<String>,
    pub temperature: f32,
}

impl TranscriberConfig {
    /// Builds STT settings from the requested fields, parsing the endpoint into a URL.
    pub(crate) fn from_config(document: &ConfigDocument) -> anyhow::Result<Self> {
        document.select(
            (
                fields::ApiTranscriptionUrl,
                fields::ApiTranscriptionKey,
                fields::ApiTranscriptionModel,
                fields::TranscriptionLanguage,
                fields::TranscriptionPrompt,
                fields::TranscriptionTemperature,
            ),
            |(endpoint, key, model, language, prompt, temperature)| {
                Ok(Self {
                    endpoint: reqwest::Url::parse(&endpoint)
                        .context("invalid inference.api.transcription.api_url")?,
                    auth: key.auth,
                    model,
                    language,
                    prompt,
                    temperature,
                })
            },
        )
    }

    pub fn metadata(&self) -> TranscriberMetadata {
        let mut endpoint = self.endpoint.clone();
        let _ = endpoint.set_username("");
        let _ = endpoint.set_password(None);
        endpoint.set_query(None);
        endpoint.set_fragment(None);
        TranscriberMetadata {
            endpoint: endpoint.to_string(),
            model: self.model.clone(),
            language: self.language.clone(),
            prompt: self.prompt.clone(),
            temperature: self.temperature,
        }
    }
}

fn request_error(error: reqwest::Error) -> TranscribeError {
    if error.is_timeout() {
        TranscribeError::Timeout
    } else {
        TranscribeError::Network(error.without_url().to_string())
    }
}

/// Generic HTTP-based transcriber compatible with OpenAI-style multipart audio endpoints.
///
/// Initialized from config via `api_key`, `transcription_api_url`, and `model`.
/// No provider name is hardcoded — the caller supplies all connection details through config.
///
/// Each call uploads one already-encoded in-memory WAV chunk. Chunk production and ordered
/// result merging belong to the recording and offline-conversion workflows.
pub struct ApiTranscriber {
    auth: ApiAuth,
    api_url: reqwest::Url,
    model: String,
    language: Option<String>,
    prompt: Option<String>,
    temperature: f32,
    /// Shared HTTP client (connection reuse + request timeout).
    client: reqwest::blocking::Client,
}

impl ApiTranscriber {
    pub fn new(config: TranscriberConfig) -> Result<Self, reqwest::Error> {
        let endpoint = config.metadata().endpoint;
        let transcriber = Self {
            auth: config.auth,
            api_url: config.endpoint,
            model: config.model,
            language: config.language,
            prompt: config.prompt,
            temperature: config.temperature,
            client: reqwest::blocking::Client::builder()
                .timeout(STT_REQUEST_TIMEOUT)
                .build()?,
        };
        info!(
            model = %transcriber.model,
            api_url = %endpoint,
            language = transcriber.language.as_deref().unwrap_or("auto"),
            max_retries = STT_MAX_RETRIES,
            "Using API transcriber for speech recognition"
        );
        Ok(transcriber)
    }

    /// Upload one complete in-memory WAV payload and return its transcription text.
    fn upload_chunk(&self, chunk: &WavChunk) -> Result<String, TranscribeError> {
        let part = reqwest::blocking::multipart::Part::reader_with_length(
            Cursor::new(chunk.shared_bytes()),
            chunk.len() as u64,
        )
        .file_name("audio.wav")
        .mime_str("audio/wav")
        .map_err(|e| TranscribeError::Network(e.to_string()))?;

        let mut form = reqwest::blocking::multipart::Form::new()
            .text("model", self.model.clone())
            .text("temperature", self.temperature.to_string())
            .text("response_format", "verbose_json")
            .part("file", part);

        if let Some(lang) = &self.language {
            form = form.text("language", lang.clone());
        }
        if let Some(prompt) = &self.prompt {
            form = form.text("prompt", prompt.clone());
        }

        #[cfg(feature = "diagnostic-logs")]
        let diagnostic_key = match &self.auth {
            ApiAuth::Bearer(secret) => Some(secret.expose()),
            ApiAuth::None => None,
        };
        #[cfg(feature = "diagnostic-logs")]
        let diagnostic_id = {
            let id = logging::next_request_id();
            logging::model_event(
                "stt",
                id,
                "request",
                serde_json::json!({
                    "model": self.model, "language": self.language, "prompt": self.prompt,
                    "temperature": self.temperature.to_string(), "response_format": "verbose_json",
                    "audio_bytes": chunk.len()
                }),
                diagnostic_key,
            );
            id
        };
        let mut request = self.client.post(self.api_url.clone()).multipart(form);
        if let ApiAuth::Bearer(secret) = &self.auth {
            request = request.bearer_auth(secret.expose());
        }
        let response = request.send().map_err(request_error)?;

        let status = response.status();
        let body = response.text().map_err(request_error)?;

        #[cfg(feature = "diagnostic-logs")]
        logging::model_event(
            "stt",
            diagnostic_id,
            "response",
            serde_json::json!({
                "status": status.as_u16(), "body": body
            }),
            diagnostic_key,
        );
        if !status.is_success() {
            return Err(TranscribeError::Api {
                status: status.as_u16(),
                body,
            });
        }

        let json: serde_json::Value = serde_json::from_str(&body)
            .map_err(|e| TranscribeError::InvalidResponse(format!("invalid JSON response: {e}")))?;
        let text = json["text"]
            .as_str()
            .ok_or_else(|| {
                TranscribeError::InvalidResponse("text field not found in response".to_string())
            })?
            .trim()
            .to_string();

        Ok(text)
    }

    /// Return true if an HTTP status code is retryable (5xx server errors).
    fn is_retryable_status(status: u16) -> bool {
        status >= 500
    }

    /// Upload a chunk with exponential-backoff retry.
    ///
    /// Retries on: network/connection errors, HTTP 5xx.
    /// Does NOT retry: HTTP 4xx (client errors — retrying is futile).
    fn upload_chunk_with_retry(&self, chunk: &WavChunk) -> Result<String, TranscribeError> {
        self.upload_with_wait(chunk, std::thread::sleep)
    }

    fn upload_with_wait(
        &self,
        chunk: &WavChunk,
        wait: impl Fn(Duration),
    ) -> Result<String, TranscribeError> {
        let mut last_error = TranscribeError::Network("upload not attempted".to_string());

        for attempt in 0..=STT_MAX_RETRIES {
            if attempt > 0 {
                let wait_secs = std::cmp::min(1u64 << (attempt - 1), 16);
                warn!(
                    attempt = attempt,
                    wait_secs = wait_secs,
                    "Retrying chunk upload"
                );
                wait(Duration::from_secs(wait_secs));
            }

            info!(attempt = attempt, "Uploading chunk");

            match self.upload_chunk(chunk) {
                Ok(text) => return Ok(text),
                // Client errors (4xx) are not transient — retrying is futile.
                Err(e @ TranscribeError::Api { status, .. })
                    if !Self::is_retryable_status(status) =>
                {
                    return Err(e);
                }
                Err(e) => {
                    warn!(
                        attempt = attempt,
                        error = %e,
                        "Chunk upload failed"
                    );
                    last_error = e;
                }
            }
        }

        warn!(
            attempts = STT_MAX_RETRIES + 1,
            error = %last_error,
            "Chunk upload failed after all retries"
        );
        Err(last_error)
    }
}

impl Transcriber for ApiTranscriber {
    fn transcribe(&self, chunk: &WavChunk) -> Result<String, TranscribeError> {
        self.transcribe_observed(chunk, &|_| {})
    }

    #[instrument(name = "api_stt", skip_all, fields(bytes = chunk.len()))]
    fn transcribe_observed(
        &self,
        chunk: &WavChunk,
        submitted: &dyn Fn(WavChunk),
    ) -> Result<String, TranscribeError> {
        info!("Starting transcription");
        let Some(prepared) = prepare_for_transcription(chunk)
            .map_err(|error| TranscribeError::Internal(error.to_string()))?
        else {
            return Ok(String::new());
        };
        let text = self.upload_chunk_with_retry(&prepared)?;
        submitted(prepared);
        info!(chars = text.chars().count(), "Transcription complete");
        Ok(text)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::chunk::encode_i16_wav;
    use crate::core::config::{ApiAuth, SecretValue};

    fn test_config(endpoint: &str) -> TranscriberConfig {
        test_config_with_auth(endpoint, ApiAuth::Bearer(SecretValue::new("test_key")))
    }

    fn test_config_with_auth(endpoint: &str, auth: ApiAuth) -> TranscriberConfig {
        let transcription = ConfigDocument::default().transcription;
        TranscriberConfig {
            endpoint: reqwest::Url::parse(endpoint).unwrap(),
            auth,
            model: "whisper-large-v3-turbo".to_string(),
            language: transcription.language,
            prompt: transcription.prompt,
            temperature: transcription.temperature,
        }
    }

    #[test]
    fn metadata_omits_endpoint_credentials_and_query_parameters() {
        let config = test_config(
            "https://user:password@api.example.test/v1/audio/transcriptions?token=secret#fragment",
        );

        let metadata = config.metadata();

        assert_eq!(
            metadata.endpoint,
            "https://api.example.test/v1/audio/transcriptions"
        );
        assert_eq!(metadata.model, "whisper-large-v3-turbo");
        assert_eq!(metadata.language.as_deref(), Some("zh"));
        assert_eq!(metadata.temperature, 0.0);
        assert!(metadata.prompt.is_some());
    }

    // --- structured error tests against a local HTTP stub ---

    use std::cell::RefCell;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;
    use std::sync::mpsc;

    fn spawn_request_sequence(statuses: &[&str], body: &str) -> (u16, mpsc::Receiver<Vec<u8>>) {
        spawn_response_sequence(
            statuses
                .iter()
                .map(|status| {
                    format!(
                        "HTTP/1.1 {status}\r\ncontent-length: {}\r\ncontent-type: application/json\r\nconnection: close\r\n\r\n{body}",
                        body.len()
                    )
                })
                .collect(),
        )
    }

    fn spawn_response_sequence(responses: Vec<String>) -> (u16, mpsc::Receiver<Vec<u8>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let (sender, receiver) = mpsc::channel();
        std::thread::spawn(move || {
            for response in responses {
                let (mut stream, _) = listener.accept().unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                let mut reader = BufReader::new(&mut stream);
                let mut request = Vec::new();
                let mut length = None;
                loop {
                    let mut line = String::new();
                    assert_ne!(reader.read_line(&mut line).unwrap(), 0);
                    request.extend_from_slice(line.as_bytes());
                    if line == "\r\n" {
                        break;
                    }
                    if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                        length = Some(value.trim().parse::<usize>().unwrap());
                    }
                }
                let body_start = request.len();
                request.resize(body_start + length.unwrap(), 0);
                reader.read_exact(&mut request[body_start..]).unwrap();
                sender.send(request).unwrap();
                stream.write_all(response.as_bytes()).unwrap();
            }
        });
        (port, receiver)
    }

    fn transcriber_for_port(port: u16) -> ApiTranscriber {
        let config = test_config(&format!("http://127.0.0.1:{port}/v1/audio/transcriptions"));
        ApiTranscriber::new(config).unwrap()
    }

    fn test_chunk() -> WavChunk {
        WavChunk::from_encoded_bytes(b"fake wav bytes".to_vec())
    }

    fn audible_chunk() -> WavChunk {
        WavChunk::from_encoded_bytes(
            include_bytes!("../../tests/fixtures/audio/speech.wav").to_vec(),
        )
    }

    #[test]
    fn only_confirmed_speech_can_start_an_http_request() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let transcriber = transcriber_for_port(listener.local_addr().unwrap().port());
        // A key-up click used to bypass VAD below 32 ms. At 48 kHz even
        // 1,535 samples round up to a full frame during resampling.
        for (level, samples) in [
            (0, 480),
            (1_000, 480),
            (1_000, 1_535),
            (1_000, 1_536),
            (200, 48_000),
        ] {
            let chunk = encode_i16_wav(&vec![level; samples], 48_000).unwrap();
            assert_eq!(transcriber.transcribe(&chunk).unwrap(), "");
        }
        // Decode and inference errors must surface locally, unlike silence.
        for chunk in [test_chunk(), encode_i16_wav(&[1_000; 80], 4_000).unwrap()] {
            assert!(matches!(
                transcriber.transcribe(&chunk),
                Err(TranscribeError::Internal(_))
            ));
        }
        assert!(matches!(listener.accept(), Err(error)
            if error.kind() == std::io::ErrorKind::WouldBlock));
    }

    #[test]
    fn retries_reuse_identical_prepared_audio() {
        #[cfg(feature = "diagnostic-logs")]
        let (log, dispatch) = logging::test_support::capture();
        #[cfg(feature = "diagnostic-logs")]
        let _guard = tracing::dispatcher::set_default(&dispatch);
        let prepared = prepare_for_transcription(&audible_chunk())
            .unwrap()
            .unwrap();
        let (port, requests) =
            spawn_request_sequence(&["503 Service Unavailable", "200 OK"], r#"{"text":"ok"}"#);
        let transcriber = transcriber_for_port(port);
        assert_eq!(
            transcriber.upload_with_wait(&prepared, |_| {}).unwrap(),
            "ok"
        );
        for _ in 0..2 {
            let request = requests.recv_timeout(Duration::from_secs(2)).unwrap();
            assert!(
                request
                    .windows(prepared.len())
                    .any(|bytes| bytes == prepared.bytes())
            );
        }
        #[cfg(feature = "diagnostic-logs")]
        assert!(log.as_file().metadata().unwrap().len() > 0);
    }

    #[test]
    fn quiet_speech_upload_is_adjusted_without_trimming_source() {
        let original = audible_chunk();
        let mut reader = hound::WavReader::new(Cursor::new(original.shared_bytes())).unwrap();
        let samples: Vec<_> = reader.samples::<i16>().map(|s| s.unwrap() / 4).collect();
        let quiet = encode_i16_wav(&samples, 16_000).unwrap();
        let source = quiet.shared_bytes();
        let (port, request) = spawn_request_sequence(&["200 OK"], r#"{"text":" ok "}"#);
        let transcriber = transcriber_for_port(port);
        #[cfg(not(feature = "diagnostic-logs"))]
        assert_eq!(transcriber.transcribe(&quiet).unwrap(), "ok");
        #[cfg(feature = "diagnostic-logs")]
        let (sample, read) = crate::training::fixture();
        #[cfg(feature = "diagnostic-logs")]
        {
            let submit = |wav| sample.http(0, wav);
            let silent = encode_i16_wav(&[0; 1600], 16000).unwrap();
            assert_eq!(
                transcriber.transcribe_observed(&silent, &submit).unwrap(),
                ""
            );
            assert_eq!(
                transcriber.transcribe_observed(&quiet, &submit).unwrap(),
                "ok"
            );
            sample.confirm("ok", "edited");
        }
        let request = request.recv_timeout(Duration::from_secs(2)).unwrap();
        let start = request.windows(4).position(|b| b == b"RIFF").unwrap();
        assert!(String::from_utf8_lossy(&request[..start]).contains("filename=\"audio.wav\""));
        let prepared = prepare_for_transcription(&quiet).unwrap().unwrap();
        let wav = &request[start..start + prepared.len()];
        #[cfg(feature = "diagnostic-logs")]
        assert_eq!(read("ok", "edited"), wav);
        assert_eq!(wav, prepared.bytes());
        let mut reader = hound::WavReader::new(Cursor::new(wav)).unwrap();
        let uploaded: Vec<_> = reader.samples::<i16>().map(Result::unwrap).collect();
        assert_eq!(uploaded.len(), samples.len());
        let power = |samples: &[i16]| samples.iter().map(|s| f64::from(*s).powi(2)).sum::<f64>();
        assert!(power(&uploaded) > power(&samples));
        assert_eq!(source, quiet.shared_bytes());
    }

    fn assert_network_error_omits_request_url(response: &str) {
        let (port, requests) = spawn_response_sequence(vec![response.to_string()]);
        let endpoint = format!(
            "http://url-user:url-password@127.0.0.1:{port}/v1/audio/transcriptions?token=url-token#url-fragment"
        );
        let transcriber = ApiTranscriber::new(test_config(&endpoint)).unwrap();

        let error = transcriber.upload_chunk(&test_chunk()).unwrap_err();

        requests.recv_timeout(Duration::from_secs(2)).unwrap();
        let TranscribeError::Network(message) = &error else {
            panic!("expected network error, got {error:?}");
        };
        assert!(
            !message.is_empty(),
            "the failure reason must remain available"
        );
        let diagnostics = format!("{error}\n{error:?}");
        for private in [
            "http://",
            "/v1/audio/transcriptions",
            "url-user",
            "url-password",
            "url-token",
            "url-fragment",
        ] {
            assert!(
                !diagnostics.contains(private),
                "leaked {private}: {diagnostics}"
            );
        }
    }

    #[test]
    fn send_error_omits_request_url() {
        // A provider that disconnects before headers makes reqwest's send fail.
        assert_network_error_omits_request_url("");
    }

    #[test]
    fn truncated_response_error_omits_request_url() {
        // A connection lost after headers fails while reading the response body instead.
        assert_network_error_omits_request_url(
            "HTTP/1.1 200 OK\r\ncontent-length: 128\r\nconnection: close\r\n\r\n{\"text\":",
        );
    }

    #[test]
    fn authorization_header_matches_typed_auth_mode() {
        for (auth, expected_header) in [
            (ApiAuth::None, None),
            (
                ApiAuth::Bearer(SecretValue::new("header-token")),
                Some("authorization: bearer header-token"),
            ),
        ] {
            let (port, request) = spawn_request_sequence(&["200 OK"], r#"{"text":"ok"}"#);
            let config = test_config_with_auth(
                &format!(
                    "http://127.0.0.1:{port}/v1/audio/transcriptions?token=request-token&region=local#request-fragment"
                ),
                auth,
            );
            let transcriber = ApiTranscriber::new(config).unwrap();
            let chunk = test_chunk();

            assert_eq!(transcriber.upload_chunk(&chunk).unwrap(), "ok");
            let request = request.recv().unwrap();
            let headers = String::from_utf8_lossy(&request)
                .split("\r\n\r\n")
                .next()
                .unwrap_or_default()
                .to_ascii_lowercase();
            assert!(headers.starts_with(
                "post /v1/audio/transcriptions?token=request-token&region=local http/1.1\r\n"
            ));
            match expected_header {
                Some(expected) => assert!(headers.contains(expected)),
                None => assert!(!headers.contains("authorization:")),
            }
        }
    }

    #[test]
    fn test_client_error_is_structured_and_not_retried() {
        let (port, requests) =
            spawn_request_sequence(&["400 Bad Request"], r#"{"error":"bad model"}"#);
        let t = transcriber_for_port(port);
        let chunk = test_chunk();
        let waits = RefCell::new(Vec::new());
        let result = t.upload_with_wait(&chunk, |wait| waits.borrow_mut().push(wait));

        match result {
            Err(TranscribeError::Api { status: 400, body }) => {
                assert!(body.contains("bad model"));
            }
            other => panic!("expected structured 400 error, got {:?}", other),
        }
        assert!(waits.into_inner().is_empty());
        assert_eq!(requests.try_iter().count(), 1);
    }

    #[test]
    fn test_server_error_is_retried_and_kept_structured() {
        let (port, requests) =
            spawn_request_sequence(&["503 Service Unavailable"; 2], r#"{"error":"busy"}"#);
        let t = transcriber_for_port(port);
        let chunk = test_chunk();
        let waits = RefCell::new(Vec::new());
        let result = t.upload_with_wait(&chunk, |wait| waits.borrow_mut().push(wait));

        assert!(matches!(
            result,
            Err(TranscribeError::Api { status: 503, .. })
        ));
        assert_eq!(waits.into_inner(), [Duration::from_secs(1)]);
        assert_eq!(requests.try_iter().count(), 2);
    }

    #[test]
    fn config_request_ignores_unrelated_hotkey_and_post_process_settings() {
        struct SttSecrets;
        impl crate::core::config::SecretSource for SttSecrets {
            fn get(&self, name: &str) -> Option<String> {
                assert_eq!(name, "TRANSCRIPTION_API_KEY");
                None
            }
        }
        let mut document = crate::core::config::ConfigDocument::new(SttSecrets);
        document.input.hold_hotkey = "not a hotkey".to_string();
        document.post_process.enabled = true;
        document.inference.api.post_process.api_url = Some("not a URL".to_string());
        document.transcription.language = Some("zh".to_string());
        // Raw STT capture must work even when unrelated desktop/cleanup settings are invalid.
        let config = TranscriberConfig::from_config(&document).unwrap();
        assert_eq!(config.metadata().language.as_deref(), Some("zh"));
    }
}
