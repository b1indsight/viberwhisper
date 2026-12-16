# When transcription stops

For desktop dictation, first check whether the tray left recording mode. A pause or
a 30-second segment boundary can start transcription while recording continues.
The tray turns idle **before** the final transcript or confirmation is ready.
Follow the same `session_id` through the [listener](../../src/ui/listener/event_loop.rs)
and [state machine](../../src/core/recording_session.rs).

## The tray stopped recording

| Signal | Trigger and outcome |
| --- | --- |
| `Recording stop requested` with `hold_released` or `toggle` | Releasing the hold key, pressing the toggle key or toggling from the tray requests normal stop. The recorder flushes the tail and starts finalization. |
| `Stopping failed recording` | While draining audio, the listener found a failure reported by the active worker. Check the accompanying error and the earlier Realtime logs. |
| `Recognition cancelled from streaming preview` | Esc cancels recording or pending recognition, including a detached finalizer. The draft is discarded. |
| Exit | Shutdown cancels pending delivery and aborts active recognition. Already accepted learning updates can still be saved. |

The [action mapper](../../src/ui/listener.rs) only checks the current state.
A toggle can stop a hold recording. Pressing and releasing the hold key during
a toggle recording can also stop it, even though the press did not start it.
The [platform layer](../../src/platform/runtime.rs) merges tray and keyboard toggles.

A stop request can fail. `StillRecording` restores the recording state.
`NotRecording` still runs finalization. A warning at stop (overflow, stream error
or tail encoding failure) marks desktop input incomplete even if the normal
stop arrived before the audio notification.

## The tray stays active but text stalls or goes missing

- **Microphone.** The [CPAL error callbacks](../../src/audio/recorder.rs) log
  `Stream error` and wake the listener to stop and finalize captured audio.
  Empty input alone finishes quietly. A failed in-recording WAV encode retains PCM until stop.
- **Backlog.** Both desktop modes cap buffered mono PCM at 60 seconds of
  unconsumed samples. Overflow stops accepting PCM and wakes the listener.
  Realtime also queues up to 300 frames of about 200 ms each. A full or
  disconnected frame channel fails the recording. Neither bound limits total duration.
- **Speech filtering.** Both backends skip segments with no detected speech.
  [Pause cuts](audio.md#desktop-pause-boundaries) require two seconds of audio and
  800 ms of quiet after speech. Stop can submit a shorter voiced tail. Realtime
  can begin uploading before a cut, once the segment passes the local checks.
  A [local processing error](transcriber.md#speech-detection-before-upload)
  prevents an HTTP upload and marks that chunk as failed.
- **HTTP.** The [worker](../../src/core/orchestrator.rs) can queue two chunks
  behind an active request. A full or closed queue fails that chunk. A failed
  [API call](../../src/transcriber/api.rs) also leaves recording active.
  Network and server errors get one retry after one second, with 12 seconds
  per request. A 4xx fails immediately. After stop, the worker has 30 seconds
  to converge across all pending chunks. Timeout or chunk failure preserves
  completed text in order with a warning. Late results cannot revise it.
- **Realtime.** The [desktop worker](../../src/dictation/engine.rs) retracts
  provisional text for an invalid matched completion and continues with the
  next segment. Earlier validated text survives. Decode/resampling errors,
  unrecovered disconnects, server errors, unexpected response IDs and other
  protocol errors propagate as recording failures. Cleanup failures after a
  completed response retire the socket and preserve validated text.
  The [transport](../../src/dictation/transport.rs)
  allows 10 seconds each for connection, configuration, sends and deletion,
  and 90 seconds for a response. A stale reused connection can reconnect
  once before upload. Ambiguous uploads are never replayed. A fault can
  preserve validated segments, while explicit cancellation suppresses them.

## No preview, no insertion or no restart

1. Before recording, invalid configuration, device or stream startup errors,
   a conflicting session or capture startup failure can prevent entry into
   recording. A microphone startup error displays a dismissible warning. The microphone gain panel suppresses new starts.
2. [Finalization](../../src/core/recognition.rs) suppresses empty success,
   missing chunks, cancellation and routing errors. Recording and recognition failures
   or timeouts can show a warning even without text. HTTP cleanup failure or empty output
   falls back to the STT text. Realtime bypasses HTTP cleanup.
3. A failed native preview open can prevent confirmation. An editable preview
   keeps the session busy until resolved. A new start on an error-only preview
   dismisses it and schedules a restart after cleanup. Releasing hold before
   cleanup cancels that restart.
4. In [confirmation](../../src/ui/preview.rs), Esc or confirming blank text
   ends delivery. Target restore, focus validation, permissions or insertion
   can fail after recognition. Partial insertion blocks retry to avoid duplicates.
   History failure alone does not prevent typing. A history entry can precede
   a failed insertion.

## Other entry points

[WAV conversion](../../src/core.rs) propagates read or transcription errors
without desktop partial delivery. [Offline Realtime](../../src/dictation/offline.rs)
uses fixed boundaries and discards the connection on error.
[Prompt-lab recording](../../src/ui/listener.rs) uses fixed HTTP chunks,
logs recorder stop warnings and archives results instead of opening a preview.
An empty STT result counts as a failed capture.
