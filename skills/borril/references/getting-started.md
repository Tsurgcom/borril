# Getting started with Borril

## Install

```sh
uv add borril                                                                            # Python: SDK, borrild and the borril CLI in one package (Linux and macOS, x86-64/ARM64)
npm install borril                                                                       # TypeScript or JavaScript: SDK, borrild and the CLI (`npx borril`)
cargo add --git https://github.com/Tsurgcom/borril.git --tag v0.4.0 borril-runtime      # Rust; tests also want the same with --dev borril-providers
```

Before writing code, check which release the project pins (`pyproject.toml`, `uv.lock`, `package.json`, `Cargo.toml`). Use the same release for every Borril crate. The Python and npm packages carry their own `borrild`, so the SDK and daemon always match; only a daemon reached with `socket=` is versioned separately.

## Pick the path

| The task is... | Use | Read |
| --- | --- | --- |
| A Python app (3.10+) | the `borril` package, which bundles the `borrild` daemon | [python.md](python.md) |
| A Node.js app in TypeScript or JavaScript (Node 22.18+) | the `borril` npm package, which talks to `borrild` | [typescript.md](typescript.md) |
| A Rust app (Tokio) | `borril-runtime`; no daemon | [rust.md](rust.md) |
| Running an agent without writing an app | `borril run` / `borril repl` on an agent file, `borril chat`, `borril agent` | [cli.md](cli.md) |
| Deploying | `borrild` as a service or the `ghcr.io/tsurgcom/borrild` image | [operations.md](operations.md) |
| Failing with an error | symptom table | [troubleshooting.md](troubleshooting.md) |

Other languages talk to `borrild` over its wire protocol: https://borril.com/docs/reference/protocol.

## Starting points to copy

- Python: https://github.com/Tsurgcom/borril/tree/master/sdk/python/examples (`00_minimal_agent.py` first, which runs offline without a key; also a personal assistant with schedules, a coding agent, a custom plugin, a shared daemon and a web gateway)
- TypeScript: https://github.com/Tsurgcom/borril/tree/master/sdk/typescript/examples (the same set, `00-minimal-agent.ts` first, plus one in plain JavaScript)
- Rust: https://github.com/Tsurgcom/borril/blob/master/crates/borril-runtime/examples/minimal.rs (one agent with one typed tool), and https://github.com/Tsurgcom/borril/blob/master/crates/borril-plugins/examples/coding_agent.rs
- A WebAssembly plugin: https://github.com/Tsurgcom/borril/tree/master/examples/wasm-plugins/unit-convert
