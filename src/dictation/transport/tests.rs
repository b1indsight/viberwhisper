use super::*;
use crate::dictation::test_support::{
    accept, accept_session, commit_audio, commit_segment, complete_response, declare_prefix,
    delete_audio, delete_segment, expect_event, listen, send_json, speech_frame,
};
use futures_util::{SinkExt, StreamExt};
use serde_json::json;
use tokio_tungstenite::tungstenite::Message;

#[tokio::test]
async fn recording_declares_prefix_before_audio_and_orders_final_input() {
    use crate::{core::orchestrator::SessionOrchestrator, session::SessionId};
    // Previously the first client item was audio, and all context arrived before
    // the audio reference only at stop. Exercise the actual desktop worker path.
    let (listener, mut settings) = listen().await;
    settings.memory = serde_json::from_value(json!({"long_term":[{
        "context":"project", "kind":"proper_noun", "text":"ViberWhisper"
    }]}))
    .unwrap();
    let server = tokio::spawn(async move {
        let mut socket = accept(&listener).await;
        let session = expect_event(&mut socket, "session.update").await;
        let input = &session["session"]["audio"]["input"];
        assert!(input["turn_detection"].is_null());
        assert!(input.get("transcription").is_none());
        send_json(&mut socket, json!({"type":"session.updated"})).await;
        let declared = expect_event(&mut socket, "conversation.item.create").await;
        assert_eq!(declared["item"]["role"], "user");
        let stable = declared["item"]["content"][0]["text"].as_str().unwrap();
        assert!(stable.contains("话题：project。\n人工参考词：ViberWhisper。"));
        assert!(serde_json::from_str::<Value>(stable).is_err());
        let mut item = declared["item"].clone();
        item["id"] = json!("prefix");
        item["status"] = json!("completed");
        for kind in ["conversation.item.added", "conversation.item.done"] {
            send_json(&mut socket, json!({"type":kind,"item":item})).await;
        }
        expect_event(&mut socket, "input_audio_buffer.append").await;
        commit_audio(&mut socket, "audio").await;
        let request = expect_event(&mut socket, "response.create").await;
        assert_eq!(request["response"]["conversation"], "none");
        assert_eq!(request["response"]["input"].as_array().unwrap().len(), 3);
        assert_eq!(
            request["response"]["input"][0],
            json!({"type":"item_reference","id":"prefix"})
        );
        assert_eq!(
            request["response"]["input"][2],
            json!({"type":"item_reference","id":"audio"})
        );
        assert!(
            request["response"]["input"][1]["content"][0]["text"]
                .as_str()
                .unwrap()
                .ends_with("暂无历史参考资料。")
        );
        complete_response(
            &mut socket,
            &request,
            "response",
            r#"{"memory_candidates":[],"context":"未知语境","text":"测试"}"#,
        )
        .await;
        delete_audio(&mut socket, "audio").await;
        delete_audio(&mut socket, "prefix").await;
    });
    let client = tokio::task::spawn_blocking(move || {
        let engine = SessionOrchestrator::new_realtime(settings, None, None, None).unwrap();
        let id = SessionId(0);
        engine.start_session(id).unwrap();
        engine.on_chunk_ready(id, speech_frame());
        engine.finish_for_delivery(id).unwrap().text
    });
    let (text, ()) = timeout(Duration::from_secs(10), async {
        (client.await.unwrap(), server.await.unwrap())
    })
    .await
    .unwrap();
    assert_eq!(text, "测试");
}

#[tokio::test]
async fn upload_preserves_protocol_events_in_a_bounded_queue() {
    let (listener, settings) = listen().await;
    let server = tokio::spawn(async move {
        let mut socket = accept_session(&listener).await;
        for sequence in 0..33 {
            send_json(
                &mut socket,
                json!({"type":"rate_limits.updated","sequence":sequence}),
            )
            .await;
        }
    });
    let mut connection = Connection::connect(&settings, None).await.unwrap();
    for _ in 0..32 {
        connection.receive_while_recording().await.unwrap();
    }
    assert!(
        connection
            .receive_while_recording()
            .await
            .unwrap_err()
            .to_string()
            .contains("capacity")
    );
    for sequence in 0..32 {
        assert_eq!(connection.receive().await.unwrap()["sequence"], sequence);
    }
    server.await.unwrap();
}

