# Getting started with Borril

## Install

```sh
curl -fsSL https://github.com/Tsurgcom/borril/releases/latest/download/install.sh | sh   # borril + borrild into ~/.local/bin (Linux amd64, arm64)
uv add borril                 # Python SDK (or pip install borril); it does not include borrild
cargo add borril-runtime      # Rust; tests also want: cargo add --dev borril-providers
```

Before writing code, check which version the project pins (`pyproject.toml`, `uv.lock`, `Cargo.toml`). This skill describes 1.0. Use the same version for every Borril crate, and keep the SDK and `borrild` on the same release.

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
