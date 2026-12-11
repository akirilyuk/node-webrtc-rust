//! RTCPeerConnection NAPI bindings.

use std::sync::Arc;

use napi::bindgen_prelude::*;
use napi::JsFunction;
use napi_derive::napi;
use node_webrtc_rust_core::{
    debug_call, rtp_kind_from_str, ConnectionState, IceCandidate, IceConnectionState,
    IceGatheringState, PeerConnection, RemoteTrack, SessionDescription, SignalingState,
    TransceiverSource,
};
use tokio::sync::{mpsc, Mutex};

use crate::config::{
    answer_options_from_js, core_err, offer_options_from_js, to_js_unknown, JsRTCAnswerOptions,
    JsRTCConfiguration, JsRTCIceCandidate, JsRTCOfferOptions, JsRTCSessionDescription,
};
use crate::data_channel::{JsRTCDataChannel, JsRTCDataChannelInit};
use crate::events::{
    create_event_callback, create_void_callback, wire_event_channel, wire_void_channel,
    EventsShutdown,
};
use crate::media::{JsLocalAudioTrack, JsMediaStreamTrack};
use crate::rtp_receiver::JsRtpReceiver;
use crate::rtp_sender::JsRtpSender;
use crate::rtp_transceiver::{transceiver_init_from_js, JsRTCRtpTransceiverInit, JsRtpTransceiver};

struct EventState {
    ice_candidates: Option<mpsc::UnboundedReceiver<Option<IceCandidate>>>,
    tracks: Option<mpsc::UnboundedReceiver<RemoteTrack>>,
    data_channels: Option<mpsc::UnboundedReceiver<node_webrtc_rust_core::DataChannel>>,
    connection_state: Option<mpsc::UnboundedReceiver<ConnectionState>>,
    ice_connection_state: Option<mpsc::UnboundedReceiver<IceConnectionState>>,
    ice_gathering_state: Option<mpsc::UnboundedReceiver<IceGatheringState>>,
    signaling_state: Option<mpsc::UnboundedReceiver<SignalingState>>,
    negotiation_needed: Option<mpsc::UnboundedReceiver<()>>,
}

impl EventState {
    fn new() -> Self {
        Self {
            ice_candidates: None,
            tracks: None,
            data_channels: None,
            connection_state: None,
            ice_connection_state: None,
            ice_gathering_state: None,
            signaling_state: None,
            negotiation_needed: None,
        }
    }

    fn subscribe(&mut self, pc: &PeerConnection) {
        if self.ice_candidates.is_some() {
            return;
        }

        let events = pc.subscribe_events();
        self.ice_candidates = Some(events.ice_candidates);
        self.tracks = Some(events.tracks);
        self.data_channels = Some(events.data_channels);
        self.connection_state = Some(events.connection_state);
        self.ice_connection_state = Some(events.ice_connection_state);
        self.ice_gathering_state = Some(events.ice_gathering_state);
        self.signaling_state = Some(events.signaling_state);
        self.negotiation_needed = Some(events.negotiation_needed);
    }
}

/// WebRTC peer connection exposed to JavaScript.
#[napi]
pub struct JsPeerConnection {
    inner: Arc<PeerConnection>,
    events: Arc<Mutex<EventState>>,
    /// Triggered when `close()` finishes: every event forwarder of this connection (and of its
    /// data channels) then releases its ThreadsafeFunction, so Node can exit.
    shutdown: EventsShutdown,
}

#[napi]
impl JsPeerConnection {
    #[napi(constructor)]
    pub fn new(config: Option<JsRTCConfiguration>) -> Result<Self> {
        debug_call!("bindings::peer_connection", "new");
        let config = config.unwrap_or_default();
        crate::config::parse_dtls_role(config.dtls_role.as_deref())?;
        let config = config.into();
        let inner = block_on(PeerConnection::new(config)).map_err(core_err)?;
        Ok(Self {
            inner: Arc::new(inner),
            events: Arc::new(Mutex::new(EventState::new())),
            shutdown: EventsShutdown::new(),
        })
    }

