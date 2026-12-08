import type { RTCIceServer, RTCPeerConnection } from '@node-webrtc-rust/sdk'

export const SAMPLE_RATE = 48_000
export const SAMPLES_PER_CHANNEL = 960
export const FRAME_BYTES = 3_840
export const FRAME_COUNT = 15
export const MIN_RATIO = 2
/** Offset far from the target so a loud sine does not inflate the Goertzel noise floor. */
const FLOOR_OFFSET_HZ = 2_003

/**
 * ICE configuration for loopback tests (both peers in this process).
 *
 * Deliberately has no STUN/TURN servers: host candidates are enough for loopback, and a
 * STUN url makes `gatheringComplete()` wait for DNS resolution of the STUN host. webrtc-ice
 * resolves it with an unbounded `lookup_host`, so a stalled resolver on a CI runner holds
 * gathering (once per peer) past the test timeout. Tests that need a relay or reflexive
 * candidate configure their own servers.
 */
export const defaultIceConfig = {
  iceServers: [] as RTCIceServer[],
}

export function sineStereoFrame(freqHz: number, amplitude: number, phase: number): Buffer {
  const pcm = Buffer.alloc(FRAME_BYTES)
  for (let i = 0; i < SAMPLES_PER_CHANNEL; i++) {
    const t = (phase + i) / SAMPLE_RATE
    const sample = Math.round(amplitude * Math.sin(2 * Math.PI * freqHz * t))
    const clamped = Math.max(-32_767, Math.min(32_767, sample))
    const base = i * 4
    pcm.writeInt16LE(clamped, base)
    pcm.writeInt16LE(clamped, base + 2)
  }
  return pcm
}

/** Test-only: 440 Hz and 880 Hz on opposite stereo channels for pan assertions. */
export function twoSinePannedStereoFrame(
  expect440OnRight: boolean,
  amplitude: number,
  phase440: number,
  phase880: number,
): Buffer {
  const pcm = Buffer.alloc(FRAME_BYTES)
  for (let i = 0; i < SAMPLES_PER_CHANNEL; i++) {
    const t440 = (phase440 + i) / SAMPLE_RATE
    const t880 = (phase880 + i) / SAMPLE_RATE
    const s440 = Math.round(amplitude * Math.sin(2 * Math.PI * 440 * t440))
    const s880 = Math.round(amplitude * Math.sin(2 * Math.PI * 880 * t880))
    const clamp440 = Math.max(-32_767, Math.min(32_767, s440))
    const clamp880 = Math.max(-32_767, Math.min(32_767, s880))
    const base = i * 4
    if (expect440OnRight) {
      pcm.writeInt16LE(clamp880, base)
      pcm.writeInt16LE(clamp440, base + 2)
    } else {
      pcm.writeInt16LE(clamp440, base)
      pcm.writeInt16LE(clamp880, base + 2)
    }
  }
  return pcm
}

export function extractChannel(pcm: Buffer, channel: 0 | 1): Int16Array {
  const out = new Int16Array(SAMPLES_PER_CHANNEL)
  for (let i = 0; i < SAMPLES_PER_CHANNEL; i++) {
    out[i] = pcm.readInt16LE(i * 4 + channel * 2)
  }
  return out
}

export function goertzelPower(samples: Int16Array, targetFreq: number): number {
  const n = samples.length
  if (n === 0) {
    return 0
  }
  const k = Math.floor(0.5 + (n * targetFreq) / SAMPLE_RATE)
  const omega = (2 * Math.PI * k) / n
  const coeff = 2 * Math.cos(omega)
  let s0 = 0
  let s1 = 0
  let s2 = 0
  for (let i = 0; i < n; i++) {
    const x = samples[i]!
    s0 = x + coeff * s1 - s2
    s2 = s1
    s1 = s0
  }
  return s1 * s1 + s2 * s2 - coeff * s1 * s2
}

export function assertToneAbsent(samples: Int16Array, freqHz: number, label: string): void {
  const power = goertzelPower(samples, freqHz)
  const noiseFloor = goertzelPower(samples, freqHz + 137)
  if (power > MIN_RATIO * Math.max(noiseFloor, 1)) {
    throw new Error(`${label}: unexpected ${freqHz} Hz tone (power=${power}, floor=${noiseFloor})`)
  }
}

