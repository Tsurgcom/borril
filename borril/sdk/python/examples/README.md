# Python SDK examples

Run these commands from the repository root after building the daemon with `cargo build --manifest-path borril/Cargo.toml --bin borrild`.

## Minimal agent

One typed tool and a two-turn conversation in a single session: the agent checks the weekend weather in two cities, recommends the better one for a picnic, then answers a follow-up question using the session history. Its reasoning is printed before each answer. Start here.

```sh
ANTHROPIC_API_KEY=... PYTHONPATH=borril/sdk/python python3 borril/sdk/python/examples/00_minimal_agent.py
```

## Streaming with a typed tool

The weather demo starts a managed `borrild --stdio` process, streams a response and tool events, then sends a second turn in the same session.

```sh
ANTHROPIC_API_KEY=... PYTHONPATH=borril/sdk/python python3 borril/sdk/python/examples/01_hello_agent.py
```

## Concurrent sessions and cancellation

The audit desk uses simulated advisories and tickets to show two sessions sharing a daemon. The final turn demonstrates cancellation when the stream context exits before completion.

```sh
OPENAI_API_KEY=... PYTHONPATH=borril/sdk/python python3 borril/sdk/python/examples/02_research_desk.py
```

## Connecting to a shared daemon

The custom catalog defaults to a vLLM server at `http://127.0.0.1:8000/v1`. Set `VLLM_URL` or `VLLM_API_KEY` in the daemon's environment when needed.

```sh
mkdir -p "$HOME/.cache/borril"
borril/target/debug/borrild --socket "$HOME/.cache/borril/demo.sock" --db :memory: \
    --models borril/sdk/python/examples/borril.models.example.json
```

In a second terminal:

```sh
PYTHONPATH=borril/sdk/python python3 borril/sdk/python/examples/03_custom_models_and_uds.py "$HOME/.cache/borril/demo.sock"
```

[Tool and parameter descriptions](tool-descriptions.md) are loaded into the example schemas.
