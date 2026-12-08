//! JavaScript configuration and SDP/ICE type conversions.

use napi::bindgen_prelude::{Env, FromNapiValue, Result, ToNapiValue};
use napi::JsUnknown;
use napi_derive::napi;
use node_webrtc_rust_core::{
    set_debug_enabled, AnswerOptions, DtlsRole, IceCandidate, IceServer, IceTransportPolicy,
    OfferOptions, PeerConnectionConfig, SdpType, SessionDescription,
};

/// ICE server configuration exposed to JavaScript.
#[napi(object)]
#[derive(Debug, Clone)]
pub struct JsRTCIceServer {
    pub urls: Vec<String>,
    pub username: Option<String>,
    pub credential: Option<String>,
    pub credential_type: Option<String>,
}

impl From<JsRTCIceServer> for IceServer {
    fn from(value: JsRTCIceServer) -> Self {
        let credential_type = match value.credential_type.as_deref() {
            Some("oauth") => node_webrtc_rust_core::IceCredentialType::Oauth,
            _ => node_webrtc_rust_core::IceCredentialType::Password,
        };

        Self {
            urls: value.urls,
            username: value.username,
            credential: value.credential,
            credential_type,
        }
    }
}

impl From<IceServer> for JsRTCIceServer {
    fn from(value: IceServer) -> Self {
        Self {
            urls: value.urls,
            username: value.username,
            credential: value.credential,
            credential_type: Some(match value.credential_type {
                node_webrtc_rust_core::IceCredentialType::Oauth => "oauth".to_string(),
                node_webrtc_rust_core::IceCredentialType::Password => "password".to_string(),
            }),
        }
    }
}

/// Resolves the hostnames of `ice_servers` into the process-wide ICE resolve cache, so a later
/// peer connection creation does no DNS lookup for them. Returns one notice per url that could
/// not be resolved (those urls would be dropped by a peer connection created now).
#[napi]
pub async fn prewarm_ice_servers(ice_servers: Vec<JsRTCIceServer>) -> Vec<String> {
    node_webrtc_rust_core::prewarm_ice_servers(
        ice_servers.into_iter().map(IceServer::from).collect(),
    )
    .await
}

/// Prefix of the error message for an unknown `dtlsRole` (the SDK maps it to `InvalidDtlsRoleError`).
pub const INVALID_DTLS_ROLE_PREFIX: &str = "InvalidDtlsRole";

/// Parses the JS `dtlsRole` option. `None` and `"auto"` are `Auto`; any other string than
/// `"client"` / `"server"` is an `InvalidArg` error (never a silent fallback to `Auto`).
pub fn parse_dtls_role(value: Option<&str>) -> Result<DtlsRole> {
    match value {
        None | Some("auto") => Ok(DtlsRole::Auto),
        Some("client") => Ok(DtlsRole::Client),
        Some("server") => Ok(DtlsRole::Server),
        Some(other) => Err(napi::Error::new(
            napi::Status::InvalidArg,
            format!(
                "{INVALID_DTLS_ROLE_PREFIX}: dtlsRole must be \"auto\", \"client\" or \"server\" (got {other:?})"
            ),
        )),
    }
}

/// Prefix of the error message when `setConfiguration` asks for a different `dtlsRole`.
pub const DTLS_ROLE_CHANGE_PREFIX: &str = "DtlsRoleChange";

/// The answering DTLS role is fixed at creation: an explicit different role is `InvalidArg`.
pub fn check_dtls_role_unchanged(
    explicit: bool,
    requested: DtlsRole,
    current: DtlsRole,
) -> Result<()> {
    if explicit && requested != current {
        return Err(napi::Error::new(
            napi::Status::InvalidArg,
            format!(
                "{DTLS_ROLE_CHANGE_PREFIX}: dtlsRole is fixed at creation ({current:?}); setConfiguration asked for {requested:?}"
            ),
        ));
    }
    Ok(())
}

