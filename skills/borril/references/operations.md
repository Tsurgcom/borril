# Running borrild in production

In development the Python and TypeScript SDKs start a private `borrild` per process over stdio. In production run one `borrild` as a service; the app connects to its Unix socket with `Agent(name=..., socket=...)`, or `new Agent({ name, socket })`. The daemon owns the database, so conversations, approvals and schedules outlive app deploys. Rust hosts embed the runtime and need no daemon, but the profile, limits, storage and upgrade rules below apply to them too.

Docs: https://borril.com/docs/guides/deployment, https://borril.com/docs/guides/production, https://borril.com/docs/guides/upgrades-and-backups, https://borril.com/docs/guides/postgres, https://borril.com/docs/guides/observability, https://borril.com/docs/reference/borrild, https://borril.com/docs/reference/configuration.

## Install

`curl -fsSL https://borril.com/install.sh | sh` installs `borril` and `borrild` on Linux or macOS, with tab completion for bash and fish. Without `--release` it takes the newest release (`--channel nightly` takes the newest nightly build of `master`, tagged like `v0.3.1-nightly.1d40d00`: the next patch plus the commit, not a release); `--prefix` defaults to `~/.local/bin`. `uninstall.sh`, published beside it in each release, removes them.

## Minimal command

```sh
OPENAI_API_KEY=sk-... borrild --profile production \
  --db /var/lib/borril/borril.db \
  --socket /run/borril/borril.sock \
  --sandbox-root /var/lib/borril/sandbox
```

Prefer a config file plus keys in the environment:

```toml
# /etc/borril/borril.toml
profile = "production"

[daemon]
db = "/var/lib/borril/borril.db"
socket = "/run/borril/borril.sock"
sandbox_root = "/var/lib/borril/sandbox"   # or: sandbox = false
log_format = "json"
log_level = "warn,borrild=info"

[production.limits]
max_steps_per_turn = 80
max_turn_spend_usd = 5
daily_spend_per_user_usd = 20
```

```sh
borrild --config /etc/borril/borril.toml     # or BORRIL_CONFIG=/etc/borril/borril.toml
borrild health --socket /run/borril/borril.sock   # exit 0 when healthy (liveness)
borrild health --ready --socket /run/borril/borril.sock   # exit 0 when agents are registered and complete (readiness)
```

- Settings layer, lowest first: profile built-ins, config file, `borrild` flags, the agent's own settings. Unknown config keys and bad values stop startup with a message naming the key.
- Besides `[daemon]` and `[<profile>.limits]`, the config file takes `models_files` and `[catalog]` (custom models and their pricing), `[permissions]` and `[<profile>.permissions]` (rules), `[mcp.NAME]` (MCP servers whose tools agents can get), and the CLI's `[agent]`, `[credentials]` and `[ui]`. The annotated example of every key is `crates/borrild/borril.example.toml` in the repository; `borrild --help` lists the flags.
- The ready log line `listening on ... env_providers=["openai"]` lists providers with credentials. Keys must be in the daemon's environment, not the app's.
- Socket path: `--socket`, else `BORRIL_SOCKET`, else `$XDG_RUNTIME_DIR/borril.sock`, else `/run/user/UID/borril.sock` (`/tmp/borril-UID/borril.sock` on macOS). Service accounts on Linux lack the latter two: always set it.
- `SIGTERM`/`SIGINT` shut down cleanly; a second signal exits with 130. Interrupted turns carry on at the next start from what was stored, except those with a tool call whose result was never stored, that left no receipt (`ctx.receipt`) and whose tool declares no `recovery`, which end with `RecoveryRequired`.

## TCP listener

For an app in another container or on another machine, `borrild` also listens on TCP: `--listen 0.0.0.0:7443 --tls-cert FILE --tls-key FILE --auth-token-file FILE` (or `[daemon] listen`, `tls_cert`, `tls_key`, `auth_token_file`; the token falls back to `BORRIL_AUTH_TOKEN`, at least 32 bytes, e.g. `openssl rand -hex 32`). The first frame must be `host.hello` carrying `auth_token`, else `-32004` and the connection closes. Roles and scopes work as on the socket, and the socket stays up for `borrild health`. `--listen-plaintext` drops TLS and is refused off loopback. The app passes `address`, `auth_token`/`authToken` and `tls_ca_file`/`tlsCaFile`. End users never connect to `borrild`; the app holds the token, which grants host access.

