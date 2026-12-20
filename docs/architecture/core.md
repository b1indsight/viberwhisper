# Core Module Architecture

## Purpose

The `core` module owns process entry points, CLI parsing and command execution, strict v3 configuration persistence and typed field selection, recording lifecycle state, and transcription orchestration. Configuration callers declare the fields they need and supply their own constructors; `core::config` has no dependency on workflows or UI modules.

## Config (`src/core/config/`)

The config package intentionally has four files:

| File | Responsibility |
|---|---|
| `document.rs` | `ConfigDocument`, nested v3 serde schema, defaults, and bound secret source |
| `fields.rs` | one canonical catalog for typed field requests and CLI list/get/set |
| `store.rs` | platform path discovery, fail-closed load, explicit configuration preparation and atomic save |
| `src/core/config.rs` | facade, config errors, and secret-safe value types |

`ConfigDocument` accepts the canonical document with `schema_version: 3`. Missing or unknown fields,
wrong versions, invalid JSON, and non-finite floats are errors, except that optional
`audio.input_device` defaults to the system device and optional non-prompt `dictation` fields use
their typed defaults. Missing prompt fields remain missing on deserialization; they do not silently
acquire bundled text. Component construction rejects missing prompts required by the selected service.
Retired fields such as `chunking`, `session`, and `inference.api.provider` are not accepted. A
missing file is represented as `None` by `ConfigStore::load`; desktop setup uses the absence to
trigger the first-run flow, while ordinary conversion requires a saved configuration.

`ConfigStore::discover()` gets the application directory from its own `config_dir()` helper and appends
`config.json`. Reads and writes therefore use the same canonical path independent of the launch
directory. `ConfigStore::prepare` runs before desktop or ordinary conversion resolves recognition
settings. It strictly parses the existing document, fills permitted missing fields from the embedded
example configuration and updates the prompt fields, compares the actual JSON, atomically saves
changes, then reloads the saved document. It returns `None` for a missing file; parse or write failures cannot supply an
unsaved replacement to recognition. Identical content is not rewritten.

`ConfigDocument::apply_bundled_prompts` is confined to preparation and first-setup candidate
construction. It copies the full HTTP `transcription.prompt`, full LLM `post_process.prompt` system
text and Realtime `dictation.prompt_components` directly from the embedded
[`config.example.json`](../../config.example.json). Realtime `dictation.prompt` is set to null, and
preparation removes the retired `dictation.short_prompt` key rather than saving normal/short full
texts. Existing custom strings, empty strings, nulls and component overrides are replaced on disk.
All other explicit settings, including connections, disk secrets, audio, hotkeys and long-term
vocabulary, are preserved. Runtime Realtime instructions only join saved components in fixed order;
source audio shorter than two seconds omits the separate examples component without adding an
empty-result example. Exactly two seconds uses normal instructions, and protocol padding does not
affect selection. Runtime consumers have no bundled fallback or LLM wrapping.

`load` and `config path/get/list/check` remain read-only and expose saved values. Inspection does not
apply bundled prompts; `check` reports missing required prompt configuration until preparation is
completed. Ordinary field edits and tray device/gain saves update only their target fields and do
not trigger prompt preparation. Realtime rejects simultaneous full-text and component sources;
neither source means preparation is required. Retired short-prompt values remain parseable only
for preparation and cannot supply instructions. Older LLM code would wrap the full system text
again, so downgrades require the corresponding old configuration as well as the old binary.
Writes use a temporary file in the destination directory followed by atomic
publication. `ConfigStore::load` is the general read and parse entry point: `None` distinguishes a missing
file, `Some` carries a loaded document, and malformed or unreadable files remain errors.

`ConfigDocument::new(source)` parses the build-time embedded example and binds the owned secret
source without reading credentials; `Default` delegates to that constructor. New settings therefore
match the example, including `audio.mic_gain = 3.0`; preparation preserves any explicit saved gain.
Structural serde defaults only support old-file parsing: they do not generate prompts or replace
the example as the source of new settings and preparation defaults. Default construction and
loading bind `EnvironmentSecretSource`.
Clones share that source, which is omitted from serialization, debug output, and document
equality. Reads stay lazy: only requested API-key fields consult `TRANSCRIPTION_API_KEY` or
`POST_PROCESS_API_KEY`. Environment values override disk secrets without entering the persisted
fields; CLI output reports only `unset`, `disk`, `environment`, or `environment overrides disk`.
The setup wizard uses the same bound source to report credential overrides.

