//! PeerConnection wrapper around webrtc-rs.

use std::collections::HashMap;
use std::sync::{Arc, OnceLock, Weak};
use std::time::Duration;

use webrtc::api::interceptor_registry::register_default_interceptors;
use webrtc::api::media_engine::{MediaEngine, MIME_TYPE_OPUS, MIME_TYPE_TELEPHONE_EVENT};
use webrtc::api::setting_engine::SettingEngine;
use webrtc::api::APIBuilder;
use webrtc::api::API;
use webrtc::dtls_transport::dtls_role::DTLSRole;
use webrtc::ice_transport::ice_candidate::RTCIceCandidateInit;
use webrtc::ice_transport::ice_candidate_type::RTCIceCandidateType;
use webrtc::ice_transport::ice_connection_state::RTCIceConnectionState;
use webrtc::ice_transport::ice_gatherer_state::RTCIceGathererState;
use webrtc::ice_transport::ice_gathering_state::RTCIceGatheringState;
use webrtc::interceptor::registry::Registry;
use webrtc::peer_connection::offer_answer_options::{RTCAnswerOptions, RTCOfferOptions};
use webrtc::peer_connection::peer_connection_state::RTCPeerConnectionState;
use webrtc::peer_connection::sdp::sdp_type::RTCSdpType;
use webrtc::peer_connection::sdp::session_description::RTCSessionDescription;
use webrtc::peer_connection::signaling_state::RTCSignalingState;
use webrtc::peer_connection::RTCPeerConnection;
use webrtc::rtp_transceiver::rtp_codec::{
    RTCRtpCodecCapability, RTCRtpCodecParameters, RTPCodecType,
};
use webrtc::rtp_transceiver::rtp_transceiver_direction::RTCRtpTransceiverDirection;
use webrtc::rtp_transceiver::RTCRtpTransceiverInit;
use webrtc::track::track_local::TrackLocal;

use crate::config::{DtlsRole, PeerConnectionConfig};
use crate::data_channel::{DataChannel, DataChannelOptions};
use crate::debug_call;
use crate::debug_evt;
use crate::error::{is_benign_teardown_error, CoreError};
use crate::events::{PeerConnectionEventSenders, PeerConnectionEvents};
use crate::inbound_audio::stats::merge_inbound_stage_stats;
use crate::inbound_audio::{InboundAudioStageStats, InboundAudioStatsSnapshot};
use crate::media::RemoteTrack;
use crate::offer_answer::{AnswerOptions, OfferOptions};
use crate::pcm_encoder::{enrich_opus_sdp_fmtp, opus_sdp_fmtp_line};
use crate::rtp_sender::RtpSender;
use crate::rtp_transceiver::{
    track_kind_to_rtp, RtpReceiver, RtpTransceiver, RtpTransceiverInit, TransceiverSource,
};

/// SDP session description type.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SdpType {
    Offer,
    Answer,
    ProvisionalAnswer,
    Rollback,
}

impl From<RTCSdpType> for SdpType {
    fn from(value: RTCSdpType) -> Self {
        match value {
            RTCSdpType::Offer => Self::Offer,
            RTCSdpType::Answer => Self::Answer,
            RTCSdpType::Pranswer => Self::ProvisionalAnswer,
            RTCSdpType::Rollback => Self::Rollback,
            _ => Self::Offer,
        }
    }
}

impl From<SdpType> for RTCSdpType {
    fn from(value: SdpType) -> Self {
        match value {
            SdpType::Offer => Self::Offer,
            SdpType::Answer => Self::Answer,
            SdpType::ProvisionalAnswer => Self::Pranswer,
            SdpType::Rollback => Self::Rollback,
        }
    }
}

/// Session description for SDP negotiation.
#[derive(Debug, Clone)]
pub struct SessionDescription {
    pub sdp_type: SdpType,
    pub sdp: String,
}

impl SessionDescription {
    fn into_rtc(self) -> Result<RTCSessionDescription, CoreError> {
        Ok(match self.sdp_type {
            SdpType::Offer => RTCSessionDescription::offer(self.sdp)?,
            SdpType::Answer => RTCSessionDescription::answer(self.sdp)?,
            SdpType::ProvisionalAnswer => RTCSessionDescription::pranswer(self.sdp)?,
            SdpType::Rollback => {
                return Err(CoreError::InvalidState(
                    "rollback session descriptions are not supported yet".into(),
                ));
            }
        })
    }
}

impl From<RTCSessionDescription> for SessionDescription {
    fn from(desc: RTCSessionDescription) -> Self {
        Self {
            sdp_type: desc.sdp_type.into(),
            sdp: desc.sdp,
        }
    }
}

/// ICE candidate for trickle ICE.
#[derive(Debug, Clone, Default)]
pub struct IceCandidate {
    pub candidate: String,
    pub sdp_mid: Option<String>,
    pub sdp_mline_index: Option<u16>,
    pub username_fragment: Option<String>,
}