export function assertTonePresentStereo(
  left: Int16Array,
  right: Int16Array,
  freqHz: number,
  label: string,
): void {
  const powerL = goertzelPower(left, freqHz)
  const powerR = goertzelPower(right, freqHz)
  const floorL = goertzelPower(left, freqHz + FLOOR_OFFSET_HZ)
  const floorR = goertzelPower(right, freqHz + FLOOR_OFFSET_HZ)
  const presentL = powerL > MIN_RATIO * Math.max(floorL, 1)
  const presentR = powerR > MIN_RATIO * Math.max(floorR, 1)
  if (!presentL && !presentR) {
    throw new Error(
      `${label}: missing ${freqHz} Hz tone (L=${powerL}, R=${powerR}, floorL=${floorL}, floorR=${floorR})`,
    )
  }
}

export function assertToneAbsentStereo(
  left: Int16Array,
  right: Int16Array,
  freqHz: number,
  label: string,
): void {
  const power = Math.max(goertzelPower(left, freqHz), goertzelPower(right, freqHz))
  const noiseFloor = Math.max(goertzelPower(left, freqHz + 137), goertzelPower(right, freqHz + 137))
  if (power > MIN_RATIO * Math.max(noiseFloor, 1)) {
    throw new Error(`${label}: unexpected ${freqHz} Hz tone (power=${power}, floor=${noiseFloor})`)
  }
}

/**
 * Asserts that no 20 ms frame of a stereo window carries the tone: a frame counts as tone when its
 * Goertzel power at `freqHz` is at least `minPower` (TTS-level energy) and above
 * {@link MIN_RATIO} x the frame's own floor (tonal at `freqHz`, not leakage from another tone).
 *
 * Use it after a stop. There the window is mostly digital silence, so the window-wide relative
 * check in {@link assertToneAbsentStereo} flags a client decoder-tail frame of a few LSBs
 * (measured power ~900 under CPU load, while the server wrote only zeros) because the floor is ~0.
 * Returns the largest per-frame power at `freqHz`, for the log.
 */
export function assertNoToneFramesStereo(
  left: Int16Array,
  right: Int16Array,
  freqHz: number,
  minPower: number,
  label: string,
): number {
  let max = 0
  for (let i = 0; i + SAMPLES_PER_CHANNEL <= left.length; i += SAMPLES_PER_CHANNEL) {
    for (const ch of [left, right]) {
      const frame = ch.subarray(i, i + SAMPLES_PER_CHANNEL)
      const power = goertzelPower(frame, freqHz)
      const floor = goertzelPower(frame, freqHz + 137)
      max = Math.max(max, power)
      if (power >= minPower && power > MIN_RATIO * Math.max(floor, 1)) {
        throw new Error(
          `${label}: ${freqHz} Hz tone in frame ${i / SAMPLES_PER_CHANNEL} (power=${power}, floor=${floor}, min=${minPower})`,
        )
      }
    }
  }
  return max
}

export function assertTonePresent(samples: Int16Array, freqHz: number, label: string): void {
  const power = goertzelPower(samples, freqHz)
  const noiseFloor = goertzelPower(samples, freqHz + 137)
  if (power < MIN_RATIO * Math.max(noiseFloor, 1)) {
    throw new Error(`${label}: missing ${freqHz} Hz tone (power=${power}, floor=${noiseFloor})`)
  }
}

/** Non-throwing polarity check — used by waitForTwoSinePanSides and unit tests. */
export function twoSinePanSidesMatch(
  left: Int16Array,
  right: Int16Array,
  expect440OnRight: boolean,
): boolean {
  try {
    assertTwoSinePanSides(left, right, expect440OnRight)
    return true
  } catch {
    return false
  }
}

