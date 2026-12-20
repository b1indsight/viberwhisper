use super::*;
use crate::dictation::test_support::{
    accept_session, commit_segment, complete_response, delete_segment, expect_event, listen,
};
use serde_json::json;

fn seeded() -> MemorySeed {
    serde_json::from_value(
        json!({"long_term":[{"context":"project","kind":"proper_noun","text":"ViberWhisper"}]}),
    )
    .unwrap()
}

#[test]
fn replay_preserves_support_counts_and_failed_recording_rollback() {
    let seed = seeded();
    let state = Replay::new(&seed, 100);
    let trace = SegmentTrace {
        source_samples: 24_000,
        speech_samples: Some(24_000),
        prompt_input: Some(
            state
                .memory
                .prompt_input(&state.memory.stable_prefix(), 100),
        ),
        index: 0,
        input: state.snapshot(100),
        output: json!({
            "text":"ViberWhisper ready", "context":"project",
            "memory_candidates":["ViberWhisper"]
        }),
    };
    let learned = state
        .replay("first", 100, std::slice::from_ref(&trace), true)
        .unwrap();
    let snapshot = learned.snapshot(100);
    // Reports must survive serialization including flattened supported-term fields.
    assert_eq!(
        serde_json::from_value::<Snapshot>(serde_json::to_value(&snapshot).unwrap()).unwrap(),
        snapshot
    );
    assert_eq!(snapshot.contexts[0].candidates[0].supporting_recordings, 1);
    let second = SegmentTrace {
        prompt_input: Some(
            learned
                .memory
                .prompt_input(&learned.memory.stable_prefix(), 100),
        ),
        input: snapshot,
        ..trace.clone()
    };
    let twice = learned
        .replay("second", 100, std::slice::from_ref(&second), true)
        .unwrap();
    assert_eq!(
        twice.snapshot(100).contexts[0].candidates[0].supporting_recordings,
        2
    );
    let mut impossible = second.clone();
    impossible.speech_samples = Some(impossible.source_samples + 1);
    assert!(learned.replay("second", 100, &[impossible], true).is_err());
    let mut short = second.clone();
    short.speech_samples = Some(23_999);
    let input = learned
        .memory
        .prompt_input(&learned.memory.stable_prefix(), 100)
        .for_segment(short.speech_samples.unwrap());
    short.input = input.snapshot();
    short.prompt_input = Some(input);
    assert!(short.input.history_is_empty());
    let after_short = learned
        .replay("second", 100, std::slice::from_ref(&short), true)
        .unwrap();
    assert_eq!(after_short.snapshot(100), twice.snapshot(100));
    // Replay rejects a duration claiming that omitted history should have been visible.
    short.speech_samples = Some(24_000);
    assert!(learned.replay("second", 100, &[short], true).is_err());
    assert_eq!(
        learned
            .replay("second", 100, &[second], false)
            .unwrap()
            .snapshot(100),
        learned.snapshot(100)
    );
    let mut missing_input = trace.clone();
    missing_input.prompt_input = None;
    assert!(state.replay("first", 100, &[missing_input], true).is_err());
    let mut tampered = trace;
    tampered.input.contexts.clear();
    assert!(state.replay("first", 100, &[tampered], true).is_err());
}

#[test]
fn seed_budget_is_checked_before_production_trimming() {
    let mut seed = MemorySeed::default();
    for context in 0..4 {
        for term in 0..16 {
            seed.long_term.push(super::super::config::LongTerm {
                context: format!("context-{context}"),
                kind: super::super::config::TermKind::Phrase,
                text: format!("{term}{}", "词".repeat(70)),
            });
        }
    }
    assert!(seed.validate(100).is_err());
}

#[test]
fn seed_validation_rejects_observations_expiring_before_the_first_request() {
    // A scenario must not claim to seed history that production drops on initialization.
    let seed = MemorySeed {
        observations: vec![Observation::new(
            "prior-recording",
            0,
            100,
            "project",
            "历史",
            vec![],
        )],
        ..Default::default()
    };
    seed.validate(100 + 86_399).unwrap();
    assert!(
        !Replay::new(&seed, 100 + 86_399)
            .snapshot(100 + 86_399)
            .history_is_empty()
    );
    assert!(seed.validate(100 + 86_400).is_err());
}

#[tokio::test]
async fn evaluator_sends_production_snapshot_and_rolls_back_cleanup_failure() {
    for cleanup in [true, false] {
        let (listener, mut settings) = listen().await;
        settings.prompt = Some("test instructions".into());
        settings.prompt_components = None;
        let server = tokio::spawn(async move {
            let mut socket = accept_session(&listener).await;
            let declared = commit_segment(&mut socket, "audio").await;
            let event = expect_event(&mut socket, "response.create").await;
            assert_eq!(event["response"]["instructions"], "test instructions");
            let reference = event["response"]["input"][1]["content"][0]["text"]
                .as_str()
                .unwrap();
            let stable = declared["item"]["content"][0]["text"].as_str().unwrap();
            assert!(stable.contains("人工参考词：ViberWhisper。"));
            assert!(reference.ends_with("暂无历史参考资料。"));
            assert!(
                !reference.contains("ViberWhisper"),
                "vocabulary must not be repeated in dynamic history"
            );
            let text = json!({
                "text":"ViberWhisper ready", "context":"project",
                "memory_candidates":["ViberWhisper"]
            })
            .to_string();
            complete_response(&mut socket, &event, "r", &text).await;
            if cleanup {
                delete_segment(&mut socket, "audio").await;
            } else {
                socket.close(None).await.unwrap();
            }
        });
        tokio::task::spawn_blocking(move || {
            let mut evaluator = RealtimeEvaluator::new(settings, None, &seeded(), 100).unwrap();
            let before = evaluator.snapshot(100);
            let (result, traces) = evaluator.transcribe(
                Path::new(concat!(
                    env!("CARGO_MANIFEST_DIR"),
                    "/tests/fixtures/audio/speech.wav"
                )),
                "first",
                100,
                None,
            );
            assert_eq!(result.is_ok(), cleanup);
            assert_eq!(traces.len(), 1);
            assert_eq!(traces[0].input, before);
            let replay = Replay::new(&seeded(), 100)
                .replay("first", 100, &traces, cleanup)
                .unwrap();
            assert_eq!(evaluator.snapshot(100), replay.snapshot(100));
            assert_eq!(
                evaluator.snapshot(100).contexts[0].history.is_empty(),
                !cleanup
            );
        })
        .await
        .unwrap();
        server.await.unwrap();
    }
}
