# Borril

Borril is a harness for developers building AI agents into their own applications. It has a durable Rust runtime with typed tools and streaming model adapters, a local daemon, and a Python SDK.

## Try it

```sh
cargo build --bin borrild
ANTHROPIC_API_KEY=... uv run --project sdk/python sdk/python/examples/00_minimal_agent.py
ANTHROPIC_API_KEY=... cargo run -p borril-runtime --example minimal
```

Both run the same agent, from Python through the `borrild` daemon and from Rust in-process. The Python examples in [`sdk/python/examples`](sdk/python/examples/README.md) go on to a personal assistant that keeps time, a coding agent in a sandbox and a custom plugin. In Rust, [`crates/borril-plugins/examples/coding_agent.rs`](crates/borril-plugins/examples/coding_agent.rs) is a coding agent that works on a sandboxed copy of your project, and the API starts at [`crates/borril-runtime`](crates/borril-runtime/README.md).

## Docs

[`docs/`](docs/README.md) explains why Borril is designed the way it is and what still needs to be done.
