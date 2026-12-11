//! MediaStream and MediaStreamTrack NAPI bindings.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use napi::bindgen_prelude::*;
use napi::threadsafe_function::{
    ErrorStrategy, ThreadSafeCallContext, ThreadsafeFunction, ThreadsafeFunctionCallMode,
};
use napi::JsFunction;
use napi::JsUnknown;
use napi_derive::napi;
use node_webrtc_rust_core::{
    debug_call, DtmfOptions, LocalAudioTrack, MediaStreamTrack, RemoteTrack, TrackKind,
};

use crate::config::to_js_unknown;
use crate::events::EventsShutdown;
use crate::mixer::mix_pump::NativeTtsQueue;

/// Optional JS listener for VoiceAgent TTS PCM (and future native writers).
/// Uses {@link ErrorStrategy::Fatal} so the JS callback is `(data, durationMs)` —
/// not Node-style `(err, data, durationMs)` (CalleeHandled default prepends `null`).
pub(crate) type WriteSampleTee = ThreadsafeFunction<(Vec<u8>, u32), ErrorStrategy::Fatal>;

/// Media stream track exposed to JavaScript.
#[napi]
pub struct JsMediaStreamTrack {
    id: String,
    kind: String,
    stream_id: String,
    enabled: bool,
    remote: Option<RemoteTrack>,
    /// Optional JS listener notified with every PCM chunk read from this remote track.
    read_tee: Arc<Mutex<Option<WriteSampleTee>>>,
    /// Forwarder task for the DTMF listener (aborted when the listener is replaced).
    dtmf_task: Arc<Mutex<Option<tokio::task::JoinHandle<()>>>>,
    /// Shutdown of the peer connection that received this track. Once it fires, the read tee
    /// and the DTMF listener are released (their threadsafe functions keep Node alive) and new
    /// ones are not installed.
    shutdown: EventsShutdown,
}

/// JS callback receiving one DTMF digit (`0-9*#A-D`) per received tone.
type DtmfListener = ThreadsafeFunction<String, ErrorStrategy::Fatal>;

impl JsMediaStreamTrack {
    /// A track received by a peer connection; `peer_shutdown` is that connection's shutdown.
    pub(crate) fn from_remote(track: RemoteTrack, peer_shutdown: &EventsShutdown) -> Self {
        let read_tee: Arc<Mutex<Option<WriteSampleTee>>> = Arc::new(Mutex::new(None));
        let release_tee = Arc::clone(&read_tee);
        let shutdown = peer_shutdown.clone();
        let release_on = shutdown.clone();
        napi::bindgen_prelude::spawn(async move {
            release_on.triggered().await;
            if let Ok(mut slot) = release_tee.lock() {
                slot.take();
            }
        });
        Self {
            id: track.id().to_string(),
            kind: track_kind_to_string(track.kind()),
            stream_id: track.stream_id().to_string(),
            enabled: true,
            remote: Some(track),
            read_tee,
            dtmf_task: Arc::new(Mutex::new(None)),
            shutdown,
        }
    }

    pub(crate) fn remote_track(&self) -> Option<RemoteTrack> {
        self.remote.clone()
    }

    pub(crate) fn read_tee_handle(&self) -> Arc<Mutex<Option<WriteSampleTee>>> {
        Arc::clone(&self.read_tee)
    }
}

#[napi]
impl JsMediaStreamTrack {
    #[napi(getter)]
    pub fn id(&self) -> String {
        self.id.clone()
    }

    #[napi(getter)]
    pub fn kind(&self) -> String {
        self.kind.clone()
    }

    #[napi(getter)]
    pub fn stream_id(&self) -> String {
        self.stream_id.clone()
    }

    #[napi(getter)]
    pub fn enabled(&self) -> bool {
        self.enabled
    }

    #[napi(setter)]
    pub fn set_enabled(&mut self, enabled: bool) {
        self.enabled = enabled;
    }

    /// Decodes the next inbound Opus RTP packet to stereo PCM (remote audio only).
    #[napi]
    pub async fn read_sample(&self) -> Result<Buffer> {
        let remote = self
            .remote
            .as_ref()
            .ok_or_else(|| Error::from_reason("readSample requires a remote track"))?;
        if self.kind != "audio" {
            return Err(Error::from_reason("readSample supports audio tracks only"));
        }
        let sample = remote
            .read_sample()
            .await
            .map_err(|e| Error::from_reason(e.to_string()))?;
        notify_write_tee_handle(
            &self.read_tee,
            sample.pcm.as_ref(),
            sample.duration.as_millis() as u32,
        );
        Ok(Buffer::from(sample.pcm.as_ref()))
    }

