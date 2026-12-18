# The borril CLI while developing

`borril` runs agents defined in files, inspects databases, and checks the setup. It never needs a host program. Flags below follow `--help` (v0.3); some descriptions are shortened. Docs: https://borril.com/docs/cli.

## Commands

| Command | Use it to |
| --- | --- |
| `borril run FILE` | Run one turn of an agent file and exit. Scriptable. |
| `borril repl FILE` | Chat with an agent file in the terminal. |
| `borril agents list\|show\|history` | Read a database without changing it, even while a host serves it. |
| `borril doctor` | Check the Python SDK, provider credentials, database, profile and sandbox. |
| `borril chat` | Talk to the built-in personal agent (no file). |
| `borril agent` | The built-in coding agent for the current project. |
| `borril completions SHELL` | Print a completion script (`bash`, `elvish`, `fish`, `powershell`, `zsh`). |

`FILE` is `FILE.py`, `FILE.py:VARIABLE` or `FILE.json`. A Python file is loaded with the interpreter from `--python`, else `$BORRIL_PYTHON`, the active virtual environment, or `python3`; that interpreter must import `borril`.

## Users and databases

- An agent is a definition plus a user, with one conversation per user. `--user <ID>` picks the user (default: your login name). Sending to another user's agent needs `--write`, otherwise: `borril: ana is not your login name, so its agent is read-only; pass --write to send to ana's agent` (exit 2).
- `--temp`: run in memory, keep nothing.
- Database: the agent's own `db`, else `--db`, else `STEM.borril.db` beside the file (or `$BORRIL_HOME/STEM.borril.db` when `BORRIL_HOME` is set). Add `*.borril.db*` to `.gitignore`.
- Chat and coding-agent data live under `$BORRIL_HOME`, else `$XDG_DATA_HOME/borril`, else `~/.local/share/borril`. Point `BORRIL_HOME` at a scratch directory when experimenting.

## borril run

```text
borril run [OPTIONS] <FILE>
  -m, --message <MESSAGE>        The message (default: read stdin)
      --user <ID>                The user whose agent to open (default: your login name)
      --write                    Allow sending to another user's agent
      --temp                     Keep nothing: run in memory and leave no database
      --agent <NAME>             The Agent variable in a Python file
      --model <PROVIDER/MODEL>   Model as provider/model, overriding the agent's
      --db <PATH>                Database to keep users in (default: the agent's own, else STEM.borril.db beside the file)
      --python <PATH>            Python interpreter (default: $BORRIL_PYTHON, the active virtual environment, or python3)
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

Exit status (run, and chat/agent with a message): `0` completed, `1` failed, `2` usage or configuration error, `3` waits for a person (resume with `--approve`, `--reject`, or `--answer`), `130` interrupted.

`--json` prints one object with `status` (`completed`, `suspended`, ...), `text`, `output`, `cost_usd`, `usage`, `instance_id`, `turn_id`, and for a suspension `interaction_id`, `kind`, `prompt`, `payload` and `dialog`. `--jsonl` prints `{"type":"start",...}`, then `{"type":"event","event":{...}}` per event (the same events the daemon sends to SDKs), then `{"type":"result",...}` with the `--json` fields; a failure before the turn prints `{"type":"error","message":...}`.

Approval loop from a script:

```sh
borril run support.py -m "Refund order A-1042, it arrived broken." --json   # exit 3, status "suspended"
borril run support.py --approve                                            # or: --reject "Wait for the photo."
```

## borril repl

```text
borril repl [OPTIONS] <FILE>
      --user <ID> --write --temp --agent <NAME> --model <PROVIDER/MODEL> --db <PATH> --python <PATH> --no-reasoning --no-tools
```

Opens the agent, shows the last exchanges and continues the conversation. If a host process already owns the database, the terminal attaches to it (same Unix user, SQLite only).

## JSON agent file

```json
{
  "name": "coach",
  "model": "anthropic/claude-sonnet-5-5",
  "purpose": "Help the user train for their first half marathon.",
  "instructions": "Plan weekly runs and adjust them to how the user feels.",
  "switchable_models": ["anthropic/claude-opus-4-5"],
  "plugins": ["python"],
  "skills": ["skills"],
  "max_steps": 20
}
```

`name` and `model` (with a `/`) are required. `plugins` may name only `python`, `web` and `sandbox`. Unknown keys and mistyped optional fields are ignored silently, so check spelling. Full format: https://borril.com/docs/reference/agent-file.

## borril agents

```text
borril agents list [OPTIONS] [FILE]       --db <PATH>  --python <PATH>  --json
borril agents show [OPTIONS] <FILE|NAME>  --user <ID>  --db <PATH>  --python <PATH>  --json
borril agents history [OPTIONS] <FILE|NAME>  --user <ID>  --db <PATH>  --python <PATH>  --json  -n, --last <N> (default 10)
```

Reads without the lock and changes nothing. `NAME` is an agent name such as `support` (with `--db`) or `chat`. Example for an app's database:

```sh
borril agents list --db support.db
borril agents show support --user user-42 --db support.db
borril agents history support --user user-42 --db support.db --last 5
```

`list` columns: `AGENT USER STATUS LAST ACTIVE ENTRIES COST WAITING FOR`. A suspended session shows `waiting` and the interaction kind. Postgres databases are not supported here.

## borril doctor

```text
borril doctor [OPTIONS]
      --json              Print the report as JSON
      --python <PATH>     Python interpreter to check
      --db <PATH>         Database path to check (default: the chat database)
      --profile <PROFILE> development or production (default: BORRIL_PROFILE, then the config file, then development)
      --config <PATH>     Config file to check (default: BORRIL_CONFIG)
```

Prints versions and protocol (binary and Python SDK), profile, config, database schema, sandbox, effective limits with their source, providers (`ready`/`off`, each env var `set`/`unset`, never values) and a `problems` list. `fail` lines break agents; `warn` lines affect some uses. Exits 1 when a check fails. Run it with the same environment and config as the daemon.

## borril chat and borril agent (briefly)

- `borril chat [-m MESSAGE] [--user ID] [--write] [--temp] [--model PROVIDER/MODEL] [--db PATH] [--json|--jsonl] [--approve|--reject REASON] [--answer ...] [--usage]`: the built-in personal agent; default model `$BORRIL_MODEL`, else `anthropic/claude-sonnet-5-5`; data in `chat.db`.
- `borril agent [-m MESSAGE] [--model ...] [--effort none|low|medium|high|max|adaptive] [--mode ask|accept-edits|auto|allow-all|plan] [--plan] [--no-sandbox] [--db PATH] ...`: the coding agent for the current git work tree; one conversation per user per project; settings from the `[agent]` table of the file `BORRIL_CONFIG` names. `accept-edits` is a mode of this command only.
