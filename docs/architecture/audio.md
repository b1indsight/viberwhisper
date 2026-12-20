# Audio Module Architecture

## Purpose

The audio module produces complete, independently decodable WAV chunks in memory. Microphone
capture and local WAV files are two producers of the same `WavChunk` payload; neither producer
writes intermediate chunk files.

## Module Layout

```text
src/audio/
  chunk.rs     — WavChunk, ChunkError, WAV encoding, and shared capacity calculation
  recorder.rs  — cpal microphone capture and live WavChunk production
  signal.rs    — compact normalized RMS-window check for effectively silent chunks
  preprocess.rs — shared upload preparation and validated WAV decoding
  vad.rs       — shared Silero inference, whole-chunk gate and recording-scoped streaming state
  segment.rs   — sample-exact pause/limit/stop boundaries for desktop recognition
  loudness.rs  — bounded constant-gain adjustment with peak protection
  wav_file.rs  — streaming local-WAV reader and fallible chunk iterator
```

## `WavChunk`

`WavChunk` owns an `Arc<[u8]>` containing one complete WAV payload. It deliberately contains no
path, session id, index, retry policy, or transcription state. Clones share the immutable bytes,
which lets retries create fresh multipart readers without copying the payload.
An internal optional speech result belongs to those bytes: pause-aware producers attach completed
streaming/tail evidence; file and fixed-boundary producers leave it unknown. It is never written
into WAVs or prompt-lab archives. Failed encoding retains both the pending cut and its evidence.
Live and offline WAV encoders reserve output capacity from the encoded header and sample count,
using checked arithmetic before allocating the byte buffer.

## Audible-Window Classification

`contains_audible_window` scans the WAV in 50 ms RMS windows. It normalizes integer samples
by bit depth and treats floating-point samples as full scale. Windows include all channels
for the same time span. The first window above −50 dBFS passes the energy check.

For a closed segment, the scan includes the final partial window. Before a live Realtime
upload, `has_full_audible_window` checks only complete windows because later samples can
lower a partial window's RMS. An audible segment still needs a positive speech decision.

Inconclusive measurements, such as non-finite samples, pass to WAV validation. A decode
error propagates to the caller. Neither case authorizes upload on its own.

## Speech Detection and Upload Loudness