impl IceCandidate {
    fn into_rtc(self) -> RTCIceCandidateInit {
        RTCIceCandidateInit {
            candidate: self.candidate,
            sdp_mid: self.sdp_mid,
            sdp_mline_index: self.sdp_mline_index,
            username_fragment: self.username_fragment,
        }
    }
}

impl From<RTCIceCandidateInit> for IceCandidate {
    fn from(init: RTCIceCandidateInit) -> Self {
        Self {
            candidate: init.candidate,
            sdp_mid: init.sdp_mid,
            sdp_mline_index: init.sdp_mline_index,
            username_fragment: init.username_fragment,
        }
    }
}

/// Overall peer connection state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConnectionState {
    New,
    Connecting,
    Connected,
    Disconnected,
    Failed,
    Closed,
}

impl From<RTCPeerConnectionState> for ConnectionState {
    fn from(state: RTCPeerConnectionState) -> Self {
        match state {
            RTCPeerConnectionState::New => Self::New,
            RTCPeerConnectionState::Connecting => Self::Connecting,
            RTCPeerConnectionState::Connected => Self::Connected,
            RTCPeerConnectionState::Disconnected => Self::Disconnected,
            RTCPeerConnectionState::Failed => Self::Failed,
            RTCPeerConnectionState::Closed => Self::Closed,
            _ => Self::New,
        }
    }
}

/// ICE connection state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IceConnectionState {
    New,
    Checking,
    Connected,
    Completed,
    Disconnected,
    Failed,
    Closed,
}

impl From<RTCIceConnectionState> for IceConnectionState {
    fn from(state: RTCIceConnectionState) -> Self {
        match state {
            RTCIceConnectionState::New => Self::New,
            RTCIceConnectionState::Checking => Self::Checking,
            RTCIceConnectionState::Connected => Self::Connected,
            RTCIceConnectionState::Completed => Self::Completed,
            RTCIceConnectionState::Disconnected => Self::Disconnected,
            RTCIceConnectionState::Failed => Self::Failed,
            RTCIceConnectionState::Closed => Self::Closed,
            _ => Self::New,
        }
    }
}

/// ICE candidate gathering state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IceGatheringState {
    New,
    Gathering,
    Complete,
}

impl From<RTCIceGatheringState> for IceGatheringState {
    fn from(state: RTCIceGatheringState) -> Self {
        match state {
            RTCIceGatheringState::Gathering => Self::Gathering,
            RTCIceGatheringState::Complete => Self::Complete,
            _ => Self::New,
        }
    }
}

impl From<RTCIceGathererState> for IceGatheringState {
    fn from(state: RTCIceGathererState) -> Self {
        match state {
            RTCIceGathererState::Gathering => Self::Gathering,
            RTCIceGathererState::Complete => Self::Complete,
            _ => Self::New,
        }
    }
}

/// SDP offer/answer signaling state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SignalingState {
    Stable,
    HaveLocalOffer,
    HaveRemoteOffer,
    HaveLocalPranswer,
    HaveRemotePranswer,
    Closed,
}

impl From<RTCSignalingState> for SignalingState {
    fn from(state: RTCSignalingState) -> Self {
        match state {
            RTCSignalingState::Stable => Self::Stable,
            RTCSignalingState::HaveLocalOffer => Self::HaveLocalOffer,
            RTCSignalingState::HaveRemoteOffer => Self::HaveRemoteOffer,
            RTCSignalingState::HaveLocalPranswer => Self::HaveLocalPranswer,
            RTCSignalingState::HaveRemotePranswer => Self::HaveRemotePranswer,
            RTCSignalingState::Closed => Self::Closed,
            _ => Self::Stable,
        }
    }
}

/// WebRTC peer connection wrapper.
pub struct PeerConnection {
    inner: Arc<RTCPeerConnection>,
    /// Config as the caller set it (hostnames intact); `inner` holds the DNS-resolved rewrite.
    requested_config: Arc<std::sync::Mutex<PeerConnectionConfig>>,
    /// Inbound audio stage counters per remote track id (merged into `getStats`).
    inbound_stage_stats: InboundStageRegistry,
}

type InboundStageRegistry = Arc<std::sync::Mutex<HashMap<String, Weak<InboundAudioStageStats>>>>;

/// Registers a remote track's stage counters, pruning entries whose track is gone.
fn register_inbound_stage(registry: &InboundStageRegistry, track: &RemoteTrack) {
    let mut map = registry.lock().unwrap_or_else(|e| e.into_inner());
    map.retain(|_, w| w.strong_count() > 0);
    map.insert(track.id().to_owned(), Arc::downgrade(&track.stage_stats()));
}

impl Clone for PeerConnection {
    fn clone(&self) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
            requested_config: Arc::clone(&self.requested_config),
            inbound_stage_stats: Arc::clone(&self.inbound_stage_stats),
        }
    }
}

