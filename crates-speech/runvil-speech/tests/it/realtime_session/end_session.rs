//! WebSocket admission, transcription and session termination.

use std::net::SocketAddr;
use std::time::Duration;

use axum::Router;
use axum::extract::State;
use axum::extract::ws::WebSocketUpgrade;
use axum::http::StatusCode;
use axum::routing::get;
use futures_util::{SinkExt as _, StreamExt as _};
use runvil_speech::test_fixtures::{ScriptedDecoder, ScriptedModelFactory, scripted_service};
use runvil_speech::{ErrorCode, SpeechEndpoint};
use serde_json::Value;
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

use super::{capture_debug_logs, encoded, update};

const FRAME_DEADLINE: Duration = Duration::from_secs(5);
const CAPTION_WORDS: &str = "confidential caption words";
const FINAL_WORDS: &str = "confidential final words";

type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;

#[expect(
    clippy::expect_used,
    reason = "the helper fails the test when the server stops answering"
)]
async fn next_frame(socket: &mut Socket) -> Message {
    tokio::time::timeout(FRAME_DEADLINE, socket.next())
        .await
        .expect("a server frame arrives before the deadline")
        .expect("the server keeps the socket open until it closes it")
        .expect("the server frame is valid")
}

#[expect(
    clippy::expect_used,
    reason = "the helper fails the test on a non-JSON frame"
)]
async fn next_event(socket: &mut Socket) -> Value {
    let Message::Text(text) = next_frame(socket).await else {
        panic!("the server sends JSON text before it closes");
    };
    serde_json::from_str(text.as_str()).expect("the server frame is JSON")
}

#[expect(
    clippy::expect_used,
    reason = "the helper fails the test when the client event cannot be sent"
)]
async fn send(socket: &mut Socket, event: Value) {
    socket
        .send(Message::Text(event.to_string().into()))
        .await
        .expect("the client event sends");
}

async fn next_of_type(socket: &mut Socket, expected: &str) -> Value {
    loop {
        let event = next_event(socket).await;
        if event["type"] == expected {
            return event;
        }
    }
}

#[expect(
    clippy::expect_used,
    reason = "the loopback server must bind before making requests"
)]
async fn serve(routes: Router) -> (SocketAddr, tokio::task::JoinHandle<std::io::Result<()>>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("the test server binds");
    let address = listener.local_addr().expect("the server has an address");
    let server = tokio::spawn(axum::serve(listener, routes).into_future());
    (address, server)
}

#[tokio::test]
async fn a_failed_session_logs_one_error_line_without_transcript_text() {
    let (logs, _logs_guard) = capture_debug_logs();
    let interim = ScriptedDecoder::new();
    interim.push_text(CAPTION_WORDS);
    let final_decoder = ScriptedDecoder::new();
    final_decoder.push_text(FINAL_WORDS);
    let mut service = scripted_service(
        ScriptedModelFactory::new(interim).with_final(final_decoder),
        15,
        50,
    )
    .expect("scripted generation starts");
    service.fail_realtime_finish_ready();
    let (address, server) = serve(service.routes()).await;
    let (mut socket, _) = tokio_tungstenite::connect_async(format!(
        "ws://{address}/v1/realtime?intent=transcription"
    ))
    .await
    .expect("the WebSocket upgrades");

    next_of_type(&mut socket, "session.created").await;
    send(
        &mut socket,
        serde_json::from_str(&update("", true)).expect("update parses"),
    )
    .await;
    next_of_type(&mut socket, "session.updated").await;
    send(
        &mut socket,
        serde_json::json!({
            "type": "input_audio_buffer.append",
            "audio": encoded(&vec![16_384; 24_000])
        }),
    )
    .await;
    let hypothesis = next_of_type(
        &mut socket,
        "conversation.item.input_audio_transcription.hypothesis",
    )
    .await;
    assert_eq!(
        hypothesis["transcript"], CAPTION_WORDS,
        "the session holds transcript text before it fails"
    );
    send(
        &mut socket,
        serde_json::json!({"type": "input_audio_buffer.commit"}),
    )
    .await;

    let error = next_of_type(&mut socket, "error").await;
    assert_eq!(error["error"]["type"], "server_error", "{error}");
    assert!(
        error["error"]["message"]
            .as_str()
            .is_some_and(|text| text.starts_with("Speech session ended.")),
        "{error}"
    );
    let Message::Close(Some(frame)) = next_frame(&mut socket).await else {
        panic!("the error event is followed by a close frame with a code");
    };
    assert_eq!(u16::from(frame.code), 1011, "{frame:?}");
    assert_eq!(frame.reason.as_str(), "speech session ended");

    let lines = logs.lines_containing("ERROR");
    let [line] = lines.as_slice() else {
        panic!("the ended session logs exactly one error line: {lines:?}");
    };
    assert!(
        line.contains("internal_error"),
        "the line names the error code: {line}"
    );
    assert_eq!(
        logs.lines_containing("confidential"),
        Vec::<String>::new(),
        "no log line carries transcript text"
    );
    server.abort();
    service.shutdown();
}

