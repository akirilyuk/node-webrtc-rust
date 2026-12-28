import type { SignalingMessage } from './types'

/** Result of {@link validateSignalingMessage}: a message, or a metadata-only rejection reason. */
export type SignalingValidation = { message: SignalingMessage } | { reason: string }

const KNOWN_TYPES = new Set([
  'join',
  'offer',
  'answer',
  'ice-candidate',
  'peer-joined',
  'peer-left',
])

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === 'object' && value !== null && !Array.isArray(value)
}

function isNonEmptyString(value: unknown): value is string {
  return typeof value === 'string' && value.length > 0
}

/** Allowed form of a `peerKey` (internal; shared by the validator and the client). */
export const PEER_KEY_PATTERN = /^[A-Za-z0-9_-]{16,256}$/

/** Required fields per message type: `s` non-empty string, `r` string (empty allowed), `o` object. */
const FIELDS: Record<string, Array<[string, 's' | 'r' | 'o']>> = {
  join: [
    ['room', 'r'],
    ['peerId', 's'],
  ],
  offer: [
    ['room', 'r'],
    ['peerId', 's'],
    ['targetPeerId', 's'],
    ['sdp', 'o'],
  ],
  answer: [
    ['room', 'r'],
    ['peerId', 's'],
    ['targetPeerId', 's'],
    ['sdp', 'o'],
  ],
  'ice-candidate': [
    ['room', 'r'],
    ['peerId', 's'],
    ['targetPeerId', 's'],
    ['candidate', 'o'],
  ],
  'peer-joined': [['peerId', 's']],
  'peer-left': [['peerId', 's']],
}

/**
 * Parses and shape-validates one signaling wire message (server and client side).
 *
 * Rejections carry a reason naming the message type (only when it is a known type) and the
 * failed field. The reason never contains the raw payload. Never throws.
 */
export function validateSignalingMessage(raw: string): SignalingValidation {
  let value: unknown
  try {
    value = JSON.parse(raw)
  } catch {
    return { reason: 'not valid JSON' }
  }
  if (!isRecord(value)) {
    return { reason: 'not a JSON object' }
  }
  if (typeof value.type !== 'string') {
    return { reason: 'missing string type' }
  }
  if (!KNOWN_TYPES.has(value.type)) {
    return { reason: 'unknown type' }
  }
  for (const [field, kind] of FIELDS[value.type]) {
    const v = value[field]
    const ok =
      kind === 's' ? isNonEmptyString(v) : kind === 'r' ? typeof v === 'string' : isRecord(v)
    if (!ok) {
      return { reason: `type=${value.type} invalid field ${field}` }
    }
  }
  if (value.type === 'join' && 'participantKind' in value) {
    // Optional; an unknown value is treated as absent, never a reject (backward compatible).
    if (value.participantKind !== 'browser' && value.participantKind !== 'phone') {
      delete value.participantKind
    }
  }
  if (value.type === 'join' && 'peerKey' in value) {
    // Optional; a value outside 16-256 characters of [A-Za-z0-9_-] is treated as absent, never a reject.
    if (typeof value.peerKey !== 'string' || !PEER_KEY_PATTERN.test(value.peerKey)) {
      delete value.peerKey
    }
  }
  if (value.type === 'join' || value.type === 'peer-joined') {
    // Optional; only `true` is kept, anything else is treated as absent, never a reject.
    if ('resume' in value && value.resume !== true) {
      delete value.resume
    }
  }
  if ('peerKeyVerified' in value) {
    // Only a server announces it, and only as `true`.
    if (value.type !== 'peer-joined' || value.peerKeyVerified !== true) delete value.peerKeyVerified
  }
  if (value.type === 'peer-joined' && 'participantKind' in value) {
    if (value.participantKind !== 'browser' && value.participantKind !== 'phone') {
      delete value.participantKind
    }
  }
  return { message: value as unknown as SignalingMessage }
}

/** Like {@link validateSignalingMessage}, returning `null` for any rejected message. */
export function parseSignalingMessage(raw: string): SignalingMessage | null {
  const result = validateSignalingMessage(raw)
  return 'message' in result ? result.message : null
}
