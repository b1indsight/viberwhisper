use std::sync::Arc;

use anyhow::Result;
use tracing::{info, warn};

use crate::audio;
use crate::core::listener::{ListenerConfig, RecordingConfig};
use crate::core::recording_session::{RecordingState, SessionEvent};
use crate::history::HistoryStore;
use crate::platform::PlatformAction;
use crate::postprocess::PostProcessor;
use crate::prompt_lab::{DatasetStore, PromptLabCapture, SttSnapshot};

mod event_loop;
mod permission;

#[cfg(feature = "integration")]
pub(super) use crate::core::recognition::finish_transcription;

fn platform_session_event(action: PlatformAction, state: &RecordingState) -> Option<SessionEvent> {
    match action {
        PlatformAction::HoldPressed if matches!(state, RecordingState::Idle) => {
            Some(SessionEvent::StartRequested)
        }
        PlatformAction::HoldReleased => {
            let RecordingState::Recording { session_id } = state else {
                return None;
            };
            info!(
                session_id = session_id.0,
                reason = "hold_released",
                "Recording stop requested"
            );
            Some(SessionEvent::StopRequested)
        }
        PlatformAction::ToggleRecording => toggle_session_event(state),
        PlatformAction::ExitRequested => Some(SessionEvent::ShutdownRequested),
        _ => None,
    }
}

fn toggle_session_event(state: &RecordingState) -> Option<SessionEvent> {
    match state {
        RecordingState::Idle => Some(SessionEvent::StartRequested),
        RecordingState::Recording { session_id } => {
            info!(
                session_id = session_id.0,
                reason = "toggle",
                "Recording stop requested"
            );
            Some(SessionEvent::StopRequested)
        }
        _ => None,
    }
}

/// Runs the listener using an already resolved workflow configuration.
pub(crate) fn run_with_config(config: ListenerConfig) -> Result<()> {
    let post_processor = PostProcessor::new_desktop(
        config.post_process,
        config.memory,
        crate::core::config::config_dir().map(|path| path.join("dictation-memory.json")),
        config.language,
    )?;
    run_with_mode(config.recording, ListenerMode::Delivery(post_processor))
}

pub(crate) fn run_capture(config: RecordingConfig, store: DatasetStore) -> Result<()> {
    run_with_mode(config, ListenerMode::Capture(Arc::new(store)))
}

enum ListenerMode {
    Delivery(PostProcessor),
    Capture(Arc<DatasetStore>),
}

