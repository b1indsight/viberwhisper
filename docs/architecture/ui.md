# Desktop UI Architecture

See [When transcription stops](transcription-stops.md) for recording, recognition and delivery failures.

## Purpose

`ui` owns the desktop listener and setup interaction. `core` owns process entry points, CLI
workflows, recording settings, configuration, the recording state machine, and transcription
orchestration. The entry points connect these modules directly.

## Modules

| File | Responsibility |
| --- | --- |
| `src/ui.rs` | Desktop interaction module declarations |
| `src/ui/listener.rs` | Listener service assembly and platform-action mapping |
| `src/ui/listener/event_loop.rs` | Winit events, session effects, and background finalization |
| `src/ui/preview.rs` | Shared preview protocol, confirmation state, cancellation, history deduplication and guarded delivery |
| `src/ui/preview_demo.rs` | Feature-gated native preview demo and held-Enter smoke fixture |
| `src/ui/setup.rs` | Setup wizard, native dialogs, and test-recording workflow |
| `src/ui/setup/hotkey.rs` | Short-lived hotkey helper processes and their protocol |

## Listener

`ui::listener` accepts the existing `core::listener::RecordingConfig` or `ListenerConfig`.
It creates the native platform, recorder, orchestrator, and delivery or dataset-capture output.
The event-loop handler owns these resources and executes the existing state machine's effects.
The listener's private `AppEvent` carries platform events, audio readiness, native preview actions,
shared preview updates, and session completion. `ui::preview` owns `PreviewUpdate`, worker commands,
the cancellation gate and confirmation state; it does not depend on the listener or winit.
The demo uses its own event envelope and shares the same preview worker and pending state.
Each pending candidate stores one session ID and a single confirmation phase: ready, processing,
or retry blocked. Matching-session cancellation remains available after retries are blocked,
and queued callbacks are rejected while an accepted command is in progress.

HTTP and Realtime start the same destination owner when recording starts. It tries capture at
start, again at stop if there is no anchor, and then on a post-stop input click if still unpositioned.
The first valid anchor and its corresponding native target remain paired; a successful capture
without geometry does not lock selection. Recognition completion only provides text, never a fourth
capture. Recognition/cleanup waits on a separate session worker so input clicks remain actionable
before and after Ready. Only text, destination metadata, session IDs and commands cross threads.
The native target stays on its original owner until confirmation or cancellation.
The recording machine stays `Stopping` until that worker returns; the microphone and tray already
show stopped. Stop capture is acknowledged before any preview activation. Pending recording requests
then focus the current preview. Confirmation accepts one
transaction at a time, carries the current edited text, saves each confirmed revision once,
restores the target and validates it after the platform
focus delay. Failures preserve the candidate; partial SendInput acceptance disables automatic retry.
Cancel drops the candidate without saving history and explicitly wakes the owner; exit also cancels
the gate. Completion follows destination restoration and recognition cleanup.

The existing global input hook forwards left-button release separately from hotkey events, capturing
its screen point and monotonic time in the callback. Only clicks after the current stop boundary are
eligible; native hit testing must match the currently focused editable control. Invalid, secure,
read-only, tray and own-window clicks do not lock selection. Late selection updates metadata and
relocates the existing bubble without replacing text, selection, scrolling or undo, and without
activating it. Original recognition warnings survive removal of an unavailable-target warning.
Selection closes at confirmation/cancellation, and error-only previews cannot gain delivery capability.

Realtime additionally uses a recording-scoped latest-text mailbox to wake the UI without
queuing every token. Provisional text is read-only/selectable, Enter cannot confirm it, and no
`PendingPreview` exists until final validation. During recording the bubble is
non-activating; acknowledged stop focuses it once. Esc closes progress, cancels the recognition token even
after finalizer detachment, and drives session-scoped recorder/orchestrator cleanup. The machine
stays `Stopping` until cleanup and destination restoration finish, preventing restart races.

Ready closes the mailbox before enabling editing, so old progress cannot overwrite manual edits.
The same native window replaces only a word-aligned changed tail; unchanged text is not replaced
and pure additions append. Shared `platform::preview::TextPatch` uses Chinese segmentation and
Unicode word/grapheme boundaries; native adapters convert byte offsets to UTF-16 (including
Windows CRLF), preserve prefix selection and scroll, and clear programmatic undo/held-key state
at the ready transition. Failure discards the current unvalidated tail; only validated partial
results can enter the editable warning/confirmation path. HTTP shares target selection and final
confirmation without provisional text. Dataset capture keeps its existing finalization path.

Recognition failure or convergence timeout with no usable text retains a warning-only preview;
the empty, read-only editor and its layout space are hidden. Existing retry-blocked state rejects
Enter but allows Esc; a new Hold/Toggle recording request can also dismiss an empty error-only
preview and start the next recording once target restoration completes, without unblocking
non-empty previews that still hold text to edit or copy. Its initial empty
body cannot acquire delivery capability from later confirmation text, so error previews never inject,
save history, or submit learning. Nonempty partial results remain editable with their warning;
empty success, silence, and no-chunk results stay quiet. The integration render fixture uses the
same finalization adapter and checks both replacing progress and opening a fresh error preview.

