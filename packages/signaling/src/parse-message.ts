import type { SignalingMessage } from './types'

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === 'object' && value !== null && !Array.isArray(value)
}

function isNonEmptyString(value: unknown): value is string {
  return typeof value === 'string' && value.length > 0
}

/**
 * Parses and shape-validates one signaling wire message (server and client side).
 *
 * Returns `null` for anything that is not valid JSON, not a plain object with a known string
 * `type`, or lacks the fields the handlers dereference. Never throws.
 */
export function parseSignalingMessage(raw: string): SignalingMessage | null {
  let value: unknown
  try {
    value = JSON.parse(raw)
  } catch {
    return null
  }
  if (!isRecord(value) || typeof value.type !== 'string') {
    return null
  }

  switch (value.type) {
    case 'join':
      if (isNonEmptyString(value.peerId) && typeof value.room === 'string') {
        return value as SignalingMessage
      }
      return null
    case 'offer':
    case 'answer':
      if (
        typeof value.room === 'string' &&
        isNonEmptyString(value.peerId) &&
        isNonEmptyString(value.targetPeerId) &&
        isRecord(value.sdp)
      ) {
        return value as SignalingMessage
      }
      return null
    case 'ice-candidate':
      if (
        typeof value.room === 'string' &&
        isNonEmptyString(value.peerId) &&
        isNonEmptyString(value.targetPeerId) &&
        isRecord(value.candidate)
      ) {
        return value as SignalingMessage
      }
      return null
    case 'peer-joined':
    case 'peer-left':
      if (isNonEmptyString(value.peerId)) {
        return value as SignalingMessage
      }
      return null
    default:
      return null
  }
}