## Socket permissions

The socket is authenticated only by who can reach it. `borrild` binds it `0600`, requires its parent directory to be owned by the daemon's user, and accepts only peers with its own UID (`SO_PEERCRED`). `--allow-uid UID` / `allowed_uids = [...]` admits others, but the SDKs refuse a socket or daemon owned by another user unless you name its uid (`trusted_daemon_uid=`, `trustedDaemonUid`), so **run the app as the daemon's user**. Node cannot ask who is at the other end of a socket, so the TypeScript SDK checks the socket file's owner instead and trusts anyone who can write its directory, group members included: keep the directory at mode `0700`. One host connection (the process registering tools) per daemon; extra processes connect with the role `"client"` or `"observer"`.

## systemd

The repository's `deploy/systemd` folder ships `borrild.service`, a `sysusers.d` entry for user `borril`, `borril.toml` and `borrild.env.example`.

```sh
install -D -m 0644 borril.sysusers.conf /etc/sysusers.d/borril.conf && systemd-sysusers
install -m 0755 borrild /usr/local/bin/borrild
install -m 0644 borrild.service /etc/systemd/system/
install -d -m 0750 -g borril /etc/borril
install -m 0640 -g borril borrild.env.example /etc/borril/borrild.env   # put OPENAI_API_KEY=... here
install -m 0640 -g borril borril.toml /etc/borril/borril.toml
systemctl daemon-reload && systemctl enable --now borrild
journalctl -u borrild
```

