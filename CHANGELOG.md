# Changelog

All notable changes to this project are documented here.

Format loosely follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/).

---

## [Unreleased]

## [0.36.1] - 2027-01-01

### Changed

- **fishaudio:** Every Fish Audio TTS request now carries a `reference_id`. Without one, Fish can speak in a different voice on each request. The order is the project voice (`tts.voice`), then `FISH_VOICE_ID`, then the new catalog default voice "Sarah" (`933563129e564b19a115bedd57b7406a`, `defaultTtsVoice` of `fishaudio` in the voice catalog). `reference_id` is no longer omitted.

## [0.36.0] - 2027-01-01

### Changed

- **vendor-fishaudio:** Fish Audio speech-to-text uses `transcribe-2-pro`. Fish retired `transcribe-1` on 2026-12-31; configs with the old name keep working and are sent as `transcribe-2-pro`.
- **voice-catalog, speech:** OpenAI Live sessions (`gpt-live-1.2`) without a `delegateModel` now hand questions and tool calls to `gpt-6-luna` instead of `gpt-6.3-astra`. Luna costs $0.10 per 1M input tokens and $0.50 per 1M output tokens, Astra $8 and $40. Set `delegateModel: 'gpt-6.3-astra'` to keep the old model, for example for complex tool use.

### Removed

- **vendor-fishaudio:** the Fish Audio model `s3-pro-free`. On 2027-01-01 Fish sent the first audio after 83 to 90 s, too slow for a voice agent. A config that names it now fails with an error that lists the allowed models. Use `s3-pro`.

### Fixed

- **vendor-fishaudio:** speaker markers such as `<|speaker:0|>` are removed from Fish transcripts, and a text that holds only markers counts as an empty transcript.
- **vendor-fishaudio:** a refusal on the Fish TTS WebSocket is reported with Fish's message instead of a 15 s first-audio timeout.
- **speech:** Realtime voice agents of a vendor without transcript finals (OpenAI Live): a tool call that came while the answer to the previous question was still playing no longer merges both questions into one user final, and a late word joins the question it belongs to instead of the newest one. The record of finals already sent follows the history cap.
- **speech:** Realtime voice agents of every vendor: the conversation items of an interruption are emitted before the playback report, so they are no longer lost when the session stops while the report is stalled.
- **speech:** Realtime voice agents of a vendor without transcript finals (OpenAI Live, `gemini-live-1`): the last word of a question that arrives just after the tool call is now part of the one user final, instead of a second final of its own. For this, a tool call that comes within 400 ms of the caller's last transcript text is held until that text is 400 ms old, and for at most 400 ms, so such a tool can start up to 400 ms later. Vendors with transcript finals are not affected.
- **speech:** One question now gives one user item in `getConversation()` when a speech-to-speech model starts to answer before the transcript of the question is complete. Before, each later piece of that transcript and its final added an item of their own; `gemini-live-duplex-1` did this on every turn, and `gpt-realtime` and Fish Audio could. The late text and the final now update the first item, and `conversation_item` is emitted again with the same `id`. A final of the agent's transcript that arrives after the end of its speech or after an interruption updates the finished item in the same way.

## [0.35.0] - 2026-12-31

### Added

- **sdk, speech:** Spoken-language detection can run in a speech pod instead of the process that holds the call. `languageId` takes `endpoint`, `apiKey` and `timeoutMs` (default 2500): with an endpoint set, the detection goes to that pod and no Whisper model is loaded locally. When the pod is slow or unreachable the call goes on, and `language_id_skipped` reports it. Without an endpoint nothing changes.

### Changed

- **speech:** The local allowlist scorer of the language detection computes its spectrum with an FFT, which takes less CPU. The detected languages and scores stay the same.

### Fixed

- **speech:** `gemini-live-duplex-1` now emits `agent_speaking_end`. The model streams audio without a break, also while it is silent, and that silence was played as speech, so the agent counted as speaking until the session ended. The adapter now drops the silence between two answers: after 400 ms once the transcript of the answer is complete, after 3 s when it is still open. Pauses inside an answer are kept.
- **speech:** `gemini-live-1` sessions with tools no longer fail at the start with `Unknown name "additionalProperties"`. Tool parameters are now sent as `parametersJsonSchema`, the field that takes JSON Schema, so schemas from `defineTool` pass unchanged.

## [0.34.5] - 2026-12-30

### Fixed

- **helpers, bindings:** A reply no longer stays late after a CPU stall. When the mix pump of a listener was held up for more than 80 ms, it gave up the overdue 20 ms slots but kept the reply's frames queued, so every stall moved the rest of the reply further back. The pump now remembers the slots a reply lost and pays them back with at most one extra frame per tick. No frame is dropped, and a barge-in or a pause clears what is owed. The pump also keeps its 20 ms slot grid after a stall; before, each long stall moved it by up to 20 ms. This applies to the native pump and the JavaScript pump.

## [0.34.4] - 2026-12-29

### Fixed

- **sdk:** Calls to `setSttEnabled`, `setLanguageId`, `beginSttHold`, `cancelSttHold` and `updateStt` now take effect in the order they are made, also when they are not awaited. `releaseSttHold` and `replayLastUtterance` start after the earlier calls, but later calls do not wait for them. `updateTts` keeps its own order, and `setSharedReplyActive` too; neither waits for the others. A slow `updateStt` holds up none of the later calls. With `cancelInflight`, `updateTts` cancels the `sendTextToTTS` calls made before it; sends made after the call stay queued, but one whose synthesis has already started when the update runs is still cut off. Before, `setSttEnabled(false); setSttEnabled(true)` could end with STT off, `beginSttHold(); cancelSttHold()` could reject the cancel and leave the hold active, and `beginSttHold(); releaseSttHold()` could reject the release. `await releaseSttHold()` before the next `beginSttHold` or `cancelSttHold`.
- **sdk:** The calls of a `ConferenceRoom` (`listParticipants`, `muteParticipant`, `unmuteParticipant`, `setMixingEnabled`, `isMixingEnabled`, `kickParticipant`, `handleSignalingMessage` and `close`) now run in the order they are made, also when they are not awaited. Before, `setMixingEnabled(false); setMixingEnabled(true)` could end with mixing off.
- **speech:** After a `stop()` that gave up on a stuck speech recognition or playback worker, that worker could still act in the next session of the same agent. It could emit a late transcript or STT error of the old call, report the new playback as ended, or flush the new session's audio when its stuck write failed. These late actions are now dropped.
- **speech:** An STT config that was applied just before `stop()` is no longer lost when the agent starts again: the new session uses it, and the old session's `stt_config_updated` event does not appear in the new one. An STT config set with `updateStt` while `stop()` runs is no longer replaced by an older update that was still being applied; before, the agent could go back to the older config at the second start after it. A flushed playback that ends late no longer marks the audio buffer of a newer reply as idle; `waitTtsPlaybackIdle` and a blocking `sendTextToTTS` use that check. Audio that was being written during a flush is no longer counted as played audio of the next reply.

## [0.34.3] - 2026-12-29

### Added

- **helpers:** `SessionPod.extendIdleGrace(sessionId, graceMs)` keeps the empty slot of one session open longer than `rejoinGraceMs` after its last client left. A server can call it from `onPeerDisconnected` when it knows that somebody will still join, for example a reloaded page that was turned away while its old connection was up. It applies to that one loss only; without a call nothing changes.

## [0.34.2] - 2026-12-29

### Fixed

- **helpers:** A speech-to-speech session whose caller never answered the server's re-offer ran until the answer timeout, and its `SessionPod` slot stayed open for the never-connected grace after that (about 90 s after the loss with the defaults). The session now stops 8 seconds after its reconnect window (`transportDisconnectGraceMs` + `realtimeParkMs` after the loss, so 23 s after the loss with the defaults) and the empty slot closes right away. A caller who joins again and answers late still continues the conversation.

## [0.34.1] - 2026-12-29

### Added

- **helpers:** `isPeerSignalingJoined(peerId)` on the host and `isPeerSignalingJoined(roomId, peerId)` on `SessionPod` tell whether a peer's signaling is still joined. `isPeerTransportUp` can stay true for some seconds after a page was reloaded; combine the two.

### Fixed

- **helpers:** `SessionPod` now accepts `controlChannelProtocol` and passes it to the session host of every room. The option already existed on `VoiceAgentSessionHost`, but a server built on `SessionPod` had no way to set it, so clients always saw an empty protocol on the control data channel.

## [0.34.0] - 2026-12-28

### Added

- **helpers:** `VoiceAgentSessionHost` takes a new option, `controlChannelProtocol`. It sets the
  sub-protocol of the control data channel the host creates for each client. The client reads it as
  `RTCDataChannel.protocol` when the channel arrives, before any message, so a host can announce a
  capability that way. Without the option the protocol stays empty, as before.
- **helpers:** `realtimeHandler.onRealtimeStartFailed(ctx, { message })` on `VoiceAgentSessionHost` and `SessionPod`. It is called once when the speech-to-speech agent could not be started, usually because the vendor session could not be created or opened, with the peer's own context, so the host app can tell the caller and end the session. `message` has the API key and key-like values removed and is cut to 500 characters. It is not called when the peer left or was replaced, or when no mic track arrived.
- **sdk:** `RealtimeVoiceAgent.detachMedia()` and `resume({ outboundTrack, inboundTrack, ... })` move a running speech-to-speech session to a new peer connection. The provider session and the conversation are kept, and agent audio that was not played yet plays after the resume. `isRunning()` tells whether the session is still open.
- **helpers:** A speech-to-speech peer that loses its connection and comes back within the rejoin window continues its conversation. `SessionPod` and `VoiceAgentSessionHost` keep the running agent for `realtimeParkMs` (the pod uses `rejoinGraceMs`) and move it to the new connection; `realtimeHandler.onRealtimeResumed` fires. A new join needs a verified peer key for this (`SignalingServer({ protectPeerIds: true })` and a client that repeats its `peerKey`). Any other join gets a new session, as before.
- **helpers:** `isPeerTransportUp(peerId)` on the host and `isPeerTransportUp(roomId, peerId)` on `SessionPod` tell whether a peer's connection is up.
- **signaling:** `peer-joined` carries `peerKeyVerified: true` when a server with `protectPeerIds` matched the join's `peerKey` with the key it had already recorded for that peer id in the room.

### Fixed

- **helpers:** The "Failed to start VoiceAgent" and "Failed to connect client" log lines now carry the session id and the peer id, and no longer print the raw error object; API keys in the error text are redacted.
- **core:** The offering side waited 500 ms (the webrtc-rs default) before it nominated an ICE pair
  with a server-reflexive candidate, so a client behind NAT took about 600 ms from ICE `checking` to
  `connected`. nwr now sets that wait to 0 for every peer connection; a working host pair still wins
  on priority. `NWR_ICE_SRFLX_ACCEPTANCE_MIN_WAIT_MS` (integer, 0 to 5000) overrides it; any other
  value logs a warning and uses 0. Host, peer-reflexive and relay waits keep their defaults.
- **sdk:** A data channel received through `ondatachannel` always reported `protocol === ""`, even
  when the remote peer had created it with a sub-protocol. It now reports the value the remote
  announced. Channels you create keep reporting the `protocol` you passed.

## [0.33.3] - 2026-12-26

### Fixed

- **speech-to-speech:** `RealtimeVoiceAgent` never emitted `user_transcript_final` or
  `agent_transcript_final` with OpenAI `gpt-live-*` and Gemini models. Gemini Live Interactions marks
  the end of a transcript, which is now the final. OpenAI Live and Gemini BidiGenerateContent send
  transcript deltas only, so nwr derives one final per turn, before the turn's tool call and
  `conversation_item`, and also when the session ends in the middle of a reply. The derived user
  final comes when the agent's turn ends or a tool is called. Where one
  caller turn ends and the next begins is an nwr heuristic for these models. With OpenAI Live, words
  the caller says after the agent has finished start a new turn only after a pause of at least
  1000 ms since their earlier words, and words spoken over the agent join the previous turn.
- **speech / voice-catalog:** A Soniox speech-to-speech session without a `voice` no longer fails to start with "soniox omnio needs a voice id". Soniox requires a voice and has no default of its own, so the catalog now has one (`defaultS2sVoice('soniox')` is `Emma`) and the adapter sends it when `voice` is unset.
- **speech:** The local sherpa-onnx streaming STT encoder was loaded twice on every recognizer create, because sherpa builds a throwaway ONNX Runtime session to read `model_type` when none is set. nwr now reads `model_type` from the encoder file's metadata (about 1 ms, five known values only) and passes it, so the model loads once. Measured on `kroko-en`, macOS arm64: load 758-850 ms down to about 400-460 ms, same transcripts. An unreadable or unknown value falls back to the old behaviour.

## [0.33.2] - 2026-12-25

### Fixed

- **speech:** `RealtimeVoiceAgent` dropped caller audio that arrived while the provider session
  was still opening (`processInboundPcm` / `pushInboundPcm` rejected it as not running). It now
  holds up to 5 s of that audio, dropping the oldest frames past that with one warning, and sends
  it to the vendor first and in order once the session is open. `stop()` or a failed `start()`
  discards it.
- **sdk:** `RealtimeVoiceAgent.start()` began reading the caller only after the provider session
  had opened, which can take seconds. The audio queued behind the receiver meanwhile then reached
  the mix graph in one burst ("source queue full … merging oldest frames") and the vendor late.
  Reading now starts together with the open; a failed start stops the inbound loop again.

## [0.33.1] - 2026-12-25

### Added

- **signaling:** `SignalingClient` now emits `disconnected` with the WebSocket close `(code: number, reason: string)`. Listeners that take no arguments keep working.

### Fixed

- **helpers:** `SessionPod` uses one signaling peer key for its lifetime instead of a new key for every prepared session. With `protectPeerIds` on the signaling server, a session that was torn down and prepared again while a client stayed in its room is now accepted, where it was closed with 1008 (`peer id in use`) before.
- **helpers:** `SessionPod` waits before it reconnects an agent signaling socket that the server closed with code 1008: 1 s, doubling to 30 s, reset after a connection stayed open for 10 s. Other close codes still reconnect at once. Teardown cancels a pending reconnect.

## [0.33.0] - 2026-12-25

### Added

- **helpers:** `VoiceAgentSessionHost` runs speech-to-speech sessions. Set `realtimeConfig` (or an async `realtimeConfigForPeer`) and each peer gets a `RealtimeVoiceAgent` instead of a `VoiceAgent`, on the same outbound track, native inbound reader and mix graph. Events go to `realtimeHandler.onRealtimeEvent(peerId, event, agent)`; `getRealtimeAgent(peerId)` returns a peer's agent for `submitToolResult`. The agent is stopped on peer leave and host stop. `voiceConfig` is now optional; setting it together with a realtime option, or `ttsBroadcast` with one, throws in the constructor. The pipeline path is unchanged. `SessionPod` accepts the same options and adds `getRealtimeAgent(sessionId, peerId)`.
- **sdk / bindings / speech:** `provider: 'mock'` for `RealtimeVoiceAgent`, an offline scripted speech-to-speech provider for tests, registered like the `mock` STT/TTS vendors (`MockS2s::scripted`, see `crates/vendor-mock/README.md`). `RealtimeVoiceAgent.start` takes `inboundMode: 'native' | 'js'`; `'js'` reads `readSample` in the SDK and pushes frames through the new native `pushInboundPcm`, so a wrapped `readSample`, `NWR_NATIVE_INBOUND=0` and a JS mixer work like they do for `VoiceAgent`.
- **sdk / speech:** `RealtimeVoiceAgent` in `@node-webrtc-rust/sdk/voice` for speech-to-speech models: one model hears the caller and answers in audio, with function tools (a `handler` per tool, or `submitToolResult`), per-type events, an async `events()` iterator and a conversation history (`getConversation()`, `conversation_item` events) that records what was played and interrupted. Providers: `openai` (`gpt-live-1.2`, `gpt-live-1.1`, `gpt-realtime-2.1`, `gpt-realtime-2.1-mini`), `fishaudio` (`realtime-1-mini`), `gemini` (`gemini-live-1`, `gemini-live-duplex-1`), `meta` (`muse-realtime-voice-1.0`) and `soniox` (`omnio-v1`), each in its own crate (`vendor-s2s-openai`, `vendor-s2s-fishaudio`, `vendor-s2s-gemini`, `vendor-s2s-meta`, `vendor-s2s-soniox`). Keys come from the config or from `OPENAI_API_KEY`, `FISH_API_KEY`, `GEMINI_API_KEY`, `META_MODEL_API_KEY` and `SONIOX_API_KEY`. New example `realtime-voice-agent`. `VoiceAgent` is unchanged.
- **speech:** four new vendors. STT: `inworld` (Realtime STT-1.5 WebSocket, `INWORLD_API_KEY`), `soniox` (real-time `stt-rt-v6` WebSocket, `SONIOX_API_KEY`) and `speechify` (Homer dictation WebSocket, English only, private beta, `SPEECHIFY_API_KEY`). TTS: `gradium` (streaming WebSocket, `GRADIUM_API_KEY`, a `voice` id is required). New crates `vendor-inworld`, `vendor-soniox`, `vendor-speechify` and `vendor-gradium`, `SttVendor` / `TtsVendor` variants, NAPI enums, SDK provider unions, `voice-catalog` entries, and the `inworld`, `soniox`, `speechify` and `gradium` example presets (`start:live:<id>`). Default models come from the catalog.
- **speech:** new models on existing vendors. Deepgram Flux STT (`flux-general-*` over `/v2/listen`); ElevenLabs `eleven_v4` and `eleven_v4_turbo` (Text to Dialogue socket, websocket transport only) and `scribe_v3_live`; Mistral Voxtral 3.1 (`voxtral-mini-transcribe-realtime-3-1`, `voxtral-mini-tts-3-1`) plus batch STT (`voxtral-mini-transcribe-3-1`, `voxtral-small-transcribe-3-1`, `POST /v1/audio/transcriptions`); Fish Audio `s3-pro` and `s3-pro-free`. For Mistral STT, `transport` `auto` or unset follows the model: batch ids use `http`, realtime ids use `websocket`.
- **speech:** `speechify` STT is finals only: `emits_partials()` is now false and the `dictation.partial` preview is no longer forwarded. Speechify documents the preview only for a long dictation ("A short dictation may have no preview before it ends"); the live run got none for a 4.7 s phrase, so the voice agent's no-partial listen timeout and `bargeIn.requireSttPartial` must not wait for one.

## [0.32.0] - 2026-12-25

### Added

- **signaling:** `SignalingServer` option `protectPeerIds`. When `true`, the first join of a peer id that carries a `peerKey` binds the id to that key for the room's lifetime. A later join of that id without the same key is closed with code 1008 (`peer id in use`) and the existing peer is kept. A room records at most 1024 keyed peer ids; a new keyed id beyond that is closed with 1008 (`too many peers`). Default `false`: unchanged.
- **signaling:** `SignalingClient` sends a `peerKey` on every join: the new `peerKey` option, else a random 32-byte hex value made once per client instance, so reconnects of one instance keep the same key. A `peerKey` option outside 16-256 characters from `A-Z a-z 0-9 _ -` throws a `TypeError`. The key is never forwarded to other peers, emitted in events or put in error metadata.

### Security

- **signaling:** With `protectPeerIds`, a client that knows another peer's id (peer ids are announced to every room member) can no longer join with it to close that peer's socket and take its slot.

## [0.31.2] - 2026-12-23

### Fixed

- **speech:** Noise suppression no longer runs on digital silence. After 100 ms of all-zero input
  (a muted microphone, for example) the silence is passed through. On x86 CPUs the filter needed
  several times more CPU for exact silence than for speech.

### Security

- **signaling:** requires `ws` 8.23.4 or newer (memory-exhaustion fixes in `ws`).

## [0.31.1] - 2026-12-22

### Added

- **mixer / bindings / sdk / helpers:** A render that finds no new tick (a pump that runs ahead of the clock) is
  counted as `listenerRepeated` in the mix stats and as the `listener_repeated` outcome of
  `voice_mix_frames_total`, instead of repeating the previous frame uncounted.

### Fixed

- **mixer:** After a gap the mix clock resynced off its 20 ms grid, so a listener pump on another render phase could
  render the same tick twice and play a frame again. The clock now keeps its grid when it resyncs.
- **bindings / sdk / helpers:** `pauseNativePump` queued its pause only when the returned promise was first polled, while `resumeNativePump` queued synchronously. Calling `pauseNativePump` and then `resumeNativePump` without awaiting the pause could deliver the resume first and leave the pump paused for good (also through `AudioMixGraph.pauseNativePump` and `ClientAudioMixer.pauseMixPump` / `pauseAllMixPumps`). The pause is now queued when `pauseNativePump` is called; only the wait for its acknowledgement is asynchronous. The TypeScript signature is unchanged. `burstNativePump` queues its burst the same way, so a `resumeNativePump` called right after it cannot overtake it.
- **speech / bindings:** `VoiceAgent.start()` called while `stop()` was still running was accepted and could run
  against the half-stopped session. `start()` now waits for the running `stop()` (which stays bounded) and then
  starts a clean session. A `start()` that fails, or whose future is dropped, leaves the agent stopped instead of
  half running.
- **speech:** `stop()` now ends what belongs to the stopped session: finals still waiting for their speaker verdict
  (woken and bounded, so they never block later events), the replay snapshot, a language-ID result of the open
  utterance (waited for within its bound, a later one is dropped), and the speaking state of a playback that an
  unhealthy stop aborted. No event of the old session is emitted after `stop()` returned.
- **bindings:** The voice agent's `stopped` flag follows the order in which the native `start()`/`stop()` calls ran,
  also when calls overlap.

## [0.31.0] - 2026-12-21

### Added

- **signaling:** `SignalingServerOptions.verifyUpgrade` lets a server refuse WebSocket upgrades from callers it does not trust. It runs before the handshake in both server modes; `false` or a throw answers HTTP 403.
- **signaling:** `SignalingServerOptions.requireJoinedSender` (default `false`) forwards `offer`, `answer` and `ice-candidate` only from a socket that is currently joined to that room, and sets their `peerId` to the joined id.
- **signaling:** `SignalingClientOptions.headers` sends extra HTTP headers on the upgrade request (Node only).
- **helpers:** `SessionPodOptions.signalingHeaders` sends extra headers on every session's signaling upgrade, including reconnects.

## [0.30.4] - 2026-12-21

### Added

- **speech / sdk:** `releaseSttHold` resolves with `{ holdOutcome, bufferedMs, droppedMs }` (Rust `release_stt_hold` returns `SttHoldRelease`; NAPI `JsSttHoldRelease`). New outcome `released_empty` (on the result and on `stt_hold_ended`): `replay: true` fed nothing and no utterance was open, so no replay final follows. `SttHoldOutcome` includes it and `SttHoldRelease` is exported.

### Fixed

- **speech:** An STT hold begun after an utterance had closed, but before its final arrived, held no audio: the old STT's final was ignored while held and the replay after the swap fed nothing, so the caller's sentence was lost. The hold now takes over the closing utterance's audio, and the replay after the swap produces its final with `replay: true` and `replacesUtteranceId`. When the old STT's own final is still pending at release or cancel, the audio is not fed twice.

## [0.30.3] - 2026-12-20

### Fixed

- **core:** A `LocalAudioTrack` added to a second `RTCPeerConnection` while the first one was still open sent no audio on the second connection, also after the first had closed, and the remote `ontrack` never fired. The newest connection now gets the audio, and closing or removing the track from one connection does not affect the others. An older connection that is still open is silent meanwhile. It continues, without a gap in its RTP sequence numbers, when the newest one closes or the track is removed from it.
- **core:** `replaceTrack` on a connection that was never negotiated no longer takes the audio of a track that is playing on another connection.

## [0.30.2] - 2026-12-20

### Fixed

- **stats:** `getStats()` reported `relayProtocol: "udp"` for every candidate. A local relay candidate now reports how it reaches its TURN server: `udp` or `tcp`. Other candidates, local and remote, no longer have the `relayProtocol` field.
- **ice:** When a TURN server did not answer a permission request, the client treated the permission as granted. The first datagrams to that peer were lost, and if the channel bind that follows stayed unanswered too (in a test, an outage of 18 s), the peer could not be reached for at least 30 s. The client now asks again with the next datagram.
- **speech:** Fixed several problems when a voice agent is stopped and started again on the same instance. Before, a turn after which no more audio arrived could stay without its final, because the end-of-turn timer did not run again. Speech that went on over the restart was not heard. An audio frame or a transcript that was still being processed at `stop()` could cause a `user_stt_not_found` or a final with the old words after the restart, and an STT hold begun right after it could replay the old audio. `stop()` now waits for such a frame or transcript, for a limited time.

## [0.30.1] - 2026-12-19

### Fixed

- **speech:** End-of-turn timing changes when the caller speaks over the agent and the first STT partial arrives
  just after they stopped, while the STT gate hold (`sttGateHoldMs`) is still running. The end-of-turn timer was
  lost in that case, so the final normally came only after the agent's playback had ended and more inbound audio
  had arrived. It now comes after `utteranceFinalizeTimeoutMs`, counted from the end of the hold, even while the
  agent is still speaking. Turns that end while the agent is silent are unchanged.
- **speech:** With `sttGateHoldMs: 0`, the final of an utterance whose partial arrived before the end of speech no longer waits for the end of the agent's playback. The end-of-turn timer is now armed when speech ends.
- **speech:** With `splitOnSpeakerChange`, a short caller phrase right after another voice could stay in the
  other voice's part when it fell across two check windows. When a window scores just under the threshold and the
  search in it finds no caller audio, the next window is now searched as well, whatever it scored.
