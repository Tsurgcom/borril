<h1 align="center">
  <img src=".github/assets/borril.png" alt="Borril" width="100%">
</h1>

<p align="center">
  <a href="https://github.com/Tsurgcom/borril/actions/workflows/ci.yml"><img alt="CI workflow" src="https://img.shields.io/badge/CI-GitHub_Actions-33464c?style=flat-square&amp;logo=githubactions"></a>
  <a href="sdk/python/pyproject.toml"><img alt="Python 3.10 or later" src="https://img.shields.io/badge/Python-3.10%2B-0b7970?style=flat-square"></a>
  <a href="Cargo.toml"><img alt="Rust edition 2024" src="https://img.shields.io/badge/Rust-edition_2024-0b7970?style=flat-square"></a>
  <a href="LICENSE"><img alt="MIT" src="https://img.shields.io/badge/License-MIT-0b7970?style=flat-square"></a>
</p>

<p align="center">
  <a href="https://borril.com/docs">Documentation</a> ·
  <a href="https://borril.com/docs/quickstart">Quickstart</a> ·
  <a href="https://borril.com/docs/reference/python">Python SDK</a> ·
  <a href="https://borril.com/docs/reference/typescript">TypeScript SDK</a> ·
  <a href="https://borril.com/docs/reference/rust">Rust API</a> ·
  <a href="https://borril.com/docs/cli">CLI</a>
</p>

**Borril is an open-source runtime for durable AI agents that you embed in your own app, from Python, TypeScript, or Rust.** You write the tools as ordinary functions and give each user a session key. Borril runs the agent loop and checkpoints every step to SQLite or PostgreSQL, so you don't have to build:

- **Sessions**: one durable conversation per user, hibernated to disk while idle.
- **Approvals**: turns that wait for a person for days, across restarts and deploys.
- **Schedules**: reminders and repeating tasks that wake a session when due.
- **Crash recovery**: tool calls are saved before they run, and one a crash cut off is handed to your code instead of running twice.
- **Spend caps**: limits per turn and per user.

Tests run against a scripted provider instead of a live model, and coding agents get the current API from the [Borril skill, docs MCP server and `llms.txt`](https://borril.com/docs/ai-agents). Idle sessions use no memory, so one agent per user stays cheap: see the [benchmarks](https://borril.com/docs/benchmarks). [Why Borril](https://borril.com/docs/why) covers when a provider SDK or a workflow engine fits better.

*Borril is in beta, so APIs may still change before 1.0.* [Releases and stability](https://borril.com/docs/reference/releases#stability-before-10) says what is versioned and what can change, [Production readiness](https://borril.com/docs/guides/readiness) lists what is tested and the known limitations, and the [changelog](CHANGELOG.md) lists what changed.

## Install

Install the `borril` CLI and the `borrild` daemon on Linux (macOS builds arrive in 0.3.1):

```sh
curl -fsSL https://borril.com/install.sh | sh
```

<details>
<summary>Installer options</summary>

Pass flags after `sh -s --`: `--prefix DIR` changes the install directory, `--release TAG` pins a specific release, and `--channel nightly` pulls the latest nightly build.

</details>

Or run it without installing, with npx:

```sh
npx borril chat
```

Or with [uv](https://docs.astral.sh/uv/):

```sh
uvx borril chat
```

To build with the SDK, add it to your project. Both packages include the daemon and the CLI:

```sh
npm install borril   # TypeScript and JavaScript
uv add borril        # Python
```

See [Installation](https://borril.com/docs/installation) for requirements, Rust, and uninstall instructions. Run [`borril upgrade`](https://borril.com/docs/cli/upgrade) to update.

## Try it locally

From a checkout, you only need a recent stable Rust toolchain (plus [uv](https://docs.astral.sh/uv/) and Python 3.10+ for the Python example). With no API keys set, both examples run locally against scripted replies.

**Python** talks to the local `borrild` daemon, which the SDK starts automatically:

```sh
cargo build --locked --bin borrild
uv run --locked --project sdk/python sdk/python/examples/00_minimal_agent.py
```

**Rust** embeds the runtime directly in your process:

```sh
cargo run --locked -p borril-runtime --example minimal
```

Set `ANTHROPIC_API_KEY` to run either example against a live model. The Python examples also accept `BORRIL_MODEL` (`provider/model`) alongside that provider's key.

## Give an agent a tool

Here's a small release assistant that checks a build status and saves the conversation to SQLite. It uses a scripted model so you can run it without an API key:

```python
from borril import Agent, ProviderSpec, tool


@tool
def build_status(build_id: int) -> str:
    """Look up the CI result for a build."""
    return {728: "passed", 729: "running"}.get(build_id, "unknown")


agent = Agent(
    name="release-assistant",
    db="releases.db",
    model="anthropic/claude-sonnet-5-5",
    instructions="Check the build status before reporting a result.",
    tools=[build_status],
    provider=ProviderSpec.scripted(
        "anthropic",
        [
            [("build_status", {"build_id": 728})],
            "Build 728 passed.",
        ],
    ),
)

print(agent.ask("Did build 728 pass?", session="release-42"))
```

Save this as `release.py` in the repository root and run `uv run --locked --project sdk/python release.py`. It calls `build_status`, prints the reply, and saves the session to `releases.db`. Remove `provider` and set `ANTHROPIC_API_KEY` to run it against a live model.

## What survives a restart?

Sessions default to an in-memory store. Point Borril at a SQLite file or PostgreSQL to persist them:

- **Conversations** pick up where they left off when you reopen the database with the same agent name and session key.
- **Approvals** stay pending across restarts and deployments, so a workflow can wait on a reviewer without keeping a worker process running.
- **Tool calls** are written to the store before they run. If your app crashes mid-call, Borril flags the turn for recovery so you can check the external system before retrying a side effect.

More examples: [Python](sdk/python/examples/README.md), [Rust runtime](crates/borril-runtime/README.md), and the [sandboxed coding agent](crates/borril-plugins/examples/coding_agent.rs).

To run `borrild` as a shared service, see the [systemd unit](deploy/systemd/) and [Compose example](deploy/compose/). Container images are published to `ghcr.io/tsurgcom/borrild` (`X.Y.Z` and `latest` for releases; `nightly` and `sha-<commit>` for nightly builds).

## Contributing

Start with the [design decisions](docs/design/README.md) and [open goals](docs/goals/). The [development guide](AGENTS.md) maps the crates and lists the checks CI runs. For website and documentation changes, see the [site guide](website/README.md).

## License

Borril is available under the [MIT License](LICENSE).