## Caller-declared field selection

`ConfigDocument::select(fields, build)` reads a typed field selector or a tuple of
selectors, then passes exactly those values to the caller's constructor. Its generic return
value can be a caller-owned configuration or a construction result; the configuration package
imports neither type. One field catalog generates the selectors, dotted names, writability,
and redacted CLI reads, so runtime requests and CLI field access share their mappings.

For example, a caller can request `(fields::AudioInputDevice, fields::AudioMicGain)` and use
`|(input_device, mic_gain)| ...` to build its own recording settings. Primitive field types
remain native Rust types. API-key selections resolve environment-over-disk precedence and
carry redacted authentication plus source status; CLI reads expose only the source status.

`AudioConfig`, `TranscriberConfig`, and `PostProcessConfig` declare their requirements in their
own modules. Post-processing requests its enabled flag first and reads LLM settings only when
enabled. Constructors parse URL values and require the fields needed for enabled cleanup.
HTTP protocol and empty-model errors are left to the request layer. Hotkey construction resolves
named keys and rejects unsupported or conflicting bindings.

Workflow settings are assembled in `core`. `core::listener::RecordingConfig` combines hotkeys,
audio and recognition settings for raw dataset capture. `ListenerConfig` adds cleanup for normal
delivery and setup verification. Offline `ConvertConfig` combines recognition, cleanup and merge
language. WAV chunk limits remain audio-owned constants. Prompt-lab evaluation builds desktop
recognition settings from an isolated saved configuration after writing and reloading candidates.

### Recognition responsibility audit

| Previously duplicated policy | Shared owner | Workflow-specific behavior |
|---|---|---|
| Selecting HTTP or Realtime and building offline clients | [RecognitionConfig](../../src/core/recognition.rs) | Setup reuses resolved listener settings for individual chunks. Conversion removes personal vocabulary before validation and resamples continuously across Realtime file chunks. |
| Recovering from unreadable or incompatible memory | [Memory::load_or_ephemeral](../../src/dictation/memory.rs) | Desktop workers detach the damaged source. Evaluation can save its own isolated copy. |
| Draining confirmed edits and saving before shutdown | [PendingFeedback::finish](../../src/dictation/feedback.rs) | Realtime services socket heartbeats during editing. HTTP waits locally. |
| Handling blank input, blank cleanup output and cleanup errors | [cleanup_or_original](../../src/postprocess.rs) | Desktop retains confirmation metadata. CLI produces plain text. Setup propagates service errors for diagnosis. |

Constructors propagate ordinary errors with `?`; there is no separate validation pass or
configuration-wide issue collection. The CLI's `config check` command builds a `ListenerConfig`
without starting services and reports the first construction error. It does not prove that an
endpoint, model, or credential will be accepted by an API. Loading and editing documents remain
independent of component construction and support incremental configuration.

## CLI (`src/core/cli.rs`)

The no-subcommand listener and the no-console desktop entry point pass through
`ui::setup` before constructing runtime services. Existing parseable configuration is prepared,
saved if changed and reloaded before listener resolution. A valid listener document bypasses the
wizard; missing or invalid configuration opens the same modal flow on macOS and Windows. Declining
setup exits without an unsaved default listener or an unconfirmed replacement of a damaged file.
First setup applies bundled prompts to its candidate before recording verification; final confirmation
saves and reloads it before normal listening. Cancelling the wizard adds no save and does not roll
back updates already committed by preparation. Preparation write failures abort startup.
The explicit `setup` command reruns the wizard without starting the listener after saving. Interactive hotkey
editing launches a short-lived helper instance of the same executable so the existing `rdev`
listener can capture one physical key and terminate without leaving a second global listener in the
main process. Ordinary `convert` also prepares and reloads configuration before constructing
recognition services, and requires setup when no configuration exists.

