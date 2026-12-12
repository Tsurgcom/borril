# AGENTS.md

Guidance for coding agents working in this repository.

## Hard rules

- Do not write implementation comments: no `//`, `/* */` or Python `#` comments that explain how code works. Explain non-obvious decisions in the commit message or in `docs/borril/` instead. The one exception is API documentation, described in the next section.
- `borril-kernel` performs no I/O. It must not depend on `tokio`, `reqwest`, `rusqlite`, the filesystem, clocks or randomness. Time arrives as `now_ms` inside `KernelEvent`s, and all side effects leave as `Effect`s. If a change needs I/O, put it in `borril-runtime` and give the kernel a new event or effect.
- Persist before you execute. Tool calls are persisted (`PersistingToolCalls`, then `ToolCallsPersisted`) before any tool runs, and every commit is fenced by the instance's CAS lease. Never reorder those steps for speed.
- `unsafe` and libc FFI belong only in `borrild/src/sys.rs`. The only test that uses `unsafe` is `borril-runtime/tests/mcp_stdio.rs`.
- Pass context explicitly as `&ActorContext` or explicit handles. Do not add `tokio::task_local!` or new process globals. The two existing globals are the built-in catalog `OnceLock` in `catalog.rs` and `UMASK_LOCK` in `sys.rs`.
- The Python SDK has no runtime dependencies (`dependencies = []` in `pyproject.toml`) and targets Python 3.10. Keep it standard library only.

## API documentation

Developers use the SDKs inside IDEs, so hover text and completion hints are part of the product. Public SDK items carry doc comments written for the developer calling them, not for the person maintaining them.

Where doc comments go:

- **Python SDK.** Use docstrings on every name exported from `borril/sdk/python/borril/__init__.py`, and on the public methods and properties of those classes. Do not document names that start with `_`.
- **Rust embedder API.** Use `///` on every item re-exported from `borril_runtime::prelude` and `borril-runtime/src/lib.rs`, on their public fields and methods, and on the public items of `borril-providers` that embedders construct directly (`ModelCatalog`, the provider configs and `build_provider*`). Use `//!` only for a crate or module overview. `borril-runtime` takes its crate docs from `README.md` through `#![doc = include_str!(...)]`.
- Internal crates and modules (`borril-kernel` internals, `borrild`, `borril-eval`, private helpers) get no doc comments.

What a doc comment says:

- The first line is one sentence saying what the item does, written from the caller's side, for example `Start a turn and stream its events.` IDEs show this line on its own, so it has to make sense without the rest.
- Then, only where it applies: what each argument means and which values it accepts, what is returned, what errors or exceptions can occur and when, and any blocking, cancellation or ordering behaviour the caller must know about.
- In Python, use Google-style sections (`Args:`, `Returns:`, `Raises:`, `Example:`). In Rust, use `# Errors`, `# Panics` and `# Examples` headings.
- Add a short example to the main entry points: `Agent`, `BorrilClient`, `@tool`, `BorrilRuntime::builder()`, `AgentDef`, `Session` and `Tool`. Rust examples are doctests that `cargo test` compiles and runs, so they must use `ScriptedProvider` and must not need the network.
- Do not restate the signature or the type, describe the implementation, or mention internal crates, roadmap items or document history.
- When you change a public item's behaviour, update its doc comment in the same commit.

Some doc text reaches the model as well as the developer. The `@tool` decorator turns a function's docstring summary and `Args:` entries into the tool description and parameter descriptions, and `schemars` does the same with `///` on the fields of a `JsonSchema` argument struct. Write those for both readers: say what the tool does and what each parameter must contain.

## Commands

The Cargo workspace is in `borril/`, not at the repo root. Run commands from the repo root with `--manifest-path`, or `cd borril` first.

```sh
cargo fmt --all --manifest-path borril/Cargo.toml -- --check
cargo clippy --locked --workspace --all-targets --manifest-path borril/Cargo.toml -- -D warnings
cargo test --locked --workspace --manifest-path borril/Cargo.toml
cargo build --locked --bin borrild --manifest-path borril/Cargo.toml
ruff format --check borril/sdk/python && ruff check borril/sdk/python
PYTHONPATH=borril/sdk/python python3 -m unittest discover -s borril/sdk/python/tests -v
```

