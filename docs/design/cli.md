## The CLI runs agents defined in code

**Decision.** `borril run` and `borril repl` use the `Agent` a Python file defines. The only other format is a small JSON file for agents with no code: a name, a model, a purpose, instructions, skill directories, built-in plugins, `switchable_models` and `max_steps`, and no tools. `run` maps each turn outcome to a fixed exit status, and the same file, user and database name the same durable instance on every run. `borril doctor` reads the model catalog the linked runtime loads, names credential variables without their values and replaces any secret value that appears in its report, in text and with `--json`.

**Why.** A second configuration format would drift from the code that hosts ship. Scripts and CI branch on the exit status, so a turn waiting for approval has to be distinguishable from a failure. Reading the catalog from the runtime keeps `doctor` truthful without a copy of the catalog elsewhere. Doctor output gets pasted into bug reports, so it must be safe to share.

**Code.** [crates/borril-cli/src/agent_file.rs](../../crates/borril-cli/src/agent_file.rs), [crates/borril-cli/src/main.rs](../../crates/borril-cli/src/main.rs), [sdk/python/borril/_clihost.py](../../sdk/python/borril/_clihost.py)

## The `borril` command is one native binary with a strict parser

**Decision.** There is one `borril` command, the native binary; the Python SDK installs none. Its arguments are parsed with `clap`: each command accepts only its own flags, has its own `--help`, and suggests the nearest name on a typo, and `borril completions SHELL` prints a completion script. A one-turn message comes only from `-m/--message` or from piped stdin, and a stray word is a usage error with exit status 2. A turn on an agent that is already waiting for approval reports the suspension with exit status 3 instead of sending the message.

**Why.** Two commands with one name behaved differently depending on `PATH`, and the Python one paid Python's start-up on every call, so the SDK keeps only the host half the binary starts. A message taken from leftover positional words let `borril chat list` send "list" to a persistent agent that remembers it; asking for the message by flag means a typo can never reach an agent, and a hand-written parser that accepted every flag on every command could not catch that. Sending a message past a pending approval would queue it behind a decision the caller has not seen.

**Code.** [crates/borril-cli/src/cli.rs](../../crates/borril-cli/src/cli.rs), [crates/borril-cli/src/main.rs](../../crates/borril-cli/src/main.rs)

## One-turn commands stream JSON lines in the wire's event shape

**Decision.** `borril run`, `agent` and `chat` take `--jsonl` beside `--json`, and the two exclude each other. With `--jsonl`, stdout carries only JSON objects, one per line and flushed per line: a `start` line, then each event as `{"type":"event","event":...}` where `event` is what the daemon's `agent.event` notification would carry, then a `result` line holding every field of the `--json` report. A run that fails before its turn prints an `error` line, and with `--json` that same object as its only output, and keeps its exit status, and a turn that pauses for approval still exits 3.

**Why.** Scripts, CI and other harnesses need to follow a turn while it runs, and `--json` reports only at the end. A third event format would drift from the one wire clients already parse, so the CLI passes events through the daemon's own classification, which also keeps its filtering and cleaning, and the redaction the runtime applies before any client sees an event. Nesting events under `event` keeps their tags from ever colliding with the line types, and a `result` equal to the `--json` report lets a consumer switch without losing anything.

**Code.** [crates/borril-cli/src/jsonl.rs](../../crates/borril-cli/src/jsonl.rs), [crates/borril-cli/src/main.rs](../../crates/borril-cli/src/main.rs)

## The terminal runs the runtime, and Python only hosts the agent

**Decision.** The `borril` command is a native binary that links the daemon and draws the chat itself. For an agent in a Python file it starts Python as a child, and that child is the daemon's host: it loads the file, registers the agent and serves its tools over the child's stdin and stdout. Before loading the file the child sets those descriptors aside and points stdout at stderr, whose lines the chat shows dimmed. The child's first line is a handshake that names the template, the user and the daemon flags the `Agent` would have started `borrild` with, such as its database. `agent.repl()` runs the same arrangement the other way round: Python starts `borril attach` with two pipes, sends the same handshake and serves the agent. It hands over only when both streams are terminals, the agent has not started and starts its own daemon, and the binary is installed. Otherwise, or with `BORRIL_REPL=python`, the `input()` chat in Python runs. An agent in a JSON file, or one embedded in a Rust host, needs no Python.

