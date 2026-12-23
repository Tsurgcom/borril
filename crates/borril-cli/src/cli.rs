//! The command line the `borril` binary accepts.

use clap::{Args, Parser, Subcommand, ValueHint};
use clap_complete::Shell;
use std::path::PathBuf;

/// The Borril wordmark, drawn from its typeface one pixel per half block.
pub const WORDMARK: &str = "\
██████▄                       ██ ██
██   ██ ▄█████▄ ██▄██▄ ██▄██▄ ▄▄ ██
██████▄ ██   ██ ██▀ ▀  ██▀ ▀  ██ ██
██   ██ ██   ██ ██     ██     ██ ██
██████▀ ▀█████▀ ██     ██     ██ ██";

const LONG_ABOUT: &str = "\
Run, chat with and inspect Borril agents.

An agent is a definition (a Python, TypeScript, JavaScript or JSON file, or the built-in
personal agent) plus a user, and it keeps one continuous conversation in a database. Start
with `borril chat`, the coding agent in a project with `borril agent`, or an agent file with
`borril repl FILE`. Leave a chat with /detach to keep its agent running in the background, and
list what runs with `borril agents running`.

Examples:
  borril connect anthropic
  borril chat
  borril agent
  borril repl support.py
  borril run support.ts -m \"Summarize this log\"";

const EXIT_STATUS: &str = "\
Exit status of run, agent -m and chat -m:
  0    the turn completed
  1    the turn failed
  2    usage or configuration error
  3    the turn waits for a person: resume it with --approve or --reject, or answer its
       question with --answer or --answer-text
  130  interrupted";

const FILE_DB: &str = "\
Unless the agent names its own database or --db is given, a file agent keeps its users in
STEM.borril.db beside the file, or in $BORRIL_HOME/STEM.borril.db when BORRIL_HOME is set.
Keep it out of git with a `*.borril.db*` line in .gitignore.";

const AGENT_MODES: &str = "\
Modes of borril agent:
  ask           reads and searches in the project run; edits, commands, writes outside the
                project and reads outside it ask (the default)
  accept-edits  as ask, and edits inside the project run too
  auto          a judge model decides what ask would put to you
  allow-all     everything runs, except what a rule asks for, a fetch of a private address
                and a call that would send a secret
  plan          reads and proposes a plan; nothing changes until you approve it
In every mode, .env files show with secret values masked as *** and other secret files such as
~/.ssh are refused, unless [agent] says otherwise.";

/// The `borril` command line.
#[derive(Debug, Parser)]
#[command(
    name = "borril",
    version,
    disable_version_flag = true,
    arg(clap::Arg::new("version").long("version").short('V').visible_short_alias('v').action(clap::ArgAction::Version).help("Print version")),
    about = "Run, chat with and inspect Borril agents",
    long_about = LONG_ABOUT,
    after_help = EXIT_STATUS,
    arg_required_else_help = true
)]
pub struct Cli {
    /// The command to run.
    #[command(subcommand)]
    pub command: Command,
}