These are the CI steps in `.github/workflows/ci.yml`. CI pins `ruff==0.17.5`. Before a release, also run clippy and the tests with `--all-features`, which enables `borril-runtime/otel`. See `docs/borril/release-v1.md`.

Narrower runs:

```sh
cargo test --manifest-path borril/Cargo.toml -p borril-kernel
cargo test --manifest-path borril/Cargo.toml -p borril-runtime --test recovery
cargo test --manifest-path borril/Cargo.toml -p borril-runtime --test runtime_e2e -- e2e_mid_batch_suspend_evicts_to_zero_ram_and_resumes_cleanly --exact
cargo test --manifest-path borril/Cargo.toml -p borril-eval --test regression_suite
PYTHONPATH=borril/sdk/python python3 -m unittest borril/sdk/python/tests/test_sdk_dx_and_hardening.py
cargo run --manifest-path borril/Cargo.toml -p borril-runtime --example hello_weather -- --demo
```

Test prerequisites:

- The Python tests start `borril/target/debug/borrild` directly. Run `cargo build --bin borrild` after any Rust change, or the Python suite tests a stale daemon.
- `borril-runtime/tests/mcp_stdio.rs` needs `python3` on `PATH` to run `tests/fixtures/mcp_stdio_server.py`.
- Tests never call real model APIs. Use `borril_providers::ScriptedProvider`, which replays canned `ProviderEvent` scripts and records the requests it receives, or `borril-eval`'s `RecordingProvider`. The provider HTTP tests (`providers_http_e2e.rs`) run against local servers. The live runs documented in `docs/borril/codex-live-smoke.md` were done by hand and are not in CI.

## Architecture

The dependency order is `borril-kernel` → `borril-providers` → `borril-runtime` → `borrild` and `borril-eval`. The Python SDK talks only to `borrild`.

- **`borril-kernel`** is a pure, synchronous state machine: `step(&mut InstanceState, KernelEvent) -> Vec<Effect>` in `step.rs`. Every turn rule lives here: phases, steering, failover, refusal handling, truncated-call quarantine, guardrails, verifier-gate retries, suspension and taint gating. `frame.rs` projects the append-only `FrameLog` into a `ProjectedRequest` and chooses compaction cuts. Kernel behaviour is tested in `tests/kernel_invariants.rs` and the randomized `tests/fuzz_invariants.rs`. `docs/borril/core-cycle.md` holds the phase diagram and is the spec.
- **`borril-providers`** defines the `ModelProvider` and `ProviderSession` traits. It has three HTTP/2 SSE adapters (`openai_responses`, `anthropic`, `openai_compat`) that share `sse.rs` and `http_common.rs`. `ModelCatalog` (`catalog.rs`) is data-driven: built-in models come from `data/models.default.json`, layered with user JSON (`BORRIL_MODELS`, `--models`) and remote sources. To add a model, edit that JSON rather than code.
- **`borril-runtime`** is the Tokio driver. `actor.rs` runs one virtual actor per `InstanceId` (template + key). It hydrates state from the store, feeds events to `borril_kernel::step` and carries out the returned effects: LLM streaming, tool batches, hooks, gates, subagents, compaction and persistence. When idle, the actor hibernates and drops its memory. `runtime.rs` and `builder.rs` provide the embedder API: `BorrilRuntime::builder()`, `AgentDef`, `Session`, and the typed `Tool` trait in `typed_tool.rs` with schemas from `schemars`. Persistence goes through the `BorrilStore` trait (`store/mod.rs`). The only implementation is `SqliteStore` (WAL + FTS5), whose schema is versioned by `SCHEMA_VERSION` and `PRAGMA user_version` in `store/sqlite.rs`.
- **`borrild`** is the daemon binary. `wire.rs` implements length-prefixed JSON-RPC 2.0 frames (u32 big-endian length, 16 MiB cap) and protocol version negotiation. `server.rs` handles connections, `host.hello`, routing callbacks to their owners and observer or host roles. `bridge.rs` adapts the runtime's tool, gate and hook callbacks to RPC calls to the host. It runs over `--stdio` (used by the SDK) or a private Unix socket (`--socket`, with `0o600` permissions and an `SO_PEERCRED` UID check).
- **`borril-eval`** replays scripted trajectories deterministically. It also validates wire requests (`validate_wire_request`, `validate_prefix_stability` for cache-prefix stability) and grades results with `pass^k`. `tests/regression_suite.rs` is the quality gate, so add a case there when you change turn behaviour.
- **Python SDK** (`borril/sdk/python/borril`): `client.py` is the low-level `BorrilClient`, which finds `borrild` through `BORRILD_BIN`, then `PATH`, then `borril/target/{release,debug}`. `agent.py` is the high-level `Agent` and `@tool` API, and `events.py` and `types.py` hold the typed events and models.

