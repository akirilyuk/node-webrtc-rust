/**
 * Types for {@link RealtimeVoiceAgent}, the speech-to-speech session.
 *
 * See [VOICE-API.md](../../VOICE-API.md) for the event table, tool flow and history semantics.
 */

import type { AudioMixGraph } from '../mix/AudioMixGraph'
import type { LocalAudioTrack } from '../LocalAudioTrack'
import type { RemoteAudioTrack } from '../RemoteAudioTrack'

/**
 * Speech-to-speech providers. `mock` is an offline scripted provider for tests (no key, no
 * network), like the `mock` STT/TTS vendors; do not use it in production.
 */
export type RealtimeProvider = 'openai' | 'fishaudio' | 'gemini' | 'meta' | 'soniox' | 'mock'

/** Context passed to a tool handler. */
export interface RealtimeToolContext {
  /** Vendor call id; the same id appears in the `tool_call` and `tool_result` events. */
  callId: string
}

/**
 * A function tool the model may call. The host runs it: the SDK never sends `handler` to the
 * vendor.
 */
export interface RealtimeTool {
  name: string
  description: string
  /** JSON Schema object describing the arguments. */
  parameters: Record<string, unknown>
  /**
   * Runs the tool. Receives the parsed arguments; the return value is sent back as the tool
   * result (strings as they are, everything else as JSON). A thrown error is sent back as an
   * error result carrying the message. Without a handler the host answers with
   * {@link RealtimeVoiceAgent.submitToolResult}.
   */
  handler?: (args: unknown, ctx: RealtimeToolContext) => Promise<unknown> | unknown
}

/** Configuration of a {@link RealtimeVoiceAgent}. Omitted fields use the vendor or catalog default. */
export interface RealtimeVoiceAgentConfig {
  provider: RealtimeProvider
  /** Model id from the voice catalog (`s2sModels`). Omit for the provider default. */
  model?: string
  /** Voice id. Omit to use the provider default (see VOICE-API.md for the per-model rules). */
  voice?: string
  /** System instructions for the model. */
  instructions?: string
  /** Language hint. Only vendors with a language setting use it. */
  language?: string
  tools?: RealtimeTool[]
  /** Overrides the provider's environment variable. */
  apiKey?: string
  /** Overrides the vendor WebSocket URL (tests and proxies). */
  endpoint?: string
  /** Model that runs delegated tool steps, for providers that delegate (OpenAI Live, Meta). */
  delegateModel?: string
  /** Emit user transcript events. Default `true`. */
  userTranscripts?: boolean
  /** Per tool call, ms until the agent answers with an error itself. Default 60000. */
  toolTimeoutMs?: number
  /** Silence in ms written to the outbound track after the last agent frame, before `agent_speaking_end`. Default 250. */
  postSpeechSilenceMs?: number
  /** Log native debug output to stderr. `VOICE_DEBUG=1` enables the SDK-side log. */
  debug?: boolean
  /** Emit a `vendor_event` for every raw vendor message (audio payloads are redacted). */
  rawVendorEvents?: boolean
  /** Newest items kept in {@link RealtimeVoiceAgent.getConversation}. Default 2000. */
  conversationMaxItems?: number
}

/** Options of {@link RealtimeVoiceAgent.attach}. */
export interface RealtimeAttachOptions {
  /** Track the agent speaks into. One writer per track: do not write to it elsewhere. */
  outboundTrack: LocalAudioTrack
}

/** Options of {@link RealtimeVoiceAgent.start}. */
export interface RealtimeStartOptions {
  /** The caller's audio. Read natively; there is no JS read loop. */
  inboundTrack: RemoteAudioTrack
  /** Also push the caller's audio into this mix graph. */
  mixGraph?: AudioMixGraph
  /** Participant id used in `mixGraph`. */
  participantId?: string
  /**
   * `native` (default): Rust reads the track. `js`: the SDK reads `inboundTrack.readSample()` and
   * pushes every frame with `pushInboundPcm`. Use `js` when `readSample` is wrapped (a recorder),
   * when `NWR_NATIVE_INBOUND=0`, or when a JS mixer wraps the track. In `js` mode `mixGraph` and
   * `participantId` are ignored: the wrapper feeds the mix.
   */
  inboundMode?: 'native' | 'js'
}

