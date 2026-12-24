# Troubleshooting Borril

Start with `borril doctor` (add `--profile production --db PATH --config FILE` to match the daemon). It exits 1 when a check fails; fix `fail` lines first. Then `borril agents show <agent> --user <key> --db <db>` and `borril agents history ...` to see what a session did. Raise daemon logging with `--log-level "info,borril_runtime=debug"`.

Docs: https://borril.com/docs/guides/troubleshooting

Messages below quote Python where the SDKs differ only in names. In TypeScript, `ValueError`, `FileNotFoundError` and `RuntimeError` are `BorrilValueError`, `BorrilNotFoundError` and `BorrilError`, and options are camelCase.

## Setup and connection

| Symptom (search for this text) | Cause | Fix |
| --- | --- | --- |
| ``FileNotFoundError: this borril package has no bundled `borrild` ...`` | The SDK came from source or a release download, not a PyPI wheel, and no `borrild` is on `PATH`. | `uv add borril` from PyPI; or run the installer command in the message and make sure the app process's `PATH` has `borrild` (service managers have short `PATH`s); or set `BORRILD_BIN` / `Agent(borrild_bin=...)`. |
| ``BorrilNotFoundError: this borril package has no bundled `borrild` ...`` (TypeScript) | No `@borril/<platform>-<arch>` package is installed (optional dependencies were skipped), and no `borrild` is on `PATH`. | Run `npm install borril` again without `--omit=optional`; or the installer command in the message; or set `BORRILD_BIN` / `borrildBin`. |
| `borril: no @borril/<platform>-<arch> package is installed ...` (`npx borril`) | The same, for the command. | The same. |
| `borril: the borril npm package is not installed for <file>; run npm install borril in that project ...` (exit 2) | `borril run`/`repl` on a `.ts` or `.js` file whose project has no `borril` package. | Install it in the file's project, not globally. |
| `borril: cannot start node: ...; agents in .ts and .js files need Node.js 22.18 or later ...` / `... is Node.js X, and agents in .ts and .js files need 22.18 or later ...` (exit 2) | Node.js is missing or too old. | Install or upgrade it, or name another with `--node PATH` or `BORRIL_NODE`. |
| `borril: this Agent was still running when the file finished loading; ...` | The Python file starts its agent while it loads, for example with a bare `asyncio.run(agent.start())`. | Start it under `if __name__ == "__main__":`. |
| `SyntaxError: Cannot use import statement outside a module` | The project is not an ES module. | `npm pkg set type=module`, or name the file `.mts` / `.mjs`. |
| `SyntaxError` at `await using` | Node.js before 24. | `await agent.close()` in a `finally`. |
| `two incompatible copies of the borril package are loaded: ...` | A dependency brings its own, incompatible `borril`. | Install one version; `npm ls borril` lists them. |
| Tools work but `error instanceof BorrilTurnError` is false | The error comes from a second copy of the package. | The same; or test `error.name` and `event.type`. |
| `Refusing to connect to UDS socket '...': any user can replace files in '...'` (TypeScript) | The socket's directory is world-writable without the sticky bit. | Put the socket in a directory only its user can write, such as `/run/borril`. |
| `BorrilRpcError: ... (protocol A..B) is too old for borril SDK X ...` / `... is newer than borril SDK X supports ...` | The SDK and the daemon it reached (user-set `BORRILD_BIN`, `socket=`, or a separately installed `borril` running the agent) share no protocol version. | Run the command at the end of the message: `uv add --upgrade borril`, `npm install borril@latest`, restart the shared daemon at the SDK's version, `uv run borril` (the project's own CLI), `borril upgrade`, or, only when the user set it, unset `BORRILD_BIN`. |
| `... speaks another protocol version than borril X ...` / `the agent's SDK speaks a different handshake than borril X ...` / `... newer than this build ...; this borril is X ...` (CLI) | A separately installed `borril` meets a project or app of another release. | The project's own `borril`: `uv run borril`, or `npx borril` when the platform package is installed; or `borril upgrade`, or upgrade the SDK. |
| `agent.repl()` opens the plain line chat, or reports a handshake or protocol mismatch | It hands the terminal to a `borril` binary of the same release, which it finds beside `borrild`, in the package or on `PATH`. | Install the matching `borril`, or set `BORRIL_REPL=line` (`python` also works) for the line chat. |
| `RuntimeError: borrild at ... exited at startup: ... newer than this build ...` | A newer Borril upgraded the database; older daemons never open it. | Upgrade the package (`uv add --upgrade borril`) or the daemon, as the message says. |
| `ValueError: pass name= to an Agent with a database file, socket or client: ...` | `db`, `socket` or `client` without `name`. | Add a stable `name=`. Never rename it later: stored sessions live under it. |
| `ValueError: db, borrild_bin, otel_file, sandbox, daemon_args, coding_secret_paths and profile configure the daemon the agent starts; ...` | Daemon options passed together with `socket=` or `client=`. | Set them on the running daemon (flags or config file). |
| `No UDS socket path available (BORRIL_SOCKET and XDG_RUNTIME_DIR are unset). ...` | Connecting without a path where no default exists. | Pass `socket="/run/borril/borril.sock"` or set `BORRIL_SOCKET`. |
| `XDG_RUNTIME_DIR is not set and BORRIL_SOCKET is unset; pass --socket PATH, ...` (daemon) | Daemon started under a service account without a socket. | `--socket PATH` or `socket` in `[daemon]`. |
| `unhealthy: cannot connect to /run/borril/borril.sock: No such file or directory` | Daemon down, still starting, or listening elsewhere. | Check `systemctl status borrild` / `docker logs`; compare the `listening on` log line; share the socket volume between containers. |
| Daemon logs `rejected an unauthorized UDS peer error=peer uid N ...`; SDK raises `Refusing to connect to UDS socket ... owned by uid ...` | App runs as a different Unix user than the daemon. | Run the app as the daemon's user (`borril` under systemd, 65532 in the image). |
| `Borril RPC error -32005: another host connection is already active; pass takeover: true or connect with role: 'observer'` | A second process registered agents/tools on the same daemon (e.g. several web workers, or a reloader). | One host process (single async worker, or a separate tool host); other processes use `BorrilClient.connect_uds(..., role="client")` or `connect_tcp(...)`. Or give every worker the same `pool="web"` (`pool: "web"`) so they host the agent together. |
| `Borril RPC error -32005: this host's agent '…' differs from the one host pool '…' runs: tools: +refund …` | A pool member registered tools, agents or hooks other than the live members' (mixed releases during a deploy). | Run one release in every worker; for a rolling deploy start new workers with `takeover=True` on their `BorrilClient`. |
| `Borril RPC error -32004: auth_token does not match` (or `carries no auth_token`); daemon logs `rejected a TCP peer` | A TCP connection without the daemon's token. | Pass the same token as the daemon's `--auth-token-file` (`auth_token=`/`authToken`, or `BORRIL_AUTH_TOKEN`). |
| `ssl.SSLCertVerificationError` / `cannot connect to borrild at HOST:PORT: unable to verify ...` | The app does not trust the daemon's certificate, or it does not name the host. | Pass `tls_ca_file`/`tlsCaFile` with the CA that signed it; issue the certificate for the name the app connects to. |
| `unsupported protocol_version '...'; daemon supports '0.15'..='0.19'` | SDK and daemon versions don't overlap. | Upgrade the older side, usually the daemon first. `borril doctor` prints both. |
| `... resource lock '<db>.lock' is already held by another borrild process` | Another daemon, host app or `borril repl` owns the SQLite file. | Stop it, or connect to it (app socket, `borril.attach(db_path)`, or `borril repl FILE --db PATH`, which attaches). `borril agents` can still read it. |
| `borril: X is not your login name, so its agent is read-only; pass --write ...` (exit 2) | `borril run/chat --user X` for another user. | Add `--write`. |
| `borril: no credentials for the "anthropic" provider of ...: run `borril connect anthropic` ...` (exit 2) | The CLI has no stored key for the model's provider. It never reads `ANTHROPIC_API_KEY`. | `borril connect anthropic` (key on stdin), or pick another model. `borril connect --list` shows what is stored. |
| `borril: soup/... comes through provider-soup, which is not connected: run `borril connect soup` ...` (exit 2) | The model needs the separate `provider-soup` program and none is set up. | `borril connect soup` in a terminal, or pick another model. |
| `... provider-soup could not be started: ...` (exit 2 for one turn) | Its own error follows the colon. | Run `provider-soup start` and fix what it reports. |
| `... this provider-soup is too old for Borril: update it ...` | The installed `provider-soup` has no socket yet. | `curl -fsSL https://github.com/Tsurgcom/provider-soup/releases/latest/download/install.sh \| sh`. Its keys and Borril's connection stay. |
| `... must be a folder that belongs to you and that nobody else can open, so nothing was sent to provider-soup ...` | The folder of its socket has other permissions or another owner. | `provider-soup stop`, delete the folder, try again. |
| `... another program answers in place of provider-soup, so nothing was sent ...` | Something else listens on its socket. | Stop that program, try again. |
| `borril: this conversation uses soup/..., which provider-soup does not offer any more, so nothing was sent ...` (exit 2) | The model the conversation was switched to is gone. | Choose another with `/model` in a terminal, or `borril connect soup`. |
| `borril: ignoring OPENAI_API_KEY: borril reads provider keys only from its credential store ...` | Expected: the CLI ignores exported key variables. | Accept the one-time import in a terminal, or `borril connect PROVIDER`; then unset the variable. |
| `... the OS keychain: it did not answer in time; unlock the keychain and retry, or pass --store file` | Locked keychain, or a Secret Service that doesn't answer (SSH, headless). | Unlock it and retry, or `borril connect PROVIDER --store file` (or `BORRIL_CREDENTIAL_STORE=file`). |
| doctor `warn session bus: the D-Bus session bus listens on an abstract socket, which the sandbox cannot hide ...` | Sandboxed commands with network access can reach the keychain. | Run the session bus on a path socket, or turn the sandbox's network off. |