    #[napi(getter)]
    pub fn connection_state(&self) -> String {
        connection_state_to_string(self.inner.connection_state())
    }

    #[napi(getter)]
    pub fn ice_connection_state(&self) -> String {
        ice_connection_state_to_string(self.inner.ice_connection_state())
    }

    #[napi(getter)]
    pub fn ice_gathering_state(&self) -> String {
        ice_gathering_state_to_string(self.inner.ice_gathering_state())
    }

    #[napi(getter)]
    pub fn signaling_state(&self) -> String {
        signaling_state_to_string(self.inner.signaling_state())
    }

    #[napi]
    pub async fn create_offer(
        &self,
        options: Option<JsRTCOfferOptions>,
    ) -> Result<JsRTCSessionDescription> {
        debug_call!("bindings::peer_connection", "create_offer");
        self.inner
            .create_offer(Some(offer_options_from_js(options)))
            .await
            .map(JsRTCSessionDescription::from)
            .map_err(core_err)
    }

    #[napi]
    pub async fn create_answer(
        &self,
        options: Option<JsRTCAnswerOptions>,
    ) -> Result<JsRTCSessionDescription> {
        debug_call!("bindings::peer_connection", "create_answer");
        self.inner
            .create_answer(Some(answer_options_from_js(options)))
            .await
            .map(JsRTCSessionDescription::from)
            .map_err(core_err)
    }

    #[napi]
    pub async fn set_local_description(&self, desc: JsRTCSessionDescription) -> Result<()> {
        debug_call!(
            "bindings::peer_connection",
            "set_local_description",
            "type={}",
            desc.r#type
        );
        let desc = SessionDescription::try_from(desc)?;
        self.inner
            .set_local_description(desc)
            .await
            .map_err(core_err)
    }

    #[napi]
    pub async fn set_remote_description(&self, desc: JsRTCSessionDescription) -> Result<()> {
        debug_call!(
            "bindings::peer_connection",
            "set_remote_description",
            "type={}",
            desc.r#type
        );
        let desc = SessionDescription::try_from(desc)?;
        self.inner
            .set_remote_description(desc)
            .await
            .map_err(core_err)
    }

    #[napi]
    pub async fn add_ice_candidate(&self, candidate: JsRTCIceCandidate) -> Result<()> {
        debug_call!(
            "bindings::peer_connection",
            "add_ice_candidate",
            "candidate={}",
            candidate.candidate
        );
        self.inner
            .add_ice_candidate(candidate.into())
            .await
            .map_err(core_err)
    }

    #[napi]
    pub async fn add_track(&self, track: &JsLocalAudioTrack) -> Result<JsRtpSender> {
        debug_call!("bindings::peer_connection", "add_track");
        let inner_track = track.inner();
        let sender = self
            .inner
            .add_track(inner_track.as_track_local())
            .await
            .map_err(core_err)?;
        Ok(JsRtpSender::new(sender, inner_track))
    }

    #[napi]
    pub async fn remove_track(&self, sender: &crate::rtp_sender::JsRtpSender) -> Result<()> {
        debug_call!("bindings::peer_connection", "remove_track");
        self.inner
            .remove_track(sender.inner())
            .await
            .map_err(core_err)
    }

    #[napi]
    pub async fn add_transceiver(
        &self,
        kind: Option<String>,
        track: Option<&JsLocalAudioTrack>,
        init: Option<JsRTCRtpTransceiverInit>,
    ) -> Result<JsRtpTransceiver> {
        debug_call!("bindings::peer_connection", "add_transceiver");
        let rtc_init = Some(transceiver_init_from_js(init));
        let transceiver = match (kind.as_deref(), track) {
            (Some(kind), None) => {
                let parsed = rtp_kind_from_str(kind).map_err(core_err)?;
                (
                    self.inner
                        .add_transceiver(TransceiverSource::Kind(parsed), rtc_init)
                        .await
                        .map_err(core_err)?,
                    None,
                )
            }
            (None, Some(track)) => (
                self.inner
                    .add_transceiver(
                        TransceiverSource::Track(track.inner().as_track_local()),
                        rtc_init,
                    )
                    .await
                    .map_err(core_err)?,
                Some(track.inner()),
            ),
            (Some(_), Some(_)) => {
                return Err(napi::Error::from_reason(
                    "addTransceiver: pass either kind or track, not both",
                ))
            }
            (None, None) => {
                return Err(napi::Error::from_reason(
                    "addTransceiver: kind or track is required",
                ))
            }
        };
        Ok(JsRtpTransceiver::from_transceiver(transceiver.0, transceiver.1).await)
    }

