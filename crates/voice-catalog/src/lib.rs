//! Vendor STT/TTS model and voice allowlists embedded from `@node-webrtc-rust/voice-catalog` JSON.
//!
//! No HTTP, no speech crate — parse once at first use via `include_str!` on the npm package catalog files.

use std::collections::HashMap;
use std::sync::OnceLock;

use serde::Deserialize;

const VENDORS_JSON: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../packages/voice-catalog/catalog/vendors.json"
));
const AZURE_TTS_VOICES_JSON: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../packages/voice-catalog/catalog/azure-tts-voices.json"
));
const GOOGLE_TTS_VOICES_JSON: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../packages/voice-catalog/catalog/google-tts-voices.json"
));

#[derive(Debug, Deserialize)]
struct VendorsFile {
    vendors: Vec<VendorEntryRaw>,
}

#[derive(Debug, Deserialize)]
struct AzureVoicesFile {
    voices: Vec<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct VendorEntryRaw {
    #[serde(default)]
    tts_voices_by_model: HashMap<String, Vec<String>>,
    #[serde(default)]
    tts_voice_ids: Option<String>,
    #[serde(default)]
    tts_preset_voices: Vec<TtsPresetVoiceRaw>,
    id: String,
    label: String,
    stt: bool,
    tts: bool,
    default_stt_model: Option<String>,
    default_tts_model: Option<String>,
    default_tts_voice: Option<String>,
    stt_models: Vec<String>,
    tts_models: Vec<String>,
    tts_voices: Vec<String>,
    #[serde(default)]
    stt_transports: Vec<String>,
    #[serde(default)]
    tts_transports: Vec<String>,
    default_stt_transport: Option<String>,
    default_tts_transport: Option<String>,
    home: Option<String>,
    stt_docs: Option<String>,
    tts_docs: Option<String>,
    models_docs: Option<String>,
    #[serde(default)]
    s2s: bool,
    #[serde(default)]
    s2s_models: Vec<String>,
    default_s2s_model: Option<String>,
    #[serde(default)]
    s2s_voices_by_model: HashMap<String, Vec<String>>,
    s2s_voice_ids: Option<String>,
    default_s2s_voice: Option<String>,
    default_s2s_delegate_model: Option<String>,
    s2s_docs: Option<String>,
}

#[derive(Debug, Deserialize)]
struct TtsPresetVoiceRaw {
    id: String,
    name: String,
    language: String,
}

/// A suggested voice for a vendor with `open` voice ids. Not a validation list.
#[derive(Debug)]
pub struct TtsPresetVoice {
    pub id: &'static str,
    pub name: &'static str,
    /// BCP 47 tag, e.g. `en-US`.
    pub language: &'static str,
}

/// One vendor row from `vendors.json` (string fields are leaked for `'static` lifetimes).
#[derive(Debug)]
pub struct VendorEntry {
    pub id: &'static str,
    pub label: &'static str,
    pub stt: bool,
    pub tts: bool,
    pub default_stt_model: Option<&'static str>,
    pub default_tts_model: Option<&'static str>,
    pub default_tts_voice: Option<&'static str>,
    pub home: Option<&'static str>,
    pub stt_docs: Option<&'static str>,
    pub tts_docs: Option<&'static str>,
    pub models_docs: Option<&'static str>,
    /// True when the vendor offers a speech-to-speech (realtime voice) model.
    pub s2s: bool,
    pub default_s2s_model: Option<&'static str>,
    pub default_s2s_voice: Option<&'static str>,
    pub default_s2s_delegate_model: Option<&'static str>,
    pub s2s_docs: Option<&'static str>,
    pub default_stt_transport: Option<&'static str>,
    pub default_tts_transport: Option<&'static str>,
    stt_transports: &'static [&'static str],
    tts_transports: &'static [&'static str],
    stt_models: &'static [&'static str],
    tts_models: &'static [&'static str],
    tts_voices: &'static [&'static str],
    tts_voices_by_model: HashMap<&'static str, &'static [&'static str]>,
    tts_voice_ids: Option<&'static str>,
    tts_preset_voices: &'static [TtsPresetVoice],
    s2s_models: &'static [&'static str],
    s2s_voices_by_model: HashMap<&'static str, &'static [&'static str]>,
    s2s_voice_ids: Option<&'static str>,
}