static SHARED_API: OnceLock<Arc<API>> = OnceLock::new();
/// API with a forced answering DTLS role (`DtlsRole::Client`). Built on first use.
static SHARED_API_DTLS_CLIENT: OnceLock<Arc<API>> = OnceLock::new();
/// API with a forced answering DTLS role (`DtlsRole::Server`). Built on first use.
static SHARED_API_DTLS_SERVER: OnceLock<Arc<API>> = OnceLock::new();

/// `WEBRTC_NAT_1TO1_IPS=127.0.0.1` (comma-separated) advertises host candidates on those
/// addresses — required for browser ↔ Node on the same machine when opening `http://127.0.0.1`.
fn apply_nat_1to1_from_env(settings: &mut SettingEngine) {
    let Ok(raw) = std::env::var("WEBRTC_NAT_1TO1_IPS") else {
        return;
    };
    let ips: Vec<String> = raw
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect();
    if ips.is_empty() {
        return;
    }
    settings.set_nat_1to1_ips(ips, RTCIceCandidateType::Host);
}

/// Which host candidates the ICE agent gathers, from the loopback env flags.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LoopbackMode {
    /// webrtc-rs default: real interfaces only.
    Default,
    /// `WEBRTC_INCLUDE_LOOPBACK_CANDIDATES=1`: real interfaces plus loopback.
    Include,
    /// `WEBRTC_LOOPBACK_ONLY_CANDIDATES=1`: loopback only. Wins over `Include`.
    Only,
}

/// `WEBRTC_INCLUDE_LOOPBACK_CANDIDATES=1` also gathers 127.0.0.1 host candidates. Off by default
/// (webrtc-rs default). Loopback-only tests use it: on macOS with the application firewall on,
/// inbound UDP on en0 to an unsigned test binary is dropped, while lo0 is exempt.
///
/// `WEBRTC_LOOPBACK_ONLY_CANDIDATES=1` gathers loopback candidates only, so ICE can never nominate
/// a pair on a real interface (the include flag only adds loopback, and ICE may still pick an en0
/// pair that the firewall then drops). For local test gates only (macOS application firewall):
/// never set it in production. CI leaves it unset.
fn apply_loopback_candidates_from_env(settings: &mut SettingEngine) {
    let include = std::env::var("WEBRTC_INCLUDE_LOOPBACK_CANDIDATES").ok();
    let only = std::env::var("WEBRTC_LOOPBACK_ONLY_CANDIDATES").ok();
    apply_loopback_mode(
        settings,
        loopback_settings(include.as_deref(), only.as_deref()),
    );
}

fn apply_loopback_mode(settings: &mut SettingEngine, mode: LoopbackMode) {
    match mode {
        LoopbackMode::Default => {}
        LoopbackMode::Include => settings.set_include_loopback_candidate(true),
        LoopbackMode::Only => {
            settings.set_include_loopback_candidate(true);
            settings.set_ip_filter(Box::new(|ip: std::net::IpAddr| ip.is_loopback()));
        }
    }
}

fn loopback_settings(include_raw: Option<&str>, only_raw: Option<&str>) -> LoopbackMode {
    if flag_on(only_raw) {
        LoopbackMode::Only
    } else if flag_on(include_raw) {
        LoopbackMode::Include
    } else {
        LoopbackMode::Default
    }
}

fn flag_on(raw: Option<&str>) -> bool {
    matches!(raw.map(str::trim), Some("1") | Some("true"))
}

/// Env override for the server-reflexive ICE acceptance wait, in milliseconds (0 to 5000).
const SRFLX_ACCEPTANCE_MIN_WAIT_ENV: &str = "NWR_ICE_SRFLX_ACCEPTANCE_MIN_WAIT_MS";
/// Largest accepted override, in milliseconds.
const SRFLX_ACCEPTANCE_MIN_WAIT_MAX_MS: u64 = 5000;

/// How long the controlling ICE agent waits before it nominates a pair with a server-reflexive
/// candidate. webrtc-rs defaults to 500 ms; nwr uses 0, because almost every client is behind
/// NAT and the wait added about 500 ms to every connect. A working host pair still wins: it has
/// the higher priority and succeeds first. Host, peer-reflexive and relay waits keep the
/// webrtc-rs defaults (0, 1000, 2000 ms).
fn apply_ice_acceptance_waits_from_env(settings: &mut SettingEngine) {
    let raw = std::env::var(SRFLX_ACCEPTANCE_MIN_WAIT_ENV).ok();
    settings.set_srflx_acceptance_min_wait(Some(srflx_acceptance_min_wait_from(raw.as_deref())));
}

