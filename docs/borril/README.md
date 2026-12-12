# Borril — Architecture & Specifications

**Borril** is a Rust agent runtime with a deterministic kernel, a local daemon, and a Python SDK. It can embed provider-flexible agents into host applications. The production roadmap covers the developer CLI, restart recovery, policy isolation, and measured fleet capacity.

## Specification Map

| Document | Scope | Status |
| --- | --- | --- |
| [`agent-spec.md`](agent-spec.md) | High-level philosophy, primitives (`Template`, `Instance`, `Subagent`, `Port`, `Skill`, `Tool`), fluent Rust embedder API (`BorrilRuntime::builder()`, typed `Tool`, `AgentDef`, `Session`), built-in tools, closed learning loop, taint gating, and supervised subagents | Active (`v0.2`) |
| [`core-cycle.md`](core-cycle.md) | Pure synchronous `borril-kernel` state machine, typed `ProjectedBlock` + `ContextFragment` + `TurnAborted`, persistent taint & suspension invariants, randomized invariant fuzzing, failover/refusal, streaming & 4 interruption classes, and `borril-eval` regression gate (with wire validation & `pass^k`) | Active (`v0.2`) |
| [`memory-spec.md`](memory-spec.md) | 3-lane memory (`HostTruth`, bounded `CoreProfile`, SQLite FTS5 `Vault`), Eve-style auto-recall outside history, Hermes-style background review `WarmFork`, and persistent cross-compaction taint *(vector hybrid search: **Planned**)* | Active (`v0.2`) |
| [`protocol.md`](protocol.md) | Bidirectional UDS & `--stdio` wire protocol (`v0.2`), owner-scoped callback security, fail-closed hooks/gates, `instance.subscribe` + `stream.gap` recovery, `template.upsert`, OTel GenAI export, and high-level Python SDK (`Agent`, `@tool`, typed events) | Active (`v0.2`) |
| [`python-sdk.md`](python-sdk.md) | Python agent sessions, tool registration, async streams, typed events, terminal printing, the interactive REPL and tool approvals | Active |
| [`mcp-stdio.md`](mcp-stdio.md) | Local MCP subprocesses, discovery, tool selection, approval, and Rust embedding | Active for Rust stdio embedding |
| [`file-skills.md`](file-skills.md) | `SKILL.md` discovery, per-agent selection, on-demand instructions, and scoped resource snapshots | Active for Rust embedding |
| [`storage.md`](storage.md) | Minimal 7-table `BorrilStore` schema — **SQLite WAL + FTS5 (`rusqlite`) implemented** (`PRAGMA user_version` migrations, `synchronous=FULL` default), CAS lease claim, fenced atomic commits, boot crash reaper + wake-on-boot, GC/retention API, and mailbox poison-pill dead-lettering *(Postgres backend & cold `.zst` archival: **Planned**)* | Active (`v0.2` SQLite) / Planned (Postgres) |
| [`providers.md`](providers.md) | Native Rust `ModelProvider` / `ProviderSession` trait, shared SSE driver across 3 HTTP/2+SSE wire adapters, **data-driven `ModelCatalog`** (`data/models.default.json` + user JSON overrides + `models.dev` / OpenRouter / `/v1/models` remote adapters), adaptive thinking, and catalog-backed `PricingRegistry` *(WS continuation: **Planned**)* | Active (`v0.2`) |
| [`compression.md`](compression.md) | Cache-invariant append-only `Frame` projection, calibrated token accounting with static overhead + usable-context soft budget, and **Pi-style append-only compaction** (`window - reserve` + multi-compaction + 1-shot overflow retry) *(4-stage `Seal` cascade & Context Bookmarking: **Planned**)* | Active (`v0.2` Compaction) / Planned (`Seal` & Bookmarks) |
| [`research.md`](research.md) | Cross-framework source-code analysis of Hermes Agent, Eve, Pi, Codex (`codex-rs`), and ZeroClaw | Reference |
| [`research-arxiv.md`](research-arxiv.md) | Broad arXiv literature survey and subsystem design rules | Reference |
| [`roadmap.md`](roadmap.md) | Current gaps, target architecture, dependencies, and sequenced release gates | Plan |
| [`evaluation-plan.md`](evaluation-plan.md) | Pi, Hermes, and Codex comparison protocol, plus the local capacity probe | Plan and measured baseline |
| [`production-research.md`](production-research.md) | Recent primary research and the release gates it informs | Reference |
| [`agent-profiles.md`](agent-profiles.md) | Personal and work presets, Superstudy integration, cache-aware compaction, and opt-in execution environments | Rust presets available, full lifecycle planned |
| [`release-v1.md`](release-v1.md) | Private v1 release candidate verification and remaining release gates | Release candidate |

