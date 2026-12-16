# AGENTS.md

## What Borril is

Borril is an agent harness that developers embed in their own applications. A host app registers its agents, typed tools and models in code. Borril then runs each agent's turns durably: state persists across restarts, idle agents hibernate to zero memory, and suspended turns resume where they stopped. It works with any model provider.

The core idea is to keep decisions apart from I/O. A pure, deterministic kernel decides every turn transition, and a thin async runtime carries out the effects. That makes the agent loop testable without mocks and safe to recover after a crash. Rust hosts embed the runtime directly. Other languages, starting with Python, talk to the `borrild` daemon over stdio or a local Unix socket.

The goal is a production harness for agent products: one persistent agent per user, a developer CLI, reliable restart recovery, per-workspace permissions, and measured fleet capacity. `docs/design.md` explains the design decisions, and `docs/goals/` lists what still needs to be done.

```
crates/       Rust workspace: kernel, providers, runtime, borrild daemon, borril CLI, eval
sdk/python/   Python SDK (uv project)
docs/         Design decisions and goals
```

## Hard rules

- No implementation comments. Public SDK items get doc comments (see below).
- `borril-kernel` does no I/O: no `tokio`, `reqwest`, `rusqlite`, filesystem, clocks or randomness. Time arrives as `now_ms` in `KernelEvent`s; side effects leave as `Effect`s.
- Tool calls are persisted before they run, and every commit is fenced by the instance's CAS lease.
- `unsafe` and libc FFI live only in `borrild/src/sys.rs`.
- No `task_local!` or new process globals. Pass `&ActorContext` or explicit handles.
- The Python SDK is standard library only and targets Python 3.10.

## API documentation

- Python: docstrings on names exported from `sdk/python/borril/__init__.py` and their public methods, Google style (`Args:`, `Returns:`, `Raises:`).
- Rust: `///` on items exported from `borril-runtime` and on the `borril-providers` types embedders build directly. Use `# Errors` and `# Examples`. Doctests run in `cargo test`, so use `ScriptedProvider` and no network.
- The first line is what the item does, from the caller's side. IDEs show it alone.
- Docstrings on `@tool` functions and `///` on `JsonSchema` argument fields become the model-facing tool and parameter descriptions.

## Commands

From the repository root:

```sh
cargo fmt --all -- --check
cargo clippy --locked --workspace --all-targets -- -D warnings
cargo clippy --locked --workspace --all-targets --features borril-runtime/postgres,borrild/postgres -- -D warnings
cargo test --locked --workspace
cargo build --locked --bin borrild --bin borril
uv run --locked --project sdk/python ruff format --check sdk/python
uv run --locked --project sdk/python ruff check sdk/python
uv run --locked --project sdk/python python -m unittest discover -s sdk/python/tests -v
```

Single test: `cargo test -p borril-runtime --test it -- runtime_e2e::<name> --exact`. Each crate's integration tests are modules of one binary, `tests/it/main.rs`; add a new file there as a module, not as a new `tests/*.rs` binary. `borril-runtime/tests/postgres_writes.rs` stays separate because it measures server-wide WAL and must not share a process with other Postgres tests.

- Python tests run `target/debug/borrild` and `target/debug/borril`. Rebuild both after Rust changes. Without `borril` the native CLI tests skip; set `BORRIL_REQUIRE_NATIVE_CLI=1` to make that a failure.
- Default builds leave out the `postgres` feature, so the second clippy line is what compiles `PostgresStore`. A new `BorrilStore` method needs a Postgres implementation too.
- Postgres tests skip unless `BORRIL_TEST_POSTGRES_URL` points at a database the tests may create schemas in: `BORRIL_TEST_POSTGRES_URL=postgres://… cargo test --locked -p borril-runtime -p borrild --features borril-runtime/postgres,borrild/postgres`. Each test uses its own schema and drops it.
- `mcp_stdio.rs` needs `python3` on `PATH`.
- Tests never call real model APIs. Use `ScriptedProvider` or `borril-eval`'s `RecordingProvider`.

## Architecture

`borril-kernel` → `borril-providers` → `borril-runtime` → `borrild` → `borril-cli`; `borril-eval` sits on the runtime. The Python SDK talks only to `borrild`, or to the daemon linked into `borril`.

