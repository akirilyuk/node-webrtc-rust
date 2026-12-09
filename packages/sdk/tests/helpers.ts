import type { RTCDataChannel, RTCPeerConnection } from '../src'
import type { MessageEvent } from '../src/types'

/**
 * ICE configuration for loopback tests (both peers in this process).
 *
 * Deliberately has no STUN/TURN servers: host candidates are enough for loopback, and a
 * STUN url makes `gatheringComplete()` wait for DNS resolution of the STUN host. webrtc-ice
 * resolves it with an unbounded `lookup_host`, so a stalled resolver on a CI runner holds
 * gathering (once per peer) past the 60 s test timeout. Tests that need a relay or reflexive
 * candidate (`turn.test.ts`) configure their own servers.
 */
export const defaultIceConfig = {
  iceServers: [],
}

export function waitForOpen(channel: RTCDataChannel, timeoutMs = 15_000): Promise<void> {
  if (channel.readyState === 'open') {
    return Promise.resolve()
  }

  return new Promise((resolve, reject) => {
    const timer = setTimeout(
      () => reject(new Error('timed out waiting for data channel open')),
      timeoutMs,
    )

    channel.onopen = () => {
      clearTimeout(timer)
      resolve()
    }
    channel.onerror = (event) => {
      clearTimeout(timer)
      reject(new Error(event.message ?? 'data channel error'))
    }
  })
}

export function waitForMessage(channel: RTCDataChannel, timeoutMs = 15_000): Promise<MessageEvent> {
  return new Promise((resolve, reject) => {
    const timer = setTimeout(() => reject(new Error('timed out waiting for message')), timeoutMs)

    channel.onmessage = (event) => {
      clearTimeout(timer)
      resolve(event)
    }
    channel.onerror = (event) => {
      clearTimeout(timer)
      reject(new Error(event.message ?? 'data channel error'))
    }
  })
}

/** Bound on the `getStats()` read made when a connection wait times out. */
export const ICE_DIAG_STATS_TIMEOUT_MS = 2_000

function iceStateLine(pc: RTCPeerConnection): string {
  return `iceConnectionState=${pc.iceConnectionState} iceGatheringState=${pc.iceGatheringState}`
}

/**
 * One diagnostic line for a connection that did not come up: ICE connection and gathering
 * state, plus the selected candidate pair (`candidate-pair` stat that is nominated and
 * `succeeded`) or, when none is selected, the candidate-pair count per state. Never rejects:
 * a failed or slow `getStats()` (bounded by {@link ICE_DIAG_STATS_TIMEOUT_MS}) is reported
 * as `pairs=unavailable`.
 */
export async function describeIceState(pc: RTCPeerConnection): Promise<string> {
  const head = iceStateLine(pc)
  let timer: ReturnType<typeof setTimeout> | undefined
  try {
    const timeout = new Promise<null>((resolve) => {
      timer = setTimeout(() => resolve(null), ICE_DIAG_STATS_TIMEOUT_MS)
    })
    const report = await Promise.race([pc.getStats(), timeout])
    if (!report) return `${head} pairs=unavailable(stats timeout)`
    const states: Record<string, number> = {}
    let selected: Record<string, unknown> | undefined
    let pairs = 0
    for (const stat of report.values()) {
      const row = stat as Record<string, unknown>
      if (row.type !== 'candidate-pair') continue
      pairs++
      const state = typeof row.state === 'string' ? row.state : '?'
      states[state] = (states[state] ?? 0) + 1
      if (row.nominated === true && row.state === 'succeeded') selected = row
    }
    const stateList = Object.keys(states)
      .sort()
      .map((k) => `${k}:${states[k]}`)
      .join(',')
    if (!selected) return `${head} selectedPair=none pairs=${pairs} states=${stateList}`
    return (
      `${head} selectedPair=${String(selected.localCandidateId)}->${String(selected.remoteCandidateId)}` +
      ` requestsSent=${String(selected.requestsSent)} responsesReceived=${String(selected.responsesReceived)}` +
      ` pairs=${pairs} states=${stateList}`
    )
  } catch (error: unknown) {
    const text = error instanceof Error ? error.message : String(error)
    return `${head} pairs=unavailable(${text})`
  } finally {
    if (timer !== undefined) clearTimeout(timer)
  }
}

export function waitForConnection(pc: RTCPeerConnection, timeoutMs = 20_000): Promise<void> {
  if (pc.connectionState === 'connected') {
    return Promise.resolve()
  }

  return new Promise((resolve, reject) => {
    let settled = false
    const timer = setTimeout(() => {
      // Read the ICE state before rejecting, so a timeout says where ICE stopped.
      const state = pc.connectionState
      void describeIceState(pc).then((ice) => {
        if (settled) return
        settled = true
        reject(new Error(`timed out waiting for connection (state=${state}) ${ice}`))
      })
    }, timeoutMs)

    const check = () => {
      if (settled) return
      const state = pc.connectionState
      if (state === 'connected') {
        settled = true
        clearTimeout(timer)
        resolve()
      } else if (state === 'failed' || state === 'closed') {
        settled = true
        clearTimeout(timer)
        reject(new Error(`connection ${state} ${iceStateLine(pc)}`))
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
