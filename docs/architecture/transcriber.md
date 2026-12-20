# Transcriber Module Architecture

## Purpose

This document describes the HTTP STT path. The optional generic Realtime path, including
context and memory, is documented in [Realtime dictation](dictation.md).

The transcriber consumes exactly one in-memory WAV chunk and returns one transcription result. It
does not open local files, split audio, assign chunk indexes, or merge results.

## Interface

```rust
pub trait Transcriber: Send + Sync {
    fn transcribe(&self, chunk: &WavChunk) -> Result<String, TranscribeError>;
}
```

`AudioRecorder` supplies desktop chunks to `SessionOrchestrator`, which merges results in
source order. Offline conversion reads fixed chunks through `WavChunkReader` and uses
`text::merge_texts`. Ordinary [prompt-lab evaluation](prompt-lab.md#scoring-snapshot-and-execution)
replays WAVs through the desktop pipeline, including configured post-processing.

## `ApiTranscriber`

`ApiTranscriber` is compatible with OpenAI-style multipart transcription endpoints. Construction
consumes endpoint, authentication, model, language, prompt, and temperature. Retry policy is owned
by the module; chunk duration and size limits are owned by the audio producer.

`TranscriberConfig::from_config` selects these fields and parses the endpoint into a URL.
There is no separate validation pass: HTTP protocol and empty-model errors are reported by
the request layer, while URL parse failures are returned immediately from construction.

Prompt-lab applies prompt candidates to an isolated configuration before constructing the
transcriber. `TranscriberConfig::metadata()` returns the endpoint, model, language, prompt
and temperature for reports. It strips endpoint userinfo, query and fragment and omits
authentication credentials.

Initialization diagnostics reuse that sanitized endpoint. Send and response-body network errors
remove reqwest's attached URL before formatting; requests still use the original endpoint and
authentication. Provider status/body errors remain available without attempting to redact arbitrary
response content. The process tracing subscriber writes diagnostics to stderr, not command stdout.

Each request builds a multipart form containing `model`, `temperature`,
`response_format=verbose_json`, optional `language` and `prompt`, plus an `audio.wav` file part.
Each retry opens a new `Cursor<Arc<[u8]>>` over the same prepared bytes.

## Speech detection before upload

`ApiTranscriber::transcribe` calls [`prepare_for_transcription`](audio.md#speech-detection-and-upload-loudness)
once per chunk, before constructing a request. Even a tail shorter than one VAD frame
needs a positive speech decision.

| Local result | HTTP behavior |
| --- | --- |
| Silence or no speech detected | Return `Ok("")` without sending a request. Ordered merging skips the empty result. |
| WAV decoding, validation or final speech detection failed | Return `TranscribeError::Internal` before any request or retry. |
| Speech detected | Upload the prepared WAV. If loudness adjustment alone fails, log a warning and upload the original WAV. |

Desktop dictation, HTTP file conversion and HTTP prompt-lab runs share this check.

## Retry Budget

- 4xx responses fail immediately.
- 5xx responses, network failures, timeouts and response parsing errors retry once.
- Each attempt has a 12-second timeout. With a one-second backoff, two attempts can
  take about 25 seconds. The desktop worker has a separate 30-second budget for
  all pending chunks after input closes.

`TranscribeError` distinguishes local processing errors, API errors, network failures,
timeouts and invalid responses.

## Test Double

`MockTranscriber` implements the same `&WavChunk` interface and returns fixed text without network
access. It is compiled only for tests.

## Dependencies

| Crate | Usage |
|---|---|
| `reqwest` | Blocking HTTP client and streaming multipart body |
| `serde_json` | Transcription response parsing |

## Diagnostic training samples

The HTTP worker observes the immutable prepared WAV after successful upload, once across retries. Only diagnostic desktop sessions route this payload and its source index to the training archive. Silent chunks produce no callback.
