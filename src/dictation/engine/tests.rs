use super::*;
use crate::dictation::test_support::{
    accept_session, commit_audio, commit_segment, complete_response, declare_prefix,
    delete_segment, expect_event, listen, send_json, speech_frame,
};
use crate::{
    core::orchestrator::{SessionOrchestrator, SessionRoutingError},
    session::SessionId,
};
use serde_json::json;
use tokio::time::{Duration, timeout};

#[tokio::test]
async fn segment_duration_selects_saved_instructions_across_recordings() {
    use crate::dictation::test_support::accept;
    const SHORT: &str = "saved instructions";
    const NORMAL: &str = "saved instructions\nnormal-only example";
    // History switches at 1 s of speech independently of examples at 2 s. Alternating durations
    // on one connection must neither leak suppressed history nor delete stored history.
    for candidate in [None, Some("  candidate {literal}\n"), Some("")] {
        let (listener, mut settings) = listen().await;
        settings.memory = serde_json::from_value(json!({"long_term":[{
            "context":"manual", "kind":"proper_noun", "text":"ManualSentinel"
        }]}))
        .unwrap();
        let seed = super::super::evaluation::MemorySeed {
            long_term: settings.memory.long_term.clone(),
            observations: vec![super::super::memory::Observation::new(
                "prior",
                0,
                100,
                "old-topic",
                "HistorySentinel",
                vec![],
            )],
        };
        let segments = if let Some(text) = candidate {
            // Literal instructions stay unchanged on both sides of either threshold.
            settings.prompt = Some(text.into());
            settings.prompt_components = None;
            vec![(23_999, text), (24_000, text), (48_001, text)]
        } else {
            // Composition details belong to config::prompt_tests; here saved rules
            // differ from defaults so a runtime replacement cannot pass unnoticed.
            settings.prompt_components = Some(
                serde_json::from_value(json!({
                    "task":SHORT, "language":"", "numbers":"", "cleanup":"",
                    "output_format":"", "context":"", "memory":"",
                    "examples":"normal-only example"
                }))
                .unwrap(),
            );
            vec![
                (48_001, NORMAL),
                (23_999, SHORT),
                (24_000, SHORT),
                (24_001, SHORT),
                (30_000, SHORT), // 0.5 s of speech plus silence
                (36_000, SHORT), // more than 1 s of speech
                (47_999, SHORT),
                (48_000, NORMAL),
                (1200, SHORT),
                (48_001, NORMAL),
            ]
        };
        #[cfg(feature = "diagnostic-logs")]
        let (sent, mut received) = tokio::sync::mpsc::unbounded_channel();
        let requests = segments.clone();
        let server = tokio::spawn(async move {
            let mut socket = accept(&listener).await;
            let session = expect_event(&mut socket, "session.update").await;
            assert_eq!(
                session["session"]["instructions"],
                candidate.unwrap_or(NORMAL)
            );
            send_json(&mut socket, json!({"type":"session.updated"})).await;
            for (index, (length, instructions)) in requests.into_iter().enumerate() {
                let audio = format!("audio-{index}");
                let declared = super::super::test_support::declare_text(
                    &mut socket,
                    &format!("prefix-{audio}"),
                )
                .await;
                let early = super::super::test_support::declare_text(
                    &mut socket,
                    &format!("history-prefix-{audio}"),
                )
                .await;
                assert!(
                    declared["item"]["content"][0]["text"]
                        .as_str()
                        .unwrap()
                        .contains("ManualSentinel")
                );
                let uploaded = commit_audio(&mut socket, &audio).await;
                assert_eq!(uploaded.len() / 2, length.max(2400));
                #[cfg(feature = "diagnostic-logs")]
                sent.send(uploaded).unwrap();
                let request = expect_event(&mut socket, "response.create").await;
                assert_eq!(request["response"]["instructions"], instructions);
                let history = request["response"]["input"][1]["content"][0]["text"]
                    .as_str()
                    .unwrap();
                assert_eq!(early["item"]["content"][0]["text"], history);
                // The fixture starts with one VAD-negative frame. The 30k
                // sample case has extra silence; neither qualifies for history.
                if length <= 24_001 || length == 30_000 {
                    assert_eq!(history, "暂无历史参考资料。", "source samples: {length}");
                } else {
                    assert!(history.contains("HistorySentinel"));
                }
                complete_response(
                    &mut socket,
                    &request,
                    &format!("r-{index}"),
                    r#"{"text":"测试","context":"未知语境","memory_candidates":[]}"#,
                )
                .await;
                delete_segment(&mut socket, &audio).await;
            }
        });
        let mut connection = Some(Connection::connect(&settings, None).await.unwrap());
        let wav = speech_frame();
        let (rate, speech) = crate::audio::decode_mono(&wav).unwrap();
        let voice = PcmResampler::new(rate, 24_000)
            .unwrap()
            .push(&speech, true)
            .unwrap();
        let mut memory = seed.memory(100);
        for (index, (length, _)) in segments.into_iter().enumerate() {
            let mut pcm = voice[..length].to_vec();
            if length == 30_000 {
                pcm[12_000..].fill(0);
            }
            let mut recording = Recording::for_evaluation(format!("sample:duration-{index}"), 100);
            if length == 30_000 || length == 36_000 {
                recording.segmenter = Segmenter::new(24_000, 720_000, Segmentation::PauseAware)
                    .with_speech_duration();
            }
            #[cfg(feature = "diagnostic-logs")]
            let (sample, read) = crate::training::fixture();
            #[cfg(feature = "diagnostic-logs")]
            {
                let mut progress = Progress::new(|| {});
                progress.sample = Some(sample.clone());
                recording.progress = Some((progress, None));
            }
            recording
                .push(
                    &mut connection,
                    &mut memory,
                    &crate::audio::chunk::encode_i16_wav(&pcm, 24_000).unwrap(),
                )
                .await
                .unwrap();
            recording
                .finish(&mut connection, &mut memory)
                .await
                .unwrap();
            assert_eq!(recording.text(None), "测试");
            #[cfg(feature = "diagnostic-logs")]
            {
                sample.confirm("测试", "校正");
                let wav = read("测试", "校正");
                let mut reader = hound::WavReader::new(wav.as_slice()).unwrap();
                assert_eq!(reader.spec().sample_rate, 24000);
                let bytes: Vec<_> = reader
                    .samples::<i16>()
                    .flat_map(|s| s.unwrap().to_le_bytes())
                    .collect();
                assert_eq!(bytes, received.recv().await.unwrap());
            }
            let replayed = super::super::evaluation::Replay::new(&seed, 100)
                .replay(&format!("duration-{index}"), 100, &recording.traces(), true)
                .unwrap();
            assert_eq!(replayed.snapshot(100), memory.snapshot(100));
        }
        server.await.unwrap();
    }
}

