//! Sherpa ONNX model construction (shared by pool and tests).

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::OnceLock;
use std::time::Instant;

use node_webrtc_rust_speech::config::{LanguageIdConfig, SttConfig, TtsConfig};
use node_webrtc_rust_speech::error::{SpeechError, SpeechResult};
use sherpa_onnx::{
    OfflineTts, OfflineTtsConfig, OfflineTtsKittenModelConfig, OfflineTtsKokoroModelConfig,
    OfflineTtsModelConfig, OfflineTtsVitsModelConfig, OnlineRecognizer, OnlineRecognizerConfig,
    SpokenLanguageIdentification, SpokenLanguageIdentificationConfig,
    SpokenLanguageIdentificationWhisperConfig,
};

use crate::lid_model_paths::{
    lid_paths_to_strings, resolve_lid_model_dir, resolve_lid_model_paths,
};
use crate::model_paths::resolve_model_paths;
use crate::native_calls::NativeCallGuard;
use crate::onnx_metadata::online_transducer_model_type;
use crate::tts_model_paths::{resolve_tts_model_paths, TtsModelFamily};

pub(crate) fn stt_num_threads() -> i32 {
    clamp_to_cpu_limit(parse_thread_env("SHERPA_STT_NUM_THREADS").unwrap_or(1))
}

pub(crate) fn lid_num_threads() -> i32 {
    clamp_to_cpu_limit(parse_thread_env("SHERPA_LID_NUM_THREADS").unwrap_or(1))
}

fn tts_num_threads() -> i32 {
    clamp_to_cpu_limit(parse_thread_env("SHERPA_TTS_NUM_THREADS").unwrap_or(2))
}

/// Caps a `SHERPA_*_NUM_THREADS` value or default at [`cpu_limit`].
pub(crate) fn clamp_to_cpu_limit(threads: i32) -> i32 {
    match cpu_limit() {
        Some(cpus) => threads.min(cpus.min(i32::MAX as usize) as i32).max(1),
        None => threads,
    }
}

/// CPUs this process may use, computed once and logged once (`cpus=<n>`): the smaller of the
/// `sched_getaffinity` count and the cgroup CPU quota rounded up. This is the same algorithm as
/// the sherpa-onnx cgroup-threads patch (`GetCpuLimit`), so the loader and sherpa agree.
/// `std::thread::available_parallelism` is not used: it applies the quota itself and rounds it
/// down (1.5 CPUs → 1, where sherpa says 2). `None` means no limit is known (non-Linux).
pub(crate) fn cpu_limit() -> Option<usize> {
    static LIMIT: OnceLock<Option<usize>> = OnceLock::new();
    *LIMIT.get_or_init(|| {
        let limit = if cfg!(target_os = "linux") {
            compute_cpu_limit(affinity_count(), std::path::Path::new("/sys/fs/cgroup"))
        } else {
            None
        };
        match limit {
            Some(cpus) => {
                eprintln!("[sherpa] cpus={cpus} (affinity/cgroup cap for SHERPA_*_NUM_THREADS)")
            }
            None => eprintln!("[sherpa] cpus=unlimited (no affinity/cgroup cap found)"),
        }
        limit
    })
}