    /// Registers a non-blocking listener for every PCM chunk read from this remote track
    /// (JS `readSample` and the native inbound loop). Callback is `(data, durationMs)`.
    /// Pass `null` to clear.
    #[napi]
    pub fn set_read_sample_tee(&self, _env: Env, callback: Option<JsFunction>) -> Result<()> {
        let mut slot = self
            .read_tee
            .lock()
            .map_err(|e| Error::from_reason(format!("read_sample_tee lock: {e}")))?;
        // Checked under the slot lock: the release task clears the slot after the shutdown
        // fires, so a tee set before it is released and one set after it is never installed.
        if self.shutdown.is_triggered() {
            *slot = None;
            return Ok(());
        }
        *slot = match callback {
            Some(cb) => Some(create_tee(cb)?),
            None => None,
        };
        Ok(())
    }

    /// Registers a listener called with one digit string (`0-9*#A-D`) per RFC 4733 tone
    /// received on this remote track. Digits are detected while the track is being read
    /// (JS `readSample` or the native inbound loop). Pass `null` to clear.
    #[napi]
    pub fn set_dtmf_listener(&self, _env: Env, callback: Option<JsFunction>) -> Result<()> {
        let remote = self
            .remote
            .as_ref()
            .ok_or_else(|| Error::from_reason("setDtmfListener requires a remote track"))?;
        let mut slot = self
            .dtmf_task
            .lock()
            .map_err(|e| Error::from_reason(format!("dtmf_task lock: {e}")))?;
        if let Some(old) = slot.take() {
            old.abort();
        }
        let Some(cb) = callback else {
            return Ok(());
        };
        // The peer connection is closed: no digit can arrive, and a listener would keep Node alive.
        if self.shutdown.is_triggered() {
            return Ok(());
        }
        let listener: DtmfListener = cb.create_threadsafe_function(
            0,
            |ctx: ThreadSafeCallContext<String>| -> Result<Vec<JsUnknown>> {
                let digit = ctx.env.create_string(&ctx.value)?;
                Ok(vec![to_js_unknown(&ctx.env, digit)?])
            },
        )?;
        let mut rx = remote.subscribe_dtmf();
        let shutdown = self.shutdown.clone();
        *slot = Some(napi::bindgen_prelude::spawn(async move {
            loop {
                let received = tokio::select! {
                    biased;
                    received = rx.recv() => received,
                    // Peer connection closed: drop (release) the listener.
                    () = shutdown.triggered() => return,
                };
                match received {
                    Ok(d) => {
                        listener.call(d.digit.to_string(), ThreadsafeFunctionCallMode::NonBlocking);
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
                }
            }
        }));
        Ok(())
    }
}

/// Media stream exposed to JavaScript (stub).
#[napi]
pub struct JsMediaStream {
    id: String,
}

#[napi]
impl JsMediaStream {
    #[napi(constructor)]
    pub fn new(id: String) -> Self {
        Self { id }
    }

    #[napi(getter)]
    pub fn id(&self) -> String {
        self.id.clone()
    }
}

fn track_kind_to_string(kind: TrackKind) -> String {
    match kind {
        TrackKind::Audio => "audio".to_string(),
        TrackKind::Video => "video".to_string(),
    }
}

/// Local audio track for sending media to a peer connection.
#[napi]
pub struct JsLocalAudioTrack {
    inner: Arc<LocalAudioTrack>,
    write_tee: Arc<Mutex<Option<WriteSampleTee>>>,
    /// Native TTS sink: when set, PCM written to this track feeds the native mix pump queue.
    tts_sink: Arc<Mutex<Option<Arc<NativeTtsQueue>>>>,
}

#[napi]
impl JsLocalAudioTrack {
    #[napi(constructor)]
    pub fn new(id: String, stream_id: String) -> Self {
        debug_call!(
            "bindings::media",
            "LocalAudioTrack::new",
            "id={id}, stream_id={stream_id}"
        );
        Self {
            inner: Arc::new(LocalAudioTrack::new(&id, &stream_id)),
            write_tee: Arc::new(Mutex::new(None)),
            tts_sink: Arc::new(Mutex::new(None)),
        }
    }

    /// Registers a non-blocking listener for PCM written via {@link writeSample} or VoiceAgent TTS.
    /// Pass `null` to clear. Used by load-test stereo WAV capture (native TTS bypasses JS patches).
    ///
    /// Not tied to a peer connection's close, unlike the remote-track read tee: a local track is
    /// created by JS on its own, is fed by a VoiceAgent with no peer connection, and can be added
    /// to several connections or moved with `replaceTrack`. Its tee holds a referenced
    /// threadsafe function until the caller clears it with `null` (or the track is collected).
    #[napi]
    pub fn set_write_sample_tee(&self, _env: Env, callback: Option<JsFunction>) -> Result<()> {
        let mut slot = self
            .write_tee
            .lock()
            .map_err(|e| Error::from_reason(format!("write_sample_tee lock: {e}")))?;
        *slot = match callback {
            Some(cb) => Some(create_tee(cb)?),
            None => None,
        };
        Ok(())
    }

