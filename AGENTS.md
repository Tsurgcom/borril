# AGENTS.md

## What Borril is

Borril is an agent harness that developers embed in their own applications. A host app registers its agents, typed tools and models in code. Borril then runs each agent's turns durably: state persists across restarts, idle agents hibernate to zero memory, and suspended turns resume where they stopped. It works with any model provider.

The core idea is to keep decisions apart from I/O. A pure, deterministic kernel decides every turn transition, and a thin async runtime carries out the effects. That makes the agent loop testable without mocks and safe to recover after a crash. Rust hosts embed the runtime directly. Other languages, with SDKs for Python and TypeScript, talk to the `borrild` daemon over stdio or a local Unix socket.

The goal is a production harness for agent products: one persistent agent per user, a developer CLI, reliable restart recovery, per-workspace permissions, and measured fleet capacity. [`docs/design/`](docs/design/README.md) explains the design decisions, and [`docs/goals/`](docs/goals/) lists what still needs to be done.

```
crates/          Rust workspace (members listed in Cargo.toml)
sdk/python/      Python SDK (uv project, standard library only, Python >= 3.10)
sdk/typescript/  TypeScript SDK (npm project, ES modules, no runtime dependencies, Node.js >= 22.18)
website/         borril.com and the user documentation (Fumadocs, Bun); has its own AGENTS.md
skills/          The `borril` agent skill for developers integrating Borril, served by the site
provider-soup/   Separate local program that serves many model providers through one API; its own Cargo workspace
docs/            Design decisions (docs/design/) and goals (docs/goals/)
deploy/          systemd unit, container image and compose example
scripts/         install.sh, uninstall.sh and maintenance scripts
examples/        Wasm plugin example (a workspace member)
```

`borril-kernel` is at the base. `borril-providers` and `borril-runtime` build on it; `borril-plugins`, `borril-agent`, `borrild`, `borril-cli` and `borril-eval` build on the runtime. `borril-plugin-guest` is standalone and implements the guest side of the Wasm plugin ABI. `provider-soup` is a separate program with its own `Cargo.toml` and `Cargo.lock`: Borril runs it and calls its HTTP API, and neither depends on the other's crates. It is published as [Tsurgcom/provider-soup](https://github.com/Tsurgcom/provider-soup), a copy of this folder made with `git subtree split --prefix=provider-soup`: change it here, never there. Read [`provider-soup/DEVELOPING.md`](provider-soup/DEVELOPING.md) before changing it. The Python and TypeScript SDKs talk only to `borrild`, or to the daemon linked into `borril`; the CLI's halves in them are `sdk/python/borril/_clihost.py` and `sdk/typescript/src/clihost.ts`.

## Hard rules

- No implementation comments. Public SDK items get doc comments (see API documentation). The only approved implementation comments are the exception notes in `crates/borril-plugin-guest/src/lib.rs` that record owner approval for its unsafe ABI declarations.
- `borril-kernel` does no I/O: no `tokio`, `reqwest`, `rusqlite`, filesystem, clocks or randomness. Time arrives as `now_ms` in `KernelEvent`s; side effects leave as `Effect`s. `uuid` is used only for deterministic v5 IDs.
- Tool calls are persisted before they run, and every commit is fenced by the instance's CAS lease.
- `unsafe` and libc FFI live only in `crates/borrild/src/sys.rs`, except the owner-approved `unsafe extern "C"` host import declarations and `#[unsafe(no_mangle)]` exports in `crates/borril-plugin-guest/src/lib.rs`. Do not add `unsafe` anywhere else.
- Pass `&ActorContext` or explicit handles; do not add new `task_local!` or ambient process state. Existing exceptions: the `NEXT_PROXY_TOKEN` and `NEXT_REGISTRATION` atomic counters in `crates/borril-runtime/src/subagent.rs`, the `UMASK_LOCK` mutex in `crates/borrild/src/sys.rs`, the process-wide `SHARED_BUILTIN_CATALOG` `OnceLock` in `crates/borril-providers/src/catalog.rs`, and in `crates/borril-plugin-guest/src/lib.rs` the `thread_local!` guest ABI buffers and panic slot and the function-local `INSTALL` `Once` panic-hook guard (single-threaded wasm guest).
- The Python SDK is standard library only and targets Python 3.10 (also checked by mypy with `python_version = "3.10"`).
- The TypeScript SDK has no runtime dependencies, only `node:` modules, and runs on Node.js 22.18. Its source runs under type stripping: erasable syntax only (no enums, namespaces or parameter properties) and `.ts` in relative imports. No `any`: use `unknown` and narrow.
- The TypeScript SDK covers the whole public Python API. A difference needs an entry with its reason in `sdk/typescript/scripts/parity-exceptions.json`.
- Tests never call real model APIs. Use `ScriptedProvider` or `borril-eval`'s `RecordingProvider`.
- Licensing: the entire repository is MIT licensed.

