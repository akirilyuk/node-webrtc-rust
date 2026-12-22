//! JavaScript type conversions for mix graph APIs.

use napi::bindgen_prelude::*;
use napi_derive::napi;
use node_webrtc_rust_mixer::{
    ClientPose, DistanceParams, MixPlacement, Quat, SourceStats, SpatialError, Vec3,
};

fn spatial_err(err: SpatialError) -> Error {
    match err {
        SpatialError::Invalid => {
            Error::from_reason("invalid spatial value (NaN or zero quaternion)")
        }
    }
}

/// Named listener-relative placement when positional mixing is off.
#[napi(string_enum)]
#[derive(Debug)]
pub enum JsMixPlacement {
    #[napi(value = "center")]
    Center,
    #[napi(value = "left")]
    Left,
    #[napi(value = "right")]
    Right,
    #[napi(value = "front")]
    Front,
    #[napi(value = "behind")]
    Behind,
    #[napi(value = "below")]
    Below,
    #[napi(value = "above")]
    Above,
}

impl From<JsMixPlacement> for MixPlacement {
    fn from(value: JsMixPlacement) -> Self {
        match value {
            JsMixPlacement::Center => MixPlacement::Center,
            JsMixPlacement::Left => MixPlacement::Left,
            JsMixPlacement::Right => MixPlacement::Right,
            JsMixPlacement::Front => MixPlacement::Front,
            JsMixPlacement::Behind => MixPlacement::Behind,
            JsMixPlacement::Below => MixPlacement::Below,
            JsMixPlacement::Above => MixPlacement::Above,
        }
    }
}

impl From<MixPlacement> for JsMixPlacement {
    fn from(value: MixPlacement) -> Self {
        match value {
            MixPlacement::Center => JsMixPlacement::Center,
            MixPlacement::Left => JsMixPlacement::Left,
            MixPlacement::Right => JsMixPlacement::Right,
            MixPlacement::Front => JsMixPlacement::Front,
            MixPlacement::Behind => JsMixPlacement::Behind,
            MixPlacement::Below => JsMixPlacement::Below,
            MixPlacement::Above => JsMixPlacement::Above,
        }
    }
}

/// 3D vector for positional mixing.
#[napi(object)]
#[derive(Debug, Clone, Copy)]
pub struct JsVec3 {
    pub x: f64,
    pub y: f64,
    pub z: f64,
}

impl TryFrom<JsVec3> for Vec3 {
    type Error = Error;

    fn try_from(value: JsVec3) -> Result<Self> {
        Vec3::try_new(value.x as f32, value.y as f32, value.z as f32).map_err(spatial_err)
    }
}

impl From<Vec3> for JsVec3 {
    fn from(value: Vec3) -> Self {
        Self {
            x: value.x as f64,
            y: value.y as f64,
            z: value.z as f64,
        }
    }
}

/// Unit quaternion for positional mixing.
#[napi(object)]
#[derive(Debug, Clone, Copy)]
pub struct JsQuat {
    pub x: f64,
    pub y: f64,
    pub z: f64,
    pub w: f64,
}

impl TryFrom<JsQuat> for Quat {
    type Error = Error;

    fn try_from(value: JsQuat) -> Result<Self> {
        Quat::try_new(
            value.x as f32,
            value.y as f32,
            value.z as f32,
            value.w as f32,
        )
        .map_err(spatial_err)
    }
}

impl From<Quat> for JsQuat {
    fn from(value: Quat) -> Self {
        Self {
            x: value.x as f64,
            y: value.y as f64,
            z: value.z as f64,
            w: value.w as f64,
        }
    }
}

/// World-space pose for a mix participant.
#[napi(object)]
#[derive(Debug, Clone, Copy)]
pub struct JsClientPose {
    pub position: JsVec3,
    pub orientation: JsQuat,
}

impl TryFrom<JsClientPose> for ClientPose {
    type Error = Error;

    fn try_from(value: JsClientPose) -> Result<Self> {
        ClientPose::try_new(value.position.try_into()?, value.orientation.try_into()?)
            .map_err(spatial_err)
    }
}

impl From<ClientPose> for JsClientPose {
    fn from(value: ClientPose) -> Self {
        Self {
            position: value.position.into(),
            orientation: value.orientation.into(),
        }
    }
}

/// Distance attenuation parameters for positional panning.
#[napi(object)]
#[derive(Debug, Clone, Copy)]
pub struct JsDistanceParams {
    pub reference_distance: f64,
    pub max_distance: f64,
    pub rolloff: f64,
}

impl From<JsDistanceParams> for DistanceParams {
    fn from(value: JsDistanceParams) -> Self {
        Self {
            reference_distance: value.reference_distance as f32,
            max_distance: value.max_distance as f32,
            rolloff: value.rolloff as f32,
        }
    }
}

