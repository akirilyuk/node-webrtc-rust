import { describe, expect, test } from 'vitest'

import { VOICE_AGENT_VAD_PRESET, VoiceAgent } from '../src/voice'
import {
  STT_VENDOR_VALUES,
  TTS_VENDOR_VALUES,
  toJsSttConfig,
  toJsTtsConfig,
} from '../src/voice/VoiceAgent'
import { LIVE_VENDOR_METAS, type LiveVendorId, voiceConfigForVendor } from './voice-vendor-presets'

describe('VoiceAgent vendor config surface', () => {
  test.each(LIVE_VENDOR_METAS.map((m) => [m.id, m.sttProvider, m.ttsProvider] as const))(
    'constructs VoiceAgent for %s (stt=%s tts=%s)',
    (id, sttProvider, ttsProvider) => {
      const cfg = voiceConfigForVendor(id as LiveVendorId)
      const agent = new VoiceAgent({
        ...cfg,
        events: { mode: 'both' },
      })
      expect(agent).toBeDefined()
      expect(cfg.stt.provider).toBe(sttProvider)
      expect(cfg.tts.provider).toBe(ttsProvider)
    },
  )

  test('fishaudio-stt preset gates STT on VAD and barges in on VAD', () => {
    const cfg = voiceConfigForVendor('fishaudio-stt')
    expect(cfg.stt.provider).toBe('fishaudio')
    expect(cfg.stt.model).toBe('transcribe-2-pro')
    expect('vad' in cfg && cfg.vad.gateStt).toBe(true)
    expect('vad' in cfg && cfg.vad.bargeIn.requireSttPartial).toBe(false)
  })

  test('mistral-stt preset gates STT on VAD and keeps the default partial rule', () => {
    const cfg = voiceConfigForVendor('mistral-stt')
    expect(cfg.stt.provider).toBe('mistral')
    expect(cfg.stt.model).toBe('voxtral-mini-transcribe-realtime-3-0')
    expect(cfg.tts.provider).toBe('mistral')
    expect('vad' in cfg && cfg.vad.gateStt).toBe(true)
    expect('vad' in cfg && cfg.vad.bargeIn.requireSttPartial).toBe(
      VOICE_AGENT_VAD_PRESET.bargeIn.requireSttPartial,
    )
  })

  test('mistral TTS and STT configs reach the native config', () => {
    expect(toJsTtsConfig({ provider: 'mistral', model: 'voxtral-mini-tts-3-0' })).toMatchObject({
      provider: 'mistral',
      model: 'voxtral-mini-tts-3-0',
    })
    expect(
      toJsSttConfig({
        provider: 'mistral',
        model: 'voxtral-mini-transcribe-realtime-3',
        language: 'en',
      }),
    ).toMatchObject({
      provider: 'mistral',
      model: 'voxtral-mini-transcribe-realtime-3',
      language: 'en',
    })
  })

  test('mistral rejects a model that is not documented', () => {
    const make = (tts: string, stt: string) =>
      new VoiceAgent({
        stt: { provider: 'mistral', model: stt },
        tts: { provider: 'mistral', model: tts },
      })
    expect(() => make('voxtral-mini-tts-latest', 'voxtral-mini-transcribe-realtime-3-0')).toThrow(
      /unsupported Mistral TTS model/,
    )
    expect(() =>
      make('voxtral-mini-tts-realtime-3-0', 'voxtral-mini-transcribe-realtime-latest'),
    ).toThrow(/unsupported Mistral STT model/)
    expect(() =>
      make('voxtral-mini-tts-realtime-3-0', 'voxtral-mini-transcribe-realtime-3-0'),
    ).not.toThrow()
  })

  test.each(['inworld', 'soniox', 'speechify'] as const)(
    '%s STT config reaches the native config and uses the catalog default model',
    (provider) => {
      expect(toJsSttConfig({ provider, language: 'en' })).toMatchObject({
        provider,
        language: 'en',
        model: undefined,
      })
      expect(STT_VENDOR_VALUES).toContain(provider)
      expect(TTS_VENDOR_VALUES).not.toContain(provider)
    },
  )

  test('gradium TTS config reaches the native config and uses the catalog default model', () => {
    expect(toJsTtsConfig({ provider: 'gradium', voice: 'v1' })).toMatchObject({
      provider: 'gradium',
      voice: 'v1',
      model: undefined,
    })
    expect(TTS_VENDOR_VALUES).toContain('gradium')
    expect(STT_VENDOR_VALUES).not.toContain('gradium')
  })

  test.each([
    ['inworld', 'inworld'],
    ['soniox', 'soniox'],
    ['speechify', 'speechify'],
  ] as const)('%s preset pairs the vendor STT with OpenAI TTS', (id, provider) => {
    const cfg = voiceConfigForVendor(id)
    expect(cfg.stt.provider).toBe(provider)
    expect(cfg.tts.provider).toBe('openai')
  })

  test('gradium preset pairs OpenAI STT with Gradium TTS', () => {
    const cfg = voiceConfigForVendor('gradium')
    expect(cfg.stt.provider).toBe('openai')
    expect(cfg.tts.provider).toBe('gradium')
  })

  test('lists seventeen supported live vendor presets', () => {
    expect(LIVE_VENDOR_METAS).toHaveLength(17)
    expect(LIVE_VENDOR_METAS.map((m) => m.id).sort()).toEqual(
      [
        'assemblyai',
        'aws',
        'azure',
        'cartesia',
        'deepgram',
        'elevenlabs',
        'fishaudio',
        'fishaudio-stt',
        'google',
        'gradium',
        'groq',
        'inworld',
        'mistral',
        'mistral-stt',
        'openai',
        'soniox',
        'speechify',
      ].sort(),
    )
  })
})
