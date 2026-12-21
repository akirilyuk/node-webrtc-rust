# vendor-soniox

Soniox real-time STT (`stt-rt-v6`; STT only, no TTS in nwr) for `@node-webrtc-rust/sdk` VoiceAgent.

## Docs

|                | URL                                                                                       |
| -------------- | ----------------------------------------------------------------------------------------- |
| Real-time STT  | [WebSocket API](https://docs.soniox.com/api-reference/stt/websocket-api)                  |
| Models         | [Models](https://docs.soniox.com/stt/models)                                              |
| Finalization   | [Manual finalization](https://docs.soniox.com/stt/rt/manual-finalization)                 |
| Keepalive      | [Connection keepalive](https://docs.soniox.com/stt/rt/connection-keepalive)               |

## Environment

| Variable          | Use                                                       |
| ----------------- | --------------------------------------------------------- |
| `SONIOX_API_KEY`  | `Authorization: Bearer <key>` on the upgrade. Never sent in the start message. |

## Streaming decisions (STT)

| Choice    | What we implemented                                                                 | Why                                                                         |
| --------- | ----------------------------------------------------------------------------------- | --------------------------------------------------------------------------- |
| Transport | `wss://stt-rt.soniox.com/transcribe-websocket`                                      | Documented endpoint.                                                        |
| Models    | `stt-rt-v6` (default), `stt-rt-v5`                                                  | Catalog (`packages/voice-catalog/catalog/vendors.json`).                    |
| Audio     | `pcm_s16le`, 16 kHz mono, binary frames of at most 2,097,144 bytes                  | Documented limit per message.                                               |
| Turns     | No endpoint detection; `{"type":"finalize"}` ends the utterance, `<fin>` answers it | VoiceAgent owns turn taking (`FinalizeMode::Deferred`).                     |
| Tokens    | Final tokens append, the non-final set of a response replaces the previous one      | Documented token semantics; `<fin>` and `<end>` are never part of the text. |
| Keepalive | `{"type":"keepalive"}` after 10 s without a sent frame                              | The server ends an idle stream after 20 s.                                  |
| Stop      | Empty text frame, read until `finished` (at most 2 s)                               | Documented end of stream.                                                   |

An unanswered `finalize` is closed after 5 s so the pipeline never waits unbounded.

## Tests

```bash
cargo test -p node-webrtc-rust-vendor-soniox --features live --lib --test mock_server_test
```

Live (needs `SONIOX_API_KEY`; CI: `.github/workflows/vendor-live-soniox.yml`):

```bash
cargo test -p node-webrtc-rust-vendor-soniox --features live --test live_test -- --test-threads=1
```

## Transport

Config: `stt.transport`: `auto` (default) or `websocket`. Allowed values come from the catalog `sttTransports`.