/// Peer connection configuration exposed to JavaScript.
#[napi(object)]
#[derive(Debug, Clone, Default)]
pub struct JsRTCConfiguration {
    pub ice_servers: Option<Vec<JsRTCIceServer>>,
    pub ice_transport_policy: Option<String>,
    pub debug: Option<bool>,
    /// Answering DTLS role: `"auto"` (default), `"client"` or `"server"`. Fixed at creation.
    pub dtls_role: Option<String>,
}

impl From<JsRTCConfiguration> for PeerConnectionConfig {
    fn from(value: JsRTCConfiguration) -> Self {
        let ice_transport_policy = match value.ice_transport_policy.as_deref() {
            Some("relay") => IceTransportPolicy::Relay,
            _ => IceTransportPolicy::All,
        };

        if let Some(debug) = value.debug {
            set_debug_enabled(debug);
        }

        Self {
            ice_servers: value
                .ice_servers
                .unwrap_or_default()
                .into_iter()
                .map(Into::into)
                .collect(),
            ice_transport_policy,
            debug: value.debug,
            // Validated by `parse_dtls_role` at the NAPI boundary before conversion.
            dtls_role: parse_dtls_role(value.dtls_role.as_deref()).unwrap_or_default(),
        }
    }
}

impl From<PeerConnectionConfig> for JsRTCConfiguration {
    fn from(value: PeerConnectionConfig) -> Self {
        Self {
            ice_servers: Some(
                value
                    .ice_servers
                    .into_iter()
                    .map(JsRTCIceServer::from)
                    .collect(),
            ),
            ice_transport_policy: Some(match value.ice_transport_policy {
                IceTransportPolicy::Relay => "relay".to_string(),
                IceTransportPolicy::All => "all".to_string(),
            }),
            debug: value.debug,
            dtls_role: Some(
                match value.dtls_role {
                    DtlsRole::Auto => "auto",
                    DtlsRole::Client => "client",
                    DtlsRole::Server => "server",
                }
                .to_string(),
            ),
        }
    }
}

/// Offer options (W3C `RTCOfferOptions` subset).
#[napi(object)]
#[derive(Debug, Clone, Default)]
pub struct JsRTCOfferOptions {
    pub ice_restart: Option<bool>,
    pub voice_activity_detection: Option<bool>,
    pub offer_to_receive_audio: Option<bool>,
    pub offer_to_receive_video: Option<bool>,
}

pub(crate) fn offer_options_from_js(value: Option<JsRTCOfferOptions>) -> OfferOptions {
    let value = value.unwrap_or_default();
    OfferOptions {
        ice_restart: value.ice_restart.unwrap_or(false),
        voice_activity_detection: value.voice_activity_detection.unwrap_or(true),
        offer_to_receive_audio: value.offer_to_receive_audio.unwrap_or(false),
        offer_to_receive_video: value.offer_to_receive_video.unwrap_or(false),
    }
}

/// Answer options (W3C `RTCAnswerOptions` subset).
#[napi(object)]
#[derive(Debug, Clone, Default)]
pub struct JsRTCAnswerOptions {
    pub voice_activity_detection: Option<bool>,
}

pub(crate) fn answer_options_from_js(value: Option<JsRTCAnswerOptions>) -> AnswerOptions {
    let value = value.unwrap_or_default();
    AnswerOptions {
        voice_activity_detection: value.voice_activity_detection.unwrap_or(true),
    }
}

/// Session description exposed to JavaScript.
#[napi(object)]
#[derive(Debug, Clone)]
pub struct JsRTCSessionDescription {
    pub r#type: String,
    pub sdp: String,
}

impl From<SessionDescription> for JsRTCSessionDescription {
    fn from(value: SessionDescription) -> Self {
        Self {
            r#type: sdp_type_to_string(value.sdp_type),
            sdp: value.sdp,
        }
    }
}

impl TryFrom<JsRTCSessionDescription> for SessionDescription {
    type Error = napi::Error;