- **ice:** A peer that can only connect through a TURN server more than about 100 ms away (round trip) never connected. A relay that did connect could lose datagrams while its permission, channel or allocation was refreshed, from a round trip of about 50 ms. The agent cancelled each send after 100 ms, and with it the request to the TURN server that the send was waiting for. Relay sends now go through a queue and one worker, so a caller that gives up no longer cancels the request. A datagram that waits longer than 3 s in the queue is dropped.
- **speech:** `stop()` now discards the utterance that was still open. Before, a voice agent that was stopped and started again finished that old utterance and emitted its final. A final that was already waiting for its speaker verdict, and a language-ID result that was already running, still arrive.

## [0.30.0] - 2026-12-15

### Added

- **speech:** `VoiceAgent.setLanguageId({ enabled })` switches spoken-language ID on or off during a call,
  from the next utterance. Enabling needs `languageId.modelPath`. An utterance in progress when language ID
  is switched emits no LID event, except the result of an identify that was already running
  (`user_language`, or `language_id_skipped` with `undetermined`). Disabling drops its buffered audio.

### Changed

- **core:** Updated webrtc-rs from 0.17.1 to 0.17.4. The vendored `dtls`, `webrtc`, `webrtc-ice` and
  `webrtc-sctp` copies under `third_party/` are rebased on 0.17.4 and now carry only the changes the
  published crates still lack. The DTLS final-flight resend and the bound on STUN writes are upstream.
- **core:** The SDP now advertises `a=max-message-size:65536`, and a data channel message of 65,536 bytes
  is accepted (65,535 was the limit before).
- **core:** SCTP packets are at most 1191 bytes (was 1228), so they fit paths with a 1280-byte MTU.
- **core:** `turn:` ICE servers with `?transport=tcp` now produce relay candidates. `turns:` servers are
  still skipped, because no TLS configuration is set.
- **core:** ICE servers passed to `setConfiguration` apply at the next gathering, for example an ICE restart.
  They were stored but never used.
- **core:** ICE consent checks are now sent while media flows.
- **core:** TURN servers that have only an IPv6 address now work over UDP.
- **security:** The DTLS crate uses p256 and p384 0.14, which fixes RUSTSEC-2026-0387.

### Fixed

- **core:** A data channel message that arrived before a local `close()` is now delivered before the
  `close` event. It could be dropped before.
- **core:** An empty data channel message no longer closes the channel.
- **core:** An offer without a BUNDLE group is no longer answered with every media section rejected. The
  first section is accepted if it is audio or video with `a=rtcp-mux`, or a data channel; the others are
  rejected.
- **core:** With trickle ICE, a connection no longer waits about one second for nomination when the peer's
  checks arrive before its candidates.

## [0.29.3] - 2026-12-15

### Fixed

- **vendor-cluster-speech:** A synthesis start that a service mesh proxy refused with `PERMISSION_DENIED`
  `Access denied` (the pool had no live backend yet) failed at once. It now waits and retries like
  `UNAVAILABLE`, up to `SPEECH_TTS_OPEN_WAIT_MAX_MS`. Other `PERMISSION_DENIED` messages still fail at once.

## [0.29.2] - 2026-12-13

### Fixed

- **release:** 0.29.1 was tagged but never published: its release run failed when a native binding cache
  download stalled on the CI runner. 0.29.2 is the first published release with the `addTrack` fix listed
  under 0.29.1. The release workflow now retries a stalled cache restore and compiles the target if it still fails.

## [0.29.1] - 2026-12-13

### Fixed

- **core:** An answerer that called `addTrack` after applying a remote offer answered `a=recvonly`, so the
  offerer never received its media. `addTrack` now reuses the offered transceiver of the same kind when its
  sender has no track and has never sent, as browsers do. A receive-only transceiver created earlier (for
  example by `addTransceiver('audio', {direction: 'recvonly'})`) is also reused instead of adding a second
  m-line. `webrtc` 0.17.1 is vendored under `third_party/webrtc` with this one patch.

## [0.29.0] - 2026-12-11

### Changed

- **sdk:** `RTCPeerConnection.close()` / `closeAsync()` now set every data channel of the
  connection to `readyState === 'closed'` at once and fire no `close` event on them, as the W3C
  spec describes. Code that waited for a channel's `close` event after closing the peer connection
  will no longer see it. Events emitted by the core after `close()` returns are not delivered.
- **sdk:** A local track's write tee (`setWriteSampleTee`) is not tied to one peer connection and
  still keeps the process alive until it is cleared with `null`.

### Fixed

- **core:** A large ordered data channel message (87,381 bytes or more) whose send was cancelled
  part-way, because its channel closed, could leave the start of the message in the association's
  send queue without its end. Once sent, it held back the unordered messages of every other channel
  on the same peer connection until another ordered message ended. The vendored `webrtc-sctp` 0.17.1 now queues either the whole message or none of it.
- **core:** `DataChannel::close` on a channel whose transport stopped draining could wait forever.
  The native close is now bounded by `DATA_CHANNEL_CLOSE_BOUND` (5 s) and returns
  `CoreError::DataChannelCloseTimeout`, logged with `waitedMs`. The JS `close()` still resolves.
- **bindings:** A closed `RTCPeerConnection` kept the Node.js event loop alive, so a process
  that created one never exited on its own, even after `closeAsync()`. Every event forwarder held a
  referenced threadsafe function that was released only when the WebRTC core dropped its sender,
  and the core keeps those senders after close. Closing a peer connection now ends its forwarders
  (and those of its data channels, remote-track read tee and DTMF listener) once the events queued
  before the close are delivered.
- **core:** A data channel read could wait forever when the peer's stream reset landed between
  the read's empty-queue check and its wait, so the channel's close never completed. The vendored
  `webrtc-sctp` 0.17.1 now registers for the wakeup before checking the queue.

## [0.28.1] - 2026-12-10

### Fixed

- **core:** A message sent right before a data channel close could be dropped by the receiver.
  When the peer's stream reset was processed before the receiving channel read the message
  that had already arrived, the read reported end of stream and the message was lost (for
  example a final "goodbye" sent just before `close()`). The vendored `webrtc-sctp` 0.17.1 now
  reads every message already received before it reports end of stream.
- **core (sherpa):** every new local Sherpa STT utterance stream now starts with 100 ms of silence (`STREAM_LEAD_IN_MS`). The Kroko English streaming model could return no text for an utterance whose speech began at the stream's first sample, which happens after a speaker split, a retained short burst or a quick follow-up. The first partial of an utterance now needs 100 ms more audio; finals are unchanged beyond at most one decode step.

## [0.28.0] - 2026-12-09

### Added

- **helpers:** `VoiceAgentSessionHost.createOfferForExternal` / `applyExternalAnswer` (and the same on `SessionPod`) offer to a remote peer that answers out of band, for example a business-initiated phone call. The offer is audio only with no data channels, and transport-ready and the agent wait for `setOutboundEnabled(true)`. The answer is bounded by `answerTimeoutMs` (default `EXTERNAL_OFFER_ANSWER_TIMEOUT_MS`, 90 s). New `AcceptOfferError` codes: `no_session`, `not_offering`, `already_applied`.

### Fixed

- **bindings:** A message sent right before `RTCDataChannel.close()` could be lost, and two quick
  sends could arrive out of order. Each native `send()` and `close()` ran as its own task, so the
  close could reach the channel first. Sends now run in call order, and `close()` waits (at most
  5 s, then logs a notice) until every earlier send was handed to the channel and the send buffer
  drained. The SDK channel reports `closing` until the native close finishes. A send after
  `close()` rejects with the closed-state error.
- **bindings:** A `send()` on a data channel whose transport died (the peer closed its connection
  while messages were unacknowledged) never settled. Pending and queued sends now reject with the
  closed-state error as soon as the channel leaves `open`, and `close()` on such a channel returns
  at once instead of waiting.

## [0.27.1] - 2026-12-09

### Fixed

- **bindings:** A data channel's `onclose` could run before `onmessage` for messages that arrived ahead of the close. This happened when the remote peer sent a burst and closed while the JS thread was busy (for example under CPU throttling), because messages and the close were dispatched through separate native queues. The close is now delivered only after every message received before it has reached JS. The wait is bounded at 30 s. If the bound is hit, the close is still delivered and a notice is written to stderr.

## [0.27.0] - 2026-12-08

### Added

- **helpers:** answer mode. `VoiceAgentSessionHost.acceptOffer(peerId, offerSdp, { dtlsRole, gatherTimeoutMs })` (and `SessionPod.acceptOffer(sessionId, …)`) answers a remote SDP offer, for example a telephony gateway's call, with no signaling and no data channels. ICE is gathered fully (bounded, default 5 s) and the answer SDP is returned, so the caller sends one non-trickle answer. The agent starts on `connected` once the outbound gate is open: answer-mode peers start with the gate closed (no RTP is sent and the agent produces nothing, so the greeting is not lost) until `setOutboundEnabled(peerId, true)`. An answer-mode peer is never re-offered; a transport loss past `transportDisconnectGraceMs` closes it. `hangup(peerId)` ends it with reason `hangup`. Failures throw a typed `AcceptOfferError` (`host_closing`, `peer_exists`, `data_only`, `rejected`, `gather_timeout`) after closing anything half-built. Offer-mode peers are unchanged.
- **sdk / bindings / core:** `RTCConfiguration.dtlsRole` (`auto` | `client` | `server`, default `auto`) sets the DTLS role used when the peer answers (`a=setup:active` for `client`, `passive` for `server`; `auto` keeps the stack default, `passive` to an ICE-lite offer). An unknown value throws `InvalidDtlsRoleError` in the SDK and an `InvalidArg` error at the native boundary.
- **examples:** `voice-agent-echo-pod` `start:answer-mode` shows `acceptOffer`, the outbound gate and `hangup` against a local peer that plays the gateway.
- **helpers:** `AGENT_START_SETTLE_TIMEOUT_MS` export.

### Changed

- **sdk:** `RTCPeerConnection.gatheringComplete()` on a local **answer** without ICE credentials throws `AnswerIceCredentialsMissingError` instead of retrying with an ICE restart (an answerer cannot restart ICE). Offers still retry as before.
- **examples:** The sherpa roundtrip test phrases were requalified against the recognizer with two independent 3000-synthesis sweeps each, using exactly the criterion their record declares (similarity threshold, and `--keyword` only where the record used it). The record `stt-phrase-qualification.json` now lists each sweep in `sweepResults`, and `stt-phrase-qualification.test.ts` fails a judged phrase that missed in any of them.
- **examples:** The concurrent roundtrip leg "bravo four five six" (keyword `four`) is replaced by "just a moment please" (keyword `moment`), because "bravo" missed its keyword once in 3000 in one of the two sweeps. "wait a moment please" (keyword `wait`, 3 misses in 6000) left the record, and "just a moment please" had no miss in 2 x 3000.

### Fixed

- **helpers:** a peer that disconnects or hangs up while `VoiceAgent.start` is still running (offer mode and answer mode) no longer quarantines the session lease or asks for a pod recycle. Teardown waits for start to settle, bounded by `AGENT_START_SETTLE_TIMEOUT_MS` (30 s), then stops the agent; a start that failed counts as a clean release. Only a stop that fails, or a start that hangs past the bound, still quarantines, and a start that settles late clears that quarantine once the agent is stopped.

## [0.26.0] - 2026-12-08

### Added

- **helpers:** `setTtsSource(clientId | null, { audience })` on `ClientAudioMixer`, `VoiceAgentSessionHost` and `SessionPod` (`setTtsSource(sessionId, clientId | null, { audience })`). `audience` is `'all'` (default, behaviour unchanged: every peer hears the reply) or `'self'` (only the source peer hears it; every other listener's queue and track get no reply frame, and the source's own pump stays the only writer of its track). The same peer with a changed audience counts as a source change: the queued reply is dropped and counted in `handoverDiscardedFrames`. `ClientAudioMixer.ttsBroadcastStats()` now also reports `audience`. An unknown audience throws before any state changes; `setTtsSource(null)` resets the audience to `'all'`. Exports the `TtsAudience` and `TtsSourceOptions` types.
- **helpers:** Shared barge-in follows the audience. With `'self'` no listener's agent gets the shared-reply flag and no listener's `barge_in` flushes the reply, so other peers speaking during a private reply neither interrupt it nor produce a `barge_in`; only the source peer's own barge-in interrupts it. With `'all'` the shared barge-in is unchanged.
- **helpers:** `VoiceAgentSessionHost` and `SessionPod` take a `voiceConfigForPeer({ sessionId, peerId })` option. It is called synchronously right before each peer's agent is constructed (including a same-peer reconnect) and returns a `VoiceAgentConfig` for that peer, or `undefined` for the project `voiceConfig`. A throw logs a metadata-only warning, uses the project config and still connects the peer. This lets each caller get its own STT/TTS language before its STT stream opens.

## [0.25.0] - 2026-12-07

### Added