The prepared preview also retains an optional opaque Realtime confirmation capability. History,
native injection and feedback use the same edited text. Only successful injection consumes the
capability; failed attempts retain it for the next edit/retry, and cancellation drops it. The UI
does not interpret model candidates or write recognition memory. Learning/persistence failures
are logged after delivery and never trigger another injection.
Feedback submission does not wait for a persistence acknowledgement; the recognition worker
commits each feedback message before processing the next recording. On normal exit the listener
explicitly stops the orchestrator, even if a delivery thread still holds a reference. Realtime
shutdown rejects unconfirmed feedback, cancels network I/O and joins after accepted feedback is saved.

The UI directly uses the existing business interfaces. Recorder rollback, ordered tail-chunk
submission, background finalization, and cancellation remain in the same call chain. The state
machine and orchestrator do not depend on UI or winit types. `input` and `platform` continue to
own hotkey mapping, tray components, clipboard operations, and native text injection.

## Setup

The wizard stays together with its existing `SetupUi` and `SetupVerifier` boundaries and test
doubles. `NativeVerifier` handles one complete hotkey-driven recording and verifies it through
the selected Realtime or HTTP recognition path without reading or updating personal memory.
`configure_recognition` first selects ordinary HTTP STT or Realtime, defaulting to the loaded
mode. Only the selected connection is edited: HTTP retains optional LLM setup, while Realtime
asks for URL, model, and an environment-variable name (empty disables authentication).
Inactive connections and advanced temperature, preheat, and memory fields stay unchanged.
The build-time embedded example supplies new settings and the HTTP, complete LLM and Realtime
component prompts written into the candidate before verification. Realtime full text stays null;
normal/short instructions are composed from saved components, with short source audio only omitting
independent examples. Existing configuration is prepared and reloaded before listener resolution.
New microphone gain matches the example's 3.0; existing explicit gain, LLM enablement and unavailable
microphone names remain unchanged.
Unchanged input retains the exact original value even when tinyfiledialogs needs a sanitized
display default. HTTP password inputs start empty; environment secrets never enter saved JSON.
`core::config` owns configuration
loading and atomic persistence; the wizard selects when to load, retry, cancel, or save.
Cancelling an input, declining the final save, or a UI error before that save adds no wizard save;
it does not undo a prior preparation update. Declining initial setup returns no listener, and
preparation write failures abort startup. Accepted setup saves and reloads before normal listening.

Windows text and password input use in-process Win32 dialogs in `ui/setup/windows.rs`, with
Unicode controls and a native modal message loop. They do not launch VBScript/HTA input scripts
or poll for another process's window. Text/password methods distinguish an accepted value,
cancellation, and a native error; failures propagate without saving the candidate configuration.
Windows confirmations and informational messages reuse the input dialog's aligned Win32
template, bypassing `MessageBoxW`'s observed system-aware window creation on a PMv2 thread.
They use no external owner and never select console input based on `SSH_CLIENT`/`DISPLAY`.
Their scrollable text and Chinese buttons match the input dialogs, without system message-box
icons. Yes/no questions honor the configured default and ignore Esc/Close; informational
messages accept OK, Esc, or Close.
Confirmation/message creation errors abort the current workflow instead of becoming a No
answer; failure of the final saved notification does not undo an already completed save.
The CLI reports errors through its existing error return and the desktop launcher shows its
existing startup-error dialog. Other platforms keep their existing tinyfiledialogs inputs.

Both Windows process entries establish and check Per-Monitor V2 DPI awareness before the first
dialog or hotkey helper, rather than waiting for winit's event-loop construction. Standard
9pt Segoe UI setup dialogs retain dialog units and Windows' automatic PMv2 scaling.
Windows tests drive real native inputs and preview controls in a bounded child process. They
check actual HWND DPI contexts and fonts, then inject synthetic 96/144/192 DPI notifications,
including a notification re-entering layout, without claiming a physical high-DPI display test.
CI and release packaging run `scripts/test-windows-setup.ps1` against both executables on a clean
runner account, checking the initial confirmation, both recognition paths, text/password
windows, PMv2 contexts, required-input messages, and cancellation without writing config. It
covers explicit setup, both first-run entries, and direct/ShellExecute GUI launches with and
without the environment that previously selected console-only confirmations. CI also requests non-password window
captures from that isolated account for visual inspection; hosted-display images do not prove
real 4K or mixed-monitor clarity.

The process entry points check for helper mode before tracing and CLI initialization. Normal
listener startup and the explicit setup command use the same wizard. CLI-only workflows run
without creating a desktop event loop.

## Diagnostic training samples

Desktop delivery starts one bounded archive worker per diagnostic session. Progress carries its sender to recognition and the finalization gate holds a clone for confirmation. The first nonempty confirmation of a complete preview seals the queue even if injection fails. Dropping all senders without confirmation discards staging. The worker orders submitted segments by index and publishes the WAV and both UTF-8 texts together by directory rename. Queue or storage failures discard the sample independently of delivery.

On normal exit the listener cancels outstanding archives, closes their queues and joins the workers for staging cleanup. This can discard a confirmed sample still being assembled. Published directories remain untouched.
