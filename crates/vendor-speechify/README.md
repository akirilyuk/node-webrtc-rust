# vendor-speechify

Speechify Homer v1.0 dictation STT (STT only, no TTS in nwr) for `@node-webrtc-rust/sdk` VoiceAgent.

## Docs

|                 | URL                                                                                  |
| --------------- | ------------------------------------------------------------------------------------ |
| Dictation WS    | [API reference](https://docs.speechify.ai/build/api-reference/v1/audio/dictation/ws) |
| Dictation guide | [Overview](https://docs.speechify.ai/build/guides/dictation/overview)                |

## Environment

| Variable            | Use                                       |
| ------------------- | ----------------------------------------- |
| `SPEECHIFY_API_KEY` | `Authorization: Bearer <key>` on upgrade. |

## Streaming decisions (STT)

| Choice    | What we implemented                                                                                                                                         | Why                                                                                                                                      |
| --------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------- |
| Transport | `wss://api.speechify.ai/v1/audio/dictation/ws?model=homer-1.0&input_format=pcm_16000`                                                                       | Documented endpoint; no other query parameters.                                                                                          |
| Models    | `homer-1.0` (only)                                                                                                                                          | Catalog (`packages/voice-catalog/catalog/vendors.json`).                                                                                 |
| Audio     | s16le mono 16 kHz binary frames, at most 256 KiB each                                                                                                       | Documented `pcm_16000`.                                                                                                                  |
| Utterance | One utterance per connection: the socket opens on the first audio, `input.close` ends it, `dictation.done` carries the final                                | Homer has one final per connection; the next utterance opens a new socket.                                                               |
| Events    | `dictation.done` (`text`, else `transcript`), `dictation.error`; `dictation.partial` is parsed but not forwarded (finals only, `emits_partials()` is false) | Documented shapes; the docs send the partial preview only for a long dictation ("A short dictation may have no preview before it ends"). |
| Language  | English only: a set language other than `en*` is a config error                                                                                             | Homer is English only.                                                                                                                   |

`finalize_utterance` waits at most 7 s for `dictation.done` (plus up to 3 s to tear the socket down, 10 s in total). The API reference says Speechify Dictation is in private beta: a live 403 means the workspace lacks access, not a code fault.

## Tests

```bash
cargo test -p node-webrtc-rust-vendor-speechify --features live --lib --test mock_server_test
```

Live (needs `SPEECHIFY_API_KEY`; CI: `.github/workflows/vendor-live-speechify.yml`):

```bash
cargo test -p node-webrtc-rust-vendor-speechify --features live --test live_test -- --test-threads=1
```

## Transport

Config: `stt.transport`: `auto` (default) or `websocket`. Allowed values come from the catalog `sttTransports`.
