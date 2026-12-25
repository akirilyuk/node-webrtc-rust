import vendorsCatalog from '../catalog/vendors.json'
import adaptiveVadLimitsCatalog from '../catalog/adaptive-vad-limits.json'
import voiceAgentSettingsCatalog from '../catalog/voice-agent-settings.json'
import azureTtsVoicesCatalog from '../catalog/azure-tts-voices.json'
import googleTtsVoicesCatalog from '../catalog/google-tts-voices.json'

/** SDK `stt.provider` / `tts.provider` id (matches VoiceAgent vendor ids). */
export type VoiceVendorId =
  | 'openai'
  | 'deepgram'
  | 'elevenlabs'
  | 'cartesia'
  | 'fishaudio'
  | 'mistral'
  | 'inworld'
  | 'soniox'
  | 'speechify'
  | 'gradium'
  | 'assemblyai'
  | 'google'
  | 'groq'
  | 'azure'
  | 'aws'
  | 'local-sherpa'
  | 'gemini'
  | 'meta'
  | 'mock'

/** Concrete speech transport a customer can select (`auto` is the SDK-level alias for the catalog default). */
export type VoiceTransport = 'websocket' | 'http'

/** One suggested voice for a vendor whose voice ids are open. */
export interface TtsPresetVoice {
  id: string
  name: string
  /** BCP 47 tag, e.g. `en-US`, `en-GB`, `fr`. */
  language: string
}

export interface VoiceVendorEntry {
  id: VoiceVendorId
  label: string
  stt: boolean
  tts: boolean
  defaultSttModel?: string
  defaultTtsModel?: string
  defaultTtsVoice?: string
  sttModels: string[]
  ttsModels: string[]
  ttsVoices: string[]
  /** Transports the customer may select for STT. Omitted or empty when the model decides. */
  sttTransports?: VoiceTransport[]
  /** Transports the customer may select for TTS. Omitted or empty when the voice or model decides. */
  ttsTransports?: VoiceTransport[]
  /** Transport `auto` resolves to for STT (today's behaviour). Present only when `sttTransports` is non-empty. */
  defaultSttTransport?: VoiceTransport
  /** Transport `auto` resolves to for TTS (today's behaviour). Present only when `ttsTransports` is non-empty. */
  defaultTtsTransport?: VoiceTransport
  /** Per-model voice list; overrides `ttsVoices` for that model. */
  ttsVoicesByModel?: Record<string, string[]>
  /**
   * How voice ids are defined for this vendor.
   * - `listed`: `ttsVoices` / `ttsVoicesByModel` / `ttsVoiceListFile` is the complete documented list.
   * - `open`: voice ids are account or library ids plus customer clones; no closed list exists.
   * - `model`: the voice is selected by the model id.
   */
  ttsVoiceIds?: 'listed' | 'open' | 'model'
  /**
   * Suggested voices for `open` vendors, for a voice picker. Not a validation list: the vendor still
   * accepts any voice id, and nothing rejects ids missing from here.
   */
  ttsPresetVoices?: TtsPresetVoice[]
  /** Relative to `catalog/` — load via {@link azureTtsVoices} / {@link googleTtsVoices}. */
  ttsVoiceListFile?: string
  /** True when the vendor offers a speech-to-speech (realtime voice) model. */
  s2s?: boolean
  s2sModels?: string[]
  defaultS2sModel?: string
  /** Per-model S2S voice list (complete only when `s2sVoiceIds` is `listed`). */
  s2sVoicesByModel?: Record<string, string[]>
  s2sVoiceIds?: 'listed' | 'open'
  defaultS2sVoice?: string
  /** Backend model for vendors that delegate reasoning (OpenAI Live, Meta Muse). */
  defaultS2sDelegateModel?: string
  s2sDocs?: string
  home: string
  sttDocs?: string
  ttsDocs?: string
  modelsDocs?: string
  snapshotDate?: string
}

export interface AzureTtsVoicesCatalog {
  snapshotDate: string
  source: string
  voicesListDoc: string
  voices: string[]
}

export interface GoogleTtsVoicesCatalog {
  snapshotDate: string
  source: string
  voicesListDoc: string
  voices: string[]
}

export interface VendorsCatalogFile {
  vendors: VoiceVendorEntry[]
}

