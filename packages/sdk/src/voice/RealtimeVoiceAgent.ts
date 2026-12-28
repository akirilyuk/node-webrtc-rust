import {
  JsRealtimeVoiceAgent as NativeRealtimeVoiceAgent,
  JsS2sVendor,
  type JsConversationItem,
  type JsRealtimeEvent,
  type JsRealtimeVoiceAgentConfig,
} from '@node-webrtc-rust/bindings'

import type { RemoteAudioTrack } from '../RemoteAudioTrack'
import { debugFn } from '../debug'
import { voiceDebugLog } from './debug'
import { describeGuardError } from './guard-call'
import type {
  ConversationItem,
  ConversationTextSource,
  RealtimeAttachOptions,
  RealtimeEvent,
  RealtimeEventListener,
  RealtimeEventType,
  RealtimeProvider,
  RealtimeResumeOptions,
  RealtimeStartOptions,
  RealtimeTool,
  RealtimeVoiceAgentConfig,
} from './realtime-types'

const MODULE = 'voice::RealtimeVoiceAgent'
const INBOUND_FRAME_MS = 20

function isStreamEndError(error: unknown): boolean {
  const message = String(error)
  return (
    message.includes('DataChannel is not opened') ||
    message.includes('ErrClosedPipe') ||
    message.includes('closed pipe')
  )
}

const VENDORS: Record<RealtimeProvider, JsS2sVendor> = {
  openai: JsS2sVendor.Openai,
  fishaudio: JsS2sVendor.Fishaudio,
  gemini: JsS2sVendor.Gemini,
  meta: JsS2sVendor.Meta,
  soniox: JsS2sVendor.Soniox,
  mock: JsS2sVendor.Mock,
}

/** @internal Maps the SDK config onto the NAPI object (exported for tests). `handler` is never sent. */
export function toJsRealtimeConfig(config: RealtimeVoiceAgentConfig): JsRealtimeVoiceAgentConfig {
  const vendor = (VENDORS as Record<string, JsS2sVendor | undefined>)[config.provider]
  if (vendor === undefined) {
    throw new Error(
      `unknown realtime provider '${String(config.provider)}' (expected one of ${Object.keys(VENDORS).join(', ')})`,
    )
  }
  return {
    vendor,
    model: config.model,
    voice: config.voice,
    instructions: config.instructions,
    language: config.language,
    tools: config.tools?.map((tool) => ({
      name: tool.name,
      description: tool.description,
      parametersJson: JSON.stringify(tool.parameters),
    })),
    apiKey: config.apiKey,
    endpoint: config.endpoint,
    delegateModel: config.delegateModel,
    userTranscripts: config.userTranscripts,
    toolTimeoutMs: config.toolTimeoutMs,
    postSpeechSilenceMs: config.postSpeechSilenceMs,
    debug: config.debug,
    rawVendorEvents: config.rawVendorEvents,
    conversationMaxItems: config.conversationMaxItems,
  }
}

/** One run of the JS inbound loop. Each connection has its own, so an ended loop stays ended. */
interface JsInboundLoop {
  active: boolean
  /** The frame being pushed natively; settles without rejecting. */
  push?: Promise<void>
}

function dropUndefined<T extends object>(value: T): T {
  return Object.fromEntries(Object.entries(value).filter(([, v]) => v !== undefined)) as T
}

/** @internal Maps a native history item onto the SDK type (exported for tests). */
export function toConversationItem(item: JsConversationItem): ConversationItem {
  const base = {
    id: item.id,
    startedAtMs: item.startedAtMs,
    endedAtMs: item.endedAtMs,
  }
  switch (item.kind) {
    case 'user':
      return dropUndefined({
        kind: 'user' as const,
        ...base,
        text: item.text ?? '',
        textSource: item.textSource as ConversationTextSource | undefined,
      })
    case 'agent':
      return dropUndefined({
        kind: 'agent' as const,
        ...base,
        text: item.text ?? '',
        heardText: item.heardText,
        interrupted: item.interrupted,
        playedMs: item.playedMs,
        textSource: item.textSource as ConversationTextSource | undefined,
      })
    default:
      return dropUndefined({
        kind: 'tool_call' as const,
        ...base,
        callId: item.callId ?? '',
        name: item.name ?? '',
        arguments: item.arguments ?? '',
        output: item.output,
        isError: item.isError,
        source: item.source,
        cancelled: item.cancelled,
      })
  }
}

