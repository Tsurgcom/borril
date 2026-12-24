# Running Borril from the command line

`borril` runs agents defined in files, inspects databases, and checks the setup. It never needs a host program, so it serves both for trying an agent while developing and for using Borril as a tool on its own. Flags below follow `--help` (v0.4.1); some descriptions are shortened. Docs: https://borril.com/docs/cli.

To serve agents to programs instead of a terminal, run the daemon on its own: `borrild --db PATH --socket PATH` (see [operations.md](operations.md)). Python and TypeScript apps connect with the `socket` option of `Agent`, and any other language speaks the wire protocol on that socket: https://borril.com/docs/reference/protocol.

## Commands

| Command | Use it to |
| --- | --- |
| `borril run FILE` | Run one turn of an agent file and exit. Scriptable. |
| `borril repl FILE` | Chat with an agent file in the terminal. |
| `borril agents running\|attach\|stop` | List the agents that run now in terminals, in the background and in apps; open one; stop ones `borril` started. |
| `borril agents list\|show\|history` | Read a database without changing it, even while a host serves it. |
| `borril agents delete` | Delete an agent's stored conversation and memory for one user or all users. Irreversible. |
| `borril doctor` | Check the Python SDK, the TypeScript SDK of the current directory, provider credentials, database, profile and sandbox. |
| `borril upgrade` | Upgrade the CLI, daemon, selected SDK and project databases. Choose `--channel stable` (default) or `--channel nightly`. Use `--project .` for uv, `--python .venv/bin/python` for a virtual environment or `--no-sdk` to skip Python. Use `--skip-databases` to defer migrations or `--databases-only` to retry after closing active agents. A `borril` that came with the Python package (in a virtual environment) refuses; upgrade the package with `uv add --upgrade borril` instead. One that came with the npm package (in `node_modules`) refuses too and names `npm install borril@latest`; it upgrades no npm package. |
| `borril models update` | Download new models and prices from models.dev for the CLI and every `borrild` with the same data directory; running ones keep the old list until they restart. `--dry-run` only shows the changes, `--from FILE` reads a saved `api.json`. `borril models reset` goes back to the built-in list. It never changes provider URLs or keys. |
| `borril connect PROVIDER` | Store a provider's API key for the CLI (read from stdin). `--list`, `--remove PROVIDER`, `--base-url URL` for local providers only, refused for providers that need a key (an absolute `http://` or `https://` URL), `--store keychain\|file`. Keys with spaces, line breaks or invisible characters are refused. Without PROVIDER, a terminal shows a list; anywhere else it exits 2. `borril connect soup` (terminal only) sets up `provider-soup`, a separate local program for many more providers, installed with `curl -fsSL https://github.com/Tsurgcom/provider-soup/releases/latest/download/install.sh \| sh`. It asks for and keeps their keys itself. Its models have the prices `provider-soup` lists, else the catalog's for the same provider; one shown without a price isn't counted in spend and is refused in the production profile, and `from` marks one that rises for long prompts (the starting price is counted). With a subscription the cost shown is usage, not an extra charge. Set a price with `[catalog.providers.soup.models."PROVIDER/MODEL".pricing]` in the config file. Use its models as `--model soup/PROVIDER/MODEL` (quote a name with spaces); Borril starts it when needed, also mid-session, shares one between all sessions, reaches it through a private socket, and passes it the shell's provider keys, which nothing else Borril starts gets. `provider-soup enable` starts it at every login instead (`provider-soup disable` undoes that); that one doesn't get the shell's keys. Agent tools can't open that socket, but Borril can't mask the keys stored in `provider-soup`, so keep the sandbox on. If `provider-soup start` opened a web address, sandboxed commands with network access can spend through it; `provider-soup close` closes it. |
| `borril chat` | Talk to the built-in personal agent (no file). |
| `borril agent` | The built-in coding agent for the current project. |
| `borril completions SHELL` | Print a completion script (`bash`, `elvish`, `fish`, `powershell`, `zsh`). |

**Keys.** The CLI never reads provider keys from the environment: `OPENAI_API_KEY` and the other catalog key variables are ignored (a terminal offers a one-time import) and removed before any child process starts. Store keys with `borril connect PROVIDER` or `/connect` in the TUI; they live in the OS keychain, else in an owner-only `credentials.toml` in the data directory. A run with no stored key for its model's provider exits 2 and names the `borril connect` command. The CLI passes stored keys to the catalog providers of an agent file in code; a custom provider the file registers with `api_key_env` naming a catalog variable (`ANTHROPIC_API_KEY`, `OPENAI_API_KEY`, ...) gets the stored key only for that provider's own API and origin, so a gateway needs a variable of its own, read from the environment. `borrild`, an SDK run directly and Rust embedders still read the environment.

```sh
borril connect openai                                       # paste the key; not echoed
pass show openai | borril connect openai                    # or pipe it from a password manager
borril connect ollama --base-url http://127.0.0.1:11434/v1  # a local provider: a base URL, no key
borril connect --list                                       # what is stored, never the values
```