export const vendorsCatalogJson: VendorsCatalogFile = vendorsCatalog as VendorsCatalogFile
export const azureTtsVoicesJson: AzureTtsVoicesCatalog =
  azureTtsVoicesCatalog as AzureTtsVoicesCatalog
export const googleTtsVoicesJson: GoogleTtsVoicesCatalog =
  googleTtsVoicesCatalog as GoogleTtsVoicesCatalog

/** All vendors from `catalog/vendors.json`. */
export const VOICE_VENDORS: readonly VoiceVendorEntry[] = vendorsCatalogJson.vendors

/** Azure TTS ShortNames snapshot (`catalog/azure-tts-voices.json`). */
export const azureTtsVoices: readonly string[] = azureTtsVoicesJson.voices

/** Google TTS voice names snapshot (`catalog/google-tts-voices.json`). */
export const googleTtsVoices: readonly string[] = googleTtsVoicesJson.voices

export function getVendor(id: string): VoiceVendorEntry | undefined {
  return VOICE_VENDORS.find((entry) => entry.id === id)
}

export function allVendorIds(): VoiceVendorId[] {
  return VOICE_VENDORS.map((entry) => entry.id)
}

/** STT-capable providers for customer configuration (excludes `mock`). */
export function customerSttProviderIds(): VoiceVendorId[] {
  return VOICE_VENDORS.filter((entry) => entry.stt && entry.id !== 'mock').map((entry) => entry.id)
}

/** TTS-capable providers for customer configuration (excludes `mock`). */
export function customerTtsProviderIds(): VoiceVendorId[] {
  return VOICE_VENDORS.filter((entry) => entry.tts && entry.id !== 'mock').map((entry) => entry.id)
}

/** Providers that offer a speech-to-speech model, in catalog order. */
export function s2sVendorIds(): VoiceVendorId[] {
  return VOICE_VENDORS.filter((entry) => entry.s2s === true).map((entry) => entry.id)
}

/** S2S models of a vendor (empty when it has none). */
export function s2sModels(vendorId: string): readonly string[] {
  return getVendor(vendorId)?.s2sModels ?? []
}

export function defaultS2sModel(vendorId: string): string | undefined {
  return getVendor(vendorId)?.defaultS2sModel
}

export function defaultS2sVoice(vendorId: string): string | undefined {
  return getVendor(vendorId)?.defaultS2sVoice
}

export function defaultS2sDelegateModel(vendorId: string): string | undefined {
  return getVendor(vendorId)?.defaultS2sDelegateModel
}

export function s2sVoiceIds(vendorId: string): 'listed' | 'open' | undefined {
  return getVendor(vendorId)?.s2sVoiceIds
}

/** Documented S2S voices of one model (empty when the catalog has no list for it). */
export function s2sVoicesForModel(vendorId: string, model: string): readonly string[] {
  return getVendor(vendorId)?.s2sVoicesByModel?.[model] ?? []
}

export function sttModelAllowlist(vendorId: string): readonly string[] {
  const vendor = getVendor(vendorId)
  return vendor?.sttModels ?? []
}

export function ttsModelAllowlist(vendorId: string): readonly string[] {
  const vendor = getVendor(vendorId)
  return vendor?.ttsModels ?? []
}

/** Documented TTS voices for a vendor; `model` selects a per-model list when the vendor has one. */
export function ttsVoiceAllowlist(vendorId: string, model?: string): readonly string[] {
  const vendor = getVendor(vendorId)
  const byModel = model ? vendor?.ttsVoicesByModel?.[model] : undefined
  if (byModel) {
    return byModel
  }
  if (vendorId === 'azure') {
    return azureTtsVoices
  }
  if (vendorId === 'google') {
    return googleTtsVoices
  }
  return vendor?.ttsVoices ?? []
}

/** Suggested voices for a vendor (empty when it lists none). Not a validation list. */
export function ttsPresetVoices(vendorId: string): readonly TtsPresetVoice[] {
  return getVendor(vendorId)?.ttsPresetVoices ?? []
}

/** Selectable STT transports for a vendor (empty when none). */
export function sttTransports(vendorId: string): readonly VoiceTransport[] {
  return getVendor(vendorId)?.sttTransports ?? []
}