/// A `borril` command.
#[derive(Debug, Subcommand)]
pub enum Command {
    /// Chat with an agent defined in a file
    #[command(
        long_about = "Chat with an agent defined in a file.\n\n\
            Opens your agent, shows the last exchanges and continues the conversation. When \
            input is not a terminal, an agent defined in code runs in its SDK's line chat.\n\n\
            Python runs .py files; Node.js 22.18 or later runs .ts, .mts, .js, .mjs and .cjs \
            files, in a project that has the borril npm package installed.",
        after_long_help = FILE_DB
    )]
    Repl(ReplArgs),
    /// Run one turn of an agent defined in a file
    #[command(
        long_about = "Run one turn of an agent defined in a file and stream it.\n\n\
            The message comes from -m or from stdin, and continues the user's conversation.",
        after_help = EXIT_STATUS,
        after_long_help = format!("{FILE_DB}\n\n{EXIT_STATUS}")
    )]
    Run(RunArgs),
    /// Talk to the built-in personal agent
    #[command(
        long_about = "Talk to the built-in personal agent, which needs no file.\n\n\
            In a terminal this opens the chat. With -m, piped input or a reply flag \
            (--approve, --reject, --answer, --answer-text) it runs one turn and exits.\n\n\
            It keeps its users in $BORRIL_HOME/chat.db, else $XDG_DATA_HOME/borril/chat.db, \
            else ~/.local/share/borril/chat.db. A conversation from before --user existed is \
            under the user `default`: open it with --user default --write.",
        after_help = EXIT_STATUS
    )]
    Chat(ChatArgs),
    /// Run the coding agent in this project
    #[command(
        long_about = "Run the coding agent in the project the current directory belongs to: \
            the top of its git work tree, else the directory itself.\n\n\
            In a terminal this opens the agent; when another terminal already runs it for \
            this project, this one attaches. With -m, piped input or a reply flag \
            (--approve, --reject, --answer, --answer-text), it runs one turn and exits, and \
            fails at once while another process holds the project.\n\n\
            Each user has one conversation per project, kept under $BORRIL_HOME/projects, \
            else $XDG_DATA_HOME/borril/projects, else ~/.local/share/borril/projects. \
            Settings come from the [agent] table of the file BORRIL_CONFIG names, then \
            these flags.\n\n\
            Examples:\n  borril agent\n  borril agent --plan\n  \
            borril agent -m \"Fix the failing test\"",
        after_help = format!("{AGENT_MODES}\n\n{EXIT_STATUS}")
    )]
    Agent(CodingArgs),
    /// Manage running agents, and inspect or delete stored ones
    #[command(
        subcommand,
        long_about = "Manage running agents, and inspect or delete stored ones.\n\n\
            running, attach and stop deal with the agents that run now. list, show and history change nothing and read the database without its lock, \
            so they work while a host serves it. delete is the one subcommand that changes a database."
    )]
    Agents(AgentsCommand),
    /// Check the setup, without showing secrets
    #[command(
        long_about = "Check the setup: the Python SDK, the TypeScript SDK of the current \
            directory, the model providers that have credentials, the database and the \
            sandbox. Credentials are named, never shown. \
            It reads the config file borril agent applies (--config, else BORRIL_CONFIG, \
            else ~/.config/borril/borril.toml or its $XDG_CONFIG_HOME equivalent) and \
            connects to the MCP servers it configures, so it makes network requests. \
            Exits with 1 when a check fails."
    )]
    Doctor(DoctorArgs),
    /// Upgrade borril, borrild and the selected Python environment from a GitHub release
    Upgrade(UpgradeArgs),
    /// Store a model provider's API key
    #[command(
        long_about = "Store a model provider's API key, or a local provider's base URL, in \
            Borril's credential store.\n\n\
            The key is read from stdin, one line, never from the command line; in a terminal \
            it is not echoed. It goes to the OS keychain when one answers, else to \
            credentials.toml in Borril's data directory ($BORRIL_HOME, else \
            $XDG_DATA_HOME/borril, else ~/.local/share/borril), a file only you can read. \
            borril reads provider keys only from this store, never from the environment.\n\n\
            Without PROVIDER, a terminal shows the providers to choose from. The last choice \
            adds the providers of provider-soup, a separate program that keeps their keys \
            itself; `borril connect soup` goes straight to it.",
        after_help = "Examples:\n  borril connect\n  borril connect anthropic\n  \
            pass show anthropic | borril connect anthropic\n  \
            borril connect ollama --base-url http://127.0.0.1:11434/v1\n  \
            borril connect --list\n  borril connect --remove anthropic"
    )]
    Connect(ConnectArgs),
    /// Update the list of models and prices, or go back to the built-in one
    #[command(
        subcommand,
        long_about = "Update the list of models and prices, or go back to the built-in one.\n\n\
            Borril ships with a list of models and their prices, which it uses to count spend. \
            An update adds the models released since and applies price changes. It takes effect \
            in every session, daemon and SDK app of this user that starts afterwards. It never \
            changes where requests go, and a newer Borril release replaces it."
    )]
    Models(ModelsCommand),
    /// Print a shell completion script
    #[command(long_about = "Print a completion script for SHELL to stdout.\n\n\
            For example: borril completions bash > ~/.local/share/bash-completion/completions/borril")]
    Completions {
        /// The shell to complete for.
        shell: Shell,
    },
    /// Serve the chat to a Python or Node.js host over two descriptors
    #[command(hide = true)]
    Attach(AttachArgs),
}

/// Whose agent to open and how.
#[derive(Clone, Debug, Args)]
pub struct UserArgs {
    /// The user whose agent to open (default: your login name)
    #[arg(long, value_name = "ID")]
    pub user: Option<String>,
    /// Allow sending to another user's agent
    #[arg(long)]
    pub write: bool,
    /// Keep nothing: run in memory and leave no database
    #[arg(long, conflicts_with = "db")]
    pub temp: bool,
}

/// Flags of `borril chat`.
#[derive(Debug, Args)]
pub struct ChatArgs {
    /// Send MESSAGE as one turn and exit (default: read piped stdin)
    #[arg(short, long, value_name = "MESSAGE", allow_hyphen_values = true)]
    pub message: Option<String>,
    /// Whose agent to open.
    #[command(flatten)]
    pub who: UserArgs,
    /// Model as provider/model (default: $BORRIL_MODEL, else anthropic/claude-sonnet-5-5)
    #[arg(long, value_name = "PROVIDER/MODEL")]
    pub model: Option<String>,
    /// Database to keep the conversation in (default: the chat database)
    #[arg(long, value_name = "PATH", value_hint = ValueHint::FilePath)]
    pub db: Option<String>,
    /// One-turn options.
    #[command(flatten)]
    pub turn: TurnArgs,
    /// Display options.
    #[command(flatten)]
    pub display: DisplayArgs,
}

