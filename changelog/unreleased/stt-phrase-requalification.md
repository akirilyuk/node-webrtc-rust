### Changed

- **examples:** The sherpa roundtrip test phrases were requalified against the recognizer with two independent 3000-synthesis sweeps each, using exactly the criterion their record declares (similarity threshold, and `--keyword` only where the record used it). The record `stt-phrase-qualification.json` now lists each sweep in `sweepResults`, and `stt-phrase-qualification.test.ts` fails a judged phrase that missed in any of them.
- **examples:** The concurrent roundtrip leg "bravo four five six" (keyword `four`) is replaced by "just a moment please" (keyword `moment`), because "bravo" missed its keyword once in 3000 in one of the two sweeps. "wait a moment please" (keyword `wait`, 3 misses in 6000) left the record, and "just a moment please" had no miss in 2 x 3000.
