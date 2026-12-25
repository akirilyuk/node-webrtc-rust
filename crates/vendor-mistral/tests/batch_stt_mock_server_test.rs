//! Mock-server tests for Mistral batch transcription (`POST /v1/audio/transcriptions`).
//!
//! A local `TcpListener` answers each request with a scripted status and body and records the
//! request (headers and raw multipart body). No sleeps: ordering comes from the socket.

use std::sync::{Arc, Mutex};

use bytes::Bytes;
use node_webrtc_rust_speech::config::{SpeechTransport, SttConfig, SttVendor};
use node_webrtc_rust_speech::error::SpeechError;
use node_webrtc_rust_speech::pipeline::{SttProvider, SttTranscript, VendorFactory};
use node_webrtc_rust_vendor_mistral::{
    resolve_stt_path, validate_stt_model, validate_tts_model, MistralBatchStt, MistralFactory,
    SttPath,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

const KEY: &str = "mock-key-do-not-leak-1234";
const BATCH_MODEL: &str = "voxtral-small-transcribe-3-1";

#[derive(Clone, Debug)]
struct Recorded {
    request_line: String,
    headers: std::collections::HashMap<String, String>,
    body: Vec<u8>,
}

struct Mock {
    endpoint: String,
    requests: Arc<Mutex<Vec<Recorded>>>,
    accept: tokio::task::JoinHandle<()>,
}

impl Drop for Mock {
    fn drop(&mut self) {
        self.accept.abort();
    }
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

impl Mock {
    async fn start(status: u16, reply: &'static str) -> Mock {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
        let requests = Arc::new(Mutex::new(Vec::new()));
        let recorded = requests.clone();
        let accept = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    return;
                };
                let recorded = recorded.clone();
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut chunk = [0_u8; 8192];
                    let head_end = loop {
                        if let Some(pos) = find(&buf, b"\r\n\r\n") {
                            break pos;
                        }
                        match stream.read(&mut chunk).await {
                            Ok(n) if n > 0 => buf.extend_from_slice(&chunk[..n]),
                            _ => return,
                        }
                    };
                    let head = String::from_utf8_lossy(&buf[..head_end]).to_string();
                    let headers: std::collections::HashMap<String, String> = head
                        .lines()
                        .skip(1)
                        .filter_map(|l| l.split_once(':'))
                        .map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_string()))
                        .collect();
                    let length: usize = headers
                        .get("content-length")
                        .and_then(|v| v.parse().ok())
                        .unwrap_or(0);
                    let mut body = buf[head_end + 4..].to_vec();
                    while body.len() < length {
                        match stream.read(&mut chunk).await {
                            Ok(n) if n > 0 => body.extend_from_slice(&chunk[..n]),
                            _ => return,
                        }
                    }
                    recorded.lock().unwrap().push(Recorded {
                        request_line: head.lines().next().unwrap_or("").to_string(),
                        headers,
                        body,
                    });
                    let response = format!(
                        "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{reply}",
                        reply.len()
                    );
                    let _ = stream.write_all(response.as_bytes()).await;
                });
            }
        });
        Mock {
            endpoint,
            requests,
            accept,
        }
    }

    fn hits(&self) -> usize {
        self.requests.lock().unwrap().len()
    }

    fn request(&self, index: usize) -> Recorded {
        self.requests.lock().unwrap()[index].clone()
    }
}

fn config(endpoint: &str, language: Option<&str>) -> SttConfig {
    SttConfig {
        provider: SttVendor::Mistral,
        model: Some(BATCH_MODEL.into()),
        model_path: None,
        language: language.map(str::to_string),
        api_key: Some(KEY.into()),
        endpoint: Some(endpoint.into()),
        transport: Some(SpeechTransport::Http),
    }
}

/// `ms` of 16 kHz mono s16le silence.
fn pcm(ms: usize) -> Bytes {
    Bytes::from(vec![0_u8; ms * 32])
}

async fn run(stt: &mut MistralBatchStt, ms: usize) -> Result<Option<SttTranscript>, SpeechError> {
    stt.start().await?;
    stt.push_audio(pcm(ms)).await?;
    stt.finalize_utterance().await?;
    stt.poll_transcript().await
}

fn body_text(request: &Recorded) -> String {
    String::from_utf8_lossy(&request.body).to_string()
}