## Startup refusals (production profile)

| Symptom | Fix |
| --- | --- |
| `the production profile needs a durable database: pass --db PATH or --db postgres://URL` (or `not :memory:`) | Set `--db`, `[daemon] db` or `BORRIL_DB`. |
| `the production profile needs a lasting sandbox directory: pass --sandbox-root DIR, or turn the sandbox off with --no-sandbox; ...` | Set `sandbox_root`, or `sandbox = false`. |
| `... has schema N and this build uses M; it is not upgraded on open here: run borrild upgrade --db ...` | Stop the daemon, `borrild upgrade --db PATH` (try `--check` first), start again. |
| `... has schema N, newer than this build's M: it was written by a newer Borril, ...` | Install the newer binary, or restore the pre-upgrade backup. Never downgrade a database. |
| `config file ...: unknown key '...'; expected one of ...` / `--max-steps-per-turn: ... takes a whole number or 'unlimited'` / `unsupported --db scheme 'mysql'` | Fix the named key or flag; Borril rejects anything it doesn't understand. |
| `postgres://...: this borrild was built without PostgreSQL support (cargo feature `postgres`)` | Use `ghcr.io/tsurgcom/borrild` or build with `--features postgres`. |
| `postgres://...: another borrild is using this database schema` | One daemon per schema; stop the other or use another schema/role. |
| `BorrilRpcError ... -32002: production profile: agent 'X' uses provider 'openai' for its main model, which has no credentials: set OPENAI_API_KEY` | Set the key in the **daemon's** environment, restart, check `env_providers` in the `listening on` line. |
| `... which the model catalog does not know; add it to the catalog` | Use a catalog ID (`provider/model`) or add the model with a catalog file. |
| `... has a spend cap, but its main model '...' has no price, so the cap could never fire; ...` | Add pricing (`ModelPricing`, `RuntimeBuilder::pricing`, catalog file) or set the spend limits to `unlimited`. |
| `production profile: the allow_all permission mode runs every tool call without asking or judging; confirm it with --confirm-allow-all, ...` | Use another mode, or confirm deliberately. |

