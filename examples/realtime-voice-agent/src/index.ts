/**
 * RealtimeVoiceAgent demo: a speech-to-speech model talks to a browser tab.
 *
 * Purpose
 * - Shows the whole path of `RealtimeVoiceAgent`: the browser microphone goes to the model,
 *   the model answers in audio, and the model can call a tool (`get_time`) that runs here.
 *
 * Run (from the repo root)
 *   npm run start --workspace=@node-webrtc-rust/example-realtime-voice-agent
 *     with the provider's API key variable set (OPENAI_API_KEY for the default provider)
 *   npm run start:dry-run --workspace=@node-webrtc-rust/example-realtime-voice-agent
 *     (no key, no network)
 *
 * Then open http://localhost:3005, allow the microphone, press Connect and talk. Interrupt the
 * agent while it speaks, and ask "what time is it?" to see the tool round trip in this terminal.
 *
 * Other providers: REALTIME_PROVIDER=fishaudio|gemini|meta|soniox with the key named in
 * `KEY_ENV` below. REALTIME_MODEL and REALTIME_VOICE override the catalog defaults.
 *
 * APIs demonstrated
 * - `RealtimeVoiceAgent`: `attach`, `start`, `on`, `stop`.
 * - A tool with a `handler`: the SDK parses the arguments, runs the function and sends the
 *   result back. Without a `handler` you would answer with `submitToolResult` yourself.
 *
 * WebRTC timing
 * - The server is the offerer. It adds the agent's outbound track BEFORE negotiating, so the
 *   offer carries an audio m-line the browser can answer with its microphone.
 * - `pc.ontrack` fires when the browser's microphone arrives; only then do we call `start`.
 *   `start` reads that track natively (no JS read loop) and `attach` must come first.
 */

import { createServer, type IncomingMessage, type ServerResponse } from 'node:http'
import { readFile } from 'node:fs/promises'
import { dirname, extname, join } from 'node:path'
import { fileURLToPath } from 'node:url'

import { LocalAudioTrack, RTCPeerConnection, type RemoteAudioTrack } from '@node-webrtc-rust/sdk'
import { RealtimeVoiceAgent, type RealtimeProvider } from '@node-webrtc-rust/sdk/voice'
import { SignalingClient, SignalingServer, autoNegotiate } from '@node-webrtc-rust/signaling'

import { freePort } from '../../shared/free-port.js'

const __dirname = dirname(fileURLToPath(import.meta.url))
const PUBLIC_DIR = join(__dirname, '../public')
const PORT = Number(process.env.PORT ?? 3005)
/** Peer id the browser page expects for the server side of the call. */
const SERVER_PEER_ID = 'realtime-agent-server'
const ICE_SERVERS = [{ urls: 'stun:stun.l.google.com:19302' }]

/** The offline `mock` provider answers with a tone and has no key; see `reconnect.ts`. */
type LiveProvider = Exclude<RealtimeProvider, 'mock'>

/** Environment variable that holds each provider's API key. */
const KEY_ENV: Record<LiveProvider, string> = {
  openai: 'OPENAI_API_KEY',
  fishaudio: 'FISH_API_KEY',
  gemini: 'GEMINI_API_KEY',
  meta: 'META_MODEL_API_KEY',
  soniox: 'SONIOX_API_KEY',
}

const MIME_TYPES: Record<string, string> = {
  '.html': 'text/html; charset=utf-8',
  '.js': 'text/javascript; charset=utf-8',
}

const dryRun = process.argv.includes('--dry-run')
const provider = (process.env.REALTIME_PROVIDER ?? 'openai') as LiveProvider
const keyEnv = KEY_ENV[provider]

if (!keyEnv) {
  console.error(
    `Unknown REALTIME_PROVIDER "${provider}". Use one of: ${Object.keys(KEY_ENV).join(', ')}`,
  )
  process.exit(1)
}
if (!dryRun && !process.env[keyEnv]) {
  console.error(
    `Missing ${keyEnv}. Set it, or run with --dry-run to check the setup without a key.`,
  )
  process.exit(1)
}

/** One agent per browser connection. The tool runs here, in Node. */
function createAgent(): RealtimeVoiceAgent {
  return new RealtimeVoiceAgent({
    provider,
    model: process.env.REALTIME_MODEL,
    voice: process.env.REALTIME_VOICE,
    instructions:
      'You are a short, friendly voice assistant. Use get_time when asked for the time.',
    tools: [
      {
        name: 'get_time',
        description: 'Returns the current time for an IANA time zone, for example Europe/Berlin.',
        parameters: {
          type: 'object',
          properties: { timeZone: { type: 'string', description: 'IANA time zone, default UTC' } },
        },
        // The SDK calls this for every `tool_call` event and sends the return value back.
        handler: (args) => {
          const { timeZone = 'UTC' } = (args ?? {}) as { timeZone?: string }
          return { timeZone, time: new Date().toLocaleString('en-GB', { timeZone }) }
        },
      },
    ],
  })
}