#[tokio::test]
async fn pause_commits_contiguous_audio_while_fixed_conversion_keeps_one_segment() {
    use crate::audio::segment::Segmentation;
    for mode in [Segmentation::PauseAware, Segmentation::Fixed] {
        let speech = speech_frame();
        let (rate, speech) = crate::audio::decode_mono(&speech).unwrap();
        let speech = PcmResampler::new(rate, 24_000)
            .unwrap()
            .push(&speech, true)
            .unwrap();
        // Quiet after a short word would previously commit before two seconds.
        // The second word is a sub-second stop tail and must still be delivered.
        let mut pcm = speech[..14_400].to_vec();
        pcm.resize(48_000, 0);
        pcm.extend_from_slice(&speech[..19_200]);
        let (listener, settings) = listen().await;
        let server = tokio::spawn(async move {
            let mut socket = accept_session(&listener).await;
            let mut segments = Vec::new();
            for index in 0..if mode == Segmentation::Fixed { 1 } else { 2 } {
                let audio = format!("audio-{index}");
                declare_prefix(&mut socket, &format!("prefix-{audio}")).await;
                let uploaded = commit_audio(&mut socket, &audio).await;
                segments.push(
                    uploaded
                        .as_chunks::<2>()
                        .0
                        .iter()
                        .map(|s| i16::from_le_bytes(*s))
                        .collect::<Vec<_>>(),
                );
                let request = expect_event(&mut socket, "response.create").await;
                complete_response(
                    &mut socket,
                    &request,
                    &format!("r-{index}"),
                    r#"{"text":"repeat","context":"未知语境","memory_candidates":[]}"#,
                )
                .await;
                delete_segment(&mut socket, &audio).await;
            }
            segments
        });
        let mut connection = Some(Connection::connect(&settings, None).await.unwrap());
        let mut recording = Recording::new(mode);
        let mut memory = Memory::frozen(Default::default());
        for (index, packet) in pcm.chunks(8191).enumerate() {
            // A single packet can close a silent segment and start a voiced one.
            // Evidence from the second must never authorize uploading the first.
            let mut input = Vec::new();
            if mode == Segmentation::PauseAware && index == 0 {
                input.resize(30 * 24_000, 0);
            }
            input.extend_from_slice(packet);
            recording
                .push(
                    &mut connection,
                    &mut memory,
                    &crate::audio::chunk::encode_i16_wav(&input, 24_000).unwrap(),
                )
                .await
                .unwrap();
        }
        if mode == Segmentation::PauseAware {
            assert_eq!(
                recording.text(None),
                "repeat",
                "first result must arrive before stop"
            );
        }
        recording
            .finish(&mut connection, &mut memory)
            .await
            .unwrap();
        let segments = server.await.unwrap();
        assert_eq!(
            segments.concat(),
            pcm,
            "never trim, overlap or upload the next segment early"
        );
        if mode == Segmentation::PauseAware {
            assert_eq!(segments[0].len(), 48_000);
            assert_eq!(segments[1].len(), 19_200);
            assert_eq!(recording.text(None), "repeat repeat");
        }
    }
}

