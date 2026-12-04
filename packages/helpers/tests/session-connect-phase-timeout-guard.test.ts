/**
 * Pins the production call sites of the answer / connect bounds in `VoiceAgentSessionHost`.
 * The real offer path needs the native binding (unit tests stay native-free), so
 * `session-connect-phase-timeout.test.ts` arms the answer timer the way the offer path does.
 * This guard fails when the offer path, the session literal or the connection-state handler
 * stops doing that itself. Matching ignores whitespace so it survives formatting.
 *
 * `CONNECT_PHASE_GUARD_SRC=<path>` points the guard at another copy of the source (mutation proofs).
 */
import { readFileSync } from 'node:fs'
import { resolve } from 'node:path'
import { describe, expect, it } from 'vitest'

const SRC_PATH =
  process.env.CONNECT_PHASE_GUARD_SRC ?? resolve(__dirname, '../src/voice-agent-session-host.ts')

const SEND_OFFER = 'this.signaling.sendOffer('
const ARM_ANSWER = 'this.armAnswerTimer(peerId, session)'
const REOFFER_PROP = /reoffer:\s*hooks\.reoffer\s*===\s*true/
const SESSION_LITERAL = /const session: ClientSession = \{([\s\S]*?)\n {4}\}/
const STATE_HANDLER = 'pc.onconnectionstatechange = () => {'
const CLEAR_PHASE = 'this.clearConnectPhaseTimers(session)'

/** Missing call sites, one message per problem; empty when the source is pinned. */
function connectPhaseCallSiteProblems(source: string): string[] {
  const problems: string[] = []
  const lines = source.split('\n')

  // (a) every offer sent arms the answer timer within the next 3 lines
  const offerLines = lines.flatMap((line, i) => (line.includes(SEND_OFFER) ? [i] : []))
  if (offerLines.length === 0) {
    problems.push(`(a) no \`${SEND_OFFER}\` found in voice-agent-session-host.ts`)
  }
  for (const i of offerLines) {
    const next = lines.slice(i + 1, i + 4).join('\n')
    if (!next.includes(ARM_ANSWER)) {
      problems.push(
        `(a) \`${SEND_OFFER}\` at line ${i + 1} is not followed within 3 lines by \`${ARM_ANSWER}\``,
      )
    }
  }

  // (b) the session literal records whether it is a replacement after transport loss
  const literal = SESSION_LITERAL.exec(source)?.[1]
  if (literal === undefined) {
    problems.push('(b) session literal `const session: ClientSession = {` not found')
  } else if (!REOFFER_PROP.test(literal)) {
    problems.push('(b) session literal is missing `reoffer: hooks.reoffer === true`')
  }

  // (c) the connection-state handler clears the phase timers before its first `else if`
  const start = source.indexOf(STATE_HANDLER)
  if (start < 0) {
    problems.push(`(c) \`${STATE_HANDLER}\` not found`)
  } else {
    const body = source.slice(start)
    const firstElseIf = body.indexOf('} else if')
    const head = firstElseIf < 0 ? body : body.slice(0, firstElseIf)
    if (!head.includes(CLEAR_PHASE)) {
      problems.push(
        `(c) \`${STATE_HANDLER}\` does not call \`${CLEAR_PHASE}\` before its first \`else if\``,
      )
    }
  }
  return problems
}

describe('answer / connect bound call sites stay wired', () => {
  const source = readFileSync(SRC_PATH, 'utf8')

  it('voice-agent-session-host.ts arms and clears the connect-phase timers', () => {
    expect(connectPhaseCallSiteProblems(source)).toEqual([])
  })

  it.each([
    ['(a)', (s: string) => s.replace(new RegExp(`\\n\\s*${escape(ARM_ANSWER)}`, 'g'), '')],
    ['(b)', (s: string) => s.replace(REOFFER_PROP, 'reoffer: false')],
    ['(c)', (s: string) => s.replace(new RegExp(`\\n\\s*${escape(CLEAR_PHASE)}`, 'g'), '')],
  ])('%s is reported when its call site is removed', (id, mutate) => {
    const mutated = mutate(source)
    expect(mutated).not.toBe(source)
    const problems = connectPhaseCallSiteProblems(mutated)
    expect(problems.some((p) => p.startsWith(id))).toBe(true)
  })
})

function escape(text: string): string {
  return text.replace(/[.*+?^${}()|[\]\\]/g, '\\$&')
}
