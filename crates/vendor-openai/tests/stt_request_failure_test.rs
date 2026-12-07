#![cfg(feature = "live")]
//! `rt.vendor-error-swallowed`: a failed file transcription request (connect error, non-2xx)
//! must reach the caller as `Err` from `poll_transcript`, never `Ok(None)` with the utterance
//! dropped. Before the fix, the in-flight branch of `poll_transcript` saw the request task end
//! without a transcript and returned `Ok(None)` without reading the task's error.

use std::time::Duration;

use bytes::Bytes;
use node_webrtc_rust_speech::config::{SttConfig, SttVendor};
use node_webrtc_rust_speech::error::SpeechError;
use node_webrtc_rust_speech::pipeline::{SttProvider, VendorFactory};
use node_webrtc_rust_vendor_openai::{
    stt_default_transport, OpenAiFactory, SttDefaultTransport, DOCUMENTED_STT_MODELS,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

const BOUND: Duration = Duration::from_secs(30);

/// Documented models that use a file POST (JSON or SSE).
fn file_models() -> Vec<&'static str> {
    DOCUMENTED_STT_MODELS
        .iter()
        .copied()
        .filter(|m| {
            matches!(
                stt_default_transport(m),
                Ok(SttDefaultTransport::FileJson | SttDefaultTransport::FileSse)
            )
        })
        .collect()
}

fn config(model: &str, endpoint: String) -> SttConfig {
    SttConfig {
        provider: SttVendor::Openai,
        model: Some(model.into()),
        model_path: None,
        language: None,
        api_key: Some("test-key".into()),
        endpoint: Some(endpoint),
        transport: None,
    }
}

/// Pushes 1 s of audio, finalizes, and drains `poll_transcript` until it ends.
async fn transcribe(stt: &mut Box<dyn SttProvider>) -> Result<Vec<String>, SpeechError> {
    stt.start().await?;
    stt.push_audio(Bytes::from(vec![1u8; 32_000])).await?;
    stt.finalize_utterance().await?;
    let mut out = Vec::new();
    while let Some(t) = stt.poll_transcript().await? {
        out.push(format!("{t:?}"));
    }
    Ok(out)
}

#[tokio::test]
async fn connect_error_is_err_from_poll() {
    let models = file_models();
    assert!(!models.is_empty());
    for model in models {
        let mut stt = OpenAiFactory
            .create_stt(&config(model, "http://127.0.0.1:1/v1".into()))
            .expect("create_stt");
        let result = tokio::time::timeout(BOUND, transcribe(&mut stt))
            .await
            .expect("within bound");
        assert!(result.is_err(), "{model}: expected Err, got {result:?}");
    }
}

/// Answers every request with HTTP 500 after reading its whole body.
async fn serve_500(listener: TcpListener) {
    loop {
        let Ok((mut stream, _)) = listener.accept().await else {
            return;
        };
        tokio::spawn(async move {
            let mut buf = Vec::new();
            let mut tmp = [0_u8; 8192];
            loop {
                let Ok(n) = stream.read(&mut tmp).await else {
                    return;
                };
                if n == 0 {
                    return;
                }
                buf.extend_from_slice(&tmp[..n]);
                let Some(head_end) = buf.windows(4).position(|w| w == b"\r\n\r\n") else {
                    continue;
                };
                let head = String::from_utf8_lossy(&buf[..head_end]).to_lowercase();
                let len = head
                    .lines()
                    .find_map(|l| l.strip_prefix("content-length:"))
                    .and_then(|v| v.trim().parse::<usize>().ok())
                    .unwrap_or(0);
                if buf.len() >= head_end + 4 + len {
                    break;
                }
            }
            let body = r#"{"error":{"message":"boom","type":"server_error"}}"#;
            let resp = format!(
                "HTTP/1.1 500 Internal Server Error\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(resp.as_bytes()).await;
            let _ = stream.shutdown().await;
        });
    }
}

/// Documented models on the SSE file path (our own request, no SDK retry).
fn sse_models() -> Vec<&'static str> {
    file_models()
        .into_iter()
        .filter(|m| matches!(stt_default_transport(m), Ok(SttDefaultTransport::FileSse)))
        .collect()
}

/// SSE file models only: the JSON file path (`whisper-1`) goes through the async-openai SDK,
/// which retries 5xx and 429 with its own exponential backoff before it returns the error, so a
/// 500 there surfaces only after the SDK gives up (callers bound it with their own timeout).
#[tokio::test]
async fn http_500_is_err_with_the_status() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(serve_500(listener));
    let models = sse_models();
    assert!(!models.is_empty(), "no SSE file model in the catalog");
    for model in models {
        let mut stt = OpenAiFactory
            .create_stt(&config(model, format!("http://{addr}/v1")))
            .expect("create_stt");
        let result = tokio::time::timeout(BOUND, transcribe(&mut stt))
            .await
            .expect("within bound");
        let err = result.expect_err(&format!("{model}: expected Err"));
        assert!(err.to_string().contains("500"), "{model}: {err}");
    }
}