/** @internal Maps a native event onto the SDK union (exported for tests). Unknown kinds return `null`. */
export function toRealtimeEvent(ev: JsRealtimeEvent): RealtimeEvent | null {
  switch (ev.type) {
    case 'session_started':
    case 'agent_speaking_start':
    case 'agent_speaking_end':
      return { type: ev.type }
    case 'user_transcript_partial':
    case 'user_transcript_final':
    case 'agent_transcript_partial':
    case 'agent_transcript_final':
      return { type: ev.type, text: ev.text ?? '' }
    case 'tool_call':
      return {
        type: 'tool_call',
        callId: ev.callId ?? '',
        name: ev.name ?? '',
        arguments: ev.arguments ?? '',
      }
    case 'tool_result':
      return dropUndefined({
        type: 'tool_result' as const,
        callId: ev.callId ?? '',
        output: ev.output ?? '',
        isError: ev.isError === true,
        source: ev.source ?? '',
        durationMs: ev.durationMs,
      })
    case 'tool_call_cancelled':
      return { type: 'tool_call_cancelled', callIds: ev.callIds ?? [] }
    case 'interrupted':
      return dropUndefined({ type: 'interrupted' as const, playedMs: ev.playedMs })
    case 'response_end':
      return dropUndefined({ type: 'response_end' as const, reason: ev.reason })
    case 'conversation_item':
      return ev.item ? { type: 'conversation_item', item: toConversationItem(ev.item) } : null
    case 'vendor_event':
      return { type: 'vendor_event', json: ev.json ?? '' }
    case 'usage':
      return { type: 'usage', json: ev.json ?? '' }
    case 'error':
      return dropUndefined({
        type: 'error' as const,
        code: ev.code,
        error: ev.error,
        fatal: ev.fatal === true,
      })
    case 'closed':
      return dropUndefined({ type: 'closed' as const, reason: ev.reason })
    default:
      return null
  }
}

function stringifyOutput(value: unknown): string {
  if (typeof value === 'string') return value
  return JSON.stringify(value) ?? 'null'
}

function errorMessage(error: unknown): string {
  return error instanceof Error ? error.message : String(error)
}

/**
 * Speech-to-speech session with one caller: the model listens to the caller and
 * answers in audio, with no separate STT or TTS step.
 *
 * Call {@link attach} before {@link start}. Audio runs natively in both directions; the SDK
 * only moves events and tool calls. {@link VoiceAgent} is not affected by this class.
 *
 * When the caller reconnects, {@link detachMedia} and {@link resume} move the running session to
 * the new peer connection, so the model keeps the conversation.
 *
 * @see [VOICE-API.md](../../VOICE-API.md)
 */
export class RealtimeVoiceAgent {
  private readonly native: NativeRealtimeVoiceAgent
  private readonly tools = new Map<string, RealtimeTool>()
  private readonly listeners = new Map<RealtimeEventType, Set<(event: never) => void>>()
  private pullLoop?: Promise<void>
  /** Set once {@link events} is called; events before that are not queued. */
  private iterating = false
  private readonly queue: RealtimeEvent[] = []
  private readonly waiters: Array<(event: RealtimeEvent | null) => void> = []
  private ended = false
  /** The JS inbound loop (`inboundMode: 'js'`) of the current or last connection. */
  private jsInbound?: JsInboundLoop
  /** Incremented by {@link detachMedia}, so a {@link resume} in flight notices it. */
  private detachCount = 0

  /**
   * @param config — provider, model, voice, instructions and tools.
   * @throws When `provider` is unknown or a tool's `parameters` cannot be serialized.
   */
  constructor(config: RealtimeVoiceAgentConfig) {
    debugFn(MODULE, 'constructor')
    const nativeConfig = toJsRealtimeConfig(config)
    for (const tool of config.tools ?? []) this.tools.set(tool.name, tool)
    this.native = new NativeRealtimeVoiceAgent(nativeConfig)
  }

  /**
   * Binds the outbound track the agent speaks into. Call before {@link start}.
   * @throws When the session already started.
   */
  attach(options: RealtimeAttachOptions): void {
    debugFn(MODULE, 'attach')
    this.native.attach(options.outboundTrack.native)
  }