/** Selectable TTS transports for a vendor (empty when none). */
export function ttsTransports(vendorId: string): readonly VoiceTransport[] {
  return getVendor(vendorId)?.ttsTransports ?? []
}

/** Transport `auto` resolves to for STT, or `undefined` when the vendor has no selectable STT transport. */
export function defaultSttTransport(vendorId: string): VoiceTransport | undefined {
  return getVendor(vendorId)?.defaultSttTransport
}

/** Transport `auto` resolves to for TTS, or `undefined` when the vendor has no selectable TTS transport. */
export function defaultTtsTransport(vendorId: string): VoiceTransport | undefined {
  return getVendor(vendorId)?.defaultTtsTransport
}

export type VoiceCatalogValidationKind = 'sttModel' | 'ttsModel' | 'ttsVoice'

export interface VoiceCatalogValidationError {
  kind: VoiceCatalogValidationKind | 'ttsPresetVoices'
  vendorId: string
  value: string
  message: string
}

/** Returns `null` when the model/voice is in the published allowlist for that vendor. */
export function validateVoiceCatalogChoice(
  vendorId: string,
  kind: VoiceCatalogValidationKind,
  value: string,
  model?: string,
): VoiceCatalogValidationError | null {
  const vendor = getVendor(vendorId)
  if (!vendor) {
    return {
      kind,
      vendorId,
      value,
      message: `unknown vendor id \`${vendorId}\``,
    }
  }

  let allowlist: readonly string[]
  switch (kind) {
    case 'sttModel':
      if (!vendor.stt) {
        return {
          kind,
          vendorId,
          value,
          message: `vendor \`${vendorId}\` does not support STT`,
        }
      }
      allowlist = sttModelAllowlist(vendorId)
      break
    case 'ttsModel':
      if (!vendor.tts) {
        return {
          kind,
          vendorId,
          value,
          message: `vendor \`${vendorId}\` does not support TTS`,
        }
      }
      allowlist = ttsModelAllowlist(vendorId)
      break
    case 'ttsVoice':
      if (!vendor.tts) {
        return {
          kind,
          vendorId,
          value,
          message: `vendor \`${vendorId}\` does not support TTS`,
        }
      }
      allowlist = ttsVoiceAllowlist(vendorId, model)
      break
  }

  if (allowlist.length === 0) {
    // An empty list means the vendor's `ttsVoiceIds` is `open` (account/library ids) or `model`
    // (voice chosen by the model id); there is no closed list to check against.
    return null
  }

  if (!allowlist.includes(value)) {
    return {
      kind,
      vendorId,
      value,
      message: `unsupported ${kind} \`${value}\` for vendor \`${vendorId}\``,
    }
  }

  return null
}

/**
 * Checks the preset-voice rules for a catalog: presets only on `open` vendors, unique ids, and
 * `defaultTtsVoice` (when set) is one of them. Returns every violation; empty when valid.
 */
export function validateVoiceCatalogPresets(
  vendors: readonly VoiceVendorEntry[] = VOICE_VENDORS,
): VoiceCatalogValidationError[] {
  const errors: VoiceCatalogValidationError[] = []
  for (const vendor of vendors) {
    const presets = vendor.ttsPresetVoices
    if (!presets) continue
    const fail = (value: string, message: string) =>
      errors.push({ kind: 'ttsPresetVoices', vendorId: vendor.id, value, message })
    if (vendor.ttsVoiceIds !== 'open') {
      fail(
        vendor.ttsVoiceIds ?? '',
        `vendor \`${vendor.id}\` has ttsPresetVoices but ttsVoiceIds is not \`open\``,
      )
    }
    const ids = new Set<string>()
    for (const preset of presets) {
      if (ids.has(preset.id)) {
        fail(preset.id, `duplicate preset voice id \`${preset.id}\` for vendor \`${vendor.id}\``)
      }
      ids.add(preset.id)
    }
    if (vendor.defaultTtsVoice !== undefined && !ids.has(vendor.defaultTtsVoice)) {
      fail(
        vendor.defaultTtsVoice,
        `defaultTtsVoice \`${vendor.defaultTtsVoice}\` is not a preset voice of vendor \`${vendor.id}\``,
      )
    }
  }
  return errors
}

