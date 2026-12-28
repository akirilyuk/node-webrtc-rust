export {
  PCM_SAMPLE_RATE,
  PCM_CHANNELS,
  PCM_FRAME_DURATION_MS,
  PCM_FULL_FRAME_BYTES,
  PCM_KICK_FRAME_BYTES,
  PCM_KICK_DURATION_MS,
  createKickFrame,
} from './pcm.js'

/**
 * Capability marker for capacity-safe teardown / quarantine APIs.
 * Runners must refuse startup when this export is missing or below 1.
 */
export const HELPERS_CAPACITY_SAFE_TEARDOWN = 1 as const

export {
  parseIceTransportPolicy,
  resolveIceTransportPolicy,
  type IceTransportPolicy,
} from './ice-transport-policy.js'

export {
  VOICE_AGENT_SERVER_PEER_ID,
  SERVER_PEER_ID,
  VoiceAgentSessionHost,
  AcceptOfferError,
  ACCEPT_OFFER_GATHER_TIMEOUT_MS,
  type AcceptOfferErrorCode,
  type AcceptOfferOptions,
  EXTERNAL_OFFER_ANSWER_TIMEOUT_MS,
  type ExternalOfferOptions,
  DEFAULT_PEER_TRANSPORT_DISCONNECT_GRACE_MS,
  CONNECT_STALL_TIMEOUT_MS,
  DEFAULT_REALTIME_PARK_MS,
  AGENT_START_SETTLE_TIMEOUT_MS,
  type ConnectStallFields,
  type TtsSourceLostFields,
  DEFAULT_ANSWER_TIMEOUT_MS,
  DEFAULT_CONNECT_TIMEOUT_MS,
  type ConnectPhaseTimeout,
  CLIENT_HANGUP_MESSAGE_TYPE,
  MIX_GROUPS_REQUIRE_VOICE,
  MIX_REQUIRES_VOICE_PLUS_DATA,
  TTS_BROADCAST_REQUIRES_OPTION,
  TTS_POSE_REQUIRES_VOICE,
  AUDIO_PLAY_REQUIRES_VOICE,
  type VoiceAgentSessionHostOptions,
  type VoiceConfigForPeerContext,
  type PeerCloseOutcome,
  type TeardownComponentStatus,
  type CreateMixGroupOptions,
  type SetSttEnabledOptions,
  type AudioPlaySource,
  type PlayAudioRequest,
  type ClipPlayerStatus,
} from './voice-agent-session-host.js'

export { type AudioPosition } from './audio-position.js'

export {
  clipPlayInputId,
  scaleStereoPcmVolume,
  UrlClipDiskCache,
  startClipPlayback,
  DEFAULT_CLIP_CACHE_MAX_BYTES,
  type ClipFetchFn,
} from './clip-playback.js'

export {
  ClientAudioMixer,
  sumStereoPcm,
  type ClientAudioMixerOptions,
  type ClientMixGraph,
  type ClientMixerWarn,
  type ClientMixSnapshot,
  type ClientMixStatus,
  type MixPumpOutboundTrack,
  type TtsAudience,
  type TtsSourceOptions,
  type TtsSidecarTrack,
} from './client-audio-mixer.js'

export {
  type VoiceSessionContext,
  type VoiceSessionHandler,
  type PeerDisconnectReason,
  type DataChannelKind,
} from './voice-session-handler.js'

export {
  readInboundAudioStats,
  INBOUND_AUDIO_STATS_TIMEOUT_MS,
  type InboundAudioStats,
  type InboundAudioStatsOptions,
} from './inbound-audio-stats.js'

export {
  readSelectedIcePair,
  formatIcePairLine,
  ICE_PAIR_STATS_TIMEOUT_MS,
  type SelectedIcePair,
} from './ice-pair-stats.js'

export {
  flushVoiceControlChannel,
  VOICE_CONTROL_FLUSH_POLL_MS,
  VOICE_CONTROL_FLUSH_TIMEOUT_MS,
} from './control-channel-flush.js'

export {
  SessionPod,
  sessionMixGroupId,
  type SessionPodChangeEvent,
  type SessionPodCloseOutcome,
  type IceServersOption,
  type SessionPodOptions,
  type SessionPodSessionInfo,
} from './session-pod.js'
export {
  SessionPodCapacityFullError,
  SessionPodIceServersResolverError,
  SessionPodRecycleRequiredError,
} from './session-pod-errors.js'

export {
  VoiceSessionBudget,
  VoiceSessionBudgetFullError,
  getProcessVoiceSessionBudget,
  resetProcessVoiceSessionBudget,
  resolveMaxVoiceSessionsFromEnv,
  type VoiceSessionBudgetOptions,
  type VoiceSessionBudgetSnapshot,
  type VoiceSessionLease,
} from './voice-session-budget.js'

export {
  startMultiClientVoiceServer,
  formatBudget,
  type MultiClientVoiceServerHandle,
  type MultiClientVoiceServerOptions,
} from './multi-client-voice-server.js'

export {
  SessionRecorder,
  pcmFromWriteSampleTeeArgs,
  resolveSessionRecorderOptionsFromEnv,
  SESSION_RECORDER_DEFAULT_MAX_SEC,
  SESSION_RECORDER_DEFAULT_OPUS_BITRATE_BPS,
  type SessionRecorderFinalizeResult,
  type SessionRecorderFormat,
  type SessionRecorderOptions,
} from './session-recorder.js'