#[tokio::test]
async fn failed_recording_reconnects_with_a_complete_prefix_and_fresh_audio() {
    // A dropped connection invalidates both item types; the next user recording
    // must declare its entire prefix again rather than replay the interrupted upload.
    let (listener, settings) = listen().await;
    let server = tokio::spawn(async move {
        let mut socket = accept_session(&listener).await;
        let first = declare_prefix(&mut socket, "retired-prefix").await;
        expect_event(&mut socket, "input_audio_buffer.append").await;
        socket.close(None).await.unwrap();
        let mut socket = accept_session(&listener).await;
        let next = commit_segment(&mut socket, "new-audio").await;
        assert_eq!(first["item"]["content"], next["item"]["content"]);
        let request = expect_event(&mut socket, "response.create").await;
        assert_eq!(request["response"]["input"][0]["id"], "prefix-new-audio");
        assert_eq!(request["response"]["input"][2]["id"], "new-audio");
        complete_response(
            &mut socket,
            &request,
            "new-response",
            r#"{"memory_candidates":[],"context":"未知语境","text":"重试成功"}"#,
        )
        .await;
        delete_segment(&mut socket, "new-audio").await;
    });
    timeout(
        Duration::from_secs(10),
        tokio::task::spawn_blocking(move || {
            let engine = SessionOrchestrator::new_realtime(settings, None, None, None).unwrap();
            for turn in 0..2 {
                let id = SessionId(turn);
                engine.start_session(id).unwrap();
                engine.on_chunk_ready(id, speech_frame());
                let result = engine.finish_for_delivery(id);
                if turn == 0 {
                    assert!(result.is_err());
                } else {
                    assert_eq!(result.unwrap().text, "重试成功");
                }
            }
        }),
    )
    .await
    .unwrap()
    .unwrap();
    server.await.unwrap();
}

#[tokio::test]
async fn leading_silence_does_not_postpone_ping_or_pong_timeout() {
    use futures_util::StreamExt;
    use tokio_tungstenite::tungstenite::Message;

    // A user may pause before speaking on a reused socket. Leave the server
    // unread so the client must retire it despite a silent frame every 200 ms.
    let (listener, settings) = listen().await;
    let (client, mut server) = tokio::join!(
        Connection::connect(&settings, None),
        accept_session(&listener)
    );
    let mut connection = Some(client.unwrap());
    let (tx, mut frames) = async_mpsc::channel(1);
    let quiet = crate::audio::chunk::encode_i16_wav(&[0; 3200], 16_000).unwrap();
    let speech = speech_frame();
    tokio::time::pause();
    {
        let waiting = first_audible_frame(&mut connection, &mut frames);
        tokio::pin!(waiting);
        for _ in 0..200 {
            tx.try_send(quiet.clone()).unwrap();
            assert!(futures_util::poll!(&mut waiting).is_pending());
            tokio::time::advance(Duration::from_millis(200)).await;
        }
        tx.try_send(speech.clone()).unwrap();
        assert_eq!(waiting.await.unwrap().bytes(), speech.bytes());
    }
    assert!(
        connection.is_none(),
        "unanswered Ping should retire the socket"
    );
    tokio::time::resume();
    assert!(matches!(server.next().await, Some(Ok(Message::Ping(_)))));
}

