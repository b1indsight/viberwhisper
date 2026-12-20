# AGENTS.md

This file provides guidance to coding agents working with code in this repository.

## Project Overview

This is a Rust 2024 desktop utility named "viberwhisper". It runs as a background voice-to-text input app with first-run setup, configurable global hotkeys, tray UI, chunked transcription, optional LLM cleanup, bounded local history, and cross-platform text injection.

### Project Background

ViberWhisper is a cross-platform voice-to-text typing tool. The app lets the user trigger recording from anywhere, transcribe speech through an OpenAI-compatible STT API, optionally clean up the result with an LLM, and inject the final text into the active application.

### Platform

This is a **cross-platform (macOS + Windows)** project:
- **macOS**: Native Accessibility selected-text insertion for ordinary controls, with AppKit/CoreGraphics paste for Chromium browsers and unsupported controls; paste leaves the transcription on the clipboard (requires Accessibility permission)
- **Windows**: Text injection via Win32 SendInput API
- **Desktop UI**: System tray/status-bar integration with click-to-toggle recording and recent-history copy actions
- **Packaging**: GitHub Actions build CI plus release packaging for macOS and Windows

### Core Functionality

1. **Configurable Dual-mode Voice Recording**: Hold F8 (hold mode) or toggle F9 (toggle mode) by default, with both bindings configurable as named single keys
2. **Voice Recognition**: Convert audio to text via OpenAI-compatible STT API, with Groq support in the transcriber layer
3. **Long Audio Chunking and Silence Filtering**: Automatically split long recordings into chunks for parallel transcription and skip effectively silent chunks before API submission
4. **Session Orchestrator**: Background transcription with convergence timeout and partial failure handling
5. **LLM Post-processing**: Optional text cleanup via LLM (punctuation, filler removal, interruption cleanup)
6. **Persistent Transcription History**: Append finalized text and timestamp metadata to bounded local JSONL, repair an invalid trailing record, and expose the newest five entries from the tray
7. **Text Injection**: Output recognized text at the current cursor position on macOS and Windows
8. **System Tray UI**: Status indicator (idle/recording), left-click recording toggle, and right-click history/exit menu
9. **Setup and CLI Utilities**: First-run/on-demand setup plus config management and offline WAV transcription commands
10. **STT Prompt Regression**: Use the separate prompt-lab development tool to capture paired WAV/reference datasets, rerun all ready audio with a temporary prompt, and finalize JSON metrics with coding-agent semantic review
11. **Packaging and Release Automation**: CI workflows plus app bundle / installer release support

### User Flow

1. On first launch, the setup flow collects API, audio-device, and hotkey settings and writes the canonical configuration
2. User focuses any text input field
3. **Hold mode**: Hold F8 to record, release to stop
4. **Toggle mode**: Press F9 to start, press again to stop
5. The app records audio and processes it in the background
6. The finalized text appears in an editable native bubble without a title bar or buttons; Enter confirms the edit, Esc cancels, and Shift+Enter adds a newline
7. Confirmation restores and validates the saved destination, saves each confirmed revision once, and injects the edited text; pending results block another recording
8. The five newest confirmed entries are available from the right-click tray menu and copy their full text to the clipboard

## Common Commands

```bash
cargo build            # Build the project
cargo build --release  # Build for release
cargo run              # Run the project
cargo test             # Run tests
cargo test <test_name> # Run a specific test
cargo clippy           # Check for linting errors
cargo fmt              # Format code

# Development tool (requires the dev-tools feature, enabled by cargo lab)
cargo lab --help
cargo lab evaluate --help
cargo test --locked --features dev-tools --bin prompt-lab
```

### Recognition Quality Evaluation

Always use `prompt-lab evaluate` (via `cargo lab evaluate`) for speech recognition and prompt
quality evaluations, including short-audio tests and both sides of comparisons. Report results
from the generated JSON reports. If evaluation is blocked, explain what is missing. Do not
substitute `convert`, direct API requests, custom scripts, or unit tests for an evaluation.

### Version Control Commands

```bash
jj status                                 # Show current working copy changes
jj diff                                   # Review uncommitted changes
jj describe -m "feat: message"            # Set the current change description
jj new                                    # Start a fresh child change after finishing one
jj bookmark set feat/my-change -r @       # Point a bookmark at the current change
jj git fetch --remote origin              # Sync remote refs before push
jj git push --remote origin --bookmark feat/my-change  # Push the bookmark to GitHub
gh pr create --head feat/my-change  # Open a GitHub PR for review
```

### Packaging Commands

```bash
# macOS
cargo install cargo-bundle    # Install bundler (one-time)
cargo bundle --release --bin viberwhisper  # Create .app bundle
```

The canonical cross-platform packaging, dry-run, version/tag, publication, verification, and
recovery commands are maintained in [`docs/releasing.md`](docs/releasing.md). Do not generate
`wix/main.wxs` during a release or push a version tag before following that runbook.


## Project Structure

