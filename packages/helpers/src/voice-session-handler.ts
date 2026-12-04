/**
 * Hooks for app logic on top of {@link VoiceAgentSessionHost}.
 *
 * Use {@link VoiceSessionContext.speak} to play TTS on the agent outbound track.
 */

import type { VoiceAgent, SendTextToTtsOptions, SpeechEvent } from '@node-webrtc-rust/sdk/voice'
import type { InboundAudioStats, InboundAudioStatsOptions } from './inbound-audio-stats.js'

/** Which WebRTC data channel carried a binary payload. */
export type DataChannelKind = 'control' | 'sync'

/** Per-browser-tab context passed into your handlers. */
export interface VoiceSessionContext {
  /** Signaling peer id (e.g. `client-tab1`). */
  peerId: string
  /** Orchestrator / signaling room id (set by {@link SessionPod}). */
  roomId?: string
  /** This tab's VoiceAgent — omitted in data-only mode. */
  agent?: VoiceAgent
  /** Synthesize `text` and stream audio to the browser. */
  speak: (text: string, options?: SendTextToTtsOptions) => Promise<void>
  /** Send a JSON payload to the browser over the voice-control data channel. */
  sendToClient: (payload: unknown) => void
  /**
   * Wait for pending voice-control SCTP data to flush before tearing down WebRTC.
   * Returns false when the channel closes or flush times out.
   */
  flushToClient?: () => Promise<boolean>
  /** Send raw bytes — prefers the sync channel when negotiated and open. */
  sendBinaryToClient: (data: Buffer | Uint8Array, channel?: DataChannelKind) => void
  /**
   * Audio this tab's peer connection has received so far (`packetsReceived`, `bytesReceived`,
   * summed over its inbound audio streams). Reads live stats while the peer connection is open. In
   * {@link VoiceSessionHandler.onPeerDisconnected} it returns a snapshot taken just before close
   * (bounded at 500 ms; `null` if unavailable).
   *
   * Resolves `null` when the connection is closed, has no inbound audio stream yet, the stats
   * call fails, or it takes longer than `timeoutMs` (default 500 ms). Never rejects.
   */
  getInboundAudioStats: (options?: InboundAudioStatsOptions) => Promise<InboundAudioStats | null>
}

/**
 * Implement this in your app (see `examples/voice-agent-local-sherpa-multi-client/src/voice-handler.ts`).
 */
/**
 * Why a peer went away; see {@link VoiceSessionHandler.onPeerDisconnected} and
 * {@link VoiceSessionHandler.onPeerSignalingLost}.
 *
 * - `'hangup'`: the client ended the session (`client_hangup`, or it closed its control channel).
 * - `'transport'`: the transport disconnect grace expired.
 * - `'answer-timeout'`: the peer did not answer an offer within `answerTimeoutMs`.
 * - `'connect-timeout'`: the peer answered but did not connect within `connectTimeoutMs`.
 * - `'other'`: anything else (signaling left, host close, connect stall, setup error).
 *
 * New values may be added; treat unknown values like `'other'`.
 */
export type PeerDisconnectReason =
  | 'hangup'
  | 'transport'
  | 'answer-timeout'
  | 'connect-timeout'
  | 'other'

export interface VoiceSessionHandler {
  /**
   * Peer connection is `connected` and the voice-control DataChannel is open.
   * `VoiceAgent` may not be attached/started yet — do **not** call {@link VoiceSessionContext.speak}
   * here for voice sessions. Use for early billing/capacity signals.
   *
   * For data-only sessions this fires immediately before {@link onPeerConnected}.
   */
  onPeerTransportReady?: (ctx: VoiceSessionContext) => void | Promise<void>

  /**
   * Session is ready for app logic that needs the voice pipeline.
   * Voice mode: fires after `VoiceAgent.attach()` and `VoiceAgent.start()` — safe for
   * {@link VoiceSessionContext.speak}. Data-only: fires right after {@link onPeerTransportReady}.
   */
  onPeerConnected?: (ctx: VoiceSessionContext) => void | Promise<void>

  /**
   * Called when a browser peer disconnects (before teardown).
   * `reason` is `'hangup'` for an intentional client end (`client_hangup` or the client closing
   * its control data channel), `'transport'` when the transport grace expired, else `'other'`
   * (see {@link PeerDisconnectReason}; the connect-phase reasons only reach
   * {@link onPeerSignalingLost}, since such a peer never became transport-ready).
   */
  onPeerDisconnected?: (
    ctx: VoiceSessionContext,
    reason?: PeerDisconnectReason,
  ) => void | Promise<void>

  /**
   * Called when signaling/WebRTC setup started but transport readiness never completed
   * (peer-left or transport closed before {@link onPeerTransportReady}).
   * After transport-ready, teardown uses {@link onPeerDisconnected} even if
   * {@link onPeerConnected} has not fired yet.
   *
   * `reason` is `'answer-timeout'` / `'connect-timeout'` when the host closed a peer that never
   * answered its offer or never connected (`answerTimeoutMs` / `connectTimeoutMs`),
   * `'transport'` when the transport grace expired, else `'other'`.
   */
  onPeerSignalingLost?: (
    ctx: VoiceSessionContext,
    reason?: PeerDisconnectReason,
  ) => void | Promise<void>

  /**
   * Called for each pipeline event: VAD (`user_speaking_*`), STT (`user_speech_*`),
   * TTS lifecycle (`agent_speaking_*`), `barge_in`, `error`, etc.
   *
   * Events are still mirrored to the browser `voice-control` channel for the demo UI
   * unless you customize the host.
   */
  onSpeechEvent?: (ctx: VoiceSessionContext, event: SpeechEvent) => void | Promise<void>

  /**
   * Called when the browser sends `{ type: 'speak', text }` (Speak form).
   * Use {@link VoiceSessionContext.speak} for this tab only. Omit to default TTS on `ctx`.
   */
  onSpeakRequest?: (ctx: VoiceSessionContext, text: string) => void | Promise<void>

  /**
   * Called for non-speak data channel JSON (e.g. `{ type: 'chat', text }`).
   * Raw string is passed when JSON parsing is deferred to the handler.
   */
  onDataChannelMessage?: (ctx: VoiceSessionContext, payload: string) => void | Promise<void>

  /**
   * Called for binary payloads on the voice-control or sync data channel.
   */
  onDataChannelBinary?: (
    ctx: VoiceSessionContext,
    data: Buffer,
    channel: DataChannelKind,
  ) => void | Promise<void>

  /**
   * Called only for an explicit broadcast command (e.g. `POST /api/broadcast-speak`).
   * Use `contexts` to TTS every connected tab — never use this path for STT replies.
   * Return peer ids that received audio. Omit for host default (`sendTextToTTS` on each).
   */
  onBroadcastSpeak?: (
    text: string,
    contexts: readonly VoiceSessionContext[],
  ) => string[] | Promise<string[]>
}