impl VendorEntry {
    pub fn s2s_models(&self) -> &'static [&'static str] {
        self.s2s_models
    }

    /// Voices documented for one S2S model, when the catalog has a per-model list.
    pub fn s2s_voices_by_model(&self, model: &str) -> Option<&'static [&'static str]> {
        self.s2s_voices_by_model.get(model).copied()
    }

    /// How S2S voice ids are described by the vendor (`listed`, `open`).
    pub fn s2s_voice_ids(&self) -> Option<&'static str> {
        self.s2s_voice_ids
    }

    pub fn stt_models(&self) -> &'static [&'static str] {
        self.stt_models
    }

    pub fn tts_models(&self) -> &'static [&'static str] {
        self.tts_models
    }

    pub fn tts_voices(&self) -> &'static [&'static str] {
        self.tts_voices
    }

    /// Transports the customer may pick for STT (`websocket` / `http`). Empty when the model decides.
    pub fn stt_transports(&self) -> &'static [&'static str] {
        self.stt_transports
    }

    /// Transports the customer may pick for TTS (`websocket` / `http`). Empty when the voice or model decides.
    pub fn tts_transports(&self) -> &'static [&'static str] {
        self.tts_transports
    }

    /// Voices documented for one TTS model, when the catalog has a per-model list.
    pub fn tts_voices_by_model(&self, model: &str) -> Option<&'static [&'static str]> {
        self.tts_voices_by_model.get(model).copied()
    }

    /// How voice ids are described by the vendor (`listed`, `model`, `open`).
    pub fn tts_voice_ids(&self) -> Option<&'static str> {
        self.tts_voice_ids
    }

    /// Suggested voices for a voice picker (empty when none). Not a validation list.
    pub fn tts_preset_voices(&self) -> &'static [TtsPresetVoice] {
        self.tts_preset_voices
    }
}

struct Catalog {
    vendors: Vec<VendorEntry>,
    by_id: HashMap<&'static str, usize>,
    azure_tts_voices: &'static [&'static str],
    google_tts_voices: &'static [&'static str],
}

static CATALOG: OnceLock<&'static Catalog> = OnceLock::new();

fn leak_str(s: String) -> &'static str {
    Box::leak(s.into_boxed_str())
}

fn leak_str_slice(strings: &[String]) -> &'static [&'static str] {
    let leaked: Vec<&'static str> = strings.iter().map(|s| leak_str(s.clone())).collect();
    Box::leak(leaked.into_boxed_slice())
}

