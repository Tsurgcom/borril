# Python SDK examples

Run these commands from the repository root after building the daemon with `cargo build --bin borrild`. `uv run --project sdk/python` runs a script in the SDK's own environment, `sdk/python/.venv`, with the SDK installed in editable mode. uv creates that environment on first use.

Every example reads `BORRIL_MODEL`, defaulting to `anthropic/claude-sonnet-5-5`. To use another provider, set it and that provider's key, such as `BORRIL_MODEL=openai/gpt-6-luna` with `OPENAI_API_KEY=...`.

## Minimal agent

One typed tool and a two-turn conversation in a single session: the agent checks the weekend weather in two cities, recommends the better one for a picnic, then answers a follow-up question using the session history. `agent.ask(..., stream=True)` runs each turn synchronously and streams it to the terminal, showing reasoning, tool calls and the answer. Both turns share the default session. Start here.

```sh
uv run --project sdk/python sdk/python/examples/00_minimal_agent.py
```

Without credentials for the selected provider it runs offline: `ProviderSpec.scripted` registers a model that plays back fixed replies, and the tools, session and streaming are real. The same provider runs your own agents in tests. Set the provider's key, or `BORRIL_MODEL` and its key, to talk to a real model.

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

## Release notes: tools and a skill

`01_release_notes.py` gives the agent two read-only git tools and a `release-notes` skill in `skills/release-notes/`. The model reads the skill's description up front and loads its instructions only when it starts writing. Run it inside any git repository, with the ref to start after.

```sh
ANTHROPIC_API_KEY=... uv run --project sdk/python sdk/python/examples/01_release_notes.py v0.1.0
```

## A personal assistant that keeps time

`02_personal_assistant.py` runs one durable agent per user, keeps each user's to-do list, and stores everything in `assistant.db` and `todos.db` in the current directory. Every message carries the user's local time, the agent schedules its own reminders with `schedule_wakeup`, and a proactive wake checks the to-do list every two hours during the day. Stop it and start it again with the same `--user` to carry on. Type `/check` to run a proactive check now.

```sh
ANTHROPIC_API_KEY=... uv run --project sdk/python sdk/python/examples/02_personal_assistant.py \
    --user alice --timezone Europe/Berlin
```

## A coding agent in a sandbox

`03_coding_agent.py` enables the built-in `sandbox` plugin: `bash` and file tools in a bubblewrap sandbox with no network, resource limits and a disk quota. Each project name gets its own workspace under `coder.db.sandbox/`, kept between runs. A ten-minute turn budget makes the agent answer with what it has. It needs `bwrap`; `borril doctor` checks for it.

```sh
ANTHROPIC_API_KEY=... uv run --project sdk/python sdk/python/examples/03_coding_agent.py todo-cli
```

## A custom plugin

`04_custom_plugin.py` defines a `web` plugin, a page reader plus the instructions that go with it, that any agent can enable by listing it in `plugins`. Its tool is marked untrusted, so the page text it returns can't act through the agent's tools.

```sh
ANTHROPIC_API_KEY=... uv run --project sdk/python sdk/python/examples/04_custom_plugin.py \
    https://peps.python.org/pep-0008/
```

## A shared daemon with your own models

`05_shared_daemon.py` connects to a `borrild` you start yourself over a Unix socket. `borril.models.example.json` adds a vLLM server on localhost to the daemon's model catalog; set `VLLM_URL` in the daemon's environment to point elsewhere.

```sh
mkdir -p ~/.cache/borril
target/debug/borrild --socket ~/.cache/borril/borril.sock --db borril.db \
    --models sdk/python/examples/borril.models.example.json
```

In a second terminal:

```sh
uv run --project sdk/python sdk/python/examples/05_shared_daemon.py
```

`sdk/python/tests/test_examples.py` runs the examples against a scripted model, so they keep working as the SDK changes.