/// Parses the `NWR_ICE_SRFLX_ACCEPTANCE_MIN_WAIT_MS` value. Unset means 0 ms; anything that is
/// not an integer from 0 to 5000 logs one warning and also means 0 ms.
fn srflx_acceptance_min_wait_from(raw: Option<&str>) -> Duration {
    let Some(raw) = raw else {
        return Duration::ZERO;
    };
    match raw.trim().parse::<u64>() {
        Ok(ms) if ms <= SRFLX_ACCEPTANCE_MIN_WAIT_MAX_MS => Duration::from_millis(ms),
        _ => {
            // stderr is always on (container logs); `log::warn!` reaches the opt-in native trace.
            let notice = format!(
                "{SRFLX_ACCEPTANCE_MIN_WAIT_ENV}={raw:?} is not an integer from 0 to {SRFLX_ACCEPTANCE_MIN_WAIT_MAX_MS}; using 0"
            );
            eprintln!("{notice}");
            log::warn!("{notice}");
            Duration::ZERO
        }
    }
}

/// The cached webrtc-rs API for `dtls_role`. The answering DTLS role lives on the
/// `SettingEngine`, which is per API, so each forced role gets its own cached API; `Auto` keeps
/// the original shared one.
fn shared_api(dtls_role: DtlsRole) -> Result<Arc<API>, CoreError> {
    let cell = match dtls_role {
        DtlsRole::Auto => &SHARED_API,
        DtlsRole::Client => &SHARED_API_DTLS_CLIENT,
        DtlsRole::Server => &SHARED_API_DTLS_SERVER,
    };
    if let Some(api) = cell.get() {
        return Ok(Arc::clone(api));
    }
    let api = build_api(dtls_role, None, true)?;
    let _ = cell.set(Arc::clone(&api));
    Ok(Arc::clone(cell.get().unwrap_or(&api)))
}

/// Builds a webrtc-rs API. `srflx_acceptance_min_wait` `None` reads the env override
/// (`apply_ice_acceptance_waits_from_env`); `Some` is the test-only constructor's fixed wait.
/// `host_candidates` `false` (test-only) gathers no host candidates at all.
fn build_api(
    dtls_role: DtlsRole,
    srflx_acceptance_min_wait: Option<Duration>,
    host_candidates: bool,
) -> Result<Arc<API>, CoreError> {
    let mut media_engine = MediaEngine::default();
    // Register Opus first with our fmtp (stereo + FEC; optional maxaveragebitrate). Default Opus uses the
    // same PT 111 and is skipped by MediaEngine::add_codec — otherwise offer/answer SDP only
    // gets webrtc-rs defaults (`minptime=10;useinbandfec=1`) without stereo.
    media_engine.register_codec(
        RTCRtpCodecParameters {
            capability: RTCRtpCodecCapability {
                mime_type: MIME_TYPE_OPUS.to_owned(),
                clock_rate: 48_000,
                channels: 2,
                sdp_fmtp_line: opus_sdp_fmtp_line(),
                rtcp_feedback: vec![],
            },
            payload_type: 111,
            ..Default::default()
        },
        RTPCodecType::Audio,
    )?;
    media_engine.register_default_codecs()?;
    // RFC 4733 DTMF: negotiated alongside G.711 so phone legs can send and receive digits.
    media_engine.register_codec(
        RTCRtpCodecParameters {
            capability: RTCRtpCodecCapability {
                mime_type: MIME_TYPE_TELEPHONE_EVENT.to_owned(),
                clock_rate: 8_000,
                channels: 0,
                sdp_fmtp_line: "0-16".to_owned(),
                rtcp_feedback: vec![],
            },
            payload_type: 101,
            ..Default::default()
        },
        RTPCodecType::Audio,
    )?;

    let mut registry = Registry::new();
    registry = register_default_interceptors(registry, &mut media_engine)?;

    let mut setting_engine = SettingEngine::default();
    apply_nat_1to1_from_env(&mut setting_engine);
    apply_loopback_candidates_from_env(&mut setting_engine);
    match srflx_acceptance_min_wait {
        None => apply_ice_acceptance_waits_from_env(&mut setting_engine),
        Some(wait) => setting_engine.set_srflx_acceptance_min_wait(Some(wait)),
    }
    if !host_candidates {
        setting_engine.set_ip_filter(Box::new(|_: std::net::IpAddr| false));
    }
    match dtls_role {
        DtlsRole::Auto => {}
        DtlsRole::Client => setting_engine.set_answering_dtls_role(DTLSRole::Client)?,
        DtlsRole::Server => setting_engine.set_answering_dtls_role(DTLSRole::Server)?,
    }

    let api = Arc::new(
        APIBuilder::new()
            .with_setting_engine(setting_engine)
            .with_media_engine(media_engine)
            .with_interceptor_registry(registry)
            .build(),
    );
    Ok(api)
}

impl PeerConnection {
    /// Creates a new peer connection with the given configuration.
    pub async fn new(config: PeerConnectionConfig) -> Result<Self, CoreError> {
        let original = config.clone();
        config.apply_debug_override();
        debug_call!(
            "core::peer_connection",
            "new",
            "ice_servers={}",
            config.ice_servers.len()
        );
        let api = shared_api(config.dtls_role)?;
        Self::new_with_api(api, original, config).await
    }

