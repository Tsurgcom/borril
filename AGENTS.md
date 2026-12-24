# AGENTS.md

## What Borril is

Borril is an agent harness that developers embed in their own applications. A pure, deterministic kernel decides every turn transition, and a thin async runtime carries out the effects, so turns are durable and testable without mocks. Rust hosts embed the runtime. The Python and TypeScript SDKs talk only to the `borrild` daemon, or to the one linked into `borril`.

```
crates/          Rust workspace (members listed in Cargo.toml)
sdk/python/      Python SDK (uv project)
sdk/typescript/  TypeScript SDK (npm project, ES modules)
website/         borril.com and the user documentation (Fumadocs, Bun); has its own AGENTS.md
skills/          The `borril` agent skill for developers integrating Borril, served by the site
provider-soup/   Separate local program that serves many model providers through one API
docs/            Why things are as they are (docs/design/) and what is left to do (docs/goals/)
deploy/          systemd unit, container image and compose example
scripts/         install.sh, uninstall.sh and maintenance scripts
examples/        Wasm plugin example (a workspace member)
```

- `borril-kernel` is at the base. `borril-providers` and `borril-runtime` build on it; `borril-plugins`, `borril-agent`, `borrild`, `borril-cli` and `borril-eval` build on the runtime. `borril-plugin-guest` is standalone, the guest side of the Wasm plugin ABI.
- `provider-soup` has its own Cargo workspace. Borril runs it and calls its HTTP API; neither depends on the other's crates. [Tsurgcom/provider-soup](https://github.com/Tsurgcom/provider-soup) is a copy made with `git subtree split --prefix=provider-soup`: change it here, never there, and read its [`DEVELOPING.md`](provider-soup/DEVELOPING.md) first.

## Hard rules