## Changes that span several files

- **Wire protocol.** Change `borrild/src/wire.rs`, `server.rs` and `bridge.rs`, the Python `wire.py`, `client.py`, `types.py` and `events.py`, and `docs/borril/protocol.md` together. `PROTOCOL_VERSION` and `MIN_PROTOCOL_VERSION` are defined in both `borrild/src/wire.rs` and `sdk/python/borril/wire.py`, and the values must match.
- **Store schema.** Bump `SCHEMA_VERSION`, add an upgrade step in `store/sqlite.rs` for existing databases, and update `docs/borril/storage.md`.
- **New kernel events or effects.** Add the event or effect in `events.rs`, handle it in `step.rs`, carry it out in `borril-runtime/src/actor.rs`, and add an invariant test.
- **Provider adapters.** All three adapters must produce the same `ProviderEvent` stream. When the projection changes, check the wire coverage in `providers_http_e2e.rs` for each adapter.
- **Docs.** Each spec in `docs/borril/` marks features as Active or Planned, and `docs/borril/README.md` keeps a status table. When you implement or remove a feature, update its marker in the same change.

## Git

### Committing and pushing

- Commit on your own, without waiting to be asked, on your topic branch. Commit each time you finish a coherent step that builds and passes the tests it touches, so every commit can be reviewed and reverted on its own. Do not leave finished work uncommitted at the end of a task.
- Never commit to `master`. If you are on `master` when work starts, create a topic branch first, as described under Branches.
- Commit only the files you changed for the current task. Check `git status` and `git diff --staged` before each commit.
- Push only when the user asks, and only the branch you are working on. Never push to `master`.
- Never force-push `master` or `main`. Force-push your own topic branch only with `--force-with-lease`, and only after a rebase the user asked for.
- Never merge a pull request. Opening one is fine when the user asks; merging is the user's decision.
- Do not create, move or delete tags. Release tags such as `v1.0.0-rc.2` identify tested source snapshots and must not change.
- Stage explicit paths with `git add <path>`. Do not use `git add -A` or `git add .`, because other sessions may have uncommitted work in the same tree.
- Do not run `git reset --hard`, `git checkout -- .`, `git clean`, `git stash` or `git commit --no-verify` unless the user asks for that command.

### Branches

- `master` is the integration branch and must always pass CI. It is the base for every branch and the target of every pull request. Do not commit to it directly.
- Before you start a change, create a branch from an up-to-date `master`: `git switch master && git pull --ff-only && git switch -c <prefix>/<topic>`.
- Name branches `<prefix>/<topic>`, with the topic in short kebab case. Use `feat/` for new capability, `fix/` for bug fixes, `docs/` for docs only, `refactor/` for behaviour-preserving changes, `test/` for test-only changes and `chore/` for CI, tooling and dependencies. Examples: `fix/socket-umask-race`, `feat/postgres-store`.
- Keep one topic per branch. If you find an unrelated problem, mention it to the user instead of fixing it on the current branch.
- Keep history linear. To pick up new `master` commits, rebase your branch onto `master`; do not merge `master` into it. Ask before rebasing a branch that has already been pushed.
- Before you call a branch ready, run every command in the Commands section and make sure each passes. A pull request is merged only when CI is green.
- When several agents work at the same time, give each one its own worktree with `git worktree add ../borril-<topic> -b <prefix>/<topic> master` instead of switching branches in a shared checkout.
- Delete a branch locally and on the remote once its pull request is merged.

### Messages and CI

- Commit subjects are short, imperative and in sentence case, with no type prefix, for example `Preserve owner directory access during socket bind`. The branch prefix already records the type.
- Pull request titles follow the same style. The description says what changed, why, and which commands were run to verify it.
- CI runs on pushes to `master`, `main` and `harness`, and on pull requests.
- `.scratch/` is git-ignored. Use it for throwaway files.
