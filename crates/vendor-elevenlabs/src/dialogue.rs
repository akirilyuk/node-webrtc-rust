//! `eleven_v4*` synthesis over the Text to Dialogue WebSocket.
//!
//! Doc: <https://elevenlabs.io/docs/api-reference/text-to-dialogue/ttd-websocket>. Client
//! messages: the first one `{"voices":[<voice_id>]}`, then `{"inputs":[{"text","voice_id",
//! "new_turn"}]}`, `{"flush":true}` and `{"close_socket":true}`. Server messages: `audio`
//! (base64, in the requested `output_format`), `is_final_audio_for_turn`, `is_final` and error
//! payloads with `message`, `error`, `code`, `param`. One socket per synthesis.

use base64::{engine::general_purpose::STANDARD, Engine as _};
use futures_util::{SinkExt, StreamExt};
use node_webrtc_rust_speech::error::SpeechResult;
use node_webrtc_rust_speech::pipeline::{TtsAudioChunk, TtsProgressiveSink};
use tokio_tungstenite::tungstenite::Message;

use crate::matrix::{
    dialogue_websocket_url, CHUNK_IDLE_TIMEOUT, FIRST_AUDIO_TIMEOUT, WS_CONNECT_TIMEOUT,
};
use crate::tts::{pcm_chunk_from_mono, vendor_error, WholeMsFramer};

/// What the server said in an error payload. The API key is never part of it.
fn error_text(value: &serde_json::Value) -> Option<String> {
    let field = |name: &str| value.get(name).and_then(|v| v.as_str());
    if value.get("audio").is_some() {
        return None;
    }
    let message = field("message");
    let error = field("error");
    let code = field("code");
    if message.is_none() && error.is_none() {
        return None;
    }
    let parts: Vec<&str> = [error, code, message].into_iter().flatten().collect();
    Some(format!("elevenlabs dialogue error: {}", parts.join(": ")))
}

/// Returns one chunk per audio message (whole milliseconds each); the sink gets the same chunks.
pub(crate) async fn synthesize(
    base_url: &str,
    api_key: &str,
    voice_id: &str,
    model: &str,
    text: &str,
    sink: Option<TtsProgressiveSink>,
) -> SpeechResult<Vec<TtsAudioChunk>> {
    let url = dialogue_websocket_url(base_url, model);
    let ws = crate::ws_connect::connect(url, api_key, "tts").await?;
    let (mut ws_tx, mut ws_rx) = ws.split();
    let send_timeout = || {
        vendor_error(format!(
            "elevenlabs tts websocket send timed out after {} s",
            WS_CONNECT_TIMEOUT.as_secs()
        ))
    };
    let messages = [
        serde_json::json!({"voices": [voice_id]}),
        serde_json::json!({"inputs": [{"text": text, "voice_id": voice_id, "new_turn": false}]}),
        serde_json::json!({"flush": true}),
        serde_json::json!({"close_socket": true}),
    ];
    for message in messages {
        tokio::time::timeout(
            WS_CONNECT_TIMEOUT,
            ws_tx.send(Message::Text(message.to_string().into())),
        )
        .await
        .map_err(|_| send_timeout())?
        .map_err(|err| vendor_error(err.to_string()))?;
    }

    let mut chunks: Vec<TtsAudioChunk> = Vec::new();
    let mut framer = WholeMsFramer::default();
    let mut got_audio = false;
    loop {
        let (bound, bound_message) = if got_audio {
            (CHUNK_IDLE_TIMEOUT, "stalled")
        } else {
            (FIRST_AUDIO_TIMEOUT, "first audio timed out")
        };
        let next = tokio::time::timeout(bound, ws_rx.next())
            .await
            .map_err(|_| {
                vendor_error(format!(
                    "elevenlabs ws {bound_message} after {} ms",
                    bound.as_millis()
                ))
            })?;
        if sink.as_ref().is_some_and(TtsProgressiveSink::is_cancelled) {
            let _ = tokio::time::timeout(WS_CONNECT_TIMEOUT, ws_tx.close()).await;
            return Ok(chunks);
        }
        let raw = match next {
            // Socket closed: a finished stream when audio arrived, otherwise a failure.
            None | Some(Ok(Message::Close(_))) if got_audio => break,
            None => return Err(vendor_error("elevenlabs dialogue ws closed before audio")),
            Some(Ok(Message::Close(frame))) => {
                let reason = frame
                    .map(|f| f.reason.to_string())
                    .filter(|r| !r.is_empty());
                return Err(vendor_error(match reason {
                    Some(reason) => format!("elevenlabs dialogue ws closed before audio: {reason}"),
                    None => "elevenlabs dialogue ws closed before audio".to_string(),
                }));
            }
            Some(Err(err)) => {
                return Err(vendor_error(format!("elevenlabs ws read failed: {err}")))
            }
            Some(Ok(Message::Text(raw))) => raw,
            Some(Ok(_)) => continue,
        };
        let value: serde_json::Value =
            serde_json::from_str(&raw).map_err(|err| vendor_error(err.to_string()))?;
        if let Some(message) = error_text(&value) {
            return Err(vendor_error(message));
        }
        if let Some(audio_b64) = value.get("audio").and_then(|v| v.as_str()) {
            let bytes = STANDARD
                .decode(audio_b64)
                .map_err(|err| vendor_error(err.to_string()))?;
            got_audio = true;
            if let Some(whole) = framer.push(&bytes) {
                let chunk = pcm_chunk_from_mono(&whole);
                if let Some(s) = sink.as_ref() {
                    let _ = s.send(chunk.clone());
                }
                chunks.push(chunk);
            }
        }
        if value.get("is_final").and_then(|v| v.as_bool()) == Some(true) {
            break;
        }
    }
    let (tail, _odd_byte) = framer.finish();
    if !tail.is_empty() {
        let chunk = pcm_chunk_from_mono(&tail);
        if let Some(s) = sink.as_ref() {
            let _ = s.send(chunk.clone());
        }
        chunks.push(chunk);
    }
    Ok(chunks)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn error_payload_is_read_from_documented_fields() {
        let value =
            serde_json::json!({"message": "bad voice", "error": "invalid_voice", "code": "1008"});
        let text = error_text(&value).unwrap();
        assert!(
            text.contains("bad voice") && text.contains("invalid_voice"),
            "{text}"
        );
        assert!(error_text(&serde_json::json!({"audio": "AAAA"})).is_none());
        assert!(error_text(&serde_json::json!({"is_final": true})).is_none());
    }
}
