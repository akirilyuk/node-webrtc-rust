// Child process for peer-close-releases-event-loop.test.ts. Creates peer connections for one
// scenario, closes them, and then returns without process.exit: the process must exit on its own
// because nothing native keeps the event loop alive after close.
//
// Usage: node peer-close-exit-child.mjs <bare|audio-track|loopback-data-channel|loopback-dtmf-tee>
import { createRequire } from 'node:module'
import { clearTimeout, setTimeout } from 'node:timers'

const require = createRequire(import.meta.url)
// The compiled SDK (dist), so the child runs plain Node with no TypeScript loader.
const { RTCPeerConnection, LocalAudioTrack } = require('../../dist/cjs/index.js')

const scenario = process.argv[2]

function withTimeout(promise, ms, what) {
  let timer
  const timeout = new Promise((_, reject) => {
    timer = setTimeout(() => reject(new Error(`timed out: ${what}`)), ms)
  })
  return Promise.race([promise, timeout]).finally(() => clearTimeout(timer))
}

async function bare() {
  const pc = new RTCPeerConnection({ iceServers: [] })
  await pc.closeAsync()
}

async function audioTrack() {
  const pc = new RTCPeerConnection({ iceServers: [] })
  pc.addTrack(new LocalAudioTrack('audio', 'stream'))
  const offer = await pc.createOffer()
  await pc.setLocalDescription(offer)
  pc.close()
  await pc.closeAsync()
}

async function loopbackDataChannel() {
  const a = new RTCPeerConnection({ iceServers: [] })
  const b = new RTCPeerConnection({ iceServers: [] })
  try {
    const received = new Promise((resolve) => {
      b.ondatachannel = (event) => {
        event.channel.onmessage = (message) => resolve(message.data)
      }
    })
    const channel = a.createDataChannel('chat')
    const opened = new Promise((resolve) => {
      channel.onopen = () => resolve()
    })

    // Non-trickle: each side sends its description once gathering is complete.
    await a.setLocalDescription(await a.createOffer())
    await a.gatheringComplete()
    await b.setRemoteDescription(a.localDescription)
    await b.setLocalDescription(await b.createAnswer())
    await b.gatheringComplete()
    await a.setRemoteDescription(b.localDescription)

    await withTimeout(opened, 20_000, 'data channel open')
    channel.send('ping')
    const data = await withTimeout(received, 20_000, 'data channel message')
    if (data !== 'ping') throw new Error(`unexpected message ${String(data)}`)
    channel.close()
  } finally {
    await Promise.all([a.closeAsync(), b.closeAsync()])
  }
}

async function loopbackDtmfTee() {
  const a = new RTCPeerConnection({ iceServers: [] })
  const b = new RTCPeerConnection({ iceServers: [] })
  try {
    const remoteTrack = new Promise((resolve) => {
      b.ontrack = (event) => resolve(event.track)
    })
    const localTrack = new LocalAudioTrack('audio', 'stream')
    a.addTrack(localTrack)

    await a.setLocalDescription(await a.createOffer())
    await a.gatheringComplete()
    await b.setRemoteDescription(a.localDescription)
    await b.setLocalDescription(await b.createAnswer())
    await b.gatheringComplete()
    await a.setRemoteDescription(b.localDescription)

    // The remote track is announced with its first RTP packet: send 20 ms of silence until then.
    let arrived = false
    void remoteTrack.then(() => {
      arrived = true
    })
    const deadline = Date.now() + 20_000
    while (!arrived && Date.now() < deadline) {
      await localTrack.writeSample(Buffer.alloc(3840), 20)
    }
    const track = await withTimeout(remoteTrack, 1_000, 'remote track')
    // Both hold a native threadsafe function; neither is cleared before close.
    track.onDtmf(() => {})
    track.setReadSampleTee(() => {})
  } finally {
    await Promise.all([a.closeAsync(), b.closeAsync()])
  }
}

const scenarios = {
  bare,
  'audio-track': audioTrack,
  'loopback-data-channel': loopbackDataChannel,
  'loopback-dtmf-tee': loopbackDtmfTee,
}

const run = scenarios[scenario]
if (!run) {
  console.error(`unknown scenario ${scenario}`)
  process.exitCode = 2
} else {
  run().then(
    () => console.log(`closed ${scenario}`),
    (error) => {
      console.error(error)
      process.exitCode = 1
    },
  )
}
