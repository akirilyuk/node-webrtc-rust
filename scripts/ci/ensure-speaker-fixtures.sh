#!/usr/bin/env bash
# Sourced helper: speaker model, Piper voices and the generated conversation scenes for
# start:roundtrip-noisy-bystander. Sourced by run-sherpa-roundtrip-e2e.sh (every path that runs the
# roundtrip: run-sherpa-example-ci.sh, sherpa-e2e-stress.yml, local runs) and by
# run-sherpa-example-ci.sh, which calls it before its roundtrip steps so the cargo build is not
# charged to a roundtrip's step cap (ci.image-asset-lockstep).
#
# Only the two S3 test scenes the roundtrip plays (-15 dB bystander, caller at the default level and
# at -26 dBFS), with every turn gap raised to 2.5 s so the agent's default end-of-turn (1.5 s
# finalize + VAD hangover) closes each turn before the next speaker starts, and no babble sentence
# starts within 1 s before a caller turn (otherwise VAD opens on babble and the 1.5 s speaker check
# rejects the caller). --babble-clear-pull moves such a sentence to start just before that 1 s
# window instead of after the caller turn (or dropping it): dropped sentences left babble-free holes,
# the adaptive VAD noise floor (70th percentile over 3 s) fell to silence, and the babble plus the
# next bystander turn then held the VAD open into the next caller turn. --long-bystanders 2 gives
# two bystander turns per scene a 17-19 word sentence (4-6 s), so at least one bystander per pass
# stays VAD-open past the speaker gate's 1500 ms minimum check (short 7-10 word sentences often
# ended as unknown/short in both passes: vacuous pass). --long-bystander-db -6 plays those two long
# turns at -6 dB re the caller (the other bystander turns stay at -15 dB): at -15 dB over the babble
# the adaptive VAD treated the long bystanders as noise and never opened, so the gate never scored
# them; at -6 dB the VAD opens and the gate has to reject them. Scenes are never committed.
#
# Idempotent: skips when manifest.json exists and .speaker-fixtures-args (written after a successful
# generation) matches the generator args plus the sha256 of stt-phrase-qualification.json (the
# scene's caller phrases are its babble-clean entries). The speaker model is downloaded only when missing (the CI
# test image ships it under /opt/sherpa-models/speaker, linked by ensure-sherpa-models.sh).
#
# SPEAKER_FIXTURES_REROLL=1 (sherpa-e2e-stress.yml input reroll_fixtures): ignore the stamp and
# generate with a fresh, empty clip cache, so every run (every stress iteration) plays a new Piper
# roll, as fresh CI containers do. Once per process tree: the call exports
# SPEAKER_FIXTURES_REROLLED=1, so the second call in the same iteration (run-sherpa-example-ci.sh,
# then run-sherpa-roundtrip-e2e.sh) reuses that roll. The stamp is removed, not written, so the next
# normal run regenerates.
#
# Requires ROOT (repo root). Optional: CI_SHERPA_MODEL_DOWNLOAD_TIMEOUT_SEC (default 900).
#
# `ensure_speaker_fixtures nopause`: the no-pause other→caller scenes for
# start:roundtrip-noisy-bystander-nopause instead (`speaker_fixtures --other-to-caller 8 --only
# s4_test_n`, out .models/speaker-fixtures-nopause): enrollment sentence, 1.5 s gap, a bystander at
# 0 or -6 dB, the caller 0-250 ms after it, over babble. Same stamp, reroll and download rules.