    /// Synchronously appends PCM to the native TTS sink (no encode). Returns `false` when no
    /// sink is installed. Used to move frames queued by the JS pump ahead of later drain writes.
    #[napi]
    pub fn push_tts_sink_pcm(&self, data: Buffer) -> bool {
        let sink = self.tts_sink.lock().ok().and_then(|g| g.clone());
        match sink {
            Some(queue) => {
                queue.push_pcm(data.as_ref());
                true
            }
            None => false,
        }
    }

    #[napi(getter)]
    pub fn id(&self) -> String {
        MediaStreamTrack::id(self.inner.as_ref()).to_string()
    }

    #[napi(getter)]
    pub fn kind(&self) -> String {
        "audio".to_string()
    }

    #[napi(getter)]
    pub fn stream_id(&self) -> String {
        MediaStreamTrack::stream_id(self.inner.as_ref()).to_string()
    }

    #[napi(getter)]
    pub fn enabled(&self) -> bool {
        MediaStreamTrack::enabled(self.inner.as_ref())
    }

    #[napi(setter)]
    pub fn set_enabled(&mut self, enabled: bool) {
        debug_call!(
            "bindings::media",
            "LocalAudioTrack::set_enabled",
            "enabled={enabled}"
        );
        MediaStreamTrack::set_enabled(self.inner.as_ref(), enabled);
    }

    /// Writes interleaved stereo PCM; encoded to the negotiated RTP codec before send.
    #[napi]
    pub async fn write_sample(&self, data: Buffer, duration_ms: u32) -> Result<()> {
        debug_call!(
            "bindings::media",
            "LocalAudioTrack::write_sample",
            "bytes={}, duration_ms={duration_ms}",
            data.len()
        );
        // Tee is not notified here: JS callers often wrap writeSample for capture; VoiceAgent
        // TTS drain calls notify_write_tee_handle directly so outbound agent audio is still tee'd.
        let sink = self.tts_sink.lock().ok().and_then(|g| g.clone());
        if let Some(queue) = sink {
            queue.push_pcm(data.as_ref());
            return Ok(());
        }
        let bytes = bytes::Bytes::copy_from_slice(data.as_ref());
        self.inner
            .write_sample(bytes, Duration::from_millis(duration_ms as u64))
            .await
            .map_err(|e| napi::Error::from_reason(e.to_string()))
    }

    /// Sends DTMF digits (`0-9*#A-D`, `,` = 500 ms pause, at most 32) as RFC 4733 events.
    /// Resolves to `sent`, `invalid_digits`, or `unsupported` (no telephone-event/8000
    /// negotiated, or the audio codec is not G.711). Audio written meanwhile is dropped.
    #[napi]
    pub async fn send_dtmf(
        &self,
        digits: String,
        duration_ms: Option<u32>,
        gap_ms: Option<u32>,
    ) -> Result<String> {
        let defaults = DtmfOptions::default();
        let options = DtmfOptions {
            duration_ms: duration_ms.unwrap_or(defaults.duration_ms),
            gap_ms: gap_ms.unwrap_or(defaults.gap_ms),
        };
        self.inner
            .send_dtmf(&digits, options)
            .await
            .map(|r| r.as_str().to_owned())
            .map_err(|e| napi::Error::from_reason(e.to_string()))
    }
}

impl JsLocalAudioTrack {
    pub(crate) fn inner(&self) -> Arc<LocalAudioTrack> {
        Arc::clone(&self.inner)
    }

    pub(crate) fn set_tts_sink(&self, sink: Option<Arc<NativeTtsQueue>>) {
        if let Ok(mut slot) = self.tts_sink.lock() {
            *slot = sink;
        }
    }

    pub(crate) fn tts_sink_handle(&self) -> Arc<Mutex<Option<Arc<NativeTtsQueue>>>> {
        Arc::clone(&self.tts_sink)
    }

    pub(crate) fn write_tee_handle(&self) -> Arc<Mutex<Option<WriteSampleTee>>> {
        Arc::clone(&self.write_tee)
    }
}

pub(crate) fn notify_write_tee_handle(
    tee: &Mutex<Option<WriteSampleTee>>,
    pcm: &[u8],
    duration_ms: u32,
) {
    let Ok(guard) = tee.lock() else {
        return;
    };
    let Some(tsfn) = guard.as_ref() else {
        return;
    };
    let _ = tsfn.call(
        (pcm.to_vec(), duration_ms),
        ThreadsafeFunctionCallMode::NonBlocking,
    );
}

fn create_tee(cb: JsFunction) -> Result<WriteSampleTee> {
    cb.create_threadsafe_function(0, |ctx| -> Result<Vec<JsUnknown>> {
        let (data, duration_ms) = ctx.value;
        let buffer = Buffer::from(data);
        let buf_js = to_js_unknown(&ctx.env, buffer)?;
        let dur_js = to_js_unknown(&ctx.env, ctx.env.create_uint32(duration_ms)?)?;
        Ok(vec![buf_js, dur_js])
    })
}