The few approved exceptions are listed in [`DEVELOPING.md`](DEVELOPING.md#approved-exceptions). Don't add one.

- No implementation comments. Public SDK items get doc comments.
- `borril-kernel` does no I/O: no `tokio`, `reqwest`, `rusqlite`, filesystem, clocks or randomness. Time arrives as `now_ms` in `KernelEvent`s; side effects leave as `Effect`s. `uuid` is used only for deterministic v5 IDs.
- Tool calls are persisted before they run, and every commit is fenced by the instance's CAS lease.
- No `unsafe` or libc FFI outside `crates/borrild/src/sys.rs`.
- Pass `&ActorContext` or explicit handles; no `task_local!` or ambient process state.
- Every `BorrilStore` method works on both SQLite and Postgres.
- The Python SDK is standard library only and runs on Python 3.10.
- The TypeScript SDK has no runtime dependencies, only `node:` modules, and runs on Node.js 22.18 under type stripping: erasable syntax only (no enums, namespaces or parameter properties) and `.ts` in relative imports. No `any`: use `unknown` and narrow.
- The TypeScript SDK covers the whole public Python API, so a public change goes into both, with tests in both. A difference needs an entry with its reason in `sdk/typescript/scripts/parity-exceptions.json`.
- Tests never call real model APIs. Use `ScriptedProvider` or `borril-eval`'s `RecordingProvider`.

## Workflow

1. **Start from the design.** Read the `docs/design/` entry for the subsystem, and the goal in `docs/goals/` if one covers the task.
2. **Edit single files with your edit tools,** not from the shell (`sed -i`, heredocs, scripts that write files). A script is fine for the same change across many files. So is output of the project's own tooling, such as `BORRIL_BLESS=1` goldens and schema fixtures.
3. **Remove dead code you find** in the same task, with its schema migration and its side in both SDKs: a config field nothing reads, an enum variant nothing produces, a column nothing writes. Ask first only when embedders outside the repository could plausibly use it and removing it would silently change behaviour.
4. **Update the docs.** For anything users can see: the page under `website/content/docs/` (read `website/WRITING.md` first), the file in `skills/borril/references/`, and `CHANGELOG.md`. For a changed decision: its entry in `docs/design/`. `docs/` never describes current behaviour. Delete a goal's file when you reach it.
5. **Check what you touched,** and nothing more.

**Read the matching section of [`DEVELOPING.md`](DEVELOPING.md) before you change** any of these, because each spans several files:

- a config key, the built-in models, the wire protocol, the store schema, a kernel event or effect, an `AgentEvent` variant, the CLI handshake or `borril attach`, or the Wasm ABI: [Changes that span files](DEVELOPING.md#changes-that-span-files)
- a public function or type of an SDK or of `borril-runtime`: [API documentation](DEVELOPING.md#api-documentation)
- a new test file, a golden, or a Postgres test: [Tests](DEVELOPING.md#tests)

## Command output

Everything a command prints stays in your context for the rest of the session.

- Find lines with `grep -n`, then read that range. Cap searches, logs and listings with `head` and `cut -c1-200`, and ask APIs for single fields (`gh ... --json ... --jq ...`).
- Send builds and tests to a file outside the repository, then print the exit code, the totals and the failures. After a pipe, `$?` is that of `head` or `tail`, which hides a failure.
- Read an error in full, and never report a result from output you truncated.

## Checking a change

Memory is limited: build with `CARGO_BUILD_JOBS=2`, or 1 when several agents work at once, and never run two heavy `cargo` builds together.

| You changed | Run |
| --- | --- |
| A Rust crate | `cargo test --locked -p <crate>`, or one test: `cargo test -p <crate> --test it -- <module>::<name> --exact` |
| `BorrilStore` or anything behind the `postgres` feature | `cargo check --locked -p borril-runtime -p borrild --features borril-runtime/postgres,borrild/postgres`, plus the [Postgres tests](DEVELOPING.md#tests) if you have a database |
| `provider-soup/` | `.github/scripts/check.sh soup`; after a change to its HTTP API or `status --json` also `sdk/python/tests/test_cli_soup.py` |
| The Python SDK | `.github/scripts/check.sh python`; after a public change also `node sdk/typescript/scripts/check-parity.ts` |
| The TypeScript SDK | `.github/scripts/check.sh typescript` |
| The Wasm guest ABI, example or probe | `.github/scripts/check.sh wasm`, then regenerate the fixtures in `crates/borril-plugins/tests/fixtures/` |
| `website/` | `bun run types:check` and `bun run lint` in `website/` |
| A shell script, a workflow, the version, or a constant shared with the SDKs | `.github/scripts/check.sh scripts` |

Before a commit, push or release, or when the user asks, run `.github/scripts/check.sh` with no arguments. It runs everything CI runs on Linux except the website, the older Python and Node.js versions, the Postgres tests, the image build and the checks of the systemd unit and the compose file.

## Git

`master` is the trunk: all work and every pull request goes there, and each push runs CI. Every night the newest commit that passed is published as a pre-release. `release` is what users get: a push to it publishes the version in the manifests, so it only ever fast-forwards to a commit of `master` that passed CI, with a new version number ([why](docs/design/ci.md#one-trunk-and-one-release-branch)).

- **Default.** Work in the repository root, directly on `master`. Commit each completed unit of work unless the user asks otherwise.
- **Worktrees.** Use one only when the task is large or risky, the user asks for a branch, the main checkout is busy with someone else's work, or the task depends on an unmerged branch: `git worktree add ../worktrees/borril/<topic> -b <prefix>/<topic> master`, with `feat/`, `fix/`, `docs/`, `refactor/`, `test/` or `chore/`. Each has its own `target`, so build `borrild` there before running the Python tests.
- **The main checkout.** Never run `git switch` in a checkout another agent may be using. Do not overwrite or stash another agent's uncommitted changes. If a pull conflicts with local work, ask before stashing.
- **Committing.** Check `git branch --show-current` and stage explicit paths only. Subjects are in sentence case, with no prefix.
- **Finishing a worktree branch.** Rebase onto `master`, check, fast-forward `master` from the main checkout with `git merge --ff-only <prefix>/<topic>`, then remove the worktree and branch. Merge only branches you created.
- **Off limits unless the user asks.** Pushing, force-pushing, tags, pull requests, merging other agents' branches, `reset --hard`, `clean`, `stash` and `--no-verify`.

### Commits or branches you didn't make

1. Don't reset, revert, move or delete anything.
2. Run `git reflog -30`, which shows who switched branches and committed in that checkout, and when. Also run `git worktree list` and `git log --oneline --graph --all -20`.
3. Work out which branch each commit belongs on: the branch its author created, even if the commit landed elsewhere.
4. Report the reflog lines and your findings to the user. Repair only once the user agrees and the other agent has stopped, by cherry-picking onto a fresh branch from `master`.