    #[napi]
    pub async fn get_transceivers(&self) -> Result<Vec<JsRtpTransceiver>> {
        debug_call!("bindings::peer_connection", "get_transceivers");
        let mut out = Vec::new();
        for transceiver in self.inner.get_transceivers().await {
            out.push(JsRtpTransceiver::from_transceiver(transceiver, None).await);
        }
        Ok(out)
    }

    #[napi]
    pub async fn get_senders(&self) -> Result<Vec<JsRtpSender>> {
        debug_call!("bindings::peer_connection", "get_senders");
        Ok(self
            .inner
            .get_senders()
            .await
            .into_iter()
            .map(JsRtpSender::from_sender)
            .collect())
    }

    #[napi]
    pub async fn get_receivers(&self) -> Result<Vec<JsRtpReceiver>> {
        debug_call!("bindings::peer_connection", "get_receivers");
        Ok(self
            .inner
            .get_receivers()
            .await
            .into_iter()
            .map(JsRtpReceiver::from_receiver)
            .collect())
    }

    #[napi]
    pub async fn create_data_channel(
        &self,
        label: String,
        options: Option<JsRTCDataChannelInit>,
    ) -> Result<JsRTCDataChannel> {
        debug_call!(
            "bindings::peer_connection",
            "create_data_channel",
            "label={label}"
        );
        let channel = self
            .inner
            .create_data_channel(&label, options.map(Into::into))
            .await
            .map_err(core_err)?;
        Ok(JsRTCDataChannel::new(channel, &self.shutdown))
    }

    #[napi]
    pub async fn close(&self) -> Result<()> {
        debug_call!("bindings::peer_connection", "close");
        let result = self.inner.close().await.map_err(core_err);
        // The connection is terminal now, even when close reported an error: events emitted
        // during close are already queued and are still delivered before the forwarders stop.
        self.shutdown.trigger();
        result
    }

    #[napi]
    pub async fn gathering_complete(&self) {
        debug_call!("bindings::peer_connection", "gathering_complete");
        self.inner.gathering_complete().await;
    }

    #[napi]
    pub async fn set_configuration(&self, config: JsRTCConfiguration) -> Result<()> {
        debug_call!("bindings::peer_connection", "set_configuration");
        let requested = crate::config::parse_dtls_role(config.dtls_role.as_deref())?;
        let current = self.inner.get_configuration().await.dtls_role;
        crate::config::check_dtls_role_unchanged(config.dtls_role.is_some(), requested, current)?;
        let mut core_config: node_webrtc_rust_core::PeerConnectionConfig = config.into();
        // The role is fixed at creation: an omitted dtlsRole keeps it.
        core_config.dtls_role = current;
        self.inner
            .set_configuration(core_config)
            .await
            .map_err(core_err)
    }

    #[napi]
    pub async fn get_configuration(&self) -> Result<JsRTCConfiguration> {
        debug_call!("bindings::peer_connection", "get_configuration");
        Ok(self.inner.get_configuration().await.into())
    }

    #[napi]
    pub async fn restart_ice(&self) -> Result<()> {
        debug_call!("bindings::peer_connection", "restart_ice");
        self.inner.restart_ice().await.map_err(core_err)
    }

    #[napi]
    pub async fn get_stats(&self) -> Result<String> {
        debug_call!("bindings::peer_connection", "get_stats");
        self.inner.get_stats_json().await.map_err(core_err)
    }

    #[napi]
    pub async fn local_description(&self) -> Result<Option<JsRTCSessionDescription>> {
        debug_call!("bindings::peer_connection", "local_description");
        Ok(self
            .inner
            .local_description()
            .await
            .map(JsRTCSessionDescription::from))
    }

