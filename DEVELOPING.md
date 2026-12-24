# Developing Borril

Details for particular kinds of change. [`AGENTS.md`](AGENTS.md) has the rules that apply to every change and says when to read which section here.

## Tests

- **Goldens and snapshots.** Rerun the owning test with `BORRIL_BLESS=1`.
- **Where tests go.** `borril-kernel`, `borril-runtime`, `borril-plugins`, `borril-agent` and `borrild` keep their integration tests as modules of one binary, `tests/it/main.rs`: add a new file there as a module, not a new `tests/*.rs` binary. The only separate binaries are `crates/borril-cli/tests/agents.rs`, `crates/borril-providers/tests/providers_http_e2e.rs`, `crates/borril-eval/tests/regression_suite.rs` and `crates/borril-runtime/tests/postgres_writes.rs` (which measures server-wide WAL and must not share a process with other Postgres tests).
- **Python tests** run `target/debug/borrild` and `target/debug/borril`. Without `BORRIL_REQUIRE_NATIVE_CLI=1` the tests needing `borril` skip; CI and `check.sh` set it, so they fail there. `sdk/python/tests/run_parallel.py` runs each test in its own process across cores, about ten times faster than CI's `unittest discover`. CI uses Python 3.12 and 3.10: `uv run --locked --isolated --python 3.10 --project sdk/python python -m unittest discover -s sdk/python/tests -v`.
- **TypeScript tests** run the same two binaries. One file: `node --test tests/<module>.test.ts` in `sdk/typescript`. CI runs the suite on Node.js 24 and 22.18, which cannot parse `await using`.
- **Postgres tests** skip unless `BORRIL_TEST_POSTGRES_URL` points at a database where tests may create schemas: `BORRIL_TEST_POSTGRES_URL=postgres://… cargo test --locked -p borril-runtime -p borrild --features borril-runtime/postgres,borrild/postgres`.
- `mcp_stdio.rs` and the parity check need `python3` on `PATH`.

## Changes that span files

- **Config key**: `crates/borril-runtime/src/config_file.rs`, `crates/borrild/borril.example.toml`, and the configuration reference in `website/content/docs/reference/`.
- **Version**: `scripts/bump-version.sh X.Y.Z`, then the release's section in `CHANGELOG.md`. The website build turns that file into [borril.com/changelog](https://borril.com/changelog) and stops at a heading it can't read ([format](website/README.md#changelog)).
- **Built-in models**: run `scripts/update-models.py` before a release. It updates `crates/borril-providers/data/models.default.json` and the table in the model catalog reference from models.dev. Check each price change against the provider's own page, and hold back a wrong one with `--keep PROVIDER/MODEL`. After an edit by hand, run it with `--docs-only`; `check-versions.sh` fails when the table is stale.
- **Wire protocol**: `crates/borrild/src/` (`wire.rs`, `methods.rs`, `server.rs`, `bridge.rs`, `agent_wire.rs`), the Python SDK (`sdk/python/borril/wire.py`, `client.py`, `events.py`) and the TypeScript SDK (`sdk/typescript/src/wire.ts`, `connection.ts`, `client.ts`, `events.ts`). `methods.rs` owns the `METHODS` and `NOTIFICATIONS` tables, role ACLs and notification protocol floors. `wire.rs` owns `PROTOCOL_VERSION`, `MIN_PROTOCOL_VERSION`, `MAX_FRAME_BYTES`, error codes and frame timeouts; each SDK's `wire` module duplicates the ones it needs. `.github/scripts/check-versions.sh` checks every duplicated value; extend it when you add one.
- **Store schema**: before the bump, commit fixtures of the version being replaced under `crates/borril-runtime/tests/fixtures/schema/` (`vN.sqlite.sql`, `vN.postgres.sql`; the guard test in `tests/it/schema_upgrades.rs` explains how to generate them). Then bump `SCHEMA_VERSION` in `crates/borril-runtime/src/store/shared.rs`, describe the version in `SCHEMA_STEPS` in `store/upgrade.rs`, and add the migration to `migrate` in both `store/sqlite.rs` and `store/postgres/schema.rs`. Rewrites of stored JSON shared by both backends live in `store/upgrade.rs`. The goldens under `crates/borril-runtime/tests/fixtures/stored_json/` pin blobs written by old builds so serde defaults keep reading them. Pass the upgrade suite against SQLite and Postgres.
- **Kernel event or effect**: `events.rs` and `step.rs` in the kernel, `actor.rs` and `subagent.rs` in the runtime, plus an invariant test.
- **`AgentEvent` variant**: classify it in `crates/borrild/src/agent_wire.rs`, which decides what wire clients see. Bless the goldens in `crates/borrild/tests/fixtures/` and the `prompt_snapshots` under the `tests/it/` of `borril-runtime`, `borril-plugins` and `borril-agent`, then update both SDKs and the CLI.
- **CLI handshake or `borril attach`**: `crates/borril-cli/src/host.rs`, `sdk/python/borril/_clihost.py` and `sdk/typescript/src/clihost.ts`.
- **WebAssembly ABI**: `crates/borril-plugin-guest/src/lib.rs` is the single source of the ABI version, imports, exports and manifest constants; `crates/borril-plugins/src/wasm.rs` re-exports them and `crates/borrild/src/wasm.rs` consumes them. Keep the crate READMEs in step and regenerate the fixtures in `crates/borril-plugins/tests/fixtures/`.

## API documentation

- Python: docstrings on names exported from `sdk/python/borril/__init__.py` and their public methods, Google style (`Args:`, `Returns:`, `Raises:`). Docstrings are developer-facing.
- TypeScript: TSDoc (`/** */`) on everything exported from `sdk/typescript/src/index.ts`, its public methods and options, with `@param`, `@returns`, `@throws` and `@example`. Examples also run as plain JavaScript. The parity check fails on a public item without one.
- Rust: `///` on items exported from `borril-runtime` and on the `borril-providers` types embedders build directly. Use `# Errors` and `# Examples`. Doctests run in `cargo test`, so use `ScriptedProvider` and no network.
- The first line says what the item does, from the caller's side. IDEs show it alone.
- Docstrings on `@tool` functions and `///` on `JsonSchema` argument fields become the model-facing tool and parameter descriptions. In TypeScript these are the tool's `description` and the schema's `.describe(...)`.

## Design docs

An entry under `docs/design/` has a `## Title`, then `**Decision**`, `**Why**`, `**Consequences**` and `**Code**` links. Link to defaults, flags and tables in code instead of copying them.

## Approved exceptions

These are the only exceptions to the hard rules. A new one needs the owner's approval.

- **`unsafe` and libc FFI**: `crates/borrild/src/sys.rs`, and in `crates/borril-plugin-guest/src/lib.rs` the `unsafe extern "C"` host import declarations and `#[unsafe(no_mangle)]` exports.
- **Implementation comments**: the notes in `crates/borril-plugin-guest/src/lib.rs` that record that approval.
- **Ambient process state**:
  - the `NEXT_PROXY_TOKEN` and `NEXT_REGISTRATION` atomic counters in `crates/borril-runtime/src/subagent.rs`;
  - the `UMASK_LOCK` mutex in `crates/borrild/src/sys.rs`;
  - the process-wide `SHARED_BUILTIN_CATALOG` `OnceLock` in `crates/borril-providers/src/catalog.rs`;
  - in `crates/borril-plugin-guest/src/lib.rs`, the `thread_local!` guest ABI buffers and panic slot and the function-local `INSTALL` `Once` panic-hook guard (single-threaded wasm guest).