- **helpers:** `ttsBroadcast` option on `ClientAudioMixer` and `VoiceAgentSessionHost`, with `setTtsSource(peerId | null)`. The agent TTS of the chosen speaker peer is mixed into every peer's outbound pump (each listener reads its own queue; the pump stays the only writer of its track, pacing unchanged); TTS from any other peer is dropped and counted (`ClientAudioMixer.ttsBroadcastStats()`). Discarding the speaker's TTS (barge-in, `flushTts`) empties every listener's queue. Until a source is set, no agent TTS is heard; the source clears when that peer unregisters.
- **sdk:** `VoiceAgent.setSharedReplyActive(active)`. A multi-party listener's agent treats another agent's reply as its own playback for barge-in: the VAD barge, the STT-partial token rule, the playback guard (from the moment the flag is set) and speaker-gate held barges all apply unchanged. The barge clears the flag, so a shared reply is interrupted once.
- **helpers:** shared barge-in for `ttsBroadcast`. The host sets every listener's shared-reply flag while the speaker's agent speaks (cleared on `agent_speaking_end`, hand-over and speaker leave). A listener's `barge_in` empties every listener's queue and flushes the speaker's agent; the listener's `barge_in` is the only interrupt event (a `barge_in` the speaker's agent emits for that flush is not forwarded).
- **helpers:** `ttsBroadcast` speaker hand-over. When the speaker peer leaves, its in-flight reply is discarded from every listener queue (counted in `ClientAudioMixer.ttsBroadcastStats().handoverDiscardedFrames`), no source is set, and the new host option `onTtsSourceLost({ peerId, discardedFrames })` (SessionPod: `onTtsSourceLost(sessionId, fields)`) tells the embedder to pick a remaining peer with `setTtsSource`. The host never picks one itself. `setTtsSource` to a different peer now discards the old speaker's queued reply everywhere and returns the number of frames discarded, so two replies never overlap; setting the current source again is a no-op.
- **signaling:** Optional `resume` flag on the `join` frame (`SignalingClientOptions.resume`). Only `true` is kept; any other value is treated as absent, never rejected. The server now announces each joining peer with its validated `participantKind` and, when the join carried it, `resume: true` on `peer-joined`. `SignalingClient` passes both to `peer-joined` listeners as a second argument (`PeerJoinedInfo`). Older clients and servers ignore the extra fields.
- **signaling:** `SignalingClientOptions.participantKind` sends the join's `participantKind`.
- **helpers:** `defaultMixGroupId` option on `VoiceAgentSessionHost`: every voice peer joins that mix group when it registers, so the peers of one session hear each other (never themselves) plus the agent. `createMixGroup`, `addClientToMix` and `removeClientFromMix` now work in `voice` mode as well as `voice+data` (data-only throws `MIX_GROUPS_REQUIRE_VOICE`); the other mix APIs still require `voice+data`.
- **helpers:** `SessionPod` passes `ttsBroadcast` to each session's host and `defaultMixGroupId` as `"<prefix>:<sessionId>"` (`sessionMixGroupId`), so peers of different sessions never share a group on a pod-wide mix graph. `SessionPod.setTtsSource(sessionId, clientId | null)` picks a session's speaker.

- **sdk:** `transcribePcm(config, pcm, sampleRate, options?)` in `@node-webrtc-rust/sdk/voice` transcribes a recorded clip (a voice note, up to 10 minutes) in one call, with the same STT settings as `VoiceAgent`. The clip is resampled, sent without real-time pacing and finalized so the last word is never cut. Works with local Sherpa, OpenAI file transcription models, Groq and Azure (clips up to 60 s); vendors that only offer a realtime streaming socket reject with `unsupported_vendor`. Failures are a typed `TranscribePcmError` (`invalid_input`, `vendor_rate_limited`, `vendor_key_invalid`, `vendor_timeout`, `vendor_error`, `unsupported_vendor`) whose message never contains the API key.

### Changed

- **helpers:** `VoiceAgentSessionHost` resumes a phone peer after a signaling-only drop. When a peer re-joins with the same `peerId`, `participantKind: "phone"` and `resume: true` while its peer connection is still `connected` (ICE connected, completed or disconnected), the host re-attaches signaling to the existing session. It keeps the same peer connection, VoiceAgent, mix membership and tracks, sends no new offer, and does not call `onPeerDisconnected` / `onPeerConnected`. Any other re-join (no `resume`, a browser client, a transport that is down, failed or closed, a client hangup, or a peer already closing) replaces the peer with a fresh offer, as before. Browser clients that reconnect with a new peer connection keep working unchanged.
- **helpers:** `VoiceAgentSessionHost` never re-offers a `phone` peer after a transport loss (a SIP leg cannot take a re-offer); `transportDisconnectGraceMs` bounds its recovery and closes it if ICE does not return. Browser peers are re-offered as before.

### Fixed

- **vendor-openai:** A failed file transcription request (connect error or non-2xx response) while `poll_transcript` was waiting is now returned as an error instead of an empty result with no text and no error.

## [0.24.0] - 2026-12-07

### Added

- **core:** G.711 (PCMU/PCMA) audio passthrough. Inbound audio is decoded by the payload type negotiated for the remote track, so a peer that sends only PCMU or PCMA is decoded instead of being treated as Opus. Foreign payload types stay in sequence and do not break loss concealment.
- **core:** Outbound audio is encoded for the negotiated send codec. `LocalAudioTrack.writeSample` still takes 48 kHz stereo PCM and now produces PCMU or PCMA (8 kHz, 20 ms per 160 bytes) toward a peer that accepts only G.711, and Opus as before toward a default peer.
- **core, sdk:** RFC 4733 DTMF. `telephone-event/8000` is now negotiated, and digits received on a remote audio track are reported once per tone (`RemoteAudioTrack.onDtmf`, Rust `RemoteTrack::subscribe_dtmf`). `LocalAudioTrack.sendDtmf(digits, { durationMs, gapMs })` sends `0-9*#A-D` (`,` pauses 500 ms, at most 32) on the audio track's own RTP stream and resolves to `sent`, `invalid_digits` or `unsupported` (no telephone-event negotiated, or the audio codec is not G.711).
- **signaling:** `SignalingServer` reads the optional `participantKind` (`"browser"` or `"phone"`) of a `join` frame, emits a `join` event (`{ room, peerId, participantKind }`) and exposes `getParticipantKind(room, peerId)`. Missing or unknown values are treated as `"browser"`; the join is never rejected for it. The value is only trustworthy behind a gateway that overwrites it from verified credentials (the VoiceThere signaling-gateway does).
- **sdk:** `encodeOggOpus(pcm, sampleRate, opts?)` in `@node-webrtc-rust/sdk/voice` encodes
  s16le PCM (`Int16Array` or `Buffer`) at 8, 12, 16, 24 or 48 kHz to a complete Ogg/Opus file,
  for example a voice note. Defaults: mono, 24 kbps, 20 ms frames; `channels: 2` takes
  interleaved stereo. It is asynchronous: the encode runs off the event loop and the call
  returns `Promise<Buffer>`. At most 10 minutes of audio. It rejects with `EncodeOggOpusError`,
  whose `code` is `empty_pcm`, `invalid_pcm_length`, `unsupported_sample_rate`,
  `unsupported_channels`, `unsupported_frame_ms`, `invalid_bitrate`, `too_long` or
  `encode_failed`.
- **sdk:** `decodeOggOpus(ogg, opts?)` in `@node-webrtc-rust/sdk/voice` decodes a mono or stereo
  Ogg/Opus file to mono PCM at 16 kHz (default), 24 kHz or 48 kHz and resolves to
  `{ pcm: Int16Array, sampleRate, channels: 1, durationMs }`. Stereo is downmixed. It is
  asynchronous and runs off the event loop. Input is at most 16 MiB and 10 minutes of audio.
  It rejects with `DecodeOggOpusError`, whose `code` is `input_too_large`, `not_ogg`,
  `missing_opus_head`, `unsupported_channels`, `unsupported_sample_rate`, `too_long` or
  `decode_failed`.

### Changed

- **core:** The outbound audio track packetizes itself, so audio and telephone-event packets share one SSRC and sequence space. Opus packets are unchanged on the wire. The inbound stage seeds its decoder from the first negotiated media codec instead of always Opus.

## [0.23.5] - 2026-12-05

### Added

- **signaling:** `autoNegotiate` takes an optional `onError(error, context)` callback
  (`context`: `'peer-joined' | 'offer' | 'answer' | 'ice-candidate'`) for offers, answers and
  candidates the peer connection refused. Default: one `console.warn` line with the error name and
  message only.

### Security

- **helpers, signaling, sdk:** A malformed ICE candidate or answer from a peer, or an application
  data-channel handler that throws, no longer raises an unhandled promise rejection that stops the
  Node process (and every session it hosts). `VoiceAgentSessionHost` logs a refused candidate with
  metadata only (first 3 per peer, a total on close) and closes a peer after 8 refused candidates;
  a candidate refused while the queue is flushed after the answer no longer drops the answer.
  Application handler errors (`onDataChannelMessage`, `onDataChannelBinary`, `onSpeakRequest`) are
  logged once per peer and the peer stays connected. A rejecting `serveHttp` in
  `startMultiClientVoiceServer` now answers 500. Candidates a peer sends before its answer are
  queued up to 64; the overflow counts as refused, so a flood closes the peer instead of growing
  memory.
- **sdk:** The conference signaling bridge no longer turns a refused offer or candidate into an
  unhandled rejection when the `ConferenceServer` has no `'error'` listener: it logs one line
  (no SDP or candidate text) instead. Native room errors with no `'error'` listener are logged the
  same way instead of throwing. A failing silence tail after the remote ends its audio stream no
  longer stops the process.

## [0.23.4] - 2026-12-04

### Added

- **helpers:** `VoiceAgentSessionHost` and `SessionPod` options `answerTimeoutMs` (offer sent → answer applied, default `DEFAULT_ANSWER_TIMEOUT_MS` = 30000) and `connectTimeoutMs` (answer applied → connectionState `connected`, default `DEFAULT_CONNECT_TIMEOUT_MS` = 30000; a replacement offered after transport loss adds `transportDisconnectGraceMs`). `0` disables either bound. `PeerDisconnectReason` gains `'answer-timeout'` and `'connect-timeout'`, and `VoiceSessionHandler.onPeerSignalingLost` now receives the reason as an optional second argument.

### Fixed

- **core (sherpa):** sherpa thread pools are now capped at the number of CPUs the process may use (CPU affinity and cgroup quota). Models loaded in a small container no longer start host-sized ONNX Runtime thread pools.

- **helpers:** a client that left signaling before its transport connected (it received the offer and left before answering, or left while ICE was still checking) no longer keeps its session open forever. The transport disconnect grace closed a peer only when its connection was `disconnected`, `failed` or `closed`, so a peer stuck in `new` or `connecting` stayed in `VoiceAgentSessionHost`: the host kept counting it, its slot stayed allocated, and a `SessionPod` waiting for zero connections never tore the session down. When the grace (`transportDisconnectGraceMs`) expires, the host now also closes a peer whose client left signaling and whose transport never got established. A client still on signaling keeps today's behaviour.

- **signaling:** A peer that rejoined a room with the same peer id before its old socket closed (a reconnect without a clean close, or a half-open connection after a network change) lost its new connection. The server closed the old socket, and that socket's `close` handler then removed the room entry by peer id, which by then held the new socket, and broadcast `peer-left`. Every later offer, answer and ICE candidate for that peer was dropped while its socket stayed open. The `close` handler now removes the entry and announces `peer-left` only when the entry still holds the closing socket. Reported by Arnaud Assad ([KwalitAI](https://www.kwalitai.com)).

### Security

- **mixer:** isolated mix groups fail closed. A member left alone in a group, a member whose last allowed source left, and a client removed from its group (`removeInput`, `removeFromGroup`, or a `setGroupMembers` that drops it) now keep an empty route (hear nobody) instead of losing it and hearing every participant on the graph. `setListenerSources(listener, [])` now means "hear nobody"; `clearListenerRoutes(listener)` is the explicit way back to hear-everyone. A targeted `playAudio` clip that ends restores the listener's previous hear-everyone route. Reported by @arhuman (KwalitAI).

- **signaling:** `SignalingServer` and `SignalingClient` validate each message's shape before use and ignore malformed ones; rejected messages are logged once per source IP per 10 minutes. A non-object message or a join without a string `peerId` no longer throws out of the ws listener and exits the process; any other handler error closes only that socket (code 1011). Messages are capped at 256 KiB (`maxPayloadBytes`) and each connection at a burst of 200 messages refilled at 50/s (`rateLimit`); a connection over either limit is closed. A WebSocket protocol error from one client (invalid UTF-8, oversized frame) closes only that connection instead of exiting the process. Reported by @arhuman (KwalitAI).

- **helpers:** a client that stays on signaling without answering the host's offer, or answers and never connects, no longer holds its session, voice agent and session-budget slot for as long as it keeps its signaling socket open. The host's transport timers started only once ICE moved, and `SessionPod`'s never-connected grace only once the peer count was zero, so any client with signaling access could exhaust a host's capacity. The host now closes such a peer when `answerTimeoutMs` or `connectTimeoutMs` expires (one metadata-only log line naming the phase), and a `SessionPod` then tears the session down through its existing never-connected path.

## [0.23.3] - 2026-12-04

### Fixed

- **core (sherpa):** the spoken-language-identification probe limits its ONNX Runtime session to 1 thread. Loading the LID model no longer starts a host-sized ONNX Runtime thread pool, so it no longer starves 1-CPU containers on the first offer.

## [0.23.2] - 2026-12-01

### Added

- **sdk / core:** `prewarmIceServers(iceServers)` resolves STUN/TURN hostnames into the process-wide ICE resolve cache and returns `{ skipped }`, one notice per url that could not be resolved. A service calls it at boot (and refreshes it) so the first peer connection no longer pays a cold DNS stall.

## [0.23.1] - 2026-11-25

### Fixed

- **core:** `resolve_ice_servers` retries a STUN/TURN DNS lookup once when it stalls or fails with a transient resolver error, instead of dropping the url after one lost packet. A timeout or transient error is no longer negative-cached, so the next connection looks the host up again; an explicit no-such-name answer is not retried and stays cached. A url that is still dropped is now reported on stderr and through `log::warn`, one notice per url.

## [0.23.0] - 2026-11-19

### Added

- **lid:** `languageId.reportOutOfSet` (default `false`). With a `languageId.allowlist`, a language that is still outside the list after the end-of-utterance second pass and beyond `allowlistMaxGap` is emitted as `user_language` with the top language instead of being ignored (`language_id_skipped` `undetermined`). It lets a host announce an unsupported language. The second pass, the dedupe and the in-set decision are unchanged, and nothing changes while the flag is off.

## [0.22.0] - 2026-11-17

### Added

- **helpers:** `SessionPodOptions.iceServers` also accepts a resolver `(sessionId) => IceServerConfig[] | Promise<IceServerConfig[]>`. `SessionPod` calls it once per session when the slot is prepared and uses the result for that session only, so each session can get its own TURN credentials. The array form behaves as before. A resolver that throws or rejects fails only that session's `ensureSession` with the new `SessionPodIceServersResolverError` (`code: 'ice_servers_resolver_failed'`); the pod keeps serving other sessions. `IceServerConfig` now types `username` and `credential`.

## [0.21.0] - 2026-11-16

### Added

- **speech, sdk:** new speech event `speaker_gate_ready` (`waitMs` = model load time): emitted once when the speaker model has loaded, on start for a gate built enabled and after `setSpeakerGate` enables a deferred load. A failed load still emits `error` with `reason: speaker_model_load_failed` and no ready event.

### Changed

- **sdk docs:** `VOICE-VAD-AND-BARGE-IN.md` lists what the speaker-change split guarantees and where other voices' words can still reach a caller final.

## [0.20.0] - 2026-11-16

### Changed

- **speech, sdk:** behaviour change for projects that already set `speakerGate.splitOnSpeakerChange: true`. The option now splits in both directions. Before, someone else followed by the caller upgraded the whole utterance to `caller` and released the barge-in, so the other voice's words ended up in the caller's final. Now that change splits the utterance: the first part stays `other` (never barges in, ignored with `onMismatch: 'drop'`), the second part is `caller` and its barge-in fires on the confirming window. The cut goes back to the end of the longest quiet stretch before the caller's first word; when the voices run together, shorter sub-windows locate the change, bounded by `verifyTimeoutMs`. Other-to-caller confirms on one `caller` window, caller-to-other still on two. An other-to-caller split also needs one `other` window that scored under 0.20 before the caller's; when every `other` window was close to the threshold, the whole utterance is upgraded to `caller` instead, so the caller's own words are not cut. A `caller` window whose sub-window scan finds no caller audio postpones the split to the next `caller` window; if the utterance ends first, it falls back to `caller` with the barge-in released at the end of speech. With the option off nothing changes.
- **speech:** when an other-to-caller split is skipped (`not_speaking`, `replay_overflow`, `replay_not_aligned`, `no_replay_pcm`, `split_out_of_range`, `stt_unavailable`), the utterance falls back to `caller` with the other voice's words in it, the held barge-in is released, and that utterance is not split again. With `onMismatch: 'drop'` it gives a `caller` final, never `user_speech_ignored`.
- **sdk:** `user_utterance_split` `from` and `to` can be either label (`caller` to `other`, or `other` to `caller`); they are no longer fixed to `caller` and `other`.
- **speech:** `splitOnSpeakerChange: true` now implies the re-check hold (`recheckOnOther`). With the split on and `recheckOnOther: false`, an `other` first window used to suppress the barge-in for good, so an utterance that fell back to `caller` after a skipped split never barged in.

### Added

- **speech, sdk:** `user_utterance_split.speakerCheckWindows` (other-to-caller and caller-to-other splits with `splitOnSpeakerChange`): the cut utterance's (`fromUtteranceId`) check windows at the cut, the deciding window included. It is the same count that utterance's final reports, and it is set even when that utterance emits no final because its re-decode found no text.
- **speech, sdk:** `speakerGate.adaptReference` (default `false`, only with `splitOnSpeakerChange`): the in-memory reference voice moves slowly toward confident caller windows of utterances that ended with no split and with every window `caller`. The update is small, is rejected when it would drift too far from the enrolled voice, and nothing is stored or emitted. It defaults to off because of the bench in `crates/vendor-sherpa-onnx/examples/ADAPT_REFERENCE_BENCH.md` (LibriSpeech test-clean, 40 speakers): it trades bystander accepts for a lower false-reject rate under drift. The false-reject rate under drift fell from 13.6 % to 2.2 %, but the false-accept rate rose on every set (0.014 % to 0.085 % clean, 0.057 % to 0.184 % with a bed, 1.5 % to 4.2 % with the 3 bystanders whose voices are closest to each caller). Also in the voice catalog (`VOICE_AGENT_SETTINGS`) and as `SPEAKER_GATE_ADAPT_REFERENCE` in the SDK.

### Fixed

- **speech:** a split change for an utterance that is no longer live is counted as stale before any STT check, so a stale other-to-caller change can no longer upgrade the gate.

## [0.19.1] - 2026-11-16

### Fixed

- **lid:** with `timing: early` and a `languageId.allowlist`, an early pick whose logit margin between the best and the second-best allowed language is below `languageId.allowlistMinMargin` (default 2.0) is no longer final. One identify runs on the end-of-utterance clip (the same single second pass as the out-of-set retry) and the allowed language with the highest summed logit over both clips is reported. A Spanish caller whose first 1.5 s scored narrowly English was left in English (2/300 real-path Spanish clips on 0.19.0); with the summed pass 300/300 resolve to Spanish and English, German and French decisions are unchanged. If the second pass cannot run, or the LID gate releases the utterance first, the early pick is final. `LanguageIdResult` carries `allowed_logits`; the `lid_gap_calibrate` example prints the allowed logits and their margin.

## [0.19.0] - 2026-11-16

### Changed

- **lid:** with a `languageId.allowlist`, language ID now decides among the allowed languages. The Whisper language logits are scored in-process (same model files, same ONNX Runtime as sherpa-onnx): when the top language is outside the allowlist but within `languageId.allowlistMaxGap` (default 3.0 logits) of the best allowed one, the allowed one is reported. Beyond the gap the result stays "not allowed" (`language_id_skipped` `undetermined`). With `timing: early`, an out-of-set pick beyond the gap runs one more identify on the end-of-utterance clip (capped at `lidMaxClipMs`, inside the `lidGateMaxWaitMs` bound) before giving up. `LanguageIdResult` carries `raw_language` and `gap`; a `voice_debug` line logs raw, decided and gap. Without an allowlist nothing changes.

### Fixed

- **lid:** the language-ID clip now starts on the same sample as the STT stream. Since language ID was added, its buffer started at VAD speech start, after the STT pre-roll (lookback, held onset, ring) and the onset frame, so with `timing: early` the 1.5 s clip began about 200–300 ms into the first word. Whisper's pick on such a clip depends heavily on where it starts (a Spanish test phrase came back `el` in 19 of 100 runs). The clip is now seeded with the audio STT got before speech start. Only voiced frames count toward `minSpeechMs`, and the `lidMaxClipMs` cap still cuts the tail, never the head.
- **ice:** a fast local connect could leave a peer stuck in `connecting` until the connect-stall watchdog closed it: ICE `dial()`/`accept()` returned before the connection state reached the transport, so DTLS never started. They now wait (bounded at 2 s, warned with `waitedMs`) until the state is delivered, and a cancel during that wait still returns at once.
- **sherpa stt:** a final no longer drops up to ~0.8 s of trailing speech. `finalize_utterance` now feeds zeros after the 640 ms tail padding until every sample of the utterance has gone through a decode step. Before, the Kroko English model ("delta seven eight nine" came out as "Delta seven") lost the words after its last full 1.28 s chunk. The added padding is capped by `FINALIZE_MAX_EXTRA_PADDING_MS`.

### Internal

- **ci:** the PR job "LID on x86_64 musl" runs sherpa LID and the allowed-set scorer on Alpine (onnxruntime 1.24.4). Its test binaries are built with `-C target-feature=-crt-static`, the linkage napi uses for the shipped musl `.node`; with the default static musl libc, sherpa's LID create called a NULL pointer on `main` too (`.github/workflows/build.yml`).

## [0.18.5] - 2026-11-14

### Changed

- **sherpa:** STT audio is fed to the stream inline; the decode permit and the blocking-thread hop are taken only when a chunk is ready to decode or a result is unread (before, every audio message paid for a hop). The inline step never waits: when the session or recognizer is busy it takes the old path. `SHERPA_STT_INLINE_PUSH=0` restores one hop per message. Release builds use thin LTO.
- **sherpa:** opt-in batched STT decode (`SHERPA_STT_BATCH_DECODE=1` or `set_stt_batch_decode(true)`): one decode thread per loaded model decodes every ready stream of a round in one call, with no batching window. Off by default; with the switch off the code path is unchanged.

### Fixed

- **ice:** server-reflexive gathering no longer loses its candidate, and 5 s of gathering, to one lost UDP datagram. STUN Binding requests are retransmitted with the same transaction id at 0, 0.5, 1.5 and 3.5 s (RFC 5389 section 7.2.1) inside the existing 5 s bound; only a Binding response with the request's transaction id is accepted; every send, the first included, is bounded by the deadline.

## [0.18.4] - 2026-11-10

### Added

- **speech, sdk:** `user_utterance_split.fromStartMs` and `VoiceAgent.inboundMediaMs()`: the cut utterance's speech onset and the agent's inbound media clock, so a split point can be placed on the input's timeline (`fromStartMs + splitAtMs`).

### Changed

- **speech:** with `speakerGate.splitOnSpeakerChange`, the mixed live stream at a split is dropped without a decode on providers that support it (local Sherpa), instead of being decoded and discarded. Saves one decode per split; no change in events or text. Flag off: unchanged.

### Fixed

- **speech:** With `cluster-sherpa` in per-utterance stream mode, the second utterance of a speaker split (`toUtteranceId`) no longer ends empty when the speech pod is behind. The post-split audio queued behind the first utterance's end was sent on the stream that closes at that end, so it was never transcribed. Audio queued after an end now always goes to the next stream.

## [0.18.3] - 2026-11-10

### Fixed

- **speech:** `speakerGate.splitOnSpeakerChange` now splits an utterance when the speaker gate is enabled at runtime with `setSpeakerGate({ enabled: true })`. The flag was only honored when the gate was already enabled at construction, so a gate built off and turned on later skipped every confirmed speaker change (`speaker split skipped … reason=replay_not_aligned`) and kept one mixed utterance.

## [0.18.2] - 2026-11-09

### Added

- **voice-catalog:** `VOICE_AGENT_SETTINGS` now lists the speaker gate tuning keys `speakerGate.splitOnSpeakerChange`, `recheckOnOther`, `recheckMaxWindows`, `threshold`, `enrollSpeechMs`, `checkSpeechMs` and `minCheckSpeechMs`, with the engine defaults. A setting def may carry `exclusiveMin` / `exclusiveMax` (`speakerGate.threshold` accepts values strictly between 0 and 1). The new `VOICE_AGENT_CONSTRAINTS` lists the two cross-field rules of `SpeakerGateConfig::validate()` (`recheckMaxWindows` must not be 1 while `recheckOnOther` or `splitOnSpeakerChange` is on; `checkSpeechMs` must be at least `minCheckSpeechMs`), and `checkVoiceAgentConstraints(values)` returns the ones a set of values breaks. A speech crate test checks every new entry and every combination of the two rules against `validate()`.

### Tests

- **speech:** the speaker-change split is now also tested with an STT provider in deferred finalize mode (the shape of Deepgram, ElevenLabs, Mistral, Fish and cluster-speech): each side is re-decoded from its own audio, a late re-decode result is applied to the first utterance only, and a re-decode the provider never answers ends with the named timeout error.

## [0.18.1] - 2026-11-09

### Added

- **speech, sdk:** opt-in `speakerGate.splitOnSpeakerChange` (default `false`). When the voice in one utterance changes from the caller to someone else for two consecutive check windows, the utterance is split there. The caller stays the caller: another voice followed by the caller upgrades the whole utterance to the caller, as with the flag off, and never splits (`from` is always `caller`, `to` always `other`). The first part is re-decoded on its own and finalized with `reason: 'speaker_split'`; the rest becomes a new utterance that the gate judges again. A `user_utterance_split` event (`fromUtteranceId`, `toUtteranceId`, `splitAtMs`, `from`, `to`) marks the split. A split opens one extra STT stream. A re-decode that does not finish in time emits an `error` event with `reason: 'speaker_split_redecode_timeout'`. Flag-off behaviour is unchanged.

### Fixed

- **speech:** an utterance that ends while the agent is still speaking, with no STT partial, no longer closes as `user_stt_not_found` (`reason: 'no_partial'`, stream end `listen_timeout`) before the STT vendor was asked for its final. The close of such an utterance waits for playback to end. Until then the `sttListenTimeoutMs` check is paused, and it starts counting again when playback ends. The vendor final now becomes `user_speech_final`; an empty final ends as `user_stt_not_found` (`reason: 'empty_final'`); a vendor that never answers is bounded by the STT finalize wait as before. Speech that is still going on past the timeout during playback is cut by the timeout as before. This mostly affected short phrases over a reply that was not interrupted (barge-in off, playback guard, or a held barge-in).

## [0.18.0] - 2026-11-08

### Added

- **voice-catalog:** `VOICE_AGENT_SETTINGS`, `VOICE_AGENT_SETTING_PATHS`, `VOICE_AGENT_PRESETS`, `voiceAgentPresetValue()` and `resolvePostUtteranceSilenceMs()`, read from the new `catalog/voice-agent-settings.json`. For each `VoiceAgentConfig` setting that hosts commonly expose (VAD, barge-in, adaptive VAD, post-utterance silence, `tts.sentenceCase`, `events.mode`, `languageId.minSpeechMs` / `timing`, speaker gate barge-in), it publishes the config path, type, integer flag, enum values, engine default and the bounds the engine enforces. Presets: `default`, `voiceAgent` (`gateStt` on, `speechPadMs` 500) and `browserWebrtc` (`voiceAgent` plus `vad.threshold` 0.05 and `vad.minSpeechDurationMs` 200, the quieter energy levels that suit browser microphone audio). A speech crate test ties every path, type, integer flag, enum value, default and validated bound to `VoiceAgentConfig`, so a change on either side fails it. A vitest in the SDK asserts `DEFAULT_VOICE_AGENT_VAD` and `VOICE_AGENT_VAD_PRESET` equal the catalog presets.

## [0.17.1] - 2026-11-06

### Added

- **voice-catalog:** `ADAPTIVE_VAD_LIMITS` (`noiseMarginDb` 0..30, `stuckActiveMs` 1000..4294967295, integer flag) and `ADAPTIVE_VAD_KEYS`, read from the new `catalog/adaptive-vad-limits.json`. Consumers import the accepted ranges of the numeric `vad.adaptive.*` keys instead of copying them. A speech crate test ties the file to `AdaptiveVadConfig::validate()`, so a change on either side fails it. A second test asserts every listed key is a serialized `AdaptiveVadConfig` field, so a Rust rename fails it.

## [0.17.0] - 2026-11-06

### Added

- **speech, bindings, sdk:** `VoiceAgent.setSpeakerGate({ enabled?, onMismatch?, bargeIn? })` changes the caller speaker gate during a call. Changes apply from the next utterance and enrollment is kept. With `speakerGate.modelPath` set and `enabled: false`, the gate is built inactive (no model load, no speaker fields); the first enable loads the model off the audio path, bounded by the new `speakerGate.modelLoadTimeoutMs` (default 10000). Finals say `speakerUnknownReason: 'loading'` until it is loaded; a failed load emits `error` with `reason: 'speaker_model_load_failed'`. Turning the gate off releases a barge-in held for the live utterance if its reply is still playing.
- **speech:** a speaker model load that timed out but is still running is reused by the next `setSpeakerGate({ enabled: true })` instead of starting a second load, and its model is used if it loads.
- **speech, bindings, sdk:** `speakerGate.bargeIn: 'caller_only' | 'anyone'` (default `'caller_only'`, the existing behaviour). `'anyone'` never holds a barge-in for the speaker verdict; scoring, labels and `onMismatch: 'drop'` still apply.

## [0.16.3] - 2026-11-04

### Fixed

- **bindings:** the native trace log (`WNR_LOG_FILE`) keeps writing when a segment rotation fails (rename or reopen error, e.g. an unwritable log directory): it stays within two segments, retries the rotation and prints one warning to stderr, instead of silently dropping every later record.

## [0.16.2] - 2026-11-03

### Fixed

- **signaling:** `SignalingServer.close()` is bounded by `closeTimeoutMs` (default 2000 ms): WebSocket clients that have not closed by then are terminated and `httpServer.closeAllConnections()` is called, so a client that never answers the close frame or an idle or hung HTTP connection no longer keeps `close()` pending. In attached mode this also drops the caller's other in-flight HTTP requests on that server.

## [0.16.1] - 2026-11-03

### Fixed

- **speech:** `flushTts`, barge-in and `stop` now also cancel a send the synthesis worker has dequeued but not started yet. Before, such a send still played after the interruption and got no `agent_reply_end`. It now rejects with "TTS cancelled" and gets its interrupted `agent_reply_end` from the flush, before the queued replies' ends.
- **speech:** `sendTextToTTS` reaches the queue without waiting for the current synthesis to finish. Before, every send (also `nonBlocking`) waited on the provider lock the synthesis worker holds for a whole vendor call, so it could not queue (or resolve, for `nonBlocking`) until that synthesis ended. A blocking send still resolves after its own playback, and a send without a TTS config still fails with "TTS not configured".

## [0.16.0] - 2026-11-03

### Added

- **bindings / sdk:** `synthesizeTts(config, text, timeoutMs?)` synthesizes a text once with a vendor and returns mono 24 kHz s16le PCM, using the same vendor code as `VoiceAgent`. Rejects with `invalid_input`, `vendor_rate_limited`, `vendor_key_invalid`, `vendor_timeout` or `vendor_error` (`SynthesizeTtsError.code` in the SDK); messages never contain the api key.
- **sdk:** `SEMANTIC_BARGE_IN_WORST_CASE_LATENCY_MS` (2720 ms), exported from `@node-webrtc-rust/sdk/voice`, is the documented worst-case latency of semantic barge-in (`bargeIn.requireSttPartial`) with the default local Sherpa streaming STT, from caller speech onset to `barge_in`. It is documented in `packages/sdk/VOICE-VAD-AND-BARGE-IN.md`, and the Rust value in `node_webrtc_rust_speech::config` is guarded by a test.

### Changed

- **speech:** the Deepgram, ElevenLabs and Cartesia TTS clients now put the numeric HTTP status at the start of the error text of a non-2xx answer (`<status>: <body>`), so callers can read the status. `synthesizeTts` uses it to tell `vendor_rate_limited` and `vendor_key_invalid` from other vendor errors.

## [0.15.1] - 2026-11-02

### Fixed

- **speech / bindings / sdk:** concurrent `sendTextToTTS` calls are queued and played in call order. Before, each call raced to the queue on its own task, so under CPU load a later reply could play first. The queue place is now taken synchronously when `sendTextToTTS` is called. `flushTts` cancels every call made before it, including calls still on their way to the queue, and keeps later calls. Rust callers can take places with `reserve_tts_send_for_reply(reply_id)` / `reserve_tts_send()` and send with `send_text_to_tts_reserved` (the options' `reply_id` must match the ticket's, otherwise config error); `begin_flush_tts` + `flush_tts_from` split a flush. A send cancelled before it reached the queue gets its `agent_reply_end` from the flush, once, after the queued replies.

## [0.15.0] - 2026-11-02

### Added

- **speech / bindings / sdk:** adaptive energy VAD, opt-in with `vad.provider: 'adaptive'`. The energy VAD stays the default. Defaults: `noiseMarginDb` 6, `useSpeechLevel` true, `stuckActiveMs` 8000.
- **speech / bindings / sdk:** opt-in caller speaker gate (TitaNet-small via sherpa-onnx). The first speech of a caller is enrolled, and later utterances are checked against it. Defaults: `checkSpeechMs` 1500, `threshold` 0.459, `minCheckSpeechMs` 1500 (genuine-caller false rejects on the test set: 11.7 % at 1.0 s, 3.1 % at 1.25 s, 0.8 % at 1.5 s; a shorter clip is not checked and stays `unknown`, so its barge-in goes through at the end of the phrase; see "Minimum check length" in `packages/sdk/VOICE-VAD-AND-BARGE-IN.md`).
  - Barge-in waits for the verdict, so a bystander does not interrupt the agent.
  - Finals carry `speaker`.
  - With `onMismatch: 'drop'`, a final from another speaker is dropped and a `user_speech_ignored` event is emitted.
  - `resetSpeakerEnrollment` clears the enrolled caller.
  - Each utterance is checked on its first `checkSpeechMs` of speech. While the verdict is `other`, later windows are checked again (`recheckOnOther`, below).
  - Tested with bystanders 15 dB or more below the caller. A bystander about as loud as the caller can pass the check.
- **speech / bindings / sdk:** `speakerGate.suppressShortBargeIn` (opt-in, default `false`): an utterance with less speech than `minCheckSpeechMs` suppresses its barge-in like `other`. Other `unknown` verdicts still fail open.
- **speech / bindings / sdk:** `user_speech_final` carries `speakerUnknownReason` (`short`, `timeout`, `error`, `no_embedding`, `not_enrolled`, `no_check`) when `speaker` is `unknown`, so an app can tell "too short to check" from a failed check.
- **speech / bindings / sdk:** `speakerGate.recheckOnOther` (default `true`): while an utterance's verdict is `other` and the utterance keeps going, each further `checkSpeechMs` of speech is checked again, up to `speakerGate.recheckMaxWindows` windows per utterance (default 12, `0` = no cap, `1` rejected; `SPEAKER_GATE_RECHECK_MAX_WINDOWS` mirrors the default). A `caller` re-check releases the held barge-in and labels the final `caller`; anything else keeps `other`. `speakerRecheckBargeEarliestMs(checkSpeechMs, window)` gives the earliest barge-in for the n-th window. A held barge-in fires only into the reply that was playing when it was held, and always before its utterance's final. Re-checks never run after a `caller` verdict. Finals carry `speakerCheckWindows` (windows scored) and `speakerRechecked: true` when a re-check was scored. This covers a TV or a colleague who talks right before the caller and runs into the caller's words. `SPEAKER_GATE_RECHECK_WINDOWS` (2) is exported but deprecated; read `speakerCheckWindows` on the final instead.
- **speech:** a `short` speaker verdict is provisional while its utterance can continue. Speech that resumes within the brief gap joining it to the same utterance is checked as the next window (counted in `speakerCheckWindows` and towards `recheckMaxWindows`), so a caller there is recognised and a bystander there does not barge in unchecked. A barge-in attempt during a provisional `short` verdict is held until the verdict settles: a rejoined check scores it, or the STT gate hold expires without a rejoin. Babble in the STT pre-roll therefore cannot barge in before any window is scored, while a short caller barge-in still fires, `sttGateHoldMs` after its speech end.
- **bench:** `speaker_bench --fixed-threshold <t> --recheck` adds the two-window (re-check) FAR on impostor segments long enough for two windows.
- **bench:** `speaker_bench --checks <seconds,...>` sets the Part 1 check lengths, and `--fixed-threshold <t>` scores every length at one threshold (`part1_fixed.md`).
- **speech / bindings / sdk:** `barge_in` carries the `utteranceId` of the interrupting utterance, so consumers can pair it with its utterance by id. It is unset for a manual flush and for the standalone VAD.

### Fixed

- **speech:** with `gateStt`, a phrase that starts while the previous one is still finishing now reaches STT with the real audio just before it. Before, that lead-in arrived as silence and the recognizer could lose the first word ("excuse me" heard as "use me").
- **speech:** all agent events (reply, speaking, cache hit, error) go through the ordered event bus. Before, they could overtake events queued behind a final that was waiting for its speaker verdict.
- **mixer / conference / helpers:** the mix outbound (conference room, native and JS mix pumps) no longer writes a stalled listener's missed slots back to back. After a stall it writes at most 4 frames (the newest slots, which still carry audio) and resumes 20 ms pacing; skipped ticks stay counted in `listenerSkipped`.
- **examples (Sherpa roundtrip):** `start:roundtrip-utterance-timing` no longer fails with "user_speech_final arrived 1 ms before user_speaking_end" when both events arrive during post-TTS silence. The harness now records their arrival times instead of stamping final and then end when playback finishes. Library event order is unchanged.
- **speech:** Kitten TTS: a lone one-word opener of up to 6 letters at the start of an utterance (`Hi!`, `Sure!`, `Hello.`) is merged into the next sentence for the engine (`Hi, ask …`), so it is no longer rendered near-silent. Only the engine input and the phrase-cache key change; captions and history keep the original text. Piper and Kokoro voices are unchanged. Measurements: `docs/tts-opener-sweep-2026-10-31.md`.

## [0.14.0] - 2026-10-28

### Added

- **vendor-sherpa-onnx:** Sherpa TTS loads Kokoro (`kokoro-*`) and Kitten (`kitten-*`) bundles next to Piper/VITS. The family is detected from `voices.bin` and the directory name. Kokoro gets no rule FSTs.
- **conference (Rust):** `Room::inbound_audio_stats(participant_id)` returns a participant's server-side inbound audio counters (reorder, loss, PLC/FEC concealment) as an `InboundAudioStatsSnapshot`, or `None` before that participant's audio track arrives. Read-only diagnostics; the counters are cumulative since the track started.

### Changed

- **License:** from 0.14.0, BSL 1.1 (see LICENSE). 0.13.4 and earlier remain MIT.

### Fixed

- **vendor-sherpa-onnx:** local Sherpa STT no longer drops or cuts the last word of an utterance ("four five six" finalized as "four five" or "four five si"). `finalize_utterance` now feeds 640 ms of zero tail padding before `InputFinished`, so the streaming recognizer decodes the frames after its last full chunk. Whether the word survived used to depend on where the utterance fell on the chunk grid.
- **mixer:** a conference listener whose output timer stalled for more than 160 ms and then rendered its missed 20 ms slots back-to-back no longer merges ticks and then repeats the newest one. Each slot now hears its own tick, and when the mix history no longer holds a tick the listener missed, that tick is counted in `listenerSkipped` instead of being replayed or lost without a count.

## [0.13.4] - 2026-10-26

### Fixed

- **speech:** post-utterance silence now stops as soon as another utterance is queued, and is skipped when one is already queued, so sentences spoken back to back no longer have a ~1.75 s pause between them (#514).

## [0.13.3] - 2026-10-25

### Added

- **speech / bindings / sdk:** `agent_reply_end` carries `synthesizedMs` and `synthesisComplete`.
- **core:** the Opus SDP fmtp now also carries `sprop-stereo=1` (RFC 7587: the sender encodes stereo), next to `stereo=1` (the receive preference).
- **sdk:** `opusStereoPreference(sdp)` returns whether an SDP asks for stereo Opus (`stereo=1`), `false` for a likely mono decoder, `null` when unknown.
- **helpers:** a listener whose answer lacks `stereo=1` in a mix that can pan gets one `mix_listener_mono_decoder peerId=<id>` warning. New `getMonoDecoderListenerWarnings()` on `ClientAudioMixer`, `VoiceAgentSessionHost` and `SessionPod`, and `listenerReceivesStereo` in the client mix status. The mix itself is unchanged.

### Fixed

- **speech:** `voice_stt_latency_ms` is recorded again, now by the STT actor: time from the finalize request to the first final for that utterance, one sample per utterance (#506). It had been empty since the 0.11.0 STT actor move.

## [0.13.2] - 2026-10-25

### Fixed

- **helpers:** when a client's transport goes down and the client is still on signaling, the host re-offers a replacement peer after 3 s (`transportReofferAfterMs`, `0` disables) instead of waiting for the client to notice the loss. A one-way network loss no longer ends the call when the client's own ICE reports `disconnected` only after the host has closed the peer.

## [0.13.1] - 2026-10-24

### Added

- **core:** inbound audio reorder and loss concealment before decode. Every remote audio track now goes through one stage inside `RemoteTrack::read_sample()` (JS `readSample`, the native `VoiceAgent` inbound loop, and the conference participant loop, which no longer decodes RTP itself). Packets are put back in sequence order; the stage waits only when a packet is missing (adaptive 20–60 ms, back to 20 ms on a clean link). A lost packet is concealed with Opus PLC, or recovered from the next packet's in-band FEC (at most 100 ms per gap). Duplicates and packets that arrive after their gap was concealed are dropped. `NWR_INBOUND_REORDER=0` restores the old arrival-order path (#499).
- **core:** `getStats()` `inbound-rtp` entries for audio tracks gain `packetsDiscarded`, `concealedSamples`, `concealmentEvents` and `nwrReorderedPackets`, `nwrLostPackets`, `nwrLateAfterLossPackets`, `nwrFecDecodes`, `nwrPlcDecodes`, `nwrLostNotConcealed`, `nwrUndecodablePackets`, `nwrReorderWaitMs`. Rust: `RemoteTrack::inbound_stats()`, `PcmSample::concealed`.
- **core:** `WEBRTC_LOOPBACK_ONLY_CANDIDATES=1` gathers only loopback ICE candidates (local test gates behind the macOS application firewall; the local release gate sets it on macOS).

### Changed

- **speech:** concealed inbound frames do not count toward the STT pre-roll budget (up to 500 ms extra), so the first word is kept when VAD fires late on a lossy link. Agents fed by the native inbound loop get this; agents fed from JS `readSample` do not see the concealed flag. Unflagged audio behaves as before (#499).
- On a lossy link the time to the final transcript stays flat: about 2040 ms median at 5 % and 15 % simulated loss, against 2194 ms and 2490 ms on the old path (Sherpa roundtrip, same seeded impairment on both paths).

### Fixed

- **speech:** `barge_in` could arrive after `agent_speaking_end` when the TTS drain saw the flush first; the order is now always `barge_in` -> `agent_speaking_end`, with a single `agent_speaking_end` per playback. A manual `flush_tts()` with barge-in enabled (`use_vad: false`) now emits `agent_speaking_end` itself after `barge_in` when speaking was active.

## [0.13.0] - 2026-10-22

### Added

- **speech:** Mistral Voxtral 3 vendor `mistral`. TTS streams `POST /v1/audio/speech` as server-sent events (default Voxtral TTS 3, `voxtral-mini-tts-3-0`; `voxtral-mini-tts-3` also accepted, and `voxtral-mini-tts-realtime-3-0` accepted but not served to our API key on 2026-10-21 (not in `GET /v1/models` on any endpoint, `400 invalid_model`; Mistral tags it Premier); `voxtral-mini-tts-latest` rejected) and decodes the WAV header of the deltas. Realtime STT (`voxtral-mini-transcribe-realtime-3-0`) opens one WebSocket session per utterance with partials and a final, and replays an utterance once when its socket dies before the server said anything. Set `MISTRAL_API_KEY`. New crate `vendor-mistral`, `TtsVendor::Mistral` / `SttVendor::Mistral`, a `mistral` entry in `@node-webrtc-rust/voice-catalog` (open voice ids, default voice `voice_478`, and the 36 Voxtral 3 preset voices as `ttsPresetVoices` for voice pickers), and the `mistral` and `mistral-stt` example presets (`start:live:mistral[-stt]`).
- **bench:** `mistral` bench legs (TTS per model, realtime STT per `target_streaming_delay_ms`) and an endpoint probe (`live_endpoints`: `GET /v1/models` and connect time on the global, EU and US endpoints). Mistral is not in the published bench set.

### Changed

- **ci:** a vendor's live workflow runs only when that vendor's crate or workflow changes, or the shared harness code (`crates/vendor-live-support/src`, its `Cargo.toml`); docs and the lockstep test no longer start every vendor (#493).

### Fixed

- **bench:** vendor variables marked `public` (such as `MISTRAL_BASE_URL`) are no longer treated as secrets, so a bench that prints its endpoint keeps its log and exits 0.

## [0.12.2] - 2026-10-20

### Added

- **speech:** `TtsProvider::playout_prebuffer_ms()` (default 0): audio the agent buffers before it starts playing a reply, for vendors that stream in bursts with idle gaps. Playback starts once that much audio is buffered or the synthesis ended.
- **bench:** `playout_start_ms`, and `stall_ms` is now measured from it (unchanged for a prebuffer of 0). `NWR_BENCH_TRACE_ARRIVALS=1` adds a per-chunk `arrivals` trace.

### Fixed

- **openai:** TTS streaming no longer gaps. OpenAI sends a 40 ms first chunk and the next one up to about 1 s later; the crate now declares a 250 ms playout prebuffer, so first audio comes about 0.3 s later and without a gap.

## [0.12.1] - 2026-10-20

### Added

- **bench:** vendor latency benchmark. `npm run bench:vendors` measures TTS time to first audio and STT open, first partial and final against the real vendor APIs and writes `raw.jsonl`, `summary.json`, `summary.md` and `environment.json` (host, git SHA, DNS/TCP/TLS to each vendor host, host load); `npm run bench:compare` compares two result folders. Published set: ElevenLabs, Cartesia, Groq, OpenAI, Fish Audio. First results: `benchmarks/results/2026-10-19-ci-eu`. Method: `benchmarks/METHODOLOGY.md` (#479).
- **bench:** end-to-end results on VoiceThere's EU cluster (`benchmarks/results/2026-10-20-staging-eu`) and `bench-vendors.mjs --summarize` for end-to-end result folders.
- **bench:** the default transport rule (`benchmarks/METHODOLOGY.md`, "Default transport rule") as code. `npm run bench:transport-table -- <results-dir>` prints, per vendor and leg, each transport's medians, whether it qualifies, and the winner.

### Changed

- **elevenlabs:** the default TTS transport (`auto`) is now `websocket` (was `http`): median first audio 422.5 ms warm against 645 ms over `http` in the 2026-10-19 bench. `auto` with `eleven_v3` still resolves to `http`.
- **cartesia:** the default TTS transport (`auto`) is now `http` (was `websocket`): a warm tie (116 ms against 108.5 ms) and a lower cold median (141.5 ms against 240 ms).
- **fishaudio:** `http` stays the default TTS transport (291.5 ms warm against 1023.5 ms over `websocket`).

### Fixed

- **bench:** `environment.json` records the git SHA in CI containers that cannot run git (`NWR_BENCH_GIT_SHA`, then `GITHUB_SHA`) and where it came from (`git_sha_source`).

## [0.12.0] - 2026-10-19

### Added

- **speech:** selectable STT/TTS transport. `SttConfig.transport` / `TtsConfig.transport` take `auto` (default), `websocket` or `http`, validated against the new voice-catalog fields `ttsTransports`, `sttTransports`, `defaultTtsTransport` and `defaultSttTransport`. Selectable today: Deepgram, ElevenLabs, Cartesia and Fish Audio TTS (#470).
- **speech:** `last_transport()` on TTS and STT providers reports how the last request reached the vendor (`h2`, `http/1.1`, `ws`, `grpc`, `sdk`) (#470).
- **speech:** `MonoToStereo48k`, a streaming linear-interpolation upsampler used by every cloud TTS vendor (#470).
- **google:** service-account credentials for V2 `StreamingRecognize` (`chirp_3`) and Chirp 3 HD `StreamingSynthesize`, with the implicit `_` recognizer from `GOOGLE_CLOUD_PROJECT` / `GOOGLE_SPEECH_LOCATION` (#470).
- **voice:** `sendTextToTTS(text, { replyId })` tags a reply. Tagged replies emit `agent_reply_start` (`replyId`, `firstChunkMs`) at their first outbound frame and `agent_reply_end` (`replyId`, `playedMs`, `interrupted`) when they finish, are cut off by barge-in, `flushTts()` or `stop()`, or are dropped from the queue. `tts_phrase_cache_hit`, `tts_wait` and `agent_speak_failed` carry the `replyId` of their reply. Replies without a `replyId` emit no new events. (#474)

### Changed

- **speech:** cloud vendors use one pooled HTTP client per provider with HTTP/2 when the vendor negotiates it, and every connect, open and stream wait is bounded (#470).
- **speech:** TTS audio is forwarded to the sink as it arrives on every documented streaming path: Deepgram REST (`container=none`), Cartesia `/tts/bytes`, Groq WAV, Azure raw PCM, Polly `audio_stream`, Google StreamingSynthesize. Deepgram Speak and Cartesia WebSockets are reused across utterances (#470).
- **speech:** Deepgram and ElevenLabs STT end an utterance at the agent's finalize (`FinalizeMode::Deferred`): Deepgram joins its `is_final` segments into one final, ElevenLabs waits for the `committed_transcript` (#470).
- **speech:** `SendTextToTtsOptions` (Rust) gains `reply_id` and is no longer `Copy`. (#474)

### Fixed

- **azure, aws:** TTS played 3x fast (16 kHz audio sent as 48 kHz); **groq:** 2x fast. Audio is now resampled to 48 kHz (#470).
- **google:** REST TTS played its WAV header as audio; StreamingSynthesize played at half speed (24 kHz treated as 48 kHz) (#470).
- **elevenlabs:** WebSocket TTS was cut short (the socket's default format was read as PCM); it now requests `pcm_48000` (#470).
- **elevenlabs, deepgram:** STT went deaf after the vendor closed an idle socket (about 15–20 s without audio before the first word). The STT actor reopens a closed stream before the next audio, and the no-partial window waits for the reopen (#470).
- **elevenlabs:** a partial repeating the just-committed segment opened a second utterance with a duplicate final (#470).
- **deepgram:** one spoken phrase could produce several finals (#470).
- **assemblyai:** the first connect panicked without a rustls crypto provider; the socket task died on Ping/Pong frames; `push_audio` dropped audio silently after the socket closed; finalize now sends `ForceEndpoint` (#470).
- **groq, azure, aws, google:** a failed STT request surfaced as silence; it is now an error (#470).

## [0.11.6] - 2026-10-18

### Changed

- **voice:** Voice agent VAD defaults: `minSilenceDurationMs` 1300 → 1100, `sttGateHoldMs` 1000 → 400. The agent answers about 0.4 s sooner after the caller stops. Set both back explicitly if your callers pause mid-sentence (#471).

## [0.11.5] - 2026-10-18

### Added

- **voice-catalog:** complete documented TTS voice lists. OpenAI has 13 voices plus a 9-voice list for `tts-1`/`tts-1-hd`. Groq lists voices per Orpheus model. Deepgram's `ttsModels` has 138 Aura-1, Aura-2 and Flux ids. AWS lists the 63 Polly neural voices.
- **voice-catalog:** a Google `google-tts-voices.json` snapshot (2,002 voices) plus `scripts/snapshot-google-tts-voices.mjs`.
- **voice-catalog:** the new fields `ttsVoicesByModel` and `ttsVoiceIds`. `ttsVoiceAllowlist` and `validateVoiceCatalogChoice` accept an optional model (#467).

### Fixed

- **openai:** the full-body TTS path sends the configured voice. It used to map `ballad`/`verse`/`marin`/`cedar` to `alloy`.
- **openai, groq, google:** TTS rejects voices that are not documented for the vendor/model with a config error, instead of failing at synthesis or silently substituting.
- **deepgram:** undocumented speak models are rejected.
- **groq:** without a voice it uses the catalog default only when that default is valid for the model (#467).

## [0.11.4] - 2026-10-17

### Fixed

- **elevenlabs:** stream-input WebSocket: a close or socket error before `isFinal` is now an error instead of a partial clip reported as complete; connect, sends and reads are bounded (10 s connect, 15 s first audio, 10 s between chunks) (#464).
- **speech:** finals-only STT vendors (Fish `transcribe-1`, Groq, Azure, OpenAI file models, Google `latest_long`) no longer lose long utterances to C1. New `SttProvider::emits_partials()` (default `true`, published by the STT actor after start and every `updateStt`); when it is `false` the agent does not arm `sttListenTimeoutMs`, so the utterance ends through gate hold and finalize instead of `stt_stream_end{listen_timeout}` plus `user_stt_not_found`, and `bargeIn.requireSttPartial` counts as `false` so VAD barge-in works for these vendors.
- **fishaudio:** TTS no longer falls back to the WebSocket after an HTTP 4xx (400, 401, 402, 403, 404, any 4xx except 429). The HTTP error is returned at once instead of a WebSocket failure 15 s later (#463); connect and transport errors, timeouts, 429 and 5xx still fall back.

## [0.11.3] - 2026-10-17

### Added

- **tts:** Fish Audio TTS vendor `fishaudio` (Drama 3 default, `drama-3`). Chunked HTTP streaming with WebSocket fallback; set `FISH_API_KEY` and optionally `FISH_VOICE_ID`. New crate `vendor-fishaudio`, `TtsVendor::Fishaudio`, and a `fishaudio` entry in `@node-webrtc-rust/voice-catalog`. Time to first audio measured against the live API: 291–658 ms over HTTP vs 963–1035 ms over the WebSocket (#456).
- **stt:** Fish Audio realtime STT (`fishaudio`, `transcribe-1`) over Fish's ElevenLabs-compatible socket. Manual commit after VAD end, finals only (no partials), reconnects after the 3600 s connection cap. `SttVendor::Fishaudio`, `fishaudio-stt` example preset (uses `VOICE_AGENT_VAD_PRESET`, so only VAD-gated audio is streamed and billed). Final transcript about 500 ms after the commit (#456).

## [0.11.2] - 2026-10-16

### Added

- **speech:** `agent_speaking_start` carries `sentenceCaseAdjusted` (letters capitalized at the TTS engine input), and `ttsEngineText(text, mode)` returns the exact engine text for traces (#450).

### Changed

- **tts:** sentence starts are capitalized at the engine input. The first letter after `. `, `! ` and `? ` is uppercased in the text handed to the Sherpa/Piper engine only; the text you sent and the text in events stay as written. Skipped: ellipses, dotted abbreviations, `Mr. Mrs. Ms. Dr. St. vs. etc.`, decimals, and the first letter of the text. Lowercase continuations such as `Okay. eight one six` reached first audio later (amy-medium: 89 ms down to 34 ms for the first chunk) (#447).
  - New `TtsConfig.sentenceCase` (`'auto'` default, `'off'`) and proto `SynthesizeRequest.sentence_case = 6` (empty means auto).
  - No capital after a single-letter token (`I.`, `J.`) or before a fragment of fewer than two words, so tiny fragments such as `I. am. happy.` stay one sentence for espeak (#449).

## [0.11.1] - 2026-10-16

### Fixed

- **ice:** a loopback/host connection no longer stays in `checking` when the socket of the nominated pair stops sending (seen on macOS): the controlling agent nominates the next pair after 2 s without an answer, the controlled agent follows a new nomination, and data writes (DTLS, SRTP, SCTP) on a UDP pair are bounded at 100 ms like STUN writes.

## [0.11.0] - 2026-10-15

### Changed

- **speech**: `VoiceAgent` no longer waits for the STT vendor while it processes inbound audio. Every STT call (push, poll, finalize, open, config swap) now runs in one STT task per agent, and `process_inbound_pcm` only hands it the audio in order.
  - Before, a slow vendor final held the agent's STT lock inside `process_inbound_pcm`. A 3.3 s late final made one inbound call take 3.3 s, and a refused stream open could hold it for up to 120 s. VAD, `user_speaking_start` and barge-in ran late by the whole wait.
  - Now inbound calls take 1 to 10 ms during a 10 s slow final and during a 60 s streak of refused opens. VAD events of the next utterance arrive within 200 ms of its first voiced frame, and the queued audio still reaches the vendor.
  - **Rust callers:** STT results (`user_speech_partial`, `user_speech_final`, `user_stt_not_found`) are emitted by the agent's result task, so `process_inbound_pcm` returning no longer means the results of that frame were emitted. A Rust test that asserts events right after feeding frames should call the new `VoiceAgent::wait_stt_idle(timeout)` first. JS hosts consume events asynchronously and need no change.
  - An idle agent's STT task does not poll its provider. It polls every 20 ms from the first audio or finalize request until 10 s after the last one, and picks up anything left over at the next audio or finalize request.
- **speech: event order.** The next utterance's events (`vad_triggered`, `user_stt_start`, `user_speaking_start`, …) can arrive before the previous utterance's `user_speaking_end` and final when that final is slow. Finals and `user_stt_not_found` still arrive in utterance order, and the order within one utterance is unchanged.
  - Every utterance event carries `utteranceId`. That now includes `user_stt_start`, `stt_stream_start`, `stt_stream_end` and `user_stt_end`, and `user_speaking_end` always has it.
  - Hosts that pair `user_speaking_start` with `user_speaking_end` (for example to meter speech time) should pair them by `utteranceId`.
- **speech**: a final that arrives after its utterance already ended, for example after the finalize wait gave up and the last partial was used, is attributed to its own utterance. It is logged and counted (`voice_stt_late_result`) and never emitted as the next utterance's final. Before, the agent dropped such results when the next utterance started.
- **speech**: with `bargeIn.requireSttPartial`, only the utterance the user is speaking right now can interrupt the agent. A late final of an earlier utterance no longer cuts off a reply that started after that utterance ended.
- **speech: `SttProvider`** gains `finalize_mode()`, `request_finalize()`, `poll_output()` (with `SttOutput::FinalizeDone`) and `finalize_wait_ms()`. The defaults keep the old behaviour, so existing providers compile and work unchanged. A provider that returns `FinalizeMode::Deferred` answers each `request_finalize` later with one `FinalizeDone` marker, after the transcripts of the audio pushed before it.
- **vendor-cluster-speech**: the cluster STT client is a Deferred provider.
  - `request_finalize` returns at once instead of waiting up to 120 s for a refused stream open.
  - In per-utterance mode, audio that follows a finalize before its answer goes to the next stream together with its own finalize, so every turn keeps its own stream and no audio is lost.
  - After the stream was refused for a while, the finalize wait (`SPEECH_STT_FINALIZE_WAIT_MS`, default 8 s plus queued audio) starts when the open succeeds.

### Fixed

- **signaling**: `SignalingClient.disconnect()`, or a `connect()` that replaces a socket, no longer throws an uncaught "WebSocket was closed before the connection was established" when the WebSocket handshake is still pending. It showed up when a session was torn down during a signaling reconnect.

### Added

- **speech**: metrics `voice_stt_actor_backlog_ms` (audio waiting for the STT task) and `voice_stt_late_result` (late or old-model results that were not emitted). A `[speech] stt actor behind by N ms of audio … queued, not dropped` line is logged once per episode above 2 s.
- **speech**: test hook `SPEECH_STT_TEST_FINAL_DELAY_MS` holds back every STT final by that many ms (process-wide; for tests and examples only).

### CI and tests

- **test**:
  - `stt_actor_test.rs`: the STT task on its own, with ordering, timeouts, swaps, bounded stop, and no lost audio.
  - `stt_actor_agent_order_test.rs` and `stt_actor_agent_wiring_test.rs`: a late final lands on its own utterance; VAD and semantic barge-in work while a final is pending; a provider whose calls never return cannot block inbound audio.
  - `stt_calls_only_in_actor_test.rs`: a scan that fails when anything outside the STT task calls a provider.
  - `slow_final_next_utterance_fullstack_test.rs` and `refused_open_streak_fullstack_test.rs`: the agent, the cluster client and a mock speech server over gRPC. The existing slow-final full-stack tests now require every inbound call to take less than 1 s.
- **examples**: Sherpa smoke `start:roundtrip-slow-final`, in the Sherpa E2E list. Over loopback WebRTC with a 6 s held final it checks that the next turn starts on time and that VAD barge-in and semantic barge-in still work while the earlier final is pending.

## [0.10.1] - 2026-10-15

### Fixed

- **vendor-cluster-speech**: a voice session could go deaf for minutes after a slow speech service. In per-utterance mode the next Transcribe open waited for response headers with no deadline. If the stream landed on a frozen speech pod, `finalize_utterance` waited up to 120 s for that open while the agent held its STT lock, so VAD stopped and no speech event followed. The open is now bounded at 5 s (`SPEECH_STT_OPEN_TIMEOUT_MS`): on timeout the client drops the cached channel, dials a new connection and retries, and the utterance audio is kept. `stop()` no longer hangs behind a stuck open (2 s bound, then the worker is aborted). The Synthesize open is bounded at 10 s (`SPEECH_TTS_OPEN_TIMEOUT_MS`). New reopen reason `open_timeout`.
- **vendor-sherpa-onnx**: local Sherpa STT sometimes repeated the first word of an utterance ("okay okay seven three …" for "Okay. Seven three …", about 2 % of utterances that start with a short word) and lowercased many finals. One recognizer stream was reused across utterances after `InputFinished` and a reset that keeps the encoder state and the last tokens as context. Every utterance now starts on a fresh stream.
- **bindings / speech**: the native inbound loop read, mixed and teed the caller's audio in the same task that awaited `processInboundPcm`, so a slow STT finalize also held up mixing and the read tee. Reading, the mix-graph push and the read tee now run in their own task; frames reach the agent through an unbounded queue (never dropped). A `[voice] inbound processing behind by N ms` line reports a backlog over 1 s.

### CI and tests

- **test**: `slow_final_agent_deaf_fullstack_test.rs` (VoiceAgent + cluster STT + mock speech server with `final_delay_ms` / `open_header_delay_ms`), `grpc_calls_bounded_test.rs` (scan guard: every `SpeechClient` call is wrapped in `tokio::time::timeout`), `fresh_stream_per_utterance_test.rs` (model-gated, committed fixture), five virtual-time tests for `inbound_pump`.
- **examples**: Sherpa smoke `start:roundtrip-doubled-first-word`, added to the Sherpa E2E list. It replays a recording that doubled 7 of 20 times on one reused agent, and fails on any doubled final.

## [0.10.0] - 2026-10-14

### Changed

- **bindings / sdk / helpers**: the per-frame voice media loops run in Rust instead of on the Node.js main thread. With 10 concurrent voice sessions in one process, JS main-thread CPU drops from 107 to 20 ms per second and process CPU by 6–9 % ([`docs/performance.md`](docs/performance.md#voice-media-loops-in-rust-0100)).
  - **Client-mix pump:** `ClientAudioMixer` runs one Rust task per listener, with the same scheduling as before (one frame per 20 ms slot, at most 4 per wake-up, no bursts to the network). The VoiceAgent TTS drain feeds it directly: no thread-safe callback per frame, and no Opus encode into an unsent sidecar track. JS keeps the control calls and a once-a-second stats poll. New `AudioMixGraph` methods: `startNativePump`, `stopNativePump`, `pauseNativePump`, `resumeNativePump`, `burstNativePump`, `discardNativeTts`, `nativePumpStats`.
  - **Inbound audio:** `VoiceAgent.start()` reads the inbound track in a Rust task, pushes frames into the mix graph when the session is mixed, and passes the real frame duration (60 ms packets were counted as 20 ms). This applies when the inbound track is a native `RemoteAudioTrack` whose `readSample` is not wrapped in JS; wrapped tracks keep the JS loop. New `VoiceAttachOptions.nativeInbound` and `RemoteAudioTrack.setReadSampleTee()` (recorders get the inbound PCM without wrapping `readSample`).
  - **Speech events:** a Rust forwarder moves every event into an unbounded per-agent queue, and the SDK awaits `nextSpeechEvent()` instead of polling every 10 ms. A slow JS consumer can no longer miss events when the 256-slot event channel lags.
  - **Fallbacks:** `NWR_MIX_NATIVE_PUMP=0` and `NWR_NATIVE_INBOUND=0` select the JS loops. The JS loops are also used automatically for mock mix graphs and non-native tracks.
- **speech**: the C1 "no partial" pure-stall branch (no PCM for `sttListenTimeoutMs`) no longer closes a stream while VAD is in speech. A frozen inbound reader looks like a stopped sender while its audio is only delayed. In that case only the hard timeout (3 × `sttListenTimeoutMs`, 12 s by default) applies. A sender that stops completely mid-speech now gets `user_stt_not_found` after 12 s instead of 4 s; frames that keep flowing close as before.

### Fixed

- **helpers**: the client-mix pump dropped the oldest agent TTS frames once its queue held 1 s. A host whose JS event loop fell behind (CPU starvation) lost the middle of the agent's reply. The queue is now unbounded and a throttled `[mix] tts backlog` warning reports the backlog. A barge-in that flushes TTS (`bargeIn.flushTts` not `false`) or a manual `flushTts()` discards the queued reply.
- **speech**: the C1 change above also fixes lost words after a multi-second stall of the inbound reader (the stream was closed mid-phrase and the following audio was trimmed).
- **speech**: a short, quiet first word was lost when it was below `minSpeechDurationMs` and followed by a pause longer than the pre-roll. Example: "Okay" with 160 ms above the VAD threshold, then 1.4 s of silence; the final was "one two three …". Such bursts are kept for up to 3 s and prepended to the next utterance, with no duplicate when part of the burst is still in the pre-roll. A half-lost first word, with the pause slightly shorter than the pre-roll, is fixed too.

### CI and tests

- **test**: deterministic tests for every fix:
  - `client-audio-mixer-tts-never-drop.test.ts`: 400 frames into a stalled pump all come out;
  - `c1_reader_stall_test.rs`;
  - `stt_short_first_word_test.rs`;
  - native pump, inbound loop and event-forwarder integration tests.
- **test**: new Sherpa smoke `start:roundtrip-c1-timeouts` (in the example CI list) covers the C1 4 s / 12 s contract over loopback WebRTC.
- **test**: the `no-audio-queue-drop` source scan fails a PR that adds "length cap, then drop the head" to audio queues in helpers, sdk or bindings.
- **docs**: `docs/performance.md` has the media-loop numbers and the behavior under CPU starvation. New probe `scripts/perf/js-thread-probe.mjs`.

## [0.9.48] - 2026-10-14

### Added

- **helpers** — `SessionPod`: `preparedSessionJoinGraceMs` option for the idle grace of a prepared session that no client has joined (defaults to `neverConnectedRejoinGraceMs`).

## [0.9.47] - 2026-10-13

### Fixed

- **speech** — `stt_stream_end` carries `reason` (`listen_timeout` | `finalize_timeout` | `pcm_stall` | `end_of_utterance` | `vendor_final`); an utterance with no transcript now ends in `user_stt_not_found` instead of no event / an empty final.
- **speech** — `user_stt_not_found` carries `reason` (`no_partial` C1 timeout, `no_transcript` stream closed with nothing, `empty_final`). A vendor `Final("")` after VAD end now ends in `user_stt_not_found` (`empty_final`) instead of an empty `user_speech_final`. New speech that supersedes a pending utterance with no vendor final now closes it first (last-partial final, or `user_stt_not_found`) instead of dropping it silently. New SDK type `SttNotFoundReason`.

## [0.9.46] - 2026-10-13

### Fixed

- **core / ICE** — One wedged UDP socket could stop ICE for the whole peer. webrtc-ice 0.17.1 runs a single 200 ms connectivity-check loop per agent and awaited every STUN write with no bound, so a host candidate whose socket stopped reporting writable (seen on macOS on one of the host's own IPv6 addresses) froze checks and nomination for every pair. The peer stayed in `checking`, or ICE connected while DTLS never started. `webrtc-ice` is now vendored under `third_party/webrtc-ice` with each STUN write on a UDP candidate bounded at 100 ms; a slower write counts as a lost datagram and STUN retransmits. TCP candidate writes are unchanged. Local macOS stress: about 1 stall per 200–800 loopback pairs before, 5 in 3,000 after.

### CI and tests

- **test** — the vendored webrtc-ice suite runs in PR CI ("cargo vendored webrtc-ice"), including a conn whose writes never complete; an ignored `connect_stall_stress` harness for loopback offerer/answerer pairs.

## [0.9.45] - 2026-10-13

### Fixed

- **speech** — After a speech end, the gate hold sent the next phrase's onset to the closing STT stream while VAD was still pending, so both utterances counted it ("Okay. Once" + "one, two" under CPU starvation). Frames that arrive during the hold now wait in a bounded buffer: at the next SpeechStart they become the new stream's pre-roll, and on a brief gap or any other end of the hold they go to the open stream in order. No frame is dropped.
- **sherpa** — A process that exited while a blocking thread was still inside a Sherpa native call (for example a TTS synthesis abandoned after the bounded worker join timed out) could abort with `fatal runtime error: Rust cannot catch foreign exceptions` (exit 134), because ONNX static destructors ran under that thread. The exit handler now waits for in-flight TTS, STT and LID native calls to finish, bounded at 10 s, so exit never hangs. A live process was not affected.

### CI and tests

- **ci** — rustc is pinned to 1.99.0, and CI enforces `cargo fmt` and `clippy -D warnings`.
- **ci** — the coturn sidecar image is pinned (`latest` rejected the CI arguments).
- **test** — `stt_split_onset_test` (scripted STT, onset counted by one utterance only) and `tts_exit_inflight_test` (subprocess exits during an abandoned synthesis; no abort).

## [0.9.44] - 2026-10-12

### Fixed

- **helpers** — a peer whose ICE connected but whose connection never reached `connected` (stalled DTLS handshake) is now closed after `connectStallTimeoutMs` (default 10 s) instead of hanging; `onConnectStall` reports it.
- **mixer** — A listener whose render ran late no longer loses audio silently. It used to step one tick per render, so each skipped pump slot added permanent lag, and past 8 ticks the listener jumped to the present and skipped up to 9 popped frames while `mixStats` stayed clean. A late listener now catches up by one tick per render, receiving two ticks merged with the queue's cross-fade (`listenerCatchupCompressed`); only beyond 8 ticks behind does it jump, and every skipped frame is counted in `listenerSkipped`. Both are in `mixStats`, the helpers queue-pressure warning (`listenerCatchupCompressed`, `listenerSkipped` fields) and `voice_mix_frames_total{outcome=listener_catchup_compressed|listener_skipped}`.
- **speech** — The C1 listen timeout (`sttListenTimeoutMs`, no STT partial) now runs on media time: it fires only when that much audio reached the agent and the same time passed on the wall clock, so audio that arrives late or slowly is no longer closed as "not found" mid-speech. Wall time alone still closes it when inbound PCM has stopped completely. The wall-clock C1/C2 ticker also skips ticks while an inbound call is running, so a slow finalize is no longer force-closed a second time (duplicate empty `user_speech_final`).

### Added

- **speech** — `VOICE_FINALIZE_TRACE=1` prints one `[voice-debug] finalize path=…` timing line per finalize decision (no transcript text).
- **helpers** — `VoiceAgentSessionHost` logs the selected ICE candidate pair on each ICE state change (`ice=<state> ice_pair local=… remote=… protocol=… state=… pkts_tx=… pkts_rx=… stun_req_tx=… stun_resp_rx=… last_rx_ms=…`): candidate types, protocol, local port and counters, no addresses. The stats read is bounded (500 ms) and at most one runs per peer. `readSelectedIcePair` and `formatIcePairLine` are exported.
- **helpers** — `clientMixerWarn` option on `SessionPod` and `VoiceAgentSessionHost`; mixer queue-pressure warnings also pass structured fields (`peerId`, `compressed`, `concealed`, `overflowCompressed`, `decodeErrors`, `depth`, `target`) as a second argument (message unchanged). The `ClientMixerWarn` type is exported.
- **mixer** — `voice_mix_frames_total{outcome}` OTel counter (`played|compressed|concealed|overflow_compressed|decode_error`, no per-session labels); equals the sum of `mixStats` across sources. Release builds with `otel`.
- **Core / Opus** — The encode bitrate is capped per packet duration so a payload stays at or below 1000 bytes (inside the 1200-byte RTP MTU). 20 ms packets keep the configured bitrate (default 400 kbps); 40 ms and 60 ms packets are capped at 200 kbps and about 133 kbps. Before, a 60 ms packet at the default was about 3 kB and receivers dropped it.
- speech/sdk: new speech event `tts_phrase_cache_hit` with `chars` (Unicode scalar count, no text), emitted when a reply or one synthesis job of it is served from the phrase cache; `TtsProvider::take_cache_hit()` reports it.
- speech: the phrase cache covers every TTS vendor by default (`VOICE_TTS_PHRASE_CACHE_VENDORS` default `*`); the cache key includes the TTS endpoint.

### Fixed

- **sdk** — `createOffer` waits (≤ 5 s) for data channels whose native create is still in flight, so an offer right after `createDataChannel` always includes `m=application` (fixes channels that never opened under CPU load, e.g. with `autoNegotiate`).
- **sdk, helpers** — An offer could miss the data channel (`m=application`) when the native `createDataChannel` ran late (a starved host). ICE and DTLS connected, but the control channel never opened. New `RTCDataChannel.nativeReady` resolves once the native channel exists; the session host awaits it (bounded at 5 s) before creating the offer.
- **helpers** — `getInboundAudioStats()` returned `null` from `onPeerDisconnected` because the peer connection was already closing. The host now reads the stats just before closing and the disconnect context returns that snapshot (bounded at 500 ms; `null` if unavailable). Teardown waits at most 500 ms for it. Live sessions still read live.

### CI and tests

- **ci** — the release-tag gate builds native first and checks the binding exports (`scripts/ci/check-native-exports.mjs`) before the quality and test steps.
- **ci** — the PR quality job now runs `format:check`, and Prettier drift in the tree is fixed.
- **test** — the control-channel remote-close test is a bounded integration test, with a guard against importing the native binding from unit tests.
- **test** — mix integration oracles count designed compression and concealment instead of treating them as loss; the Sherpa roundtrip failure message names host suspension.

## [0.9.43] - 2026-10-11

### Added

- **helpers** — `VoiceSessionContext.getInboundAudioStats()` returns `{ packetsReceived, bytesReceived }` for the tab's inbound audio (summed over its `inbound-rtp` audio stats) or `null` when the connection is closed, has no inbound audio, the stats call fails, or `timeoutMs` (default 500) passes. It is callable until the peer connection closes, including from `onPeerDisconnected`. The `InboundAudioStats` type and `readInboundAudioStats()` are exported.

## [0.9.42] - 2026-10-11

### Fixed

- **mixer** — sources are buffered in an adaptive per-source FIFO instead of a single latest-frame slot, so bunched or jittered audio is no longer overwritten; backlog is time-compressed and gaps concealed, both counted (`mixStats`).
- **mixer** — Opus packets longer than 20 ms (40 and 60 ms) decode to all of their audio instead of being replaced by silence; the conference inbound loop queues every frame and counts undecodable packets (`decodeErrors`).
- **conference** — the per-listener render loop advances the mix clock by its scheduled tick time, so a late task no longer skips one source frame and repeats another.
- **mixer** — after an idle gap the first render processes one tick instead of eight, so frames that arrive bunched after a pause play in order rather than being skipped for a listener that joined the render loop late.
- **mixer** — a pause in a source (DTX, mute, a turn break: an inter-arrival gap over 200 ms) is no longer counted as jitter, so the queue target depth stays low after every pause instead of jumping to 8 frames (+160 ms) and decaying slowly. The first frame of the next talk-spurt waits for the normal prefill.
- **mixer** — a listener whose render slot lies before the shared media clock (another listener's later slot advanced it) no longer plays a tick ahead of its time and then repeats that frame at its next slot.
- **helpers** — the client mix pump renders at its scheduled slot time (`renderOutput(id, atMs)`), so a late timer or a catch-up double render plays the next frame instead of repeating the previous one. Concealment before a source's first played frame no longer triggers a queue-pressure warning.

### Added

- **sdk** — `AudioMixGraph.mixStats(participantId)` returns the per-source queue counters (`pushed`, `played`, `compressed`, `concealed`, `overflowCompressed`, `decodeErrors`, `depth`, `target`).
- **helpers** — `ClientAudioMixer.mixStats(peerId)` passes the counters through, and the mix pump logs one warning per source (at most one per 10 s) when compression, concealment, overflow merging or decode errors increase, with the peer id, the counter deltas, queue depth and target.
- **bindings / sdk** — `renderOutput(listenerId, atMs?)` renders at a scheduled time on the caller's monotonic millisecond clock (`performance.now()`): the same `atMs` returns the same tick for every listener, and `atMs + 20` the next frame.

## [0.9.41] - 2026-10-11

### Fixed

- **dtls** — a lost final DTLS handshake packet could leave a peer stuck connecting. The side that sends the last handshake flight now resends it when the peer retransmits (RFC 6347 section 4.2.4). Ships as a vendored `dtls` 0.17.1 patch until upstream releases a fix.
- **ci** — the 10-session LID echo step waits for every final of an echo reply the speaker's STT splits in two, and its debug re-run stays inside the CI step budget (guarded by a test).
- **ci** — the vendored `dtls` crate's tests run in CI, including a seeded packet-loss and reorder handshake test for the final-flight resend.
- **helpers** — the listener-mute mix integration test waits for the tone instead of reading a fixed window, so it no longer fails on a busy host.

## [0.9.40] - 2026-10-10

### Fixed

- **sherpa** — lexicon VITS models such as Melo TTS (`vits-melo-tts-zh_en`) load without an `espeak-ng-data` directory. When a model ships `lexicon.txt`, the loader passes the lexicon, the `dict/` directory and the bundled rule FSTs to sherpa-onnx. Piper models are unchanged.
- **sherpa** — `model.onnx` is preferred, and `.onnx` files of 1 KiB or less (git-lfs pointer files, such as the `model.int8.onnx` in the upstream Melo tarball) are never picked as the model.

## [0.9.39] - 2026-10-09

### Changed

- **speech** — Voice latency histograms use explicit 50 ms buckets up to 1 s (then 1.1-1.5 s, 1.75 s, 2 s, 2.5 s, 3 s, 4 s, 5 s, 7.5 s, 10 s), so percentiles no longer collapse to 737.5 ms for samples between 500 and 750 ms.

### Fixed

- **ci** — the release publish job uses one wall-clock deadline for all npm registry waits instead of a separate timeout per wait.
- **helpers** — a `client_hangup` that arrives on a replaced session's control channel after a rejoin no longer closes the rejoined peer; the close is scoped to the session that received it.
- **tests** — the CI-run example loopbacks (`examples/voice-agent/src/shared-loopback.ts`, `DEMO_ICE_SERVERS`) use host candidates only instead of a public STUN host, which timed out waiting for `ontrack` when DNS stalled. The loopback ICE guard now also scans `examples/`.

## [0.9.38] - 2026-10-09

### Fixed

- **core** — data channel messages that arrive before `onmessage` is set (e.g. sent by the remote right at open) are buffered and delivered in order instead of being dropped.

## [0.9.37] - 2026-10-08

### Fixed

- **core** — STUN/TURN hostnames are resolved with a 2 s bound (`WEBRTC_ICE_RESOLVE_TIMEOUT_MS`) before ICE gathering; a host that does not resolve in time is skipped instead of stalling gathering. `getConfiguration()` still returns the hostnames you set.
- **helpers** — while a host waits to recycle after a stuck peer close, the same peer can still rejoin its session; new sessions stay refused.
- **tests** — loopback tests in every package and crate use host candidates only (no STUN hostname); a guard enforces it.
- **core** — `WEBRTC_INCLUDE_LOOPBACK_CANDIDATES=1` gathers 127.0.0.1 host candidates (off by default); Rust loopback tests use it so they pass on macOS with the firewall on.

## [0.9.36] - 2026-10-08

### Fixed

- **helpers** — a replaced peer connection's late `closed` event no longer tears down the session that replaced it after a client rejoin.

## [0.9.35] - 2026-10-08

### Fixed

- **speech (otel)** — voice metrics now carry the process resource from `OTEL_RESOURCE_ATTRIBUTES` (e.g. `service.instance.id`), so several pods no longer share one metric series.

### Changed

- **ci** (internal) — release publish waits up to 2 h (was 30 min) for deferred platform packages to appear on the npm registry; the `Publish release` job now has `timeout-minutes: 180`. Guard test: `scripts/ci/wait-for-pending-npm-packages.test.sh`.

## [0.9.34] - 2026-10-08

### Added

- **speech** — per-project turn latency metrics: `voice_stt_finalize_ms`, `voice_final_to_audio_ms`, `voice_turn_response_ms` histograms and the `voice_turn_response_abandoned` counter (labels `project_id`, plus `stt.vendor` / `tts.vendor` on the histograms).

### Changed

- **speech** — `voice_tts_first_audio_ms` and `voice_tts_first_chunk_ms` now carry a `project_id` label (the Rust record functions take a `project_id` argument).

## [0.9.33] - 2026-10-08

### Fixed

- **cluster-tts** — a synthesis start refused with `UNAVAILABLE`/`RESOURCE_EXHAUSTED` (speech pod loading, full, or restarting) waits up to `SPEECH_TTS_OPEN_WAIT_MAX_MS` (30 s) instead of failing; new `tts_wait` speech event and `cluster_tts_open_*` metrics.
- **speech** — a failed reply no longer ends the voice session; the agent emits an error event (`agent_speak_failed`) for that reply and keeps listening.

### Changed

- **speech** — `VoiceAgent` `send_text_to_tts` (and the SDK `speak` path) resolves instead of rejecting when the synthesis of that reply fails; listen for the `agent_speak_failed` speech event to detect it. Playback failures and "TTS not configured" still reject.
- **helpers** — a voice peer whose transport drops is kept for 10 s (`transportDisconnectGraceMs`, was 5 s) and an empty session for 5 s, so a short network outage no longer ends the conversation; intentional ends (`client_hangup`, the client closing its control data channel, connection `closed`) release the session at once without the rejoin grace.

## [0.9.32] - 2026-10-07

### Fixed

- **speech** — A late STT final of the previous utterance is dropped when the next utterance starts, instead of being emitted as the new turn's `user_speech_final` (`SttProvider::discard_queued_transcripts`).
- **cluster-stt** — `finalize_utterance` waits up to 8 s (was 2 s) beyond queued audio for a lagging speech pod's final before the fallback from the last partial.

### Removed

- The `[voice] stt stream open refused…` log line (it fired on every normal open).

## [0.9.31] - 2026-10-07

### Fixed

- **speech** — Voice turns wait for a refused cluster STT stream open (a speech pod at its stream cap) instead of ending with `user_stt_not_found`; cap `vad.sttOpenWaitMaxMs` (default 120 s, `0` = old behaviour). `finalize_utterance` waits for the open too (`SPEECH_STT_OPEN_WAIT_MAX_MS`). New `SttProvider::stream_open_pending()`.

## [0.9.30] - 2026-10-07

### Added

- **cluster-stt** — Optional Transcribe stream per user utterance: `CLUSTER_STT_STREAM_PER_UTTERANCE=1` (default off, read once per process) closes the stream after each utterance is finalised and opens a fresh one on the next speech, so every turn is placed on the least-loaded speech server instead of staying on the server the call first reached. Audio that arrives while a stream opens is held and sent in order, including across refused opens. Per-client override `ClusterSttOptions { stream_per_utterance }`. New metrics `cluster_stt_utterance_streams_total` and `cluster_stt_stream_open_ms{reason}`.
- **signaling** — `SignalingServer.listen(port, host?)` (shipped in 0.9.29): bind to a specific address; without `host` the behaviour is unchanged.

### Changed

- **cluster-stt** — The STT client keeps one gRPC channel per session and reuses it for every stream it opens.

## [0.9.29] - 2026-10-06

### Added

- **speech** — Time to first audio on every agent reply, measured from the speak request: `firstChunkMs` (first PCM chunk from the TTS vendor) and `firstAudioMs` (first outbound frame queued for the caller) on the `agent_speaking_start` event, and OTel histograms `voice_tts_first_chunk_ms` / `voice_tts_first_audio_ms` (attribute `tts.vendor`). Barge-in, flush, `stop()` and playback failures clear a pending timing, so the next reply is timed from its own request.

### Changed

- **sherpa-tts** — A reply's first sentence is synthesised before later sentences of replies that are already playing (`TtsSlots`, two priorities, FIFO within each; a waiting continuation is never starved). When the first sentence is longer than 12 words it is cut at the first comma after at least 4 words, so the first audio arrives sooner.
- **sherpa** — Models load outside the pool map lock (per-key single flight): a cold load of one model no longer blocks lookups of models that are already loaded, and a failed load is retried by the next caller.

## [0.9.28] - 2026-10-06

### Added

- **speech** — Phrase cache for repeated TTS lines in `VoiceAgent` (`CachingTtsProvider`), for every TTS vendor. It is on by default for `local-sherpa` and `cluster-sherpa`; cloud vendors are opt-in via `VOICE_TTS_PHRASE_CACHE_VENDORS`. A byte budget bounds it (`VOICE_TTS_PHRASE_CACHE_MAX_BYTES`, default 16 MiB; `VOICE_TTS_PHRASE_CACHE_MAX_ENTRY_BYTES`, default 2 MiB), and `VOICE_TTS_PHRASE_CACHE=0` turns it off. Only syntheses that ran to the end are stored; cancelled, errored or cut-short ones never are. New trait method `TtsProvider::synthesize_progressive_with_status` reports completeness. New gauge `sherpa_tts_phrase_cache_bytes`.

### Changed

- **sherpa-tts** — `SherpaTts` no longer caches phrases itself; the cache now lives in `VoiceAgent`. `SHERPA_TTS_PHRASE_CACHE` and `SHERPA_TTS_PHRASE_CACHE_MAX_ENTRIES` are no longer read. Servers that build Sherpa providers directly (not through `VoiceAgent`) hold no phrase cache.
- **sherpa-tts** — The streaming resampler keeps at most two source samples instead of the whole utterance, and writes stereo output in one pass. Streaming peak memory for 10 s of audio drops from about 0.9 MB to 0.14 MB, and resampling is about 25 % faster. Output is byte-identical.
- **speech** — One blocking hop per STT audio frame (`SttProvider::push_and_poll`); Sherpa skips reading the result when no decode step ran. PCM fields in the speech gRPC proto are `bytes::Bytes` (no copy).

## [0.9.27] - 2026-10-06

### Changed

- **sherpa-tts** — Synthesis runs sentence by sentence and frees the synthesis slot between sentences, so a short reply in another session waits at most one sentence instead of a whole long reply. Sentences with fewer than 4 words are merged with a neighbour, and pieces over 300 characters are cut at a comma or space, which also bounds peak memory. Each utterance is resampled once instead of twice.

### Fixed

- **speech** — A `VoiceAgent` dropped without `stop()` stops playing out its current TTS utterance within one frame and releases its PCM writer, instead of finishing the utterance first.

### Added

- Micro benchmarks (inbound frame, TTS drain, resample, Opus encode, idle agents), an allocation guard for inbound frames, and `scripts/perf/run-perf-baseline.sh` / `compare-perf.mjs`.

## [0.9.26] - 2026-10-06

### Fixed

- **sherpa-tts** — A synthesis cancelled by barge-in, flush or a dropped client is no longer stored in the phrase cache, so the next play of the same text is not truncated.
- **speech** — TTS audio reaches the sink in chunks of at most 1 s, and the cluster speech clients accept messages up to 16 MiB, so utterances longer than about 22 s no longer exceed the gRPC message limit.
- **cluster-speech** — STT audio is never dropped when the speech service is slow. Queued audio is reported through `decode_backlog_ms()` and `stt_queued_ms_total()`, with warnings at 2 s and 10 s behind, and finalize waits for the backlog.
- **speech** — The language-ID buffer is capped at twice `lidMaxClipMs` instead of growing while speech stays open.
- **speech** — A `VoiceAgent` dropped without `stop()` is now freed with its STT session, TTS provider and buffers.

### Added

- `start:roundtrip-load` (full-stack Sherpa load roundtrip with a capacity mode) and `start:roundtrip-barge-replay` in the local Sherpa example.

## [0.9.25] - 2026-10-05

### Fixed

- **speech** — fix(speech): `replayLastUtterance` and `updateStt` no longer blocked after agent TTS playback ends (stale finalize-pending state).

## [0.9.24] - 2026-10-05

### Fixed

- **speech** — `releaseSttHold({ replay: true })` and `replayLastUtterance()` now wait (up to `SPEECH_STT_READY_WAIT_MS`, default 15 s) until the new STT stream is open before replaying, and a replay final that arrives after the release returned keeps `replay: true` (for up to 15 s). Before, a speech backend that rejects new streams for a while after it starts made the replay stall in finalize and the late final came out as a new utterance. The cluster-sherpa STT also logs a denied stream open once, then every 5 s, instead of every 200 ms.

## [0.9.23] - 2026-10-04

### Fixed

- **speech** — Language ID `minSpeechMs` now counts speech from the first to the last voiced frame (VAD), not the buffered audio length. Pauses between words count; silence after the caller stops speaking (endpoint tail, gate hold) no longer does, so a short utterance followed by silence no longer passes the threshold. `early` timing starts the identify only after `minSpeechMs` of actual speech.
- **speech** — The final that follows `releaseSttHold({ replay: true })` is now flagged `replay` on every finalize path (vendor final, last-partial fallback, forced close), so hosts no longer treat it as a new utterance.

## [0.9.22] - 2026-10-04

### Added

- **sdk / helpers** — The client `speech_event` wire message now carries every optional `SpeechEvent` field that was previously dropped: `holdMode` and `bufferedMs` on `stt_hold_started`; `holdOutcome`, `bufferedMs` and `droppedMs` on `stt_hold_ended`; plus `utteranceId`, `replay`, `replacesUtteranceId` and `languageMismatch` on any event that sets them (`VoiceControlSpeechEventMessage`, `speechEventToControlMessage`). `modelPath` / `endpoint` / `voice` stay server-side.
- **helpers / sdk** — `VoiceAgentSessionHostOptions.speechEventFilter?: (event) => boolean` (and a `filter` option on `forwardVoiceAgentSpeechToDataChannel`) decides which speech events reach the client's voice-control channel, so hosts that send their own enriched copy of an event no longer need to patch host internals. `voiceHandler.onSpeechEvent` is unaffected.
- **speech / sdk** — Per-utterance non-interruptible speech: `sendTextToTTS(text, { interruptible: false })` (Rust `SendTextToTtsOptions.interruptible`, NAPI `sendTextToTts(text, nonBlocking?, interruptible?)`). While a protected utterance synthesizes or plays, VAD and STT-partial barge-in do not flush or cancel it and emit no `barge_in` / `agent_speaking_end`; later queued utterances stay interruptible, and `flushTts()` / `stop()` / `updateTts({ cancelInflight: true })` still stop it. Default stays `interruptible: true`.

### Fixed

- **speech** — A blocking `sendTextToTTS` and `wait_tts_playback_idle` could return before the first audio frame was written (seen on a CPU-starved Linux host as "played 0 ms"). The drain worker now holds popped chunks as in flight until its pass has written them, and a job popped from the synthesis queue counts as pending until synthesis starts.

## [0.9.21] - 2026-10-04

### Added

- **speech / sdk** — New speech event `language_id_skipped` (`utteranceId`, `reason`: `too_short` | `deferred_tts` | `no_audio`, `speechMs`; no transcript text; Rust `SpeechEventKind::LanguageIdSkipped`, NAPI `JsSpeechEventType.LanguageIdSkipped`, `SPEECH_EVENT_TYPE.languageIdSkipped`). Emitted exactly once per utterance when no language decision will be made (buffered speech below `minSpeechMs`, no audio, identify deferred while TTS is active, or an identify that returned no usable code: reason `undetermined`), before `user_speaking_end` and `user_speech_final`. The first outcome per utterance is always reported (`user_language` or `language_id_skipped`); a first identify result is now emitted as `user_language` even when its code equals the previous utterance's code. Hosts that hold finals for `user_language` can release them immediately instead of waiting for a fallback timeout.
- **speech / sdk** — `languageId.timing?: 'end_of_utterance' | 'early' | 'continuous'` (Rust `LanguageIdTiming`, NAPI `timing`, SDK `LanguageIdTiming`). `early` runs exactly one identify as soon as `minSpeechMs` is buffered during the utterance and never again for it (same CPU as the default `end_of_utterance`, but earlier); `continuous` repeats passes. `continuous: true` remains as a deprecated alias for `timing: 'continuous'`; an explicit `timing` wins. Default stays `end_of_utterance`.

## [0.9.20] - 2026-10-04

### Added

- **speech / sdk** — Host-controlled STT hold for slow STT swaps (cold model pools): `VoiceAgent.beginSttHold({ mode: 'buffer_replay' | 'first_utterance', maxBufferMs? })`, `releaseSttHold({ replay })`, `cancelSttHold()` (Rust `begin_stt_hold` / `release_stt_hold` / `cancel_stt_hold`, NAPI, `@node-webrtc-rust/sdk/voice`). While held the current STT is not fed and not polled, so no final or partial from the old model reaches the host; VAD and `user_speaking_*` events keep flowing. User PCM is buffered natively (bounded, default 45 s, cap 120 s, oldest dropped first) starting with the audio of the utterance in progress. `release` decodes it through the new STT (finals with `replay: true`, `replacesUtteranceId`), then live audio follows with no gap or duplicate; `cancel` feeds the old STT. New events `stt_hold_started` / `stt_hold_ended` carry `holdMode`, `holdOutcome`, `bufferedMs`, `droppedMs` (no transcript text).
- **speech / sdk** — `replay.maxAgeMs` config for `replayLastUtterance()` (default 10 s unchanged, cap 120 s).

### Fixed

- **speech** — The utterance replay ring now also keeps the SpeechStart pre-roll / onset audio, so `replayLastUtterance()` and the STT hold replay the whole phrase instead of starting a few hundred ms late.

## [0.9.19] - 2026-10-04

### Fixed

- **speech** — `VoiceAgent.stop()` no longer hangs when a TTS worker cannot be cancelled. After the 2 s join bound `stop()` aborted the worker and then awaited it without a limit; a worker parked in a blocking section (the NAPI PCM writer calls `block_in_place` + `block_on(write_sample)`, which stalls when nothing consumes the outbound track) cannot be cancelled, so `await agent.stop()` never resolved. The wait after abort is now bounded (500 ms) and `stop()` returns the existing `TtsShutdownUnhealthy` recycle signal. Covered by `stop_blocked_writer_test` and, for the open-STT-utterance case, `stop_open_utterance_test` (Sherpa, opt-in).
- **speech** — Constructing a `VoiceAgent` with `languageId` no longer waits for a Whisper LID model that another session is loading. `SherpaLanguageId::new` (called on the Node main thread or a tokio worker) checked "already loaded?" under the `lid` pool map lock, which `get_or_create_lid` holds for the whole model load, so a second session's setup stalled for the load (about 0.7 s warm on CI, longer cold) and with it every session served by that thread. The check now reads a separate `lid_loaded` set that is never held across a load. Inference was already off the audio path (one dedicated OS thread per identify, serialised on the shared model's mutex). Covered by `pool::tests::spawn_lid_preload_does_not_wait_for_a_model_that_is_loading`.
- **examples** — `start:roundtrip-counting-echo-lid-multi` no longer fails with a truncated inbound transcript (for example `Okay, one, two, three, four five`) on a CPU-starved host. The collector resolved from a wall-clock partial fallback (`finalizeWaitMs` after the last partial) while the STT pipeline was only late; the full final arrived afterwards. `ListenerUtteranceCollector.finalAfterPartialFallback` now waits event-driven for that real final, and a final that never arrives still fails the assertions on the partial. The failure reproduces on `release/0.9.17` as well as `0.9.18`, so it is not a 0.9.18 regression.

## [0.9.18] - 2026-10-04

### Fixed

- **speech** — Fixes a pool deadlock present in 0.9.16 and 0.9.17: `SherpaModelPool` held its `stt` map lock while taking the `lid` lock (entry gauge) and the `lid` lock while taking `stt`, so loading a new STT model (for example an STT swap or a new `VoiceAgent` on another model) while the first LID identify was loading the Whisper model froze `VoiceAgent.start()` forever. Map locks are no longer nested; `lid_shared_model_test::stt_and_lid_loads_overlap_without_deadlock` guards it.
- **speech** — Spoken-language-ID model is now loaded once per process and started in the background when a `VoiceAgent` with `languageId` is constructed, instead of on the first identify of each process. The first utterance's `user_language` no longer waits for the Whisper model load (first-utterance `user_language` landed 1.2-4.7 s after the final on cold staging pods). Pool keys use the canonical model directory, and `VOICE_DEBUG=1` logs `LID model load` / `LID compute` timings (ms, sample counts; no transcript text).

### Added

- **sdk** — `preloadLanguageId({ modelPath })` (`@node-webrtc-rust/sdk/voice`, native `preloadLanguageId`) loads the shared LID model at host boot so no session pays for it.

## [0.9.17] - 2026-09-29

### Added

- **sdk** — `VoiceAgent.updateStt` / `updateTts` for mid-session STT/TTS vendor swaps without a new `RTCPeerConnection`; `updateTts` accepts `{ cancelInflight?: boolean }` to cancel in-flight synthesis and flush playback before applying a new voice.
- **sdk** — `VoiceAgent.replayLastUtterance()` re-decodes the last finalized user utterance through the current STT after a swap; replay finals set `replay: true`, a fresh `utteranceId`, and `replacesUtteranceId` pointing at the original final.
- **sdk** — `SpeechEvent` / coordinator typings: `utteranceId`, `replacesUtteranceId`, and optional host lifecycle events `voice_language_switching`, `voice_language_changed`, `voice_language_switch_failed` on the `speech_event` stream.
- **docs** — [VOICE-API.md](packages/sdk/VOICE-API.md#mid-session-stttts-language-and-model-switch) documents mid-session language/model switch flow, `cancelInflight`, and `replayLastUtterance`; root README and `examples/voice-agent-local-sherpa-multi-client` replay demo cross-link the same contract.

**Compare:** [`release/0.9.16…release/0.9.17`](https://github.com/akirilyuk/node-webrtc-rust/compare/release/0.9.16...release/0.9.17)

## [0.9.16] - 2026-09-28

### Added

- **@node-webrtc-rust/voice-catalog** — First publish of the STT/TTS vendor allowlist package (JSON `catalog/vendors.json`, `catalog/azure-tts-voices.json`). Rust `vendor-*` crates embed the same files via `include_str!`. `examples/shared/voice-vendor-docs.ts` consumes the package instead of duplicating vendor metadata. Not bundled in NAPI/SDK; platform and CLI pin the npm version after this release.
- **vendor-google** — Hardcoded STT/TTS matrices from Google Cloud docs: V2 `StreamingRecognize` with `interim_results` for `chirp_3` / `chirp_2` / `telephony` (requires V2 recognizer path); V1 REST `speech:recognize` for `latest_long`; Chirp 3 HD `StreamingSynthesize` progressive TTS; Neural2 voices stay `text:synthesize`.
- **vendor-deepgram** — Listen model matrix (`nova-2`, `nova-3`) and documented live listen query params (`interim_results`, …). TTS Aura `/v1/speak` REST + WS and Flux `/v2/speak` REST + WS (`Speak` / `Flush`; server `SpeechStarted`, `SpeechMetadata`); `aura-*` vs `flux-*` endpoint routing.
- **vendor-elevenlabs** — TTS matrix: HTTP `/stream` progressive PCM and WebSocket `stream-input` (never for `eleven_v3`); full-body POST fallback. STT Scribe v2 Realtime WebSocket (`partial_transcript`, `committed_transcript`, manual `input_audio_chunk` commit).
- **vendor-cartesia** — TTS matrix with documented WebSocket models (`sonic-3`, …); WS `chunk` / `done` progressive path with `/tts/bytes` fallback; default model `sonic-3`.
- **vendor-assemblyai** — Streaming v3 WebSocket with documented `speech_model` query; `Turn` / `Terminate` messages (STT-only).
- **vendor-groq** — File multipart STT (`whisper-large-v3-turbo`, `whisper-large-v3`); full-body Orpheus TTS (`canopylabs/orpheus-v1-english`, `canopylabs/orpheus-arabic-saudi`). No live STT socket in Groq docs.
- **vendor-azure** — REST short-audio STT (`conversation` mode, final `DisplayText` only); REST SSML TTS with sample neural voices. Voice Live / SDK WS partials not implemented (documented gap).
- **vendor-aws** — Transcribe streaming STT (SDK, documented language codes); Polly `SynthesizeSpeech` neural PCM TTS. Generative synthesis stream out of scope.
- **docs** — `VOICE_VENDOR_REFERENCE.md`, `voice-vendor-docs.ts`, SDK README/VOICE-API streaming semantics, and live presets for all cloud vendors (dual-role Deepgram + ElevenLabs; groq/azure/aws env tables).

**Compare:** [`release/0.9.15…release/0.9.16`](https://github.com/akirilyuk/node-webrtc-rust/compare/release/0.9.15...release/0.9.16)

## [0.9.15] - 2026-09-28

### Fixed

- **speech** — ignore empty leftover `user_speech_final` while VAD is still speaking so a Zipformer / cluster-sherpa leftover Final cannot close the STT stream before the real utterance. In-process Sherpa already swallowed empty text; dedicated speech-service forwards empty `is_final`. (#264)

**Compare:** [`release/0.9.14…release/0.9.15`](https://github.com/akirilyuk/node-webrtc-rust/compare/release/0.9.14...release/0.9.15)

## [0.9.14] - 2026-09-28

### Added

- **vendor-openai** — README documents the STT model matrix, why Realtime uses WebSocket from the server (not a second WebRTC hop to OpenAI), and the JSON/base64 size (base64 +33%, ~38% total vs 24 kHz PCM at 20 ms frames; OpenAI bills duration, not encoded bytes).
- **vendor-openai** — Hardcoded STT/TTS capability matrix from OpenAI docs: file JSON, file SSE (`transcript.text.delta` / `transcript.text.done`), Realtime transcription via `POST /v1/realtime/client_secrets` (`session.type=transcription`) and `wss://api.openai.com/v1/realtime` with Bearer ephemeral `ek_…`, optional `session.update`, `input_audio_buffer` append/commit, and `conversation.item.input_audio_transcription` events. TTS `stream_format=sse` (`speech.audio.delta` / `speech.audio.done`). Default `gpt-4o-mini-transcribe` / `gpt-transcribe` use file SSE; `gpt-live-transcribe` uses Realtime live. `poll_transcript` waits while file/SSE/commit is in flight. (#261)
- **vendor-openai** — Matrix unit tests cover every documented STT model row; live matrix tests connect each documented STT/TTS model on every implemented transport (file JSON/SSE, Realtime live/committed-turn, TTS audio/SSE allow/deny). README Tests section maps live tests to matrix cells.

**Compare:** [`release/0.9.13…release/0.9.14`](https://github.com/akirilyuk/node-webrtc-rust/compare/release/0.9.13...release/0.9.14)

## [0.9.13] - 2026-09-28

### Fixed

- **vendor-openai** — transcribe catalog models (`whisper-1`, `gpt-4o-mini-transcribe`, `gpt-4o-transcribe`) with one `POST /v1/audio/transcriptions` on VAD end instead of the Realtime websocket, so `gpt-4o-mini-transcribe` is not sent to an unsupported Realtime session. Realtime remains for `gpt-transcribe` / `gpt-live-transcribe` only. Empty vendor text is not emitted as `user_speech_final`. (#258)

**Compare:** [`release/0.9.12…release/0.9.13`](https://github.com/akirilyuk/node-webrtc-rust/compare/release/0.9.12...release/0.9.13)

## [0.9.12] - 2026-09-27

### Fixed

- **vendor-openai** — stream STT audio on the Realtime transcription socket and commit once when the client VAD ends, so a multi-second phrase is not finalized after the first second. (#254)
- **vendor-openai** — stream TTS as chunked PCM (`stream_format: audio`). If that request fails before any audio is forwarded, use the buffered speech response. (#255)
- **vendor-sherpa** — start listening after the first TTS engine loads. (#253)

**Compare:** [`release/0.9.11…release/0.9.12`](https://github.com/akirilyuk/node-webrtc-rust/compare/release/0.9.11...release/0.9.12)

## [0.9.11] - 2026-09-26

### Added

- **speech** — `cluster-sherpa` vendor enum, gRPC proto, and config swap APIs. (#250)
- **vendor-cluster-speech** — gRPC client for the cluster speech service. (#251)

**Compare:** [`release/0.9.10…release/0.9.11`](https://github.com/akirilyuk/node-webrtc-rust/compare/release/0.9.10...release/0.9.11)

## [0.9.10] - 2026-09-18

### Fixed

- **helpers** — clear prepare `never_connected` pending end reason on join/transport-ready so data-only disconnects are not billed as never-connected (#247; leftover from #243).

**Compare:** [`release/0.9.9…release/0.9.10`](https://github.com/akirilyuk/node-webrtc-rust/compare/release/0.9.9...release/0.9.10)

## [0.9.9] - 2026-09-17

### Fixed

- **helpers** — `setTtsPose` / `clearTtsPose` update MixGraph pose only (no mix-queue drain / 25-frame flush), so rapid live orbit ticks do not clip in-flight TTS or clip PCM. (#244)
- **helpers** — expire never-joined prepared session slots. (#243)

### Added

- **helpers** — `AudioClipController.setPlayPose` / host `setPlayPose` to update a playing clip's world pose without restarting playback. (#244)

**Compare:** [`release/0.9.8…release/0.9.9`](https://github.com/akirilyuk/node-webrtc-rust/compare/release/0.9.8...release/0.9.9)

## [0.9.8] - 2026-09-14

### Fixed

- **speech** — C1 `user_stt_not_found` defers while Sherpa STT decode backlog is pending (`sttListenBacklogSlackMs`); `sttListenHardTimeoutMs` (default 3× `sttListenTimeoutMs`) caps the wait when the shared decoder is saturated.

**Compare:** [`release/0.9.7…release/0.9.8`](https://github.com/akirilyuk/node-webrtc-rust/compare/release/0.9.7...release/0.9.8)

## [0.9.7] - 2026-09-12

Agent speech no longer reaches clients chopped 20 ms on / 20 ms off (helpers 0.9.6 mix pump double-write); STT keeps sub-threshold speech onset in a continuous pre-roll; default spoken language ID starts at VAD `SpeechEnd`.

### Fixed

- **examples (sherpa):** echo-LID roundtrip harness reply prefix is now `Okay.` — Kroko emits no token for ~5% of Piper `echo.` renders even with full context (audio verified intact), which made the 10-session `roundtrip-counting-echo-lid-multi` gate fail by construction; the STT-level prefix assertion is unchanged.
- **speech:** STT pre-roll flush left-pads with silence to the ring capacity when a new recognizer stream starts from a cold inbound path (no frames before the talker's onset), so Zipformer always gets lead-in context before the first spoken word; Sherpa `roundtrip-counting-echo-lid` no longer drops the reply prefix when the listener had a silent inbound track.
- **speech** — STT pre-roll uses continuous lookback while the gate is closed: sub-threshold speech onset and preceding silence are retained in the ring and flushed at VAD `SpeechStart`, so the first word is no longer clipped when onset is quieter than the VAD threshold.
- **speech** — Default spoken language ID starts at VAD `SpeechEnd` in the STT close window (when TTS is idle and buffered speech reaches `minSpeechMs`). `user_language` precedes `user_speaking_end` and `user_speech_final` when `languageId.ttsExclusion` is enabled (default for `tts.provider: localSherpa`; remote/streaming TTS is never delayed). The final awaits in-flight LID only with exclusion on (fault-path `lidGateMaxWaitMs` only). TTS synthesis waits for any in-flight LID before starting a job when exclusion is on. When TTS is active at `SpeechEnd` with exclusion on, LID defers to playback drain. Clip fed to Whisper is capped at `lidMaxClipMs` (default 5000). Continuous mode (`languageId.continuous: true`) still identifies mid-utterance when TTS is idle.
- **helpers** — `ClientAudioMixer` mix pump wrote a TTS frame _and_ a silence frame per 20 ms (per-frame `kickMixPump` added in 0.9.6 / #224), so agent speech reached clients chopped 20 ms on / 20 ms off and clients' STT lost the first word. The interval pump is again the sole writer, sidecar TTS is queued, due frames are accounted on a wall clock (late ticks catch up without dropping frames), and empty slots during an active TTS stream skip instead of inserting silence.
- **speech** — TTS drain pacing uses drift-free absolute deadlines (`anchor + n × 20 ms`) instead of `sleep(20 ms)` after each write, so the native pacer no longer runs slower than the 50 Hz mix pump and periodically leaves an empty slot mid-utterance.

### Added

- **mixer / core** — `OpusDecoder::try_decode_payload` surfaces why a payload became silence (`DecodeError::{EmptyPayload, Packet, Output, Opus}`); `WEBRTC_DEBUG=1` now logs per-packet `read_rtp:packet` (ssrc/seq/ts/pt/marker/payload bytes) and `read_sample:decoded` (peak) / `read_sample:decode_failed` lines for remote audio tracks.

### Tests

- **helpers** — Mix/clip energy probes use a phase-continuous 500 Hz tone instead of a DC "loud" frame (Opus rejects DC, so the old stimulus decoded to silence ~200 ms after each step and only survived thanks to the fixed 0.9.6 double-write), and read remote tracks through a continuously draining `createLiveInboundReader` so windows measure live audio instead of stale receive backlog.

**Compare:** [`release/0.9.6…release/0.9.7`](https://github.com/akirilyuk/node-webrtc-rust/compare/release/0.9.6...release/0.9.7)

## [0.9.6] - 2026-09-11

Mix/mute/TTS APIs resolve orchestrator session UUIDs; TTS pose changes drain leftover mix outbound before pan flip. Whisper LID and Zipformer STT use isolated ORT thread pools.

### Changed

- **vendor-sherpa-onnx** — Isolate Sherpa ORT `num_threads` for Whisper LID (`SHERPA_LID_NUM_THREADS`, default 1) and Zipformer STT (`SHERPA_STT_NUM_THREADS`, default 1) so both sessions can run in parallel without sharing an all-cores intra-op pool.

### Fixed

- **helpers** — Mix/mute/TTS APIs resolve orchestrator session UUIDs to mix peer ids (`createMixGroup`, mute, `setTtsPose`).
- **helpers** — `setTtsPose` / `clearTtsPose` drain mix outbound (paced flush + `kickMixPump`) so dual-mono TTS pose flip is not peak-merged with leftover pan (voice-data-mix-smoke probes E/F).
- **helpers** — SessionPod integration matches staging clip-playback-smoke G then overlapping H (runner per-session `playAudio`, RMS before play) including local HTTP `/e2e/clip-playback.wav`. Mix-smoke A–F uses session UUIDs and dual-mono TTS sidecar.
- **speech** — C1 `user_stt_not_found` uses wall-clock time from VAD `SpeechStart`, not summed inbound PCM `duration_ms` (large client bursts no longer expire C1 early).

### Added

- **vendor-sherpa-onnx** — Ignored integration test proves Zipformer emits a non-empty transcript while Whisper `identify` is still in flight (`lid_stt_parallel_test`).

**Compare:** [`release/0.9.5…release/0.9.6`](https://github.com/akirilyuk/node-webrtc-rust/compare/release/0.9.5...release/0.9.6)

## [0.9.5] - 2026-09-11

Overlapping clip plays no longer wipe remaining MixGraph routes when an earlier play ends.

### Fixed

- **helpers** — `AudioClipController.teardownPlay` removes only the ending play’s mix input and reapplies remaining play routes instead of restoring stale pre-play snapshots (staging clip-playback-smoke probe H). SessionPod integration covers G→H without stop/drain. Mix-smoke TTS E/F uses `setTtsPose` + `sendTextToTTS` with session ids. (#219)

**Compare:** [`release/0.9.4…release/0.9.5`](https://github.com/akirilyuk/node-webrtc-rust/compare/release/0.9.4...release/0.9.5)

## [0.9.4] - 2026-09-10

Spoken language ID runs once per user utterance and no longer overlaps Piper TTS.

### Changed

- **speech** — Spoken language ID defaults to **once per user utterance** (~`minSpeechMs` of inbound speech), then stops until the next `user_speaking_start`. Opt in to `languageId.continuous: true` (runner `SHERPA_LID_CONTINUOUS`) to re-check during long utterances; continuous mode uses extra CPU and **can starve Piper TTS**, stretching gaps between sentences. (#215)

### Fixed

- **speech** — Defer language ID identify while TTS synthesis or playback is active; run deferred identify after `agent_speaking_end` so Whisper CPU does not stretch the gap before the first TTS sentence. (#215)
- **speech** — Skip hang-up `user_speaking_end` language ID when inbound speech already started identify for the utterance; only short utterances below `min_speech_ms` still force identify at hang-up (may defer until TTS idle). (#215)
- **ci** — Helpers default `npm test` excludes `*.integration.test.ts` so the quality job (no native `.node` required) cannot run SessionPod mix-smoke against leftover bindings. Integration job runs `npm run test:integration --workspace=@node-webrtc-rust/helpers`.

**Compare:** [`release/0.9.3…release/0.9.4`](https://github.com/akirilyuk/node-webrtc-rust/compare/release/0.9.3...release/0.9.4)

## [0.9.3] - 2026-09-10

Targeted clip play no longer leaks to non-target MixGraph listeners; left-only TTS follows pose pan.

### Fixed

- **helpers** — Subset `playAudio` pins non-target mix peers to explicit listener sources **without** the clip input, so implicit MixGraph hear-all cannot leak targeted clips (staging clip-playback probe G). `resolveParticipantId` maps orchestrator session ids to mix peer ids on the host and SessionPod. (#209)
- **helpers** — `listRegisteredPeers()` is graph-scoped across per-slot `ClientAudioMixer` wrappers that share one MixGraph (`shared_child_per_session`). Empty `peerIds` broadcasts to all mix-registered peers, not only the issuing host. SessionPod 3-session integration covers clip-playback-smoke probes G and H.
- **mixer** — `apply_pan_gains` downmixes `(L+R)/2` before equal-power pan so left-only Piper/Sherpa TTS follows `set_tts_pose` / placement (staging voice-data-mix probe E). (#209)
- **helpers** — SessionPod clip targeting asserts excluded inbound energy is much quieter than the target. Mix-smoke pumps left-only TTS sidecar and asserts right-loud after pose +x. (#209)

**Compare:** [`release/0.9.2…release/0.9.3`](https://github.com/akirilyuk/node-webrtc-rust/compare/release/0.9.2...release/0.9.3)

## [0.9.2] - 2026-09-09

Inbound STT/TTS no longer stall while on-device Whisper language identification runs.

### Fixed

- **speech** — Fire-and-forget language ID: inbound PCM processing no longer awaits Whisper inference. `user_speaking_end` and TTS playback stay responsive while LID runs in the background. (#205)
- **vendor-sherpa-onnx** — Sherpa LID runs on a dedicated OS thread instead of tokio `spawn_blocking`, avoiding contention with Zipformer STT and Piper TTS on the shared blocking pool. (#205)

**Compare:** [`release/0.9.1…release/0.9.2`](https://github.com/akirilyuk/node-webrtc-rust/compare/release/0.9.1...release/0.9.2)

## [0.9.1] - 2026-09-09

MixGraph leftover frames expire so positional TTS is not summed with stale mic.

### Fixed

- **mixer** — `FrameBuffer::current()` holds the latest mic frame for 40 ms (`2 × 20 ms`) then returns silence. Infinite hold summed leftover left-loud talkers with right-panned TTS (Voice+Data mix-smoke probe E L≈R). Multi-listener safe (no consume-on-read). (#202)
- **helpers** — TTS sidecar tee assembles leftover PCM into 20 ms frames, matching inbound `wrapInboundTrack`. SessionPod mix-smoke integration covers leftover drain then TTS pan. (#202)

**Compare:** [`release/0.9.0…release/0.9.1`](https://github.com/akirilyuk/node-webrtc-rust/compare/release/0.9.0...release/0.9.1)

## [0.9.0] - 2026-09-08

Native clip playback, on-device spoken language identification, and MixGraph inbound mix fixes.

### Added

- **Player** — Native `ClipPlayer` (Symphonia) decodes WAV / MP3 / OGG / FLAC / AAC-LC to 48 kHz stereo 20 ms frames. Play id, `buffering` | `playing` | `stopped` | `ended` | `error`, stop, and progressive byte sources (HTTP streams start before EOF). AAC ADTS and fast-start MP4/M4A preroll; `moov`-at-end stays `buffering` until the index exists. (#197)
- **helpers** — `VoiceAgentSessionHost.playAudio` / `getAudioPlay` / `stopAudioPlay`. Clips mix into Voice+Data MixGraph inputs (`play:{playId}`) or a voice-only outbound overlay. Omit `peerIds` to target all active voice clients. Optional `position` is `AudioPosition`: named `MixPlacement` **or** world `ClientPose` (mutually exclusive). `setTtsPosition` applies the same placement/pose to TTS. (#197)
- **SDK / mixer** — `AudioMixGraph.setSourceMixPlacement` / `clearSourceMixPlacement` so clip and TTS sources can pan independently of the talker. (#197)
- **Speech** — On-device spoken language identification via sherpa-onnx Whisper tiny. After ~1s of voiced audio, the pipeline emits `user_language` (`text` and `language` = ISO 639-1). `LanguageIdConfig`: `enabled`, `modelPath`, `allowlist`, `minSpeechMs` (default 1000). Re-emits only when the ISO code changes. Example: `start:roundtrip-language-id`. (#189)

### Fixed

- **helpers** — `ClientAudioMixer.wrapInboundTrack` keeps a per-peer leftover buffer so partial PCM reads are assembled into full 20 ms frames instead of dropped. Lazy mixer creation reuses an injected `clientMixGraph` instead of always constructing a private native graph. (#198)

**Compare:** [`release/0.8.1…release/0.9.0`](https://github.com/akirilyuk/node-webrtc-rust/compare/release/0.8.1...release/0.9.0)

## [0.8.1] - 2026-09-07

SessionPod shares one MixGraph for voice+data, plus global/listener mute and client mix status.

### Added

- **helpers** — `setGlobalMute` / `setListenerMute` / `getClientMixStatus` / `listClientMixStatuses` on `VoiceAgentSessionHost` and `SessionPod`. Global mute leaves the client in their mix group and disables STT unless `{ sttEnabled: true }`. Listener mute requires the same mix group and does not change STT. (#188)
- **helpers** — After global mute, pause mix pumps and burst the current post-mute mix so listeners do not keep hearing pre-mute WebRTC frames. Muted sources skip `pushFrame`; a silence frame clears the last-frame hold. (#188)

### Fixed

- **helpers** — `voice+data` `SessionPod` creates one shared `AudioMixGraph` and injects it into every session host so cross-session positional mix and mute apply to the same graph. Auto-create is voice+data only. (#188)

**Compare:** [`release/0.8.0…release/0.8.1`](https://github.com/akirilyuk/node-webrtc-rust/compare/release/0.8.0...release/0.8.1)

## [0.8.0] - 2026-09-02

Positional MixGraph mixing, compile-by-default inbound RNNoise, and a runtime STT toggle.

### Added

- **Speech / RNNoise** — Always-compiled inbound RNNoise (`crates/denoise`). VoiceAgent `noiseSuppression: { provider: 'rnnoise' }` defaults **off** so barge-in / Sherpa roundtrips stay unchanged. Conference `RoomOptions.noiseSuppression` defaults **on** (set `'none'` to disable). Denoise is per stream before VAD/STT and MixGraph ingest. (#183)
- **Mixer / MixGraph** — Live 6DOF poses (`position` + quaternion), named placements (`center|left|right|front|behind|below|above`), positional on/off, exclusive mid-call group move, and per-listener TTS pose. Spatial v1: equal-power stereo pan + inverse-square (Y-up, look −Z). No HRTF. (#184)
- **SDK** — `AudioMixGraph` TypeScript wrapper; `VoiceAgent.setSttEnabled` pauses STT without stopping TTS (VAD still runs). (#184)
- **helpers** — Voice+Data client mixer with sidecar TTS capture and a 20 ms mix pump as the sole writer to the PeerConnection outbound track. TTS / listener pose also works on voice-only sessions. (#184)
- **Examples** — `start:mix-groups` on the multi-client Sherpa example. (#184)

### Fixed

- **Speech** — VAD `user_speaking_start` / `user_speaking_end` still emit when no STT vendor is configured (`stt: None`). `setSttEnabled(false)` remains the suppress path. (#184)
- **helpers** — `VoiceAgentSessionHost` does not construct native `JsMixGraph` at construct time. Quality / no-native unit tests no longer throw `JsMixGraph is not a constructor`. The graph is created on first voice session or mix API when bindings are loaded.

**Compare:** [`release/0.7.4…release/0.8.0`](https://github.com/akirilyuk/node-webrtc-rust/compare/release/0.7.4...release/0.8.0)

## [0.7.4] - 2026-08-27

### Added

- **Speech / OTel** — Counters `voice_barge_in` and `voice_vad_transitions` (`vad.transition` = `speech_start` | `speech_end`) labeled with `project_id`, so Prometheus can scrape barge-in and VAD rates (previously spans only).

## [0.7.3] - 2026-08-24

### Fixed

- **SessionRecorder Ogg Opus** — EndPage-per-packet mux + encoder `pre_skip` so macOS QuickTime / AVFoundation report correct duration (was ~9× inflated).

## [0.7.2] — 2026-08-24

### Added

- **helpers** — `VoiceAgentSessionHost` / `SessionPod` options `wrapAudioTracks` (tap inbound/outbound audio before `VoiceAgent.attach`) and `resolveVoiceAgentSessionContext` (SDK OTel context for `VoiceAgent.start`), so runners no longer need prototype patches.

## [0.7.1] — 2026-08-02

### Fixed

- **helpers** — Defer the 30s mic-track wait until the peer connection reaches `connected`, so half-open WebRTC sessions are not torn down while DTLS/ICE is still negotiating. Extend never-connected (pre-transport) session rejoin grace to 60s (configurable via `neverConnectedRejoinGraceMs`) so same-session reconnect can find voice-agent-server; post-transport disconnects keep the 5s default.

---

## [0.7.0] — 2026-07-30

Streaming Sherpa TTS for lower time-to-first-audio, token-gated semantic barge-in, and wider TTS speed range.

### Added

- **Speech / Sherpa TTS** — Stream PCM chunks during VITS/ONNX generate (`VOICE_TTS_STREAM_CHUNKS` on by default) so playback starts before full synthesis finishes. Continuous resample + drain frame carry keep STT quality on par with the buffered path; set env to `0` for legacy synthesize-then-drain.
- **Examples / CI** — `start:roundtrip-tts-stream` and `start:roundtrip-barge-in-buffered` (`VOICE_TTS_STREAM_CHUNKS=0`) alongside streaming `start:roundtrip-barge-in`.
- **Examples** — Lessac high Piper TTS catalog ids (`en-lessac-high` / aliases) for e2e model downloads.

### Changed

- **Speech / barge-in** — `minSttPartialChars` (character length) is replaced by **`minSttPartialTokens`** (whitespace token count, default **2**). Semantic barge waits for ≥2 tokens so mid-word STT fragments like `"St"` do not interrupt. Legacy **`minSttPartialChars`** still accepted and maps to the same token threshold (`tokens` wins when both are set).
- **Speech / Sherpa TTS** — Speaking-rate clamp widened to **0.2–2.0** (was narrower) for slower Piper rates under load.
- **Core / Opus** — Decouple SDP `maxaveragebitrate` from encode bitrate. When `WEBRTC_OPUS_BITRATE_BPS` is unset, SDP advertises `minptime=10;useinbandfec=1;stereo=1` without `maxaveragebitrate`; encode defaults to **400 kbps** (was 192 kbps). Set the env var to include a clamped `maxaveragebitrate` in SDP and override encode bitrate.

### Fixed / CI

- Native artifact reuse across releases, Alpine/Windows cache fixes, and portable native bundle validation (see PRs #149–#156).
- **Release workflow** — `Export matrices` no longer embeds plan JSON inside `echo "…"` (bash stripped quotes so `fromJson` failed and `build-host` / linux-x64 stage jobs never started). Pass JSON via step `env` + heredoc instead.

**Compare:** [`release/0.6.24…release/0.7.0`](https://github.com/akirilyuk/node-webrtc-rust/compare/release/0.6.24...release/0.7.0)

---

## [0.6.24] — 2026-07-30

### Fixed

- **SDK / bindings** — `LocalAudioTrack.setWriteSampleTee` now uses a Fatal TSFN so the JS callback is `(data, durationMs)` instead of Node-style `(err, data, durationMs)`. Callers that treated `args[0]` as PCM were recording silence / throwing on `null`.
- **Core / Opus SDP** — Register Opus on the MediaEngine with `stereo=1;maxaveragebitrate=…` _before_ `register_default_codecs()`. Otherwise webrtc-rs keeps its default `minptime=10;useinbandfec=1` fmtp and offer/answer never advertise the 192 kbps encode path (track `sdp_fmtp_line` alone does not win).
- **Core / Opus SDP** — On `setRemoteDescription(offer)`, rewrite Opus `a=fmtp` to our params so `createAnswer` advertises `stereo=1;maxaveragebitrate=…`. Answers mirror the remote offer’s fmtp; munging the answer breaks webrtc-rs `setLocalDescription` (“new sdp does not match previous answer”).

### Added

- **Core / Opus** — `WEBRTC_OPUS_BITRATE_BPS` (6000–510000, default 192000) and `WEBRTC_OPUS_APPLICATION` (`audio` | `voip` | `lowdelay`, default `audio`) tune PCM→Opus encode and SDP `maxaveragebitrate`.
- **Speech / OTel** — Sherpa TTS/STT metrics labeled with catalog model id for staging latency comparisons by voice model.

### Changed

- **Bindings** — `LocalAudioTrack.writeSample` no longer invokes the write-sample tee; VoiceAgent TTS drain still notifies the tee so JS `writeSample` wrappers are not double-fed.

**Compare:** [`release/0.6.23…release/0.6.24`](https://github.com/akirilyuk/node-webrtc-rust/compare/release/0.6.23...release/0.6.24)

---

## [0.6.23] — 2026-07-30

### Added

- **SDK / bindings** — `LocalAudioTrack.setWriteSampleTee` listens to every PCM frame written, including VoiceAgent TTS drain (which bypasses JS `writeSample` patches). Enables accurate client-side session audio capture.

**Compare:** [`release/0.6.22…release/0.6.23`](https://github.com/akirilyuk/node-webrtc-rust/compare/release/0.6.22...release/0.6.23)

---

## [0.6.22] — 2026-07-29

Clearer WebRTC TTS audio via higher-quality Opus encode defaults.

### Changed

- **Core / Opus** — Local PCM→Opus encode uses `Application::Audio` at **192 kbps** (complexity 10) instead of VoIP @ 64 kbps; SDP advertises `stereo=1;maxaveragebitrate=192000` for clearer TTS over WebRTC.

**Compare:** [`release/0.6.21…release/0.6.22`](https://github.com/akirilyuk/node-webrtc-rust/compare/release/0.6.21...release/0.6.22)

---

## [0.6.21] — 2026-07-29

Defer VoiceAgent session start until the voice-control DataChannel is open so concurrent Sherpa attach cannot starve SCTP under load.

### Fixed

- **`@node-webrtc-rust/helpers`** — `VoiceAgentSessionHost` waits for PeerConnection `connected` **and** control DataChannel `open` before `startAgentSession` (retry from control `onopen`). Prevents load-staging `voice-control ready timed out` when VoiceAgent started on PC connected alone.

---

## [0.6.20] — 2026-07-29

In-memory Sherpa TTS phrase PCM cache so repeated short phrases (e.g. echo-agent `ready`) skip re-synthesis under concurrent sessions.

### Added

- **Speech / Sherpa** — Process-local TTS phrase PCM cache (on by default), keyed by project, model directory, language, voice, and normalized text. ENV: `SHERPA_TTS_PHRASE_CACHE`, `SHERPA_TTS_PHRASE_CACHE_MAX_ENTRIES` (default 128).
- **Speech / OTel** — Metrics for phrase-cache hits/misses/entries plus TTS queue-wait and synth wall-time, with TTS model/language/voice and `project_id` attributes.

---

## [0.6.19] — 2026-07-29

Retry incomplete local offer SDP under concurrent ICE gather so scale-up signaling does not send offers without `a=ice-ufrag`.

### Fixed

- **`@node-webrtc-rust/sdk` / helpers** — After ICE gathering, validate local offer/answer for `a=ice-ufrag` / `a=ice-pwd` and retry with `iceRestart` when credentials are missing (scale-up concurrent `createOffer` could signal truncated SDP). SDP ICE guard helpers live in sdk so the CI bootstrap build does not depend on signaling dist.

---

## [0.6.18] — 2026-07-28

Capacity-safe teardown so session leases are not released until peer/agent cleanup is confirmed.

### Added

- **`@node-webrtc-rust/helpers`** — `HELPERS_CAPACITY_SAFE_TEARDOWN` capability export for runners that must fail closed without this release.
- **`@node-webrtc-rust/helpers`** — sticky SessionPod quarantine/recycle across slot teardown; destroyed hooks awaited before capacity is freed.
- **Speech / Sherpa** — `VoiceAgent.stop` fails when TTS shutdown is unhealthy; active-session guards stay alive for blocking vendor work.

### Fixed

- **`@node-webrtc-rust/helpers`** — partial-connect teardown uses the same strict close/quarantine path as registered sessions.
- **Sherpa pool** — active session accounting no longer drops early on task abort.

## [0.6.17] — 2026-07-27

Awaitable peer cleanup so session capacity is not reused while native WebRTC or agent resources are still shutting down.

### Added

- **`@node-webrtc-rust/sdk`** — `RTCPeerConnection.closeAsync()` awaits native peer cleanup. Standards `close(): void` remains fire-and-forget and shares the same single-flight promise (idempotent; concurrent `close`/`closeAsync` call native close once).
- **`@node-webrtc-rust/helpers`** — `VoiceAgentSessionHost.disconnectPeer` / session teardown release session budget only after `closeAsync()` completes (bounded timeout so teardown cannot hang). FIFO per-peer ops, opaque capacity leases, and awaitable `SessionPod.disconnectPeer`.

---

## [0.6.16] — 2026-07-25

Split peer transport readiness from VoiceAgent attach/start so `onPeerConnected` is safe for `ctx.speak()`.

### Added

- **`@node-webrtc-rust/helpers`** — `VoiceSessionHandler.onPeerTransportReady` when the peer connection is `connected` and the voice-control DataChannel is open (before VoiceAgent attach/start). Voice `onPeerConnected` now means agent-ready and is safe for `ctx.speak()`; data-only sessions emit transport-ready then connected together. Teardown after transport-ready uses `onPeerDisconnected` (not `onPeerSignalingLost`).

---

## [0.6.15] — 2026-07-25

Recover VoiceAgent TTS playback after drain writer failures and the 45s job-playback timeout so a later TTS job can synthesize again.

### Fixed

- **Speech / TTS** — Drain writer errors and the 45s job-playback wait timeout now flush buffered PCM, reset `agent_speaking`, emit `SpeechEvent::error` (and a balanced `agent_speaking_end` when playback had started), and surface the original failure to the blocking `sendTextToTTS` caller so a later TTS job can recover.

---

## [0.6.14] — 2026-07-21

Refuse outbound SDP offers/answers that lack ICE credentials so runners never poison clients under concurrent scale-up.

### Fixed

- **`@node-webrtc-rust/signaling`** — `sendOffer` / `sendAnswer` require `a=ice-ufrag` and `a=ice-pwd` before writing to the wire (rejects empty/truncated SDP that webrtc-rs would fail with `set_remote_description called with no ice-ufrag`).
- **`@node-webrtc-rust/helpers`** — log `sdp_len=` when an offer is sent for load-test triage.

---

## [0.6.13] — 2026-07-18

Fix OTLP export on Alpine/musl runners (`node:alpine` without OpenSSL).

### Fixed

- **OpenTelemetry** — OTLP HTTP client uses `reqwest-rustls-webpki-roots` instead of `reqwest-client` (native-tls), so exporter init succeeds on musl runners.
- **OpenTelemetry** — Init failures log to stderr (`[otel] init failed: …`); if a global tracing subscriber is already set, metrics still enable via `OTEL_INIT`.

---

## [0.6.12] — 2026-07-18

Release NAPI builds always compile with `--features otel` so published `@node-webrtc-rust/bindings` ship OpenTelemetry instrumentation.

### Changed

- **OpenTelemetry** — OTLP export switched from gRPC (`:4317`) to **HTTP** (`:4318`) for collector parity on port 4318.
- **OpenTelemetry** — STT/TTS latency metrics and spans include `stt.vendor` / `tts.vendor` attributes for Grafana grouping.

---

## [0.6.11] — 2026-07-17

**Compare:** [`release/0.6.10…release/0.6.11`](https://github.com/akirilyuk/node-webrtc-rust/compare/release/0.6.10...release/0.6.11) _(or `release/0.6.9…release/0.6.11` if 0.6.10 was helpers-only)_

Optional OpenTelemetry for the voice pipeline (Cargo feature `otel`, default off) plus `VoiceSessionContext` / W3C `traceparent` on `VoiceAgent.start`.

### Added

- **`node-webrtc-rust-speech` / bindings** — Cargo feature `otel`: spans `voice.session`, `voice.vad`, `voice.stt`, `voice.tts`, `voice.gate_hold`, `voice.barge_in`; metrics `voice_stt_latency_ms`, `voice_tts_latency_ms`, `sherpa_pool_wait_ms`, `sherpa_pool_entries` (OTLP via standard `OTEL_*` env).
- **`@node-webrtc-rust/sdk` / NAPI** — optional `VoiceSessionContext` (session/project/org/build ids + `traceparent`) on `VoiceAgent.start`.

---

## [0.6.9] — 2026-07-13

### Added

- **`@node-webrtc-rust/signaling`** — `[signaling-room] join|disconnect` logs for `client-*` peers (room peer counts) for Loki triage of join/WebRTC races.
- **`@node-webrtc-rust/helpers`** — log when `peer-joined` starts `connectClient` before WebRTC negotiation.

---

## [0.6.8] — 2026-07-13

**Compare:** [`release/0.6.7…release/0.6.8`](https://github.com/akirilyuk/node-webrtc-rust/compare/release/0.6.7...release/0.6.8)

Reserve prepare slots synchronously before async signaling connect so concurrent runner prepares cannot exceed `maxPreparedSessions`.

### Fixed

- **`@node-webrtc-rust/helpers`** — `SessionPod.ensureSession` tracks in-flight prepares and rejects over-capacity before `await signaling.connect()`.

---

## [0.6.6] — 2026-07-11

**Compare:** [`release/0.6.5…release/0.6.6`](https://github.com/akirilyuk/node-webrtc-rust/compare/release/0.6.5...release/0.6.6)

Cap prepared session slots in `SessionPod` so orchestrator prepare cannot exceed runner capacity.

### Added

- **`@node-webrtc-rust/helpers`** — `SessionPodOptions.maxPreparedSessions` and `SessionPodCapacityFullError` when `ensureSession` would exceed the cap (`0` = unlimited).

---

## [0.6.5] — 2026-06-26

**Compare:** [`release/0.6.4…release/0.6.5`](https://github.com/akirilyuk/node-webrtc-rust/compare/release/0.6.4...release/0.6.5)

Align all publishable packages on `0.6.5` and ship root connection-error handling (`helpers@0.6.4` is already on npm).

### Added

- **`@node-webrtc-rust/sdk`** — `setRootConnectionErrorHandler`, `ConnectionError`, and `reportConnectionError` for voice/signaling/WebRTC failures (`source`: `signaling` | `session` | `webrtc`). `RTCPeerConnection` and `RTCDataChannel` bubble native errors to the root handler.
- **`@node-webrtc-rust/signaling`** — `SignalingClient` dispatches WebSocket/transport errors through the SDK root handler; re-exports connection-error APIs.
- **`docs/connection-errors.md`** — integration guide.

### Changed

- **All publishable packages** — version `0.6.5`; internal pins aligned so nested installs (e.g. via `@node-webrtc-rust/helpers`) resolve the same SDK/signaling build.

---

## [0.6.4] — 2026-06-23

**Compare:** [`release/0.6.3…release/0.6.4`](https://github.com/akirilyuk/node-webrtc-rust/compare/release/0.6.3...release/0.6.4)

Republish `@node-webrtc-rust/helpers` so npm installs `@node-webrtc-rust/sdk@0.6.3` (not 0.6.2). Staging runners that only bumped top-level `sdk` still crashed because `helpers@0.6.3` nested the pre-fix SDK.

### Fixed

- **`@node-webrtc-rust/helpers`** — dependency `@node-webrtc-rust/sdk` `0.6.2` → `0.6.3` (includes closed DataChannel send fix).

---

## [0.6.3] — 2026-06-23

**Compare:** [`release/0.6.2…release/0.6.3`](https://github.com/akirilyuk/node-webrtc-rust/compare/release/0.6.2...release/0.6.3)

Helpers patch: retry `onPeerConnected` when voice-control DataChannel opens after `VoiceAgent` startup.

### Fixed

- **`VoiceAgentSessionHost`** — call `maybeNotifyPeerConnected` on voice-control `onopen` (same as data-only mode). Fixes missed echo-agent `speak("ready")` / `agent_speak` when `startAgentSession` completes before the control DC is open (staging load-staging / parallel connect).
- **`RTCDataChannel`** — drop sends when `readyState !== 'open'`; do not emit unhandled `error` when native send fails after peer disconnect (fixes runner crash `ERR_UNHANDLED_ERROR: data channel 'voice-control' is closed` during load churn).

---

## [0.6.2] — 2026-06-23

**Compare:** [`release/0.6.1…release/0.6.2`](https://github.com/akirilyuk/node-webrtc-rust/compare/release/0.6.1...release/0.6.2)

Stabilize inbound STT finalize across multi-turn voice sessions and agent TTS playback.

### Added

- **`postUtteranceSilenceMs`** — optional VAD config on `VoiceAgent` / native voice pipeline; extra trailing silence after end-of-turn before wall-clock finalize arms.

### Fixed

- **Inbound STT finalize timing** — phase-aware C2 finalize waits until gate hold drains and VAD is quiet; disarms on partials during active speech; stall-based finalize only after inbound PCM stops. Fixes dropped words during agent TTS (loopback counting) and broken multi-turn / inbound-echo sessions.
- **Inbound PCM loop** — keep processing alive across RTP stream-end gaps so late audio is not lost before finalize.
- **`SessionPod` idle teardown** — arm rejoin/idle grace once per last-peer disconnect instead of on every disconnect callback.

---

## [0.6.1] — 2026-06-22

**Compare:** [`release/0.6.0…release/0.6.1`](https://github.com/akirilyuk/node-webrtc-rust/compare/release/0.6.0...release/0.6.1)

SDK fix: advanced voice VAD timeout overrides now reach the native pipeline.

### Fixed

- **`VoiceAgent` VAD config** — forward `sttListenTimeoutMs` and `utteranceFinalizeTimeoutMs` through `toJsVadConfig` so STT timeout fields set on the SDK reach the Rust voice pipeline.
- **SDK TURN integration test** — type-only import for `RTCSessionDescription` (`@typescript-eslint/consistent-type-imports`; unblocks CI and release after a broken `release/0.6.1` tag).

---

## [0.6.0] — 2026-06-21

**Compare:** [`release/0.5.7…release/0.6.0`](https://github.com/akirilyuk/node-webrtc-rust/compare/release/0.5.7...release/0.6.0)

Concurrent Sherpa TTS across sessions, helpers billing/disconnect improvements (since 0.5.7), and stable data-channel teardown on ICE close.

### Added

- **`sendTextToTTS(text, { nonBlocking: true })`** — enqueue TTS without blocking the caller; default behavior still awaits synthesis + playback for that utterance. Per-agent synthesis worker + Sherpa `TtsEnginePool` (`SHERPA_POOL_MAX_CONCURRENT_TTS`) for parallel ONNX work across sessions.
- **Helpers `VoiceSessionContext.speak` options** — forward `nonBlocking` to the SDK; `broadcastSpeak` uses parallel enqueue for multi-client rooms.
- **`VoiceSessionHandler.onPeerSignalingLost`** — signal when a client leaves before billable WebRTC connect completes (connection-gated billing).
- **`SessionPod.rejoinGraceMs`** — hold the runner slot briefly after the last client leaves so same-session reconnect can succeed (default **10s**).
- **`SessionPod.disconnectPeer`** — server-initiated teardown of one browser peer in a room.
- **Signaling server ping defaults** — when `pingIntervalMs` is unset, WebSocket pings every **5s** for faster dead-client detection.

### Fixed

- **Data-channel teardown** — closing a peer after `iceConnectionState=closed` no longer crashes Node with unhandled WebRTC data-channel reset errors during cleanup.
- **`VoiceAgentSessionHost` transport loss** — on `failed` / `disconnected` / `closed` ICE or PC state, close the peer after **~5s** instead of retrying reconnect indefinitely.
- **`SessionPod` idle teardown** — waits for rejoin grace before destroying the session slot when the last client disconnects.

---

## [0.5.11] — 2026-06-20

**Compare:** [`@node-webrtc-rust/helpers@0.5.10…0.5.11`](https://github.com/akirilyuk/node-webrtc-rust/compare/release/0.5.10...release/0.5.11) _(helpers-only release)_

Connection-gated billing: signal when a client leaves before billable WebRTC connect completes.

### Added

- **`VoiceSessionHandler.onPeerSignalingLost`** — called when signaling/WebRTC setup started but `onPeerConnected` never fired (peer-left, transport closed, or teardown before voice agent start). Runners use this to clear billing state without rejoin grace (`never_connected` path).

---

## [0.5.10] — 2026-06-20

**Compare:** [`@node-webrtc-rust/helpers@0.5.7…0.5.10`](https://github.com/akirilyuk/node-webrtc-rust/compare/release/0.5.7...release/0.5.10) _(helpers + signaling server defaults)_

Faster disconnect detection and shorter reconnect window for connection-gated session billing.

### Added

- **`SessionPod.rejoinGraceMs`** — hold the runner slot briefly after the last client leaves so same-session reconnect can succeed (default **10s**).
- **`SessionPod.disconnectPeer`** — server-initiated teardown of one browser peer in a room.
- **Signaling server ping defaults** — when `pingIntervalMs` is unset, the server sends WebSocket pings every **5s** so dead clients are detected sooner.

### Fixed

- **`VoiceAgentSessionHost` transport loss** — on `failed` / `disconnected` / `closed` ICE or PC state, close the peer after **~5s** instead of retrying reconnect indefinitely (which kept runner billing slots alive after abrupt client exit).
- **`SessionPod` idle teardown** — waits for rejoin grace before destroying the session slot when the last client disconnects.

---

## [0.5.7] — 2026-06-18

**Compare:** [`release/0.5.5…release/0.5.7`](https://github.com/akirilyuk/node-webrtc-rust/compare/release/0.5.5...release/0.5.7)

Data-only multiplayer sessions and Alpine musl native bindings (includes SDK/helpers published together at one version).

### Added

- **Helpers `sessionMode: 'data-only'`** — negotiate DataChannels without audio tracks or `VoiceAgent` (multiplayer coordinators, game sync).
- **Helpers peer lifecycle hooks** — `onPeerConnected` / `onPeerDisconnected` on `VoiceAgentSessionHost` for room join/leave handling.

### Fixed

- **Linux x64 musl (Alpine) native bindings** — build `x86_64-unknown-linux-musl` natively on Alpine instead of Zig cross-compile from glibc Ubuntu. Fixes runtime `ERR_DLOPEN_FAILED` / `__strdup: symbol not found` in Alpine Node 24 containers (VoiceThere runner).

---

## [0.5.5] — 2026-06-17

**Compare:** [`release/0.5.4…release/0.5.5`](https://github.com/akirilyuk/node-webrtc-rust/compare/release/0.5.4...release/0.5.5)

### Fixed

- **SDK / signaling ESM publish** — post-build step adds `.js` extensions on relative imports in `dist/esm` so Node 24+ can load `@node-webrtc-rust/sdk` from ESM consumers (e.g. VoiceThere runner).

---

## [0.5.4] — 2026-06-16

**Compare:** [`release/0.5.3…release/0.5.4`](https://github.com/akirilyuk/node-webrtc-rust/compare/release/0.5.3...release/0.5.4)

ArrayBuffer / binary DataChannel support and optional high-frequency sync channel.

### Added

- **SDK `RTCDataChannel`** — honor `binaryType: 'arraybuffer'` on receive; pass `Buffer` through on send without extra copies.
- **Helpers dual channel** — optional `voicethere-sync` data channel; `sendBinaryToClient`, `onDataChannelBinary`, exported `DataChannelKind`.
- **Examples** — `shared/game-state-sync`, `peer-connection` `start:binary` / `start:binary-mesh`, browser-cosine-chat multiplayer canvas sync over `game-sync`.
- **SDK e2e** — binary DataChannel round-trip test.

### Changed

- **Native bindings** — move incoming SCTP `Bytes` into Node `Buffer` with one allocation when uniquely owned.

---

**Compare:** [`release/0.5.2…release/0.5.3`](https://github.com/akirilyuk/node-webrtc-rust/compare/release/0.5.2...release/0.5.3)

DataChannel hooks for dashboard chat and echo-dc agents.

### Added

- **`VoiceSessionHandler.onDataChannelMessage`** — handle inbound DataChannel JSON from the browser tab.
- **`VoiceSessionContext.sendToClient`** — send arbitrary JSON payloads to the connected client over DataChannel.
- Speech-event bridge forwards non-`speak` DataChannel payloads into the voice host pipeline.

### Fixed

- **`broadcastSpeak`** — pass the per-session control channel into `createSessionContext` so `sendToClient` works during broadcast.

---

## [0.5.2] — 2026-06-03

**Compare:** [`release/0.5.1…release/0.5.2`](https://github.com/akirilyuk/node-webrtc-rust/compare/release/0.5.1...release/0.5.2)

Barge-in STT pre-roll keeps the first spoken syllable during agent TTS, plus release lockfile automation and CI guards.

### Highlights

- **Barge-in first syllable** — larger default `speechPadMs` (500 ms) and STT pre-roll flush timing so the opening word is not dropped when interrupting agent playback.
- **Release lockfile sync** — post-publish workflow opens a PR to refresh `package-lock.json` optional binding entries from npm; release prep uses `SKIP_LOCK_REFRESH=1` on version bump.
- **`validate-package-lock`** — always-on CI job and pre-`npm ci` check to catch stub optional binding entries before they cause opaque `Invalid Version:` failures.

### Fixed

- Barge-in TTS drain integration test stabilized for CI (deterministic drain wait, harness timing).
- Sherpa barge-in roundtrip: Phase 3 waits for `user_speech_final` after semantic interrupt.

### Changed

- `validate-package-lock-optional-bindings.sh` + always-on **`validate-package-lock`** CI job on PR / `main` / release (no path filter); `npm ci` paths and `bump-workspace-versions.sh` run the same check.
- Release workflow **`sync-main-package-lock`** job after publish — checks out `main`, syncs lockfile from npm, opens PR `chore/post-release-package-lock-X.Y.Z`. Documented in [`scripts/RELEASE.md`](scripts/RELEASE.md#package-lockjson-after-release).
- Release prep branches use `release-prep/X.Y.Z`; publish tags remain `release/X.Y.Z`.

### Docs

- [`scripts/RELEASE.md`](scripts/RELEASE.md), [`scripts/ci/README.md`](scripts/ci/README.md) — package-lock after release flow.

---

## [0.5.1] — 2026-06-03

**Compare:** [`release/0.5.0…release/0.5.1`](https://github.com/akirilyuk/node-webrtc-rust/compare/release/0.5.0...release/0.5.1)

VAD pause grace defaults, more reliable multi-client localhost WebRTC, Sherpa roundtrip timing fixes, and dev scripts for ports and Sherpa model export.

### Highlights

- **VAD pause grace** — default `minSilenceDurationMs` 1300 and `sttGateHoldMs` 1000 so short intra-utterance pauses are less likely to end the turn early.
- **Multi-client WebRTC** — send answer immediately (trickle ICE); replace stale sessions on re-join; auto-reconnect on `connectionState=failed`; default `WEBRTC_NAT_1TO1_IPS=127.0.0.1` for localhost; server timestamps on `speech_event` and logs.
- **Sherpa barge-in E2E** — inter-phase STT drain (~3.15 s) between Phase 2 and 3 for a fresh `vad_triggered`; counting roundtrip wall clock scaled for 1300 ms VAD silence.

### Added

- `scripts/free-port.sh` and `scripts/export-sherpa-local-models.sh`; multi-client `prestart` frees port 3004.
- Pause-mic-when-background UI under Connect; `?pauseMicBackground=1` for non-speaking tabs.

### Changed

- `refresh-package-lock-optional-bindings.sh` — regenerate lockfile optional bindings; prevent invalid stub entries after version bumps.
- Sherpa CI roundtrip harness: barge-in allows STT session open across phases; drain between barge phases.

### Docs

- [`packages/sdk/VOICE-VAD-AND-BARGE-IN.md`](packages/sdk/VOICE-VAD-AND-BARGE-IN.md), [`examples/voice-agent-local-sherpa/ROUNDTRIP.md`](examples/voice-agent-local-sherpa/ROUNDTRIP.md), [`scripts/README.md`](scripts/README.md).

---

## [0.5.0] — 2026-06-02

**Compare:** [`release/0.4.1…release/0.5.0`](https://github.com/akirilyuk/node-webrtc-rust/compare/release/0.4.1...release/0.5.0)

Reworked VAD → STT → barge-in pipeline: recognition opens on speech detection instead of an always-on feed during agent TTS, with explicit lifecycle events and utterance-close timeouts.

### Highlights

- **Reworked VAD + bargeIn + STT forwarding** — STT stream opens on each VAD `SpeechStart` (`vad_triggered` → `user_stt_start` → `stt_stream_start`) with pre-roll flush preserved; PCM is no longer fed continuously to STT during agent playback for semantic barge.
- **Tighter barge window** — `barge_in` only while `agent_speaking == true` (removed 2s post-playback grace); `requireSttPartial: true` still gates interrupt on real words, `false` barge is immediate on `SpeechStart`.
- **Observable STT lifecycle** — new events (`vad_triggered`, `stt_stream_*`, `user_stt_*`) for debugging and browser parity; Sherpa roundtrip E2E asserts the full sequence across barge-in, counting, two-phrase, utterance-timing, and barge-recovery scripts.
- **Utterance close paths** — `sttListenTimeoutMs` (C1: VAD without partial → `user_stt_not_found`, no final) and `utteranceFinalizeTimeoutMs` (C2: partial stall → forced `user_speech_final` from last partial).

### Added

- Speech lifecycle events: `vad_triggered`, `stt_stream_start`, `stt_stream_end`, `user_stt_start`, `user_stt_end`, `user_stt_not_found`.
- VAD config: `sttListenTimeoutMs` (default 4000) and `utteranceFinalizeTimeoutMs` (default 1500).
- Shared Sherpa roundtrip STT lifecycle evaluators (`roundtrip-stt-lifecycle-helpers.ts`) and Rust barge-in unit tests.

### Changed

- **STT during agent TTS** — opens on VAD `SpeechStart`, not continuous pre-VAD PCM feed during semantic barge.
- **Barge window** — `barge_in` only while `agent_speaking == true`.
- **Utterance close** — partials without vendor final get `user_speech_final` via gate-hold finalize fallback or C2 timeout (last partial text).

### Docs

- [`packages/sdk/VOICE-VAD-AND-BARGE-IN.md`](packages/sdk/VOICE-VAD-AND-BARGE-IN.md) — STT utterance lifecycle (flows A/B/C1/C2/D), timer interaction, updated fine-tuning timeline.
- [`packages/sdk/VOICE-API.md`](packages/sdk/VOICE-API.md) — lifecycle event order reference.
- [`examples/voice-agent-local-sherpa/ROUNDTRIP.md`](examples/voice-agent-local-sherpa/ROUNDTRIP.md) — STT lifecycle evaluators and updated barge-in E2E criteria.

---

## [0.4.1] — 2026-06-02

**Compare:** [`release/0.4.0…release/0.4.1`](https://github.com/akirilyuk/node-webrtc-rust/compare/release/0.4.0...release/0.4.1)

Snappier Sherpa roundtrip finalize, barge-in Phase 3 `user_speech_final` E2E, echo harness fixes, release CI workspace prep, and git/npm version alignment.

### Highlights

- **Snappier utterance finalize** — `stt_endpoint_tail_ms` capped at 600ms; harness post-TTS silence derived from VAD; `AgentSpeakingEndLatch` ends waits on `agent_speaking_end` instead of long estimate sleeps.
- **Barge-in Phase 3 E2E** — assert `user_speech_final` after semantic `barge_in`; parallel trailing-silence collection so finals are not dropped.
- **Release workflow** — plan job workspace `chown` on self-hosted runners; publish gated on `plan` success.
- **Repo versions** — workspace `package.json` pins synced to published npm (`bump-workspace-versions.sh`); release prep via `release-prep/X.Y.Z` PR before tag.

### Added

- `AgentSpeakingEndLatch`, `waitAgentPlaybackEndRace`, `postTtsSilenceSeconds()` in Sherpa roundtrip harness.
- `evaluateBargeUtteranceFinal`, `phase3EventsTerminal` for barge-in Phase 3 tests.
- [`scripts/ci/bump-workspace-versions.sh`](scripts/ci/bump-workspace-versions.sh) for release prep and catch-up PRs.

### Changed

- Echo / barge-recovery roundtrips: one `speechEvents()` consumer per `VoiceAgent`; `echoVadConfig` disables barge on peer-listen legs; playback baseline before `sendTextToTTS`.
- [`scripts/RELEASE.md`](scripts/RELEASE.md) — versions committed on `release-prep/X.Y.Z` PR before tag (not optional post-publish on `main`).

### Fixed

- Release CI `Permission denied` on plan-job checkout (self-hosted workspace ownership).
- Barge-recovery round 2 waits for Agent2 barge phrase `user_speech_final`.

### Docs

- [`packages/sdk/VOICE-API.md`](packages/sdk/VOICE-API.md), [`ROUNDTRIP.md`](examples/voice-agent-local-sherpa/ROUNDTRIP.md) harness playback timing, voice JSDoc + speech rustdoc.

---

## [0.4.0] — 2026-06-02

**Compare:** [`release/0.3.0…release/0.4.0`](https://github.com/akirilyuk/node-webrtc-rust/compare/release/0.3.0...release/0.4.0)

Semantic STT-gated barge-in, Sherpa roundtrip E2E coverage, and CI hardening for voice dist caches.

### Highlights

- **Semantic barge-in** — agent TTS stops only after STT recognizes real words (`bargeIn.requireSttPartial`, default `true`), not on coughs or tones alone; event order is `user_speech_partial` → `barge_in` → `agent_speaking_end`.
- **Sherpa roundtrip E2E** — seven `start:roundtrip-*` scripts in PR/main integration (counting, two-phrases, utterance-timing, semantic barge-in, counting-echo, barge-recovery).
- **CI** — TS `dist/` stamp/fingerprint rebuild when sources change; `build-ts` job on main; no partial `restore-keys` on dist cache.

### Added

#### Voice pipeline (Rust + `@node-webrtc-rust/sdk/voice`)

- STT-gated barge during agent TTS: partial before `barge_in`, STT nudge on `SpeechEnd`, one barge per agent playback; optional `agentPlaybackGuardMs` (default `0`).
- `SPEECH_EVENT_TYPE` export for typed tests and control-channel bridges.
- Default Sherpa STT model: `en-kroko-2025-08-06`; VAD/env overrides documented.

#### Examples

- Sherpa roundtrip harness: counting, two-phrases, utterance-timing, semantic barge-in, counting-echo, barge-recovery (agent2 barge only; agent1 injects TTS).
- Vitest evaluators (no models) for barge-in event ordering.
- Baseline waiters for `agent_speaking_start` / `barge_in`; `[speech]` logs on, `[voice-debug]` opt-in via `VOICE_DEBUG=1`.

#### `@node-webrtc-rust/helpers`

- Do not block speech events on slow voice handlers (forward before `onSpeechEvent`).

### Changed

- Fix STT finalize on gate-hold expiry; pair `user_speaking_end` with `user_speech_final`.
- Background TTS drain; `agent_speaking_start` / `agent_speaking_end` tied to real PCM playback.
- Sherpa roundtrip phrase tweaks for STT stability (`"Welcome to the demo"`).

### Fixed

- Barge-recovery E2E: disable barge-in on agent1 (injector); STT-gated barge on agent2; arm `waitForBargeIn` before TTS.
- Main CI stale `packages/sdk/dist` after voice API changes — rebuild when stamp mismatches sources.

### CI & tooling

- All Sherpa roundtrips in PR Test; `cargo test -p node-webrtc-rust-speech` in integration.
- Host-local `ci:verify:checks`; `ci-step` timeouts; quiet roundtrip CI wrapper (`VOICE_DEBUG=0`).
- `examples/**` path filter; workspace binding sync for `npm test`.

---

## [0.3.0] — 2026-05-28

**Compare:** [`release/0.2.1…release/0.3.0`](https://github.com/akirilyuk/node-webrtc-rust/compare/release/0.2.1...release/0.3.0)

Voice agent milestone — agentic STT/TTS pipeline, multi-session server helpers, WebRTC P1 parity.

### Highlights

- **Agentic voice stack** — `VoiceAgent` in Rust + `@node-webrtc-rust/sdk/voice` in TypeScript: VAD, barge-in, STT/TTS vendors, speech events up to Node, TTS text down.
- **Multi-session servers** — new `@node-webrtc-rust/helpers` with `SessionPod` and `VoiceAgentSessionHost` (one agent per WebRTC connection, cleanup on hangup).
- **WebRTC P1 parity** — `getStats`, `setConfiguration`, `restartIce`, transceivers, `replaceTrack`, `removeTrack`, `RemoteAudioTrack.readSample`, data-channel backpressure.
- **Local + cloud speech vendors** — OpenAI, Deepgram, ElevenLabs, Google, Cartesia, AssemblyAI, mock, and on-device **Sherpa-ONNX** STT/TTS.
- **CI hardening** — native binding surface verification, precise cache keys, Linux **arm64** host-matrix builds without Zig.

### Added

#### `@node-webrtc-rust/sdk/voice`

- `VoiceAgent` class — attach inbound/outbound audio tracks, `start()` / `stop()`, `sendTextToTTS()`, `flushTts()`.
- Speech delivery: EventEmitter callbacks, `speechEvents()` async iterator, or `events.mode: 'both'`.
- Typed `VoiceAgentConfig` — VAD (energy + optional Silero), STT/TTS provider selection, barge-in toggles.
- `wireVoiceAgentToDataChannel()` / `forwardVoiceAgentSpeechToDataChannel()` for browser control channels.
- Live vendor presets and opt-in live tests (`VOICE_LIVE_TEST=1`).

#### `@node-webrtc-rust/helpers` (new package)

- `SessionPod` — one signaling entry point, many concurrent sessions on one Node process.
- `VoiceAgentSessionHost` — per `client-*` peer: `RTCPeerConnection` + `VoiceAgent`, auto cleanup on disconnect.
- `VOICE_AGENT_SERVER_PEER_ID`, PCM kick-frame helpers (`createKickFrame`, frame size constants).

#### Rust — speech & vendors

- `crates/speech` — orchestration, event bus, pipeline traits, Silero VAD, barge-in buffer flush.
- Vendor crates: `vendor-openai`, `vendor-deepgram`, `vendor-elevenlabs`, `vendor-google`, `vendor-cartesia`, `vendor-assemblyai`, `vendor-mock`, `vendor-sherpa-onnx`.
- NAPI: `JsVoiceAgent` — attach, STT/TTS I/O, speech events to Node.

#### WebRTC SDK

- `RTCPeerConnection.addTransceiver`, `getTransceivers` / `getSenders` / `getReceivers`.
- `RTCRtpSender.replaceTrack`, `RTCPeerConnection.removeTrack`.
- `RemoteAudioTrack.readSample()` — inbound Opus → PCM.
- P1 parity: `getStats`, `setConfiguration`, `restartIce`, ICE/signaling state change events, data-channel backpressure.
- `createOffer` / `createAnswer` options wired to native ICE/SDP.

#### Conference / mixer

- Per-listener routing matrix on `MixGraph`.

#### Examples

| Example                              | Description                                                                  |
| ------------------------------------ | ---------------------------------------------------------------------------- |
| `voice-agent`                        | CLI loopback — mock/live vendors, callback/stream/barge-in modes             |
| `voice-agent-browser`                | Browser mic + Node `VoiceAgent`, DataChannel speech events & TTS control     |
| `voice-agent-local-sherpa`           | On-device Sherpa STT/TTS, model download scripts, roundtrip & barge-in demos |
| `voice-agent-multi-session-pod`      | Many sessions on one server via `SessionPod`                                 |
| `peer-connection` `start:parity`     | Transceivers, stats, config, replaceTrack tour                               |
| `audio-cosine` `start:replace-track` | `replaceTrack` + `readSample` demo                                           |

Shared helpers under `examples/shared/`: vendor presets, Sherpa model catalogs, PCM conventions (re-exported from `@node-webrtc-rust/helpers/pcm`).

#### Tests

- SDK: voice callback, stream, e2e, live vendor, control-channel bridge tests.
- Speech: VAD barge-in and TTS injection tests.
- CI: `verify-native-binding-surface.mjs` for NAPI export drift.

### Changed

- **Project positioning** — README and SDK docs refocused on **agentic voice workloads** (phone bots, browser assistants, worker pods).
- **Worker scaling guidance** — multi-session pods (N calls per process); scale replicas by CPU/RAM.
- **VAD defaults** — energy VAD threshold tuning; optional Silero with dynamic ONNX Runtime install path documented.
- **STT gating** — gate hold defers `user_speech_final` until silence hold ends; pre-roll ring for gated STT.
- **`bargeIn.useVad`** — separate auto barge on VAD from manual `flushTts()`.
- **Examples** — expanded inline comments (track directions, PCM kick frames, negotiation order).
- **CI** — TypeScript build order: sdk core → signaling → full sdk → **helpers**; helpers included in dist cache.

### Fixed

- Cross-compiled `.node` verification by target triple.
- Native binding cache: compile on TS changes; precise cache key; copy host `.node` to platform name after PR compile.
- Linux **aarch64-gnu** CI: native arm64 runner, link without Zig.
- Silero VAD compile issues and energy VAD default behavior.
- TTS drain / barge-in race in voice pipeline.
- `toNativeConfig` always returns `JsRtcConfiguration`.
- ESLint in transceiver APIs and `.mjs` download scripts.

### Migration notes (from `0.2.1`)

1. **Rebuild native bindings** after upgrade:
   ```bash
   npm run build:native && npm run build:ts
   ```
2. **New imports** for voice apps:
   ```bash
   npm install @node-webrtc-rust/sdk @node-webrtc-rust/signaling @node-webrtc-rust/helpers
   ```
3. **Live vendors** need optional Rust `live` features + env vars — see `examples/shared/VOICE_VENDOR_REFERENCE.md`.
4. **Sherpa local STT/TTS** requires model download and `SHERPA_*_MODEL_PATH`.
5. **PCM helpers** — prefer `@node-webrtc-rust/helpers/pcm`.

### Pull requests

| PR                                                           | Summary                                                 |
| ------------------------------------------------------------ | ------------------------------------------------------- |
| [#8](https://github.com/akirilyuk/node-webrtc-rust/pull/8)   | WebRTC P1 parity, transceivers, mixer routing matrix    |
| [#10](https://github.com/akirilyuk/node-webrtc-rust/pull/10) | Cross-binding verify, README voice refocus              |
| [#11](https://github.com/akirilyuk/node-webrtc-rust/pull/11) | v0.3 voice: vendors, Sherpa, browser demos, live wiring |
| [#12](https://github.com/akirilyuk/node-webrtc-rust/pull/12) | CI: Linux arm64 native gnu link                         |
| [#14](https://github.com/akirilyuk/node-webrtc-rust/pull/14) | `@node-webrtc-rust/helpers`, multi-session pod example  |

---

## [0.2.1] — 2026-05-28

Conference MCU, browser-compatible WebRTC SDK, signaling package. See [`release/0.2.1`](https://github.com/akirilyuk/node-webrtc-rust/releases/tag/release%2F0.2.1).