**Why.** Python's start-up and imports take over 100 ms before a Python chat can draw anything. The native chat draws its prompt within a few milliseconds and keeps what the user types until the agent is registered. A second `borril repl` on the same database attaches to the first as a client, and the Python child it started exits, because the owner already serves the tools. Approvals go through the same suspended turns any host sees, rendered and answered in the terminal by `TerminalApprover`, so attached terminals share the owner's approvals and need no separate approval channel or authority of their own. `borril run FILE.py` still pays Python's start-up, because the tools live there. The interface strips control and escape sequences from all model, tool and host text before printing it, so that text cannot move the cursor or rewrite the screen.

**Consequences.** Session commands typed during a turn, such as `/compact` or `/undo`, wait until the agent has no running or queued turn, because the user means the conversation as it stands once the reply ends.

**Code.** [crates/borril-cli/src/host.rs](../../crates/borril-cli/src/host.rs), [sdk/python/borril/_clihost.py](../../sdk/python/borril/_clihost.py), [crates/borril-cli/src/agent_file.rs](../../crates/borril-cli/src/agent_file.rs)

## The terminal draws inline, in frames

**Decision.** The chat writes into the terminal's own scrollback and redraws only a live region at the bottom: the reply still streaming, running tool calls, the input, its completion menu and a status bar. Changes are coalesced into frames at a small fixed interval, each wrapped in synchronized output and redrawn from the first row that changed. Markdown is rendered as it streams from whole lines only: a block of prose is held until it ends, and code is highlighted line by line, so a reply split anywhere renders exactly as it does whole. Tool calls are compact blocks of a header, a few lines of output or a short diff, printed in the order the calls were made; Ctrl+O or `/expand` prints one again in full. Live events and stored history go through the same transcript code, which is why tool details are stored with history entries: a terminal that attaches, reopens or misses events draws the same blocks. A dumb terminal or `NO_COLOR` gets plain appended text with no colours and no cursor movement.

**Why.** Inline output keeps what every terminal already does well: native scrollback, search, selection and copy, and output that survives the program exiting. A full-screen view owns the screen and must reimplement all of that, so it comes second, behind the same renderer interface, for views that need it. Frames bound the redraw rate whatever the token rate, and synchronized output stops partial frames from flickering; terminals that do not know the mode ignore it. Holding prose until its block ends costs a moment of latency, shown live in the region meanwhile, and buys output that never has to be retracted from scrollback.

**Consequences.** Every string from the model, a tool, the host or another client is cleaned of control and escape sequences, and of bidirectional overrides, before it is styled, and again where text reaches the terminal, including entities Markdown decodes. Links print their URL beside their text, never as a hidden OSC 8 target, so what the user sees is where a link goes. A mentioned file is sent as a text attachment wrapping its contents, and an image as an image attachment: both reach every provider, and the message stays as the user typed it.

Markdown uses pulldown-cmark and highlighting uses syntect with its pure-Rust regex engine, mapping grammar scopes onto the theme's sixteen ANSI colours so code stays readable on light and dark terminals; its grammars load on the first code block. Diffs come from the tools' stored unified diffs, and `similar` makes the preview an approval shows from an edit's arguments. The release image is cross-compiled, so these add no native libraries.

**Code.** [crates/borril-cli/src/ui.rs](../../crates/borril-cli/src/ui.rs), [crates/borril-cli/src/screen.rs](../../crates/borril-cli/src/screen.rs), [crates/borril-cli/src/transcript.rs](../../crates/borril-cli/src/transcript.rs)

## Providers are connected from the terminal, not exported

**Decision.** The CLI sets up model providers itself. `borril connect PROVIDER` stores a key read from stdin, `--list` names what is stored without values and `--remove` forgets a provider; `/connect` in the chat opens the same provider picker and masked key prompt, registers the provider on the running runtime and switches to one of its models when the current model's provider has no credentials. When the model's provider has none at start in a terminal, the same flow runs before the agent opens; a run that is not interactive fails with status 2 and names `borril connect`. A key is never an argument of `/connect` and a line that tries one is neither run nor kept in the input history. An attached terminal refuses `/connect`, because the runtime and its providers live in the other process. Where keys are kept and why the environment is ignored is in [secrets-and-sandbox.md](secrets-and-sandbox.md).

