const REDACTED = '<redacted>'
const MAX_LENGTH = 500
const MIN_SECRET_LENGTH = 6

/**
 * Internal. Removes secrets from error text before it is logged or sent to a client: every exact
 * occurrence of each secret of 6 or more characters, then the values of `Bearer <value>`,
 * `sk-<value>` and the query parameters `key`, `api_key`, `apikey`, `token` and `access_token`.
 * Redaction runs before the text is cut to 500 characters, so a secret that spans the cut cannot
 * leave a prefix behind.
 */
export function redactSecrets(text: string, secrets: Array<string | undefined>): string {
  let out = text
  for (const secret of secrets) {
    if (secret === undefined || secret.length < MIN_SECRET_LENGTH) continue
    out = out.split(secret).join(REDACTED)
  }
  out = out
    .replace(/(Bearer\s+)[^\s"',;&]+/gi, `$1${REDACTED}`)
    .replace(/\bsk-[A-Za-z0-9_-]+/g, REDACTED)
    .replace(/([?&](?:key|api_key|apikey|token|access_token)=)[^&\s"',;]*/gi, `$1${REDACTED}`)
  return out.length > MAX_LENGTH ? out.slice(0, MAX_LENGTH) : out
}
