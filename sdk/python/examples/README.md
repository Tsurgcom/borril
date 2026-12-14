# Python SDK examples

Run these commands from the repository root after building the daemon with `cargo build --bin borrild`. `uv run --project sdk/python` runs a script in the SDK's own environment, `sdk/python/.venv`, with the SDK installed in editable mode. uv creates that environment on first use.

## Minimal agent

One typed tool and a two-turn conversation in a single session: the agent checks the weekend weather in two cities, recommends the better one for a picnic, then answers a follow-up question using the session history. `agent.ask(..., stream=True)` runs each turn synchronously and streams it to the terminal, showing reasoning, tool calls and the answer. Both turns share the default session. Start here.

```sh
ANTHROPIC_API_KEY=... uv run --project sdk/python sdk/python/examples/00_minimal_agent.py
```

To chat with the same agent yourself, pass `--repl`, which calls `agent.repl()`. You can also open a REPL on any file that defines a module-level `Agent`, without changing the file:

```sh
ANTHROPIC_API_KEY=... uv run --project sdk/python sdk/python/examples/00_minimal_agent.py --repl
ANTHROPIC_API_KEY=... uv run --project sdk/python python -m borril repl sdk/python/examples/00_minimal_agent.py
```

Type `/help` in the REPL for its commands. `/model provider/model` switches models and keeps the conversation, and `/history` shows it. Ctrl-C interrupts a turn, and Ctrl-D exits.

## The `borril` command

Installing the SDK also installs a `borril` command; `python -m borril` is the same. `borril doctor` shows the SDK and daemon versions, where `borrild` was found, which providers have credentials (variable names only, never values), whether bubblewrap is available for the sandbox plugin, and the database that `run` would use. It exits with 1 when a check fails. Add `--json` for machine output.

```sh
uv run --project sdk/python borril doctor
```

`borril run` sends one message to the `Agent` defined in a file and streams the turn. The message comes from the argument or from stdin. The same `--session` and `--db` continue the conversation across runs. `--model` overrides the agent's model, `--agent` picks one of several agents in the file, and `--json` prints the final reply as a JSON object.

```sh
ANTHROPIC_API_KEY=... uv run --project sdk/python borril run sdk/python/examples/00_minimal_agent.py \
    "Where should I picnic this weekend?" --session me --db borril.db
ANTHROPIC_API_KEY=... uv run --project sdk/python borril run sdk/python/examples/00_minimal_agent.py \
    "And what should I bring?" --session me --db borril.db --json
```

`borril run` exits with 0 when the turn completed, 1 when it failed, 2 on a usage or configuration error, 3 when it is suspended awaiting approval or input, and 130 when interrupted. Resolve a suspended turn with `--approve` or `--reject REASON` in place of the message.

## Streaming with a typed tool

The weather demo starts a managed `borrild --stdio` process, streams a response and tool events, then sends a second turn in the same session.

```sh
ANTHROPIC_API_KEY=... uv run --project sdk/python sdk/python/examples/01_hello_agent.py
```

## Concurrent sessions and cancellation

The audit desk uses simulated advisories and tickets to show two sessions sharing a daemon. The final turn demonstrates cancellation when the stream context exits before completion.

```sh
OPENAI_API_KEY=... uv run --project sdk/python sdk/python/examples/02_research_desk.py
```

## Connecting to a shared daemon

The custom catalog defaults to a vLLM server at `http://127.0.0.1:8000/v1`. Set `VLLM_URL` or `VLLM_API_KEY` in the daemon's environment when needed.

```sh
mkdir -p "$HOME/.cache/borril"
target/debug/borrild --socket "$HOME/.cache/borril/demo.sock" --db :memory: \
    --models sdk/python/examples/borril.models.example.json
```

In a second terminal:

```sh
uv run --project sdk/python sdk/python/examples/03_custom_models_and_uds.py "$HOME/.cache/borril/demo.sock"
```
