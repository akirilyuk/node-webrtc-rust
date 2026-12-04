/**
 * Internal: run work that peer input can make fail (data-channel messages, application handlers,
 * TTS requests) so that a synchronous throw or a rejected promise reaches `onError` instead of
 * becoming an unhandled rejection, which stops the Node process by default.
 *
 * Not exported from the package: the library never installs a process-wide handler.
 */

const GUARD_ERROR_TEXT_MAX = 200

function report(onError: (error: unknown) => void, error: unknown): void {
  try {
    onError(error)
  } catch (reportError: unknown) {
    console.error(`[sdk] error reporter failed: ${describeGuardError(reportError)}`)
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

/** `Name: message`, truncated to 200 characters, for metadata-only log lines. */
export function describeGuardError(error: unknown): string {
  const text =
    error instanceof Error ? `${error.name}: ${error.message}` : `NonError: ${String(error)}`
  return text.length > GUARD_ERROR_TEXT_MAX ? `${text.slice(0, GUARD_ERROR_TEXT_MAX)}…` : text
}
