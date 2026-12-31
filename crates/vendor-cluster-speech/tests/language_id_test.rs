//! `ClusterLanguageId` against the in-process mock `Speech` server (no ONNX).

mod mock_server;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::Bytes;
use mock_server::{spawn_mock_speech, MockSpeechState};
use node_webrtc_rust_speech::config::{LanguageIdConfig, VoiceSessionContext};
use node_webrtc_rust_speech::pipeline::{LanguageIdProvider, LanguageIdResult};
use node_webrtc_rust_speech_proto::v1::{IdentifyLanguageResponse, LanguageLogit};
use node_webrtc_rust_vendor_cluster_speech::ClusterLanguageId;

fn lid_cfg(endpoint: &str) -> LanguageIdConfig {
    LanguageIdConfig {
        enabled: Some(true),
        model_path: Some("/models/sherpa/lid/whisper-tiny".into()),
        allowlist: Some(vec!["EN".into(), "es".into()]),
        allowlist_max_gap: Some(2.0),
        allowlist_min_margin: None,
        report_out_of_set: None,
        min_speech_ms: None,
        continuous: None,
        timing: None,
        lid_max_clip_ms: None,
        lid_gate_max_wait_ms: None,
        tts_exclusion: None,
        endpoint: Some(endpoint.to_string()),
        api_key: Some("test-token".into()),
        timeout_ms: None,
    }
}

fn clip() -> Bytes {
    Bytes::from(vec![0_u8; 32_000])
}

#[tokio::test]
async fn full_response_maps_to_language_id_result() {
    let state = MockSpeechState::default();
    *state.lid_response.lock().unwrap() = Some(IdentifyLanguageResponse {
        language: Some("es".into()),
        raw_language: "pt".into(),
        gap: Some(1.5),
        allowed_logits: vec![
            LanguageLogit {
                code: "en".into(),
                logit: 3.0,
            },
            LanguageLogit {
                code: "es".into(),
                logit: 5.0,
            },
        ],
    });
    let (url, shutdown) = spawn_mock_speech(state.clone()).await.unwrap();
    let lid = ClusterLanguageId::new(&lid_cfg(&url)).unwrap();
    lid.bind_session_context(&VoiceSessionContext {
        session_id: Some("s1".into()),
        project_id: Some("p1".into()),
        ..Default::default()
    });
    let got = lid.identify(clip(), 16_000).await.unwrap();
    assert_eq!(
        got,
        Some(LanguageIdResult {
            language: "es".into(),
            raw_language: Some("pt".into()),
            gap: Some(1.5),
            allowed_logits: Some(vec![("en".into(), 3.0), ("es".into(), 5.0)]),
        })
    );
    assert_eq!(
        state.lid_last_auth.lock().unwrap().as_deref(),
        Some("Bearer test-token")
    );
    let req = state.lid_last_request.lock().unwrap().clone().unwrap();
    assert_eq!(
        req.model.unwrap().model_path,
        "/models/sherpa/lid/whisper-tiny"
    );
    assert_eq!(req.sample_rate, 16_000);
    assert_eq!(req.pcm_s16le.len(), 32_000);
    assert_eq!(req.allowlist, vec!["en".to_string(), "es".to_string()]);
    assert_eq!(req.allowlist_max_gap, Some(2.0));
    let ctx = req.ctx.unwrap();
    assert_eq!(
        (ctx.session_id.as_str(), ctx.project_id.as_str()),
        ("s1", "p1")
    );
    let _ = shutdown.send(());
}

#[tokio::test]
async fn empty_language_is_none() {
    let state = MockSpeechState::default();
    let (url, shutdown) = spawn_mock_speech(state.clone()).await.unwrap();
    let lid = ClusterLanguageId::new(&lid_cfg(&url)).unwrap();
    assert_eq!(lid.identify(clip(), 16_000).await.unwrap(), None);
    *state.lid_response.lock().unwrap() = Some(IdentifyLanguageResponse {
        language: Some(String::new()),
        ..Default::default()
    });
    assert_eq!(lid.identify(clip(), 16_000).await.unwrap(), None);
    assert_eq!(state.lid_calls.load(Ordering::SeqCst), 2);
    let _ = shutdown.send(());
}