    /// Test-only: a peer connection on its own, uncached API. `srflx_acceptance_min_wait`
    /// `Some` replaces the env/default server-reflexive ICE acceptance wait (`None` keeps the
    /// production path); `host_candidates` `false` gathers no host candidates, so only
    /// server-reflexive (or relay) candidates exist. Lets a test compare waits in one process
    /// without mutating the environment.
    #[doc(hidden)]
    pub async fn new_for_ice_test(
        config: PeerConnectionConfig,
        srflx_acceptance_min_wait: Option<Duration>,
        host_candidates: bool,
    ) -> Result<Self, CoreError> {
        let original = config.clone();
        config.apply_debug_override();
        let api = build_api(config.dtls_role, srflx_acceptance_min_wait, host_candidates)?;
        Self::new_with_api(api, original, config).await
    }

    async fn new_with_api(
        api: Arc<API>,
        original: PeerConnectionConfig,
        mut config: PeerConnectionConfig,
    ) -> Result<Self, CoreError> {
        config.ice_servers = crate::ice_resolve::resolve_ice_servers(config.ice_servers).await;
        let rtc_config = config.into_rtc_configuration();
        let pc = Arc::new(api.new_peer_connection(rtc_config).await?);

        Ok(Self {
            inner: pc,
            requested_config: Arc::new(std::sync::Mutex::new(original)),
            inbound_stage_stats: Arc::new(std::sync::Mutex::new(HashMap::new())),
        })
    }

    /// Creates an SDP offer.
    pub async fn create_offer(
        &self,
        options: Option<OfferOptions>,
    ) -> Result<SessionDescription, CoreError> {
        let options = options.unwrap_or_default();
        if options.offer_to_receive_audio {
            self.ensure_recv_transceiver(RTPCodecType::Audio).await?;
        }
        if options.offer_to_receive_video {
            return Err(CoreError::InvalidState(
                "offerToReceiveVideo is not supported yet".into(),
            ));
        }
        let rtc_options = RTCOfferOptions {
            ice_restart: options.ice_restart,
            voice_activity_detection: options.voice_activity_detection,
        };
        let desc = self.inner.create_offer(Some(rtc_options)).await?;
        Ok(desc.into())
    }

    /// Creates an SDP answer.
    pub async fn create_answer(
        &self,
        options: Option<AnswerOptions>,
    ) -> Result<SessionDescription, CoreError> {
        let options = options.unwrap_or_default();
        let rtc_options = RTCAnswerOptions {
            voice_activity_detection: options.voice_activity_detection,
        };
        let desc = self.inner.create_answer(Some(rtc_options)).await?;
        Ok(desc.into())
    }

    async fn ensure_recv_transceiver(&self, kind: RTPCodecType) -> Result<(), CoreError> {
        let transceivers = self.inner.get_transceivers().await;
        for transceiver in transceivers {
            if transceiver.kind() == kind && transceiver.direction().has_recv() {
                return Ok(());
            }
        }
        self.inner
            .add_transceiver_from_kind(
                kind,
                Some(RTCRtpTransceiverInit {
                    direction: RTCRtpTransceiverDirection::Recvonly,
                    send_encodings: Vec::new(),
                }),
            )
            .await?;
        Ok(())
    }

    /// Sets the local session description.
    pub async fn set_local_description(&self, desc: SessionDescription) -> Result<(), CoreError> {
        debug_call!(
            "core::peer_connection",
            "set_local_description",
            "type={:?}",
            desc.sdp_type
        );
        self.inner.set_local_description(desc.into_rtc()?).await?;
        Ok(())
    }

    /// Sets the remote session description.
    pub async fn set_remote_description(
        &self,
        mut desc: SessionDescription,
    ) -> Result<(), CoreError> {
        debug_call!(
            "core::peer_connection",
            "set_remote_description",
            "type={:?}",
            desc.sdp_type
        );
        // Answers mirror the remote offer's Opus fmtp. Staging offers still ship webrtc-rs
        // defaults (`minptime=10;useinbandfec=1`). Enriching the offer *before* setRemote
        // makes createAnswer advertise stereo + FEC without SDP-munging the
        // answer (webrtc-rs rejects setLocalDescription when answer SDP was rewritten).
        if matches!(desc.sdp_type, SdpType::Offer) {
            desc.sdp = enrich_opus_sdp_fmtp(&desc.sdp);
        }
        self.inner.set_remote_description(desc.into_rtc()?).await?;
        Ok(())
    }

    /// Adds a trickle ICE candidate.
    pub async fn add_ice_candidate(&self, candidate: IceCandidate) -> Result<(), CoreError> {
        debug_call!(
            "core::peer_connection",
            "add_ice_candidate",
            "candidate={}",
            candidate.candidate
        );
        self.inner.add_ice_candidate(candidate.into_rtc()).await?;
        Ok(())
    }