  /**
   * Connects to the provider and starts reading the caller's audio natively.
   * @throws When the provider rejects the session (for example a missing API key).
   */
  async start(options: RealtimeStartOptions): Promise<void> {
    debugFn(MODULE, 'start')
    // Reading starts together with the provider open (WebSocket and session setup, which can
    // take seconds): the native agent holds what the caller says meanwhile and sends it first
    // once the session is open. Reading only after open left that audio queued behind the
    // receiver and burst it into the mix graph and the vendor at once.
    const opening = this.native.start()
    try {
      this.startInbound(options)
      await opening
    } catch (error: unknown) {
      // Ends the inbound loop and discards the audio held natively.
      this.endJsInbound()
      await opening.catch(() => undefined)
      await this.native.stop().catch(() => undefined)
      throw error
    }
    this.ended = false
    this.pullLoop = this.runPullLoop()
  }

  /**
   * Takes the agent off its peer connection: it stops reading the inbound track and writing to
   * the outbound track, while the provider session stays open. Agent audio that was not played
   * yet is held for {@link resume}. Call it before the old connection closes. Events, listeners
   * and tool calls go on. A detached agent still has to be stopped with {@link stop} when the
   * caller does not come back.
   */
  detachMedia(): void {
    debugFn(MODULE, 'detachMedia')
    this.detachCount += 1
    this.endJsInbound()
    this.native.detachMedia()
  }

  /**
   * Continues the running session on a new peer connection after {@link detachMedia}: the
   * conversation is kept, held agent audio plays on, and no second `session_started` fires.
   * @throws When the agent is not running, not detached, or detached again meanwhile. When the
   *   inbound track cannot be read, the agent stays detached.
   */
  async resume(options: RealtimeResumeOptions): Promise<void> {
    debugFn(MODULE, 'resume')
    const detachCount = this.detachCount
    // A frame of the old loop that is on its way natively is ignored only while detached.
    await this.jsInbound?.push
    if (this.detachCount !== detachCount) {
      throw new Error('the agent was detached again while it resumed')
    }
    this.native.resume(options.outboundTrack.native)
    try {
      this.startInbound(options)
    } catch (error: unknown) {
      this.detachMedia()
      throw error
    }
  }

  /** True from {@link start} until the session is stopped or closed, also while detached. */
  isRunning(): boolean {
    return this.native.isRunning()
  }

  /** Adds a listener for one event type. */
  on<T extends RealtimeEventType>(type: T, listener: RealtimeEventListener<T>): this {
    let set = this.listeners.get(type)
    if (!set) {
      set = new Set()
      this.listeners.set(type, set)
    }
    set.add(listener as (event: never) => void)
    return this
  }

  /** Removes a listener added with {@link on}. */
  off<T extends RealtimeEventType>(type: T, listener: RealtimeEventListener<T>): this {
    this.listeners.get(type)?.delete(listener as (event: never) => void)
    return this
  }

  /**
   * Async iterator over events, ending after `closed`. Events that arrived before the first
   * call are not replayed; call this before {@link start} to see all of them.
   */
  events(): AsyncIterableIterator<RealtimeEvent> {
    this.iterating = true
    const iterator: AsyncIterableIterator<RealtimeEvent> = {
      next: async () => {
        const queued = this.queue.shift()
        if (queued) return { value: queued, done: false }
        if (this.ended) return { value: undefined, done: true }
        const event = await new Promise<RealtimeEvent | null>((resolve) =>
          this.waiters.push(resolve),
        )
        return event ? { value: event, done: false } : { value: undefined, done: true }
      },
      [Symbol.asyncIterator]: () => iterator,
    }
    return iterator
  }

  /**
   * Answers a tool call. Objects are sent as JSON. Use this for tools without a `handler`.
   * @param callId — from the `tool_call` event.
   * @param isError — report the output as a failure to the model.
   */
  async submitToolResult(
    callId: string,
    output: string | object,
    isError?: boolean,
  ): Promise<void> {
    const text = typeof output === 'string' ? output : JSON.stringify(output)
    await this.native.submitToolResult(callId, text, isError, 'host')
  }

  /**
   * Snapshot of the conversation so far, in start order. Items still in progress are included.
   * Live updates arrive as `conversation_item` events.
   */
  getConversation(): ConversationItem[] {
    return this.native.conversation().map(toConversationItem)
  }