/// Number of CPUs in this process's affinity mask (`sched_getaffinity`), without any cgroup quota.
#[cfg(target_os = "linux")]
pub(crate) fn affinity_count() -> Option<usize> {
    // SAFETY: `set` is a plain bitmask, zero-initialised and passed with its own size.
    unsafe {
        let mut set: libc::cpu_set_t = std::mem::zeroed();
        if libc::sched_getaffinity(0, std::mem::size_of::<libc::cpu_set_t>(), &mut set) != 0 {
            return None;
        }
        usize::try_from(libc::CPU_COUNT(&set))
            .ok()
            .filter(|&n| n > 0)
    }
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn affinity_count() -> Option<usize> {
    None
}

/// min(affinity, ceil(cgroup v2 `cpu.max` quota/period), ceil(cgroup v1 quota/period)), at least 1.
/// "max", -1, missing or unparsable files mean no cap. `None` when neither source gives a limit.
pub(crate) fn compute_cpu_limit(
    affinity: Option<usize>,
    cgroup_root: &std::path::Path,
) -> Option<usize> {
    fn quota_to_cpus(quota: i64, period: i64) -> Option<usize> {
        (quota > 0 && period > 0).then(|| (((quota + period - 1) / period) as usize).max(1))
    }
    fn read(path: std::path::PathBuf) -> Option<String> {
        std::fs::read_to_string(path).ok()
    }
    let v2 = read(cgroup_root.join("cpu.max")).and_then(|s| {
        let mut it = s.split_whitespace();
        let quota = it.next()?;
        let period = it.next()?.parse::<i64>().ok()?;
        if quota == "max" {
            return None;
        }
        quota_to_cpus(quota.parse().ok()?, period)
    });
    let v1 = |dir: &str| {
        let d = cgroup_root.join(dir);
        let quota = read(d.join("cpu.cfs_quota_us"))?
            .trim()
            .parse::<i64>()
            .ok()?;
        let period = read(d.join("cpu.cfs_period_us"))?
            .trim()
            .parse::<i64>()
            .ok()?;
        quota_to_cpus(quota, period)
    };
    [
        affinity.filter(|&n| n > 0),
        v2,
        v1("cpu"),
        v1("cpu,cpuacct"),
    ]
    .into_iter()
    .flatten()
    .min()
    .map(|n| n.max(1))
}

pub(crate) fn parse_thread_env(name: &str) -> Option<i32> {
    std::env::var(name)
        .ok()
        .and_then(|value| value.trim().parse::<usize>().ok())
        .filter(|&limit| limit > 0)
        .map(|value| value.min(i32::MAX as usize) as i32)
}

fn parse_f32_env(name: &str) -> Option<f32> {
    std::env::var(name)
        .ok()
        .and_then(|value| value.trim().parse::<f32>().ok())
        .filter(|value| value.is_finite() && *value >= 0.0)
}

fn parse_bool_env(name: &str) -> Option<bool> {
    match std::env::var(name)
        .ok()?
        .trim()
        .to_ascii_lowercase()
        .as_str()
    {
        "1" | "true" | "yes" | "on" => Some(true),
        "0" | "false" | "no" | "off" => Some(false),
        _ => None,
    }
}

static STT_RECOGNIZER_CREATE_COUNT: AtomicUsize = AtomicUsize::new(0);
static TTS_ENGINE_CREATE_COUNT: AtomicUsize = AtomicUsize::new(0);
static LID_MODEL_CREATE_COUNT: AtomicUsize = AtomicUsize::new(0);

/// `VOICE_DEBUG=1|true|yes`, read once per process.
pub(crate) fn voice_debug_enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| {
        matches!(
            std::env::var("VOICE_DEBUG").ok().as_deref(),
            Some("1") | Some("true") | Some("yes")
        )
    })
}

/// `[voice-debug]` line on stderr when `VOICE_DEBUG=1|true|yes` (never logs transcript text).
pub(crate) fn voice_debug(message: impl AsRef<str>) {
    if voice_debug_enabled() {
        eprintln!("[voice-debug] {}", message.as_ref());
    }
}

