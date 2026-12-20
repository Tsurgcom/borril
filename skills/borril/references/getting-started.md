# Getting started with Borril

## Install

```sh
gh auth login
gh auth setup-git
gh release download v1.1.2 -R Tsurgcom/borril -p install.sh -O - | sh -s -- --version v1.1.2
uv add 'borril @ git+https://github.com/Tsurgcom/borril.git@v1.1.2#subdirectory=sdk/python'
cargo add --git https://github.com/Tsurgcom/borril.git --tag v1.1.2 borril-runtime      # Rust; tests also want: cargo add --dev borril-providers
```

Before writing code, check which version the project pins (`pyproject.toml`, `uv.lock`, `Cargo.toml`). Use the same version for every Borril crate, and keep the SDK and `borrild` on the same release.

## Pick the path

| The task is... | Use | Read |
| --- | --- | --- |
| A Python app (3.10+) | the `borril` package, plus the `borrild` binary | [python.md](python.md) |
| A Rust app (Tokio) | `borril-runtime`; no daemon | [rust.md](rust.md) |
| Running an agent without writing an app | `borril run` / `borril repl` on an agent file, `borril chat`, `borril agent` | [cli.md](cli.md) |
| Deploying | `borrild` as a service or the `ghcr.io/tsurgcom/borrild` image | [operations.md](operations.md) |
| Failing with an error | symptom table | [troubleshooting.md](troubleshooting.md) |

Other languages talk to `borrild` over its wire protocol: https://borril.com/docs/reference/protocol.

## Starting points to copy

- Python: https://github.com/Tsurgcom/borril/tree/master/sdk/python/examples (`00_minimal_agent.py` first, which runs offline without a key; also a personal assistant with schedules, a coding agent, a custom plugin, a shared daemon and a web gateway)
- Rust: https://github.com/Tsurgcom/borril/blob/master/crates/borril-runtime/examples/minimal.rs (one agent with one typed tool), and https://github.com/Tsurgcom/borril/blob/master/crates/borril-plugins/examples/coding_agent.rs
- A WebAssembly plugin: https://github.com/Tsurgcom/borril/tree/master/examples/wasm-plugins/unit-convert