/// Flags of `borril agent`.
#[derive(Clone, Debug, Args)]
pub struct CodingArgs {
    /// Send MESSAGE as one turn and exit (default: read piped stdin)
    #[arg(short, long, value_name = "MESSAGE", allow_hyphen_values = true)]
    pub message: Option<String>,
    /// Whose agent to open.
    #[command(flatten)]
    pub who: UserArgs,
    /// Model as provider/model (default: [agent] model, else $BORRIL_MODEL, else
    /// anthropic/claude-sonnet-5-5)
    #[arg(long, value_name = "PROVIDER/MODEL")]
    pub model: Option<String>,
    /// Reasoning effort: none, low, medium, high, max or adaptive
    #[arg(long, value_name = "EFFORT")]
    pub effort: Option<String>,
    /// What runs without asking: ask, accept-edits, auto, allow-all or plan (default: ask)
    #[arg(long, value_name = "MODE")]
    pub mode: Option<String>,
    /// Start in plan mode: read and propose, change nothing until a plan is approved
    #[arg(long)]
    pub plan: bool,
    /// Run bash without the bubblewrap sandbox
    #[arg(long)]
    pub no_sandbox: bool,
    /// Run without the notebook, the documents the agent keeps as `%/...`
    #[arg(long)]
    pub no_notebook: bool,
    /// Database to keep the conversation in (default: the project's)
    #[arg(long, value_name = "PATH", value_hint = ValueHint::FilePath)]
    pub db: Option<String>,
    /// One-turn options.
    #[command(flatten)]
    pub turn: TurnArgs,
    /// Display options.
    #[command(flatten)]
    pub display: DisplayArgs,
}

/// Flags of `borril run`.
#[derive(Debug, Args)]
pub struct RunArgs {
    /// The agent: FILE.py, FILE.ts, FILE.js or FILE.json; FILE.py:NAME picks one of several
    #[arg(value_name = "FILE", value_hint = ValueHint::FilePath)]
    pub file: String,
    /// The message (default: read stdin)
    #[arg(short, long, value_name = "MESSAGE", allow_hyphen_values = true)]
    pub message: Option<String>,
    /// Whose agent to open.
    #[command(flatten)]
    pub who: UserArgs,
    /// Agent options.
    #[command(flatten)]
    pub agent: AgentArgs,
    /// One-turn options.
    #[command(flatten)]
    pub turn: TurnArgs,
    /// Display options.
    #[command(flatten)]
    pub display: DisplayArgs,
}

/// Flags of `borril repl`.
#[derive(Debug, Args)]
pub struct ReplArgs {
    /// The agent: FILE.py, FILE.ts, FILE.js or FILE.json; FILE.py:NAME picks one of several
    #[arg(value_name = "FILE", value_hint = ValueHint::FilePath)]
    pub file: String,
    /// Whose agent to open.
    #[command(flatten)]
    pub who: UserArgs,
    /// Agent options.
    #[command(flatten)]
    pub agent: AgentArgs,
    /// Display options.
    #[command(flatten)]
    pub display: DisplayArgs,
}

/// How to load an agent from a file.
#[derive(Debug, Args)]
pub struct AgentArgs {
    /// The Agent to use: a variable of a Python file, or an export of a TypeScript or
    /// JavaScript one
    #[arg(long, value_name = "NAME")]
    pub agent: Option<String>,
    /// Model as provider/model, overriding the agent's
    #[arg(long, value_name = "PROVIDER/MODEL")]
    pub model: Option<String>,
    /// Database to keep users in (default: the agent's own, else STEM.borril.db beside the file)
    #[arg(long, value_name = "PATH", value_hint = ValueHint::FilePath)]
    pub db: Option<String>,
    /// Python interpreter (default: $BORRIL_PYTHON, the active virtual environment, the
    /// nearest .venv, or python3)
    #[arg(long, value_name = "PATH", value_hint = ValueHint::ExecutablePath)]
    pub python: Option<PathBuf>,
    /// Node.js that runs a TypeScript or JavaScript FILE (default: $BORRIL_NODE, or node)
    #[arg(long, value_name = "PATH", value_hint = ValueHint::ExecutablePath)]
    pub node: Option<PathBuf>,
}

