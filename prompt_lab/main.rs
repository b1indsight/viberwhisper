//! Dataset capture, prompt evaluation, and review for `prompt-lab`.

mod capture;
mod cli;
mod command;
mod dataset;
mod metrics;
mod production;
mod realtime;
mod regression;
mod review;

use capture::PromptLabCapture;
use clap::Parser;
#[cfg(test)]
use dataset::CaptureTranscription;
use dataset::{DatasetStore, ProperNounAnnotation, ReferenceStatus, ScoringDataset, SttSnapshot};
use metrics::{ProperNounScore, WerScore, score_proper_nouns, score_wer};
use regression::{
    EvaluationReport, EvaluationRequest, RunStatus, Thresholds, evaluate, evaluate_production,
};
use review::apply_review;

fn main() -> anyhow::Result<()> {
    let cli = cli::Cli::parse();
    // Keep command output machine-readable and raw model events out of the console.
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| {
                    tracing_subscriber::EnvFilter::new("prompt_lab=info,viberwhisper=info")
                })
                .add_directive("viberwhisper::model=off".parse()?),
        )
        .init();
    command::handle(cli.action)
}