    #[napi]
    pub async fn remote_description(&self) -> Result<Option<JsRTCSessionDescription>> {
        debug_call!("bindings::peer_connection", "remote_description");
        Ok(self
            .inner
            .remote_description()
            .await
            .map(JsRTCSessionDescription::from))
    }

    #[napi]
    pub fn set_on_ice_candidate(&self, env: Env, callback: JsFunction) -> Result<()> {
        debug_call!("bindings::peer_connection", "set_on_ice_candidate");
        let mut events = self.events.blocking_lock();
        events.subscribe(&self.inner);
        let rx = events
            .ice_candidates
            .take()
            .expect("event receivers initialized");
        let tsfn = create_event_callback(&env, callback, |ctx| -> Result<Vec<napi::JsUnknown>> {
            match ctx.value {
                None => to_js_unknown(&ctx.env, ctx.env.get_null()?).map(|value| vec![value]),
                Some(candidate) => to_js_unknown(&ctx.env, JsRTCIceCandidate::from(candidate))
                    .map(|value| vec![value]),
            }
        })?;
        wire_event_channel(rx, tsfn, self.shutdown.clone());
        Ok(())
    }

    #[napi]
    pub fn set_on_track(&self, env: Env, callback: JsFunction) -> Result<()> {
        debug_call!("bindings::peer_connection", "set_on_track");
        let mut events = self.events.blocking_lock();
        events.subscribe(&self.inner);
        let rx = events.tracks.take().expect("event receivers initialized");
        let track_shutdown = self.shutdown.clone();
        let tsfn = create_event_callback(
            &env,
            callback,
            move |ctx| -> Result<Vec<JsMediaStreamTrack>> {
                Ok(vec![JsMediaStreamTrack::from_remote(
                    ctx.value,
                    &track_shutdown,
                )])
            },
        )?;
        wire_event_channel(rx, tsfn, self.shutdown.clone());
        Ok(())
    }

    #[napi]
    pub fn set_on_data_channel(&self, env: Env, callback: JsFunction) -> Result<()> {
        debug_call!("bindings::peer_connection", "set_on_data_channel");
        let mut events = self.events.blocking_lock();
        events.subscribe(&self.inner);
        let rx = events
            .data_channels
            .take()
            .expect("event receivers initialized");
        let channel_shutdown = self.shutdown.clone();
        let tsfn = create_event_callback(
            &env,
            callback,
            move |ctx| -> Result<Vec<JsRTCDataChannel>> {
                Ok(vec![JsRTCDataChannel::new(ctx.value, &channel_shutdown)])
            },
        )?;
        wire_event_channel(rx, tsfn, self.shutdown.clone());
        Ok(())
    }

    #[napi]
    pub fn set_on_connection_state_change(&self, env: Env, callback: JsFunction) -> Result<()> {
        debug_call!(
            "bindings::peer_connection",
            "set_on_connection_state_change"
        );
        let mut events = self.events.blocking_lock();
        events.subscribe(&self.inner);
        let rx = events
            .connection_state
            .take()
            .expect("event receivers initialized");
        let tsfn = create_event_callback(&env, callback, |ctx| {
            Ok(vec![ctx
                .env
                .create_string(&connection_state_to_string(ctx.value))?])
        })?;
        wire_event_channel(rx, tsfn, self.shutdown.clone());
        Ok(())
    }

    #[napi]
    pub fn set_on_ice_connection_state_change(&self, env: Env, callback: JsFunction) -> Result<()> {
        debug_call!(
            "bindings::peer_connection",
            "set_on_ice_connection_state_change"
        );
        let mut events = self.events.blocking_lock();
        events.subscribe(&self.inner);
        let rx = events
            .ice_connection_state
            .take()
            .expect("event receivers initialized");
        let tsfn = create_event_callback(&env, callback, |ctx| {
            Ok(vec![ctx.env.create_string(
                &ice_connection_state_to_string(ctx.value),
            )?])
        })?;
        wire_event_channel(rx, tsfn, self.shutdown.clone());
        Ok(())
    }

