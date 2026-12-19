# AGENTS.md

## What Borril is

Borril is an agent harness that developers embed in their own applications. A host app registers its agents, typed tools and models in code. Borril then runs each agent's turns durably: state persists across restarts, idle agents hibernate to zero memory, and suspended turns resume where they stopped. It works with any model provider.

The core idea is to keep decisions apart from I/O. A pure, deterministic kernel decides every turn transition, and a thin async runtime carries out the effects. That makes the agent loop testable without mocks and safe to recover after a crash. Rust hosts embed the runtime directly. Other languages, starting with Python, talk to the `borrild` daemon over stdio or a local Unix socket.

The goal is a production harness for agent products: one persistent agent per user, a developer CLI, reliable restart recovery, per-workspace permissions, and measured fleet capacity. [`docs/design/`](docs/design/README.md) explains the design decisions, and [`docs/goals/`](docs/goals/) lists what still needs to be done.

```
crates/       Rust workspace (11 members below)
sdk/python/   Python SDK (uv project, standard library only, Python >= 3.10)
docs/         Design decisions (docs/design/) and goals (docs/goals/)
deploy/       systemd unit, container image and compose example
scripts/      install.sh and uninstall.sh
examples/     Wasm plugin example (a workspace member)
```

Workspace members: `crates/borril-kernel`, `crates/borril-providers`, `crates/borril-runtime`, `crates/borril-plugins`, `crates/borril-plugins/tests/fixtures/probe`, `crates/borril-plugin-guest`, `crates/borrild`, `crates/borril-agent`, `crates/borril-cli`, `crates/borril-eval`, and `examples/wasm-plugins/unit-convert`.

## Hard rules

- No implementation comments. Public SDK items get doc comments (see below). The only approved implementation comments are the two exception notes in `crates/borril-plugin-guest/src/lib.rs` that record owner approval for its unsafe ABI declarations.
- `borril-kernel` does no I/O: no `tokio`, `reqwest`, `rusqlite`, filesystem, clocks or randomness. Time arrives as `now_ms` in `KernelEvent`s; side effects leave as `Effect`s. `uuid` is used only for deterministic v5 IDs.
- Tool calls are persisted before they run, and every commit is fenced by the instance's CAS lease.
- `unsafe` and libc FFI live only in `crates/borrild/src/sys.rs`, except the owner-approved `unsafe extern "C"` host import declarations and `#[unsafe(no_mangle)]` exports in `crates/borril-plugin-guest/src/lib.rs`. Do not add `unsafe` anywhere else.
- Pass `&ActorContext` or explicit handles; do not add new `task_local!` or ambient process state. Existing exceptions: the `NEXT_PROXY_TOKEN` and `NEXT_REGISTRATION` atomic counters in `crates/borril-runtime/src/subagent.rs`, the `UMASK_LOCK` mutex in `crates/borrild/src/sys.rs`, the process-wide `SHARED_BUILTIN_CATALOG` `OnceLock` in `crates/borril-providers/src/catalog.rs`, and in `crates/borril-plugin-guest/src/lib.rs` the `thread_local!` guest ABI buffers and panic slot and the function-local `INSTALL` `Once` panic-hook guard (single-threaded wasm guest).
- The Python SDK is standard library only and targets Python 3.10 (also checked by mypy with `python_version = "3.10"`).
- Licensing: the repository is PolyForm Shield 1.0.0 (root `LICENSE`), except the MIT parts with their own `LICENSE`: `sdk/python`, `crates/borril-plugin-guest`, `examples` and the probe fixture. Do not copy code from Shield parts into MIT parts, and keep the MIT parts free of dependencies on Shield crates.

## API documentation

- Python: docstrings on names exported from `sdk/python/borril/__init__.py` and their public methods, Google style (`Args:`, `Returns:`, `Raises:`). Docstrings are developer-facing.
- Rust: `///` on items exported from `borril-runtime` and on the `borril-providers` types embedders build directly. Use `# Errors` and `# Examples`. Doctests run in `cargo test`, so use `ScriptedProvider` and no network.
- The first line is what the item does, from the caller's side. IDEs show it alone.
- Docstrings on `@tool` functions and `///` on `JsonSchema` argument fields become the model-facing tool and parameter descriptions.

## Commands

