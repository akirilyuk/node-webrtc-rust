# @node-webrtc-rust/helpers

Reusable **server-side** TypeScript helpers for voice agent apps — the same abstractions used in the examples, published as a package so you can skip copy-pasting negotiation boilerplate.

## Install

````bash
npm install @node-webrtc-rust/helpers @node-webrtc-rust/sdk @node-webrtc-rust/signaling

## Tests

From the **repo root** (not inside `packages/helpers/`):

```bash
npm run test:helpers
````

CI runs the same via [`scripts/ci/run-helpers-unit-tests.sh`](../../scripts/ci/run-helpers-unit-tests.sh) in the **Typecheck & lint** job (`build.yml` on PRs, `build-main.yml` on push to `main`). That script is **unit only** (`*.integration.test.ts` excluded — those need a native `.node` and run in the Test job via `npm run test:integration --workspace=@node-webrtc-rust/helpers`). Before push (lint + helpers vitest when those paths changed):

```bash
npm run ci:pre-push
```

````

## What's included

| Export                                 | Purpose                                                               |
| -------------------------------------- | --------------------------------------------------------------------- |
| `SessionPod`                           | One Node process, one signaling entry point, many concurrent sessions |
| `VoiceAgentSessionHost`                | One signaling room; spawns one `VoiceAgent` + PC per browser client   |
| `startMultiClientVoiceServer`          | One room, many tabs — wraps signaling + host + `/api/capacity`        |
| `speechEventFilter` (host option)      | `(event) => boolean`; return `false` to keep a speech event off the client's voice-control channel (`voiceHandler.onSpeechEvent` still sees it) |
| `iceServers` (`SessionPod` option) | `IceServerConfig[]` (shared by every session), or a resolver `(sessionId) => IceServerConfig[] \| Promise<IceServerConfig[]>` called once per session when its slot is prepared, for per-session credentials such as short-lived TURN usernames. The result is used for that session only. A resolver that throws or rejects fails only that session's `ensureSession` with `SessionPodIceServersResolverError` (`code: 'ice_servers_resolver_failed'`, `sessionId`, `cause`); the pod keeps serving other sessions |
| `clientMixerWarn` (`SessionPod` option) | `(message, fields?) => void`; receives mixer queue-pressure warnings as `'[mix] queue pressure'` plus `{ peerId, compressed, concealed, overflowCompressed, decodeErrors, listenerCatchupCompressed, listenerSkipped, listenerRepeated, depth, target }`; forwarded to every slot host (default: one `console.warn` line) |
| `clientMixerWarn` (host option)        | Same sink for a standalone `VoiceAgentSessionHost`, e.g. the host's structured logger |
| `connectStallTimeoutMs` (host and `SessionPod` option) | After ICE connects, the peer must reach connectionState `connected` within this time (default `CONNECT_STALL_TIMEOUT_MS` = 10000; `0` disables); otherwise the host logs `connect stalled` and closes the peer so the client can reconnect |
| `answerTimeoutMs` (host and `SessionPod` option) | From each offer sent (first offer, re-offer, replacement) until the peer's answer is applied (default `DEFAULT_ANSWER_TIMEOUT_MS` = 30000; `0` disables). A peer that stays on signaling without answering is closed with reason `'answer-timeout'` (`onPeerSignalingLost`) |
| `connectTimeoutMs` (host and `SessionPod` option) | From the answer applied until connectionState `connected` (default `DEFAULT_CONNECT_TIMEOUT_MS` = 30000, plus `transportDisconnectGraceMs` for a replacement offered after transport loss; `0` disables). Covers the whole connect phase; `connectStallTimeoutMs` bounds its last part, and whichever expires first closes the peer once, with reason `'connect-timeout'` or `'other'` |
| `onConnectStall` (host and `SessionPod` option) | `({ peerId, iceState, connectionState, afterMs }) => void`; called before a stalled peer is closed (metadata only) |
| `voiceConfigForPeer` (host and `SessionPod` option) | `({ sessionId, peerId }) => VoiceAgentConfig \| undefined`; called synchronously once per agent, right before it is constructed (also on a same-peer reconnect), so that peer's STT/TTS settings are in place before its STT stream opens. `undefined` uses `voiceConfig`; a throw logs a metadata-only warning and uses `voiceConfig`, and the peer still connects. Look the config up in a store filled before the peer connects; never await here |
| `realtimeConfig`, `realtimeConfigForPeer`, `realtimeHandler` (host option) | Speech-to-speech mode: each peer gets a `RealtimeVoiceAgent` instead of a `VoiceAgent`. `realtimeConfig` is the `RealtimeVoiceAgentConfig` for every peer; `realtimeConfigForPeer({ sessionId, peerId })` (may be async) overrides it per peer, and `undefined` or a throw falls back to `realtimeConfig`. `realtimeHandler.onRealtimeEvent(peerId, event, agent)` receives every event; a tool without a `handler` is answered with `agent.submitToolResult(callId, output)`, and `host.getRealtimeAgent(peerId)` returns the same agent. The agent is stopped when the peer leaves for good or the host stops; after a lost connection it waits for the peer (see `realtimeParkMs`). Setting `voiceConfig` together with a realtime option, or `ttsBroadcast` with one, throws in the constructor. Pipeline-only features (`ctx.agent`/`ctx.speak`, `onSpeechEvent`, `setSttEnabled`, TTS) do nothing for these peers. `realtimeHandler.onRealtimeStartFailed(ctx, { message })` is called once when the speech-to-speech agent could not be started, usually because the vendor session could not be created or opened (it is not called when no mic track arrived; `ctx` still reaches the client, `ctx.roomId` is the session id, `message` is redacted and at most 500 characters; the host does not close the peer; not called when the peer left or was replaced meanwhile; a `SessionPod` passes it on too). A started realtime peer counts as an active voice client (`isVoiceClientActive`, `listActiveVoicePeerIds`), so `playAudio` and the mix mute paths reach it: with a mixer a clip is mixed into the peer's output, and a mute changes the mix, not what the model hears. Caller audio uses the same inbound path as the pipeline: native when nothing wraps `readSample`, otherwise the SDK's JS read loop (`inboundMode: 'js'`). A `provider: 'mock'` config runs the offline scripted provider for tests `SessionPod` takes the same three options (its `realtimeHandler.onRealtimeEvent` gets the session id as a 4th argument) and has `getRealtimeAgent(sessionId, peerId)`; `startMultiClientVoiceServer` passes them through `hostOptions`. In realtime mode `onPeerTransportReady`, `onPeerConnected`, `onPeerDisconnected`, `onPeerSignalingLost`, `onDataChannelMessage` and `onDataChannelBinary` fire as usual (`ctx.agent` is `undefined`); `onSpeechEvent`, `onSpeakRequest` and `onBroadcastSpeak` never fire |
| `realtimeParkMs` (host option; `SessionPod` sets it to `rejoinGraceMs`) | How long a running speech-to-speech session waits for its peer after the connection was lost and closed (default 5000, `0` disables). After a server re-offer the session is kept until at least `transportDisconnectGraceMs` + `realtimeParkMs` after the loss. If nobody answers the re-offer, the session ends 8 seconds after that time and `SessionPod` closes the empty slot. `SessionPod` keeps the empty slot open for that time and closes it when the time is over. When the same peer connects again in that time, its session goes on: same agent, same conversation, no second `session_started`, `realtimeConfigForPeer` is not called, and reply audio that was not played yet plays on the new connection. `realtimeHandler.onRealtimeResumed(peerId, agent)` fires then (`SessionPod` adds the session id). A new join continues the session only when the server verified its `peerKey`: use `SignalingServer({ protectPeerIds: true })` and a client that sends the same key again. Every other join gets a new session and the old one is stopped. A replacement offer to a client that is still on signaling needs no key. A hangup, `disconnectPeer` and host close stop the session at once. The provider session stays open while it waits, and the vendor may bill for it. When a resume fails, the agent is stopped, `realtimeHandler.onRealtimeStartFailed` is called and the peer stays connected without an agent |
| `SessionPod.extendIdleGrace(sessionId, graceMs)` | Keeps the empty slot of one session open for `graceMs` after its last client left, instead of `rejoinGraceMs`, for example when a reloaded page was turned away and will dial again. Call it from `voiceHandler.onPeerDisconnected` or later while the slot is empty. It only lengthens the grace (above 0, at most 5 minutes, otherwise it throws a `RangeError`) and only for this loss: it ends when a client joins or another one leaves. A speech-to-speech session that waits for its caller still ends at its own time (`realtimeParkMs`). Returns `false` when the pod has no such session or is already closing it |
| `isPeerTransportUp(peerId)` (`SessionPod`: `isPeerTransportUp(roomId, peerId)`) | `true` while the peer is registered, its connection is `connected` and it is not in the transport-disconnect grace |
| `isPeerSignalingJoined(peerId)` (`SessionPod`: `isPeerSignalingJoined(roomId, peerId)`) | `true` while the peer is registered and its signaling has not left (`peer-left`); a connection can stay `connected` for some seconds after the page was reloaded, so combine it with `isPeerTransportUp` |
| `VoiceAgentSessionHost.broadcastSpeak` | TTS `text` on every connected client in the room                      |
| `setTtsSource(clientId \| null, { audience })` (host with `ttsBroadcast`; `SessionPod.setTtsSource(sessionId, …)`) | Picks the peer whose agent reply is mixed into the session. `audience: 'all'` (default) plays it to every peer; `'self'` plays it to that peer only (other peers get no reply frames and cannot interrupt it; the peer's own barge-in can). Changing the peer or the audience drops the queued reply (counted). `ClientAudioMixer.ttsBroadcastStats()` reports `source` and `audience` |
| `VoiceSessionHandler`                  | Per-tab hooks: transport/agent lifecycle, STT/VAD, speak requests     |
| `VoiceSessionContext.getInboundAudioStats` | Packets and bytes of audio received from a tab so far; `null` when unavailable |
| `VoiceSessionBudget`                   | Process-wide cap (`VOICE_MAX_CONCURRENT_SESSIONS`)                    |
| `VOICE_AGENT_SERVER_PEER_ID`           | Stable server peer id for signaling joins                             |
| `createKickFrame`, PCM constants       | RTP prime / 20 ms frame conventions                                   |

## Inbound audio stats

Every `VoiceSessionContext` passed to a `VoiceSessionHandler` hook can report how much audio the
tab's peer connection has received, which tells "the browser sent audio but speech was never
detected" apart from "no audio arrived":

```ts
const stats = await ctx.getInboundAudioStats({ timeoutMs: 500 })
// { packetsReceived: 1480, bytesReceived: 118400 } or null
```

The counts are summed over the connection's inbound audio streams. The call reads live stats while the
peer connection is open. In `onPeerDisconnected` it returns a snapshot taken just before close
(bounded at 500 ms; `null` if unavailable). It never rejects: it resolves `null` when
the connection is closed, no audio stream exists yet, the stats call fails, or `timeoutMs`
(default 500) passes. The `InboundAudioStats` type is exported from the package entry point.

## Multi-session pod (recommended server pattern)

```typescript
import { createServer } from 'http'

