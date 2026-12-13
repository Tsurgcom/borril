# AGENTS.md

## Hard rules

- No implementation comments. Public SDK items get doc comments (see below).
- `borril-kernel` does no I/O: no `tokio`, `reqwest`, `rusqlite`, filesystem, clocks or randomness. Time arrives as `now_ms` in `KernelEvent`s; side effects leave as `Effect`s.
- Tool calls are persisted before they run, and every commit is fenced by the instance's CAS lease.
- `unsafe` and libc FFI live only in `borrild/src/sys.rs`.
- No `task_local!` or new process globals. Pass `&ActorContext` or explicit handles.
- The Python SDK is standard library only and targets Python 3.10.

## API documentation

- Python: docstrings on names exported from `borril/__init__.py` and their public methods, Google style (`Args:`, `Returns:`, `Raises:`).
- Rust: `///` on items exported from `borril-runtime` and on the `borril-providers` types embedders build directly. Use `# Errors` and `# Examples`. Doctests run in `cargo test`, so use `ScriptedProvider` and no network.
- The first line is what the item does, from the caller's side. IDEs show it alone.
- Docstrings on `@tool` functions and `///` on `JsonSchema` argument fields become the model-facing tool and parameter descriptions.

## Commands

The Cargo workspace is in `borril/`. From the repo root:

```sh
cargo fmt --all --manifest-path borril/Cargo.toml -- --check
cargo clippy --locked --workspace --all-targets --manifest-path borril/Cargo.toml -- -D warnings
cargo test --locked --workspace --manifest-path borril/Cargo.toml
cargo build --locked --bin borrild --manifest-path borril/Cargo.toml
ruff format --check borril/sdk/python && ruff check borril/sdk/python
PYTHONPATH=borril/sdk/python python3 -m unittest discover -s borril/sdk/python/tests -v
```

Single test: `cargo test --manifest-path borril/Cargo.toml -p borril-runtime --test runtime_e2e -- <name> --exact`.

- Python tests run `borril/target/debug/borrild`. Rebuild it after Rust changes.
- `mcp_stdio.rs` needs `python3` on `PATH`.
- Tests never call real model APIs. Use `ScriptedProvider` or `borril-eval`'s `RecordingProvider`.

## Architecture

`borril-kernel` → `borril-providers` → `borril-runtime` → `borrild`, `borril-eval`. The Python SDK talks only to `borrild`.

- **`borril-kernel`**: pure state machine, `step(&mut InstanceState, KernelEvent) -> Vec<Effect>`. All turn rules live here. Spec: `docs/borril/core-cycle.md`.
- **`borril-providers`**: `ModelProvider` trait, three SSE adapters, and `ModelCatalog`. Models are data in `data/models.default.json`.
- **`borril-runtime`**: Tokio actor per `InstanceId` in `actor.rs`, which feeds events to `step` and executes effects. Embedder API in `builder.rs` and `runtime.rs`. `SqliteStore` behind the `BorrilStore` trait.
- **`borrild`**: daemon over `--stdio` or a private Unix socket. Length-prefixed JSON-RPC in `wire.rs`, connections in `server.rs`, host callbacks in `bridge.rs`.
- **`borril-eval`**: deterministic replay and the `tests/regression_suite.rs` gate.

## Changes that span files

- **Wire protocol**: `borrild` (`wire.rs`, `server.rs`, `bridge.rs`), the Python SDK, and `docs/borril/protocol.md`. `PROTOCOL_VERSION` is defined in both `wire.rs` and `wire.py` and must match.
- **Store schema**: bump `SCHEMA_VERSION` in `store/sqlite.rs` with an upgrade step, and update `docs/borril/storage.md`.
- **Kernel event or effect**: `events.rs`, `step.rs`, `actor.rs`, plus an invariant test.
- **Docs**: keep the Active/Planned markers in `docs/borril/` accurate.

## Git

`master` is the trunk and holds all finished work. Keep it current by merging each branch as soon as its task is done, so the next task never starts from stale code.

- **Where to work.** `/home/tsurg/Work/borril` stays on `master` and is for reading only. Do every task in your own worktree:
  `git worktree add /home/tsurg/Work/worktrees/borril/<topic> -b <prefix>/<topic> master`
  Use the prefixes `feat/`, `fix/`, `docs/`, `refactor/`, `test/` and `chore/`. Never run `git switch` in a checkout another agent may be using: every agent in that checkout moves to the new branch.
- **Where to start.** Start from `master`. If the task needs work that isn't merged yet, start from that branch instead and merge the two in order. For a follow-up on the same work, keep committing on the current branch.
- **Committing.** Commit on your own at each working step. Stage explicit paths only. Before each commit, check that `git branch --show-current` is your branch.
- **Finishing.** When the task is done, rebase onto `master`, run every command in the Commands section, then fast-forward `master`:
  `git -C /home/tsurg/Work/borril merge --ff-only <prefix>/<topic>`
  Then remove your worktree and delete the branch. Merge only branches you created.
- **Off limits unless the user asks.** Pushing, force-pushing, tags, merging other agents' branches, `reset --hard`, `clean`, `stash` and `--no-verify`.
- **Messages.** Commit subjects are imperative and in sentence case, with no prefix.
- **Each worktree has its own `borril/target`.** Build `borrild` there before running the Python tests.

### Commits or branches you didn't make

1. Don't reset, revert, move or delete anything.
2. Run `git reflog -30`. It lists the checkouts and commits made in that checkout in order, so it shows who switched branches and when. Also run `git worktree list` and `git log --oneline --graph --all -20`.
3. Work out which branch each commit belongs on: the branch its author created, even if the commit landed elsewhere.
4. Report the reflog lines and your findings to the user. Repair only once the user agrees and the other agent has stopped, by cherry-picking onto a fresh branch from `master`.