pub fn create_online_recognizer(config: &SttConfig) -> SpeechResult<OnlineRecognizer> {
    let _native = NativeCallGuard::enter();
    let paths = resolve_model_paths(config)?;

    let mut recognizer_config = OnlineRecognizerConfig::default();
    recognizer_config.model_config.num_threads = stt_num_threads();
    recognizer_config.model_config.transducer.encoder = Some(path_to_string(&paths.encoder)?);
    recognizer_config.model_config.transducer.decoder = Some(path_to_string(&paths.decoder)?);
    recognizer_config.model_config.transducer.joiner = Some(path_to_string(&paths.joiner)?);
    recognizer_config.model_config.tokens = Some(path_to_string(&paths.tokens)?);
    // VoiceAgent drives utterance boundaries via VAD + finalize_utterance(). Sherpa's
    // built-in endpoint during gate-hold silence caused duplicate finals and repeated
    // words when combined with our endpoint tail. Opt in with SHERPA_STT_ENABLE_ENDPOINT=1.
    let enable_endpoint = parse_bool_env("SHERPA_STT_ENABLE_ENDPOINT").unwrap_or(false);
    recognizer_config.enable_endpoint = enable_endpoint;
    if enable_endpoint {
        recognizer_config.rule1_min_trailing_silence =
            parse_f32_env("SHERPA_STT_RULE1_MIN_TRAILING_SILENCE").unwrap_or(2.4);
        recognizer_config.rule2_min_trailing_silence =
            parse_f32_env("SHERPA_STT_RULE2_MIN_TRAILING_SILENCE").unwrap_or(1.0);
        recognizer_config.rule3_min_utterance_length =
            parse_f32_env("SHERPA_STT_RULE3_MIN_UTTERANCE_LENGTH").unwrap_or(20.0);
    }
    recognizer_config.decoding_method = Some("greedy_search".into());
    // Without `model_type`, sherpa-onnx builds a whole ONNX Runtime session of the encoder just to
    // read this string, drops it, and builds the encoder again (double load). Read it from the
    // file's metadata (about 1 ms) and pass it so the model loads once.
    let model_type = online_transducer_model_type(&paths.encoder);
    recognizer_config.model_config.model_type = model_type.clone();

    let started = Instant::now();
    let recognizer =
        OnlineRecognizer::create(&recognizer_config).ok_or_else(|| SpeechError::Vendor {
            vendor: "local-sherpa".into(),
            message: "failed to create OnlineRecognizer".into(),
        })?;
    voice_debug(format!(
        "STT recognizer load: {} ms (model_type hint={})",
        started.elapsed().as_millis(),
        model_type.as_deref().unwrap_or("none")
    ));

    STT_RECOGNIZER_CREATE_COUNT.fetch_add(1, Ordering::SeqCst);
    Ok(recognizer)
}

pub fn create_offline_tts(config: &TtsConfig) -> SpeechResult<OfflineTts> {
    let _native = NativeCallGuard::enter();
    let paths = resolve_tts_model_paths(config)?;

    let opt = |p: &Option<std::path::PathBuf>| -> SpeechResult<Option<String>> {
        p.as_ref().map(|p| path_to_string(p)).transpose()
    };
    let mut model_config = OfflineTtsModelConfig {
        num_threads: tts_num_threads(),
        ..Default::default()
    };
    match paths.family {
        TtsModelFamily::Vits => {
            model_config.vits = OfflineTtsVitsModelConfig {
                model: Some(path_to_string(&paths.model)?),
                tokens: Some(path_to_string(&paths.tokens)?),
                data_dir: opt(&paths.data_dir)?,
                lexicon: opt(&paths.lexicon)?,
                dict_dir: opt(&paths.dict_dir)?,
                noise_scale: 0.667,
                noise_scale_w: 0.8,
                length_scale: 1.0,
            };
        }
        TtsModelFamily::Kokoro => {
            let lexicons = paths
                .lexicons
                .iter()
                .map(|p| path_to_string(p))
                .collect::<SpeechResult<Vec<_>>>()?;
            model_config.kokoro = OfflineTtsKokoroModelConfig {
                model: Some(path_to_string(&paths.model)?),
                voices: opt(&paths.voices)?,
                tokens: Some(path_to_string(&paths.tokens)?),
                data_dir: opt(&paths.data_dir)?,
                dict_dir: opt(&paths.dict_dir)?,
                lexicon: (!lexicons.is_empty()).then(|| lexicons.join(",")),
                length_scale: 1.0,
                lang: None,
            };
        }
        TtsModelFamily::Kitten => {
            model_config.kitten = OfflineTtsKittenModelConfig {
                model: Some(path_to_string(&paths.model)?),
                voices: opt(&paths.voices)?,
                tokens: Some(path_to_string(&paths.tokens)?),
                data_dir: opt(&paths.data_dir)?,
                length_scale: 1.0,
            };
        }
    }

    let rule_fsts = paths
        .rule_fsts
        .iter()
        .map(|p| path_to_string(p))
        .collect::<SpeechResult<Vec<_>>>()?;
    let tts_config = OfflineTtsConfig {
        model: model_config,
        rule_fsts: (!rule_fsts.is_empty()).then(|| rule_fsts.join(",")),
        ..Default::default()
    };

    let tts = OfflineTts::create(&tts_config).ok_or_else(|| SpeechError::Vendor {
        vendor: "local-sherpa".into(),
        message: format!(
            "failed to create OfflineTts ({:?} family) — check SHERPA_TTS_MODEL_PATH (Piper needs espeak-ng-data, lexicon models need lexicon.txt, Kokoro/Kitten need voices.bin)",
            paths.family
        ),
    })?;

    TTS_ENGINE_CREATE_COUNT.fetch_add(1, Ordering::SeqCst);
    Ok(tts)
}

