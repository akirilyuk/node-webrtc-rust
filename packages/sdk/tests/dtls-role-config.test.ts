/**
 * `RTCConfiguration.dtlsRole` is validated at the SDK and NAPI boundaries: an unknown value is
 * rejected with a typed error, never mapped to `auto` silently.
 */
import { describe, expect, it } from 'vitest'

import { DtlsRoleChangeError, InvalidDtlsRoleError, RTCPeerConnection } from '../src'

describe('RTCConfiguration.dtlsRole', () => {
  it.each(['auto', 'client', 'server'] as const)('accepts %s', async (dtlsRole) => {
    const pc = new RTCPeerConnection({ dtlsRole })
    await pc.close()
  })

  it.each(['active', 'passive', 'Client', ''])('rejects %j with InvalidDtlsRoleError', (bad) => {
    let err: unknown
    try {
      new RTCPeerConnection({ dtlsRole: bad as 'auto' })
    } catch (e) {
      err = e
    }
    expect(err).toBeInstanceOf(InvalidDtlsRoleError)
    expect((err as InvalidDtlsRoleError).code).toBe('ERR_INVALID_DTLS_ROLE')
  })

  it('setConfiguration rejects an unknown dtlsRole', async () => {
    const pc = new RTCPeerConnection()
    await expect(pc.setConfiguration({ dtlsRole: 'nope' as 'auto' })).rejects.toBeInstanceOf(
      InvalidDtlsRoleError,
    )
    await pc.close()
  })

  it('the native binding rejects an unknown dtlsRole with InvalidArg', async () => {
    const { JsPeerConnection } = (await import('@node-webrtc-rust/bindings')) as {
      JsPeerConnection: new (config?: { dtlsRole?: string }) => unknown
    }
    expect(() => new JsPeerConnection({ dtlsRole: 'active' })).toThrow(/InvalidDtlsRole/)
  })

  it('setConfiguration rejects a changed dtlsRole and keeps the creation role when omitted', async () => {
    const pc = new RTCPeerConnection({ dtlsRole: 'client' })
    const err = await pc.setConfiguration({ dtlsRole: 'server' }).catch((e: unknown) => e)
    expect(err).toBeInstanceOf(DtlsRoleChangeError)
    expect((err as DtlsRoleChangeError).code).toBe('ERR_DTLS_ROLE_CHANGE')
    await pc.setConfiguration({ dtlsRole: 'client' })
    await pc.setConfiguration({ iceServers: [] })
    await pc.close()
  })

  it('the native binding rejects a changed dtlsRole on setConfiguration', async () => {
    const { JsPeerConnection } = (await import('@node-webrtc-rust/bindings')) as {
      JsPeerConnection: new (config?: { dtlsRole?: string }) => {
        setConfiguration(config: { dtlsRole?: string }): Promise<void>
        close(): Promise<void>
      }
    }
    const pc = new JsPeerConnection({ dtlsRole: 'server' })
    await expect(pc.setConfiguration({ dtlsRole: 'client' })).rejects.toThrow(/DtlsRoleChange/)
    await pc.setConfiguration({})
    await pc.close()
  })
})