Build incrementally only: compute is limited. Do not run workspace-wide builds, `cargo clippy`, or the full test suite for an ordinary edit, and never run builds in parallel or in the background. Check only the crate or single test target you changed; in a fresh worktree, skip builds unless the change requires one. Run the full list below only before a commit, push or release, or when the user asks.

From the repository root (what CI runs):

```sh
cargo fmt --all -- --check
cargo clippy --locked --workspace --all-targets -- -D warnings
cargo clippy --locked --workspace --all-targets --features borril-runtime/postgres,borrild/postgres -- -D warnings
cargo build --locked --target wasm32-unknown-unknown -p borril-plugin-guest -p unit-convert -p borril-plugin-probe
cargo test --locked --workspace
cargo build --locked --bin borrild --bin borril
uv run --locked --project sdk/python ruff format --check sdk/python
uv run --locked --project sdk/python ruff check sdk/python
uv run --locked --project sdk/python mypy --config-file sdk/python/pyproject.toml sdk/python/borril sdk/python/examples
uv run --locked --project sdk/python python -m unittest discover -s sdk/python/tests -v
./.github/scripts/check-versions.sh
uvx --from shellcheck-py==0.12.0.1 shellcheck -s sh scripts/install.sh scripts/uninstall.sh
uvx --from shellcheck-py==0.12.0.1 shellcheck .github/scripts/*.sh
```

- Python tests run `target/debug/borrild` and `target/debug/borril`, so rebuild both after Rust changes. CI sets `BORRIL_REQUIRE_NATIVE_CLI=1` (without it, tests needing `borril` skip; with it they fail). CI runs the suite on Python 3.12 and 3.10; the 3.10 command is `uv run --locked --isolated --python 3.10 --project sdk/python python -m unittest discover -s sdk/python/tests -v`.
- Default builds leave out the `postgres` feature, so the second clippy line is what compiles `PostgresStore`. Both `borril-runtime/postgres` and `borrild/postgres` are enabled there; `borril-cli/postgres` forwards to `borrild/postgres`. A new `BorrilStore` method needs a Postgres implementation too.
- Postgres tests skip unless `BORRIL_TEST_POSTGRES_URL` points at a database in which tests may create schemas: `BORRIL_TEST_POSTGRES_URL=postgres://… cargo test --locked -p borril-runtime -p borrild --features borril-runtime/postgres,borrild/postgres`. Each test uses its own schema and drops it. CI runs this command against a temporary PostgreSQL container.
- `mcp_stdio.rs` needs `python3` on `PATH`.
- Tests never call real model APIs. Use `ScriptedProvider` or `borril-eval`'s `RecordingProvider`.
- The WebAssembly plugin crates build for `wasm32-unknown-unknown`; CI adds that Rust target and runs the build line above. `.github/scripts/check-versions.sh` checks the shared version and wire constants that appear on both sides. CI also verifies the systemd unit and compose files, and builds the container image.

Single test: `cargo test -p borril-runtime --test it -- runtime_e2e::<name> --exact`.

Only `borril-kernel`, `borril-runtime`, `borril-plugins`, `borril-agent` and `borrild` keep their integration tests as modules of one binary, `tests/it/main.rs`; add a new file there as a module, not as a new `tests/*.rs` binary. The separate test binaries are `crates/borril-cli/tests/agents.rs`, `crates/borril-providers/tests/providers_http_e2e.rs`, `crates/borril-eval/tests/regression_suite.rs` and `crates/borril-runtime/tests/postgres_writes.rs`. `postgres_writes.rs` stays separate because it measures server-wide WAL and must not share a process with other Postgres tests.

## Architecture

Dependency direction: `borril-kernel` is at the base; `borril-providers` and `borril-runtime` build on the kernel; `borril-plugins`, `borril-agent`, `borrild` and `borril-cli` build on the runtime, with the CLI hosting the agent; `borril-eval` sits on the runtime. `borril-plugin-guest` is standalone (only `schemars`, `serde` and `serde_json`) and implements the guest side of the Wasm ABI for guest plugins, the example and the probe fixture. The Python SDK talks only to `borrild`, or to the daemon linked into `borril`.

