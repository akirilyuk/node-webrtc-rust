import {
  assertSdpHasIceCredentials,
  describeSdpIce,
  type SdpIceKind,
  type SdpIceMeta,
} from './sdp-ice-guard'

import type { RTCSessionDescription } from './RTCSessionDescription'
import type { RTCOfferOptions } from './types'

/**
 * The local **answer** has no `a=ice-ufrag` / `a=ice-pwd` after gathering. An answerer cannot
 * restart ICE (only the offerer can), so there is no retry: the caller must reject the call or
 * ask the remote for a new offer.
 */
export class AnswerIceCredentialsMissingError extends Error {
  readonly code = 'ERR_ANSWER_ICE_CREDENTIALS_MISSING' as const
  readonly sdpLen: number

  constructor(meta: SdpIceMeta) {
    super(
      `local answer SDP missing ICE credentials after gathering (sdp_len=${meta.sdpLen}); an answerer cannot restart ICE`,
    )
    this.name = 'AnswerIceCredentialsMissingError'
    this.sdpLen = meta.sdpLen
  }
}

/** Max ICE-restart retries after gather when local SDP lacks credentials. */
export const LOCAL_DESCRIPTION_ICE_MAX_RETRIES = 2

export type LocalDescriptionIceRetryDeps = {
  createOffer: (options?: RTCOfferOptions) => Promise<RTCSessionDescription>
  createAnswer: () => Promise<RTCSessionDescription>
  setLocalDescription: (desc: RTCSessionDescription) => Promise<void>
  /** Native gather + refresh localDescription only (no ICE guard recursion). */
  gatherAndRefreshLocalDescription: () => Promise<void>
  restartIce: () => Promise<void>
  getLocalDescription: () => RTCSessionDescription | null
}

export type LocalDescriptionIceRetryOptions = {
  maxRetries?: number
  onRetry?: (attempt: number, meta: SdpIceMeta) => void
}

/**
 * Ensures {@link getLocalDescription} includes `a=ice-ufrag` and `a=ice-pwd`.
 * Retries an **offer** with ICE restart when credentials are missing after gathering. A local
 * **answer** without credentials throws {@link AnswerIceCredentialsMissingError} at once.
 */
export async function ensureLocalDescriptionHasIceCredentials(
  deps: LocalDescriptionIceRetryDeps,
  options?: LocalDescriptionIceRetryOptions,
): Promise<void> {
  const maxRetries = options?.maxRetries ?? LOCAL_DESCRIPTION_ICE_MAX_RETRIES

  for (let attempt = 0; attempt <= maxRetries; attempt++) {
    const local = deps.getLocalDescription()
    const kind = local?.type
    if (kind !== 'offer' && kind !== 'answer') {
      throw new Error('local description missing or invalid type before ICE validation (sdp_len=0)')
    }

    const meta = describeSdpIce(local?.sdp, kind as SdpIceKind)
    if (meta.hasIceUfrag && meta.hasIcePwd) {
      return
    }

    if (kind === 'answer') {
      throw new AnswerIceCredentialsMissingError(meta)
    }

    if (attempt >= maxRetries) {
      assertSdpHasIceCredentials(local?.sdp, kind as SdpIceKind)
      return
    }

    options?.onRetry?.(attempt + 1, meta)

    const offer = await deps.createOffer({ iceRestart: true })
    await deps.setLocalDescription(offer)
    await deps.gatherAndRefreshLocalDescription()
  }
}