#[tokio::test]
async fn empty_and_unvoiced_recordings_finish_without_a_realtime_service() {
    // A hotkey tap may capture nothing, silence or an audible click. None
    // should turn into a network failure when the service is offline.
    let (listener, settings) = listen().await;
    drop(listener);
    tokio::task::spawn_blocking(move || {
        let engine = SessionOrchestrator::new_realtime(settings, None, None, None).unwrap();
        let recordings = [vec![], vec![0; 160], vec![1000; 160], vec![1000; 16_000]];
        for (index, samples) in recordings.iter().enumerate() {
            let id = SessionId(index as u64);
            engine.start_session(id).unwrap();
            if !samples.is_empty() {
                let frame = crate::audio::chunk::encode_i16_wav(samples, 16_000).unwrap();
                assert_eq!(contains_audible_window(&frame).unwrap(), samples[0] != 0);
                engine.on_chunk_ready(id, frame);
            }
            assert!(engine.finish_for_delivery(id).unwrap().text.is_empty());
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn silence_and_empty_recordings_leave_no_prefix_for_the_next_recording() {
    // After speech, neither a full silent segment nor its tail may declare a
    // prefix. The next message on the reused socket must belong to new speech.
    let (listener, settings) = listen().await;
    let server = tokio::spawn(async move {
        let mut socket = accept_session(&listener).await;
        for id in ["initial", "voiced"] {
            let prefix = format!("prefix-{id}");
            declare_prefix(&mut socket, &prefix).await;
            let uploaded = commit_audio(&mut socket, id).await;
            if id == "voiced" {
                let (rate, speech) = crate::audio::decode_mono(&speech_frame()).unwrap();
                assert_eq!(uploaded.len(), speech.len() * 24_000 / rate as usize * 2);
            }
            let request = expect_event(&mut socket, "response.create").await;
            assert_eq!(request["response"]["input"][0]["id"], prefix);
            complete_response(
                &mut socket,
                &request,
                &format!("{id}-response"),
                r#"{"memory_candidates":[],"context":"未知语境","text":"有声音"}"#,
            )
            .await;
            delete_segment(&mut socket, id).await;
        }
    });
    timeout(
        Duration::from_secs(10),
        tokio::task::spawn_blocking(move || {
            let engine = SessionOrchestrator::new_realtime(settings, None, None, None).unwrap();
            for turn in 0..3 {
                let id = SessionId(turn);
                engine.start_session(id).unwrap();
                if turn == 0 {
                    engine.on_chunk_ready(id, speech_frame());
                    engine.on_chunk_ready(
                        id,
                        crate::audio::chunk::encode_i16_wav(&vec![0; 35 * 16_000], 16_000).unwrap(),
                    );
                } else if turn == 2 {
                    engine.on_chunk_ready(
                        id,
                        crate::audio::chunk::encode_i16_wav(&[0; 160], 16_000).unwrap(),
                    );
                    engine.on_chunk_ready(id, speech_frame());
                }
                let text = engine.finish_for_delivery(id).unwrap().text;
                assert_eq!(text, if turn == 1 { "" } else { "有声音" });
            }
        }),
    )
    .await
    .unwrap()
    .unwrap();
    server.await.unwrap();
}

#[tokio::test]
async fn silent_segments_after_disconnect_wait_for_speech_before_reconnecting() {
    // The server closes after the first word. A silent hard-limit segment
    // must not start a new request before the next word arrives.
    let (listener, settings) = listen().await;
    let server = tokio::spawn(async move {
        for id in ["first", "second"] {
            let mut socket = accept_session(&listener).await;
            commit_segment(&mut socket, id).await;
            let request = expect_event(&mut socket, "response.create").await;
            complete_response(
                &mut socket,
                &request,
                id,
                &json!({"memory_candidates":[],"context":"未知语境","text":id}).to_string(),
            )
            .await;
            delete_segment(&mut socket, id).await;
            if id == "first" {
                socket.close(None).await.unwrap();
            }
        }
    });
    let result = timeout(
        Duration::from_secs(10),
        tokio::task::spawn_blocking(move || {
            let engine =
                SessionOrchestrator::new_realtime(settings, None, None, Some("en".into())).unwrap();
            let id = SessionId(1);
            engine.start_session(id).unwrap();
            engine.on_chunk_ready(id, speech_frame());
            engine.on_chunk_ready(
                id,
                crate::audio::chunk::encode_i16_wav(&vec![0; 35 * 16_000], 16_000).unwrap(),
            );
            engine.on_chunk_ready(id, speech_frame());
            engine.finish_session(id)
        }),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(result.unwrap(), "first second");
    server.await.unwrap();
}

#[tokio::test]
async fn feedback_commits_only_confirmed_text_before_the_next_recording() {
    // Closing a preview discards its model observations. An edited confirmation
    // must be visible in the next actual request, with no race against worker jobs.
    let (listener, settings) = listen().await;
    let server = tokio::spawn(async move {
        let mut socket = accept_session(&listener).await;
        for turn in 0..5 {
            let audio = format!("audio-{turn}");
            commit_segment(&mut socket, &audio).await;
            let event = expect_event(&mut socket, "response.create").await;
            let reference = event["response"]["input"][1]["content"][0]["text"]
                .as_str()
                .unwrap();
            assert!(serde_json::from_str::<serde_json::Value>(reference).is_err());
            if turn < 2 {
                assert!(reference.ends_with("暂无历史参考资料。"));
            } else {
                assert_eq!(
                    reference.contains("- \"用ViberWhisper。\""),
                    turn == 2 || turn == 4
                );
                assert!(reference.contains("\"维伯耳语\" → \"ViberWhisper\""));
            }
            let text = json!({"text":"用维伯耳语。", "context":"项目",
                "memory_candidates":["维伯耳语"]})
            .to_string();
            complete_response(&mut socket, &event, &format!("r-{turn}"), &text).await;
            delete_segment(&mut socket, &audio).await;
        }
    });
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("memory.json");
    let engine =
        SessionOrchestrator::new_realtime(settings, None, Some(path.clone()), Some("zh".into()))
            .unwrap();
    timeout(
        Duration::from_secs(10),
        tokio::task::spawn_blocking(move || {
            for turn in 0..5 {
                let id = SessionId(turn);
                let progress = Progress::new(|| {});
                progress.set_destination(Some(if turn == 3 { 22 } else { 11 }));
                engine
                    .start_session_with_progress(id, Some(progress))
                    .unwrap();
                engine.on_chunk_ready(id, speech_frame());
                let transcript = engine.finish_for_delivery(id).unwrap();
                if turn == 0 {
                    assert!(!path.exists(), "unconfirmed memory must not be saved");
                    drop(transcript);
                } else if turn == 1 {
                    assert!(
                        !path.exists(),
                        "cancelled preview must not train the next recording"
                    );
                    transcript
                        .confirmation
                        .unwrap()
                        .confirm("用ViberWhisper。".into())
                        .unwrap();
                } else {
                    assert_eq!(transcript.text, "用ViberWhisper。");
                    // The next job starts only after the prior feedback is committed.
                    let file: serde_json::Value =
                        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
                    assert_eq!(file["observations"][0]["text"], "用ViberWhisper。");
                    drop(transcript);
                }
            }
        }),
    )
    .await
    .unwrap()
    .unwrap();
    server.await.unwrap();
}

#[tokio::test]
async fn shutdown_drains_confirmation_without_another_recording() {
    // The listener can exit while a delivery thread still owns the orchestrator.
    // Explicit shutdown must flush accepted feedback and close an unconfirmed preview.
    for confirmed in [true, false] {
        let (listener, settings) = listen().await;
        let server = tokio::spawn(async move {
            let mut socket = accept_session(&listener).await;
            commit_segment(&mut socket, "audio").await;
            let event = expect_event(&mut socket, "response.create").await;
            let text = json!({"text":"Use Cody.", "context":"项目",
                "memory_candidates":["Cody"]})
            .to_string();
            complete_response(&mut socket, &event, "r", &text).await;
            delete_segment(&mut socket, "audio").await;
        });
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("memory.json");
        let engine = Arc::new(
            SessionOrchestrator::new_realtime(settings, None, Some(path.clone()), None).unwrap(),
        );
        let delivery_owner = Arc::clone(&engine);
        timeout(
            Duration::from_secs(10),
            tokio::task::spawn_blocking(move || {
                let id = SessionId(1);
                engine.start_session(id).unwrap();
                engine.on_chunk_ready(id, speech_frame());
                let confirmation = engine
                    .finish_for_delivery(id)
                    .unwrap()
                    .confirmation
                    .unwrap();
                if confirmed {
                    confirmation.confirm("Use Codex.".into()).unwrap();
                    engine.shutdown();
                    let file: serde_json::Value =
                        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
                    assert_eq!(file["observations"][0]["text"], "Use Codex.");
                    assert_eq!(file["corrections"][0]["rule"]["to"], "Codex");
                } else {
                    engine.shutdown();
                    assert!(confirmation.confirm("Use Codex.".into()).is_err());
                    assert!(!path.exists(), "shutdown must not learn unconfirmed text");
                }
            }),
        )
        .await
        .unwrap()
        .unwrap();
        drop(delivery_owner);
        server.await.unwrap();
    }
}

#[tokio::test]
async fn shutdown_does_not_wait_for_an_in_flight_recording_response() {
    // Exiting while the service is silent must cancel network I/O, rather than
    // waiting for a response timeout while joining the memory worker.
    let (listener, settings) = listen().await;
    let (waiting, blocked) = tokio::sync::oneshot::channel();
    let (release, resume) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(async move {
        let mut socket = accept_session(&listener).await;
        commit_segment(&mut socket, "audio").await;
        expect_event(&mut socket, "response.create").await;
        waiting.send(()).unwrap();
        resume.await.unwrap();
    });
    let engine = SessionOrchestrator::new_realtime(settings, None, None, None).unwrap();
    let id = SessionId(1);
    engine.start_session(id).unwrap();
    let frame = speech_frame();
    for _ in 0..11 {
        engine.on_chunk_ready(id, frame.clone());
    }
    timeout(Duration::from_secs(10), blocked)
        .await
        .unwrap()
        .unwrap();
    timeout(
        Duration::from_secs(5),
        tokio::task::spawn_blocking(move || engine.shutdown()),
    )
    .await
    .unwrap()
    .unwrap();
    release.send(()).unwrap();
    server.await.unwrap();
}

#[tokio::test]
async fn disconnect_after_completed_response_preserves_only_validated_text() {
    for valid in [true, false] {
        let (listener, settings) = listen().await;
        let server = tokio::spawn(async move {
            let mut socket = accept_session(&listener).await;
            commit_segment(&mut socket, "audio").await;
            let event = expect_event(&mut socket, "response.create").await;
            let text = if valid {
                json!({"text":"已完成。", "context":"工作", "memory_candidates":[]}).to_string()
            } else {
                "not JSON".into()
            };
            complete_response(&mut socket, &event, "r", &text).await;
            // The service disconnects after completing transcription, before cleanup.
            socket.close(None).await.unwrap();
        });
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("memory.json");
        let engine =
            SessionOrchestrator::new_realtime(settings, None, Some(path.clone()), None).unwrap();
        let result = tokio::task::spawn_blocking(move || {
            let id = SessionId(1);
            engine.start_session(id).unwrap();
            engine.on_chunk_ready(id, speech_frame());
            engine.finish_session(id)
        })
        .await
        .unwrap();
        if valid {
            assert_eq!(result.unwrap(), "已完成。");
        } else {
            assert!(
                matches!(result, Err(SessionError::PartialFailure { partial_text, .. }) if partial_text.is_empty())
            );
        }
        assert!(!path.exists(), "unconfirmed text must not commit memory");
        server.await.unwrap();
    }
}

#[tokio::test]
async fn completed_segment_survives_faults_but_not_user_cancellation() {
    #[derive(Clone, Copy, Debug)]
    enum Stop {
        QueueOverflow,
        RecorderFailure,
        UserCancellation,
    }
    for stop in [
        Stop::QueueOverflow,
        Stop::RecorderFailure,
        Stop::UserCancellation,
    ] {
        let (listener, settings) = listen().await;
        let (waiting, blocked) = tokio::sync::oneshot::channel();
        let (release, resume) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(async move {
            let mut socket = accept_session(&listener).await;
            commit_segment(&mut socket, "audio-1").await;
            let event = expect_event(&mut socket, "response.create").await;
            let text = json!({"text":"保留这一段。", "context":"工作", "memory_candidates":[]})
                .to_string();
            complete_response(&mut socket, &event, "r1", &text).await;
            delete_segment(&mut socket, "audio-1").await;
            declare_prefix(&mut socket, "prefix-audio-2").await;
            expect_event(&mut socket, "input_audio_buffer.commit").await;
            // Hold the second commit after the first segment has been learned locally.
            // This makes backlog overflow deterministic and tests rollback of that memory.
            waiting.send(()).unwrap();
            resume.await.unwrap();
            send_json(
                &mut socket,
                json!({"type":"input_audio_buffer.committed","item_id":"audio-2"}),
            )
            .await;
            delete_segment(&mut socket, "audio-2").await;
            expect_event(&mut socket, "input_audio_buffer.clear").await;
            send_json(&mut socket, json!({"type":"input_audio_buffer.cleared"})).await;
        });
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("memory.json");
        let engine =
            SessionOrchestrator::new_realtime(settings, None, Some(path.clone()), None).unwrap();
        let id = SessionId(9);
        engine.start_session(id).unwrap();
        // Feed the 3-second fixture until two 30-second commits are reached.
        let frame = speech_frame();
        for _ in 0..21 {
            engine.on_chunk_ready(id, frame.clone());
        }
        timeout(Duration::from_secs(15), blocked)
            .await
            .unwrap()
            .unwrap();
        match stop {
            Stop::QueueOverflow => {
                let frame = crate::audio::chunk::encode_i16_wav(&[1; 3200], 16_000).unwrap();
                for _ in 0..=FRAME_QUEUE {
                    engine.on_chunk_ready(id, frame.clone());
                }
                assert!(engine.recording_error(id).unwrap().contains("capacity"));
            }
            Stop::RecorderFailure => engine.fail_session(id, "recorder overflow"),
            Stop::UserCancellation => engine.abort_session(id).unwrap(),
        }
        release.send(()).unwrap();
        let (engine, error) = timeout(
            Duration::from_secs(15),
            tokio::task::spawn_blocking(move || {
                let error = engine.finish_session(id).unwrap_err();
                (engine, error)
            }),
        )
        .await
        .unwrap()
        .unwrap();
        if matches!(stop, Stop::UserCancellation) {
            // Cancellation detaches the session: no result can reach delivery afterwards.
            assert!(matches!(
                error,
                SessionError::Routing(SessionRoutingError::NoActiveSession { .. })
            ));
        } else {
            let partial_text = match (stop, error) {
                (Stop::RecorderFailure, SessionError::InputFailure { partial_text, .. })
                | (Stop::QueueOverflow, SessionError::PartialFailure { partial_text, .. }) => {
                    partial_text
                }
                other => panic!("unexpected fault: {other:?}"),
            };
            assert_eq!(partial_text, "保留这一段。", "{stop:?}");
        }
        server.await.unwrap();
        drop(engine); // Ordinary abort cleanup runs while the application is still alive.
        assert!(
            !path.exists(),
            "failed or cancelled recording must not learn"
        );
    }
}

#[tokio::test]
async fn provisional_text_precedes_completion_but_only_validated_final_text_is_deliverable() {
    // A server can correct its streamed draft, truncate after streaming a plausible
    // sentence, or still be generating when Esc cancels a detached finalizer.
    for outcome in ["completed", "incomplete", "mismatched_final", "cancelled"] {
        let (listener, settings) = listen().await;
        let (release, resume) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(async move {
            let mut socket = accept_session(&listener).await;
            commit_segment(&mut socket, "audio").await;
            let request = expect_event(&mut socket, "response.create").await;
            send_json(&mut socket, json!({"type":"response.created","response":{"id":"r","metadata":request["response"]["metadata"]}})).await;
            let delta = json!({"type":"response.output_text.delta", "event_id":"draft", "response_id":"r", "output_index":0, "content_index":0,
                "delta":r#"{"memory_candidates":["must stay hidden"],"text":"我们明天下午去北京。"#});
            send_json(&mut socket, delta.clone()).await;
            send_json(&mut socket, delta).await; // Replayed events cannot duplicate the body.
            resume.await.unwrap(); // No completion is sent until the consumer sees the draft.
            if outcome == "cancelled" {
                let event = expect_event(&mut socket, "response.cancel").await;
                assert_eq!(event["response_id"], "r");
                send_json(
                    &mut socket,
                    json!({"type":"response.done","response":{"id":"r","status":"cancelled"}}),
                )
                .await;
                delete_segment(&mut socket, "audio").await;
                expect_event(&mut socket, "input_audio_buffer.clear").await;
                send_json(&mut socket, json!({"type":"input_audio_buffer.cleared"})).await;
            } else {
                let text = json!({"text":"我们明天上午去上海。"}).to_string();
                send_json(&mut socket, json!({"type":"response.output_text.done","response_id":"r","output_index":0,"content_index":0,"text":text})).await;
                let status = if outcome == "mismatched_final" {
                    "completed"
                } else {
                    outcome
                };
                let completed_text = if outcome == "mismatched_final" {
                    r#"{"text":"different final"}"#
                } else {
                    &text
                };
                send_json(&mut socket, json!({"type":"response.done","response":{"id":"r","status":status,"output":[{"content":[{"type":"output_text","text":completed_text}]}]}})).await;
                if outcome == "completed" {
                    delete_segment(&mut socket, "audio").await;
                }
            }
        });
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("memory.json");
        let engine = Arc::new(
            SessionOrchestrator::new_realtime(
                settings,
                None,
                Some(path.clone()),
                Some("zh".into()),
            )
            .unwrap(),
        );
        let (notify, mut updates) = tokio::sync::mpsc::channel(1);
        let progress = super::Progress::new(move || {
            let _ = notify.try_send(());
        });
        let id = SessionId(1);
        engine
            .start_session_with_progress(id, Some(progress.clone()))
            .unwrap();
        engine.on_chunk_ready(id, speech_frame());
        let finalizer = engine.clone();
        let finished = tokio::task::spawn_blocking(move || finalizer.finish_for_delivery(id));
        timeout(Duration::from_secs(5), updates.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(progress.latest(), "我们明天下午去北京。");
        assert!(
            !finished.is_finished(),
            "a delta must not finish recognition"
        );
        assert!(!path.exists(), "provisional text must not be learned");
        if outcome == "cancelled" {
            progress.cancel();
        }
        release.send(()).unwrap();
        let result = timeout(Duration::from_secs(5), finished)
            .await
            .unwrap()
            .unwrap();
        match (outcome, result) {
            ("completed", Ok(transcript)) => {
                assert_eq!(transcript.text, "我们明天上午去上海。");
                assert_eq!(progress.latest(), transcript.text);
                drop(transcript); // No confirmation: no history/memory side effect.
            }
            ("cancelled", Err(SessionError::Cancelled)) => {}
            (
                "incomplete" | "mismatched_final",
                Err(SessionError::PartialFailure { partial_text, .. }),
            ) => {
                assert!(partial_text.is_empty())
            }
            other => panic!("unexpected stream outcome: {other:?}"),
        }
        engine.shutdown();
        assert!(!path.exists());
        server.await.unwrap();
    }
}

#[tokio::test]
async fn stale_reused_connection_reconnects_before_first_upload() {
    // When an idle connection dies between recordings before any audio is uploaded,
    // the next recording must transparently reconnect instead of failing.
    let (listener, settings) = listen().await;
    let server = tokio::spawn(async move {
        let mut first = accept_session(&listener).await;
        commit_segment(&mut first, "audio-0").await;
        let request = expect_event(&mut first, "response.create").await;
        complete_response(
            &mut first,
            &request,
            "r-0",
            r#"{"text":"第一次。","context":"未知语境","memory_candidates":[]}"#,
        )
        .await;
        delete_segment(&mut first, "audio-0").await;
        // Close the idle socket when the next recording tries to declare its prefix.
        let _ = expect_event(&mut first, "conversation.item.create").await;
        first.close(None).await.unwrap();

        let mut second = accept_session(&listener).await;
        commit_segment(&mut second, "audio-1").await;
        let request = expect_event(&mut second, "response.create").await;
        complete_response(
            &mut second,
            &request,
            "r-1",
            r#"{"text":"重连成功。","context":"未知语境","memory_candidates":[]}"#,
        )
        .await;
        delete_segment(&mut second, "audio-1").await;
    });
    timeout(
        Duration::from_secs(10),
        tokio::task::spawn_blocking(move || {
            let engine = SessionOrchestrator::new_realtime(settings, None, None, None).unwrap();
            engine.start_session(SessionId(1)).unwrap();
            engine.on_chunk_ready(SessionId(1), speech_frame());
            let first = engine.finish_for_delivery(SessionId(1)).unwrap();
            assert_eq!(first.text, "第一次。");
            drop(first);

            engine.start_session(SessionId(2)).unwrap();
            engine.on_chunk_ready(SessionId(2), speech_frame());
            let second = engine.finish_for_delivery(SessionId(2)).unwrap();
            assert_eq!(second.text, "重连成功。");
            drop(second);
        }),
    )
    .await
    .unwrap()
    .unwrap();
    server.await.unwrap();
}

#[tokio::test]
async fn malformed_segment_response_does_not_block_subsequent_segments() {
    check_first_segment("not valid json", None).await;
}

#[tokio::test]
async fn repaired_json_survives_into_the_next_segment() {
    check_first_segment(
        r#"{"text":"第一段修复。","context":"事件"#,
        Some("第一段修复。第二段成功。"),
    )
    .await;
}

#[tokio::test]
async fn labelled_text_survives_into_the_next_segment() {
    check_first_segment("text: 怎么说呢？", Some("怎么说呢？第二段成功。")).await;
}

async fn check_first_segment(first: &'static str, expected: Option<&'static str>) {
    let wav = speech_frame();
    let (rate, speech) = crate::audio::decode_mono(&wav).unwrap();
    let mut pcm = speech.clone();
    pcm.extend(vec![0; rate as usize * 2]);
    pcm.extend(speech);

    let (listener, settings) = listen().await;
    let server = tokio::spawn(async move {
        let mut socket = accept_session(&listener).await;
        for (index, body) in [
            first,
            r#"{"text":"第二段成功。","context":"工作","memory_candidates":[]}"#,
        ]
        .into_iter()
        .enumerate()
        {
            let audio = format!("audio-{index}");
            commit_segment(&mut socket, &audio).await;
            let request = expect_event(&mut socket, "response.create").await;
            complete_response(&mut socket, &request, &format!("r-{index}"), body).await;
            delete_segment(&mut socket, &audio).await;
        }
        // The connection stays synchronized for the next recording too.
        commit_segment(&mut socket, "audio-next").await;
        let request = expect_event(&mut socket, "response.create").await;
        complete_response(
            &mut socket,
            &request,
            "r-next",
            r#"{"text":"后续正常。","context":"未知语境","memory_candidates":[]}"#,
        )
        .await;
        delete_segment(&mut socket, "audio-next").await;
    });

    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("memory.json");
    let engine =
        SessionOrchestrator::new_realtime(settings, None, Some(path.clone()), Some("zh".into()))
            .unwrap();
    timeout(
        Duration::from_secs(15),
        tokio::task::spawn_blocking(move || {
            let id = SessionId(1);
            engine.start_session(id).unwrap();
            for frame in pcm.chunks(rate as usize / 5) {
                engine.on_chunk_ready(
                    id,
                    crate::audio::chunk::encode_i16_wav(frame, rate).unwrap(),
                );
            }
            let result = engine.finish_for_delivery(id);
            if let Some(expected) = expected {
                assert_eq!(result.unwrap().text, expected);
            } else {
                let SessionError::PartialFailure {
                    errors,
                    partial_text,
                } = result.unwrap_err()
                else {
                    panic!("expected PartialFailure with second segment text");
                };
                assert_eq!(errors.len(), 1);
                assert_eq!(errors[0].0, 0);
                assert_eq!(partial_text, "第二段成功。");
                assert!(!path.exists(), "partial failure must not learn memory");
            }

            let next = SessionId(2);
            engine.start_session(next).unwrap();
            engine.on_chunk_ready(next, speech_frame());
            assert_eq!(engine.finish_for_delivery(next).unwrap().text, "后续正常。");
        }),
    )
    .await
    .unwrap()
    .unwrap();
    server.await.unwrap();
}