export {
  vendorsCatalogJson as loadVendorsCatalog,
  azureTtsVoicesJson as loadAzureTtsVoicesCatalog,
  googleTtsVoicesJson as loadGoogleTtsVoicesCatalog,
}

/** Range of one numeric `vad.adaptive.*` key. */
export interface AdaptiveVadLimit {
  readonly min: number
  readonly max: number
  readonly integer: boolean
}

/**
 * Accepted ranges of the numeric `vad.adaptive.*` keys, from
 * `catalog/adaptive-vad-limits.json`. Mirrors `AdaptiveVadConfig::validate()` in
 * `crates/speech/src/config.rs`; the Rust test `adaptive_vad_limits_match_catalog`
 * fails when either side changes alone. `stuckActiveMs.max` is the `u32` maximum.
 */
export const ADAPTIVE_VAD_LIMITS: {
  readonly noiseMarginDb: AdaptiveVadLimit
  readonly stuckActiveMs: AdaptiveVadLimit
} = adaptiveVadLimitsCatalog.limits

/**
 * The subset of `vad.adaptive` keys that the platform exposes and validates (not the full
 * `AdaptiveVadConfig`), from `catalog/adaptive-vad-limits.json`. A Rust test asserts each
 * one is a serialized field of `AdaptiveVadConfig`, so a Rust rename fails it.
 */
export const ADAPTIVE_VAD_KEYS: readonly string[] = adaptiveVadLimitsCatalog.keys

/** Dotted camelCase path of a `VoiceAgentConfig` setting that the catalog describes. */
export type VoiceAgentSettingPath = keyof (typeof voiceAgentSettingsCatalog)['settings']

/** Value of a catalog setting or preset entry. */
export type VoiceAgentSettingValue = boolean | number | string

/**
 * One engine setting. `min` / `max` appear only where the engine enforces a bound (a
 * `validate()` rule) or as the `u32` range of an integer key. `default: null` means "derived by
 * the engine" (`postUtteranceSilenceMs`, see {@link resolvePostUtteranceSilenceMs}).
 */
export interface VoiceAgentSettingDef {
  readonly type: 'boolean' | 'number' | 'string'
  readonly integer?: boolean
  readonly enum?: readonly string[]
  readonly default: VoiceAgentSettingValue | null
  readonly min?: number
  readonly max?: number
  /** `min` is excluded from the accepted range (the engine requires `value > min`). */
  readonly exclusiveMin?: boolean
  /** `max` is excluded from the accepted range (the engine requires `value < max`). */
  readonly exclusiveMax?: boolean
}

/** Named value sets over the engine defaults. */
export type VoiceAgentPresetName = 'default' | 'voiceAgent' | 'browserWebrtc'

/**
 * Engine facts of the voice-agent settings (config path, type, integer flag, enum, default,
 * enforced bounds), from `catalog/voice-agent-settings.json`. Mirrors `VoiceAgentConfig` in
 * `crates/speech/src/config.rs`; the Rust test `voice_agent_settings_catalog_test` fails when a
 * path, type, integer flag, enum value, default or validated bound differs from the engine.
 */
export const VOICE_AGENT_SETTINGS: Readonly<Record<VoiceAgentSettingPath, VoiceAgentSettingDef>> =
  voiceAgentSettingsCatalog.settings as unknown as Readonly<
    Record<VoiceAgentSettingPath, VoiceAgentSettingDef>
  >

/**
 * One rule across several settings that the engine enforces in `validate()`. `when.anyTrue` makes
 * the rule apply only while one of the listed boolean paths is true; `notEqual` rejects that
 * value at `path`; `gte` requires `path` to be at least the value of another path.
 */
export interface VoiceAgentConstraint {
  readonly id: string
  readonly when?: { readonly anyTrue: readonly VoiceAgentSettingPath[] }
  readonly path: VoiceAgentSettingPath
  readonly notEqual?: number
  readonly gte?: VoiceAgentSettingPath
  readonly message: string
}

/** Cross-field rules of the engine, from `catalog/voice-agent-settings.json`. */
export const VOICE_AGENT_CONSTRAINTS: readonly VoiceAgentConstraint[] =
  voiceAgentSettingsCatalog.constraints as unknown as readonly VoiceAgentConstraint[]