impl From<DistanceParams> for JsDistanceParams {
    fn from(value: DistanceParams) -> Self {
        Self {
            reference_distance: value.reference_distance as f64,
            max_distance: value.max_distance as f64,
            rolloff: value.rolloff as f64,
        }
    }
}

/// @internal Test-only, not public API: one pushed frame range a listener did not hear on its
/// own (see `AudioMixGraph.__testMixAccountingLog`).
#[napi(object)]
#[derive(Debug, Clone)]
pub struct JsMixAccountingEntry {
    /// `merged` (late listener merge), `skipped` (listener jump), `compressed` (queue slimming),
    /// `overflow` (queue at capacity) or `concealed` (a concealment frame, not a lost frame).
    pub reason: String,
    /// `pair`: `a` and `b` were merged into one frame, at most one of them may be missing from
    /// what was heard. `range`: every push seq in `a..=b` was not heard. `concealed`: a
    /// concealment frame played after push seq `a` (`a == b`; -1 before the first frame).
    pub kind: String,
    /// Push seq (0-based, the source's `pushed` count before that frame).
    pub a: f64,
    /// Push seq.
    pub b: f64,
}

impl From<node_webrtc_rust_mixer::AccountingEntry> for JsMixAccountingEntry {
    fn from(e: node_webrtc_rust_mixer::AccountingEntry) -> Self {
        use node_webrtc_rust_mixer::{AccountingReason, AccountingSeqs};
        let reason = match e.reason {
            AccountingReason::Merged => "merged",
            AccountingReason::Skipped => "skipped",
            AccountingReason::Compressed => "compressed",
            AccountingReason::Overflow => "overflow",
            AccountingReason::Concealed => "concealed",
        };
        let (kind, a, b) = match e.seqs {
            AccountingSeqs::Pair { older, newer } => ("pair", older as f64, newer as f64),
            AccountingSeqs::Range { first, last } => ("range", first as f64, last as f64),
            AccountingSeqs::After { after } => {
                let at = after.map_or(-1.0, |s| s as f64);
                ("concealed", at, at)
            }
        };
        Self {
            reason: reason.to_string(),
            kind: kind.to_string(),
            a,
            b,
        }
    }
}

/// Per-source mix queue counters (see `AudioMixGraph.mixStats`).
#[napi(object)]
#[derive(Debug, Clone, Copy)]
pub struct JsMixStats {
    /// Frames pushed into the source queue.
    pub pushed: f64,
    /// Source frames played into the mix.
    pub played: f64,
    /// Source frames absorbed by time-compression while the backlog was above target.
    pub compressed: f64,
    /// Faded concealment frames played on underrun.
    pub concealed: f64,
    /// Source frames absorbed by merging at the 1 s capacity (capacity signal).
    pub overflow_compressed: f64,
    /// Inbound packets that failed to decode.
    pub decode_errors: f64,
    /// Popped frames merged into one output frame for a listener that rendered late.
    pub listener_catchup_compressed: f64,
    /// Popped frames a listener jumped over after a render more than 8 ticks late, or ticks
    /// no longer held in the mix history (a burst after a stall over 340 ms).
    pub listener_skipped: f64,
    /// Renders with no new tick that repeated the listener's last heard frame (two renders in
    /// one tick, or a burst slot before the listener's position).
    pub listener_repeated: f64,
    /// Frames currently queued.
    pub depth: u32,
    /// Current adaptive target depth in frames (2 to 8).
    pub target: u32,
}

impl From<SourceStats> for JsMixStats {
    fn from(s: SourceStats) -> Self {
        Self {
            pushed: s.pushed as f64,
            played: s.played as f64,
            compressed: s.compressed as f64,
            concealed: s.concealed as f64,
            overflow_compressed: s.overflow_compressed as f64,
            decode_errors: s.decode_errors as f64,
            listener_catchup_compressed: s.listener_catchup_compressed as f64,
            listener_skipped: s.listener_skipped as f64,
            listener_repeated: s.listener_repeated as f64,
            depth: s.depth as u32,
            target: s.target as u32,
        }
    }
}

/// Native mix pump counters (polled at 1 Hz by the helpers mixer).
#[napi(object)]
pub struct JsNativePumpStats {
    /// TTS frames currently queued for the pump.
    pub tts_queue_frames: u32,
    /// Deepest TTS backlog (frames) since the previous stats read.
    pub tts_queue_max_depth_frames: u32,
    /// Outbound frames written since the pump started.
    pub frames_written: f64,
    /// Due slots skipped during an active TTS stream.
    pub slots_skipped: f64,
    /// Times the pump clock was rebased after a long stall.
    pub rebases: f64,
}