## Workspace Layout & Examples

- **Rust workspace (`borril/Cargo.toml`):**
  - `borril-kernel` — 100% pure synchronous state machine & prompt projection (zero `tokio`, zero DB, zero I/O).
  - `borril-providers` — native HTTP/2 + SSE adapters (`OpenAiResponsesProvider`, `AnthropicMessagesProvider`, `OpenAiCompatProvider`) and data-driven `ModelCatalog`.
  - `borril-runtime` — Tokio virtual-actor runtime, fluent embedder builder (`BorrilRuntime::builder()`, typed `Tool`, `AgentDef`, `Session`), SQLite WAL + FTS5 store, built-in tools, subagents, lifecycle hooks, local stdio MCP tools, file-based skills, and opt-in OpenTelemetry GenAI exporter (`otel` feature).
  - `borrild` — single-binary UDS & `--stdio` daemon backed by `ModelCatalog`.
  - `borril-eval` — deterministic replay regression suite, wire-request validator, and CI quality gate.
- **Rust Examples (`borril/crates/borril-runtime/examples/`):**
  - [`hello_weather.rs`](../../borril/crates/borril-runtime/examples/hello_weather.rs) — minimal typed-tool streaming agent (`--demo` works offline).
  - [`triage_war_room.rs`](../../borril/crates/borril-runtime/examples/triage_war_room.rs) — incident commander with `ApprovalPolicy::Always`, suspension, and resume.
  - [`custom_catalog_router.rs`](../../borril/crates/borril-runtime/examples/custom_catalog_router.rs) — custom JSON `ModelCatalog` layering (local vLLM + negotiated pricing) without recompiling.
- **Python SDK & Examples (`borril/sdk/python/`):**
  - High-level `Agent` / `@tool` / match-friendly typed events over automatic `borrild --stdio` plus full low-level `BorrilClient` UDS support (`py.typed`, zero required third-party deps).
  - Terminal built-ins: `agent.ask(...)` runs a turn synchronously, `session.print(...)` streams a turn to the terminal, `agent.repl()` and `python -m borril repl file.py` open an interactive REPL with `/model` and `/history`, `session.switch_model(...)` changes model and keeps history, and `@tool(approval=True)` asks before a tool runs.
  - Examples in [`borril/sdk/python/examples/`](../../borril/sdk/python/examples/) (`00_minimal_agent.py`, `01_hello_agent.py`, `02_research_desk.py`, `03_custom_models_and_uds.py`, `borril.models.example.json`).
- **CI checks.** Rustfmt, Clippy, Rust workspace tests, the daemon build, Ruff formatting and lint, and Python SDK tests. [Borril CI](../../.github/workflows/ci.yml)

### Running the examples

From the repository root, run the Rust examples with the workspace manifest.

```sh
cargo run --manifest-path borril/Cargo.toml -p borril-runtime --example hello_weather -- --demo
cargo run --manifest-path borril/Cargo.toml -p borril-runtime --example triage_war_room
cargo run --manifest-path borril/Cargo.toml -p borril-runtime --example custom_catalog_router
```

The weather demo can use a live Anthropic provider when `ANTHROPIC_API_KEY` is set and `--demo` is omitted. [Rust runtime quick start](../../borril/crates/borril-runtime/README.md)

The Python examples cover streaming with a typed tool, concurrent sessions with cancellation, and a custom model catalog over Unix sockets. [Python example commands](../../borril/sdk/python/examples/README.md)
