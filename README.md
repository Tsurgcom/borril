<h1 align="center">
  <img src=".github/assets/borril.png" alt="Borril" width="100%">
</h1>

<p align="center">
  <a href="https://github.com/Tsurgcom/borril/actions/workflows/ci.yml"><img alt="CI workflow" src="https://img.shields.io/badge/CI-GitHub_Actions-33464c?style=flat-square&amp;logo=githubactions"></a>
  <a href="sdk/python/pyproject.toml"><img alt="Python 3.10 or later" src="https://img.shields.io/badge/Python-3.10%2B-0b7970?style=flat-square"></a>
  <a href="Cargo.toml"><img alt="Rust edition 2024" src="https://img.shields.io/badge/Rust-edition_2024-0b7970?style=flat-square"></a>
  <a href="LICENSE"><img alt="PolyForm Shield 1.0.0" src="https://img.shields.io/badge/License-PolyForm_Shield_1.0.0-0b7970?style=flat-square"></a>
</p>

<p align="center">
  <a href="https://borril.com/docs">Documentation</a> ·
  <a href="https://borril.com/docs/quickstart">Quickstart</a> ·
  <a href="https://borril.com/docs/reference/python">Python SDK</a> ·
  <a href="https://borril.com/docs/reference/rust">Rust API</a> ·
  <a href="https://borril.com/docs/cli">CLI</a>
</p>

**Borril is a runtime for durable AI agents in Python and Rust.** It runs the loop between your model and your tools, saves each turn, and resumes work across application restarts.

One runtime can serve many conversations or branches of a workflow. Each session has its own history, permissions and pending work. When a session goes idle, Borril frees its in-memory agent state. A new message, a scheduled wake-up or an approval can bring it back.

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

## Install from the private repository

Use a GitHub account with read access. Sign in once with `gh auth login` and run `gh auth setup-git` so Git can use that login. Keep tokens out of dependency URLs and lockfiles.

In a uv project, install the CLI, daemon and Python SDK together. This pins the Git dependency in `pyproject.toml` and updates `uv.lock`.

```sh
gh release download v1.1.2 -R Tsurgcom/borril -p install.sh -O - | sh -s -- --version v1.1.2 --project .
uv run python -c 'from borril import Agent'
```

For a standalone virtual environment, use `--python .venv/bin/python` in place of `--project .`. The installer checks the release wheel against `SHA256SUMS` and installs it with uv or pip.

If you already have `borrild`, choose one SDK command.

```sh
uv add 'borril @ git+https://github.com/Tsurgcom/borril.git@v1.1.2#subdirectory=sdk/python'
python -m pip install 'borril @ git+https://github.com/Tsurgcom/borril.git@v1.1.2#subdirectory=sdk/python'
```

Run `borril upgrade --channel stable` for the latest release or `borril upgrade --channel main` for the newest published build of master. Add `--project .` for a uv project or activate a virtual environment for the SDK. The command replaces both binaries and upgrades the project databases used by `borril agent`. It reports how many changed and lists any failures. See [upgrade options](https://borril.com/docs/cli/upgrade).

## Install the CLI and daemon

On Linux x86-64 and ARM64, the [installer](scripts/install.sh) checks the binaries against the release’s `SHA256SUMS` and installs `borril` and `borrild` in `~/.local/bin`. From a checkout, run these commands to get the latest successful build of `master`.

```sh
sh scripts/install.sh --channel main
borril doctor
```

For private releases, authenticate with `gh auth login`, set `GH_TOKEN` or `GITHUB_TOKEN`, or configure Git’s credential helper for GitHub.

`borril chat` and JSON agents need only the binaries. For Python agents, install the SDK into your virtual environment with `uv pip install ./sdk/python`. Set `BORRIL_PYTHON` or pass `--python` to select the interpreter. `borril doctor` checks that it can import the SDK.

The `borril` command doesn't read provider keys from the environment. Store a key once with `borril connect anthropic`, which reads it from standard input and keeps it in the OS keychain or a private file. The SDK, `borrild` and Rust embedders still read `ANTHROPIC_API_KEY` and the other key variables.

<details>
<summary>Install without a checkout, pin a version or uninstall</summary>

For the newest build of `master`, use the authenticated GitHub CLI. This also works before the first stable release.

```sh
gh api -H 'Accept: application/vnd.github.raw' repos/Tsurgcom/borril/contents/scripts/install.sh | sh -s -- --channel main
```

Once a stable release is available, choose the command that matches your access.

```sh
curl -fsSL https://github.com/Tsurgcom/borril/releases/latest/download/install.sh | sh
```

```sh
gh release download --repo Tsurgcom/borril --pattern install.sh --output - | sh
```

Pass `--version TAG` to pin a release or `--prefix DIR` to change the destination. When piping to the shell, put options after `sh -s --`. The installer also reads `BORRIL_CHANNEL`, `BORRIL_VERSION`, `BORRIL_REPO` and `BORRIL_PREFIX`.

Run [`sh scripts/uninstall.sh`](scripts/uninstall.sh) from a checkout or use the `uninstall.sh` bundled with the release. It removes the recorded installation and keeps your data. The optional `--purge` flag asks before deleting data directories.

</details>

For a hosted daemon, see the [systemd unit](deploy/systemd/) and [Compose example](deploy/compose/). The container image is `ghcr.io/tsurgcom/borrild`. Stable builds use `X.Y.Z` and `latest`, and builds from `master` use `edge` and `sha-<commit>`.

## Contributing

Start with the [design decisions](docs/design/README.md) and [open goals](docs/goals/). The [development guide](AGENTS.md) maps the crates and lists the checks CI runs. For website and documentation changes, see the [site guide](website/README.md).

## License

Borril is licensed under the [PolyForm Shield License 1.0.0](LICENSE). You can use it for any purpose, commercial included, except to provide a product that competes with Borril.

The parts that end up in your own code are licensed under the MIT License: the [Python SDK](sdk/python/LICENSE), the [plugin guest crate](crates/borril-plugin-guest/LICENSE) and the [examples](examples/LICENSE).
