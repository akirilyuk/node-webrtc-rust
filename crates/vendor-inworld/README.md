# vendor-inworld

Inworld Realtime STT-1.5 streaming (STT only, no TTS in nwr) for `@node-webrtc-rust/sdk` VoiceAgent.

## Docs

|               | URL                                                                                                    |
| ------------- | ------------------------------------------------------------------------------------------------------ |
| Streaming STT | [WebSocket API](https://docs.inworld.ai/api-reference/sttAPI/speechtotext/transcribe-stream-websocket) |
| Turn control  | [Turn detection](https://docs.inworld.ai/stt/turn-detection)                                           |

## Environment

| Variable          | Use                                                                             |
| ----------------- | ------------------------------------------------------------------------------- |
| `INWORLD_API_KEY` | `Authorization: Basic <key>` on the upgrade (the Portal key is already Base64). |

## Streaming decisions (STT)

| Choice    | What we implemented                                                                                               | Why                                                                           |
| --------- | ----------------------------------------------------------------------------------------------------------------- | ----------------------------------------------------------------------------- |
| Transport | `wss://api.inworld.ai/stt/v1/transcribe:streamBidirectional`                                                      | Documented streaming endpoint.                                                |
| Models    | `inworld/inworld-stt-1.5` (default), `inworld/inworld-stt-1`                                                      | Catalog (`packages/voice-catalog/catalog/vendors.json`).                      |
| Audio     | `LINEAR16`, 16 kHz mono, `audioProtocol: BINARY`                                                                  | Raw PCM binary frames, no envelope.                                           |
| Turns     | `vadThreshold: 0` (manual); `endTurn` finalizes, `closeStream` once on stop                                       | Finals come only from the client's `endTurn`, so VoiceAgent owns turn taking. |
| Events    | `result.transcription` (`isFinal` false = replace the interim); `speechStarted`, `speechStopped`, `usage` ignored | Documented message shapes.                                                    |

A manual-mode turn is capped by the server at about 30 s. `finalize_utterance` waits at most 5 s for the answer to `endTurn`.

## Tests

```bash
cargo test -p node-webrtc-rust-vendor-inworld --features live --lib --test mock_server_test
```

Live (needs `INWORLD_API_KEY`; CI: `.github/workflows/vendor-live-inworld.yml`):

```bash
cargo test -p node-webrtc-rust-vendor-inworld --features live --test live_test -- --test-threads=1
```

## Transport

Config: `stt.transport`: `auto` (default) or `websocket`. Allowed values come from the catalog `sttTransports`.