ensure_speaker_fixtures() {
  local mode="${1:-s3}"
  local root="${ROOT:?ROOT must be set before ensure_speaker_fixtures}"
  local ci_step="$root/scripts/ci/ci-step.sh"
  local timeout="${CI_SHERPA_MODEL_DOWNLOAD_TIMEOUT_SEC:-900}"
  local workspace="@node-webrtc-rust/example-voice-agent-local-sherpa"
  local ex="$root/examples/voice-agent-local-sherpa"
  local out="$ex/.models/speaker-fixtures"
  local stamp="$out/.speaker-fixtures-args"
  # Babble clear (1000 ms) is below the VAD end silence (minSilenceDurationMs + speechPadMs = 1600 ms)
  # on purpose: babble and bystanders merge into caller utterances, the case the speaker gate's
  # further windows (recheckMaxWindows) must catch. Lockstep test:
  # examples/voice-agent-local-sherpa/src/roundtrip-noisy-bystander-clear.test.ts. Plan:
  # development/node-webrtc-rust/plans/2026-10-31-speaker-gate-continuous-recheck.md (chunk 3).
  local args=(
    --models "$ex/.models/speaker" --main-tts "$ex/.models/vits-piper-en_US-amy-low"
    --phrases "$ex/stt-phrase-qualification.json" --out "$out"
    --main-levels -26 --min-turn-gap-ms 2500 --bystander-db -15 --babble-clear-ms 1000 --babble-clear-pull --long-bystanders 2 --long-bystander-db -6
    --only s3_test_m15
  )
  local what="noisy-bystander scenes"
  if [[ "$mode" == "nopause" ]]; then
    out="$ex/.models/speaker-fixtures-nopause"
    stamp="$out/.speaker-fixtures-args"
    what="no-pause other-to-caller scenes"
    args=(
      --models "$ex/.models/speaker" --main-tts "$ex/.models/vits-piper-en_US-amy-low"
      --phrases "$ex/stt-phrase-qualification.json" --out "$out"
      --other-to-caller 8 --only s4_test_n
    )
  elif [[ "$mode" != "s3" ]]; then
    echo "ensure_speaker_fixtures: unknown mode '$mode' (s3 | nopause)" >&2
    return 1
  fi
  # The stamp also carries the phrase table's hash: S3 caller phrases are the babble-clean entries
  # of stt-phrase-qualification.json, so a new babble sweep result changes the scenes, and of
  # stt-phrase-exclusions.json, whose phrases never drive a caller turn.
  local phrases_sha exclusions_sha
  phrases_sha="$(shasum -a 256 "$ex/stt-phrase-qualification.json" 2>/dev/null | cut -d' ' -f1)"
  exclusions_sha="$(shasum -a 256 "$ex/stt-phrase-exclusions.json" 2>/dev/null | cut -d' ' -f1)"
  local want="${args[*]} phrases-sha256=${phrases_sha:-missing} exclusions-sha256=${exclusions_sha:-missing}"

  local reroll="${SPEAKER_FIXTURES_REROLL:-0}"
  local rerolled_var="SPEAKER_FIXTURES_REROLLED"
  [[ "$mode" == "nopause" ]] && rerolled_var="SPEAKER_FIXTURES_REROLLED_NOPAUSE"
  if [[ "$reroll" == "1" && "${!rerolled_var:-0}" == "1" && -s "$out/manifest.json" ]]; then
    echo "==> $what already re-rolled in this run ($out)"
    return 0
  fi
  if [[ "$reroll" != "1" && -s "$out/manifest.json" && -f "$stamp" && "$(cat "$stamp")" == "$want" ]]; then
    echo "==> $what up to date ($out)"
    return 0
  fi

  echo "==> speaker assets + $what"
  if [[ ! -s "$ex/.models/speaker/nemo_en_titanet_small.onnx" ]]; then
    bash "$ci_step" --timeout "$timeout" \
      "sherpa download-speaker" -- npm run download-speaker --workspace="$workspace" || return 1
  fi
  rm -f "$stamp"
  local cache_dir="" rc=0
  if [[ "$reroll" == "1" ]]; then
    cache_dir="$(mktemp -d)"
    args+=(--cache "$cache_dir")
    echo "==> SPEAKER_FIXTURES_REROLL=1: fresh Piper roll (empty cache $cache_dir)"
  fi
  # Dev profile on purpose: a second (release) build of the sherpa crate wrote ~0.5 GB per job. Measured
  # 2026-11-05: same scenes for the same TTS cache, run time within 1.3x.
  bash "$ci_step" --timeout "$timeout" \
    "sherpa speaker_fixtures" -- \
    cargo run -p node-webrtc-rust-vendor-sherpa-onnx --example speaker_fixtures -- "${args[@]}" \
    || rc=1
  [[ -n "$cache_dir" ]] && rm -rf "$cache_dir"
  [[ "$rc" -eq 0 ]] || return 1
  [[ -s "$out/manifest.json" ]] || { echo "speaker_fixtures wrote no $out/manifest.json" >&2; return 1; }
  if [[ "$reroll" == "1" ]]; then
    export "$rerolled_var=1"
  else
    printf '%s' "$want" >"$stamp"
  fi
}
