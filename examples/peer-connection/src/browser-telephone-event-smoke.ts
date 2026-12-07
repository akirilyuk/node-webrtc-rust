/**
 * Real-browser smoke: a Chromium peer connection against an nwr server peer that registers
 * `telephone-event/8000` (RFC 4733, payload type 101) must still negotiate Opus for audio and
 * carry audio in both directions.
 *
 * Playwright is not a dependency of this repo. Point `PLAYWRIGHT_MODULE` at an installed copy
 * (a path to its directory, or a module name); the default is `playwright`.
 *
 * Run (macOS needs the loopback flag):
 *   WEBRTC_INCLUDE_LOOPBACK_CANDIDATES=1 PLAYWRIGHT_MODULE=/path/to/node_modules/playwright \
 *     npm run start:browser-telephone-event-smoke --workspace=@node-webrtc-rust/example-peer-connection
 */

import { createServer, type Server } from 'node:http'
import type { AddressInfo } from 'node:net'

import { LocalAudioTrack, RTCPeerConnection, RTCSessionDescription } from '@node-webrtc-rust/sdk'

import { DEMO_ICE_SERVERS } from '../../shared/webrtc-demo-helpers.js'

interface CodecStat {
  mimeType: string
  bytes: number
}
/** The slice of the browser `RTCPeerConnection` this smoke uses (the DOM lib is not loaded). */
interface BrowserPc {
  addTrack(track: unknown, stream: unknown): unknown
  createOffer(): Promise<unknown>
  setLocalDescription(desc: unknown): Promise<void>
  setRemoteDescription(desc: { type: string; sdp: string }): Promise<void>
  getStats(): Promise<{ forEach(cb: (stat: BrowserStat) => void): void }>
  addEventListener(type: string, cb: () => void): void
  iceGatheringState: string
  localDescription: { sdp: string }
}
interface BrowserStat {
  id: string
  type: string
  kind?: string
  mimeType?: string
  codecId?: string
  bytesReceived?: number
  bytesSent?: number
}
interface BrowserResult {
  inbound: CodecStat
  outbound: CodecStat
}

function fail(message: string): never {
  throw new Error(`browser smoke failed: ${message}`)
}