fn catalog() -> &'static Catalog {
    CATALOG.get_or_init(|| {
        let vendors_file: VendorsFile =
            serde_json::from_str(VENDORS_JSON).expect("vendors.json must parse");
        let azure_file: AzureVoicesFile =
            serde_json::from_str(AZURE_TTS_VOICES_JSON).expect("azure-tts-voices.json must parse");
        let azure_tts_voices = leak_str_slice(&azure_file.voices);
        let google_file: AzureVoicesFile = serde_json::from_str(GOOGLE_TTS_VOICES_JSON)
            .expect("google-tts-voices.json must parse");
        let google_tts_voices = leak_str_slice(&google_file.voices);

        let mut vendors = Vec::with_capacity(vendors_file.vendors.len());
        let mut by_id = HashMap::new();

        for raw in vendors_file.vendors {
            let id = leak_str(raw.id);
            let entry = VendorEntry {
                id,
                label: leak_str(raw.label),
                stt: raw.stt,
                tts: raw.tts,
                default_stt_model: raw.default_stt_model.map(leak_str),
                default_tts_model: raw.default_tts_model.map(leak_str),
                default_tts_voice: raw.default_tts_voice.map(leak_str),
                home: raw.home.map(leak_str),
                stt_docs: raw.stt_docs.map(leak_str),
                tts_docs: raw.tts_docs.map(leak_str),
                models_docs: raw.models_docs.map(leak_str),
                s2s: raw.s2s,
                default_s2s_model: raw.default_s2s_model.map(leak_str),
                default_s2s_voice: raw.default_s2s_voice.map(leak_str),
                default_s2s_delegate_model: raw.default_s2s_delegate_model.map(leak_str),
                s2s_docs: raw.s2s_docs.map(leak_str),
                s2s_models: leak_str_slice(&raw.s2s_models),
                s2s_voices_by_model: raw
                    .s2s_voices_by_model
                    .iter()
                    .map(|(model, voices)| (leak_str(model.clone()), leak_str_slice(voices)))
                    .collect(),
                s2s_voice_ids: raw.s2s_voice_ids.map(leak_str),
                default_stt_transport: raw.default_stt_transport.map(leak_str),
                default_tts_transport: raw.default_tts_transport.map(leak_str),
                stt_transports: leak_str_slice(&raw.stt_transports),
                tts_transports: leak_str_slice(&raw.tts_transports),
                stt_models: leak_str_slice(&raw.stt_models),
                tts_models: leak_str_slice(&raw.tts_models),
                tts_voices: leak_str_slice(&raw.tts_voices),
                tts_voices_by_model: raw
                    .tts_voices_by_model
                    .iter()
                    .map(|(model, voices)| (leak_str(model.clone()), leak_str_slice(voices)))
                    .collect(),
                tts_voice_ids: raw.tts_voice_ids.map(leak_str),
                tts_preset_voices: Box::leak(
                    raw.tts_preset_voices
                        .into_iter()
                        .map(|p| TtsPresetVoice {
                            id: leak_str(p.id),
                            name: leak_str(p.name),
                            language: leak_str(p.language),
                        })
                        .collect::<Vec<_>>()
                        .into_boxed_slice(),
                ),
            };
            by_id.insert(id, vendors.len());
            vendors.push(entry);
        }

        Box::leak(Box::new(Catalog {
            vendors,
            by_id,
            azure_tts_voices,
            google_tts_voices,
        }))
    })
}

/// Lookup vendor by catalog `id` (e.g. `"openai"`, `"groq"`).
pub fn vendor(id: &str) -> Option<&'static VendorEntry> {
    let c = catalog();
    c.by_id.get(id).map(|&i| &c.vendors[i])
}

/// Azure TTS ShortNames from `azure-tts-voices.json` (not duplicated in `vendors.json`).
pub fn azure_tts_voices() -> &'static [&'static str] {
    catalog().azure_tts_voices
}

/// Google Cloud TTS voice names from `google-tts-voices.json` (not duplicated in `vendors.json`).
pub fn google_tts_voices() -> &'static [&'static str] {
    catalog().google_tts_voices
}

/// Voices valid for `vendor_id` and `model`: the per-model list when the catalog has one,
/// else the azure/google snapshot, else the vendor list. `None` for an unknown vendor.
pub fn tts_voices_for_model(
    vendor_id: &str,
    model: Option<&str>,
) -> Option<&'static [&'static str]> {
    let v = vendor(vendor_id)?;
    if let Some(list) = model.and_then(|m| v.tts_voices_by_model(m)) {
        return Some(list);
    }
    match vendor_id {
        "azure" => Some(azure_tts_voices()),
        "google" => Some(google_tts_voices()),
        _ => Some(v.tts_voices()),
    }
}

pub fn tts_voice_ids(vendor_id: &str) -> Option<&'static str> {
    vendor(vendor_id).and_then(|v| v.tts_voice_ids())
}

/// Suggested voices for `vendor_id` (empty when none, or the vendor is unknown).
pub fn tts_preset_voices(vendor_id: &str) -> &'static [TtsPresetVoice] {
    vendor(vendor_id)
        .map(|v| v.tts_preset_voices())
        .unwrap_or(&[])
}

pub fn stt_models(vendor_id: &str) -> Option<&'static [&'static str]> {
    vendor(vendor_id).map(|v| v.stt_models())
}

pub fn tts_models(vendor_id: &str) -> Option<&'static [&'static str]> {
    vendor(vendor_id).map(|v| v.tts_models())
}

pub fn tts_voices(vendor_id: &str) -> Option<&'static [&'static str]> {
    vendor(vendor_id).map(|v| v.tts_voices())
}

