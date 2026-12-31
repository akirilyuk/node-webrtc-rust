### Changed

- **voice-catalog, speech:** OpenAI Live sessions (`gpt-live-1.2`) without a `delegateModel` now hand questions and tool calls to `gpt-6-luna` instead of `gpt-6.3-astra`. Luna costs $0.10 per 1M input tokens and $0.50 per 1M output tokens, Astra $8 and $40. Set `delegateModel: 'gpt-6.3-astra'` to keep the old model, for example for complex tool use.