## Workflow

1. **Work on `master` in the repository root**, unless a worktree is warranted (see Git).
2. **Read before you change.** Read the `docs/design/` entry for the subsystem you are touching and the code around the change. If a goal in `docs/goals/` covers the task, follow it.
3. **Edit single files with your edit tools.** Do not change one file from the shell (`sed -i`, `perl -pi`, heredocs, scripts that open and write files). A script is fine for the same change across many files: review the whole diff afterwards. Output generated by the project's own tooling, such as `BORRIL_BLESS=1` goldens and schema fixtures, is also fine.
4. **Remove dead code you find.** A config field nothing reads, an enum variant nothing produces, a column nothing writes, a docstring saying "reserved": delete it in the same task, with its schema migration and its side in both SDKs. Do not just report it. Ask first only when embedders outside the repository could plausibly use it and removing it would silently change behaviour.
5. **Update everything the change spans** (see below), including the user docs for anything users can see.
6. **Check what you touched**, and nothing more (see below).

## Command output

Everything a command prints stays in your context for the rest of the session, so print only what you need.

- **Find, then read.** Locate the lines with `grep -n`, then read that range. Don't `cat` a whole source file, log or lockfile.
- **Cap what you can't predict.** End searches, logs and listings with `head` or `tail`, and cut long lines with `cut -c1-200`. Start a diff with `git diff --stat`, then open the files that matter.
- **Send builds and tests to a file** outside the repository, then print the exit code, the totals and the failures. Take the exit code from the command itself: after a pipe, `$?` is that of `head` or `tail`, which hides a failure.
- **Ask APIs for fields**, not whole replies: `gh ... --json name,conclusion --jq ...`.
- **Don't cut a failure short.** Read the whole error and its context, and never report a result from output you truncated.

## Checking a change

Memory is limited. Limit build concurrency (for example `CARGO_BUILD_JOBS=2` or `cargo ... -j 2`) and avoid running multiple heavy `cargo` builds at once so RAM stays bounded. Build incrementally when only one crate or test target changed. `cargo fmt --all` and the ruff commands are cheap; run them anytime.

| You changed | Run |
| --- | --- |
| A Rust crate | `cargo test --locked -p <crate>`, or one test: `cargo test -p <crate> --test it -- <module>::<name> --exact` |
| `BorrilStore` or anything behind the `postgres` feature | `cargo check --locked -p borril-runtime -p borrild --features borril-runtime/postgres,borrild/postgres`, plus the Postgres tests below if you have a database |
| A constant shared between Rust and the SDKs, or the version | `./.github/scripts/check-versions.sh` |
| `provider-soup/` | in that folder: `cargo fmt --check`, `cargo clippy --locked --all-targets -- -D warnings` and `cargo test --locked`; after a change to its HTTP API or `status --json` also `sdk/python/tests/test_cli_soup.py` |
| The Python SDK | rebuild `cargo build --locked --bin borrild --bin borril` if Rust changed, then the four `uv run` lines from the CI list; after a public change also `node sdk/typescript/scripts/check-parity.ts` |
| The TypeScript SDK | rebuild the two binaries as above if Rust changed, then the `sdk/typescript` lines from the CI list; one test file: `node --test tests/<module>.test.ts` |
| The Wasm guest ABI, example or probe | the `wasm32-unknown-unknown` build line from the CI list, then regenerate the fixtures in `crates/borril-plugins/tests/fixtures/` |
| `website/` | `bun run types:check` and `bun run lint` in `website/` |
| A shell script | the matching `shellcheck` line from the CI list |
| A workflow | the `actionlint` line from the CI list |

- **Goldens and snapshots.** Rerun the owning test with `BORRIL_BLESS=1`, then review the diff before keeping it.
- **Where tests go.** `borril-kernel`, `borril-runtime`, `borril-plugins`, `borril-agent` and `borrild` keep their integration tests as modules of one binary, `tests/it/main.rs`: add a new file there as a module, not a new `tests/*.rs` binary. The only separate binaries are `crates/borril-cli/tests/agents.rs`, `crates/borril-providers/tests/providers_http_e2e.rs`, `crates/borril-eval/tests/regression_suite.rs` and `crates/borril-runtime/tests/postgres_writes.rs` (which measures server-wide WAL and must not share a process with other Postgres tests).
- **Python tests** run `target/debug/borrild` and `target/debug/borril`. Without `BORRIL_REQUIRE_NATIVE_CLI=1` the tests needing `borril` skip; CI sets it, so they fail there. CI runs the suite on Python 3.12 and 3.10: `uv run --locked --isolated --python 3.10 --project sdk/python python -m unittest discover -s sdk/python/tests -v`. Locally, `uv run --locked --project sdk/python python sdk/python/tests/run_parallel.py` runs the same tests one per process across cores, about ten times faster.
- **TypeScript tests** run the same two binaries from `target/debug`, and the parity check needs `python3` on `PATH`. CI runs the suite on Node.js 24 and 22.18, which cannot parse `await using`.
- **Postgres tests** skip unless `BORRIL_TEST_POSTGRES_URL` points at a database where tests may create schemas: `BORRIL_TEST_POSTGRES_URL=postgres://… cargo test --locked -p borril-runtime -p borrild --features borril-runtime/postgres,borrild/postgres`.
- `mcp_stdio.rs` needs `python3` on `PATH`.