Key unit settings: `User=borril`, `Group=borril`, `EnvironmentFile=-/etc/borril/borrild.env`, `Environment=BORRIL_PROFILE=production`, `Environment=BORRIL_CONFIG=/etc/borril/borril.toml`, `StateDirectory=borril borril/sandbox`, `RuntimeDirectory=borril` (mode 0700), `ConfigurationDirectory=borril`, `ExecStart=/usr/local/bin/borrild`, an `ExecStartPost` loop on `borrild health`, `Restart=on-failure`. It leaves `RestrictNamespaces`/`PrivateUsers` off (bubblewrap needs user namespaces), `ProtectKernelTunables`/`ProtectKernelLogs`/`ProtectHostname` off (they cover files under `/proc`, so bwrap's `--proc` fails with `Can't mount proc on /proc: Operation not permitted`) and `RestrictSUIDSGID` off (bwrap then fails with `Can't open source /: Function not implemented`). The app must run as `borril`.

The built-in `python` plugin runs each call in a new `borrild` process that caps its own memory (`--python-max-memory-mib`, `[daemon] python_max_memory_mib`, default 512, Linux only) and is killed past its time limit; a call over the limit fails with a `MemoryError` tool error and the daemon keeps running. Count `--python-max-concurrency` (default 4) times that limit when sizing `MemoryMax=`.

## Docker

Image `ghcr.io/tsurgcom/borrild` (tags: each release's number, such as `0.4.0`, and `latest`): built with Postgres support, distroless, UID/GID 65532, entrypoint `borrild --profile production`, `BORRIL_CONFIG=/etc/borril/borril.toml`, volumes `/var/lib/borril` and `/run/borril`, health check `borrild health --socket /run/borril/borril.sock`. The baked config sets the socket, JSON logs and `sandbox = false` (Docker's seccomp blocks bubblewrap), and no database.

```sh
docker run -d --name borrild \
  -e BORRIL_DB=/var/lib/borril/borril.db \
  -e OPENAI_API_KEY \
  -v borril-data:/var/lib/borril \
  -v borril-run:/run/borril \
  ghcr.io/tsurgcom/borrild:0.4.1
```

The app container either connects over TCP with TLS (see above; any user, any host), or mounts the same `borril-run` volume, runs as `65532:65532` and sets `BORRIL_SOCKET=/run/borril/borril.sock`. The repository's `deploy/compose` runs Postgres + borrild + an app that connects over TCP with TLS, with the token and certificates as Docker secrets (`docker compose -p borril-deploy up -d --build` after making the secrets as its header says; `--profile test` adds a mock model server).

In a Node image, install with `npm ci --omit=dev`, and never `--omit=optional`, which leaves out the daemon. Dockerfiles for both languages: https://borril.com/docs/guides/deployment#application-image.

## App side

```python
import os

from borril import Agent

# look_up_order: a @tool as in references/python.md

agent = Agent(
    name="support",                     # stable forever: sessions are stored under it
    model="openai/gpt-6.3-astra",
    tools=[look_up_order],
    socket=os.environ.get("BORRIL_SOCKET", "/run/borril/borril.sock"),
)
```

```ts
import { Agent } from "borril";

// lookUpOrder: a tool() as in references/typescript.md

export const agent = new Agent({
  name: "support", // stable forever: sessions are stored under it
  model: "openai/gpt-6.3-astra",
  tools: [lookUpOrder],
  socket: process.env.BORRIL_SOCKET ?? "/run/borril/borril.sock",
});
```

`db`, `borrild_bin`, `otel_file`, `sandbox`, `profile`, `daemon_args` and `coding_secret_paths` (camelCase in TypeScript) are the daemon's: passing any of them with `socket`, `address` or `client` raises `ValueError` (`BorrilValueError`).

- **Health**: answer the app's health route from `await agent.client.daemon_stats()` (`daemonStats()`), 200 when `status` is `"ok"` and 503 otherwise, including when the call fails or takes more than about 2 s. Don't restart the app when it fails: the SDK reconnects by itself. The same reply has `ready`, `not_ready` (the reason) and `recovery` (sessions whose stored messages can't run, by agent and reason).
- **Stopping the app**: finish open requests, then close the agent. Uvicorn does this on `SIGTERM` when the agent is opened in the lifespan; add `--timeout-graceful-shutdown 20`. Node exits at once on `SIGTERM`, so handle it: `server.close(() => agent.close())`, with `server.closeAllConnections()` after a timeout.
- **Turns and tools**: a turn goes on in the daemon after the app disconnects, but a tool call that was running fails with `host peer disconnected before completing callback. The call may already have run, ...`, which the model reads.
- **Deploys**: stop the old app before starting the new one, or the new one fails with `-32005`. With a host pool (`pool="web"` on every worker), restart all workers, or roll: new workers join with `takeover` (set by the deploy, e.g. an env var; the SDK sends it only on the first connection), then stop the old ones. A member gets calls only after it registers its agent.
- **Several workers** (`gunicorn -w 4`, `node:cluster`): one tool-host process starts the `Agent`; each worker opens one `role="client"` connection (scoped with `key_prefix`) and dispatches to `"support:<key>"`. Tool calls still run in the tool host. Or every worker starts the same `Agent` with `pool="web"` (`pool: "web"`): tool calls, gates, hooks and reply callbacks go to the member with the fewest calls in flight, a killed member fails only the calls it held, and a member with different definitions is refused with `-32005`.
- **Daemon restarts**: the app stays up. The SDK reconnects, registers the agent again and resumes streams; requests wait up to 30 s (`rpc_timeout`, `reconnect_timeout`). A turn interrupted before an undeclared tool call's result was stored ends with `RecoveryRequired`; one whose results were all stored resumes.

## Production profile

Choose it explicitly: `--profile production`, `BORRIL_PROFILE=production`, `profile = "production"` in the config, the `profile` option of `Agent` (`Profile.PRODUCTION`) for a private daemon, `RuntimeBuilder::profile(Profile::Production)` in Rust. Nothing infers it.

| Limit (config key) | development | production |
| --- | --- | --- |
| `max_steps_per_turn` | unlimited | 50 |
| `max_turn_spend_usd` | $15 | $3 |
| `daily_spend_per_user_usd` (rolling 24 h, per session key across agents) | unlimited | $5 |
| `max_subagent_depth` | 3 | 3 |
| `max_concurrent_subagents` | 8 | 3 |
| `max_turn_model_calls` (whole subagent tree) | 2 × steps | 100 |
| `wrap_up_allowance_usd` | $10 | $2.50 |

A limit is unset (profile decides), `"unlimited"`/`UNLIMITED`/`Limit::Unlimited`, or a value. Flags: `--max-turn-spend-usd 5`, `--daily-spend-per-user-usd unlimited`, etc. The agent's own setting wins over all.

Production refuses, at startup or agent registration: no database or `:memory:`; a temporary sandbox directory (set `--sandbox-root DIR` or `--no-sandbox`); an older schema (run `borrild upgrade`); a model whose provider has no key; a model unknown to the catalog; an unpriced model while a spend cap is set (add pricing or set caps `unlimited`); `allow_all` mode without `--confirm-allow-all` (a session already stored in `allow_all` runs as `ask` until it is confirmed again). Python and TypeScript see `BorrilRpcError ... -32002: production profile: ...`; Rust `RuntimeError::Validation`. It also logs JSON.

Check everything: `BORRIL_CONFIG=/etc/borril/borril.toml borril doctor --profile production --db /var/lib/borril/borril.db`.

## Upgrades and backups

- Development opens an older SQLite file by copying it to `<db>.schema<old>.bak`, verifying, then upgrading. Production refuses until you upgrade. No build opens a newer database; Borril never downgrades.
- Procedure: install the new CLI and daemon → `borrild upgrade --db PATH --check` (safe while running) → stop the daemon → `borrild upgrade --db PATH` (backup + one transaction + integrity checks; refuses to overwrite an existing `.bak`) → start → `borril doctor`. Postgres: `pg_dump` first, add `--db-password-file`.
- Roll back: stop, restore the `.bak` (remove `-wal`/`-shm` files beside it) or the dump, start the old build.
- Routine SQLite backups: `sqlite3 /var/lib/borril/borril.db "VACUUM INTO '/var/backups/borril/borril-$(date +%F).db'"`, never `cp` of a live WAL database. Also back up `--sandbox-root` if agents keep work there.
- SDK/daemon protocol: the daemon speaks `0.19` and accepts clients down to `0.15`; the Python and TypeScript SDKs need `0.16`, so they refuse an older daemon. Upgrade the daemon first, then the SDK.

## Postgres

- Needs a `borrild` built with the `postgres` feature (the image has it; otherwise `cargo install --git https://github.com/Tsurgcom/borril.git --tag v0.4.1 borrild --features postgres`, since the crates are not on crates.io).
- `--db postgres://borril@host:5432/borril?sslmode=require --db-password-file /etc/borril/db-password` (password never in the URL; TLS always verifies). Tables go in the first schema of the role's `search_path`, or in `--db-schema NAME` (`[daemon] db_schema`), which the daemon creates when missing so deployments can share one database; the first connection creates the tables.
- One daemon per schema (advisory lock): a second exits with `another borrild is using this database schema`. Losing the lock connection exits with status 1: run under a supervisor.
- Differences from SQLite: crash recovery waits one lease (60 s) before resuming turns, and messages sent to those sessions meanwhile are stored and run after it; no attach socket (`borril repl`/`chat`/`agent` and `borril.attach()` can't join); `--sandbox-root` or `--no-sandbox` required; no automatic backup before upgrades; `borril agents` and `borril doctor --db` don't read Postgres.

## Observability

- Logs to stderr; production JSON, development text (`--log-format`). Filter default `warn,borrild=info,borril_plugins::wasm=info`; change with `--log-level "info,borril_runtime=debug"`, `log_level`, or `RUST_LOG`.
- OpenTelemetry spans (`chat <model>`, `execute_tool <tool>`, `compact`, GenAI attributes plus `borril.cost_usd`, no message text): `--otel-file FILE` / `BORRIL_OTEL_FILE` / `Agent(otel_file=...)` writes OTLP JSON lines; `OTEL_EXPORTER_OTLP_ENDPOINT` (+ `OTEL_EXPORTER_OTLP_HEADERS`) in the daemon's environment posts to a collector. Rust hosts need the `otel` feature for the endpoint.
- Cost: `TurnReply.usage` / `.cost` per turn; `await agent.daily_spend(user)` (`agent.dailySpend(user)`).
- SDK log messages: Python's `logging`; in TypeScript the `logger` option of `Agent` and `BorrilClient`, which prints warnings and errors to stderr by default.
- Inspection: `borril agents list|show|history --db /var/lib/borril/borril.db` as the daemon's user.

## Data and privacy

`await agent.delete_user(key)` (Python) / `await agent.deleteUser(key)` (TypeScript) / `runtime.delete_key(key)` (Rust) erases a user's sessions across agents; `session.export()` exports one. Restoring an old backup brings deleted data back: repeat deletions after a restore. Retention: `RetentionPolicy` with `runtime.gc(..)` in Rust. Details: https://borril.com/docs/guides/data-and-privacy.