`FILE` is a `.py`, `.ts`, `.mts`, `.js`, `.mjs`, `.cjs` or `.json` file. `FILE:NAME` picks one of several agents in a code file.

- A Python file is loaded with the interpreter from `--python`, else `$BORRIL_PYTHON`, the active virtual environment, the `.venv` nearest above the file, or `python3`; that interpreter must import `borril`.
- A TypeScript or JavaScript file is loaded with Node.js from `--node`, else `$BORRIL_NODE`, or `node` on `PATH`. It needs Node 22.18 or later and the `borril` npm package installed in the file's project. The file exports the agent, `export const agent = new Agent({...})`, without starting it; an agent exported both by name and as `default` counts once, under its name. Any other extension, `.tsx` included, goes to Python.

## Users and databases

- An agent is a definition plus a user, with one conversation per user. `--user <ID>` picks the user (default: your login name). Sending to another user's agent needs `--write`, otherwise: `borril: ana is not your login name, so its agent is read-only; pass --write to send to ana's agent` (exit 2).
- `--temp`: run in memory, keep nothing.
- Database: `--db`, else the agent's own `db`, else `STEM.borril.db` beside the file (or `$BORRIL_HOME/STEM.borril.db` when `BORRIL_HOME` is set). Add `*.borril.db*` to `.gitignore`.
- Chat and coding-agent data live under `$BORRIL_HOME`, else `$XDG_DATA_HOME/borril`, else `~/.local/share/borril`. Point `BORRIL_HOME` at a scratch directory when experimenting.

## borril run

```text
borril run [OPTIONS] <FILE>
  -m, --message <MESSAGE>        The message (default: read stdin)
      --user <ID>                The user whose agent to open (default: your login name)
      --write                    Allow sending to another user's agent
      --temp                     Keep nothing: run in memory and leave no database
      --agent <NAME>             The Agent to use: a variable of a Python file, or an export of a TypeScript or JavaScript one
      --model <PROVIDER/MODEL>   Model as provider/model, overriding the agent's
      --db <PATH>                Database to keep users in (default: the agent's own, else STEM.borril.db beside the file)
      --python <PATH>            Python interpreter (default: $BORRIL_PYTHON, the active virtual environment, the nearest .venv, or python3)
      --node <PATH>              Node.js that runs a TypeScript or JavaScript FILE (default: $BORRIL_NODE, or node)
      --json                     Print the result as one JSON object
      --jsonl                    Stream the turn as JSON lines
      --approve                  Approve the agent's suspended tool call instead of sending a message
      --reject <REASON>          Reject the agent's suspended tool call, telling the model why
      --answer <QUESTION=OPTION[,OPTION]>   Answer a question of the dialog the turn waits on; repeat per question
      --answer-text <QUESTION=TEXT>         Answer a question of the dialog in your own words
      --usage                    Print the turn's tokens and cost to stderr
      --no-reasoning             Hide the model's reasoning
      --no-tools                 Hide tool calls
```

Exit status (run, and chat/agent with a message): `0` completed, `1` failed, `2` usage or configuration error, `3` waits for a person (resume with `--approve`, `--reject`, or `--answer`), `130` interrupted (`129`, `131`, `143` for `SIGHUP`, `SIGQUIT`, `SIGTERM`; the turn is cancelled either way).

`--json` prints one object with `status` (`completed`, `suspended`, ...), `text`, `output`, `cost_usd`, `usage`, `instance_id`, `turn_id`, and for a suspension `interaction_id`, `kind`, `prompt`, `payload` and `dialog`. `--jsonl` prints `{"type":"start",...}`, then `{"type":"event","event":{...}}` per event (the same events the daemon sends to SDKs), then `{"type":"result",...}` with the `--json` fields; a failure before the turn prints `{"type":"error","message":...}`.

Approval loop from a script:

```sh
borril run support.py -m "Refund order A-1042, it arrived broken." --json   # exit 3, status "suspended"
borril run support.py --approve                                            # or: --reject "Wait for the photo."
```

## borril repl

```text
borril repl [OPTIONS] <FILE>
      --user <ID> --write --temp --agent <NAME> --model <PROVIDER/MODEL> --db <PATH> --python <PATH> --node <PATH> --no-reasoning --no-tools
```

Opens the agent, shows the last exchanges and continues the conversation. If a host process already owns the database, the terminal attaches to it (same Unix user, SQLite only). The interface is full screen: the conversation scrolls above an input box and status bar pinned to the bottom (wheel, PgUp/PgDn, Ctrl+Home/Ctrl+End; dragging copies text and a double click a word, with OSC 52 or through `tmux load-buffer` inside tmux; Shift or Option keeps the terminal's own selection), and on exit the session's conversation is printed into the normal screen. `NO_COLOR` or `TERM=dumb` gives plain appended text instead. When input is not a terminal, an agent defined in code runs in its SDK's line chat.

In the input box, `/` at the start of a message lists commands, `@path` attaches a file and `%path` a notebook document; Tab completes all three. `/clear` starts a new chat and keeps the agent's memory and notebook; `/clear all` erases them too. `/detach` leaves the terminal and keeps the agent running; `/exit` during a turn lets it finish in the background, and otherwise ends the agent. `/agents` lists running agents. A saved config file, stored key or project `.borril` file reaches a running agent within seconds.

## JSON agent file

```json
{
  "name": "coach",
  "model": "openai/gpt-6.3-astra",
  "purpose": "Help the user train for their first half marathon.",
  "instructions": "Plan weekly runs and adjust them to how the user feels.",
  "switchable_models": ["anthropic/claude-opus-5-5"],
  "plugins": ["python"],
  "skills": ["skills"],
  "max_steps": 20
}
```

`name` and `model` (with a `/`) are required. `plugins` may name `python`, `web` and `sandbox`. The file is checked strictly: an unknown key (`unknown key '…'; expected one of name, model, ...`), a wrongly typed field or a `switchable_models` entry without a `/` is an error. Full format: https://borril.com/docs/reference/agent-file.

For tools of your own, write the agent in code instead: a Python file that defines a module-level `Agent` with its `@tool` functions, or a TypeScript or JavaScript file that exports one, runs with `borril run` and `borril repl` unchanged (`--agent NAME` picks one when it defines several).

## borril agents

```text
borril agents running [--json]
borril agents attach <ID>
borril agents stop <ID>... | --all
borril agents list [OPTIONS] [FILE]       --db <PATH>  --python <PATH>  --node <PATH>  --json
borril agents show [OPTIONS] <FILE|NAME>  --user <ID>  --db <PATH>  --python <PATH>  --node <PATH>  --json
borril agents history [OPTIONS] <FILE|NAME>  --user <ID>  --db <PATH>  --python <PATH>  --node <PATH>  --json  -n, --last <N> (default 10)
```

`ID` is the start of an id from `running`, or the name of the folder the agent was started in or of its project. `run`, `chat -m` and `agent -m` can't join a running agent: they exit 2 at once and name the `attach` and `stop` commands for it.

`list`, `show` and `history` read without the lock and change nothing. `NAME` is an agent name such as `support` (with `--db`) or `chat`. Example for an app's database:

```sh
borril agents list --db support.db
borril agents show support --user user-42 --db support.db
borril agents history support --user user-42 --db support.db --last 5
```

`list` columns: `AGENT USER STATUS LAST ACTIVE ENTRIES COST WAITING FOR`. A suspended session shows `waiting` and the interaction kind. Postgres databases are not supported here.

`borril agents delete <FILE|NAME> [--user ID --write | --all-users] [-y]` is the one subcommand that changes a database. It deletes the agent's conversation, memory, schedules, approvals, artifacts, usage records and subagents, never the agent file, and cannot be undone. It asks first; pass `--yes` when stdin is not a terminal. When another process holds the database, it deletes through that process if it runs the agent, otherwise it exits 2.

## borril doctor

```text
borril doctor [OPTIONS]
      --json              Print the report as JSON
      --python <PATH>     Python interpreter to check
      --node <PATH>       Node.js to check
      --db <PATH>         Database path to check (default: the chat database)
      --profile <PROFILE> development or production (default: BORRIL_PROFILE, then the config file, then development)
      --config <PATH>     Config file to check (default: BORRIL_CONFIG, else ~/.config/borril/borril.toml)
```

Prints versions and protocol (binary, Python SDK, and Node.js with the TypeScript SDK of the current directory), profile, config, database schema, sandbox, effective limits with their source, the key store (`keychain` or `file`), providers (`ready`/`off` from the credential store, never values), key variables it ignored, and a `problems` list (including a `session bus` warning when D-Bus listens on an abstract socket the sandbox can't hide). `fail` lines break agents; `warn` lines affect some uses. A missing Node.js is a problem only when `--node` or `BORRIL_NODE` names one. Exits 1 when a check fails. Doctor connects to the MCP servers the config file names, so it makes network requests.

## borril chat and borril agent (briefly)

- `borril chat [-m MESSAGE] [--user ID] [--write] [--temp] [--model PROVIDER/MODEL] [--db PATH] [--json|--jsonl] [--approve|--reject REASON] [--answer ...] [--usage]`: the built-in personal agent; default model `$BORRIL_MODEL`, else `anthropic/claude-sonnet-5-5`; data in `chat.db`.
- `borril agent [-m MESSAGE] [--model ...] [--effort none|low|medium|high|max|adaptive] [--mode ask|accept-edits|auto|allow-all|plan] [--plan] [--no-sandbox] [--db PATH] ...`: the coding agent for the current git work tree; one conversation per user per project, kept under `$BORRIL_HOME/projects`; a second terminal attaches to the running agent. Settings come from the `[agent]` table of the config file (`BORRIL_CONFIG`, else `~/.config/borril/borril.toml`). `accept-edits` is a mode of this command only. In every mode `.env` files show with secret values masked and files such as `~/.ssh` are refused, unless `[agent]` says otherwise.
- `--theme THEME` on `run`, `repl`, `chat` and `agent` sets the terminal colours (default: `$BORRIL_THEME`, then `[ui] theme`, then `ansi`).