pub fn default_stt_model(vendor_id: &str) -> Option<&'static str> {
    vendor(vendor_id).and_then(|v| v.default_stt_model)
}

pub fn default_tts_model(vendor_id: &str) -> Option<&'static str> {
    vendor(vendor_id).and_then(|v| v.default_tts_model)
}

pub fn default_tts_voice(vendor_id: &str) -> Option<&'static str> {
    vendor(vendor_id).and_then(|v| v.default_tts_voice)
}

/// Selectable STT transports for a vendor (empty when none, or the vendor is unknown).
pub fn stt_transports(vendor_id: &str) -> &'static [&'static str] {
    vendor(vendor_id).map(|v| v.stt_transports()).unwrap_or(&[])
}

/// Selectable TTS transports for a vendor (empty when none, or the vendor is unknown).
pub fn tts_transports(vendor_id: &str) -> &'static [&'static str] {
    vendor(vendor_id).map(|v| v.tts_transports()).unwrap_or(&[])
}

/// Transport used by `auto` for STT (today's behaviour). `None` when the vendor has no selectable STT transport.
pub fn default_stt_transport(vendor_id: &str) -> Option<&'static str> {
    vendor(vendor_id).and_then(|v| v.default_stt_transport)
}

/// Transport used by `auto` for TTS (today's behaviour). `None` when the vendor has no selectable TTS transport.
pub fn default_tts_transport(vendor_id: &str) -> Option<&'static str> {
    vendor(vendor_id).and_then(|v| v.default_tts_transport)
}

/// S2S models for `vendor_id` (empty when the vendor has none, or is unknown).
pub fn s2s_models(vendor_id: &str) -> &'static [&'static str] {
    vendor(vendor_id).map(|v| v.s2s_models()).unwrap_or(&[])
}

pub fn default_s2s_model(vendor_id: &str) -> Option<&'static str> {
    vendor(vendor_id).and_then(|v| v.default_s2s_model)
}

pub fn default_s2s_voice(vendor_id: &str) -> Option<&'static str> {
    vendor(vendor_id).and_then(|v| v.default_s2s_voice)
}

pub fn default_s2s_delegate_model(vendor_id: &str) -> Option<&'static str> {
    vendor(vendor_id).and_then(|v| v.default_s2s_delegate_model)
}

/// How S2S voice ids are defined (`listed` / `open`); `None` when the vendor has no S2S model.
pub fn s2s_voice_ids(vendor_id: &str) -> Option<&'static str> {
    vendor(vendor_id).and_then(|v| v.s2s_voice_ids())
}

/// Voices documented for one S2S model (`None` when the catalog has no list for it).
pub fn s2s_voices_for_model(vendor_id: &str, model: &str) -> Option<&'static [&'static str]> {
    vendor(vendor_id).and_then(|v| v.s2s_voices_by_model(model))
}

/// Catalog ids of every vendor that offers an S2S model, in catalog order.
pub fn s2s_vendor_ids() -> Vec<&'static str> {
    catalog()
        .vendors
        .iter()
        .filter(|v| v.s2s)
        .map(|v| v.id)
        .collect()
}

pub fn stt_docs_url(vendor_id: &str) -> Option<&'static str> {
    vendor(vendor_id).and_then(|v| v.stt_docs)
}

