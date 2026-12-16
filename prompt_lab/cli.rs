//! Command-line arguments for `viberwhisper prompt-lab`.

use std::path::PathBuf;

use clap::{Subcommand, ValueEnum};

#[derive(Subcommand, Debug)]
pub enum PromptLabCommand {
    /// Record test samples using the existing tray and hotkeys
    Record {
        /// Dataset root (only one process may access it at a time)
        #[arg(long)]
        dataset: PathBuf,
    },
    /// Inspect or correct recorded samples
    Sample {
        #[command(subcommand)]
        action: PromptLabSampleCommand,
    },
    /// Run dataset-wide operations
    Dataset {
        #[command(subcommand)]
        action: PromptLabDatasetCommand,
    },
    /// Evaluate ready WAVs through desktop recognition, accepting finals in a private memory copy
    Evaluate {
        #[arg(long)]
        dataset: PathBuf,
        #[arg(long, conflicts_with = "no_prompt")]
        prompt_file: Option<PathBuf>,
        #[arg(long, conflicts_with = "prompt_file")]
        no_prompt: bool,
        /// Use the separate frozen-clock Realtime diagnostic policy instead of desktop evaluation
        #[arg(long)]
        realtime_cases: Option<PathBuf>,
        #[arg(long)]
        max_wer_percent: f64,
        #[arg(long)]
        min_llm_score: f64,
        #[arg(long)]
        min_proper_noun_percent: f64,
        #[arg(long)]
        compare_to: Option<PathBuf>,
        #[arg(long)]
        output: Option<PathBuf>,
    },
    /// Write per-sample coding-agent semantic reviews to a canonical JSON report
    Report {
        #[command(subcommand)]
        action: PromptLabReportCommand,
    },
}

#[derive(Subcommand, Debug)]
pub enum PromptLabReportCommand {
    /// Validate and apply a complete agent-review JSON document
    ApplyReview {
        #[arg(long)]
        report: PathBuf,
        #[arg(long)]
        review: PathBuf,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum PromptLabSampleStatus {
    Pending,
    Ready,
}

#[derive(Subcommand, Debug)]
pub enum PromptLabSampleCommand {
    /// List samples
    List {
        #[arg(long)]
        dataset: PathBuf,
        #[arg(long)]
        status: Option<PromptLabSampleStatus>,
    },
    /// Show a sample as JSON
    Show {
        #[arg(long)]
        dataset: PathBuf,
        id: String,
    },
    /// Write the human reference and proper-noun annotations
    Correct {
        #[arg(long)]
        dataset: PathBuf,
        id: String,
        #[arg(
            long,
            conflicts_with = "reference_file",
            required_unless_present = "reference_file"
        )]
        reference: Option<String>,
        #[arg(
            long,
            conflicts_with = "reference",
            required_unless_present = "reference"
        )]
        reference_file: Option<PathBuf>,
        /// Path to a JSON array of proper-noun annotations; omit when there are none
        #[arg(long)]
        proper_nouns_file: Option<PathBuf>,
    },
}

#[derive(Subcommand, Debug)]
pub enum PromptLabDatasetCommand {
    /// Validate the manifest, sidecars, WAV files, and summary
    Validate {
        #[arg(long)]
        dataset: PathBuf,
    },
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::cli::{Cli, Commands};
    use clap::Parser;

    #[test]
    fn parses_prompt_lab_sample_correction_inputs() {
        let cli = Cli::try_parse_from([
            "viberwhisper",
            "prompt-lab",
            "sample",
            "correct",
            "--dataset",
            "/tmp/lab",
            "sample-1-1",
            "--reference-file",
            "expected.txt",
            "--proper-nouns-file",
            "terms.json",
        ])
        .unwrap();

        let Some(Commands::PromptLab {
            action:
                PromptLabCommand::Sample {
                    action:
                        PromptLabSampleCommand::Correct {
                            dataset,
                            id,
                            reference,
                            reference_file,
                            proper_nouns_file,
                        },
                },
        }) = cli.command
        else {
            panic!("expected prompt-lab sample correct");
        };
        assert_eq!(dataset, std::path::PathBuf::from("/tmp/lab"));
        assert_eq!(id, "sample-1-1");
        assert!(reference.is_none());
        assert_eq!(
            reference_file.as_deref(),
            Some(std::path::Path::new("expected.txt"))
        );
        assert_eq!(
            proper_nouns_file.as_deref(),
            Some(std::path::Path::new("terms.json"))
        );
    }

    #[test]
    fn correction_rejects_two_reference_sources() {
        let error = Cli::try_parse_from([
            "viberwhisper",
            "prompt-lab",
            "sample",
            "correct",
            "--dataset",
            "/tmp/lab",
            "sample-1-1",
            "--reference",
            "inline",
            "--reference-file",
            "expected.txt",
        ])
        .unwrap_err();

        assert_eq!(error.kind(), clap::error::ErrorKind::ArgumentConflict);
    }

    #[test]
    fn evaluation_rejects_prompt_file_with_no_prompt() {
        let error = Cli::try_parse_from([
            "viberwhisper",
            "prompt-lab",
            "evaluate",
            "--dataset",
            "/tmp/lab",
            "--prompt-file",
            "candidate.txt",
            "--no-prompt",
            "--max-wer-percent",
            "8",
            "--min-llm-score",
            "95",
            "--min-proper-noun-percent",
            "98",
        ])
        .unwrap_err();

        assert_eq!(error.kind(), clap::error::ErrorKind::ArgumentConflict);
    }
}