### Before a commit, push or release

Run the full list CI runs, from the repository root, only at these points or when the user asks:

```sh
cargo fmt --all -- --check
cargo clippy --locked --workspace --all-targets -- -D warnings
cargo clippy --locked --workspace --all-targets --features borril-runtime/postgres,borrild/postgres -- -D warnings
cargo build --locked --target wasm32-unknown-unknown -p borril-plugin-guest -p unit-convert -p borril-plugin-probe
cargo test --locked --workspace
cargo build --locked --bin borrild --bin borril
(cd provider-soup && cargo fmt --check && cargo clippy --locked --all-targets -- -D warnings && cargo test --locked)
uv run --locked --project sdk/python ruff format --check sdk/python
uv run --locked --project sdk/python ruff check sdk/python
uv run --locked --project sdk/python mypy --config-file sdk/python/pyproject.toml sdk/python/borril sdk/python/examples
uv run --locked --project sdk/python python -m unittest discover -s sdk/python/tests -v
(cd sdk/typescript && npm ci --no-audit --no-fund)
(cd sdk/typescript && npm run check)
(cd sdk/typescript && npm run lint)
(cd sdk/typescript && npm run build)
(cd sdk/typescript && node scripts/check-parity.ts)
(cd sdk/typescript && npm test)
./.github/scripts/check-versions.sh
uvx --from shellcheck-py==0.12.0.1 shellcheck -s sh scripts/install.sh scripts/uninstall.sh
uvx --from shellcheck-py==0.12.0.1 shellcheck .github/scripts/*.sh
uvx --from actionlint-py==1.7.12.25 actionlint
```

## Changes that span files

- **User-visible behaviour** (CLI commands and flags, config keys, SDK and embedder APIs): update the matching page under `website/content/docs/` (read `website/WRITING.md` first) and the relevant file in `skills/borril/references/`.
- **Config key**: `crates/borril-runtime/src/config_file.rs`, `crates/borrild/borril.example.toml`, and the configuration reference in `website/content/docs/reference/`.
- **Built-in models**: run `scripts/update-models.py` before a release. It updates `crates/borril-providers/data/models.default.json` and the table in the model catalog reference from models.dev. Check each price change against the provider's own page, and hold back a wrong one with `--keep PROVIDER/MODEL`. After an edit by hand, run it with `--docs-only`; `check-versions.sh` fails when the table is stale.
- **Wire protocol**: `crates/borrild/src/` (`wire.rs`, `methods.rs`, `server.rs`, `bridge.rs`, `agent_wire.rs`), the Python SDK (`sdk/python/borril/wire.py`, `client.py`, `events.py`) and the TypeScript SDK (`sdk/typescript/src/wire.ts`, `connection.ts`, `client.ts`, `events.ts`). `methods.rs` owns the `METHODS` and `NOTIFICATIONS` tables, role ACLs and notification protocol floors. `wire.rs` owns `PROTOCOL_VERSION`, `MIN_PROTOCOL_VERSION`, `MAX_FRAME_BYTES`, error codes and frame timeouts; each SDK's `wire` module duplicates the ones it needs. `.github/scripts/check-versions.sh` checks every duplicated value; extend it when you add one.
- **Store schema**: before the bump, commit fixtures of the version being replaced under `crates/borril-runtime/tests/fixtures/schema/` (`vN.sqlite.sql`, `vN.postgres.sql`; the guard test in `tests/it/schema_upgrades.rs` explains how to generate them). Then bump `SCHEMA_VERSION` in `crates/borril-runtime/src/store/shared.rs`, describe the version in `SCHEMA_STEPS` in `store/upgrade.rs`, and add the migration to `migrate` in both `store/sqlite.rs` and `store/postgres/schema.rs`. Rewrites of stored JSON shared by both backends live in `store/upgrade.rs`. The goldens under `crates/borril-runtime/tests/fixtures/stored_json/` pin blobs written by old builds so serde defaults keep reading them. Pass the upgrade suite against SQLite and Postgres.
- **New `BorrilStore` method**: implement it for both SQLite and Postgres.
- **Kernel event or effect**: `events.rs` and `step.rs` in the kernel, `actor.rs` and `subagent.rs` in the runtime, plus an invariant test.
- **`AgentEvent` variant**: classify it in `crates/borrild/src/agent_wire.rs`, which decides what wire clients see. Bless the goldens in `crates/borrild/tests/fixtures/` and the `prompt_snapshots` under the `tests/it/` of `borril-runtime`, `borril-plugins` and `borril-agent`, then update both SDKs and the CLI.
- **Public API of the Python SDK**: the same change in `sdk/typescript/src/`, with tests in both suites. `scripts/check-parity.ts` finds what is missing.
- **CLI handshake or `borril attach`**: `crates/borril-cli/src/host.rs`, `sdk/python/borril/_clihost.py` and `sdk/typescript/src/clihost.ts`.
- **WebAssembly ABI**: `crates/borril-plugin-guest/src/lib.rs` is the single source of the ABI version, imports, exports and manifest constants; `crates/borril-plugins/src/wasm.rs` re-exports them and `crates/borrild/src/wasm.rs` consumes them. Keep the crate READMEs in step and regenerate the fixtures in `crates/borril-plugins/tests/fixtures/`.
- **Docs**: `docs/` records goals and the reasons behind decisions, never current behaviour, which belongs on the website. When you change a decision, update its entry under `docs/design/` (template: `## Title`, `**Decision**`, `**Why**`, `**Consequences**`, `**Code**` links). Link to defaults, flags and tables in code instead of copying them. When you reach a goal, delete its file in `docs/goals/`.