- **`borril-kernel`**: pure synchronous state machine, `step(&mut InstanceState, KernelEvent) -> Vec<Effect>`. All turn rules, dialogs, permissions, secrets, shell policy, budget and frame projection live here.
- **`borril-providers`**: `ModelProvider` trait, `ScriptedProvider`, three streaming adapters (Anthropic, OpenAI-compatible chat, OpenAI responses), `SearchBackend`, pricing and `ModelCatalog`. Models are data in `crates/borril-providers/data/models.default.json`.
- **`borril-runtime`**: Tokio actor per `InstanceId` in `actor.rs`, which feeds events to `step` and executes effects, with a subagent loop; embedder API in `builder.rs` and `runtime.rs`, shared data/config path helpers in `paths.rs`. `SqliteStore` and feature-gated `PostgresStore` sit behind the `BorrilStore` trait; the conformance suite is behind the `conformance` feature. `otel` is feature-gated too.
- **`borril-plugins`**: built-in plugins — `coding` (host project tools and checkpoints), `python` (Monty interpreter), `sandbox` (bubblewrap workspace), `web` (`web_fetch`), and `wasm` (default feature, wasmi plugin loader). Shared helpers cover bubblewrap probing, file tools, atomic files and process output (`bwrap.rs`, `filetools.rs`, `fsutil.rs`, `output.rs`, `process.rs`, `blocking.rs`). The `probe` fixture crate and `examples/wasm-plugins/unit-convert` are workspace members; checked-in wasm test fixtures live under `crates/borril-plugins/tests/fixtures/`.
- **`borril-plugin-guest`**: the guest ABI crate for Rust WebAssembly plugins (`export!`, `PluginDef`, logging and clock imports). It holds the single source of the Wasm ABI constants and the approved unsafe ABI declarations and guest `thread_local!` exceptions.
- **`borril-agent`**: the `borril agent` coding agent's definition — prompt, enabled plugins and built-in tools, permission defaults, settings, extensions (commands, skills, hooks). It depends on `borril-runtime`, `borril-plugins` and `borril-kernel`.
- **`borrild`**: daemon over `--stdio` or a private Unix socket. Length-prefixed JSON-RPC and version negotiation in `wire.rs`, the method/notification contract and protocol floors in `methods.rs`, connection handling in `server.rs`, host callbacks in `bridge.rs`, attach sockets in `attach.rs`, launch/config parsing in `launch.rs`, `AgentEvent` wire classification in `agent_wire.rs`, WebAssembly loading in `wasm.rs`, store selection in `db.rs`. `sys.rs` holds the crate's `unsafe` libc/FFI code.
- **`borril-cli`**: the `borril` binary. Argument parsing and commands in `cli.rs`/`main.rs`, terminal chat in `ui.rs` (with pure pieces in `screen.rs`, `terminal.rs`, `editor.rs`, `theme.rs`, `dialog.rs`, `markdown.rs`, `highlight.rs`, `diff.rs`, `transcript.rs`, `status.rs`, `mention.rs`, `sanitize.rs`), the Python child and `attach` pipes in `host.rs`, attach client in `link.rs`, agent lookup/store in `agent_file.rs`/`agents.rs`/`identity.rs`, JSONL output in `jsonl.rs`. Its Python half is `sdk/python/borril/_clihost.py`.
- **`borril-eval`**: deterministic replay evaluation harness and regression gate (`tests/regression_suite.rs`, `examples/scale_sweep.rs`), with `RecordingProvider`, grading and wire prefix checks.

## Changes that span files

