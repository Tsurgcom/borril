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

- Work on a branch named `<prefix>/<topic>` (`feat/`, `fix/`, `docs/`, `refactor/`, `test/`, `chore/`) from up-to-date `master`. Never commit to `master`.
- Commit on your own at each working step. Stage explicit paths only.
- Push only when asked. Never merge PRs, force-push `master`, or touch tags.
- Rebase onto `master` and don't merge it in. Ask before rebasing a pushed branch.
- No `reset --hard`, `clean`, `stash` or `--no-verify` unless asked.
- Commit subjects are imperative, sentence case, no prefix.

## Parallel agents

Several agents work in this repository at once. A checkout has one `HEAD`, so `git switch` in a shared checkout moves every agent in it to the new branch, and their next commits land there.

- Never switch branches in `/home/tsurg/Work/borril`. Start each task in your own worktree and do all work there:
  `git worktree add ../borril-<topic> -b <prefix>/<topic> master`
- Each worktree has its own `borril/target`. Build `borrild` there before running the Python tests.
- Before each commit, check that `git branch --show-current` is the branch you created. If it isn't, stop and investigate.
- Remove your worktree with `git worktree remove ../borril-<topic>` once its branch is merged or abandoned.

If you find commits, files or a branch you did not create:

1. Don't reset, revert, move or delete anything.
2. Read the shared history: `git reflog -30` lists every checkout and commit in this checkout in order, so it shows who switched branches and when. Then run `git worktree list` and `git log --oneline --graph --all -20`.
3. Find out which commits each branch should hold. A commit belongs to the branch its author created, even if it landed on another one.
4. Report this to the user: the reflog lines, the commits involved and the branch each belongs on. Repair it only once the user agrees and the other agent has stopped. To repair, cherry-pick onto a fresh branch from `master`.