fn run_with_mode(config: RecordingConfig, mode: ListenerMode) -> Result<()> {
    use std::sync::Arc;

    use audio::AudioRecorder;
    use event_loop::{AppEvent, ListenerApplication, ListenerOutput};
    use winit::event_loop::{ControlFlow, EventLoop};

    use crate::platform::NativePlatform;

    info!("ViberWhisper voice-to-text listener starting");

    let capture_stt = match &mode {
        ListenerMode::Delivery(_) => None,
        ListenerMode::Capture(_) => Some(SttSnapshot::from(
            config
                .recognition
                .metadata()
                .expect("raw capture uses HTTP STT"),
        )),
    };
    let streaming = config.recognition.is_realtime();
    let pause_aware = !streaming && matches!(mode, ListenerMode::Delivery(_));

    let event_loop = EventLoop::<AppEvent>::with_user_event().build()?;
    event_loop.set_control_flow(ControlFlow::Wait);
    let proxy = event_loop.create_proxy();
    let orchestrator = Arc::new(config.recognition.build()?);

    let platform_proxy = proxy.clone();
    let mut platform = NativePlatform::start(&config.hotkeys, move |event| {
        let _ = platform_proxy.send_event(AppEvent::Platform(event));
    })?;
    let output = match mode {
        ListenerMode::Delivery(post_process) => {
            let history_store = HistoryStore::discover()
                .inspect_err(|error| warn!(%error, "Transcription history is unavailable"))
                .ok();
            let recent_history = history_store
                .as_ref()
                .and_then(|store| {
                    store
                        .load_recent()
                        .inspect_err(
                            |error| warn!(%error, "Ignoring unusable transcription history"),
                        )
                        .ok()
                })
                .unwrap_or_default();
            platform.tray.set_history(recent_history);
            ListenerOutput::delivery(platform.text_typer(), post_process, history_store)
        }
        ListenerMode::Capture(store) => ListenerOutput::capture(
            PromptLabCapture::new(store),
            capture_stt.expect("capture mode snapshots STT metadata"),
        ),
    };

    let audio_proxy = proxy.clone();
    let mut recorder = AudioRecorder::with_config(&config.audio, move |session_id| {
        let _ = audio_proxy.send_event(AppEvent::AudioChunkAvailable { session_id });
    });
    if streaming {
        recorder.enable_streaming_frames();
    } else if pause_aware {
        recorder.enable_pause_aware_segments();
    }

    info!("System tray icon started");

    if matches!(output, ListenerOutput::Capture { .. }) {
        info!(
            "Prompt-lab capture mode enabled; audio and raw STT results will be saved without typing text"
        );
    }

    if let Some(binding) = config.hotkeys.hold {
        info!(
            mode = "hold",
            hotkey = binding.canonical,
            "Recording hotkey enabled"
        );
    }
    if let Some(binding) = config.hotkeys.toggle {
        info!(
            mode = "toggle",
            hotkey = binding.canonical,
            "Recording hotkey enabled"
        );
    }
    info!("Listener ready; press Ctrl+C to exit");

    let mut application = ListenerApplication::new(recorder, orchestrator, platform, output, proxy);
    application.refresh_input_devices();
    event_loop.run_app(&mut application)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::platform_session_event;
    use crate::core::recording_session::{RecordingState, SessionEvent};
    use crate::platform::PlatformAction;
    use crate::session::SessionId;

    #[test]
    fn hold_release_can_stop_a_toggle_recording() {
        use crate::core::recording_session::RecordingSessionMachine;

        let mut machine = RecordingSessionMachine::new();
        let start =
            platform_session_event(PlatformAction::ToggleRecording, machine.state()).unwrap();
        machine.handle(start);
        let RecordingState::Starting { session_id } = *machine.state() else {
            panic!("toggle did not start recording");
        };
        machine.handle(SessionEvent::SessionStarted { session_id });
        // The press is ignored, but the matching release still requests stop.
        assert_eq!(
            platform_session_event(PlatformAction::HoldPressed, machine.state()),
            None
        );
        let release =
            platform_session_event(PlatformAction::HoldReleased, machine.state()).unwrap();
        machine.handle(release);
        assert_eq!(*machine.state(), RecordingState::Stopping { session_id });
    }

    #[test]
    fn platform_actions_are_state_aware() {
        let idle = RecordingState::Idle;
        let recording = RecordingState::Recording {
            session_id: SessionId(1),
        };
        let starting = RecordingState::Starting {
            session_id: SessionId(2),
        };

        assert_eq!(
            platform_session_event(PlatformAction::HoldPressed, &idle),
            Some(SessionEvent::StartRequested)
        );
        assert_eq!(
            platform_session_event(PlatformAction::HoldReleased, &recording),
            Some(SessionEvent::StopRequested)
        );
        assert_eq!(
            platform_session_event(PlatformAction::ToggleRecording, &idle),
            Some(SessionEvent::StartRequested)
        );
        assert_eq!(
            platform_session_event(PlatformAction::ToggleRecording, &recording),
            Some(SessionEvent::StopRequested)
        );
        assert_eq!(
            platform_session_event(PlatformAction::ExitRequested, &idle),
            Some(SessionEvent::ShutdownRequested)
        );
        assert_eq!(
            platform_session_event(PlatformAction::HoldPressed, &recording),
            None
        );
        assert_eq!(
            platform_session_event(PlatformAction::HoldReleased, &idle),
            None
        );
        assert_eq!(
            platform_session_event(PlatformAction::ToggleRecording, &starting),
            None
        );
    }
}
