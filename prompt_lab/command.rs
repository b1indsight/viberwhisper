use std::fs;
use std::path::PathBuf;

use anyhow::{Context, Result};

use super::cli::{
    PromptLabCommand, PromptLabDatasetCommand, PromptLabReportCommand, PromptLabSampleCommand,
    PromptLabSampleStatus,
};
use crate::{
    DatasetStore, EvaluationReport, EvaluationRequest, PromptLabCapture, ProperNounAnnotation,
    ReferenceStatus, RunStatus, SttSnapshot, Thresholds, apply_review, evaluate,
};
use viberwhisper::development::{ConfigDocument, ConfigStore, config_dir};

fn load_config() -> Result<ConfigDocument> {
    ConfigStore::discover()?
        .load()?
        .context("configuration is missing; run setup first")
}

/// Runs the requested prompt-lab workflow with the selected dataset or report.
pub(crate) fn handle(action: PromptLabCommand) -> Result<()> {
    match action {
        PromptLabCommand::Record { dataset } => record(dataset),
        PromptLabCommand::Sample { action } => sample(action),
        PromptLabCommand::Dataset { action } => dataset(action),
        PromptLabCommand::Evaluate {
            dataset,
            prompt_file,
            no_prompt,
            realtime_cases,
            max_wer_percent,
            min_llm_score,
            min_proper_noun_percent,
            compare_to,
            output,
        } => evaluate_command(EvaluateCommand {
            dataset,
            prompt_file,
            no_prompt,
            realtime_cases,
            thresholds: Thresholds {
                max_wer_percent,
                min_llm_score,
                min_proper_noun_percent,
            },
            compare_to,
            output,
        }),
        PromptLabCommand::Report { action } => report(action),
    }
}

struct EvaluateCommand {
    dataset: PathBuf,
    prompt_file: Option<PathBuf>,
    no_prompt: bool,
    realtime_cases: Option<PathBuf>,
    thresholds: Thresholds,
    compare_to: Option<PathBuf>,
    output: Option<PathBuf>,
}

fn evaluate_command(command: EvaluateCommand) -> Result<()> {
    let candidate_from_file = command
        .prompt_file
        .as_ref()
        .map(fs::read_to_string)
        .transpose()?;
    if candidate_from_file
        .as_deref()
        .is_some_and(|prompt| prompt.trim().is_empty())
    {
        return Err(std::io::Error::other("candidate prompt file must not be empty").into());
    }
    let dataset = DatasetStore::open(command.dataset)?;
    let prior = command
        .compare_to
        .as_deref()
        .map(EvaluationReport::read)
        .transpose()?;
    let document = load_config()?;
    if command.realtime_cases.is_some() && !document.dictation.enabled {
        return Err(std::io::Error::other(
            "--realtime-cases requires the Realtime dictation backend",
        )
        .into());
    }
    let prompt = if command.no_prompt {
        Some(String::new())
    } else {
        candidate_from_file
    };
    let outcome = if let Some(path) = command.realtime_cases.as_deref() {
        // Explicit frozen-clock scenarios retain their separate diagnostic contract.
        let directory = tempfile::tempdir()?;
        let document = crate::production::prepare_config(directory.path(), &document, prompt)?;
        let mut settings = document.dictation.clone();
        settings.memory.enabled = false;
        let short_prompt = settings.short_prompt();
        let realtime = Some(crate::realtime::RealtimeRun {
            cases: crate::realtime::RealtimeCases::read(path)?,
            settings: settings.clone(),
            key: document.dictation_key(),
        });
        let transcriber = viberwhisper::development::OfflineDictation::new(
            settings,
            document.dictation_key(),
            document.transcription.language.clone(),
        )?;
        let mut stt = SttSnapshot::from(transcriber.metadata());
        stt.short_prompt = short_prompt;
        stt.input_layout = Some(viberwhisper::development::INPUT_LAYOUT.into());
        evaluate(
            &dataset,
            &transcriber,
            EvaluationRequest {
                stt,
                thresholds: command.thresholds,
                output: command.output,
                compare_to: prior,
                realtime,
            },
        )?
    } else {
        let source = config_dir().map(|path| path.join("dictation-memory.json"));
        let runner = crate::production::Runner::new(&document, prompt, source)?;
        crate::evaluate_production(
            &dataset,
            &runner,
            EvaluationRequest {
                stt: runner.stt.clone(),
                thresholds: command.thresholds,
                output: command.output,
                compare_to: prior,
                realtime: None,
            },
        )?
    };
    println!("report: {}", outcome.path.display());
    println!("status: {}", outcome.report.status.as_str());
    if let Some(realtime) = &outcome.report.realtime {
        let failed = realtime
            .steps
            .iter()
            .flat_map(|step| &step.checks)
            .filter(|check| !check.passed)
            .count();
        println!("realtime_checks_passed: {}", realtime.passed());
        println!("realtime_failed_checks: {failed}");
    }
    println!("wer_percent: {}", outcome.report.aggregates.wer.wer_percent);
    println!(
        "proper_noun_percent: {}",
        outcome.report.aggregates.proper_nouns.accuracy_percent
    );
    if outcome.report.status == RunStatus::Incomplete {
        Err(std::io::Error::other(format!(
            "evaluation completed with {} sample failure(s)",
            outcome.report.failures.len()
        ))
        .into())
    } else {
        Ok(())
    }
}