```
src/
  main.rs                    — Thin process entry point delegating to viberwhisper::run
  bin/
    viberwhisper-app.rs      — Feature-gated Windows GUI-subsystem desktop entry point
    viberwhisper-preview.rs  — Integration-feature native preview demo and held-Enter smoke fixture
  lib.rs                     — Crate module root and public CLI/desktop application entry exports
  development.rs             — Opt-in dev-tools API for recording, replay, and evaluation
  ui.rs                      — Desktop interaction module declarations
  ui/
    listener.rs              — Platform-action loop, session effects, transcription delivery
    listener/
      event_loop.rs          — Winit application handler driving platform and session events
    preview.rs               — Shared preview protocol, confirmation state, cancellation and guarded delivery
    setup.rs                 — First-run and on-demand setup orchestration
    setup/
      hotkey.rs              — Isolated hotkey capture and binding verification helper
      windows.rs             — Native Unicode text and password inputs for Windows setup
  session.rs                 — Shared SessionId value type
  text.rs                    — Shared language-aware transcription text merge
  history.rs                 — Bounded JSONL transcription history persistence and tail repair
  core.rs                    — Process entry points, logging, CLI dispatch, config/convert workflows
  core/
    listener.rs              — Recording and listener configuration assembly
    config.rs                — Config facade, typed field selection, errors, and safe value types
    config/
      document.rs            — Strict v3 configuration document
      fields.rs              — Canonical field catalog and typed field requests
      store.rs               — Atomic configuration persistence
    cli.rs                   — Clap-based CLI (config, convert subcommands)
    orchestrator.rs          — SessionOrchestrator for session lifecycle
    recording_session.rs     — Recording lifecycle state machine and effects
  audio.rs                   — Audio config, chunk policy, and public exports
  audio/
    chunk.rs                 — In-memory WavChunk encoding and capacity policy
    recorder.rs              — AudioRecorder with cpal stream and live chunking
    signal.rs                — WAV signal-energy detection for silent-chunk filtering
    wav_file.rs              — Streaming offline WAV chunk reader
  input.rs                   — Input module entry and submodule declarations
  input/
    hotkey.rs                — Target-neutral rdev listener, event mapper, and policy contract
    typer.rs                 — TextTyper trait + MockTyper
    tray.rs                  — Policy-driven TrayManager, embedded icons, and click debounce
  platform.rs                — Compile-time backend selection and common platform facade
  platform/
    backend.rs               — Private platform backend contract
    preview.rs               — Compile-time native preview/target selection and confirmation key-release policy
    preview/
      placement.rs           — Shared caret-relative positioning and monitor-edge policy
    runtime.rs               — Opaque actions plus tray/text runtime ownership
    fallback.rs              — Unsupported-target development/test adapter
    macos.rs                 — macOS backend policies and serialized native text delivery
    macos/
      preview.rs             — AppKit confirmation window and worker-owned AX destination
      preview/
        position.rs          — AX caret/input bounds and AppKit screen-coordinate mapping
        smoke.rs             — Integration-feature native editing and delivery checks
      accessibility.rs      — Focused AX selected-text insertion and secure-control rejection
      application.rs        — Frontmost Chromium-family browser classification
      hotkey.rs             — rdev modifier normalization for the listener callback
      pasteboard.rs         — Clipboard replacement, CoreGraphics Cmd+V, and hotkey suppression
    windows.rs               — Windows backend policies and SendInput text delivery
    windows/
      preview.rs             — Win32 confirmation window and worker-owned destination
      preview/
        position.rs          — Native caret/input bounds and monitor work areas
        smoke.rs             — Integration-feature native editing and delivery checks
      clipboard.rs           — Windows Unicode clipboard adapter
  transcriber.rs             — Transcriber traits, errors, and exports
  transcriber/
    api.rs                   — API-backed transcriber implementation
  postprocess.rs             — Processor/session enums, typed config/errors, pass-through state
  postprocess/
    llm.rs                   — LlmPostProcessor with conservative and preheat sessions
prompt_lab/                  — Feature-gated prompt-lab binary in the root Cargo package
  main.rs                    — CLI entry point and module declarations
  cli.rs                     — Prompt-lab subcommands and argument parsing tests
  command.rs                 — Dataset capture, regression, and agent-review CLI assembly
  capture.rs                 — Session WAV archive worker and raw-STT sample publication
  dataset.rs                 — Versioned samples, correction, validation, and scoring identity
  metrics.rs                 — Versioned WER alignment and proper-noun matching
  production.rs              — Isolated desktop recognition for evaluation
  realtime.rs                — Realtime scenarios and assertions
  regression.rs              — Fresh full-dataset STT execution and canonical JSON reports
  review.rs                  — Coding-agent review validation and final threshold gates
docs/
  architecture/              — Module-level design docs
  plan/                      — Feature implementation plans
.github/workflows/           — CI, release, and PR automation workflows
assets/                      — App icons and bundle metadata
Cargo.toml                   — Project configuration and dependencies
config.example.json          — Example configuration template
CONTRIBUTING.md              — Contributor setup, validation, and pull request workflow
changelog                    — Project changelog
```

## Code Changes

All code changes must be submitted through a GitHub pull request against the repository’s default branch.