#[tokio::test]
async fn recording_answers_heartbeat_and_reports_server_error_before_stop() {
    use crate::{core::orchestrator::SessionOrchestrator, session::SessionId};
    let (listener, settings) = listen().await;
    let (heartbeat, answered) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(async move {
        let mut socket = accept_session(&listener).await;
        declare_prefix(&mut socket, "prefix").await;
        expect_event(&mut socket, "input_audio_buffer.append").await;
        socket
            .send(Message::Ping(b"during-recording".to_vec().into()))
            .await
            .unwrap();
        // Recording stays open awaiting Pong; stop/commit cannot service the heartbeat.
        loop {
            match timeout(Duration::from_secs(2), socket.next())
                .await
                .unwrap()
                .unwrap()
                .unwrap()
            {
                Message::Text(text) => {
                    let event: Value = serde_json::from_str(&text).unwrap();
                    assert_eq!(event["type"], "input_audio_buffer.append");
                }
                Message::Pong(payload) => {
                    assert_eq!(&payload[..], b"during-recording");
                    break;
                }
                other => panic!("unexpected frame: {other:?}"),
            }
        }
        send_json(
            &mut socket,
            json!({"type":"error","error":{"code":"test_upload_failure"}}),
        )
        .await;
        heartbeat.send(()).unwrap();
        // Keep the connection open until the client handles the error.
        while socket.next().await.is_some() {}
    });
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("memory.json");
    let engine =
        SessionOrchestrator::new_realtime(settings, None, Some(path.clone()), None).unwrap();
    let id = SessionId(42);
    engine.start_session(id).unwrap();
    engine.on_chunk_ready(id, speech_frame());
    timeout(Duration::from_secs(3), answered)
        .await
        .unwrap()
        .unwrap();
    timeout(Duration::from_secs(2), async {
        loop {
            if let Some(error) = engine.recording_error(id) {
                assert!(error.contains("test_upload_failure"));
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("server error must be observed before stop");
    assert!(engine.finish_session(id).is_err());
    assert!(!path.exists());
    server.await.unwrap();
}

#[tokio::test]
async fn cancellation_between_create_and_ack_still_cancels_the_correct_response() {
    let (listener, settings) = listen().await;
    let (ready, waiting) = tokio::sync::oneshot::channel();
    let (release, resume) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(async move {
        let mut socket = accept_session(&listener).await;
        commit_segment(&mut socket, "audio").await;
        let event = expect_event(&mut socket, "response.create").await;
        // Stop finish() while its response ID is still awaiting acknowledgement.
        ready.send(()).unwrap();
        resume.await.unwrap();
        send_json(&mut socket, json!({"type":"response.created","response":{"id":"pending-r","metadata":event["response"]["metadata"]}})).await;
        let event = expect_event(&mut socket, "response.cancel").await;
        assert_eq!(event["response_id"], "pending-r");
        send_json(
            &mut socket,
            json!({"type":"response.done","response":{"id":"pending-r","status":"cancelled"}}),
        )
        .await;
        delete_segment(&mut socket, "audio").await;
        expect_event(&mut socket, "input_audio_buffer.clear").await;
        send_json(&mut socket, json!({"type":"input_audio_buffer.cleared"})).await;
    });
    let mut connection = Connection::connect(&settings, None).await.unwrap();
    let memory = crate::dictation::memory::Memory::frozen(Default::default());
    let input = memory.prompt_input(&memory.stable_prefix(), 0);
    connection.begin(&input.stable, "cancelled").await.unwrap();
    tokio::select! {
        result = connection.finish(&input, "cancelled", 0) => panic!("unexpected completion {result:?}"),
        _ = waiting => {}
    }
    release.send(()).unwrap();
    connection.cancel().await.unwrap();
    server.await.unwrap();
}

#[tokio::test]
#[ignore = "requires an explicitly configured live Realtime service"]
async fn live_realtime_structured_multiturn() {
    let document: crate::core::config::ConfigDocument =
        serde_json::from_str(include_str!("../../../config.example.json")).unwrap();
    let settings = crate::dictation::config::DictationConfig {
        url: std::env::var("VIBERWHISPER_REALTIME_TEST_URL")
            .expect("set VIBERWHISPER_REALTIME_TEST_URL"),
        model: std::env::var("VIBERWHISPER_REALTIME_TEST_MODEL")
            .unwrap_or_else(|_| document.dictation.model.clone()),
        ..document.dictation
    };
    let key = std::env::var("REALTIME_API_KEY").ok();
    let mut connection = Connection::connect(&settings, key.as_deref())
        .await
        .unwrap();
    let mut reader = hound::WavReader::new(std::io::Cursor::new(include_bytes!(
        "../../../tests/fixtures/audio/speech.wav"
    )))
    .unwrap();
    let rate = reader.spec().sample_rate;
    let samples: Vec<i16> = reader.samples().collect::<Result<_, _>>().unwrap();
    let pcm = crate::audio::PcmResampler::new(rate, 24_000)
        .unwrap()
        .push(&samples, true)
        .unwrap();
    let memory = crate::dictation::memory::Memory::frozen(Default::default());
    let input = memory.prompt_input(&memory.stable_prefix(), 0);
    for round in 0..2 {
        let correlation = format!("live-{round}");
        connection.begin(&input.stable, &correlation).await.unwrap();
        connection.append(&pcm).await.unwrap();
        let result = connection
            .finish(&input, &correlation, pcm.len())
            .await
            .unwrap();
        assert!(!result.text.is_empty());
        connection.delete_segment().await.unwrap();
        println!(
            "round {round}: valid structured result, {} characters",
            result.text.chars().count()
        );
    }
}

#[tokio::test]
async fn recordings_reuse_connection_over_sixty_seconds_and_preserve_repetitions() {
    use crate::{core::orchestrator::SessionOrchestrator, session::SessionId};
    const PROMPT: &str = "候选完整基础提示词";
    let (listener, settings) = listen().await;
    let server = tokio::spawn(async move {
        let mut socket = accept_session(&listener).await;
        let mut uploaded = 0;
        for round in 0..4 {
            let audio = format!("audio-{round}");
            declare_prefix(&mut socket, &format!("prefix-{audio}")).await;
            uploaded += commit_audio(&mut socket, &audio).await.len();
            let request = expect_event(&mut socket, "response.create").await;
            assert_eq!(request["response"]["instructions"], PROMPT);
            // A reused socket must not keep references to an already deleted segment.
            assert_eq!(
                request["response"]["input"][0]["id"],
                format!("prefix-{audio}")
            );
            assert_eq!(request["response"]["input"][2]["id"], audio);
            complete_response(
                &mut socket,
                &request,
                &format!("response-{round}"),
                r#"{"text":"重复。","context":"测试语境","memory_candidates":[]}"#,
            )
            .await;
            delete_segment(&mut socket, &audio).await;
        }
        // Fixed replies cannot prove that hard cuts uploaded every source sample once.
        assert_eq!(uploaded, 66 * 48_000);
    });
    let settings = crate::dictation::config::DictationConfig {
        prompt: Some(PROMPT.into()),
        prompt_components: None,
        ..settings
    };
    let engine =
        std::sync::Arc::new(SessionOrchestrator::new_realtime(settings, None, None, None).unwrap());
    let mut reader = hound::WavReader::new(std::io::Cursor::new(include_bytes!(
        "../../../tests/fixtures/audio/speech.wav"
    )))
    .unwrap();
    let samples: Vec<i16> = reader.samples().collect::<Result<_, _>>().unwrap();
    for turn in 1..=2 {
        let engine = engine.clone();
        let samples = samples.clone();
        let text = tokio::task::spawn_blocking(move || {
            let id = SessionId(turn);
            let progress = crate::dictation::Progress::new(|| {});
            engine
                .start_session_with_progress(id, Some(progress.clone()))
                .unwrap();
            // Two 33-second recordings share a socket and each produces two responses.
            for _ in 0..11 {
                for frame in samples.chunks(3200) {
                    engine.on_chunk_ready(
                        id,
                        crate::audio::chunk::encode_i16_wav(frame, 16_000).unwrap(),
                    );
                }
            }
            let transcript = engine.finish_for_delivery(id).unwrap();
            assert_eq!(progress.latest(), transcript.text);
            transcript
                .confirmation
                .unwrap()
                .confirm(transcript.text.clone())
                .unwrap();
            transcript.text
        })
        .await
        .unwrap();
        assert_eq!(text, "重复。 重复。");
    }
    server.await.unwrap();
}

#[tokio::test]
async fn local_vad_frames_do_not_restart_idle_deadlines() {
    // While the next segment is unvoiced the worker wakes every 200 ms
    // for PCM, dropping the idle future before either deadline can elapse.
    let (listener, settings) = listen().await;
    let (client, _server) = tokio::join!(
        Connection::connect(&settings, None),
        accept_session(&listener)
    );
    let mut connection = client.unwrap();
    tokio::time::pause();
    for _ in 0..200 {
        let mut idle = std::pin::pin!(connection.idle());
        if let std::task::Poll::Ready(result) = futures_util::poll!(&mut idle) {
            assert!(result.unwrap_err().to_string().contains("pong timeout"));
            return;
        }
        tokio::time::advance(Duration::from_millis(200)).await;
    }
    panic!("local frames kept an unresponsive connection alive");
}

#[tokio::test(start_paused = true)]
async fn interrupted_ping_flush_queues_once_and_keeps_its_write_deadline() {
    use tokio::io::AsyncReadExt;
    use tokio_tungstenite::tungstenite::protocol::Role;

    // A one-byte pipe stalls mid-Ping. Simulate a microphone packet winning
    // the select every 200 ms while the peer is unable to receive more data.
    let (stream, mut peer) = tokio::io::duplex(1);
    let mut socket = WebSocketStream::from_raw_socket(stream, Role::Client, None).await;
    let mut ping = IdlePing {
        deadline: Instant::now() + Duration::from_secs(10),
        queued: false,
    };
    for _ in 0..50 {
        let mut send = std::pin::pin!(ping.send(&mut socket));
        assert!(futures_util::poll!(&mut send).is_pending());
        tokio::time::advance(Duration::from_millis(200)).await;
    }
    let error = ping.send(&mut socket).await.unwrap_err();
    assert!(error.to_string().contains("ping send timeout"));
    assert_eq!(Instant::now(), ping.deadline);

    // Drain the stalled socket to count actual writes, including duplicates.
    let mut wire = Vec::new();
    let (_, read) = tokio::join!(
        async move { socket.flush().await.unwrap() },
        peer.read_to_end(&mut wire)
    );
    assert_eq!(read.unwrap(), 6); // Empty client Ping with a four-byte mask.
    assert_eq!(&wire[..2], &[0x89, 0x80]);
}

#[tokio::test]
async fn idle_retires_unresponsive_connection_when_pong_times_out() {
    let (listener, settings) = listen().await;
    let (done, wait) = tokio::sync::oneshot::channel::<()>();
    let server = tokio::spawn(async move {
        let _socket = accept_session(&listener).await;
        // Leave the socket open without reading or answering Ping frames.
        let _ = wait.await;
    });
    let mut connection = Connection::connect(&settings, None).await.unwrap();
    let error = connection
        .idle_with(Duration::from_millis(20), Duration::from_millis(50))
        .await
        .unwrap_err();
    assert!(
        error.to_string().contains("pong timeout"),
        "expected idle pong timeout, got: {error:#}"
    );
    let _ = done.send(());
    server.await.unwrap();
}

#[tokio::test]
async fn idle_survives_pong_and_detects_subsequent_close() {
    let (listener, settings) = listen().await;
    let server = tokio::spawn(async move {
        let mut socket = accept_session(&listener).await;
        match timeout(Duration::from_secs(2), socket.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap()
        {
            Message::Ping(payload) => {
                socket.send(Message::Pong(payload)).await.unwrap();
            }
            other => panic!("expected idle ping, got {other:?}"),
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
        socket.close(None).await.unwrap();
    });
    let mut connection = Connection::connect(&settings, None).await.unwrap();
    let error = connection
        .idle_with(Duration::from_millis(20), Duration::from_secs(1))
        .await
        .unwrap_err();
    assert!(
        error.to_string().contains("closed"),
        "expected closed after pong, got: {error:#}"
    );
    server.await.unwrap();
}