fn report(action: PromptLabReportCommand) -> Result<()> {
    match action {
        PromptLabReportCommand::ApplyReview { report, review } => {
            let report = apply_review(&report, &review)?;
            let llm = report
                .aggregates
                .llm
                .as_ref()
                .expect("applied review creates LLM aggregate");
            println!("status: {}", report.status.as_str());
            println!("llm_score: {}", llm.mean_score);
            println!(
                "meets_targets: {}",
                report
                    .meets_targets
                    .expect("complete report has gate result")
            );
            Ok(())
        }
    }
}

fn record(root: PathBuf) -> Result<()> {
    let dataset = DatasetStore::open_or_create(root)?;
    let document = load_config()?;
    viberwhisper::development::run_capture(&document, |metadata| {
        tracing::info!("Saving raw audio and transcriptions without typing text");
        Box::new(PromptLabCapture::new(
            std::sync::Arc::new(dataset),
            metadata.into(),
        ))
    })
}

fn sample(action: PromptLabSampleCommand) -> Result<()> {
    match action {
        PromptLabSampleCommand::List { dataset, status } => {
            let store = DatasetStore::open(dataset)?;
            let status = status.map(|status| match status {
                PromptLabSampleStatus::Pending => ReferenceStatus::Pending,
                PromptLabSampleStatus::Ready => ReferenceStatus::Ready,
            });
            for sample in store.list_samples(status)? {
                let status = match sample.reference.status {
                    ReferenceStatus::Pending => "pending",
                    ReferenceStatus::Ready => "ready",
                };
                println!("{}\t{}\t{}", sample.id, status, sample.audio.path);
            }
            Ok(())
        }
        PromptLabSampleCommand::Show { dataset, id } => {
            let store = DatasetStore::open(dataset)?;
            println!(
                "{}",
                serde_json::to_string_pretty(&store.load_sample(&id)?)?
            );
            Ok(())
        }
        PromptLabSampleCommand::Correct {
            dataset,
            id,
            reference,
            reference_file,
            proper_nouns_file,
        } => {
            let reference = match (reference, reference_file) {
                (Some(reference), None) => reference,
                (None, Some(path)) => fs::read_to_string(path)?,
                _ => unreachable!("clap enforces exactly one reference source"),
            };
            let proper_nouns = match proper_nouns_file {
                Some(path) => {
                    serde_json::from_slice::<Vec<ProperNounAnnotation>>(&fs::read(path)?)?
                }
                None => Vec::new(),
            };
            let store = DatasetStore::open(dataset)?;
            let sample = store.correct_sample(&id, &reference, proper_nouns)?;
            println!("{}", serde_json::to_string_pretty(&sample)?);
            Ok(())
        }
    }
}

fn dataset(action: PromptLabDatasetCommand) -> Result<()> {
    match action {
        PromptLabDatasetCommand::Validate { dataset } => {
            let store = DatasetStore::open(dataset)?;
            let report = store.validate()?;
            println!("{}", serde_json::to_string_pretty(&report)?);
            if report.issues.is_empty() {
                Ok(())
            } else {
                Err(std::io::Error::other(format!(
                    "dataset validation found {} issue(s)",
                    report.issues.len()
                ))
                .into())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validation_does_not_create_or_repair_a_dataset() {
        // A typo or incomplete copy must fail validation instead of becoming an empty dataset.
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("dataset");
        assert!(
            dataset(PromptLabDatasetCommand::Validate {
                dataset: root.clone()
            })
            .is_err()
        );
        assert!(!root.exists());

        fs::create_dir(&root).unwrap();
        assert!(
            dataset(PromptLabDatasetCommand::Validate {
                dataset: root.clone()
            })
            .is_err()
        );
        assert_eq!(fs::read_dir(&root).unwrap().count(), 0);

        DatasetStore::open_or_create(root.clone()).unwrap();
        fs::remove_dir(root.join("runs")).unwrap();
        assert!(
            dataset(PromptLabDatasetCommand::Validate {
                dataset: root.clone()
            })
            .is_err()
        );
        assert!(!root.join("runs").exists());
    }
}