import { SignalingServer } from '@node-webrtc-rust/signaling'
import { SessionPod } from '@node-webrtc-rust/helpers'

const PORT = 3003
const httpServer = createServer()
const signaling = new SignalingServer({ server: httpServer, path: '/ws' })
await signaling.listen(PORT)

const pod = new SessionPod(signaling, {
  signalingUrl: `ws://127.0.0.1:${PORT}/ws`,
  iceServers: [{ urls: 'stun:stun.l.google.com:19302' }],
  voiceConfig: { stt: { provider: 'mock' }, tts: { provider: 'mock' } },
})

// Orchestrator assigns a session id per call
await pod.ensureSession('call-abc123')

// Browser client joins signaling room `call-abc123` as `client-*`
// → pod creates RTCPeerConnection + VoiceAgent
// → on hangup: agent.stop(), PC close, optional idle session teardown
````

Runnable demo: [`examples/voice-agent-multi-session-pod`](../../examples/voice-agent-multi-session-pod/).

## Single room, many clients

If you only need one signaling room (not full pod orchestration):

```typescript
import { SignalingClient } from '@node-webrtc-rust/signaling'
import { VOICE_AGENT_SERVER_PEER_ID, VoiceAgentSessionHost } from '@node-webrtc-rust/helpers'

const signaling = new SignalingClient({
  url: 'ws://127.0.0.1:3001/ws',
  room: 'demo',
  peerId: VOICE_AGENT_SERVER_PEER_ID,
})
await signaling.connect()

const host = new VoiceAgentSessionHost(signaling, iceServers, { voiceConfig })
// Each `client-*` peer → own VoiceAgent; disconnect cleans up automatically
```