pub fn tts_docs_url(vendor_id: &str) -> Option<&'static str> {
    vendor(vendor_id).and_then(|v| v.tts_docs)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vendors_json_parses() {
        let _ = catalog();
        assert!(vendor("openai").is_some());
    }

    #[test]
    fn s2s_vendor_ids_lists_the_five_vendors() {
        assert_eq!(
            s2s_vendor_ids(),
            vec!["openai", "fishaudio", "soniox", "gemini", "meta"]
        );
    }

    #[test]
    fn openai_s2s_entry() {
        assert_eq!(
            s2s_models("openai"),
            &[
                "gpt-live-1.2",
                "gpt-live-1.1",
                "gpt-realtime-2.1",
                "gpt-realtime-2.1-mini"
            ]
        );
        assert_eq!(default_s2s_model("openai"), Some("gpt-live-1.2"));
        assert_eq!(default_s2s_voice("openai"), Some("marin"));
        assert_eq!(default_s2s_delegate_model("openai"), Some("gpt-6-luna"));
        assert_eq!(s2s_voice_ids("openai"), Some("listed"));
        assert_eq!(
            s2s_voices_for_model("openai", "gpt-live-1.2")
                .unwrap()
                .len(),
            48
        );
        assert_eq!(
            s2s_voices_for_model("openai", "gpt-live-1.1")
                .unwrap()
                .len(),
            48
        );
        let rt = s2s_voices_for_model("openai", "gpt-realtime-2.1").unwrap();
        assert_eq!(rt.len(), 10);
        assert!(rt.contains(&"cedar"));
        assert_eq!(
            s2s_voices_for_model("openai", "gpt-realtime-2.1-mini"),
            Some(rt)
        );
        assert!(s2s_voices_for_model("openai", "unknown").is_none());
    }

    #[test]
    fn other_s2s_entries() {
        assert_eq!(s2s_models("fishaudio"), &["realtime-1-mini"]);
        assert_eq!(s2s_voice_ids("fishaudio"), Some("open"));
        assert_eq!(
            default_s2s_voice("fishaudio"),
            Some("2321552f1b0d4120b89e59a108bfa9d7")
        );
        assert_eq!(
            s2s_models("gemini"),
            &["gemini-live-1", "gemini-live-duplex-1"]
        );
        assert_eq!(default_s2s_model("gemini"), Some("gemini-live-1"));
        assert_eq!(default_s2s_voice("gemini"), None);
        assert_eq!(s2s_models("meta"), &["muse-realtime-voice-1.0"]);
        assert_eq!(default_s2s_voice("meta"), Some("jade"));
        assert_eq!(default_s2s_delegate_model("meta"), Some("muse-ember-1.1"));
        assert_eq!(s2s_models("soniox"), &["omnio-v1"]);
        assert_eq!(default_s2s_voice("soniox"), Some("Emma"));
        assert_eq!(s2s_voice_ids("soniox"), Some("open"));
    }

    #[test]
    fn s2s_only_vendors_have_no_stt_or_tts() {
        for id in ["gemini", "meta"] {
            let v = vendor(id).unwrap();
            assert!(!v.stt && !v.tts, "{id}");
            assert!(v.stt_models().is_empty() && v.tts_models().is_empty());
        }
    }

    #[test]
    fn vendor_without_s2s_returns_empty() {
        assert!(s2s_models("deepgram").is_empty());
        assert!(s2s_models("no-such-vendor").is_empty());
        assert_eq!(default_s2s_model("deepgram"), None);
        assert_eq!(s2s_voice_ids("deepgram"), None);
        assert!(!s2s_vendor_ids().contains(&"deepgram"));
    }

    #[test]
    fn groq_stt_models_match_catalog() {
        let models = stt_models("groq").expect("groq");
        assert_eq!(models.len(), 2);
        assert!(models.contains(&"whisper-large-v3-turbo"));
        assert!(models.contains(&"whisper-large-v3"));
    }

    #[test]
    fn azure_voice_snapshot() {
        let voices = azure_tts_voices();
        assert_eq!(voices.len(), 761);
        assert!(voices.contains(&"en-US-JennyNeural"));
        assert!(voices.contains(&"en-US-Ava:DragonHDLatestNeural"));
    }

    #[test]
    fn deepgram_lists_flux_stt_models_and_keeps_the_default() {
        let models = stt_models("deepgram").unwrap();
        for id in [
            "flux-general-en",
            "flux-general-en-v1.0",
            "flux-general-en-v1.5",
            "flux-general-multi",
            "flux-general-multi-v1.0",
            "flux-general-multi-v1.5",
        ] {
            assert!(models.contains(&id), "missing {id}");
        }
        assert_eq!(default_stt_model("deepgram"), Some("nova-2"));
    }

    #[test]
    fn deepgram_lists_two_tts_transports() {
        assert_eq!(tts_transports("deepgram"), &["websocket", "http"]);
        assert_eq!(default_tts_transport("deepgram"), Some("websocket"));
        assert_eq!(stt_transports("deepgram"), &["websocket"]);
    }

    /// Defaults from the 2026-10-19 vendor bench (`benchmarks/METHODOLOGY.md`, "Default transport rule").
    #[test]
    fn tts_transport_defaults_follow_the_vendor_bench() {
        assert_eq!(default_tts_transport("elevenlabs"), Some("websocket"));
        assert_eq!(default_tts_transport("cartesia"), Some("http"));
        assert_eq!(default_tts_transport("fishaudio"), Some("http"));
        assert_eq!(default_stt_transport("elevenlabs"), Some("websocket"));
    }

    #[test]
    fn elevenlabs_lists_v4_tts_and_scribe_v3_live() {
        let stt = stt_models("elevenlabs").unwrap();
        assert!(stt.contains(&"scribe_v3_live"));
        assert!(stt.contains(&"scribe_v2_realtime"));
        let tts = tts_models("elevenlabs").unwrap();
        for id in ["eleven_v4", "eleven_v4_turbo"] {
            assert!(tts.contains(&id), "missing {id}");
        }
        assert_eq!(default_stt_model("elevenlabs"), Some("scribe_v2_realtime"));
        assert_eq!(
            default_tts_model("elevenlabs"),
            Some("eleven_multilingual_v2")
        );
    }

    #[test]
    fn fishaudio_default_voice_is_sarah_and_voices_stay_open() {
        assert_eq!(
            default_tts_voice("fishaudio"),
            Some("933563129e564b19a115bedd57b7406a")
        );
        assert_eq!(tts_voice_ids("fishaudio"), Some("open"));
        assert!(tts_preset_voices("fishaudio").is_empty());
    }

    #[test]
    fn mistral_catalog_entry() {
        assert_eq!(default_tts_model("mistral"), Some("voxtral-mini-tts-3-0"));
        assert_eq!(default_tts_voice("mistral"), Some("voice_478"));
        assert_eq!(
            default_stt_model("mistral"),
            Some("voxtral-mini-transcribe-realtime-3-0")
        );
        assert_eq!(tts_voice_ids("mistral"), Some("open"));
        assert_eq!(tts_transports("mistral"), &["http"]);
        assert_eq!(default_tts_transport("mistral"), Some("http"));
        assert_eq!(stt_transports("mistral"), &["websocket", "http"]);
        assert_eq!(default_stt_transport("mistral"), Some("websocket"));
        assert_eq!(
            stt_models("mistral"),
            Some(
                &[
                    "voxtral-mini-transcribe-realtime-3-0",
                    "voxtral-mini-transcribe-realtime-3",
                    "voxtral-mini-transcribe-realtime-3-1",
                    "voxtral-mini-transcribe-3-1",
                    "voxtral-small-transcribe-3-1"
                ][..]
            )
        );
        assert_eq!(
            tts_models("mistral"),
            Some(
                &[
                    "voxtral-mini-tts-3-0",
                    "voxtral-mini-tts-3",
                    "voxtral-mini-tts-realtime-3-0",
                    "voxtral-mini-tts-3-1"
                ][..]
            )
        );
    }

    #[test]
    fn inworld_catalog_entry() {
        assert_eq!(
            default_stt_model("inworld"),
            Some("inworld/inworld-stt-1.5")
        );
        assert_eq!(
            stt_models("inworld"),
            Some(&["inworld/inworld-stt-1.5", "inworld/inworld-stt-1"][..])
        );
        assert_eq!(stt_transports("inworld"), &["websocket"]);
        assert_eq!(default_stt_transport("inworld"), Some("websocket"));
    }

    #[test]
    fn soniox_catalog_entry() {
        assert_eq!(default_stt_model("soniox"), Some("stt-rt-v6"));
        assert_eq!(stt_models("soniox"), Some(&["stt-rt-v6", "stt-rt-v5"][..]));
        assert_eq!(stt_transports("soniox"), &["websocket"]);
        assert_eq!(default_stt_transport("soniox"), Some("websocket"));
    }

    #[test]
    fn speechify_catalog_entry() {
        assert_eq!(default_stt_model("speechify"), Some("homer-1.0"));
        assert_eq!(stt_models("speechify"), Some(&["homer-1.0"][..]));
        assert_eq!(stt_transports("speechify"), &["websocket"]);
        assert_eq!(default_stt_transport("speechify"), Some("websocket"));
    }

    #[test]
    fn gradium_catalog_entry() {
        assert_eq!(default_tts_model("gradium"), Some("default"));
        assert_eq!(default_tts_voice("gradium"), None);
        assert_eq!(tts_voice_ids("gradium"), Some("open"));
        assert_eq!(
            tts_models("gradium"),
            Some(&["default", "gradium-tts-beta-202611"][..])
        );
        assert_eq!(tts_transports("gradium"), &["websocket"]);
        assert_eq!(default_tts_transport("gradium"), Some("websocket"));
    }

    #[test]
    fn mistral_preset_voices() {
        let presets = tts_preset_voices("mistral");
        assert_eq!(presets.len(), 36);
        assert_eq!(presets[0].id, "voice_478");
        assert_eq!(presets[0].name, "Sheila");
        assert_eq!(presets[0].language, "en-US");
        let default = default_tts_voice("mistral").expect("default voice");
        assert!(presets.iter().any(|p| p.id == default));
    }

    #[test]
    fn preset_voices_only_on_open_vendors() {
        for v in catalog().vendors.iter() {
            let presets = v.tts_preset_voices();
            if presets.is_empty() {
                continue;
            }
            assert_eq!(v.tts_voice_ids(), Some("open"), "{}", v.id);
            let mut ids: Vec<&str> = presets.iter().map(|p| p.id).collect();
            let n = ids.len();
            ids.sort_unstable();
            ids.dedup();
            assert_eq!(ids.len(), n, "{} has duplicate preset ids", v.id);
            if let Some(d) = v.default_tts_voice {
                assert!(ids.contains(&d), "{} default voice {d} not a preset", v.id);
            }
        }
    }

    #[test]
    fn google_has_no_selectable_transport() {
        assert!(tts_transports("google").is_empty());
        assert!(stt_transports("google").is_empty());
        assert_eq!(default_tts_transport("google"), None);
        assert_eq!(default_stt_transport("google"), None);
    }

    #[test]
    fn unknown_vendor_has_no_transports() {
        assert!(tts_transports("not-a-vendor").is_empty());
        assert!(stt_transports("not-a-vendor").is_empty());
        assert_eq!(default_tts_transport("not-a-vendor"), None);
    }

    #[test]
    fn default_transport_is_in_list_for_every_vendor() {
        for v in catalog().vendors.iter() {
            for (leg, list, def) in [
                ("tts", v.tts_transports(), v.default_tts_transport),
                ("stt", v.stt_transports(), v.default_stt_transport),
            ] {
                for t in list {
                    assert!(
                        matches!(*t, "websocket" | "http"),
                        "{} {leg} transport {t}",
                        v.id
                    );
                }
                match def {
                    Some(d) => assert!(
                        list.contains(&d),
                        "{} default {leg} transport {d} not in {list:?}",
                        v.id
                    ),
                    None => assert!(
                        list.is_empty(),
                        "{} has {leg} transports but no default",
                        v.id
                    ),
                }
            }
        }
    }

    #[test]
    fn google_snapshot_has_neural2_voice() {
        assert!(google_tts_voices().contains(&"en-US-Neural2-A"));
        let via = tts_voices_for_model("google", None).expect("google");
        assert!(via.contains(&"en-US-Neural2-A"));
    }

    #[test]
    fn openai_tts1_lacks_marin() {
        let tts1 = tts_voices_for_model("openai", Some("tts-1")).expect("openai");
        assert!(!tts1.contains(&"marin"));
        assert!(tts1.contains(&"alloy"));
    }

    #[test]
    fn groq_arabic_list_has_fahad() {
        let ar =
            tts_voices_for_model("groq", Some("canopylabs/orpheus-arabic-saudi")).expect("groq");
        assert!(ar.contains(&"fahad"));
    }

    #[test]
    fn unknown_vendor_voices_is_none() {
        assert!(tts_voices_for_model("not-a-vendor", None).is_none());
    }

    #[test]
    fn unknown_vendor_is_none() {
        assert!(vendor("not-a-vendor").is_none());
    }
}