- **Wire protocol**: `borrild` (`wire.rs`, `methods.rs`, `server.rs`, `bridge.rs`, `agent_wire.rs`), and the Python SDK (`sdk/python/borril/wire.py`, `client.py`, `events.py`). `methods.rs` owns the `METHODS` and `NOTIFICATIONS` tables, role ACLs and notification protocol floors; `wire.rs` owns `PROTOCOL_VERSION`, `MIN_PROTOCOL_VERSION`, `MAX_FRAME_BYTES`, error codes and frame timeout constants, duplicated in `sdk/python/borril/wire.py` where the SDK needs them. `.github/scripts/check-versions.sh` checks the shared version and duplicated wire, handshake, hook, dialog, builtin-tool and notification constants; extend it when you add another shared value.
- **Store schema**: bump the single shared `SCHEMA_VERSION` in `crates/borril-runtime/src/store/shared.rs`; add the version description to `SCHEMA_STEPS` in `crates/borril-runtime/src/store/upgrade.rs`; add the migration to `migrate` in `crates/borril-runtime/src/store/sqlite.rs` and to `migrate` in `crates/borril-runtime/src/store/postgres/schema.rs`. Shared rewrites of stored JSON (such as the schema-19 taint removal) live in `store/upgrade.rs` and are called by both backends. Before the bump, commit fixtures of the version it replaces under `crates/borril-runtime/tests/fixtures/schema/` (`vN.sqlite.sql`, `vN.postgres.sql`); the guard test in `tests/it/schema_upgrades.rs` explains how to generate them. Stored JSON goldens under `crates/borril-runtime/tests/fixtures/stored_json/` (currently `v16/`) pin blobs written by the old build so serde defaults keep reading them. Pass the upgrade suite against SQLite and Postgres.
- **Kernel event or effect**: `events.rs`, `step.rs`, runtime `actor.rs`/`subagent.rs`, plus an invariant test.
- **`AgentEvent` variant**: a new or changed variant is classified in `borrild/src/agent_wire.rs`, which decides what wire clients see, and changes the goldens in `crates/borrild/tests/fixtures/agent_event_wire.json` and `crates/borrild/tests/fixtures/dialogs_wire.json`, plus the prompt snapshots under `crates/borril-runtime/tests/it/prompt_snapshots`, `crates/borril-plugins/tests/it/prompt_snapshots` and `crates/borril-agent/tests/it/prompt_snapshots`. Rerun the owning tests with `BORRIL_BLESS=1` and review the diff, then update the Python SDK and the CLI.
- **WebAssembly ABI**: `crates/borril-plugin-guest/src/lib.rs` is the single source of the ABI version, imports/exports and manifest constants; `crates/borril-plugins/src/wasm.rs` re-exports them and implements the loader, and `crates/borrild/src/wasm.rs` consumes them. Keep the crate READMEs in step and regenerate the checked-in fixtures in `crates/borril-plugins/tests/fixtures/` when the guest ABI, example or probe changes.
- **Docs**: `docs/` records goals and the reasons behind decisions, never current behaviour or status. When you change a decision, update its entry under `docs/design/` (one topic file, template `## Title`, `**Decision**`, `**Why**`, `**Consequences**`, `**Code**` links). Exact defaults, flags and tables belong in code; link to them instead of copying values. When you reach a goal, delete its file in `docs/goals/`.

## Git

`master` is the trunk on `origin` and holds finished work. The main checkout may sit on another branch (for example `dev`); call the branch it is on the base branch. For ordinary edits, work directly in the repository root on the base branch and leave the changes uncommitted for the user to inspect. Do not create a worktree, commit, push or open a pull request for every message.

- **Default workflow.** Edit the repository root directly. Run the checks relevant to what you touched while working; run the full Commands list only before a commit, push or release, or when the user asks.
- **When to use a worktree.** Isolate a task with a sibling worktree such as `git worktree add ../worktrees/borril/<topic> -b <prefix>/<topic> <base>` only when it is useful: the task is large or risky, the user asks for a branch or worktree, the main checkout is busy with someone else's work, or the task depends on an unmerged branch. Use the prefixes `feat/`, `fix/`, `docs/`, `refactor/`, `test/` and `chore/`. Never run `git switch` in a checkout another agent may be using.
- **On the main checkout.** Do not switch branches there. Do not overwrite or stash another agent's uncommitted changes. If a pull conflicts with local work, ask before stashing; then pull and pop.
- **Committing.** Commit only when the user asks, or when finishing work they asked you to commit. Stage explicit paths only. Before each commit, check `git branch --show-current`. Commit subjects are imperative and in sentence case, with no prefix.
- **Finishing a worktree branch.** Rebase onto the base branch, run the relevant checks, then fast-forward the base branch from the main checkout with `git merge --ff-only <prefix>/<topic>`, and remove the worktree and branch. Merge only branches you created. If the work was done directly on the base branch, there is nothing to merge.
- **Off limits unless the user asks.** Pushing, force-pushing, tags, pull requests, merging other agents' branches, `reset --hard`, `clean`, `stash` and `--no-verify`.
- **Each worktree has its own `target`.** Build `borrild` there before running the Python tests.

### Commits or branches you didn't make

1. Don't reset, revert, move or delete anything.
2. Run `git reflog -30`. It lists the checkouts and commits made in that checkout in order, so it shows who switched branches and when. Also run `git worktree list` and `git log --oneline --graph --all -20`.
3. Work out which branch each commit belongs on: the branch its author created, even if the commit landed elsewhere.
4. Report the reflog lines and your findings to the user. Repair only once the user agrees and the other agent has stopped, by cherry-picking onto a fresh branch from the base branch.