HTTP calls `prepare_for_transcription` on a closed segment before entering the retry loop.
It checks energy, validates the WAV, checks for speech, then adjusts loudness. The prepared
audio retains every frame, channel and pause. Source WAVs and prompt-lab archives stay unchanged.
[Realtime](dictation.md#audio-and-lifecycle) can begin streaming once the current segment has
both audible audio and one second of detected speech. It uses the same final checks for segments still
buffered at a cut or stop.

Silero VAD v6.2 runs locally using CPU-only ONNX Runtime 1.20.0, statically linked
through pinned ort/ort-sys rc.9. The model is embedded in the binary. A process-wide
mutex serializes inference; recurrent state and context reset for every channel
and chunk in the whole-chunk gate. Streaming analysis owns separate per-recording state;
interleaved batch calls cannot reset it. Channels are analyzed separately to avoid phase cancellation. Rubato
performs anti-aliased conversion to 16 kHz for analysis only, compensating delay
and flushing its tail. Whole-chunk inference supports input rates of 8–192 kHz.

Any 512-sample frame scoring at least 0.2 accepts the entire chunk. A trailing frame
is zero-padded only for inference, including when the entire input is shorter than 32 ms.
Both HTTP and Realtime require positive speech evidence before uploading any part of a segment.
Silence and negative predictions finish quietly. If decoding or final inference fails, the
segment stays local and the caller receives an error. If HTTP gain adjustment fails after a
positive result, the original bytes remain eligible for upload. There is no first-launch
model/runtime download.

After energy and WAV validation, the worker reuses a cached speech decision when available.
HTTP can skip tail inference after detecting speech. Realtime also measures speech duration
to select history, so even after detecting speech it checks unfinished analysis samples
on copied recurrent state, including the endpoint step and resampler residual.
The FFT resampler rebuilds overlap from its last input block; preview padding never enters the
live detector or source PCM. Scores carry source intervals, so delayed evidence from a previous
segment cannot accept the next one. An uncertain cross-boundary positive, unavailable detector or
failed preview falls back to the existing whole-chunk gate. Fixed/offline inputs do the same.

Loudness uses RMS of energy-active 50 ms windows, excluding long silent pauses.
Target RMS is -20 dBFS, boost is capped at +12 dB, and sample peaks at -1 dBFS.
One gain applies to all samples/channels. Already-loud audio is attenuated only for
peak protection; unchanged audio reuses its original bytes. Changed WAVs preserve
sample rate, format, bit depth and frame count and remain within the upload limit.
Every network retry receives the same prepared bytes.

This does not repair capture clipping or remove noise. Background conversation
may pass VAD; quiet speech below the original -50 dBFS gate is still skipped. The
fixed VAD threshold favors speech retention, but can still reject speech. Verify
on representative recordings; loudness and model smoke tests do not establish an
improvement in word/character error rates. See `assets/vad/README.md` for model
provenance, checksum, runtime compatibility and distributed licenses.

## Chunk Capacity

Production uses one module-owned policy for both live recording and offline conversion: a chunk is
limited to 30 seconds or 23 MiB, whichever produces fewer complete frames. These safety values are
not persisted configuration.

`max_frames_per_chunk(output_spec)` is the only duration/size
conversion. It works in complete audio frames and accounts for channel count, sample width, and
the 44-byte or 68-byte header that `hound` emits for the output spec. It owns the fixed policy;
configuration and application callers do not carry limit fields or arguments.

- `Ok(0)`: the size limit can hold no more than 0.5 seconds; the producer emits no
  chunk and therefore makes no STT request.
- `Ok(frames)` with a positive count: producers slice at the smaller duration/size capacity.

Recording and offline reader capacities are plain integers. There is no unlimited mode;
short recordings and the final tail of longer files use their remaining frames.

## Desktop Pause Boundaries

The HTTP recorder and Realtime worker use `Segmenter` in `PauseAware` mode. After speech
is detected, a pause cut requires both two seconds of source audio in the current segment
and 25 consecutive low-probability frames (800 ms). The segmenter checks both conditions
at each analysis step. Renewed speech resets the quiet counter. A pause can split a
sentence, but silence alone cannot trigger a pause cut.

`StreamingVad` analyzes an i16/32768-normalized 16 kHz copy using the existing model. A recording
owns its resampler, partial frame, context and recurrent state across packets and cuts. The shared
`PcmResampler` takes explicit input/output rates; Realtime output remains 24 kHz. Only model
inference holds the shared lock, never resampling, source-buffer assembly or network waits.

Source PCM advances in approximately 20 ms steps. The segmenter retains partial steps
across packets and cuts at the current sample position without overlap. The hard limit
can fall inside a step. Stop closes a nonempty tail once, even before two seconds.
If streaming analysis fails, the segmenter logs a warning and falls back to fixed cuts
for that recording. Buffered segments still require a successful speech check.

HTTP analyzes native mono PCM in `take_ready_chunk()` and queues complete WAVs. Realtime
analyzes the resampled 24 kHz stream. Ordinary prompt-lab evaluation follows the desktop
path for the selected backend. Offline conversion, explicit Realtime scenarios and raw
dataset capture use fixed boundaries.

## Live Recorder

`AudioConfig` carries an optional input-device display name. `None` resolves through cpal's system
default input device. A configured value enumerates input devices and selects the first exact name
match each time recording starts. Devices whose individual display names cannot be read are logged
and skipped; a missing configured name is still an operational error rather than a silent fallback.
The shared name reader accepts concrete cpal devices and yields device/name pairs lazily.
Setup collects all readable names, while configured-device lookup stops at its first exact match.
The setup wizard uses the recorder module's device enumeration and the same resolver for its
verification recording. Its hotkey-controlled verification loop drains ready chunks while the
session remains active, matching the normal listener's bounded PCM-buffer behavior.

The tray's input-device submenu uses the same enumeration. After persistence succeeds,
`AudioRecorder::set_input_device` changes only the reusable next-recording choice; it does not
rebuild the active stream, clear PCM, change the session ID or alter chunk mode. Each new start
resolves the updated name (or the then-current system default). This applies to both desktop
dictation and prompt-lab capture without changing their segmentation/archive contracts.

`AudioRecorder` keeps persistent configuration separately from `Option<ActiveRecording>`, which
owns the session ID, stream, and chunk progress. Each session gets its own shared `RecordingBuffer`,
which fixes its sample rate and chunk capacity at construction and owns the PCM samples, callback
recording switch, and sample/readiness counters. `push_mono` receives only PCM samples; live and
stop-time chunk encoding read the same buffer-owned rate and capacity. Failed starts never publish
an active session; stop and cancel consume the matching session without resetting reusable fields.

The I16 and F32 cpal callbacks share a pipeline that downmixes input to mono `i16`, applies microphone
gain with format-specific clipping, and reuses a callback-owned scratch vector outside the PCM lock.
It appends PCM to the shared buffer and updates the number of wake boundaries.
Crossing a new wake boundary also
sends one readiness callback containing the active `SessionId`. The existing ready-chunk count
prevents repeated notifications within the same boundary. Fixed capture wakes at chunk boundaries;
desktop HTTP and Realtime wake every 200 ms, independently of audio sample-buffer traffic.
The callback never performs VAD inference, WAV encoding,
channel waits, disk I/O, network I/O, or session transitions.

The readiness callback becomes an application event that wakes winit. The event-loop handler drains
`take_ready_chunk()` until it returns `None`. For each ready boundary the recorder copies one
complete PCM slice, encodes it with `hound` into a `Cursor<Vec<u8>>`, drains the encoded samples only
after successful encoding, and returns `ReadyChunk { session_id, chunk }`. The in-memory fixed-format
encoder's error path is handled inside the recorder: it logs the failure, returns `None`, and leaves
the PCM buffered for stop-time recovery.

For HTTP delivery, the same method analyzes only new PCM outside the capture mutex. An absolute
analysis cursor and one pending cut retain progress separately from emitted samples. It keeps
processing buffered input until a segment is sealed or all available PCM has been analyzed;
no endpoint yet must not strand later samples behind `None`. WAV encoding failure retains both
the cut and the PCM. Stop processes any unanalyzed suffix, then emits the remaining cuts and one
nonempty tail, including when readiness events have not run. Cancel performs no analysis or encoding.

Each boundary notification is independent, so a boundary published while the listener is draining
queues its own wakeup without a pending flag, re-arm protocol, or timer retry. Extra notifications
are harmless because the listener drains until `take_ready_chunk()` returns `None`, and events
from an old `SessionId` are ignored after stop or session replacement. On stop, the existing
200 ms wait remains before stream destruction. The remaining PCM vector is then moved out of
the mutex without copying, and complete slices plus the final tail are encoded outside the lock.
`RecorderStopOutcome::Stopped` therefore owns `Vec<WavChunk>` rather than file paths.
Desktop dictation finishes quietly when no samples arrive, regardless of elapsed time.
The CPAL error callback latches a stream fault and wakes the listener even before the first
sample. Stop checks it after teardown and preserves encodable audio captured before the fault.
Overflow, encoding failures and empty fixed-mode capture still report warnings.

Desktop HTTP and Realtime retain a bounded 60-second native PCM buffer. For HTTP this includes
the current, not-yet-emitted segment; there is no second PCM accumulator or completed-audio queue
inside the recorder. HTTP outputs pause/limit/stop segments; Realtime still outputs 200 ms frames
and stop-time residuals to its existing recognition worker. Overflow is sticky, stops further
acceptance and is checked before each UI drain attempt, including when no complete output exists.
Fixed raw capture and setup retain their original complete WAV chunks. HTTP endpoint analysis
and WAV encoding run synchronously in the UI's existing retrieval/stop calls, outside the callback
and PCM mutex; long delayed consumption can therefore delay UI dispatch while it catches up.
See [core](core.md#http-worker-concepts) for the unchanged complete-chunk queue and failure policy.

Prompt-lab recording optionally clones these immutable chunks into a session-owned, capacity-two
archive channel after they leave the recorder. Its worker validates one stable integer 16-bit WAV
format, decodes the chunks in arrival order, and writes their PCM samples into one final dataset
WAV. Stop-time chunks use the same path. The callback remains free of disk work, and normal listener
mode does not construct the archive channel or worker. Closing a completed session finalizes the WAV
before its digest and JSON sidecar are written; an interrupted process may leave a partial or
unreferenced WAV for dataset validation to report.

## Capture Gain

The tray's gain slider automatically saves on mouse release or a keyboard adjustment and changes
only `AudioRecorder`'s next-input gain after a successful config save. Each active I16/F32
callback already captures its gain by value, so the current recording retains its original gain
throughout. dB conversion belongs to the native editor's shared draft
state; the existing downmix/scale/clamp callback remains the single capture-gain stage. Saved
WAV replay does not apply capture gain again. This control is independent of upload loudness
preprocessing described above.

## Local WAV Reader

`WavChunkReader::open(path)` opens the source once. The reader itself
implements `Iterator<Item = Result<WavChunk, ChunkError>>`, reading, encoding, and yielding one chunk
at a time. Integer and float sample formats, channel count, sample rate, and bit depth are preserved.

The iterator has no chunk-count cap. A decode error is yielded once and is terminal; subsequent
`next()` calls return `None`. A 65-second file that fits the byte limit per chunk yields
30-, 30-, and 5-second WAV chunks from the same retained source reader.

## Dependencies

| Crate | Usage |
|---|---|
| `cpal` | Cross-platform microphone capture |
| `hound` | WAV decoding, in-memory encoding, and normalized signal classification |
| `tracing` | Structured recorder diagnostics |
