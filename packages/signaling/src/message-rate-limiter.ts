/** Default per-connection burst: ICE trickle can send dozens of candidates at once. */
export const SIGNALING_RATE_BURST = 200
/** Default per-connection refill rate, in messages per second. */
export const SIGNALING_RATE_PER_SEC = 50

/** Token bucket: holds up to `burst` tokens, refilled at `perSecond`; one token per message. */
export class MessageRateLimiter {
  private tokens: number
  private last: number

  constructor(
    private readonly burst: number = SIGNALING_RATE_BURST,
    private readonly perSecond: number = SIGNALING_RATE_PER_SEC,
    private readonly now: () => number = Date.now,
  ) {
    this.tokens = burst
    this.last = now()
  }

  /** Takes one token; returns `false` when the bucket is empty. */
  take(): boolean {
    const t = this.now()
    const elapsed = Math.max(0, t - this.last)
    this.last = t
    this.tokens = Math.min(this.burst, this.tokens + (elapsed / 1000) * this.perSecond)
    if (this.tokens < 1) return false
    this.tokens -= 1
    return true
  }
}
