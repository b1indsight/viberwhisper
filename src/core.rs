//! Process entry points, CLI workflows, configuration, and session logic.

pub mod cli;
pub mod config;
pub(crate) mod listener;
pub(crate) mod logging;
pub mod orchestrator;
pub(crate) mod recognition;
pub mod recording_session;

use std::process::ExitCode;

use anyhow::{Context, Result};
use clap::Parser;
use tracing::{error, info};

use crate::core::cli::{Cli, Commands, ConfigAction};
use crate::core::config::{ConfigDocument, ConfigStore};
use crate::ui::setup;
use crate::{audio, postprocess, text};
use recognition::{OfflineRecognizer, RecognitionConfig};

/// Settings consumed by offline transcription and final text cleanup.
#[derive(Debug)]
struct ConvertConfig {
    recognition: RecognitionConfig,
    post_process: postprocess::PostProcessConfig,
    language: Option<String>,
}

impl ConvertConfig {
    fn from_config(mut document: ConfigDocument) -> Result<Self> {
        // Conversion ignores personal vocabulary, including validation of unused entries.
        document.dictation.memory.long_term.clear();
        let recognition = RecognitionConfig::from_config(&document, false)?;
        Ok(Self {
            post_process: recognition.cleanup(&document)?,
            recognition,
            language: document.transcription.language,
        })
    }
}

/// Initializes process-wide services, parses the CLI, and runs the selected workflow.
pub fn run() -> Result<()> {
    crate::platform::initialize_dpi_awareness()?;
    if setup::run_hotkey_capture_helper_if_requested()? {
        return Ok(());
    }
    logging::init()?;

    let cli = Cli::parse();

    match cli.command {
        None => {
            run_listener_with_setup()?;
        }
        Some(Commands::Setup) => {
            setup::run_explicit()?;
        }
        Some(Commands::Config { action }) => {
            handle_config(action)?;
        }
        Some(Commands::Convert { input, output }) => {
            handle_convert(&input, output.as_deref())?;
        }
    }

    Ok(())
}

/// Starts the desktop listener directly and presents fatal startup errors without a console.
pub fn run_desktop() -> ExitCode {
    if let Err(error) = crate::platform::initialize_dpi_awareness() {
        crate::platform::report_desktop_startup_error(&error);
        return ExitCode::FAILURE;
    }
    match setup::run_hotkey_capture_helper_if_requested() {
        Ok(true) => return ExitCode::SUCCESS,
        Ok(false) => {}
        Err(_) => return ExitCode::FAILURE,
    }
    if let Err(error) = crate::platform::prepare_desktop_output() {
        let error = anyhow::Error::new(error).context("failed to prepare desktop output");
        crate::platform::report_desktop_startup_error(&error);
        return ExitCode::FAILURE;
    }

    if let Err(error) = logging::init() {
        crate::platform::report_desktop_startup_error(&error);
        return ExitCode::FAILURE;
    }

    match run_listener_with_setup() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            crate::platform::report_desktop_startup_error(&error);
            ExitCode::FAILURE
        }
    }
}

fn run_listener_with_setup() -> Result<()> {
    if let Some(config) = setup::listener_config()? {
        crate::ui::listener::run_with_config(config)?;
    }
    Ok(())
}

fn handle_config(action: ConfigAction) -> Result<()> {
    let store = ConfigStore::discover()?;
    if matches!(action, ConfigAction::Path) {
        println!("{}", store.path().display());
        return Ok(());
    }

    let mut document = store.load()?.unwrap_or_default();
    match action {
        ConfigAction::Path => unreachable!(),
        ConfigAction::Check => {
            listener::ListenerConfig::from_config(&document)?;
            println!("Configuration loaded successfully.");
        }
        ConfigAction::List => {
            println!("{:<48} Value", "Key");
            println!("{}", "-".repeat(80));
            for key in ConfigDocument::field_keys() {
                let value = document.get_field(key.as_str())?;
                println!("{:<48} {}", key.as_str(), value);
            }
        }
        ConfigAction::Get { key } => {
            println!("{}", document.get_field(&key)?);
        }
        ConfigAction::Set { key, value } => {
            let mut candidate = document.clone();
            candidate.set_field(&key, &value)?;
            store.save(&candidate)?;
            document = candidate;
            let displayed = document.get_field(&key)?;
            println!("Set {key} = {displayed}");
        }
    }
    Ok(())
}