fn jsonl_long_help() -> String {
    format!(
        "Stream the turn as JSON lines: stdout holds only JSON objects, one per \
         line, each flushed as it is written.\n\n\
         The first line is {{\"type\":\"start\"}} with agent, user, model, \
         protocol_version and borril_version. Each event follows as \
         {{\"type\":\"event\",\"event\":{{...}}}}, where event is exactly what the daemon's \
         agent.event notification carries: the same events, with the same redaction \
         and cleaning; message_delta events stream the reply as it arrives. The last \
         line is {{\"type\":\"result\"}} with every field of the --json report. A turn that \
         waits for approval ends on a result whose status is \"suspended\", and borril \
         exits 3 as with --json. A run that fails before its turn prints \
         {{\"type\":\"error\",\"message\":...}} instead, with the usual exit status. See the \
         protocol reference for event fields.\n\n\
         Example start line:\n\
         {{\"type\":\"start\",\"agent\":\"coder\",\"user\":\"ada\",\"model\":\"{}\",\"protocol_version\":\"{}\",\"borril_version\":\"{}\"}}",
        borril_agent::DEFAULT_MODEL,
        borrild::wire::PROTOCOL_VERSION,
        env!("CARGO_PKG_VERSION"),
    )
}

/// Options of a single turn.
#[derive(Clone, Debug, Args)]
pub struct TurnArgs {
    /// Print the result as one JSON object
    #[arg(
        long,
        long_help = "Print the result as one JSON object. A run that fails before its turn \
                     prints {\"type\":\"error\",\"message\":...} instead, with the usual exit status."
    )]
    pub json: bool,
    /// Stream the turn as JSON lines
    #[arg(long, conflicts_with = "json", long_help = jsonl_long_help())]
    pub jsonl: bool,
    /// Approve the agent's suspended tool call instead of sending a message
    #[arg(long, conflicts_with_all = ["reject", "message"])]
    pub approve: bool,
    /// Reject the agent's suspended tool call, telling the model why
    #[arg(
        long,
        value_name = "REASON",
        allow_hyphen_values = true,
        conflicts_with_all = ["message", "answer", "answer_text"]
    )]
    pub reject: Option<String>,
    /// Answer a question of the dialog the turn waits on by choosing options; repeat for
    /// each question
    #[arg(
        long,
        value_name = "QUESTION=OPTION[,OPTION]",
        conflicts_with_all = ["message", "approve"]
    )]
    pub answer: Vec<String>,
    /// Answer a question of the dialog the turn waits on in your own words
    #[arg(
        long,
        value_name = "QUESTION=TEXT",
        allow_hyphen_values = true,
        conflicts_with_all = ["message", "approve"]
    )]
    pub answer_text: Vec<String>,
    /// Print the turn's tokens and cost to stderr
    #[arg(long)]
    pub usage: bool,
}

/// What the output shows.
#[derive(Clone, Debug, Args)]
pub struct DisplayArgs {
    /// Hide the model's reasoning
    #[arg(long)]
    pub no_reasoning: bool,
    /// Hide tool calls
    #[arg(long)]
    pub no_tools: bool,
    /// Terminal colour theme (default: $BORRIL_THEME, then [ui] theme, then ansi)
    #[arg(long, value_name = "THEME")]
    pub theme: Option<String>,
}

/// A `borril agents` command.
#[derive(Debug, Subcommand)]
pub enum AgentsCommand {
    /// List the agents in a database, most recently active first
    #[command(
        long_about = "List the agents in a database, most recently active first: \
            each agent and user with its status, last activity, log size, cost and any \
            approval it waits for.\n\n\
            With FILE, reads that file's database and lists its agent; otherwise reads \
            --db, else the chat database."
    )]
    List(ListArgs),
    /// List the agents that run now, in a terminal, in the background or in an app
    #[command(
        long_about = "List the agents that run now: the ones in the background, in a terminal, \
            and those an app or a borrild serves.\n\n\
            An agent goes on in the background when you leave it with /detach, or with /exit \
            while a turn runs. After /exit it ends by itself once nothing runs."
    )]
    Running {
        /// Print JSON
        #[arg(long)]
        json: bool,
    },
    /// Open a running agent in this terminal
    Attach {
        /// Its id from `borril agents running`, or the name of its directory or project folder
        #[arg(value_name = "ID")]
        id: String,
    },
    /// Stop running agents that borril started
    #[command(
        long_about = "Stop running agents that borril started. A turn that was running is \
            picked up again when the agent is next opened. An app's own agents are left alone."
    )]
    Stop {
        /// Ids from `borril agents running`, or names of directories or project folders
        #[arg(value_name = "ID", required_unless_present = "all")]
        ids: Vec<String>,
        /// Stop every agent in the background
        #[arg(long, conflicts_with = "ids")]
        all: bool,
    },
    /// Show one agent's status, usage and pending approval
    Show(AgentRef),
    /// Print an agent's recent conversation
    History(HistoryArgs),
    /// Delete an agent's stored conversation and memory, for one user or every user
    #[command(
        long_about = "Delete what a database stores for an agent: its conversation, memory, \
            schedules, approvals, artifacts, usage records, subagents, their sandbox \
            workspaces, and the persisted input history of each deleted session. This cannot \
            be undone.\n\n\
            By default deletes your own agent, the one borril repl opens for your login name. \
            --user deletes another user's, which needs --write; --all-users deletes the \
            agent for every user. The agent's file is never touched, and the next \
            conversation starts empty.\n\n\
            Shows what will be deleted and asks first; pass --yes when stdin is not a \
            terminal. When another process holds the database, one user's agent is deleted \
            through that process if it runs the agent; otherwise borril refuses and exits 2."
    )]
    Delete(DeleteArgs),
}