- **`borril-kernel`**: pure state machine, `step(&mut InstanceState, KernelEvent) -> Vec<Effect>`. All turn rules live here.
- **`borril-providers`**: `ModelProvider` trait, three SSE adapters, and `ModelCatalog`. Models are data in `data/models.default.json`.
- **`borril-runtime`**: Tokio actor per `InstanceId` in `actor.rs`, which feeds events to `step` and executes effects. Embedder API in `builder.rs` and `runtime.rs`. `SqliteStore` behind the `BorrilStore` trait.
- **`borrild`**: daemon over `--stdio` or a private Unix socket. Length-prefixed JSON-RPC in `wire.rs`, connections in `server.rs`, host callbacks in `bridge.rs`.
- **`borril-cli`**: the `borril` binary. Terminal chat in `ui.rs` (editor, screen and status are pure and unit-tested), the Python child and `attach` pipes in `host.rs`. Its Python half is `sdk/python/borril/_clihost.py`.
- **`borril-eval`**: deterministic replay and the `tests/regression_suite.rs` gate.

## Changes that span files

- **Wire protocol**: `borrild` (`wire.rs`, `server.rs`, `bridge.rs`), and the Python SDK. `PROTOCOL_VERSION` is defined in both `wire.rs` and `wire.py` and must match.
- **Store schema**: bump `SCHEMA_VERSION` in `store/sqlite.rs` with an upgrade step in both stores, and describe it in `store/upgrade.rs`. Before the bump, commit fixtures of the version it replaces in `crates/borril-runtime/tests/fixtures/` (the guard test in `tests/it/schema_upgrades.rs` says how to generate them), and pass that suite against SQLite and Postgres.
- **Kernel event or effect**: `events.rs`, `step.rs`, `actor.rs`, plus an invariant test.
- **`AgentEvent` variant**: a new or changed variant is classified in `borrild/src/agent_wire.rs`, which decides what wire clients see, and changes the goldens in `crates/borrild/tests/fixtures/agent_event_wire.json` (rerun its test with `BORRIL_BLESS=1`), the Python SDK and the CLI.
- **Docs**: `docs/` records goals and the reasons behind decisions, never current behaviour or status. When you change a decision, update its entry in `docs/design.md`. When you reach a goal, delete its file in `docs/goals/`.

## Git

`master` is the trunk and holds finished work. For ordinary edits, work directly in
the repository root on `master` and leave the changes uncommitted for the user to
inspect. Do not create a worktree, commit, push or open a pull request for every message.

- **Default workflow.** Edit the repository root directly. Run the checks relevant to
  what you touched while working; run the full Commands list only before a commit, push or
  release, or when the user asks.
- **When to use a worktree.** Isolate a task with a sibling worktree such as
  `git worktree add ../worktrees/borril/<topic> -b <prefix>/<topic> master`
  only when it is useful: the task is large or risky, the user asks for a branch or
  worktree, the main checkout is busy with someone else's work, or the task depends on an
  unmerged branch. Use the prefixes `feat/`, `fix/`, `docs/`, `refactor/`, `test/` and
  `chore/`. Never run `git switch` in a checkout another agent may be using.
- **On the main checkout.** Do not switch branches there. Do not overwrite or stash another
  agent's uncommitted changes. If a pull conflicts with local work, ask before stashing;
  then pull and pop.
- **Committing.** Commit only when the user asks, or when finishing work they asked you to
  commit. Stage explicit paths only. Before each commit, check
  `git branch --show-current`. Commit subjects are imperative and in sentence case, with no
  prefix.
- **Finishing a worktree branch.** Rebase onto `master`, run the relevant checks, then
  fast-forward `master` from the main checkout with
  `git merge --ff-only <prefix>/<topic>`, and remove the worktree and branch. Merge only
  branches you created. If the work was done directly on `master`, there is nothing to
  merge.
- **Off limits unless the user asks.** Pushing, force-pushing, tags, pull requests, merging
  other agents' branches, `reset --hard`, `clean`, `stash` and `--no-verify`.
- **Each worktree has its own `target`.** Build `borrild` there before running the Python
  tests.

### Commits or branches you didn't make

1. Don't reset, revert, move or delete anything.
2. Run `git reflog -30`. It lists the checkouts and commits made in that checkout in order, so it shows who switched branches and when. Also run `git worktree list` and `git log --oneline --graph --all -20`.
3. Work out which branch each commit belongs on: the branch its author created, even if the commit landed elsewhere.
4. Report the reflog lines and your findings to the user. Repair only once the user agrees and the other agent has stopped, by cherry-picking onto a fresh branch from `master`.
