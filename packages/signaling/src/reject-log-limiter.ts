/** Window during which further rejects from one source are suppressed (10 minutes). */
export const REJECT_LOG_WINDOW_MS = 600_000
/** Upper bound for tracked sources; beyond it new sources share one global line per window. */
export const REJECT_LOG_MAX_KEYS = 1024

/** Outcome of {@link RejectLogLimiter.check}. */
export type RejectLogDecision =
  | { action: 'log'; suppressed: number }
  | { action: 'global' }
  | { action: 'skip' }

interface Entry {
  windowStart: number
  suppressed: number
}

/**
 * Logs the first rejection per source key and suppresses the rest for a window, with a bounded
 * key table so a many-source flood grows neither memory nor logs.
 */
export class RejectLogLimiter {
  private readonly entries = new Map<string, Entry>()
  private globalLoggedAt: number | null = null

  constructor(
    private readonly now: () => number = Date.now,
    private readonly windowMs: number = REJECT_LOG_WINDOW_MS,
    private readonly maxKeys: number = REJECT_LOG_MAX_KEYS,
  ) {}

  check(key: string): RejectLogDecision {
    const now = this.now()
    const entry = this.entries.get(key)
    if (entry) {
      if (now - entry.windowStart < this.windowMs) {
        entry.suppressed += 1
        return { action: 'skip' }
      }
      const suppressed = entry.suppressed
      entry.windowStart = now
      entry.suppressed = 0
      return { action: 'log', suppressed }
    }

    if (this.entries.size >= this.maxKeys) {
      for (const [k, e] of this.entries) {
        if (now - e.windowStart >= this.windowMs) {
          this.entries.delete(k)
        }
      }
    }
    if (this.entries.size >= this.maxKeys) {
      if (this.globalLoggedAt === null || now - this.globalLoggedAt >= this.windowMs) {
        this.globalLoggedAt = now
        return { action: 'global' }
      }
      return { action: 'skip' }
    }
    this.entries.set(key, { windowStart: now, suppressed: 0 })
    return { action: 'log', suppressed: 0 }
  }
}

export const REJECT_LOG_LIMIT_REACHED_LINE =
  'signaling: rejected-message log limit reached, suppressing further warnings'