    fn try_from(value: JsRTCSessionDescription) -> napi::Result<Self> {
        Ok(Self {
            sdp_type: sdp_type_from_string(&value.r#type)?,
            sdp: value.sdp,
        })
    }
}

/// ICE candidate exposed to JavaScript.
#[napi(object)]
#[derive(Debug, Clone, Default)]
pub struct JsRTCIceCandidate {
    pub candidate: String,
    pub sdp_mid: Option<String>,
    pub sdp_m_line_index: Option<u16>,
    pub username_fragment: Option<String>,
}

impl From<IceCandidate> for JsRTCIceCandidate {
    fn from(value: IceCandidate) -> Self {
        Self {
            candidate: value.candidate,
            sdp_mid: value.sdp_mid,
            sdp_m_line_index: value.sdp_mline_index,
            username_fragment: value.username_fragment,
        }
    }
}

impl From<JsRTCIceCandidate> for IceCandidate {
    fn from(value: JsRTCIceCandidate) -> Self {
        Self {
            candidate: value.candidate,
            sdp_mid: value.sdp_mid,
            sdp_mline_index: value.sdp_m_line_index,
            username_fragment: value.username_fragment,
        }
    }
}

fn sdp_type_to_string(sdp_type: SdpType) -> String {
    match sdp_type {
        SdpType::Offer => "offer".to_string(),
        SdpType::Answer => "answer".to_string(),
        SdpType::ProvisionalAnswer => "pranswer".to_string(),
        SdpType::Rollback => "rollback".to_string(),
    }
}

fn sdp_type_from_string(value: &str) -> napi::Result<SdpType> {
    match value {
        "offer" => Ok(SdpType::Offer),
        "answer" => Ok(SdpType::Answer),
        "pranswer" => Ok(SdpType::ProvisionalAnswer),
        "rollback" => Ok(SdpType::Rollback),
        other => Err(napi::Error::from_reason(format!(
            "invalid session description type: {other}"
        ))),
    }
}

pub(crate) fn core_err(err: node_webrtc_rust_core::CoreError) -> napi::Error {
    napi::Error::from_reason(err.to_string())
}

pub(crate) fn to_js_unknown<T: ToNapiValue>(env: &Env, value: T) -> Result<JsUnknown> {
    unsafe { JsUnknown::from_napi_value(env.raw(), T::to_napi_value(env.raw(), value)?) }
}

#[cfg(test)]
mod dtls_role_tests {
    use super::*;

    #[test]
    fn parses_known_roles() {
        assert_eq!(parse_dtls_role(None).unwrap(), DtlsRole::Auto);
        assert_eq!(parse_dtls_role(Some("auto")).unwrap(), DtlsRole::Auto);
        assert_eq!(parse_dtls_role(Some("client")).unwrap(), DtlsRole::Client);
        assert_eq!(parse_dtls_role(Some("server")).unwrap(), DtlsRole::Server);
    }

    #[test]
    fn rejects_changed_role_only_when_explicit() {
        assert!(check_dtls_role_unchanged(false, DtlsRole::Auto, DtlsRole::Client).is_ok());
        assert!(check_dtls_role_unchanged(true, DtlsRole::Client, DtlsRole::Client).is_ok());
        let err = check_dtls_role_unchanged(true, DtlsRole::Server, DtlsRole::Client).unwrap_err();
        assert_eq!(err.status, napi::Status::InvalidArg);
        assert!(
            err.reason.starts_with(DTLS_ROLE_CHANGE_PREFIX),
            "{}",
            err.reason
        );
    }

    #[test]
    fn rejects_unknown_role() {
        for bad in ["", "active", "passive", "Client", "SERVER"] {
            let err = parse_dtls_role(Some(bad)).unwrap_err();
            assert_eq!(err.status, napi::Status::InvalidArg);
            assert!(
                err.reason.starts_with(INVALID_DTLS_ROLE_PREFIX),
                "{}",
                err.reason
            );
        }
    }
}
