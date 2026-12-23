//! Measure the WebSocket and multipart routes with scripted decoders.
use axum::body::{Body, Bytes};
use axum::http::Request;
use base64::Engine as _;
use futures_util::{SinkExt as _, StreamExt as _};
use runvil_speech::test_fixtures::{ScriptedDecoder, ScriptedModelFactory, scripted_service};
use std::time::Instant;
use tokio_tungstenite::tungstenite::Message;
use tower::ServiceExt as _;

#[cfg(count_allocations)]
mod counter;

async fn measure<T>(case: &str, iteration: usize, work: impl Future<Output = T>) -> T {
    #[cfg(count_allocations)]
    counter::reset();
    let start = Instant::now();
    let result = work.await;
    let ns = start.elapsed().as_nanos();
    if iteration != 0 {
        #[cfg(count_allocations)]
        {
            let [calls, resizes, bytes] = counter::read();
            println!("{case},{iteration},{ns},{calls},{resizes},{bytes}");
        }
        #[cfg(not(count_allocations))]
        println!("{case},{iteration},{ns},,,");
    }
    result
}

async fn websocket(repeats: usize) {
    let factory =
        ScriptedModelFactory::new(ScriptedDecoder::new()).with_final(ScriptedDecoder::new());
    let service = scripted_service(factory, 15, 600_000).unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let routes = service.routes();
    let server = tokio::spawn(async move { axum::serve(listener, routes).await.unwrap() });
    let url = format!("ws://{addr}/v1/realtime?intent=transcription");
    let (mut socket, _) = tokio_tungstenite::connect_async_with_config(url, None, true)
        .await
        .unwrap();
    socket.next().await.unwrap().unwrap();
    for ms in [20, 100, 10_000] {
        let case = format!("ws-{ms}ms");
        let pcm: Vec<_> = (0..ms * 24)
            .flat_map(|i| ((i as i16).wrapping_mul(7919)).to_le_bytes())
            .collect();
        let audio = base64::engine::general_purpose::STANDARD.encode(pcm);
        let append = Message::Text(format!(
            r#"{{"type":"input_audio_buffer.append","audio":"{audio}","event_id":"speech-event-111"}}"#
        ).into());
        let clear = Message::Text(r#"{"type":"input_audio_buffer.clear"}"#.into());
        for iteration in 0..=repeats {
            let response = measure(&case, iteration, async {
                for _ in 0..10_000 / ms {
                    socket.send(append.clone()).await.unwrap();
                }
                socket.send(clear.clone()).await.unwrap();
                socket.next().await.unwrap().unwrap()
            })
            .await;
            let event: serde_json::Value =
                serde_json::from_str(response.to_text().unwrap()).unwrap();
            assert_eq!(event["type"], "input_audio_buffer.cleared", "{event}");
        }
    }
    socket.close(None).await.unwrap();
    server.abort();
    let _ = server.await;
    service.shutdown_async().await.unwrap();
}

fn multipart(seconds: usize) -> Bytes {
    let mut wav = std::io::Cursor::new(Vec::new());
    let spec = hound::WavSpec {
        channels: 1,
        sample_rate: 16_000,
        bits_per_sample: 16,
        sample_format: hound::SampleFormat::Int,
    };
    let mut writer = hound::WavWriter::new(&mut wav, spec).unwrap();
    for i in 0..16_000 * seconds {
        writer.write_sample((i as i16).wrapping_mul(7919)).unwrap();
    }
    writer.finalize().unwrap();
    let mut body =
        b"--bench\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\nscripted-interim\r\n\
        --bench\r\nContent-Disposition: form-data; name=\"file\"; filename=\"test.wav\"\r\n\
        Content-Type: audio/wav\r\n\r\n"
            .to_vec();
    body.extend_from_slice(wav.get_ref());
    body.extend_from_slice(b"\r\n--bench--\r\n");
    body.into()
}

async fn batch(repeats: usize) {
    for seconds in [1, 100] {
        let case = format!("wav-{seconds}s");
        let body = multipart(seconds);
        for iteration in 0..=repeats {
            // Each scripted worker records its requests. Retire it between clips.
            let decoder = ScriptedDecoder::new();
            decoder.push_text("test phrase");
            let service =
                scripted_service(ScriptedModelFactory::new(decoder), 15, 600_000).unwrap();
            let request = Request::post("/v1/audio/transcriptions")
                .header("content-type", "multipart/form-data; boundary=bench")
                .body(Body::from(body.clone()))
                .unwrap();
            let response = measure(&case, iteration, service.routes().oneshot(request))
                .await
                .unwrap();
            assert!(response.status().is_success());
            let bytes = axum::body::to_bytes(response.into_body(), 1024)
                .await
                .unwrap();
            assert_eq!(bytes, r#"{"text":"test phrase"}"#);
            service.shutdown_async().await.unwrap();
        }
    }
}

fn main() {
    let repeats = std::env::args().nth(1).unwrap().parse().unwrap();
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            websocket(repeats).await;
            batch(repeats).await;
        });
}