pub fn create_spoken_language_identification(
    config: &LanguageIdConfig,
) -> SpeechResult<SpokenLanguageIdentification> {
    let _native = NativeCallGuard::enter();
    let paths = resolve_lid_model_paths(config)?;
    let (encoder, decoder) = lid_paths_to_strings(&paths)?;

    let whisper = SpokenLanguageIdentificationWhisperConfig {
        encoder: Some(encoder),
        decoder: Some(decoder),
        tail_paddings: 0,
    };
    let lid_config = SpokenLanguageIdentificationConfig {
        whisper,
        num_threads: lid_num_threads(),
        debug: false,
        provider: Some("cpu".to_string()),
    };

    let started = Instant::now();
    let identifier =
        SpokenLanguageIdentification::create(&lid_config).ok_or_else(|| SpeechError::Vendor {
            vendor: "local-sherpa".into(),
            message: "failed to create SpokenLanguageIdentification — check languageId.modelPath"
                .into(),
        })?;
    LID_MODEL_CREATE_COUNT.fetch_add(1, Ordering::SeqCst);
    voice_debug(format!(
        "LID model load: {} ms (dir={})",
        started.elapsed().as_millis(),
        resolve_lid_model_dir(config)?.display()
    ));
    Ok(identifier)
}

pub fn path_to_string(path: &std::path::Path) -> SpeechResult<String> {
    path.to_str().map(str::to_string).ok_or_else(|| {
        SpeechError::Config(format!("model path is not valid UTF-8: {}", path.display()))
    })
}

pub fn stt_recognizer_create_count() -> usize {
    STT_RECOGNIZER_CREATE_COUNT.load(Ordering::SeqCst)
}

pub fn tts_engine_create_count() -> usize {
    TTS_ENGINE_CREATE_COUNT.load(Ordering::SeqCst)
}

/// Number of `SpokenLanguageIdentification::create` calls since process start / last reset.
pub fn lid_model_create_count() -> usize {
    LID_MODEL_CREATE_COUNT.load(Ordering::SeqCst)
}

pub fn reset_create_counters() {
    STT_RECOGNIZER_CREATE_COUNT.store(0, Ordering::SeqCst);
    TTS_ENGINE_CREATE_COUNT.store(0, Ordering::SeqCst);
    LID_MODEL_CREATE_COUNT.store(0, Ordering::SeqCst);
}

#[cfg(test)]
mod thread_env_tests {
    use super::{
        clamp_to_cpu_limit, compute_cpu_limit, cpu_limit, lid_num_threads, parse_thread_env,
        stt_num_threads,
    };

    struct EnvGuard {
        key: &'static str,
        previous: Option<String>,
    }

    impl EnvGuard {
        fn set(key: &'static str, value: &str) -> Self {
            let previous = std::env::var(key).ok();
            unsafe { std::env::set_var(key, value) };
            Self { key, previous }
        }