/// Flags of `borril agents delete`.
#[derive(Debug, Args)]
pub struct DeleteArgs {
    /// Which agent.
    #[command(flatten)]
    pub agent: AgentRef,
    /// Allow deleting the agent of a user other than your login name
    #[arg(long)]
    pub write: bool,
    /// Delete the agent for every user
    #[arg(long, conflicts_with_all = ["user", "write"])]
    pub all_users: bool,
    /// Delete without asking
    #[arg(short, long)]
    pub yes: bool,
}

/// Where `borril agents` reads.
#[derive(Debug, Args)]
pub struct Source {
    /// Database to read (default: FILE's, else the chat database)
    #[arg(long, value_name = "PATH", value_hint = ValueHint::FilePath)]
    pub db: Option<String>,
    /// Python interpreter to load a Python FILE with
    #[arg(long, value_name = "PATH", value_hint = ValueHint::ExecutablePath)]
    pub python: Option<PathBuf>,
    /// Node.js to load a TypeScript or JavaScript FILE with
    #[arg(long, value_name = "PATH", value_hint = ValueHint::ExecutablePath)]
    pub node: Option<PathBuf>,
    /// Print JSON
    #[arg(long)]
    pub json: bool,
}

/// Flags of `borril agents list`.
#[derive(Debug, Args)]
pub struct ListArgs {
    /// An agent file to list the agent of
    #[arg(value_name = "FILE", value_hint = ValueHint::FilePath)]
    pub file: Option<String>,
    /// Where to read.
    #[command(flatten)]
    pub source: Source,
}

/// One agent: a file or an agent name, and a user.
#[derive(Debug, Args)]
pub struct AgentRef {
    /// The agent: FILE.py, FILE.ts, FILE.js, any of them with :NAME, FILE.json, or an agent
    /// name such as `chat`
    #[arg(value_name = "FILE|NAME")]
    pub agent: String,
    /// The user (default: your login name)
    #[arg(long, value_name = "ID")]
    pub user: Option<String>,
    /// Where to read.
    #[command(flatten)]
    pub source: Source,
}

/// Flags of `borril agents history`.
#[derive(Debug, Args)]
pub struct HistoryArgs {
    /// Which agent.
    #[command(flatten)]
    pub agent: AgentRef,
    /// How many recent exchanges to print
    #[arg(short = 'n', long = "last", value_name = "N", default_value_t = 10)]
    pub last: usize,
}

/// A `borril models` command.
#[derive(Debug, Subcommand)]
pub enum ModelsCommand {
    /// Download new models and prices from models.dev
    Update {
        /// Show what would change and keep the current list
        #[arg(long)]
        dry_run: bool,
        /// Read a saved copy of https://models.dev/api.json instead of downloading it
        #[arg(long, value_name = "FILE", value_hint = ValueHint::FilePath)]
        from: Option<PathBuf>,
    },
    /// Go back to the built-in list
    Reset,
}

/// Flags of `borril upgrade`.
#[derive(Debug, Args)]
pub struct UpgradeArgs {
    /// Select the latest release or the newest nightly build
    #[arg(long, value_parser = ["stable", "nightly"], default_value = "stable", conflicts_with = "release")]
    pub channel: String,
    /// Retry project database upgrades without installing software
    #[arg(long, conflicts_with_all = ["channel", "release", "python", "project", "no_sdk", "skip_databases"])]
    pub databases_only: bool,
    /// Leave project databases untouched
    #[arg(long)]
    pub skip_databases: bool,
    /// Pin a release tag instead of the latest release
    #[arg(long, value_name = "TAG")]
    pub release: Option<String>,
    /// Destination for the CLI and daemon (default: directory of this executable)
    #[arg(long, value_name = "DIR")]
    pub prefix: Option<PathBuf>,
    /// Install the matching SDK into this virtual environment (default: BORRIL_PYTHON or VIRTUAL_ENV)
    #[arg(long, value_name = "PATH", conflicts_with_all = ["project", "no_sdk"])]
    pub python: Option<PathBuf>,
    /// Update the SDK dependency and lockfile of a uv project
    #[arg(long, value_name = "DIR", conflicts_with = "no_sdk")]
    pub project: Option<PathBuf>,
    /// Skip the Python SDK
    #[arg(long)]
    pub no_sdk: bool,
}