fn handle_convert(input: &str, output: Option<&str>) -> Result<()> {
    use crate::transcriber::Transcriber;
    use postprocess::PostProcessor;
    use std::path::Path;

    info!(input, "Transcribing audio file");

    let document = ConfigStore::discover()?
        .prepare()?
        .context("configuration is missing; run setup first")?;
    let config = ConvertConfig::from_config(document)?;
    let text = match config.recognition.build_offline()? {
        OfflineRecognizer::Realtime(recognizer) => recognizer.convert(Path::new(input))?,
        OfflineRecognizer::Http(transcriber) => {
            let post_processor = PostProcessor::new(config.post_process);
            let mut chunk_texts = Vec::new();
            for chunk in audio::WavChunkReader::open(Path::new(input))? {
                chunk_texts.push(transcriber.transcribe(&chunk?)?);
            }
            let raw = text::merge_texts(&chunk_texts, config.language);
            postprocess::cleanup_or_original(raw, |text| {
                post_processor.process_text(text).map(Into::into)
            })
            .map(|processed| processed.text)
            .unwrap_or_default()
        }
    };
    match output {
        Some(path) => {
            if let Err(e) = std::fs::write(path, &text) {
                error!(path, error = %e, "Failed to write transcription output");
                return Err(e.into());
            }
            println!("Saved to: {}", path);
        }
        None => println!("{}", text),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::config::SecretSource;

    // Keep this fixture local; core/listener.rs uses the same no-secret test setup.
    struct EmptySecrets;

    impl SecretSource for EmptySecrets {
        fn get(&self, _name: &str) -> Option<String> {
            None
        }
    }

    #[test]
    fn api_configuration_defers_model_and_protocol_checks_to_requests() {
        let mut document = ConfigDocument::new(EmptySecrets);
        document.apply_bundled_prompts();
        document.inference.api.transcription.api_url = "file:///transcriptions".to_string();
        document.inference.api.transcription.model.clear();
        document.post_process.enabled = true;
        document.inference.api.post_process.api_url = Some("file:///completions".to_string());
        document.inference.api.post_process.model = Some(String::new());
        // Configuration constructs typed settings; HTTP transport and API model errors
        // belong to the request that uses them, including when cleanup is enabled.
        let config = ConvertConfig::from_config(document).unwrap();
        let RecognitionConfig::Http { transcriber, .. } = config.recognition else {
            panic!("expected HTTP")
        };
        assert!(transcriber.metadata().model.is_empty());
        assert!(matches!(
            config.post_process,
            postprocess::PostProcessConfig::Llm(_)
        ));
    }

    #[test]
    fn realtime_conversion_ignores_personal_vocabulary_and_http_cleanup() {
        let mut document = ConfigDocument::new(EmptySecrets);
        document.apply_bundled_prompts();
        document.dictation.enabled = true;
        document.dictation.memory = serde_json::from_value(serde_json::json!({
            "long_term":[{"context":"","kind":"proper_noun","text":"Codex"}]
        }))
        .unwrap();
        document.post_process.enabled = true;
        document.inference.api.post_process.api_url = Some("invalid".into());
        assert!(document.dictation.memory.validate().is_err());
        let config = ConvertConfig::from_config(document).unwrap();
        assert!(matches!(
            config.post_process,
            postprocess::PostProcessConfig::Disabled
        ));
        assert!(matches!(
            config.recognition.build_offline().unwrap(),
            OfflineRecognizer::Realtime(_)
        ));
    }

    #[test]
    fn conversion_settings_ignore_hotkeys_and_allow_unauthenticated_endpoints() {
        let mut document = ConfigDocument::new(EmptySecrets);
        document.apply_bundled_prompts();
        document.input.hold_hotkey = "not a hotkey".to_string();
        document.inference.api.transcription.api_url =
            "http://127.0.0.1:8080/v1/audio/transcriptions".to_string();
        document.transcription.language = Some("zh".to_string());
        document.post_process.enabled = true;
        document.inference.api.post_process.api_url =
            Some("http://127.0.0.1:8080/v1/chat/completions".to_string());
        document.inference.api.post_process.model = Some("local-model".to_string());
        // WAV conversion uses STT and cleanup, without requiring a valid desktop hotkey binding.
        let config = ConvertConfig::from_config(document).unwrap();
        let RecognitionConfig::Http { transcriber, .. } = config.recognition else {
            panic!("expected HTTP")
        };
        assert_eq!(config.language.as_deref(), Some("zh"));
        assert_eq!(transcriber.metadata().language.as_deref(), Some("zh"));
    }
}