#[tokio::test]
async fn multipart_carries_model_wav_file_language_and_bearer() {
    let mock = Mock::start(200, r#"{"text":"salut"}"#).await;
    let mut stt = MistralBatchStt::new(&config(&mock.endpoint, Some("fr"))).unwrap();
    run(&mut stt, 500).await.unwrap();

    let request = mock.request(0);
    assert!(
        request
            .request_line
            .starts_with("POST /v1/audio/transcriptions"),
        "{}",
        request.request_line
    );
    assert_eq!(
        request.headers.get("authorization").map(String::as_str),
        Some(format!("Bearer {KEY}").as_str())
    );
    let text = body_text(&request);
    assert!(
        text.contains("name=\"model\"") && text.contains(BATCH_MODEL),
        "model part missing"
    );
    assert!(
        text.contains("name=\"file\"; filename=\"audio.wav\""),
        "file part missing"
    );
    assert!(text.contains("audio/wav"));
    assert!(find(&request.body, b"RIFF").is_some() && find(&request.body, b"WAVE").is_some());
    assert!(
        text.contains("name=\"language\"") && text.contains("\r\n\r\nfr\r\n"),
        "language part missing"
    );
}

#[tokio::test]
async fn language_part_is_absent_when_not_configured() {
    let mock = Mock::start(200, r#"{"text":"hi"}"#).await;
    let mut stt = MistralBatchStt::new(&config(&mock.endpoint, None)).unwrap();
    run(&mut stt, 500).await.unwrap();
    assert!(!body_text(&mock.request(0)).contains("name=\"language\""));
}

#[tokio::test]
async fn text_is_trimmed_into_a_final() {
    let mock = Mock::start(200, r#"{"text":" bonjour ","language":"fr"}"#).await;
    let mut stt = MistralBatchStt::new(&config(&mock.endpoint, None)).unwrap();
    let transcript = run(&mut stt, 500).await.unwrap();
    assert!(
        matches!(&transcript, Some(SttTranscript::Final(text)) if text == "bonjour"),
        "{transcript:?}"
    );
    assert!(stt.poll_transcript().await.unwrap().is_none());
}

#[tokio::test]
async fn unauthorized_is_an_error_without_the_key() {
    let mock = Mock::start(401, r#"{"message":"Unauthorized"}"#).await;
    let mut stt = MistralBatchStt::new(&config(&mock.endpoint, None)).unwrap();
    let err = run(&mut stt, 500).await.unwrap_err().to_string();
    assert!(err.contains("401"), "{err}");
    assert!(!err.contains(KEY), "{err}");
    assert!(stt.poll_transcript().await.unwrap().is_none());
    // The buffer was cleared: the next empty finalize sends nothing.
    stt.finalize_utterance().await.unwrap();
    assert_eq!(mock.hits(), 1);
}

#[tokio::test]
async fn audio_under_100_ms_sends_no_request() {
    let mock = Mock::start(200, r#"{"text":"x"}"#).await;
    let mut stt = MistralBatchStt::new(&config(&mock.endpoint, None)).unwrap();
    let transcript = run(&mut stt, 90).await.unwrap();
    assert!(transcript.is_none());
    assert_eq!(mock.hits(), 0);
}

#[test]
fn stt_path_accepts_and_rejects() {
    use SpeechTransport::{Auto, Http, Websocket};
    let realtime = "voxtral-mini-transcribe-realtime-3-1";
    for (model, transport, want) in [
        (BATCH_MODEL, None, SttPath::Batch),
        (BATCH_MODEL, Some(Auto), SttPath::Batch),
        (BATCH_MODEL, Some(Http), SttPath::Batch),
        (realtime, None, SttPath::Realtime),
    ] {
        assert_eq!(resolve_stt_path(model, transport).unwrap(), want);
    }
    assert_eq!(
        resolve_stt_path(realtime, Some(Websocket)).unwrap(),
        SttPath::Realtime
    );
    let err = resolve_stt_path(BATCH_MODEL, Some(Websocket))
        .unwrap_err()
        .to_string();
    assert!(err.contains("use transport http"), "{err}");
    assert!(resolve_stt_path(realtime, Some(Http)).is_err());
}

#[test]
fn new_models_are_accepted_and_factory_routes_batch() {
    assert!(validate_stt_model("voxtral-mini-transcribe-realtime-3-1").is_ok());
    assert!(validate_tts_model("voxtral-mini-tts-3-1").is_ok());
    let stt = MistralFactory
        .create_stt(&config("http://127.0.0.1:9", None))
        .unwrap();
    assert_eq!(stt.vendor_name(), "mistral");
    assert!(!stt.emits_partials());
}