/**
 * The constraints that `values` breaks, with the engine's messages. A path missing from `values`
 * (or `null`) takes its catalog default. Mirrors `SpeakerGateConfig::validate()`; the Rust test
 * `voice_agent_settings_catalog_test` ties each constraint to the engine.
 */
export function checkVoiceAgentConstraints(
  values: Partial<Record<VoiceAgentSettingPath, VoiceAgentSettingValue | null>>,
): { id: string; message: string }[] {
  const valueOf = (path: VoiceAgentSettingPath): VoiceAgentSettingValue | null => {
    const v = values[path]
    return v === undefined || v === null ? VOICE_AGENT_SETTINGS[path].default : v
  }
  const failed: { id: string; message: string }[] = []
  for (const c of VOICE_AGENT_CONSTRAINTS) {
    if (c.when && !c.when.anyTrue.some((p) => valueOf(p) === true)) continue
    const value = valueOf(c.path)
    const broken =
      (c.notEqual !== undefined && value === c.notEqual) ||
      (c.gte !== undefined && Number(value) < Number(valueOf(c.gte)))
    if (broken) failed.push({ id: c.id, message: c.message })
  }
  return failed
}

/** Every path in {@link VOICE_AGENT_SETTINGS}, in catalog order. */
export const VOICE_AGENT_SETTING_PATHS: readonly VoiceAgentSettingPath[] = Object.keys(
  voiceAgentSettingsCatalog.settings,
) as VoiceAgentSettingPath[]

/**
 * Named presets, each a partial map from path to value: `default` (empty: the engine defaults of
 * {@link VOICE_AGENT_SETTINGS}), `voiceAgent` (the recommended agent preset: `gateStt` on, larger
 * `speechPadMs`) and `browserWebrtc` (`voiceAgent` plus the quieter energy threshold and shorter
 * minimum speech that suit browser microphone audio, as in the Sherpa examples).
 */
export const VOICE_AGENT_PRESETS: Readonly<
  Record<
    VoiceAgentPresetName,
    Readonly<Partial<Record<VoiceAgentSettingPath, VoiceAgentSettingValue>>>
  >
> = voiceAgentSettingsCatalog.presets as unknown as Readonly<
  Record<
    VoiceAgentPresetName,
    Readonly<Partial<Record<VoiceAgentSettingPath, VoiceAgentSettingValue>>>
  >
>

const PRESET_CHAIN: Readonly<Record<VoiceAgentPresetName, readonly VoiceAgentPresetName[]>> = {
  default: ['default'],
  voiceAgent: ['voiceAgent', 'default'],
  browserWebrtc: ['browserWebrtc', 'voiceAgent', 'default'],
}

/**
 * The value of `path` under `preset`: the preset's own entry, else `voiceAgent` (for
 * `browserWebrtc`), else `default`, else the setting's engine default (`null` when derived).
 */
export function voiceAgentPresetValue(
  preset: VoiceAgentPresetName,
  path: VoiceAgentSettingPath,
): VoiceAgentSettingValue | null {
  for (const name of PRESET_CHAIN[preset]) {
    const values = VOICE_AGENT_PRESETS[name]
    if (Object.prototype.hasOwnProperty.call(values, path)) {
      return values[path] as VoiceAgentSettingValue
    }
  }
  return VOICE_AGENT_SETTINGS[path].default
}

/** Padding (ms) the engine adds when `postUtteranceSilenceMs` is unset. */
export const POST_UTTERANCE_SILENCE_PAD_MS: number =
  voiceAgentSettingsCatalog.postUtteranceSilencePadMs

/**
 * Trailing outbound silence (ms) after TTS. Mirrors `resolved_post_utterance_silence_ms` in
 * `crates/speech/src/config.rs`: an explicit value wins (`0` stays `0`), else
 * `sttGateHoldMs + minSilenceDurationMs + 250`.
 */
export function resolvePostUtteranceSilenceMs(
  values: { sttGateHoldMs: number; minSilenceDurationMs: number },
  explicit?: number | null,
): number {
  if (explicit !== undefined && explicit !== null) return explicit
  return values.sttGateHoldMs + values.minSilenceDurationMs + POST_UTTERANCE_SILENCE_PAD_MS
}