        fn unset(key: &'static str) -> Self {
            let previous = std::env::var(key).ok();
            unsafe { std::env::remove_var(key) };
            Self { key, previous }
        }
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            match &self.previous {
                Some(value) => unsafe { std::env::set_var(self.key, value) },
                None => unsafe { std::env::remove_var(self.key) },
            }
        }
    }

    #[test]
    fn lid_and_stt_thread_env_defaults_and_override_independently() {
        {
            let _lid = EnvGuard::unset("SHERPA_LID_NUM_THREADS");
            let _stt = EnvGuard::unset("SHERPA_STT_NUM_THREADS");
            assert_eq!(lid_num_threads(), 1);
            assert_eq!(stt_num_threads(), 1);
        }
        {
            let _lid = EnvGuard::set("SHERPA_LID_NUM_THREADS", "3");
            let _stt = EnvGuard::set("SHERPA_STT_NUM_THREADS", "2");
            // Values are capped at the CPUs this process may use.
            let cap = cpu_limit().map_or(i32::MAX, |c| c as i32);
            assert_eq!(lid_num_threads(), 3.min(cap));
            assert_eq!(stt_num_threads(), 2.min(cap));
            assert_eq!(clamp_to_cpu_limit(i32::MAX), cap);
            assert_eq!(parse_thread_env("SHERPA_LID_NUM_THREADS"), Some(3));
            assert_eq!(parse_thread_env("SHERPA_STT_NUM_THREADS"), Some(2));
        }
    }

    #[test]
    fn compute_cpu_limit_reads_cgroup_quota_and_affinity() {
        let dir = std::env::temp_dir().join(format!("nwr-cpu-limit-{}", std::process::id()));
        let case = |name: &str, files: &[(&str, &str)]| {
            let root = dir.join(name);
            let _ = std::fs::remove_dir_all(&root);
            for (rel, content) in files {
                let p = root.join(rel);
                std::fs::create_dir_all(p.parent().unwrap()).unwrap();
                std::fs::write(p, content).unwrap();
            }
            root
        };
        let one = case("one", &[("cpu.max", "100000 100000\n")]);
        assert_eq!(compute_cpu_limit(Some(40), &one), Some(1));
        let frac = case("frac", &[("cpu.max", "150000 100000\n")]);
        assert_eq!(compute_cpu_limit(None, &frac), Some(2));
        assert_eq!(
            compute_cpu_limit(Some(40), &frac),
            Some(2),
            "a 1.5 CPU quota rounds up, like sherpa's GetCpuLimit"
        );
        let max = case("max", &[("cpu.max", "max 100000\n")]);
        assert_eq!(compute_cpu_limit(None, &max), None);
        assert_eq!(compute_cpu_limit(Some(40), &max), Some(40));
        let missing = dir.join("missing");
        assert_eq!(compute_cpu_limit(None, &missing), None);
        assert_eq!(compute_cpu_limit(Some(8), &missing), Some(8));
        let v1 = case(
            "v1",
            &[
                ("cpu/cpu.cfs_quota_us", "200000\n"),
                ("cpu/cpu.cfs_period_us", "100000\n"),
            ],
        );
        assert_eq!(compute_cpu_limit(None, &v1), Some(2));
        let v1_unlimited = case(
            "v1u",
            &[
                ("cpu,cpuacct/cpu.cfs_quota_us", "-1\n"),
                ("cpu,cpuacct/cpu.cfs_period_us", "100000\n"),
            ],
        );
        assert_eq!(compute_cpu_limit(None, &v1_unlimited), None);
        let four = case("four", &[("cpu.max", "400000 100000\n")]);
        assert_eq!(
            compute_cpu_limit(Some(2), &four),
            Some(2),
            "affinity smaller than the quota wins"
        );
        assert_eq!(compute_cpu_limit(Some(8), &four), Some(4));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn affinity_count_ignores_cgroup_quota() {
        let status = std::fs::read_to_string("/proc/self/status").expect("read /proc/self/status");
        let list = status
            .lines()
            .find_map(|l| l.strip_prefix("Cpus_allowed_list:"))
            .expect("Cpus_allowed_list")
            .trim();
        let expected: usize = list
            .split(',')
            .map(|range| match range.split_once('-') {
                Some((a, b)) => b.parse::<usize>().unwrap() - a.parse::<usize>().unwrap() + 1,
                None => 1,
            })
            .sum();
        assert_eq!(super::affinity_count(), Some(expected));
    }
}