/// Flags of `borril doctor`.
#[derive(Debug, Args)]
pub struct DoctorArgs {
    /// Print the report as JSON
    #[arg(long)]
    pub json: bool,
    /// Python interpreter to check
    #[arg(long, value_name = "PATH", value_hint = ValueHint::ExecutablePath)]
    pub python: Option<PathBuf>,
    /// Node.js to check
    #[arg(long, value_name = "PATH", value_hint = ValueHint::ExecutablePath)]
    pub node: Option<PathBuf>,
    /// Database path to check (default: the chat database)
    #[arg(long, value_name = "PATH", value_hint = ValueHint::FilePath)]
    pub db: Option<String>,
    /// Profile to report: development or production (default: BORRIL_PROFILE, then the
    /// config file, then development)
    #[arg(long, value_name = "PROFILE")]
    pub profile: Option<borril_runtime::Profile>,
    /// Config file to check (default: BORRIL_CONFIG, else $XDG_CONFIG_HOME/borril/borril.toml
    /// or ~/.config/borril/borril.toml); doctor connects to the MCP servers it configures
    #[arg(long, value_name = "PATH", value_hint = ValueHint::FilePath)]
    pub config: Option<PathBuf>,
}

/// Flags of `borril connect`.
#[derive(Debug, Args)]
pub struct ConnectArgs {
    /// The provider, such as anthropic or openai (`--list` shows them); without one, a
    /// terminal shows a list to choose from
    #[arg(value_name = "PROVIDER", conflicts_with_all = ["list", "remove"])]
    pub provider: Option<String>,
    /// List the providers and whether each has a stored key, without showing keys
    #[arg(long, conflicts_with = "remove")]
    pub list: bool,
    /// Remove what is stored for PROVIDER
    #[arg(long, value_name = "PROVIDER")]
    pub remove: Option<String>,
    /// Where to keep the key: keychain or file (default: $BORRIL_CREDENTIAL_STORE, then
    /// [credentials] store in the config file, else the keychain when one answers, else the file)
    #[arg(long, value_name = "STORE")]
    pub store: Option<String>,
    /// Store a base URL for a local provider that needs no key, instead of reading a key
    #[arg(long, value_name = "URL")]
    pub base_url: Option<String>,
}