No subcommand runs the recording listener. Other commands are:

| Command | Description |
|---|---|
| `setup` | Run the modal configuration and verification flow on demand |
| `config path` | Print the canonical file path |
| `config check` | Resolve the listener API configuration and report construction issues |
| `config list/get/set` | Use canonical dotted keys from the single field catalog |
| `convert <wav>` | Resolve the configured API backend and transcribe a WAV file |

The separate [prompt-lab development tool](prompt-lab.md) owns recording datasets,
evaluation and report commands. It opts into library interfaces through `dev-tools`.

`config set` parses the canonical field type and saves the updated document without running cross-field business validation. This permits incremental configuration; `config check` or the command that consumes the API configuration reports incomplete runtime configuration. Secret and schema fields, plus `transcription.prompt` and `post_process.prompt`, are read-only. Legacy aliases are rejected.

---

## Orchestrator (`src/core/orchestrator.rs`)

### Purpose

`SessionOrchestrator` owns active-session identity, routing and start/finish/abort for both HTTP and
Realtime. Its backend creates either an HTTP chunk worker or recording-scoped Realtime I/O; both
return the existing session result/error contract. Finishing detaches the session and closes input
before collecting results; abort and orchestrator drop cancel active work. The HTTP chunk tracking
and convergence rules below apply equally to fixed raw capture and already-segmented desktop input.
Realtime connection/audio details live in
[dictation](dictation.md).

`SessionBackend` retains the HTTP transcriber and configuration or the Realtime `DictationWorker`
across recordings. Each recording gets its own `TranscriptionSession`, which routes chunks,
abort and finish to `HttpSession` or `RealtimeSession`. Both return
`Result<Transcript, SessionError>` from `finish`. The orchestrator tracks recorder faults
for both backends independently of transcription errors.

Desktop `finish_for_delivery` retains an optional single-use Realtime confirmation handle with
the text. The preview worker returns final edited text through that handle only after successful
delivery. The public string-only `finish_session` discards the handle; it cannot silently confirm
learning. HTTP results and partial failures carry no learning capability.

### HTTP Worker Concepts

- **Chunk State Machine**: `Flushed → Uploading → Transcribed / Failed`
- **Session-owned Results**: Each HTTP session appends one state to `chunk_states: Vec<ChunkState>` for every chunk, including stop-time tails and failed submissions. The position is the chunk index. Worker events update states in place, so finalization reads results in recording order even when completions arrive out of order.
- **Convergence Timeout**: Recorder stop and tail submission precede finalization. Closing the HTTP input starts the module-owned 30-second convergence budget for queued chunks and requests. An all-terminal registry proves no chunk results remain outstanding; the worker has no unregistered audio or tail. Timeout cancels remaining work and reports the number of pending chunks.
- **Partial Failure**: If some chunks succeed and others fail, returns partial text with an error
- **Bounded Queue**: Both HTTP workflows use the original capacity-two complete-chunk queue and one serial STT worker. Nonblocking submission marks a full/disconnected queue's rejected chunk as Failed; later chunks may still be accepted. Finalization reports these failures with partial text. It does not wait for queue space, expand capacity or introduce another queue.
- **Input integrity.** Recorder overflow or a stream fault wakes the UI. The orchestrator keeps the first fault in `ActiveSessionInner::input_failure` under the session mutex, even when stop precedes the readiness event. An input failure preserves completed text and can be reported without any chunks. Raw prompt-lab capture logs recorder warnings separately.
- **Memory Ownership**: Queued chunks are immutable shared WAV bytes. Rejected, stale, cancelled, or completed chunks are released by normal ownership drops; the orchestrator performs no chunk-file cleanup.
- **Strict Session Routing**: start, chunk, finish, and abort operations carry `SessionId`; duplicate starts and mismatched IDs are rejected without replacing active work.

