import { describe, expect, it } from 'vitest'

import {
  expectedSpeakerHash,
  selectSpeakerModels,
  SHERPA_SPEAKER_MODELS,
} from './sherpa-model-catalog.mjs'

const RESNET34_CALIBRATED = 'e9848563da86f263117134dfd7ad63c92355b37de492b55e325400c9d9c39012'
const RESNET34_REUPLOADED = 'ce2c5db3fb2c438f1d58de35577c951bc27ea0d41ef74968de4a480a1a59e39b'

describe('selectSpeakerModels', () => {
  it('skips optional resnet34 by default and keeps the others', () => {
    const ids = selectSpeakerModels(SHERPA_SPEAKER_MODELS, ['']).map((m) => m.id)
    expect(ids).toEqual(['3dspeaker-campplus-en', 'nemo-titanet-small-en'])
  })

  it('includes resnet34 when its id is requested', () => {
    const ids = selectSpeakerModels(SHERPA_SPEAKER_MODELS, [' wespeaker-resnet34-lm-en ']).map(
      (m) => m.id,
    )
    expect(ids).toContain('wespeaker-resnet34-lm-en')
  })
})

describe('expectedSpeakerHash', () => {
  const resnet34 = SHERPA_SPEAKER_MODELS.find((m) => m.id === 'wespeaker-resnet34-lm-en')

  it('pins the calibrated resnet34 file in the catalog', () => {
    expect(resnet34.sha256).toBe(RESNET34_CALIBRATED)
  })

  it('prefers the catalog hash over the release checksum.txt', () => {
    const sums = new Map([[resnet34.file, RESNET34_REUPLOADED]])
    expect(expectedSpeakerHash(resnet34, sums)).toEqual({
      expected: RESNET34_CALIBRATED,
      source: 'catalog',
    })
  })

  it('falls back to the release checksum.txt for unpinned entries', () => {
    const entry = { file: 'nemo_en_titanet_small.onnx' }
    const sums = new Map([[entry.file, 'abc']])
    expect(expectedSpeakerHash(entry, sums)).toEqual({
      expected: 'abc',
      source: 'release checksum.txt',
    })
  })

  it('returns undefined when neither the catalog nor checksum.txt has a hash', () => {
    expect(expectedSpeakerHash({ file: 'x.onnx' }, new Map())).toBeUndefined()
  })
})
