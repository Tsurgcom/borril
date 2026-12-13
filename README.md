# Borril

Borril is a harness for developers building AI agents into their own applications. It has a durable Rust runtime with typed tools and streaming model adapters, a local daemon, and a Python SDK.

## Try it

```sh
cargo run -p borril-runtime --example hello_weather -- --demo
```

The demo runs offline. Without `--demo` and with `ANTHROPIC_API_KEY` set, it uses a live model. The Rust API starts at [`crates/borril-runtime`](crates/borril-runtime/README.md), and the Python examples are in [`sdk/python/examples`](sdk/python/examples/README.md).

## Docs

[`docs/`](docs/README.md) explains why Borril is designed the way it is and what still needs to be done.