  /** Closes the provider session and stops reading audio. */
  async stop(): Promise<void> {
    debugFn(MODULE, 'stop')
    this.endJsInbound()
    try {
      await this.native.stop()
    } finally {
      // The JS inbound loop is not awaited: it may sit in a `readSample` that only returns when
      // the next frame arrives. It sees `active === false` and ends on its own.
      await this.pullLoop
      this.finishIterators()
    }
  }

  /** The native agent (tests and advanced use). */
  getNativeAgent(): NativeRealtimeVoiceAgent {
    return this.native
  }

  private startInbound(options: RealtimeStartOptions): void {
    if (options.inboundMode === 'js') {
      const loop: JsInboundLoop = { active: true }
      this.jsInbound = loop
      void this.runJsInboundLoop(options.inboundTrack, loop)
      return
    }
    this.native.startNativeInbound(
      options.inboundTrack.native,
      options.mixGraph?.getNativeGraph() ?? null,
      options.participantId ?? null,
    )
  }

  private endJsInbound(): void {
    if (this.jsInbound) this.jsInbound.active = false
  }

  /**
   * `inboundMode: 'js'`: reads frames and pushes them natively until stop, detach, `closed` or a push
   * rejection (the agent is no longer running). A stream-end error (receiver paused) waits and
   * retries, as the pipeline loop does. Other read errors are logged once, then retried.
   */
  private runJsInboundLoop(track: RemoteAudioTrack, loop: JsInboundLoop): Promise<void> {
    return (async () => {
      let errorLogged = false
      while (loop.active) {
        let pcm: Buffer
        try {
          pcm = await track.readSample()
        } catch (error: unknown) {
          if (!loop.active) break
          if (!errorLogged && !isStreamEndError(error)) {
            errorLogged = true
            console.error(
              `[sdk] realtime inbound read failed: ${describeGuardError(error)} (later errors are not logged)`,
            )
          }
          await new Promise((resolve) => setTimeout(resolve, isStreamEndError(error) ? 50 : 20))
          continue
        }
        // `readSample` may return after the loop ended; the frame belongs to the old connection.
        if (!loop.active) break
        try {
          const push = this.native.pushInboundPcm(pcm, INBOUND_FRAME_MS)
          loop.push = push.catch(() => undefined)
          await push
        } catch (error: unknown) {
          // Not running or closed: the session is over.
          voiceDebugLog(
            MODULE,
            `pushInboundPcm ended the inbound loop: ${describeGuardError(error)}`,
          )
          break
        }
      }
    })()
  }

  private finishIterators(): void {
    this.ended = true
    this.endJsInbound()
    for (const waiter of this.waiters.splice(0)) waiter(null)
  }

  private runPullLoop(): Promise<void> {
    return (async () => {
      for (;;) {
        let raw: JsRealtimeEvent | null
        try {
          raw = await this.native.pullEvent()
        } catch (error: unknown) {
          voiceDebugLog(MODULE, `pullEvent failed: ${describeGuardError(error)}`)
          break
        }
        if (raw === null) break
        const event = toRealtimeEvent(raw)
        if (event === null) continue
        this.dispatch(event)
        if (event.type === 'closed') break
      }
      this.finishIterators()
    })()
  }

  private dispatch(event: RealtimeEvent): void {
    for (const listener of this.listeners.get(event.type) ?? []) {
      try {
        listener(event as never)
      } catch (error: unknown) {
        voiceDebugLog(MODULE, `listener for '${event.type}' threw: ${describeGuardError(error)}`)
      }
    }
    if (this.iterating) {
      const waiter = this.waiters.shift()
      if (waiter) waiter(event)
      else this.queue.push(event)
    }
    if (event.type === 'tool_call') this.runHandler(event)
  }

  /** Runs the tool's handler without blocking the pull loop (calls may overlap). */
  private runHandler(event: Extract<RealtimeEvent, { type: 'tool_call' }>): void {
    const handler = this.tools.get(event.name)?.handler
    if (!handler) return
    void (async () => {
      let output: string
      let isError = false
      try {
        const args: unknown = event.arguments.trim() === '' ? {} : JSON.parse(event.arguments)
        output = stringifyOutput(await handler(args, { callId: event.callId }))
      } catch (error: unknown) {
        output = errorMessage(error)
        isError = true
      }
      try {
        await this.native.submitToolResult(event.callId, output, isError, 'handler')
      } catch (error: unknown) {
        voiceDebugLog(
          MODULE,
          `submitToolResult for ${event.callId} failed: ${describeGuardError(error)}`,
        )
      }
    })()
  }
}