    /// Creates a new outgoing data channel.
    pub async fn create_data_channel(
        &self,
        label: &str,
        options: Option<DataChannelOptions>,
    ) -> Result<DataChannel, CoreError> {
        debug_call!(
            "core::peer_connection",
            "create_data_channel",
            "label={label}"
        );
        let init = options.map(Into::into);
        let dc = self.inner.create_data_channel(label, init).await?;
        Ok(DataChannel::from_inner(dc))
    }

    /// Adds a local track to the connection.
    pub async fn add_track(
        &self,
        track: Arc<dyn TrackLocal + Send + Sync>,
    ) -> Result<RtpSender, CoreError> {
        debug_call!("core::peer_connection", "add_track");
        let sender = self.inner.add_track(track).await?;
        Ok(RtpSender::from_webrtc(sender))
    }

    /// Stops sending on the given sender (detaches the track).
    pub async fn remove_track(&self, sender: &RtpSender) -> Result<(), CoreError> {
        debug_call!(
            "core::peer_connection",
            "remove_track",
            "sender_id={}",
            sender.id()
        );
        self.inner
            .remove_track(&sender.inner())
            .await
            .map_err(|e| CoreError::Track(e.to_string()))
    }

    /// Adds a transceiver for a media kind or local track (Unified Plan).
    pub async fn add_transceiver(
        &self,
        source: TransceiverSource,
        init: Option<RtpTransceiverInit>,
    ) -> Result<RtpTransceiver, CoreError> {
        debug_call!("core::peer_connection", "add_transceiver");
        let rtc_init = init.map(Into::into);
        let transceiver = match source {
            TransceiverSource::Kind(kind) => {
                self.inner
                    .add_transceiver_from_kind(track_kind_to_rtp(kind), rtc_init)
                    .await?
            }
            TransceiverSource::Track(track) => {
                self.inner
                    .add_transceiver_from_track(track, rtc_init)
                    .await?
            }
        };
        Ok(RtpTransceiver::from_webrtc(transceiver))
    }

    /// Returns all RTP transceivers on this connection.
    pub async fn get_transceivers(&self) -> Vec<RtpTransceiver> {
        self.inner
            .get_transceivers()
            .await
            .into_iter()
            .map(RtpTransceiver::from_webrtc)
            .collect()
    }

    /// Returns all RTP senders (one per transceiver sender leg).
    pub async fn get_senders(&self) -> Vec<RtpSender> {
        let mut senders = Vec::new();
        for transceiver in self.inner.get_transceivers().await {
            senders.push(RtpSender::from_webrtc(transceiver.sender().await));
        }
        senders
    }

    /// Returns all RTP receivers (one per transceiver receiver leg).
    pub async fn get_receivers(&self) -> Vec<RtpReceiver> {
        let mut receivers = Vec::new();
        for transceiver in self.inner.get_transceivers().await {
            receivers.push(RtpReceiver::from_webrtc(transceiver.receiver().await));
        }
        receivers
    }

    /// Closes the peer connection.
    pub async fn close(&self) -> Result<(), CoreError> {
        debug_call!("core::peer_connection", "close");
        if self.connection_state() == ConnectionState::Closed {
            return Ok(());
        }
        match self.inner.close().await {
            Ok(()) => Ok(()),
            Err(err) if is_benign_teardown_error(&err) => Ok(()),
            Err(err) => Err(err.into()),
        }
    }

    /// Returns the current connection state.
    pub fn connection_state(&self) -> ConnectionState {
        self.inner.connection_state().into()
    }

    /// Returns the current ICE connection state.
    pub fn ice_connection_state(&self) -> IceConnectionState {
        self.inner.ice_connection_state().into()
    }

    /// Returns the current ICE gathering state.
    pub fn ice_gathering_state(&self) -> IceGatheringState {
        self.inner.ice_gathering_state().into()
    }

    /// Returns the current signaling state.
    pub fn signaling_state(&self) -> SignalingState {
        self.inner.signaling_state().into()
    }

    /// Updates ICE servers and transport policy mid-session (W3C `setConfiguration`).
    pub async fn set_configuration(&self, config: PeerConnectionConfig) -> Result<(), CoreError> {
        debug_call!(
            "core::peer_connection",
            "set_configuration",
            "ice_servers={}",
            config.ice_servers.len()
        );
        let original = config.clone();
        let mut config = config;
        config.apply_debug_override();
        config.ice_servers = crate::ice_resolve::resolve_ice_servers(config.ice_servers).await;
        self.inner
            .set_configuration(config.into_rtc_configuration())
            .await?;
        *self
            .requested_config
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = original;
        Ok(())
    }