/** Options of {@link RealtimeVoiceAgent.resume}: the tracks of the new peer connection. */
export interface RealtimeResumeOptions extends RealtimeAttachOptions, RealtimeStartOptions {}

/** How a history item's text was obtained. */
export type ConversationTextSource = 'vendor_final' | 'assembled_deltas'

/** A caller turn. Times are ms since `start()`. */
export interface UserConversationItem {
  kind: 'user'
  id: string
  text: string
  textSource?: ConversationTextSource
  startedAtMs: number
  endedAtMs?: number
}

/** An agent turn. */
export interface AgentConversationItem {
  kind: 'agent'
  id: string
  /** What the model produced. */
  text: string
  /** What the caller heard, when the vendor reports it. May arrive in a later emit of the same id. */
  heardText?: string
  /** The caller interrupted this turn. */
  interrupted?: boolean
  /** Playback time of this turn in ms. `0` for turns that were never played. */
  playedMs?: number
  textSource?: ConversationTextSource
  startedAtMs: number
  endedAtMs?: number
}

/** A tool call. `startedAtMs` is the call time, `endedAtMs` the answer time. */
export interface ToolCallConversationItem {
  kind: 'tool_call'
  id: string
  callId: string
  name: string
  /** JSON string as sent by the model. */
  arguments: string
  output?: string
  isError?: boolean
  /** Who answered: `handler` (the tool's `handler`), `host` (`submitToolResult`) or `timeout` (agent, after `toolTimeoutMs`). */
  source?: string
  /** The vendor cancelled the call. */
  cancelled?: boolean
  startedAtMs: number
  endedAtMs?: number
}

/** One history item. Upsert by `id`: an item is emitted again when later data arrives. */
export type ConversationItem =
  | UserConversationItem
  | AgentConversationItem
  | ToolCallConversationItem

/** Event types of {@link RealtimeVoiceAgent}. */
export type RealtimeEventType = RealtimeEvent['type']

/** Events of a {@link RealtimeVoiceAgent}, keyed by `type`. */
export type RealtimeEvent =
  | { type: 'session_started' }
  | { type: 'user_transcript_partial'; text: string }
  | { type: 'user_transcript_final'; text: string }
  | { type: 'agent_transcript_partial'; text: string }
  | { type: 'agent_transcript_final'; text: string }
  | { type: 'tool_call'; callId: string; name: string; arguments: string }
  | {
      type: 'tool_result'
      callId: string
      output: string
      isError: boolean
      /**
       * Who answered: `handler` (the tool's `handler`), `host` ({@link RealtimeVoiceAgent.submitToolResult})
       * or `timeout` (the agent answered with an error after `toolTimeoutMs`).
       */
      source: string
      durationMs?: number
    }
  | { type: 'tool_call_cancelled'; callIds: string[] }
  | { type: 'interrupted'; playedMs?: number }
  | { type: 'agent_speaking_start' }
  | { type: 'agent_speaking_end' }
  | { type: 'response_end'; reason?: string }
  | { type: 'conversation_item'; item: ConversationItem }
  | { type: 'vendor_event'; json: string }
  | { type: 'usage'; json: string }
  /** `push_audio_failed` is one non-fatal error when pushing caller audio to the vendor fails; it is never a rejected call. */
  | { type: 'error'; code?: string; error?: string; fatal: boolean }
  | { type: 'closed'; reason?: string }

/** Listener for one event type. */
export type RealtimeEventListener<T extends RealtimeEventType> = (
  event: Extract<RealtimeEvent, { type: T }>,
) => void
