use clap::{Parser, Subcommand};

use crate::prompt_lab::PromptLabCommand;

/// ViberWhisper - voice-to-text typing utility
#[derive(Parser, Debug)]
#[command(
    name = "viberwhisper",
    version,
    about = "语音转文字输入工具，按住热键录音，释放后自动输入识别文字"
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Option<Commands>,
}

#[derive(Subcommand, Debug)]
pub enum Commands {
    /// Run the first-run setup wizard
    Setup,
    /// Manage configuration (list, read, and update settings)
    Config {
        #[command(subcommand)]
        action: ConfigAction,
    },
    /// Transcribe an audio file
    Convert {
        /// Path to the input WAV file
        input: String,
        /// Optional output path (prints to stdout by default)
        #[arg(short, long)]
        output: Option<String>,
    },
    /// Capture, correct, and evaluate STT prompt datasets
    PromptLab {
        #[command(subcommand)]
        action: PromptLabCommand,
    },
}

#[derive(Subcommand, Debug)]
pub enum ConfigAction {
    /// Show the configuration file path for the current platform
    Path,
    /// Check that the current settings can be loaded without starting services
    Check,
    /// List all configuration keys and their current values
    List,
    /// Read a configuration value
    Get {
        /// Canonical dotted key (for example, input.hold_hotkey)
        key: String,
    },
    /// Set a configuration value
    Set {
        /// Canonical dotted key
        key: String,
        /// New value
        value: String,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_cli_no_subcommand() {
        let cli = Cli::try_parse_from(["viberwhisper"]).unwrap();
        assert!(cli.command.is_none());
    }

    #[test]
    fn test_cli_convert_optional_output() {
        let cases: &[(&[&str], Option<&str>)] = &[
            (&["viberwhisper", "convert", "test.wav"], None),
            (
                &["viberwhisper", "convert", "test.wav", "--output", "out.txt"],
                Some("out.txt"),
            ),
        ];

        for &(args, expected_output) in cases {
            let cli = Cli::try_parse_from(args.iter().copied()).unwrap();
            let Some(Commands::Convert { input, output }) = cli.command else {
                panic!("Expected convert command for {args:?}");
            };
            assert_eq!(input, "test.wav");
            assert_eq!(output.as_deref(), expected_output, "args: {args:?}");
        }
    }
}