## API documentation

- Python: docstrings on names exported from `sdk/python/borril/__init__.py` and their public methods, Google style (`Args:`, `Returns:`, `Raises:`). Docstrings are developer-facing.
- TypeScript: TSDoc (`/** */`) on everything exported from `sdk/typescript/src/index.ts`, its public methods and options, with `@param`, `@returns`, `@throws` and `@example`. Examples also run as plain JavaScript. The parity check fails on a public item without one.
- Rust: `///` on items exported from `borril-runtime` and on the `borril-providers` types embedders build directly. Use `# Errors` and `# Examples`. Doctests run in `cargo test`, so use `ScriptedProvider` and no network.
- The first line says what the item does, from the caller's side. IDEs show it alone.
- Docstrings on `@tool` functions and `///` on `JsonSchema` argument fields become the model-facing tool and parameter descriptions. In TypeScript these are the tool's `description` and the schema's `.describe(...)`.

## Git

There are two permanent branches. `master` is the trunk: all work and every pull request goes there, and each push runs CI. Every night `nightly.yml` publishes the newest commit that passed as a pre-release. `release` is what users get: a push to it publishes the version in the manifests, so it only ever fast-forwards to a commit of `master` that passed CI, with a new version number. The [design entry](docs/design/ci.md#one-trunk-and-one-release-branch) has the reasons.

- **Default.** Edit the repository root directly on `master`. Commit each completed unit of work unless the user asks otherwise.
- **Worktrees.** Use a sibling worktree only when it helps: the task is large or risky, the user asks for a branch, the main checkout is busy with someone else's work, or the task depends on an unmerged branch. Create it with `git worktree add ../worktrees/borril/<topic> -b <prefix>/<topic> master`, using the prefixes `feat/`, `fix/`, `docs/`, `refactor/`, `test/` and `chore/`. Each worktree has its own `target`: build `borrild` there before running the Python tests.
- **The main checkout.** Never run `git switch` in a checkout another agent may be using. Do not overwrite or stash another agent's uncommitted changes. If a pull conflicts with local work, ask before stashing; then pull and pop.
- **Committing.** Run the pre-commit checks, check `git branch --show-current` and stage explicit paths only. Subjects are imperative, in sentence case, with no prefix.
- **Finishing a worktree branch.** Rebase onto `master`, run the relevant checks, fast-forward `master` from the main checkout with `git merge --ff-only <prefix>/<topic>`, then remove the worktree and branch. Merge only branches you created.
- **Parallel agents.** When several agents work at once, limit build concurrency (for example `CARGO_BUILD_JOBS=1` or `-j 1` per agent, or serialize `cargo` runs) so RAM stays bounded.
- **Off limits unless the user asks.** Pushing, force-pushing, tags, pull requests, merging other agents' branches, `reset --hard`, `clean`, `stash` and `--no-verify`.

### Commits or branches you didn't make

1. Don't reset, revert, move or delete anything.
2. Run `git reflog -30`, which shows who switched branches and committed in that checkout, and when. Also run `git worktree list` and `git log --oneline --graph --all -20`.
3. Work out which branch each commit belongs on: the branch its author created, even if the commit landed elsewhere.
4. Report the reflog lines and your findings to the user. Repair only once the user agrees and the other agent has stopped, by cherry-picking onto a fresh branch from `master`.