    /// Returns the configuration as last set by the caller (hostnames intact, W3C `getConfiguration`).
    pub async fn get_configuration(&self) -> PeerConnectionConfig {
        self.requested_config
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Triggers ICE restart and negotiation-needed (W3C `restartIce`).
    pub async fn restart_ice(&self) -> Result<(), CoreError> {
        debug_call!("core::peer_connection", "restart_ice");
        self.inner.restart_ice().await?;
        Ok(())
    }

    /// Collects WebRTC statistics as a JSON object keyed by stat id.
    pub async fn get_stats_json(&self) -> Result<String, CoreError> {
        let report = self.inner.get_stats().await;
        let value = serde_json::to_value(&report.reports)
            .map_err(|e| CoreError::InvalidState(format!("stats serialization failed: {e}")))?;
        let snapshots: HashMap<String, InboundAudioStatsSnapshot> = self
            .inbound_stage_stats
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .filter_map(|(id, w)| w.upgrade().map(|s| (id.clone(), s.snapshot())))
            .collect();
        let merged = merge_inbound_stage_stats(value, &snapshots);
        serde_json::to_string(&merged)
            .map_err(|e| CoreError::InvalidState(format!("stats serialization failed: {e}")))
    }

    /// Registers a handler for local ICE candidates.
    pub fn on_ice_candidate(&self, handler: impl Fn(Option<IceCandidate>) + Send + Sync + 'static) {
        self.inner.on_ice_candidate(Box::new(move |candidate| {
            let mapped = candidate.and_then(|c| c.to_json().ok().map(IceCandidate::from));
            debug_evt!(
                "core::peer_connection",
                "icecandidate",
                "present={}",
                mapped.is_some()
            );
            handler(mapped);
            Box::pin(async {})
        }));
    }

    /// Registers a handler for incoming remote tracks.
    pub fn on_track(&self, handler: impl Fn(RemoteTrack) + Send + Sync + 'static) {
        let registry = Arc::clone(&self.inbound_stage_stats);
        self.inner.on_track(Box::new(move |track, receiver, _| {
            let remote = RemoteTrack::from_inner(track, Some(receiver));
            register_inbound_stage(&registry, &remote);
            debug_evt!("core::peer_connection", "track", "id={}", remote.id());
            handler(remote);
            Box::pin(async {})
        }));
    }

    /// Registers a handler for incoming data channels.
    pub fn on_data_channel(&self, handler: impl Fn(DataChannel) + Send + Sync + 'static) {
        self.inner.on_data_channel(Box::new(move |dc| {
            let channel = DataChannel::from_inner(dc);
            debug_evt!(
                "core::peer_connection",
                "datachannel",
                "label={}",
                channel.label()
            );
            handler(channel);
            Box::pin(async {})
        }));
    }

    /// Registers a handler for connection state changes.
    pub fn on_connection_state_change(
        &self,
        handler: impl Fn(ConnectionState) + Send + Sync + 'static,
    ) {
        self.inner
            .on_peer_connection_state_change(Box::new(move |state| {
                debug_evt!(
                    "core::peer_connection",
                    "connectionstatechange",
                    "{state:?}"
                );
                handler(state.into());
                Box::pin(async {})
            }));
    }

    /// Registers a handler for ICE connection state changes.
    pub fn on_ice_connection_state_change(
        &self,
        handler: impl Fn(IceConnectionState) + Send + Sync + 'static,
    ) {
        self.inner
            .on_ice_connection_state_change(Box::new(move |state| {
                debug_evt!(
                    "core::peer_connection",
                    "iceconnectionstatechange",
                    "{state:?}"
                );
                handler(state.into());
                Box::pin(async {})
            }));
    }

    /// Registers a handler for ICE gathering state changes.
    pub fn on_ice_gathering_state_change(
        &self,
        handler: impl Fn(IceGatheringState) + Send + Sync + 'static,
    ) {
        self.inner
            .on_ice_gathering_state_change(Box::new(move |state| {
                debug_evt!(
                    "core::peer_connection",
                    "icegatheringstatechange",
                    "{state:?}"
                );
                handler(state.into());
                Box::pin(async {})
            }));
    }

    /// Registers a handler for signaling state changes.
    pub fn on_signaling_state_change(
        &self,
        handler: impl Fn(SignalingState) + Send + Sync + 'static,
    ) {
        self.inner.on_signaling_state_change(Box::new(move |state| {
            debug_evt!("core::peer_connection", "signalingstatechange", "{state:?}");
            handler(state.into());
            Box::pin(async {})
        }));
    }

    /// Subscribes to all peer connection events via async channels.
    pub fn subscribe_events(&self) -> PeerConnectionEvents {
        let (senders, events) = PeerConnectionEventSenders::new();
        self.wire_event_senders(senders);
        events
    }

    fn wire_event_senders(&self, senders: PeerConnectionEventSenders) {
        let ice_tx = senders.ice_candidates;
        self.inner.on_ice_candidate(Box::new(move |candidate| {
            let mapped = candidate.and_then(|c| c.to_json().ok().map(IceCandidate::from));
            debug_evt!(
                "core::peer_connection",
                "icecandidate",
                "present={}",
                mapped.is_some()
            );
            let _ = ice_tx.send(mapped);
            Box::pin(async {})
        }));

        let track_tx = senders.tracks;
        let registry = Arc::clone(&self.inbound_stage_stats);
        self.inner.on_track(Box::new(move |track, receiver, _| {
            let remote = RemoteTrack::from_inner(track, Some(receiver));
            register_inbound_stage(&registry, &remote);
            debug_evt!("core::peer_connection", "track", "id={}", remote.id());
            let _ = track_tx.send(remote);
            Box::pin(async {})
        }));

        let dc_tx = senders.data_channels;
        self.inner.on_data_channel(Box::new(move |dc| {
            let channel = DataChannel::from_inner(dc);
            debug_evt!(
                "core::peer_connection",
                "datachannel",
                "label={}",
                channel.label()
            );
            let _ = dc_tx.send(channel);
            Box::pin(async {})
        }));

        let conn_tx = senders.connection_state;
        self.inner
            .on_peer_connection_state_change(Box::new(move |state| {
                debug_evt!(
                    "core::peer_connection",
                    "connectionstatechange",
                    "{state:?}"
                );
                let _ = conn_tx.send(state.into());
                Box::pin(async {})
            }));

        let ice_conn_tx = senders.ice_connection_state;
        self.inner
            .on_ice_connection_state_change(Box::new(move |state| {
                debug_evt!(
                    "core::peer_connection",
                    "iceconnectionstatechange",
                    "{state:?}"
                );
                let _ = ice_conn_tx.send(state.into());
                Box::pin(async {})
            }));

        let ice_gather_tx = senders.ice_gathering_state;
        self.inner
            .on_ice_gathering_state_change(Box::new(move |state| {
                debug_evt!(
                    "core::peer_connection",
                    "icegatheringstatechange",
                    "{state:?}"
                );
                let _ = ice_gather_tx.send(state.into());
                Box::pin(async {})
            }));

        let signaling_tx = senders.signaling_state;
        self.inner.on_signaling_state_change(Box::new(move |state| {
            debug_evt!("core::peer_connection", "signalingstatechange", "{state:?}");
            let _ = signaling_tx.send(state.into());
            Box::pin(async {})
        }));

        let neg_tx = senders.negotiation_needed;
        self.inner.on_negotiation_needed(Box::new(move || {
            debug_evt!("core::peer_connection", "negotiationneeded");
            let _ = neg_tx.send(());
            Box::pin(async {})
        }));
    }

    /// Returns a promise that resolves when ICE gathering completes.
    pub async fn gathering_complete(&self) {
        let mut rx = self.inner.gathering_complete_promise().await;
        let _ = rx.recv().await;
    }

    /// Returns the current local description, if set.
    pub async fn local_description(&self) -> Option<SessionDescription> {
        self.inner.local_description().await.map(Into::into)
    }

    /// Returns the current remote description, if set.
    pub async fn remote_description(&self) -> Option<SessionDescription> {
        self.inner.remote_description().await.map(Into::into)
    }
}

#[cfg(test)]
mod loopback_env_tests {
    use super::{loopback_settings, LoopbackMode};