See [`examples/voice-agent-browser`](../../examples/voice-agent-browser/).

## Session budget (deployment sizing)

```bash
export VOICE_MAX_CONCURRENT_SESSIONS=8
```

`VoiceAgentSessionHost` and `SessionPod` share one process-wide budget. When full, new `client-*` peers are rejected (no WebRTC offer). Expose metrics via `GET /api/capacity` when using `startMultiClientVoiceServer`.

Demo: [`examples/voice-agent-local-sherpa-multi-client`](../../examples/voice-agent-local-sherpa-multi-client/) (three tabs, one room, local Sherpa; `npm run start` frees port 3004 via [`scripts/free-port.sh`](../../scripts/free-port.sh) — see example README).

## Multi-client room (three agents, shared Sherpa)

```typescript
import { startMultiClientVoiceServer } from '@node-webrtc-rust/helpers'

const server = await startMultiClientVoiceServer({
  port: 3004,
  room: 'sherpa-multi',
  voiceConfig: {
    stt: { provider: 'local-sherpa', modelPath },
    tts: { provider: 'local-sherpa', modelPath },
  },
  iceServers: [{ urls: 'stun:stun.l.google.com:19302' }],
  serveHttp: myStaticHandler,
})
// server.budget → { active, max, available, rejectedTotal }
```