/** Wires one browser (one room) to one agent. */
async function startRoom(room: string): Promise<{ close: () => Promise<void> }> {
  const signaling = new SignalingClient({
    url: `ws://127.0.0.1:${PORT}/ws`,
    room,
    peerId: SERVER_PEER_ID,
  })
  await signaling.connect()

  const pc = new RTCPeerConnection({ iceServers: ICE_SERVERS })
  const agentOut = new LocalAudioTrack('agent-out', 'realtime-agent')
  await pc.addTrack(agentOut)

  const agent = createAgent()
  agent.attach({ outboundTrack: agentOut })

  // Events are for logging here. `tool_call` is always emitted, even when a handler answers.
  agent.on('user_transcript_final', (e) => console.log(`[user] ${e.text}`))
  agent.on('agent_transcript_final', (e) => console.log(`[agent] ${e.text}`))
  agent.on('tool_call', (e) => console.log(`[tool_call] ${e.name} ${e.arguments}`))
  agent.on('tool_result', (e) => console.log(`[tool_result] ${e.source}: ${e.output}`))
  agent.on('interrupted', (e) =>
    console.log(`[interrupted] after ${e.playedMs ?? 0} ms of playback`),
  )
  agent.on('error', (e) => console.error(`[error] ${e.code ?? ''} ${e.error ?? ''}`))
  agent.on('closed', (e) => console.log(`[closed] ${e.reason ?? ''}`))

  let started = false
  pc.ontrack = (event) => {
    if (event.track.kind !== 'audio' || started) return
    started = true
    agent
      .start({ inboundTrack: event.track as RemoteAudioTrack })
      .then(() => console.log(`[${room}] agent started (${provider})`))
      .catch((error: unknown) => console.error(`[${room}] start failed: ${String(error)}`))
  }

  autoNegotiate({ pc, signaling, polite: false })

  return {
    close: async () => {
      if (started) await agent.stop().catch(() => undefined)
      signaling.disconnect()
      pc.close()
    },
  }
}

async function serveStatic(req: IncomingMessage, res: ServerResponse): Promise<void> {
  const pathname = req.url?.split('?')[0] ?? '/'
  const filePath = join(PUBLIC_DIR, pathname === '/' ? 'index.html' : pathname)
  try {
    const body = await readFile(filePath)
    res.writeHead(200, {
      'Content-Type': MIME_TYPES[extname(filePath)] ?? 'application/octet-stream',
    })
    res.end(body)
  } catch {
    res.writeHead(404)
    res.end('Not found')
  }
}

async function main(): Promise<void> {
  if (dryRun) {
    // Builds the agent (validates provider and tool schema) without connecting anywhere.
    createAgent()
    console.log(`Dry run OK: provider=${provider}, tool=get_time, key variable=${keyEnv}`)
    return
  }

  const rooms = new Map<string, { close: () => Promise<void> }>()

  const httpServer = createServer(async (req, res) => {
    if (req.method === 'POST' && req.url === '/api/rooms') {
      let body = ''
      for await (const chunk of req) body += String(chunk)
      try {
        const { room } = JSON.parse(body) as { room?: string }
        if (!room) {
          res.writeHead(400, { 'Content-Type': 'application/json' })
          res.end(JSON.stringify({ error: 'room is required' }))
          return
        }
        if (!rooms.has(room)) rooms.set(room, await startRoom(room))
        res.writeHead(200, { 'Content-Type': 'application/json' })
        res.end(JSON.stringify({ room }))
      } catch (error) {
        res.writeHead(500, { 'Content-Type': 'application/json' })
        res.end(JSON.stringify({ error: String(error) }))
      }
      return
    }
    await serveStatic(req, res)
  })

  freePort(PORT, 'realtime-voice-agent')
  const signalingServer = new SignalingServer({ server: httpServer, path: '/ws' })
  await signalingServer.listen(PORT)

  console.log(`Realtime voice agent demo at http://localhost:${PORT} (provider: ${provider})`)

  const shutdown = async () => {
    for (const room of rooms.values()) await room.close()
    await signalingServer.close()
    process.exit(0)
  }
  process.on('SIGINT', () => void shutdown())
  process.on('SIGTERM', () => void shutdown())
}

void main().catch((error: unknown) => {
  console.error(error)
  process.exitCode = 1
})