/// Flags of the hidden `borril attach`.
#[derive(Debug, Args)]
pub struct AttachArgs {
    /// Descriptor the host writes protocol frames to
    #[arg(long, value_name = "FD")]
    pub wire_in: i32,
    /// Descriptor the host reads protocol frames from
    #[arg(long, value_name = "FD")]
    pub wire_out: i32,
    /// What the banner calls the agent
    #[arg(
        long,
        value_name = "LABEL",
        default_value = "agent",
        allow_hyphen_values = true
    )]
    pub label: String,
    /// Display options.
    #[command(flatten)]
    pub display: DisplayArgs,
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;
    use clap::error::ErrorKind;

    fn parse(args: &[&str]) -> Result<Cli, clap::Error> {
        Cli::try_parse_from(std::iter::once("borril").chain(args.iter().copied()))
    }

    fn kind(args: &[&str]) -> ErrorKind {
        parse(args).unwrap_err().kind()
    }

    #[test]
    fn the_definition_is_consistent() {
        Cli::command().debug_assert();
    }

    #[test]
    fn version_aliases_and_upgrade_targets() {
        for flag in ["-v", "-V", "--version"] {
            assert_eq!(kind(&[flag]), ErrorKind::DisplayVersion);
        }
        parse(&["upgrade", "--release", "v1.2.0", "--project", "."]).unwrap();
        parse(&["upgrade", "--databases-only"]).unwrap();
        for channel in ["nightly", "stable"] {
            parse(&["upgrade", "--channel", channel]).unwrap();
        }
        assert!(parse(&["upgrade", "--channel", "main"]).is_err());
        assert!(parse(&["upgrade", "--channel", "nightly", "--release", "v1.2.0"]).is_err());
        assert_eq!(
            kind(&["upgrade", "--no-sdk", "--python", "py"]),
            ErrorKind::ArgumentConflict
        );
    }

    #[test]
    fn a_stray_word_never_becomes_a_message() {
        assert_eq!(kind(&["chat", "list"]), ErrorKind::UnknownArgument);
        assert_eq!(
            kind(&["chat", "hello", "there"]),
            ErrorKind::UnknownArgument
        );
        assert_eq!(
            kind(&["run", "agent.py", "hello"]),
            ErrorKind::UnknownArgument
        );
        assert_eq!(kind(&["list"]), ErrorKind::InvalidSubcommand);
        assert_eq!(kind(&["agent", "list"]), ErrorKind::UnknownArgument);
        assert_eq!(kind(&["agent", "hello"]), ErrorKind::UnknownArgument);
        assert_eq!(
            kind(&["agent", "fix", "the", "bug"]),
            ErrorKind::UnknownArgument
        );
    }

    #[test]
    fn the_agent_takes_its_own_flags() {
        let Command::Agent(agent) = parse(&[
            "agent",
            "-m",
            "fix it",
            "--model",
            "openai/gpt-5",
            "--effort",
            "high",
            "--plan",
            "--user",
            "bob",
            "--write",
            "--mode",
            "accept-edits",
            "--no-sandbox",
        ])
        .unwrap()
        .command
        else {
            panic!("not agent");
        };
        assert_eq!(agent.message.as_deref(), Some("fix it"));
        assert_eq!(agent.effort.as_deref(), Some("high"));
        assert!(agent.plan && agent.no_sandbox && agent.who.write);
        assert_eq!(agent.mode.as_deref(), Some("accept-edits"));
        assert_eq!(kind(&["agent", "--agent", "x"]), ErrorKind::UnknownArgument);
    }

    #[test]
    fn messages_come_from_the_message_flag() {
        let Command::Chat(chat) = parse(&["chat", "-m", "-5 degrees?"]).unwrap().command else {
            panic!("not chat");
        };
        assert_eq!(chat.message.as_deref(), Some("-5 degrees?"));
        assert_eq!(chat.who.user, None);
        let Command::Run(run) = parse(&["run", "a.py:bot", "--message=hi", "--json"])
            .unwrap()
            .command
        else {
            panic!("not run");
        };
        assert_eq!(run.file, "a.py:bot");
        assert_eq!(run.message.as_deref(), Some("hi"));
        assert!(run.turn.json);
    }

    #[test]
    fn display_and_theme_flags_reach_their_command() {
        let Command::Chat(chat) = parse(&["chat", "--theme", "nord", "--no-tools"])
            .unwrap()
            .command
        else {
            panic!("not chat");
        };
        assert_eq!(chat.display.theme.as_deref(), Some("nord"));
        assert!(chat.display.no_tools && !chat.display.no_reasoning);
        let Command::Agent(agent) = parse(&["agent", "--theme", "daylight"]).unwrap().command
        else {
            panic!("not agent");
        };
        assert_eq!(agent.display.theme.as_deref(), Some("daylight"));
        assert_eq!(
            kind(&["doctor", "--theme", "nord"]),
            ErrorKind::UnknownArgument
        );
    }

    #[test]
    fn user_write_and_temp_replace_session() {
        let Command::Repl(repl) = parse(&["repl", "a.py", "--user", "bob", "--write"])
            .unwrap()
            .command
        else {
            panic!("not repl");
        };
        assert_eq!(repl.who.user.as_deref(), Some("bob"));
        assert!(repl.who.write && !repl.who.temp);
        let Command::Chat(chat) = parse(&["chat", "--temp"]).unwrap().command else {
            panic!("not chat");
        };
        assert!(chat.who.temp);
        assert_eq!(
            kind(&["repl", "a.py", "--session", "s"]),
            ErrorKind::UnknownArgument
        );
        assert_eq!(
            kind(&["run", "a.py", "--temp", "--db", "x.db"]),
            ErrorKind::ArgumentConflict
        );
        assert_eq!(
            kind(&["chat", "--temp", "--db", "x.db"]),
            ErrorKind::ArgumentConflict
        );
    }

    #[test]
    fn agents_commands_read_except_delete() {
        let Command::Agents(AgentsCommand::List(list)) =
            parse(&["agents", "list", "coach.py", "--json"])
                .unwrap()
                .command
        else {
            panic!("not agents list");
        };
        assert_eq!(list.file.as_deref(), Some("coach.py"));
        assert!(list.source.json);
        let Command::Agents(AgentsCommand::History(history)) =
            parse(&["agents", "history", "chat", "--user", "ada", "-n", "3"])
                .unwrap()
                .command
        else {
            panic!("not agents history");
        };
        assert_eq!(history.agent.agent, "chat");
        assert_eq!(history.agent.user.as_deref(), Some("ada"));
        assert_eq!(history.last, 3);
        let Command::Agents(AgentsCommand::Delete(delete)) =
            parse(&["agents", "delete", "chat", "--user", "bob", "--write", "-y"])
                .unwrap()
                .command
        else {
            panic!("not agents delete");
        };
        assert!(delete.write && delete.yes && !delete.all_users);
        assert_eq!(
            kind(&["agents", "delete", "chat", "--all-users", "--user", "bob"]),
            ErrorKind::ArgumentConflict
        );
        assert_eq!(
            kind(&["agents", "show", "chat", "--write"]),
            ErrorKind::UnknownArgument
        );
        assert_eq!(
            kind(&["agents", "show"]),
            ErrorKind::MissingRequiredArgument
        );
    }

    #[test]
    fn flags_belong_to_their_command() {
        assert_eq!(kind(&["doctor", "--approve"]), ErrorKind::UnknownArgument);
        assert_eq!(
            kind(&["repl", "a.py", "-m", "hi"]),
            ErrorKind::UnknownArgument
        );
        assert_eq!(kind(&["chat", "--agent", "x"]), ErrorKind::UnknownArgument);
        assert_eq!(
            kind(&["chat", "--wire-in", "3"]),
            ErrorKind::UnknownArgument
        );
        assert_eq!(
            kind(&["run", "a.py", "-m", "hi", "--approve"]),
            ErrorKind::ArgumentConflict
        );
        assert_eq!(
            kind(&["chat", "--approve", "--reject", "no"]),
            ErrorKind::ArgumentConflict
        );
        assert_eq!(
            kind(&["run", "a.py", "--answer", "db=pg", "--approve"]),
            ErrorKind::ArgumentConflict
        );
        assert_eq!(kind(&["run"]), ErrorKind::MissingRequiredArgument);
    }

    #[test]
    fn the_top_level_help_leads_with_file_agents() {
        let help = Cli::command().render_long_help().to_string();
        let repl = help.find("  repl").unwrap();
        let run = help.find("  run").unwrap();
        let chat = help.find("  chat").unwrap();
        assert!(repl < run && run < chat, "{help}");
        assert!(!help.contains("chat.db"), "{help}");
        assert!(help.contains("definition"), "{help}");
    }

    #[test]
    fn agent_short_help_keeps_modes_and_exit_status() {
        let command = Cli::command();
        let agent = command.find_subcommand("agent").unwrap();
        let help = agent.clone().render_help().to_string();
        assert!(help.contains("Modes of borril agent"), "{help}");
        assert!(
            help.contains("Exit status of run, agent -m and chat -m"),
            "{help}"
        );
    }

    #[test]
    fn chat_and_agent_long_about_and_exit_status_name_every_reply_flag() {
        fn tokens(text: &str) -> Vec<&str> {
            text.split(|c: char| !(c.is_ascii_alphanumeric() || c == '-'))
                .filter(|t| !t.is_empty())
                .collect()
        }
        let command = Cli::command();
        for sub in ["chat", "agent"] {
            let cmd = command.find_subcommand(sub).unwrap();
            let long = cmd.get_long_about().unwrap().to_string();
            for flag in ["--approve", "--reject", "--answer", "--answer-text"] {
                assert!(
                    tokens(&long).contains(&flag),
                    "{sub} long about omits {flag}: {long}"
                );
            }
            assert!(!long.contains("--approve/--reject"), "{long}");
        }
        let help = command
            .find_subcommand("chat")
            .unwrap()
            .clone()
            .render_long_help()
            .to_string();
        assert!(!help.contains("--approve/--reject"), "{help}");
        for flag in ["--approve", "--reject", "--answer", "--answer-text"] {
            assert!(
                tokens(EXIT_STATUS).contains(&flag),
                "EXIT_STATUS omits {flag}: {EXIT_STATUS}"
            );
        }
    }

    #[test]
    fn the_jsonl_help_examples_the_current_versions_and_model() {
        let help = jsonl_long_help();
        assert!(
            help.contains(&format!(
                "\"protocol_version\":\"{}\"",
                borrild::wire::PROTOCOL_VERSION
            )),
            "{help}"
        );
        assert!(
            help.contains(&format!(
                "\"borril_version\":\"{}\"",
                env!("CARGO_PKG_VERSION")
            )),
            "{help}"
        );
        assert!(
            help.contains(&format!("\"model\":\"{}\"", borril_agent::DEFAULT_MODEL)),
            "{help}"
        );
    }

    #[test]
    fn agent_files_take_python_and_node() {
        let flags = ["--python", "py", "--node", "/opt/node"];
        let Command::Run(run) = parse(&[&["run", "a.ts"][..], &flags].concat())
            .unwrap()
            .command
        else {
            panic!("not run");
        };
        assert_eq!(run.agent.node, Some(PathBuf::from("/opt/node")));
        let Command::Agents(AgentsCommand::List(list)) =
            parse(&[&["agents", "list", "a.ts"][..], &flags].concat())
                .unwrap()
                .command
        else {
            panic!("not agents list");
        };
        assert_eq!(list.source.node, Some(PathBuf::from("/opt/node")));
        let Command::Doctor(doctor) = parse(&[&["doctor"][..], &flags].concat()).unwrap().command
        else {
            panic!("not doctor");
        };
        assert_eq!(doctor.node, Some(PathBuf::from("/opt/node")));
    }

    #[test]
    fn attach_takes_what_a_host_sends() {
        let Command::Attach(attach) = parse(&[
            "attach",
            "--wire-in",
            "5",
            "--wire-out",
            "6",
            "--label",
            "-odd",
            "--no-tools",
        ])
        .unwrap()
        .command
        else {
            panic!("not attach");
        };
        assert_eq!((attach.wire_in, attach.wire_out), (5, 6));
        assert_eq!(attach.label, "-odd");
        assert!(attach.display.no_tools);
        let help = Cli::command().render_help().to_string();
        assert!(!help.contains("attach"), "{help}");
    }
}
