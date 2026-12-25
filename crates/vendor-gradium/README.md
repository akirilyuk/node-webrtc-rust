# vendor-gradium

Gradium streaming TTS (`default` model; TTS only, no STT in nwr) for `@node-webrtc-rust/sdk` VoiceAgent.

## Docs

|               | URL                                                                              |
| ------------- | -------------------------------------------------------------------------------- |
| TTS WebSocket | [tts-websocket](https://docs.gradium.ai/api-reference/endpoint/tts-websocket.md) |
| Lifecycle     | [WebSocket lifecycle](https://docs.gradium.ai/guides/websocket-lifecycle.md)     |
| Regions       | [Data residency](https://docs.gradium.ai/guides/data-residency.md)               |
| Release notes | [2026-12](https://docs.gradium.ai/guides/release-notes/2026-12.md)               |

## Environment

| Variable          | Use                                                         |
| ----------------- | ----------------------------------------------------------- |
| `GRADIUM_API_KEY` | `x-api-key` header on the upgrade. Never sent in a message. |

## Streaming decisions (TTS)

| Choice    | What we implemented                                                                                                 | Why                                                                      |
| --------- | ------------------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------ |
| Transport | `wss://api.gradium.ai/api/speech/tts`; `endpoint` may be `https://eu.api.gradium.ai` or `https://us.api.gradium.ai` | Documented endpoint and pinned regions (same key and routes).            |
| Flow      | `setup` first, wait for `ready` (10 s), `text`, `end_of_stream`, read `audio` until the server's `end_of_stream`    | Documented lifecycle; a frame before `setup` closes with 1002.           |
| Sockets   | One socket per synthesis                                                                                            | `close_ws_on_eos` defaults to true: the server closes after the request. |
| Audio     | `output_format: "pcm"` = 48 kHz s16le mono, base64 in `audio` frames; converted to 48 kHz stereo                    | Documented format, no resampling needed.                                 |
| Voice     | Required (`tts.voice`); list ids with `GET /api/voices/?include_catalog=true`                                       | No default voice is documented.                                          |
| Models    | `default` (default), `gradium-tts-beta-202611`                                                                      | Catalog. `full-duplex-tts` needs a speaker id per text: excluded.        |
| Errors    | `error` frame (message, code) is terminal; a close before `end_of_stream` is an error                               | Never report a cut-off utterance as complete.                            |
| Timeouts  | connect 10 s, ready 10 s, first audio 15 s, idle between audio frames 10 s                                          | `infra.unbounded-external-wait`.                                         |
| Cancel    | The cancel flag closes the socket (no cancel message is documented)                                                 | The audio so far is returned, not an error.                              |

## Tests

```bash
cargo test -p node-webrtc-rust-vendor-gradium --features live --lib --test mock_server_test -- --test-threads=1
```

Live (needs `GRADIUM_API_KEY`; CI: `.github/workflows/vendor-live-gradium.yml`):

```bash
cargo test -p node-webrtc-rust-vendor-gradium --features live --test live_test -- --test-threads=1
```

## Transport

Config: `tts.transport`: `auto` (default) or `websocket`. Allowed values come from the catalog `ttsTransports`.