#[expect(
    clippy::expect_used,
    reason = "a refused upgrade must report its HTTP status"
)]
async fn refused(address: SocketAddr, route: &str, expected: StatusCode) {
    let error = tokio_tungstenite::connect_async(format!("ws://{address}{route}"))
        .await
        .expect_err("upgrade refused");
    let tokio_tungstenite::tungstenite::Error::Http(response) = error else {
        panic!("expected an HTTP response, got {error}");
    };
    assert_eq!(response.status(), expected);
}

#[tokio::test]
async fn application_upgrade_shares_admission_and_transcribes_without_a_gateway() {
    let decoder = ScriptedDecoder::new();
    decoder.push_text("Local dictation");
    let service = scripted_service(
        ScriptedModelFactory::new(ScriptedDecoder::new()).with_final(decoder),
        15,
        600_000,
    )
    .expect("start scripted service");
    let app = Router::new()
        .route(
            "/dictate",
            get(
                |State(speech): State<SpeechEndpoint>, ws: WebSocketUpgrade| async move {
                    speech.upgrade_realtime(ws)
                },
            ),
        )
        .with_state(service.clone())
        .merge(service.routes());
    let (address, server) = serve(app).await;
    refused(address, "/v1/realtime", StatusCode::BAD_REQUEST).await;
    let (mut socket, _) = tokio_tungstenite::connect_async(format!("ws://{address}/dictate"))
        .await
        .expect("application selects transcription");
    assert_eq!(next_event(&mut socket).await["type"], "session.created");

    let sessions: Vec<_> = (1..super::SESSION_CAPACITY)
        .map(|_| service.open_session().expect("remaining session slot"))
        .collect();
    assert_eq!(
        service.open_session().expect_err("full").code,
        ErrorCode::Overloaded
    );
    for route in ["/dictate", "/v1/realtime?intent=transcription"] {
        refused(address, route, StatusCode::TOO_MANY_REQUESTS).await;
    }
    drop(sessions);

    send(
        &mut socket,
        serde_json::from_str(&update("", true)).expect("session update"),
    )
    .await;
    assert_eq!(next_event(&mut socket).await["type"], "session.updated");
    send(
        &mut socket,
        serde_json::json!({
            "type": "input_audio_buffer.append", "audio": encoded(&vec![16_384; 24_000])
        }),
    )
    .await;
    send(
        &mut socket,
        serde_json::json!({"type": "input_audio_buffer.commit"}),
    )
    .await;
    let receipt = next_event(&mut socket).await;
    assert_eq!(receipt["type"], "input_audio_buffer.committed");
    let completion = next_of_type(
        &mut socket,
        "conversation.item.input_audio_transcription.completed",
    )
    .await;
    assert_eq!(completion["item_id"], receipt["item_id"]);
    assert_eq!(completion["transcript"], "Local dictation");

    socket
        .send(Message::Ping(b"live".to_vec().into()))
        .await
        .expect("send ping");
    assert_eq!(
        next_frame(&mut socket).await,
        Message::Pong(b"live".to_vec().into())
    );
    socket.close(None).await.expect("send close");
    assert!(matches!(next_frame(&mut socket).await, Message::Close(_)));
    service.shutdown_async().await.expect("stop service");
    refused(address, "/dictate", StatusCode::SERVICE_UNAVAILABLE).await;
    server.abort();
}

