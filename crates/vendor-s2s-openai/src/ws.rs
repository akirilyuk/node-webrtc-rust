//! Shared WebSocket plumbing: bounded connect, bounds for sends and close.

use std::time::Duration;

use node_webrtc_rust_speech::error::{SpeechError, SpeechResult};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::Error as WsError;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

pub(crate) const WS_BOUND: Duration = Duration::from_secs(10);
pub(crate) const SEND_BOUND: Duration = Duration::from_secs(1);
pub(crate) const CLOSE_BOUND: Duration = Duration::from_secs(2);

pub(crate) type WsStream = WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>;

pub(crate) fn vendor_error(vendor: &str, message: impl Into<String>) -> SpeechError {
    SpeechError::Vendor {
        vendor: vendor.into(),
        message: message.into(),
    }
}

pub(crate) fn closed_error(vendor: &str) -> SpeechError {
    vendor_error(vendor, format!("{vendor} s2s websocket closed"))
}

/// Connects with `<auth_header>: Bearer <key>`. Errors never contain the key.
pub(crate) async fn connect(
    vendor: &str,
    url: &str,
    auth_header: &str,
    key: &str,
    status_message: fn(u16) -> Option<&'static str>,
) -> SpeechResult<WsStream> {
    let mut request = url
        .into_client_request()
        .map_err(|_| vendor_error(vendor, "invalid websocket url"))?;
    let value = format!("Bearer {key}")
        .parse()
        .map_err(|_| vendor_error(vendor, "api key is not a valid header value"))?;
    let name = auth_header
        .parse::<tokio_tungstenite::tungstenite::http::HeaderName>()
        .map_err(|_| vendor_error(vendor, "invalid auth header name"))?;
    request.headers_mut().insert(name, value);
    let _ = rustls::crypto::ring::default_provider().install_default();
    match tokio::time::timeout(WS_BOUND, tokio_tungstenite::connect_async(request)).await {
        Err(_) => Err(vendor_error(vendor, "websocket connect timed out")),
        Ok(Err(WsError::Http(resp))) => Err(vendor_error(
            vendor,
            match status_message(resp.status().as_u16()) {
                Some(m) => m.to_string(),
                None => format!("websocket upgrade rejected with status {}", resp.status()),
            },
        )),
        Ok(Err(e)) => Err(vendor_error(
            vendor,
            format!("websocket connect failed: {e}"),
        )),
        Ok(Ok((ws, _))) => Ok(ws),
    }
}

/// Turns `endpoint` (`http`/`https`/`ws`/`wss`) into a `ws`/`wss` base without a trailing slash.
pub(crate) fn ws_base(endpoint: &str) -> String {
    let base = endpoint.trim_end_matches('/');
    if let Some(rest) = base.strip_prefix("https://") {
        format!("wss://{rest}")
    } else if let Some(rest) = base.strip_prefix("http://") {
        format!("ws://{rest}")
    } else {
        base.to_string()
    }
}
