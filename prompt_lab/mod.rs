//! Dataset capture, prompt evaluation, and review for `viberwhisper prompt-lab`.

mod capture;
mod cli;
mod command;
mod dataset;
mod metrics;
mod production;
mod realtime;
mod regression;
mod review;

pub(crate) use capture::PromptLabCapture;
pub(crate) use cli::PromptLabCommand;
pub(crate) use command::handle;
pub(crate) use dataset::{
    CaptureTranscription, DatasetStore, ProperNounAnnotation, ReferenceStatus, ScoringDataset,
    SttSnapshot,
};
pub(crate) use metrics::{ProperNounScore, WerScore, score_proper_nouns, score_wer};
pub(crate) use regression::{
    EvaluationReport, EvaluationRequest, RunStatus, Thresholds, evaluate, evaluate_production,
};
pub(crate) use review::apply_review;
