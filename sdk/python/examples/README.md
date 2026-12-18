# Python SDK examples

Run these commands from the repository root after building the daemon with `cargo build --bin borrild`. `uv run --project sdk/python` runs a script in the SDK's own environment, `sdk/python/.venv`, with the SDK installed in editable mode. uv creates that environment on first use.

Examples `00` through `04` read `BORRIL_MODEL`, defaulting to `anthropic/claude-sonnet-5-5`. To use another provider, set it and that provider's key, such as `BORRIL_MODEL=openai/gpt-6-luna` with `OPENAI_API_KEY=...`. `05_shared_daemon.py` instead connects to a daemon you configure with `borril.models.example.json` and uses its `local_vllm/qwen3-coder-32b` model.

## Minimal agent

One typed tool and a two-turn conversation in a single session: the agent checks the weekend weather in two cities, recommends the better one for a picnic, then answers a follow-up question using the session history. `agent.ask(..., stream=True)` runs each turn synchronously and streams it to the terminal, showing reasoning, tool calls and the answer. Both turns share the default session. Start here.

```sh
uv run --project sdk/python sdk/python/examples/00_minimal_agent.py
```

Without credentials for the selected provider it runs offline: `ProviderSpec.scripted` registers a model that plays back fixed replies, and the tools, session and streaming are real. The same provider runs your own agents in tests. Set the provider's key, or `BORRIL_MODEL` and its key, to talk to a real model.

To chat with the same agent yourself, pass `--repl`, which calls `agent.repl()`. You can also open a REPL on any file that defines a module-level `Agent`, without changing the file, with the native `borril` binary (`cargo build --bin borril` in this repository):

```sh
ANTHROPIC_API_KEY=... uv run --project sdk/python sdk/python/examples/00_minimal_agent.py --repl
borril connect anthropic
borril repl sdk/python/examples/00_minimal_agent.py
```

A script you start yourself reads the key from the environment. The `borril` command ignores key variables and reads keys only from its credential store, filled once with `borril connect PROVIDER`, which reads the key from stdin. It supplies the stored keys to the catalog providers of the file's agent. See [borril connect](https://borril.com/docs/cli/connect).

Type `/help` in the REPL for its commands. `/model provider/model` switches models and keeps the conversation, and `/history` shows it. Ctrl-C interrupts a turn, and Ctrl-D exits.

## The `borril` command

`borril` is a native binary built from this repository (`cargo build --bin borril --bin borrild`); the Python SDK does not install a command. `borril --help` and `borril COMMAND --help` describe each command, and `borril completions SHELL` prints a completion script.

`borril doctor` shows whether the Python SDK is importable, where provider keys are stored and which providers have one (never the values), any key variable it ignored, the database `chat` uses or the one given with `--db`, and whether bubblewrap is available for the sandbox plugin. It exits with 1 when a check fails. Add `--json` for machine output.

`borril run` sends one message to the `Agent` defined in a file and streams the turn. The message comes from `-m` or from stdin; any other word is a usage error, so a typo never reaches the agent. Each run continues your agent's one conversation, stored in `00_minimal_agent.borril.db` beside the file unless the agent names a database or you pass `--db`; `--user ID` opens another user's agent (sending to it needs `--write`), and `--temp` keeps nothing. `borril agents list FILE` and `borril agents history FILE` show what is stored without changing it. `--model` overrides the agent's model, `--agent` picks one of several agents in the file, `--usage` prints the turn's tokens and cost, and `--json` prints the result as a JSON object.

```sh
borril run sdk/python/examples/00_minimal_agent.py \
    -m "Where should I picnic this weekend?"
echo "And what should I bring?" | borril run \
    sdk/python/examples/00_minimal_agent.py --json
```

`borril run` exits with 0 when the turn completed, 1 when it failed, 2 on a usage or configuration error, 3 when it is suspended awaiting approval, and 130 when interrupted. Resolve a suspended turn with `--approve` or `--reject REASON` in place of the message.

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

`04_custom_plugin.py` defines a `reader` plugin, a page reader plus the instructions that go with it, that any agent can enable by listing it in `plugins`. Its tool is marked untrusted, so Borril wraps the page text it returns as data and hides it from the permission judge. Mutating calls are still reviewed according to the session's permission mode: the mark is defence in depth, not a guarantee the model can't be influenced by a page.

```sh
ANTHROPIC_API_KEY=... uv run --project sdk/python sdk/python/examples/04_custom_plugin.py \
    https://peps.python.org/pep-0008/
```

## A shared daemon with your own models

`05_shared_daemon.py` connects to a `borrild` you start yourself over a Unix socket and opens a REPL on the `local_vllm/qwen3-coder-32b` model. `borril.models.example.json` adds a vLLM server on localhost to the daemon's model catalog; set `VLLM_URL` in the daemon's environment to point elsewhere. The daemon accepts one host connection at a time: extra agents in that host process share its connection with `client=`, and other processes connect with `role="client"` or as observers.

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