Each browser tab = one `VoiceAgent`; Sherpa ONNX weights are pooled in the native layer.

### Custom STT / TTS logic

Pass a `VoiceSessionHandler` (or set `hostOptions.voiceHandler` on the host). Use `ctx.speak(text)` to play TTS on that tab's outbound track.

Peer lifecycle has two phases:

1. **`onPeerTransportReady`** — `RTCPeerConnection` is `connected` and the voice-control DataChannel is open. Safe for billing/capacity; VoiceAgent may not be attached yet (do not call `ctx.speak` here in voice mode).
2. **`onPeerConnected`** — voice: after `VoiceAgent.attach()` + `VoiceAgent.start()` (safe for `ctx.speak`); data-only: immediately after transport-ready.

Teardown after transport-ready uses `onPeerDisconnected`. Only peers that never reached transport-ready get `onPeerSignalingLost`.

```typescript
import { startMultiClientVoiceServer, type VoiceSessionHandler } from '@node-webrtc-rust/helpers'

const voiceHandler: VoiceSessionHandler = {
  async onPeerTransportReady(ctx) {
    // PC + control channel ready — optional billing/capacity hook
    console.log('transport ready', ctx.peerId)
  },
  async onPeerConnected(ctx) {
    // VoiceAgent started — safe to speak
    await ctx.speak('ready')
  },
  async onSpeechEvent(ctx, event) {
    if (event.type === 'user_speech_final' && event.text) {
      await ctx.speak(`You said: ${event.text}`)
    }
  },
  async onSpeakRequest(ctx, text) {
    await ctx.speak(text)
  },
}

await startMultiClientVoiceServer({
  port: 3004,
  room: 'demo',
  voiceConfig,
  iceServers,
  voiceHandler,
})
```

Runnable template: edit **`examples/voice-agent-local-sherpa-multi-client/src/voice-handler.ts`** only — see that example's README.

## PCM kick frame

```typescript
import { createKickFrame, PCM_KICK_DURATION_MS } from '@node-webrtc-rust/helpers/pcm'

await localTrack.writeSample(createKickFrame(), PCM_KICK_DURATION_MS)
```

## Design notes

- **One `VoiceAgent` per WebRTC connection** — intentional; no multiplexing inside the agent.
- **Transport before agent** — billing/capacity can use `onPeerTransportReady`; app TTS belongs in `onPeerConnected`.
- **Disconnect = cleanup** — `VoiceAgent.stop()` and awaitable `RTCPeerConnection.closeAsync()` run in `VoiceAgentSessionHost`. Session budget slots are released only after native peer cleanup completes (or a bounded timeout), so capacity is not reused while TURN/ICE sockets are still draining.
- **Scale pods by CPU/RAM**, not one process per call — see multi-session pod example README.