#[tokio::test]
async fn refused_connection_errors_fast() {
    // Bind then drop a listener so the port refuses connections.
    let port = {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap().port()
    };
    let lid = ClusterLanguageId::new(&lid_cfg(&format!("http://127.0.0.1:{port}"))).unwrap();
    let started = Instant::now();
    assert!(lid.identify(clip(), 16_000).await.is_err());
    assert!(started.elapsed() < Duration::from_millis(2800));
}

#[tokio::test]
async fn unavailable_status_is_an_error() {
    let state = MockSpeechState::default();
    state.lid_unavailable.store(true, Ordering::SeqCst);
    let (url, shutdown) = spawn_mock_speech(state.clone()).await.unwrap();
    let lid = ClusterLanguageId::new(&lid_cfg(&url)).unwrap();
    let err = lid.identify(clip(), 16_000).await.unwrap_err();
    assert!(
        err.to_string().to_lowercase().contains("unavailable"),
        "{err}"
    );
    let _ = shutdown.send(());
}

#[tokio::test]
async fn hanging_pod_errors_within_the_timeout() {
    let state = MockSpeechState::default();
    state.lid_delay_ms.store(10_000, Ordering::SeqCst);
    let (url, shutdown) = spawn_mock_speech(state.clone()).await.unwrap();
    let lid = ClusterLanguageId::new(&lid_cfg(&url)).unwrap();
    let started = Instant::now();
    let err = lid.identify(clip(), 16_000).await.unwrap_err();
    let elapsed = started.elapsed();
    assert!(err.to_string().contains("timed out"), "{err}");
    assert!(
        elapsed >= Duration::from_millis(2200) && elapsed <= Duration::from_millis(2800),
        "elapsed {elapsed:?}"
    );
    let _ = shutdown.send(());
}

#[test]
fn debug_output_hides_the_api_key() {
    let cfg = lid_cfg("http://127.0.0.1:1");
    let printed = format!("{cfg:?}");
    assert!(!printed.contains("test-token"), "{printed}");
    assert!(printed.contains("<redacted>"));
}

#[test]
fn endpoint_without_model_path_is_a_config_error() {
    let mut cfg = lid_cfg("http://127.0.0.1:1");
    cfg.model_path = None;
    assert!(ClusterLanguageId::new(&cfg).is_err());
}

#[tokio::test]
async fn early_cancel_is_not_reported_as_a_timeout() {
    let state = MockSpeechState::default();
    state.lid_cancelled.store(true, Ordering::SeqCst);
    let (url, shutdown) = spawn_mock_speech(state.clone()).await.unwrap();
    let lid = ClusterLanguageId::new(&lid_cfg(&url)).unwrap();
    let started = Instant::now();
    let err = lid.identify(clip(), 16_000).await.unwrap_err();
    assert!(started.elapsed() < Duration::from_millis(1000));
    let text = err.to_string();
    assert!(!text.contains("timed out"), "{text}");
    assert!(text.to_lowercase().contains("cancel"), "{text}");
    let _ = shutdown.send(());
}

#[tokio::test]
async fn timeout_dials_a_new_connection() {
    // A listener that accepts and holds sockets without ever answering.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let accepted = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&accepted);
    let holder = tokio::spawn(async move {
        let mut held = Vec::new();
        while let Ok((socket, _)) = listener.accept().await {
            counter.fetch_add(1, Ordering::SeqCst);
            held.push(socket);
        }
    });
    let mut cfg = lid_cfg(&url);
    cfg.timeout_ms = Some(200);
    let lid = ClusterLanguageId::new(&cfg).unwrap();
    for _ in 0..2 {
        let err = lid.identify(clip(), 16_000).await.unwrap_err();
        assert!(err.to_string().contains("timed out"), "{err}");
    }
    assert_eq!(accepted.load(Ordering::SeqCst), 2);
    holder.abort();
}