## Turns

| Symptom | Cause | Fix |
| --- | --- | --- |
| `BorrilSuspendedError: Turn suspended on interaction '...' (tool_approval): ...` | Not a failure: the turn waits for a person (`tool_approval`, `plan_approval`, `ask_user`). It is stored and survives restarts. | Store `err.interaction_id`; answer with `Session.resume(id, ResumeDecision.approve()/reject(...))`, `answer`, or `approve_plan`. In streams this is the `Suspended` event; in Rust `TurnOutcome::Suspended`. `borril agents list` shows it under `WAITING FOR`. |
| Turns of unrelated sessions stall while one tool runs (TypeScript) | The tool is synchronous and holds the event loop. | Use async APIs, or a worker thread for heavy computation. |
| A timeout fires at once (TypeScript) | A number was given in seconds. | Numbers are milliseconds: `rpcTimeoutMs: 30_000`; delays also take `"30s"`. |
| Every mutating call suspends, though you expected a judge | `auto` mode with no usable judge model behaves as `ask`; `permission="ask"` tools always ask (except `allow_all`). | Set `judge_model=` / `set_template_judge_model`, or change the tool's permission or the session's mode. |
| A state-changing tool runs without review | It is declared read-only (the default). | Declare it `Concurrency.EXCLUSIVE` / `resource_keyed(...)` (Python; `resourceKeyed(...)` in TypeScript) or `.mutating()` / `.keyed(..)` (Rust), or set `permission="ask"`. |
| The model sends a `ctx` argument / `ToolContext` never arrives (Python) | The context parameter isn't first or isn't named `ctx`/`context`. | Make it the first parameter, named `ctx` or `context`. |
| `BorrilTurnError: Turn failed (RecoveryRequired): An interrupted turn may already have run tools. ...` | The process running the turn stopped, by a restart or a crash, before a tool call's result was stored, and the tool did not declare `recovery` as `rerun` or `report`; Borril won't re-run it. | Check the external effect (did the refund happen?), then send a new message. Make tools idempotent on the call ID and declare `Recovery.RERUN`, or declare `Recovery.REPORT` for unattended agents. |
| Log line `stored messages can't run: ...`, or messages that never get a reply after a restart | The session is blocked: its agent, a tool or a gate is not registered, or loading it failed. `(await session.inspect()).blocked` has `reason`, `missing` and `detail`. | Start the app that registers it. An agent whose provider has no key can't register: set the key. The messages are stored and run by themselves then. |
| `BorrilTurnError ... (ModelFatal)` with `HTTP 401` or `billing/quota exhausted (HTTP 429)` | Provider auth or billing error; not retried, no fallback. | Fix the key/credit in the daemon's environment. Rate limits and 5xx are retried automatically. |
| Rust: `UnknownProvider("anthropic")` | No provider registered for the model's provider id. | `providers_from_catalog()` with the key set, or `.provider(Arc::new(...))`. |
| `provider 'openai' is not set up: set OPENAI_API_KEY` | The provider's key is not in the environment of the process that runs Borril. | Set it there and restart. With the `borril` command, run `borril connect openai`. |
| `daily limit reached for user 'K': spent $X of $Y in the last 24 hours, resets in ...` (`BorrilDailyLimitError`, Rust `RuntimeError::DailySpendLimitReached`) | Per-user rolling daily cap ($5 default in production). A message that was already queued when the cap was reached fails with the code `BudgetExhausted` and this text. | Show the message, raise with `set_daily_spend_cap`, or raise `daily_spend_per_user_usd`. |
| `reply.budget_exhausted` is `True`; the text is Borril's closing message | Turn hit `max_turn_spend_usd`, `max_steps_per_turn` or its time limit before the model answered. A model that answers during its wrap-up gives an ordinary reply. | Raise the agent's limits, or check `borril agents history` for why it needed so many calls. |
| `TurnFailed` with code `Cancelled` | The stream was closed (client disconnect) or `cancel()` was called. | For turns that must finish unread, use `agent.client.dispatch_stream` / `dispatch`. |
| Structured output doesn't match `output_schema` | Borril doesn't validate it. | Validate `reply.output` in your code. In TypeScript, pass an `s` or Zod schema as `outputSchema`: the SDK then checks it. |
| Scheduled messages never fire | No daemon serves the database when they are due (script exited). | Keep a host running or deploy `borrild` as a service; replies arrive via `@agent.on_reply` (`agent.onReply(callback)`). |
| Conversation "forgotten" after restart | `db` left at `:memory:`, `--temp`, a renamed agent `name`, or a different session key. | Use a file/Postgres `db`, keep `name` and keys stable. |

## Tests

| Symptom | Fix |
| --- | --- |
| Test hits the network or needs an API key | Inject `ProviderSpec.scripted("openai", [...])` as `provider` (Python, TypeScript) or `.provider(Arc::new(ScriptedProvider::new("openai", ...)))` (Rust) with the model's real provider id. |
| Turn ends with an empty answer | The script ran out: a tool call needs two entries (the call, then the answer). |
| `node --test` never ends | A started agent was not closed: `t.after(() => agent.close())`. |
| Python tests fail to start | The SDK in CI was not installed from PyPI (no bundled `borrild`) and none is on `PATH`/`BORRILD_BIN`. |