    #[test]
    fn loopback_settings_parses_flags() {
        assert_eq!(loopback_settings(None, None), LoopbackMode::Default);
        assert_eq!(loopback_settings(Some("1"), None), LoopbackMode::Include);
        assert_eq!(loopback_settings(Some("true"), None), LoopbackMode::Include);
        assert_eq!(loopback_settings(None, Some("1")), LoopbackMode::Only);
        assert_eq!(loopback_settings(None, Some("true")), LoopbackMode::Only);
        assert_eq!(loopback_settings(Some("1"), Some("1")), LoopbackMode::Only);
        assert_eq!(
            loopback_settings(Some("0"), Some("0")),
            LoopbackMode::Default
        );
        assert_eq!(loopback_settings(Some(""), Some("")), LoopbackMode::Default);
        assert_eq!(
            loopback_settings(Some("1"), Some("0")),
            LoopbackMode::Include
        );
    }
}

#[cfg(test)]
mod ice_acceptance_wait_tests {
    use std::time::Duration;

    use super::srflx_acceptance_min_wait_from;

    #[test]
    fn srflx_wait_defaults_to_zero() {
        assert_eq!(srflx_acceptance_min_wait_from(None), Duration::ZERO);
        assert_eq!(srflx_acceptance_min_wait_from(Some("0")), Duration::ZERO);
    }

    #[test]
    fn srflx_wait_accepts_0_to_5000_ms() {
        assert_eq!(
            srflx_acceptance_min_wait_from(Some("250")),
            Duration::from_millis(250)
        );
        assert_eq!(
            srflx_acceptance_min_wait_from(Some("5000")),
            Duration::from_millis(5000)
        );
    }

    #[test]
    fn srflx_wait_rejects_invalid_values_with_zero() {
        for raw in ["5001", "-1", "abc", ""] {
            assert_eq!(
                srflx_acceptance_min_wait_from(Some(raw)),
                Duration::ZERO,
                "{raw:?}"
            );
        }
    }
}
