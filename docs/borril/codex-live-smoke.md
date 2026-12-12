# Live Codex login smoke test

On 2026-12-12, Borril made three live turns with GPT-6.2 Sol at Medium reasoning effort using the existing ChatGPT sign-in for Codex. The published candidate's code was used for Borril's runtime and daemon. The test used `codex app-server` under that login and did not require an OpenAI API key.

## Test path

The embedded Rust runtime and the Python SDK running through `borrild --stdio` both used Borril's OpenAI-compatible provider. A temporary, token-protected loopback relay passed each projected text request to a fresh ephemeral Codex App Server thread at Medium effort. It returned the completed model output as provider events. The model handled synthetic text fixtures only.

| Entry point | Assertion | Result |
| --- | --- | --- |
| Rust embedded runtime | The live model answered a numeric question with `423`, and Borril produced a completed turn with provider usage. | Passed |
| Python SDK through `borrild` | First turn acknowledged a randomly generated mnemonic with `READY`. Second turn returned the same mnemonic without the new user message repeating it. | Passed |

The relay opened a fresh Codex thread for each provider request. The Python recall case therefore depended on Borril projecting its conversation history. App Server reported three completed turns, 43,657 input tokens including 17,920 cached input tokens, and 21 output tokens.

This verifies authentication through Codex and live text execution through both Borril SDK paths. The temporary relay buffered the model reply. Native Codex tool calls, direct OpenAI Responses authentication, live token-by-token relay, and restart recovery require separate tests.

[Codex App Server protocol](https://learn.chatgpt.com/docs/app-server) · [Release candidate notes](release-v1.md)