#[tokio::test]
async fn shutdown_does_not_wait_for_an_unpublished_upgrade_response() {
    let service = scripted_service(
        ScriptedModelFactory::new(ScriptedDecoder::new()).with_final(ScriptedDecoder::new()),
        15,
        500,
    )
    .expect("start scripted service");
    let app = Router::new()
        .route(
            "/dictate",
            get(
                |State(speech): State<SpeechEndpoint>, ws: WebSocketUpgrade| async move {
                    let response = speech.upgrade_realtime(ws);
                    // Until this handler returns, Axum cannot finish the upgrade.
                    tokio::time::timeout(FRAME_DEADLINE, speech.shutdown_async())
                        .await
                        .expect("shutdown does not depend on the handshake")
                        .expect("workers stop");
                    response
                },
            ),
        )
        .with_state(service.clone());
    let (address, server) = serve(app).await;
    let (mut socket, _) = tokio_tungstenite::connect_async(format!("ws://{address}/dictate"))
        .await
        .expect("upgrade response released after shutdown");
    assert!(!service.status().ready());
    let Message::Close(Some(frame)) = next_frame(&mut socket).await else {
        panic!("the service closes the socket without starting a session");
    };
    assert_eq!(u16::from(frame.code), 1001);
    server.abort();
}

#[tokio::test]
async fn websocket_bursts_preserve_append_errors_and_command_boundaries() {
    let decoder = ScriptedDecoder::new();
    decoder.push_text("after clear");
    let service = scripted_service(
        ScriptedModelFactory::new(ScriptedDecoder::new()).with_final(decoder),
        15,
        600_000,
    )
    .expect("start service");
    let (address, server) = serve(service.routes()).await;
    let (mut socket, _) = tokio_tungstenite::connect_async(format!(
        "ws://{address}/v1/realtime?intent=transcription"
    ))
    .await
    .expect("upgrade");
    assert_eq!(next_event(&mut socket).await["type"], "session.created");

    let append = serde_json::json!({
        "type": "input_audio_buffer.append",
        "audio": encoded(&[16_384; 480]),
    });
    let invalid = |id: &str| {
        serde_json::json!({
            "type": "input_audio_buffer.append", "audio": "!", "event_id": id
        })
    };
    let mut burst = vec![
        append.clone(),
        invalid("first"),
        append.clone(),
        invalid("second"),
        serde_json::json!({"type": "input_audio_buffer.clear"}),
    ];
    // One second of speech spans several batches. Only frames after the clear count.
    burst.extend(std::iter::repeat_n(append, 50));
    burst.push(serde_json::json!({"type": "input_audio_buffer.commit"}));
    for event in burst {
        socket
            .feed(Message::Text(event.to_string().into()))
            .await
            .expect("queue frame");
    }
    socket.flush().await.expect("send burst");

    for id in ["first", "second"] {
        let error = next_event(&mut socket).await;
        assert_eq!(error["error"]["event_id"], id);
        assert_eq!(error["error"]["code"], "invalid_base64_audio");
    }
    assert_eq!(
        next_event(&mut socket).await["type"],
        "input_audio_buffer.cleared"
    );
    assert_eq!(
        next_event(&mut socket).await["type"],
        "input_audio_buffer.committed"
    );
    assert_eq!(
        next_event(&mut socket).await["type"],
        "conversation.item.created"
    );
    let final_event = next_event(&mut socket).await;
    assert_eq!(
        final_event["type"],
        "conversation.item.input_audio_transcription.completed"
    );
    assert_eq!(final_event["transcript"], "after clear");
    assert_eq!(final_event["usage"]["seconds"], 1.0);
    socket.close(None).await.expect("close");
    service.shutdown_async().await.expect("stop service");
    server.abort();
}
