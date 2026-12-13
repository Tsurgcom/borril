# Borril v1 release candidate

This private source release is for developers evaluating Borril’s Rust runtime, daemon and Python SDK in a local trust domain. The candidate tag identifies the tested source snapshot. Cargo and Python package versions retain their current development versions.

## Verify locally

```sh
cargo fmt --all --manifest-path borril/Cargo.toml -- --check
cargo clippy --locked --workspace --all-features --all-targets --manifest-path borril/Cargo.toml -- -D warnings
cargo test --locked --workspace --all-features --manifest-path borril/Cargo.toml
cargo build --locked --manifest-path borril/Cargo.toml --bin borrild
uv run --project borril/sdk/python python -m unittest discover -s borril/sdk/python/tests -v
cargo run --locked --manifest-path borril/Cargo.toml -p borril-runtime --example hello_weather -- --demo
```

## Candidate evidence

| Check | Result |
| --- | --- |
| Rust workspace, provider HTTP/SSE, daemon RPC and doctests | All-features test suite passed. Wire coverage asserts recalled memory and compaction summaries use the user role across the three adapters, including OpenAI continuation handling. |
| Python SDK | SDK suite passed. A clean virtual environment installed and imported the SDK and exercised managed stdio with the local daemon. |
| Black-box daemon | Invalid flags and explicit `--models` files failed with diagnostics. Stdio recovered after a malformed request, enforced the handshake, returned health status, and shut down on EOF. When a separate process retained the stdin writer, the daemon remained alive after its parent exited until that writer closed. |
| Live model smoke | The Codex CLI returned the expected response with GPT-6.2 Sol at Medium reasoning effort through ChatGPT authentication. Direct Borril calls to OpenAI Responses still require an API key and need a live Rust and Python pass before final release. |
| Hot restart | Graceful shutdown preserved a suspended interaction. Re-registering local definitions allowed resumption and a repeated request reused the original result. A separate `SIGKILL` test left a claimed in-flight turn without a terminal result on restart. |

## Final v1 gates

- Recover accepted turns with unexpired leases, pending queues above the startup scan limit, and delayed tool bindings. Ensure reconnect can observe work recovered independently of dispatch.
- Introduce durable tool effect identity and reconciliation for ambiguous results. Exercise process loss around side-effect dispatch, receipt and commit.
- Complete installed Rust and Python onboarding and preset parity. Verify a live GPT-6.2 Sol Medium turn through Borril from each SDK.
- Verify the complete Superstudy learner memory lifecycle, including scoped deletion and export, before hosting shared learner data.
- Validate each supported deployment configuration and a pinned live model matrix before making comparative or production-scale claims.

[Production roadmap](roadmap.md) · [Evaluation plan](evaluation-plan.md)