`on_chunk_ready` is a notification returning `()`: invalid session IDs are logged and rejected
internally, and callers do not repeat that logging. Input first attempts non-blocking submission,
then registers either a pending or failed entry before consuming available worker events.
Submission failures remain in the session for `finish_session` to report alongside partial text.
`apply_worker_event` owns the shared upload/completion transitions, including terminal-state
protection. During shutdown,
`finish_session` closes the bounded input sender and waits on the result receiver with the fixed
convergence deadline, exiting promptly if the shared cancellation token is triggered. Timeout,
cancellation, or abort drops session-owned chunk state immediately; a detached
worker can finish synchronous transcription, but starts no more requests after cancellation and
late events cannot mutate the ended session or reach a newer session. Existing synchronous
request/retry calls cannot be withdrawn. Desktop HTTP shares the preview's `Progress` cancellation
token even after stop detaches finalization, without publishing provisional HTTP text.

`SessionStartError` is a struct containing the requested and active IDs. Result collection and
shared text merging accept language configuration as `Option<String>`; callers clone configuration
that must remain available for later sessions.

### `SessionError` Enum

| Variant | Description |
|---|---|
| `Routing(SessionRoutingError)` | No active session or a mismatched session ID |
| `NoChunks` | HTTP input closed without any submitted chunks. Without a recorder fault, desktop finalization ends quietly regardless of elapsed time. |
| `Cancelled` | User dismissed recognition. No warning or text is delivered. |
| `RecognitionFailure` | Recognition terminated before usable text was available. A typed cause selects the warning. |
| `PartialFailure { partial_text, errors }` | One or more chunks failed; includes any successful text |
| `InputFailure { partial_text, error }` | Recorder input failed; completed text remains available with an incomplete-recording warning and no learning capability |
| `ConvergenceTimeout { partial_text, pending_count }` | Timeout hit, includes what was completed |

---

## Recording Session (`src/core/recording_session.rs`)

`RecordingSessionMachine` is the sole authority for recording lifecycle transitions. The selected
platform runtime maps native hotkey and tray events into Hold/Toggle/Exit `PlatformAction` values;
the listener integration then maps those actions into source-free `StartRequested`,
`StopRequested`, and `ShutdownRequested` events before they enter core.

### States

- `Idle`
- `Starting`: the composite recorder/orchestrator startup is in progress
- `Recording`: one session is accepting audio chunks
- `Stopping`: recorder stop, tail-chunk submission, convergence and selected output finalization are in progress; desktop delivery includes awaiting confirmation
- `ShuttingDown`: new controls are ignored while cleanup effects run

The active states carry only a monotonically increasing `SessionId`; input source, interaction mode, and lower-layer phases are not lifecycle state. The shared identity type is defined in `src/session.rs`, while this state machine remains responsible for allocating IDs. The ID is propagated through recorder operations, ready chunks, orchestrator routing, effects, and completion events. Stale chunks and stale Session results cannot mutate the current session.

### Explicit Transition Table

`RecordingSessionMachine::handle` is the only state-writing entry point. It first compares a result event's routing `SessionId` with the active state once, then delegates matching events to one private `(RecordingState, SessionEvent)` match. The allowed paths are `Idle -> Starting -> Recording -> Stopping -> Idle`, plus chunk submission, failure recovery, and shutdown. Events rejected by either layer leave the state unchanged, emit no effects, and produce one compact debug record containing only the current state, event name, and optional routing ID.

The transition function receives a session ID value and never modifies the allocation counter.
The machine advances that counter only when accepting an `Idle -> Starting` transition, so rejected
events do not consume IDs and a failed startup cannot reuse its ID.

### Event/Effect Boundary

The machine consumes source-free requests plus `SessionStarted`, `SessionStartFailed`, `SessionStopped`, and `SessionStopFailed` results. It emits composite `StartSession` and `StopSession` effects instead of exposing recorder/orchestrator startup phases.

`ui::listener` executes `StartSession` as an all-or-nothing recorder/orchestrator
acquisition with rollback. `StopSession` stops the recorder and submits tail chunks in order, then
starts a session-scoped background task for orchestrator convergence and the selected application
output. Normal delivery performs post-processing, shows a confirmation preview, and waits for
user confirmation before text history persistence and injection. Prompt-lab capture instead finalizes its archived WAV and stores the raw merged STT
result plus credential-free request metadata in the matching sample sidecar; it constructs no
post-processor or preview. The confirmation worker emits one `HistorySaved` event after a successful
append and reuses that save when the same edited text is retried; another confirmed edit saves
its own revision. The main-thread tray prepends that text to its five-entry cache. The machine
remains in `Stopping` until the separate finalization event returns.