**Why.** Every comparable harness lets a person paste a key once and go, and exiting with an error that asks them to export a variable put the key exactly where a command could read it. Reusing one flow for the first run, `/connect` and the import of an exported key keeps the behaviour and the protections the same on every path. Sending a key over the attach socket would hand it to a process the person did not start this session from.

**Consequences.** The catalog has no default model per provider, so switching takes the coding agent's default when it belongs to the provider and otherwise the provider's first catalog model; a provider whose catalog entry lists no models, such as a local server, asks for `/model`. A model chosen on the first run lasts for that run only.

**Code.** [crates/borril-cli/src/connect.rs](../../crates/borril-cli/src/connect.rs), [crates/borril-cli/src/ui.rs](../../crates/borril-cli/src/ui.rs), [crates/borril-cli/src/main.rs](../../crates/borril-cli/src/main.rs)

## `borril chat` is the personal preset with no file

**Decision.** `borril chat` runs `AgentDef::personal` in the native binary with no Python and no agent file. It keeps each user's conversation in a fixed per-user database under Borril's data directory, with the directory created private to the user. The model is `--model`, else `BORRIL_MODEL`, else the Anthropic default, and in a terminal it asks for that provider's credentials when none are stored, while a one-turn run stops before its first turn. With `-m`, piped input, or `--approve`/`--reject` it runs one turn and exits like `borril run`.

**Why.** A personal agent is useful only if it remembers, so the database lives in a fixed per-user place rather than the working directory, and opening the login name's agent by default means every `borril chat` continues the same conversation. Failing early on missing credentials gives an actionable message instead of a provider error mid-turn.

**Code.** [crates/borril-cli/src/main.rs](../../crates/borril-cli/src/main.rs), [crates/borril-runtime/src/agent_def.rs](../../crates/borril-runtime/src/agent_def.rs)

## In the CLI an agent is a definition and a user

**Decision.** `borril repl`, `run` and `chat` open the agent of one definition (a Python or JSON file, or the personal preset) for one user, the instance key, and that agent keeps one continuous conversation that compaction shortens and nothing restarts. The user is `--user ID`, else the login name from `USER` or `LOGNAME`. The CLI hides the runtime's `/new` and `/fork` and has no `/sessions` or `/resume`; `/clear` asks for confirmation, then deletes that user's conversation and memory, and the same agent continues empty. Opening an agent shows its last few exchanges, a marker when earlier history was summarized, any pending approval, and a header naming the agent, the user, where the user came from and the database. Conversations stored under older keys, such as `default`, are not migrated and stay reachable with `--user`.

**Why.** Hosts embed one agent per user, so the terminal shows the same shape a product does instead of a pile of numbered conversations nobody can tell apart. The login name is a stable default that needs no configuration, and reading it from the environment keeps libc out of the CLI. Showing where an agent came from and what it last said makes it obvious which conversation a command continues.

**Consequences.** Sending to a user other than your own login name, by message, approval or `/clear`, needs `--write`. Without it `repl` opens that agent read-only, showing its history and status and refusing input, and `run` and `chat` exit with status 2. With it the header says the conversation being written into is someone else's. `--temp` runs in memory, keeps nothing and needs no `--write`.

Developers open their end users' agents to debug them, and a mistyped `--user` should not put words in a customer's conversation; one flag makes that intent explicit while reading stays free. A throwaway run that keeps nothing cannot harm anyone's data.

A file agent that names no database, run without `--db`, keeps its users in a database beside the file, or under `$BORRIL_HOME` when it is set. Its lock, WAL and sandbox files sit beside it, and the first run that creates it prints a hint to add `*.borril.db*` to `.gitignore`.

An in-memory default forgot every conversation at exit, which contradicts an agent that remembers. A path derived from the file needs no flag, keeps a project's agents with the project, and makes every command on the same file find the same database. `BORRIL_HOME` serves read-only checkouts and people who keep state out of source trees.

**Code.** [crates/borril-cli/src/main.rs](../../crates/borril-cli/src/main.rs), [crates/borril-cli/src/identity.rs](../../crates/borril-cli/src/identity.rs), [crates/borril-cli/src/ui.rs](../../crates/borril-cli/src/ui.rs)