    #[napi]
    pub fn set_on_ice_gathering_state_change(&self, env: Env, callback: JsFunction) -> Result<()> {
        debug_call!(
            "bindings::peer_connection",
            "set_on_ice_gathering_state_change"
        );
        let mut events = self.events.blocking_lock();
        events.subscribe(&self.inner);
        let rx = events
            .ice_gathering_state
            .take()
            .expect("event receivers initialized");
        let tsfn = create_event_callback(&env, callback, |ctx| {
            Ok(vec![ctx.env.create_string(
                &ice_gathering_state_to_string(ctx.value),
            )?])
        })?;
        wire_event_channel(rx, tsfn, self.shutdown.clone());
        Ok(())
    }

    #[napi]
    pub fn set_on_signaling_state_change(&self, env: Env, callback: JsFunction) -> Result<()> {
        debug_call!("bindings::peer_connection", "set_on_signaling_state_change");
        let mut events = self.events.blocking_lock();
        events.subscribe(&self.inner);
        let rx = events
            .signaling_state
            .take()
            .expect("event receivers initialized");
        let tsfn = create_event_callback(&env, callback, |ctx| {
            Ok(vec![ctx
                .env
                .create_string(&signaling_state_to_string(ctx.value))?])
        })?;
        wire_event_channel(rx, tsfn, self.shutdown.clone());
        Ok(())
    }

    #[napi]
    pub fn set_on_negotiation_needed(&self, env: Env, callback: JsFunction) -> Result<()> {
        debug_call!("bindings::peer_connection", "set_on_negotiation_needed");
        let mut events = self.events.blocking_lock();
        events.subscribe(&self.inner);
        let rx = events
            .negotiation_needed
            .take()
            .expect("event receivers initialized");
        let tsfn = create_void_callback(&env, callback)?;
        wire_void_channel(rx, tsfn, self.shutdown.clone());
        Ok(())
    }
}

fn connection_state_to_string(state: ConnectionState) -> String {
    match state {
        ConnectionState::New => "new".to_string(),
        ConnectionState::Connecting => "connecting".to_string(),
        ConnectionState::Connected => "connected".to_string(),
        ConnectionState::Disconnected => "disconnected".to_string(),
        ConnectionState::Failed => "failed".to_string(),
        ConnectionState::Closed => "closed".to_string(),
    }
}

fn ice_connection_state_to_string(state: IceConnectionState) -> String {
    match state {
        IceConnectionState::New => "new".to_string(),
        IceConnectionState::Checking => "checking".to_string(),
        IceConnectionState::Connected => "connected".to_string(),
        IceConnectionState::Completed => "completed".to_string(),
        IceConnectionState::Disconnected => "disconnected".to_string(),
        IceConnectionState::Failed => "failed".to_string(),
        IceConnectionState::Closed => "closed".to_string(),
    }
}

fn ice_gathering_state_to_string(state: node_webrtc_rust_core::IceGatheringState) -> String {
    match state {
        node_webrtc_rust_core::IceGatheringState::Gathering => "gathering".to_string(),
        node_webrtc_rust_core::IceGatheringState::Complete => "complete".to_string(),
        node_webrtc_rust_core::IceGatheringState::New => "new".to_string(),
    }
}

fn signaling_state_to_string(state: node_webrtc_rust_core::SignalingState) -> String {
    match state {
        node_webrtc_rust_core::SignalingState::Stable => "stable".to_string(),
        node_webrtc_rust_core::SignalingState::HaveLocalOffer => "have-local-offer".to_string(),
        node_webrtc_rust_core::SignalingState::HaveRemoteOffer => "have-remote-offer".to_string(),
        node_webrtc_rust_core::SignalingState::HaveLocalPranswer => {
            "have-local-pranswer".to_string()
        }
        node_webrtc_rust_core::SignalingState::HaveRemotePranswer => {
            "have-remote-pranswer".to_string()
        }
        node_webrtc_rust_core::SignalingState::Closed => "closed".to_string(),
    }
}