Exit is represented as `ShutdownRequested`. It cancels recorder/orchestrator work, resets tray state, suppresses final text injection, and exits only after `ReadyToExit` is emitted.

## Main Integration Notes

`src/main.rs` remains the console process entry and delegates to `core::run`, which parses
CLI commands and preserves stdout, stderr, waiting, and exit behavior. Windows release packages
also build the feature-gated `src/bin/viberwhisper-app.rs` as a GUI-subsystem executable. That
entry delegates to `core::run_desktop`, bypasses CLI parsing, and enters the same configured
listener directly. Before tracing starts, the Windows GUI entry redirects stdout and stderr to
`NUL`, providing valid handles without allocating a console. Fatal desktop startup errors cross
the Windows platform boundary into a native error dialog because ordinary diagnostics are not
visible. macOS packaging continues to expose only the established `.app` entry.

CLI workflows in `core` and desktop setup in `ui` obtain a `ConfigDocument` through the read or
preparation boundary described above; configuration constructors request their typed fields
through `ConfigDocument::select`, and the workflow passes each narrow value to its runtime consumer. Listener mode then creates one main-thread winit
`EventLoop<AppEvent>` in `ControlFlow::Wait` mode. Opaque platform input, audio-readiness, and
background completion producers use `EventLoopProxy` to wake that loop; winit owns AppKit/Win32
dispatch, including the lazily created native confirmation window. CLI-only workflows do not construct the event loop.

`src/ui/listener/event_loop.rs` passes opaque native payloads back through
`NativePlatform::handle_event`, normalizes returned semantic actions, executes state-machine
effects, drains ready chunks, coordinates background finalization, and handles history-copy actions
without routing them through the recording state machine. Winit types remain in `ui`.
The existing business interfaces expose only domain values or narrow callbacks; platform-specific
values remain behind the platform facade. Candidate destinations are retained on the finalization
worker, while native preview windows stay on the main thread.
The shared confirmation protocol and cancellation gate belong to `ui::preview`; the listener's
event loop only adapts those updates to its application events. The integration demo uses the
same worker without depending on listener implementation types.
Finalization uses an atomic cancellation flag checked before post-processing, history persistence,
and final text injection. History persistence appends one timestamped record to `history.jsonl`;
before loading or appending, the store validates only the trailing record and truncates that record
if its JSON or typed metadata is invalid. Normal writes append one line; crossing 5 MiB keeps the
newest complete suffix through a temporary-file replacement. An invalid older record stops menu
loading at that boundary without being repaired. Exit does not wait for persistence or injection
already in progress.

The configurable API backend is shared by the recording/orchestration, offline conversion, setup,
and prompt-lab workflows. Their runtime assembly consumes configured prompts without rewriting
endpoints or substituting bundled instructions. Both process entry files only delegate startup to
explicit library entry points.

See [UI architecture](ui.md) for the desktop interaction boundary. The existing listener and setup
call chains live there intact and directly use core, audio, and platform services.

Prompt-lab evaluation is a CLI-only workflow: it does not construct winit, normal history, or native
typing. It saves an isolated configuration in its existing temporary directory, prepares that copy,
then saves any audio-prompt candidate and reloads it before constructing the production recognition
owners, including configured HTTP cleanup. `ConfigStore::at` is crate-internal so the copy uses the
same storage logic. Realtime literal/no-prompt candidates clear components and the retired short
field, so every duration uses the same literal text; HTTP no-prompt continues to omit the prompt
parameter. Baseline and candidate runs leave the main configuration and
source memory untouched; only the private memory copy learns. Verified WAVs use the production
recording path, and one JSON report records the actual composed prompts, retaining `stt.short_prompt`
for a conditional short branch. This report field is separate from the retired configuration key.
Coding-agent review is a separate local JSON validation/rewrite step and makes no inference request.