export function assertTwoSinePanSides(
  left: Int16Array,
  right: Int16Array,
  expect440OnRight: boolean,
): void {
  const p440L = goertzelPower(left, 440)
  const p440R = goertzelPower(right, 440)
  const p880L = goertzelPower(left, 880)
  const p880R = goertzelPower(right, 880)

  if (expect440OnRight) {
    if (p440R < MIN_RATIO * p440L) {
      throw new Error(`440 Hz should dominate right (L=${p440L}, R=${p440R})`)
    }
    if (p440R < MIN_RATIO * p880R) {
      throw new Error(`440 Hz on right should beat 880 Hz on right (440R=${p440R}, 880R=${p880R})`)
    }
    if (p880L < MIN_RATIO * p880R) {
      throw new Error(`880 Hz should dominate left (L=${p880L}, R=${p880R})`)
    }
    if (p880L < MIN_RATIO * p440L) {
      throw new Error(`880 Hz on left should beat 440 Hz on left (880L=${p880L}, 440L=${p440L})`)
    }
  } else {
    if (p440L < MIN_RATIO * p440R) {
      throw new Error(`440 Hz should dominate left after pose swap (L=${p440L}, R=${p440R})`)
    }
    if (p440L < MIN_RATIO * p880L) {
      throw new Error(`440 Hz on left should beat 880 Hz on left (440L=${p440L}, 880L=${p880L})`)
    }
    if (p880R < MIN_RATIO * p880L) {
      throw new Error(`880 Hz should dominate right after pose swap (L=${p880L}, R=${p880R})`)
    }
    if (p880R < MIN_RATIO * p440R) {
      throw new Error(`880 Hz on right should beat 440 Hz on right (880R=${p880R}, 440R=${p440R})`)
    }
  }
}

export function appendStereoChannels(left: number[], right: number[], pcm: Buffer): void {
  left.push(...extractChannel(pcm, 0))
  right.push(...extractChannel(pcm, 1))
}

const PAN_WINDOW_SAMPLES = FRAME_COUNT * SAMPLES_PER_CHANNEL

/**
 * Read stereo frames until a sliding window of FRAME_COUNT frames satisfies
 * assertTwoSinePanSides (discards wrong-pan windows from WebRTC playout backlog).
 */
export async function waitForTwoSinePanSides(
  readFrame: () => Promise<Buffer>,
  expect440OnRight: boolean,
  timeoutMs = 15_000,
): Promise<{ left: Int16Array; right: Int16Array }> {
  const deadline = Date.now() + timeoutMs
  const left: number[] = []
  const right: number[] = []
  let lastError: Error | undefined

  while (Date.now() < deadline) {
    while (left.length < PAN_WINDOW_SAMPLES) {
      const pcm = await readFrame()
      appendStereoChannels(left, right, pcm)
    }

    const windowLeft = Int16Array.from(left.slice(-PAN_WINDOW_SAMPLES))
    const windowRight = Int16Array.from(right.slice(-PAN_WINDOW_SAMPLES))

    if (twoSinePanSidesMatch(windowLeft, windowRight, expect440OnRight)) {
      return { left: windowLeft, right: windowRight }
    }

    try {
      assertTwoSinePanSides(windowLeft, windowRight, expect440OnRight)
    } catch (error) {
      lastError = error instanceof Error ? error : new Error(String(error))
    }
    left.splice(0, SAMPLES_PER_CHANNEL)
    right.splice(0, SAMPLES_PER_CHANNEL)
  }

  throw lastError ?? new Error(`timed out waiting for two-sine pan sides after ${timeoutMs}ms`)
}

export function waitForConnection(pc: RTCPeerConnection, timeoutMs = 20_000): Promise<void> {
  if (pc.connectionState === 'connected') {
    return Promise.resolve()
  }

  return new Promise((resolve, reject) => {
    const timer = setTimeout(
      () => reject(new Error(`timed out waiting for connection (state=${pc.connectionState})`)),
      timeoutMs,
    )

    const check = () => {
      const state = pc.connectionState
      if (state === 'connected') {
        clearTimeout(timer)
        resolve()
      } else if (state === 'failed' || state === 'closed') {
        clearTimeout(timer)
        reject(new Error(`connection ${state}`))
      }
    }

    pc.onconnectionstatechange = check
    check()
  })
}

export function waitForClosed(pc: RTCPeerConnection, timeoutMs = 5_000): Promise<void> {
  if (pc.connectionState === 'closed') {
    return Promise.resolve()
  }

  return new Promise((resolve) => {
    const timer = setTimeout(() => {
      console.warn(`waitForClosed timed out after ${timeoutMs}ms (state=${pc.connectionState})`)
      resolve()
    }, timeoutMs)

    const check = () => {
      if (pc.connectionState === 'closed') {
        clearTimeout(timer)
        resolve()
      }
    }

    pc.onconnectionstatechange = check
    check()
  })
}

export function delay(ms: number): Promise<void> {
  return new Promise((resolve) => setTimeout(resolve, ms))
}