async function main(): Promise<void> {
  type Playwright = {
    chromium: {
      launch(options: { args: string[] }): Promise<{
        newPage(): Promise<{
          goto(url: string): Promise<unknown>
          evaluate<T, A>(fn: (arg: A) => Promise<T> | T, arg: A): Promise<T>
          evaluate<T>(fn: () => Promise<T> | T): Promise<T>
        }>
        close(): Promise<void>
      }>
    }
  }
  const loaded = (await import(process.env.PLAYWRIGHT_MODULE ?? 'playwright')) as Playwright & {
    default?: Playwright
  }
  // Playwright is CommonJS: under ESM the named exports can sit on `default`.
  const playwright: Playwright = loaded.chromium ? loaded : (loaded.default ?? fail('no chromium'))

  const pc = new RTCPeerConnection({ iceServers: DEMO_ICE_SERVERS })
  const track = new LocalAudioTrack('smoke-audio', 'smoke-stream')
  await pc.addTrack(track)

  const browser = await playwright.chromium.launch({
    args: ['--use-fake-ui-for-media-stream', '--use-fake-device-for-media-stream'],
  })
  let streaming = true
  // getUserMedia needs a secure context; http://127.0.0.1 is one, about:blank is not.
  const pageServer: Server = createServer((_req, res) => {
    res.setHeader('content-type', 'text/html')
    res.end('<!doctype html><title>smoke</title>')
  })
  await new Promise<void>((resolve) => pageServer.listen(0, '127.0.0.1', resolve))
  try {
    const page = await browser.newPage()
    await page.goto(`http://127.0.0.1:${(pageServer.address() as AddressInfo).port}/`)

    const offerSdp = await page.evaluate(async () => {
      const w = globalThis as unknown as {
        navigator: { mediaDevices: { getUserMedia(c: unknown): Promise<unknown> } }
        RTCPeerConnection: new (c: unknown) => BrowserPc
        __pc?: unknown
      }
      const stream = (await w.navigator.mediaDevices.getUserMedia({ audio: true })) as {
        getTracks(): unknown[]
      }
      const bpc = new w.RTCPeerConnection({ iceServers: [] })
      w.__pc = bpc
      for (const t of stream.getTracks()) bpc.addTrack(t, stream)
      await bpc.setLocalDescription(await bpc.createOffer())
      await new Promise<void>((resolve) => {
        if (bpc.iceGatheringState === 'complete') return resolve()
        bpc.addEventListener('icegatheringstatechange', () => {
          if (bpc.iceGatheringState === 'complete') resolve()
        })
      })
      return bpc.localDescription.sdp as string
    })

    await pc.setRemoteDescription(new RTCSessionDescription({ type: 'offer', sdp: offerSdp }))
    await pc.setLocalDescription(await pc.createAnswer())
    await pc.gatheringComplete()
    const answerSdp = pc.localDescription?.sdp ?? fail('no local answer SDP')
    if (!/a=rtpmap:\d+ telephone-event\/8000/.test(answerSdp)) {
      fail('answer SDP has no telephone-event/8000')
    }
    if (!/a=rtpmap:\d+ opus\/48000\/2/.test(answerSdp)) fail('answer SDP has no opus/48000/2')

    // Stream a 440 Hz tone: prime with 5 ms, then 20 ms frames (see LocalAudioTrack docs).
    void (async () => {
      let phase = 0
      const frame = (samples: number): Buffer => {
        const buf = Buffer.alloc(samples * 4)
        for (let i = 0; i < samples; i++) {
          const v = Math.round(Math.sin(phase) * 8000)
          phase += (2 * Math.PI * 440) / 48000
          buf.writeInt16LE(v, i * 4)
          buf.writeInt16LE(v, i * 4 + 2)
        }
        return buf
      }
      await track.writeSample(frame(240), 5)
      while (streaming) {
        await track.writeSample(frame(960), 20)
        await new Promise((r) => setTimeout(r, 20))
      }
    })()

    const result = await page.evaluate(async (answer: string) => {
      const bpc = (globalThis as unknown as { __pc: BrowserPc }).__pc
      await bpc.setRemoteDescription({ type: 'answer', sdp: answer })
      const deadline = Date.now() + 20_000
      for (;;) {
        const stats = await bpc.getStats()
        const codecs = new Map<string, string>()
        const rtp: { inbound?: BrowserStat; outbound?: BrowserStat } = {}
        stats.forEach((s) => {
          if (s.type === 'codec') codecs.set(s.id, s.mimeType ?? '')
          if (s.type === 'inbound-rtp' && s.kind === 'audio') rtp.inbound = s
          if (s.type === 'outbound-rtp' && s.kind === 'audio') rtp.outbound = s
        })
        const inbound = {
          mimeType: codecs.get(rtp.inbound?.codecId ?? '') ?? '',
          bytes: rtp.inbound?.bytesReceived ?? 0,
        }
        const outbound = {
          mimeType: codecs.get(rtp.outbound?.codecId ?? '') ?? '',
          bytes: rtp.outbound?.bytesSent ?? 0,
        }
        if ((inbound.bytes > 0 && outbound.bytes > 0) || Date.now() > deadline) {
          return { inbound, outbound }
        }
        await new Promise((r) => setTimeout(r, 250))
      }
    }, answerSdp)

    const r: BrowserResult = result
    console.log(JSON.stringify({ answerHasTelephoneEvent: true, ...r }))
    if (r.inbound.mimeType !== 'audio/opus') fail(`inbound codec ${r.inbound.mimeType}`)
    if (r.outbound.mimeType !== 'audio/opus') fail(`outbound codec ${r.outbound.mimeType}`)
    if (!(r.inbound.bytes > 0)) fail('browser received no audio bytes')
    if (!(r.outbound.bytes > 0)) fail('browser sent no audio bytes')
    console.log('browser smoke ok')
  } finally {
    streaming = false
    pc.close()
    await browser.close()
    pageServer.close()
  }
}

main().then(
  () => process.exit(0),
  (error: unknown) => {
    console.error(error)
    process.exit(1)
  },
)
