/**
 * Internal: run work that peer input can make fail (signaling, SDP, ICE, data-channel messages,
 * application handlers) so that a synchronous throw or a rejected promise reaches `onError`
 * instead of becoming an unhandled rejection, which stops the Node process by default.
 *
 * Not exported from the package: the library never installs a process-wide handler.
 */

/** Longest error text kept in a log line. */
export const GUARD_ERROR_TEXT_MAX = 200

/** Longest peer id kept in a log line. */
export const GUARD_PEER_ID_MAX = 64

function report(onError: (error: unknown) => void, error: unknown): void {
  try {
    onError(error)
  } catch (reportError: unknown) {
    console.error(`[helpers] error reporter failed: ${describeError(reportError)}`)
  }
}

/**
 * Calls `fn`. A synchronous throw, or a rejection of the promise it returns, goes to `onError`.
 * The call itself stays synchronous, so message order is unchanged.
 */
export function guardCall(fn: () => unknown, onError: (error: unknown) => void): void {
  let result: unknown
  try {
    result = fn()
  } catch (error: unknown) {
    report(onError, error)
    return
  }
  if (result !== null && typeof result === 'object' && 'then' in result) {
    const thenable = result as PromiseLike<unknown>
    if (typeof thenable.then === 'function') {
      thenable.then(undefined, (error: unknown) => report(onError, error))
    }
  }
}

/** Attaches `onError` as the rejection handler of `promise`. */
export function guard(promise: PromiseLike<unknown>, onError: (error: unknown) => void): void {
  guardCall(() => promise, onError)
}

/** `Name: message`, truncated, for metadata-only log lines. */
export function describeError(error: unknown): string {
  const text =
    error instanceof Error ? `${error.name}: ${error.message}` : `NonError: ${String(error)}`
  return truncate(text, GUARD_ERROR_TEXT_MAX)
}

/** Truncates `value` to `max` characters (marks the cut with `…`). */
export function truncate(value: string, max: number): string {
  return value.length > max ? `${value.slice(0, max)}…` : value
}

// CI canary (small-runner tmpfs measurement); this PR is never merged.
