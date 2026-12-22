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

**Borril is an open-source runtime for durable AI agents in Python, TypeScript and Rust.** It is in beta: a new `0.x` release can still change the API. It runs the loop between your model and your tools, saves each turn, and resumes work across application restarts.

One runtime can serve many conversations or branches of a workflow. Each session has its own history, permissions and pending work. When a session goes idle, Borril frees its in-memory agent state. A new message, a scheduled wake-up or an approval can bring it back.

## Install

For Python on Linux (x86-64 or ARM64), add the package. It includes the daemon and the CLI.

```sh
uv add borril
```

The TypeScript SDK is not on npm yet; [install it from a release](https://borril.com/docs/installation?lang=typescript).

To install only the CLI and daemon in `~/.local/bin`:

```sh
curl -fsSL https://borril.com/install.sh | sh
borril doctor
```

<details>
<summary>Installer options</summary>

Pass flags after `sh -s --`. Use `--python .venv/bin/python` for a standalone virtual environment, `--prefix DIR` for a custom destination, `--release TAG` for a specific release or `--channel main` for the latest development build.

</details>

See [Installation](https://borril.com/docs/installation) for Rust, SDK-only installs and removal. Run [`borril upgrade`](https://borril.com/docs/cli/upgrade) to update.

## Try it locally

From a checkout, run either example with a recent stable Rust toolchain. The Python example also needs [uv](https://docs.astral.sh/uv/) and Python 3.10 or later. With no provider credentials set, both examples use scripted replies and run the tools locally.

**Python** uses the local `borrild` daemon. The SDK starts it for you.

```sh
cargo build --locked --bin borrild
uv run --locked --project sdk/python sdk/python/examples/00_minimal_agent.py
```

**Rust** embeds the runtime directly in your application.

```sh
cargo run --locked -p borril-runtime --example minimal
```

Set `ANTHROPIC_API_KEY` to run either example against a live model. The Python examples also accept `BORRIL_MODEL` in `provider/model` form with the corresponding provider key.

## Give an agent a tool

This release assistant checks a build and saves the conversation in SQLite. The example uses a local build record and a scripted model so you can run it without an API key.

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

Save this as `release.py` in the repository root and run `uv run --locked --project sdk/python release.py`. The script executes the Python function and writes the session to `releases.db`. To let a live model choose the tool and write the answer, remove the `provider` argument and set `ANTHROPIC_API_KEY`.

## What survives a restart?

The default store is in memory. Use a SQLite file or PostgreSQL for durable sessions.

- **Conversations** resume when you reopen the same database with the same agent name and session key.
- **Approvals** stay pending across deployments. A release can wait for a reviewer without keeping a worker alive.
- **Tool calls** are recorded before execution. If a crash leaves the outcome uncertain, Borril can ask the host to reconcile it. Check the external system before retrying a side effect such as publishing a release.

Explore the [Python examples](sdk/python/examples/README.md), the [Rust runtime](crates/borril-runtime/README.md) or the [sandboxed coding agent](crates/borril-plugins/examples/coding_agent.rs).

For a hosted daemon, see the [systemd unit](deploy/systemd/) and [Compose example](deploy/compose/). The container image is `ghcr.io/tsurgcom/borrild`. Releases use `X.Y.Z` and `latest`, and builds from `master` use `edge` and `sha-<commit>`.

## Contributing

Start with the [design decisions](docs/design/README.md) and [open goals](docs/goals/). The [development guide](AGENTS.md) maps the crates and lists the checks CI runs. For website and documentation changes, see the [site guide](website/README.md).

## License

Borril is available under the [MIT License](LICENSE).
