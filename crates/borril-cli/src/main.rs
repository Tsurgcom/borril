use borril_agent::extensions::{Extensions, rules_with_project, user_config_dir, user_config_file};
use borril_agent::hooks::{
    HookNotices, HookTrust, ShellHooks, hooks_digest, trust_dialog_body, trust_path,
};
use borril_cli::agent_file;
use borril_cli::agents;
use borril_cli::background::{self, Announced, Terminal, Watch, executables};
use borril_cli::cli::{
    AgentArgs, AgentRef, AgentsCommand, AttachArgs, ChatArgs, Cli, CodingArgs, Command,
    DisplayArgs, DoctorArgs, HistoryArgs, ListArgs, ReplArgs, RunArgs, Source, TurnArgs, UserArgs,
    WORDMARK,
};
use borril_cli::connect::{WhenReady, setup_interactive};
use borril_cli::history;
use borril_cli::host::{
    AgentHost, HostTarget, Interpreter, Language, agent_source, attach, find_node, find_python,
    node_sdk_protocol, probe_node,
};
use borril_cli::identity::{self, Who, login_name};
use borril_cli::jsonl::{self, Output};
use borril_cli::link::{
    Backend, Opened, check_attached, held_by_another, open_or_attach, terminal_label,
};
use borril_cli::mention;
use borril_cli::sanitize::{clean, clean_line, truncate};
use borril_cli::shell_keys::{Receiver, ShellKeys};
use borril_cli::status::{dollars, tokens};
use borril_cli::terminal::{self, RawTerminal};
use borril_cli::theme::{self, Theme};
use borril_cli::ui::{self, HostLink, Ready, UiOptions};
use borril_kernel::{DenialSource, DialogAnswer, ResumeDecision, TurnOutcome};
use borril_providers::CostBreakdown;
use borril_runtime::{AgentDef, AgentEvent, BorrilRuntime};
use borrild::launch::{DaemonOptions, Launched};
use clap::{CommandFactory, FromArgMatches};
use futures::StreamExt;
use serde_json::{Value, json};
use std::io::{IsTerminal, Read, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use stopping::{Stopping, stop_signals, stopped};
use tokio_util::sync::CancellationToken;

const EXIT_COMPLETED: u8 = 0;
const EXIT_FAILED: u8 = 1;
const EXIT_USAGE: u8 = 2;
const EXIT_SUSPENDED: u8 = 3;
const EXIT_INTERRUPTED: u8 = 130;
const SHUTDOWN_PATIENCE: std::time::Duration = std::time::Duration::from_secs(5);

fn usage_error(message: &str) -> ExitCode {
    eprintln!("borril: {}", clean_line(message));
    ExitCode::from(EXIT_USAGE)
}

fn turn_error(output: Output, message: &str) -> ExitCode {
    if output != Output::Text {
        let _ = jsonl::write_line(&mut std::io::stdout(), &jsonl::error_line(message));
    }
    usage_error(message)
}

fn output_of(turn: &TurnArgs) -> Output {
    if turn.jsonl {
        Output::Jsonl
    } else if turn.json {
        Output::Json
    } else {
        Output::Text
    }
}

struct Display {
    reasoning: bool,
    tools: bool,
    theme: Option<String>,
}

impl From<&DisplayArgs> for Display {
    fn from(args: &DisplayArgs) -> Self {
        Self {
            reasoning: !args.no_reasoning,
            tools: !args.no_tools,
            theme: args.theme.clone(),
        }
    }
}

fn resolve_cli_theme(flag: Option<&str>) -> Result<Theme, String> {
    resolve_cli_theme_with(flag, env_var)
}

fn resolve_cli_theme_with(
    flag: Option<&str>,
    var: impl Fn(&str) -> Option<String>,
) -> Result<Theme, String> {
    let config = match user_config_file(|name| var(name)) {
        Some(path) => {
            let file = borril_runtime::ConfigFile::load(&path).map_err(|e| e.to_string())?;
            theme::config_ui(&file)?.theme
        }
        None => None,
    };
    let env = var(theme::THEME_ENV);
    theme::resolve_theme(flag, env.as_deref(), config.as_deref())
}

fn preflight_theme(command: &Command) -> Result<(), ExitCode> {
    match command {
        Command::Agent(args) => {
            let output = output_of(&args.turn);
            let result = if is_one_turn(&args.message, &args.turn, output) {
                theme::validate_flag(args.display.theme.as_deref())
            } else {
                resolve_cli_theme(args.display.theme.as_deref()).map(|_| ())
            };
            result.map_err(|e| turn_error(output, &e))
        }
        Command::Chat(args) => {
            let output = output_of(&args.turn);
            let result = if is_one_turn(&args.message, &args.turn, output) {
                theme::validate_flag(args.display.theme.as_deref())
            } else {
                resolve_cli_theme(args.display.theme.as_deref()).map(|_| ())
            };
            result.map_err(|e| turn_error(output, &e))
        }
        Command::Run(args) => {
            let output = output_of(&args.turn);
            theme::validate_flag(args.display.theme.as_deref()).map_err(|e| turn_error(output, &e))
        }
        Command::Repl(args) => {
            let terminal = std::io::stdin().is_terminal() && std::io::stdout().is_terminal();
            let result = if terminal {
                resolve_cli_theme(args.display.theme.as_deref()).map(|_| ())
            } else {
                theme::validate_flag(args.display.theme.as_deref())
            };
            result.map_err(|e| usage_error(&e))
        }
        Command::Attach(args) => resolve_cli_theme(args.display.theme.as_deref())
            .map(|_| ())
            .map_err(|e| usage_error(&e)),
        Command::Connect(_) => {
            borril_cli::connect::check_ui_config(env_var).map_err(|e| usage_error(&e))
        }
        Command::Doctor(_)
        | Command::Upgrade(_)
        | Command::Models(_)
        | Command::Agents(_)
        | Command::Completions { .. } => Ok(()),
    }
}

enum Reply {
    Decide(ResumeDecision),
    Answer(Vec<DialogAnswer>),
}

struct OneTurn {
    message: Option<String>,
    output: Output,
    usage: bool,
    reply: Option<Reply>,
    display: Display,
    project_root: Option<PathBuf>,
}

/// Reads `--answer QUESTION=OPTION[,OPTION]` and `--answer-text QUESTION=TEXT` into one
/// answer per question.
fn dialog_answers(choices: &[String], texts: &[String]) -> Result<Vec<DialogAnswer>, String> {
    let mut answers: Vec<DialogAnswer> = Vec::new();
    let entry = |raw: &str, flag: &str| -> Result<(String, String), String> {
        let (question, value) = raw
            .split_once('=')
            .filter(|(q, _)| !q.trim().is_empty())
            .ok_or_else(|| format!("{flag} takes QUESTION=VALUE, got '{raw}'"))?;
        Ok((question.trim().to_string(), value.to_string()))
    };
    let slot = |question: String, answers: &mut Vec<DialogAnswer>| -> usize {
        match answers.iter().position(|a| a.question_id == question) {
            Some(at) => at,
            None => {
                answers.push(DialogAnswer::choose(question, Vec::<String>::new()));
                answers.len() - 1
            }
        }
    };
    for raw in choices {
        let (question, value) = entry(raw, "--answer")?;
        let at = slot(question, &mut answers);
        answers[at].selected.extend(
            value
                .split(',')
                .map(str::trim)
                .filter(|o| !o.is_empty())
                .map(str::to_string),
        );
    }
    for raw in texts {
        let (question, value) = entry(raw, "--answer-text")?;
        let at = slot(question, &mut answers);
        answers[at].text = Some(value);
    }
    Ok(answers)
}

impl OneTurn {
    fn new(
        message: Option<String>,
        turn: &TurnArgs,
        display: &DisplayArgs,
    ) -> Result<Self, String> {
        let reply = if turn.approve {
            Some(Reply::Decide(ResumeDecision::Approve))
        } else if let Some(reason) = turn.reject.clone() {
            Some(Reply::Decide(ResumeDecision::Reject {
                source: DenialSource::User,
                reason: if reason.is_empty() {
                    "denied by user".into()
                } else {
                    reason
                },
            }))
        } else if !turn.answer.is_empty() || !turn.answer_text.is_empty() {
            Some(Reply::Answer(dialog_answers(
                &turn.answer,
                &turn.answer_text,
            )?))
        } else {
            None
        };
        Ok(Self {
            message,
            output: output_of(turn),
            usage: turn.usage,
            reply,
            display: display.into(),
            project_root: None,
        })
    }
}

#[derive(Clone)]
enum Target {
    Hosted(HostTarget),
    Json {
        path: PathBuf,
        model: Option<String>,
        db: String,
    },
    Personal {
        model: String,
        db: String,
    },
    Coding(Box<Coding>),
}

#[derive(Clone)]
struct Coding {
    root: PathBuf,
    db: String,
    config: borril_agent::AgentConfig,
    config_path: Option<PathBuf>,
    model: String,
    plan: bool,
    extensions: Arc<Extensions>,
    hooks: ProjectHooks,
    args: CodingArgs,
    state: borril_plugins::CodingState,
    rules: RuleSource,
}

/// Where the coding agent's permission rules come from, so that switching how edits run and
/// reading the settings again both start from the current ones.
#[derive(Clone, Default)]
struct RuleSource(Arc<std::sync::Mutex<Option<CodingRules>>>);

struct CodingRules {
    user: Vec<borril_runtime::PermissionRule>,
    project: borril_agent::extensions::ProjectSettings,
    config: borril_agent::AgentConfig,
}

impl RuleSource {
    fn set(&self, rules: CodingRules) {
        *self.0.lock().unwrap_or_else(|e| e.into_inner()) = Some(rules);
    }

    fn is_empty(&self) -> bool {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).is_none()
    }

    fn apply(&self, runtime: &BorrilRuntime, accept_edits: bool) {
        let rules = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let Some(rules) = rules.as_ref() else {
            return;
        };
        let mut config = rules.config.clone();
        if accept_edits {
            config.mode = borril_agent::Mode::AcceptEdits;
        } else if config.mode == borril_agent::Mode::AcceptEdits {
            config.mode = borril_agent::Mode::Ask;
        }
        runtime.set_developer_permission_rules(rules_with_project(
            &rules.project,
            &rules.user,
            &config,
        ));
    }
}

#[derive(Clone)]
struct ProjectHooks {
    trusted: Arc<AtomicBool>,
    store: Option<HookTrust>,
    digest: String,
    answer: Option<bool>,
}

impl ProjectHooks {
    fn new(root: &Path, extensions: &Extensions) -> Self {
        let digest = hooks_digest(&extensions.project.hooks, root);
        let store = trust_path(env_var).map(HookTrust::new);
        let answer = store.as_ref().and_then(|s| s.answer(root, &digest));
        Self {
            trusted: Arc::new(AtomicBool::new(answer == Some(true))),
            store,
            digest,
            answer,
        }
    }
}

fn reserved_commands() -> Vec<String> {
    let mut names = borril_runtime::builtin_command_names();
    names.extend(ui::ui_command_names());
    names
}

fn chat_db(var: impl Fn(&str) -> Option<String>) -> Result<PathBuf, String> {
    borril_runtime::paths::data_dir(var)
        .map(|dir| dir.join("chat.db"))
        .ok_or_else(|| "no place for the chat database; pass --db PATH or set BORRIL_HOME".into())
}

fn env_chat_db() -> Result<PathBuf, String> {
    chat_db(|name| std::env::var(name).ok())
}

fn env_var(name: &str) -> Option<String> {
    std::env::var(name).ok()
}

fn who_of(args: &UserArgs) -> Result<Who, String> {
    identity::resolve(
        args.user.clone(),
        args.write,
        args.temp,
        login_name(env_var),
    )
}

fn private_dir(dir: &Path) -> Result<(), String> {
    if dir.as_os_str().is_empty() || dir.is_dir() {
        return Ok(());
    }
    borril_plugins::fsutil::create_private_dir(dir)
        .map_err(|e| format!("cannot create {}: {e}", dir.display()))
}

fn agent_path(raw: &str) -> PathBuf {
    agent_source(raw).map_or_else(|| PathBuf::from(raw), |(file, _)| file)
}

fn is_agent_file(raw: &str) -> bool {
    raw.ends_with(".json") || agent_source(raw).is_some()
}

fn interpreter(raw: &str, python: Option<&Path>, node: Option<&Path>) -> Interpreter {
    let language = agent_source(raw).map_or(Language::Python, |(_, language)| language);
    Interpreter::find(language, &agent_path(raw), python, node)
}

fn file_default_db(file: &Path, create: bool) -> Result<PathBuf, String> {
    let db = identity::default_db(file, env_var("BORRIL_HOME"));
    if create && let Some(dir) = db.parent() {
        private_dir(dir)?;
    }
    Ok(db)
}

fn creation_hint(fresh: Option<PathBuf>, file: &str) {
    if let Some(db) = fresh
        && db.exists()
    {
        eprintln!(
            "borril: created {} to keep the users of {}; keep it out of git with a \
             `*.borril.db*` line in .gitignore",
            db.display(),
            clean_line(file)
        );
    }
}

fn chat_target(args: &ChatArgs, writable: bool) -> Result<Target, String> {
    let model = args
        .model
        .clone()
        .or_else(|| env_var("BORRIL_MODEL").filter(|m| !m.is_empty()))
        .unwrap_or_else(|| borril_agent::DEFAULT_MODEL.to_string());
    if !model.contains('/') {
        return Err(format!("the model must be provider/model, got {model:?}"));
    }
    if args.who.temp {
        return Ok(Target::Personal {
            model,
            db: ":memory:".into(),
        });
    }
    let db = match &args.db {
        Some(db) => PathBuf::from(db),
        None => env_chat_db()?,
    };
    if writable && let Some(dir) = db.parent() {
        private_dir(dir)?;
    }
    Ok(Target::Personal {
        model,
        db: db.to_string_lossy().into_owned(),
    })
}

fn target(
    raw: &str,
    agent: &AgentArgs,
    who: &Who,
    temp: bool,
) -> Result<(Target, Option<PathBuf>), String> {
    if let Some(model) = &agent.model
        && !model.contains('/')
    {
        return Err(format!("--model must be provider/model, got {model:?}"));
    }
    let file = agent_path(raw);
    if !file.is_file() {
        return Err(format!("no such file: {}", file.display()));
    }
    let named = if temp {
        Some(":memory:".to_string())
    } else {
        agent.db.clone()
    };
    let default = match &named {
        Some(_) => None,
        None => Some(file_default_db(&file, who.writable)?),
    };
    let fresh = default.clone().filter(|d| !d.exists());
    if raw.ends_with(".json") {
        let db =
            named.unwrap_or_else(|| default.unwrap_or_default().to_string_lossy().into_owned());
        return Ok((
            Target::Json {
                path: file,
                model: agent.model.clone(),
                db,
            },
            fresh,
        ));
    }
    Ok((
        Target::Hosted(HostTarget {
            interpreter: interpreter(raw, agent.python.as_deref(), agent.node.as_deref()),
            target: raw.to_string(),
            agent: agent.agent.clone(),
            model: agent.model.clone(),
            db: named,
            default_db: default.map(|d| d.to_string_lossy().into_owned()),
            who: Some(who.clone()),
        }),
        fresh,
    ))
}

#[derive(Clone)]
enum LocalMode {
    Plain,
    Coding(Option<PathBuf>),
}

impl LocalMode {
    fn for_coding(coding: Option<&Coding>) -> Self {
        match coding {
            Some(coding) => Self::Coding(coding.config_path.clone()),
            None => Self::Plain,
        }
    }
}

async fn open_local(
    db: Option<String>,
    mode: LocalMode,
    read_only: bool,
    keys: &ShellKeys,
) -> Result<Launched, Box<dyn std::error::Error>> {
    let mut opts = DaemonOptions {
        db: Some(db.unwrap_or_else(|| ":memory:".to_string())),
        ..DaemonOptions::default()
    };
    if let LocalMode::Coding(config_path) = mode {
        opts.builtin_plugins.sandbox_enabled = false;
        opts.config_path = config_path;
    }
    if read_only {
        borril_cli::connect::launch_read_only(opts).await
    } else {
        borril_cli::connect::launch_with_store(opts, keys, |line| eprintln!("{line}")).await
    }
}

enum Started {
    Hosted(AgentHost),
    Local(Box<Launched>, Option<borrild::AttachSocket>),
    Attached,
}

impl Started {
    async fn stop(self) {
        match self {
            Self::Hosted(host) => host.stop().await,
            Self::Attached => {}
            Self::Local(launched, attach) => {
                borrild::stop_attach_socket(attach).await;
                let _ = launched
                    .runtime
                    .shutdown_with_timeout(SHUTDOWN_PATIENCE)
                    .await;
                if launched.temporary_sandbox {
                    let _ = std::fs::remove_dir_all(&launched.sandbox_root);
                }
                if let Some(dir) = &launched.temporary_checkpoints {
                    let _ = std::fs::remove_dir_all(dir);
                }
            }
        }
    }
}

async fn own_or_attach(
    db: &str,
    template_id: &str,
    who: &Who,
    attach: bool,
    coding: Option<&Coding>,
    keys: &ShellKeys,
) -> Result<Result<Launched, (Started, HostLink)>, String> {
    let local_mode = LocalMode::for_coding(coding);
    let read_only = !who.writable;
    if !attach {
        return match open_local(Some(db.to_string()), local_mode, read_only, keys).await {
            Ok(launched) => Ok(Ok(launched)),
            Err(e) if e.downcast_ref::<borrild::DatabaseHeld>().is_some() => {
                Err(held_by_another(db).await)
            }
            Err(e) => Err(e.to_string()),
        };
    }
    let label = terminal_label(&who.user);
    match open_or_attach(db, read_only, &label, || {
        open_local(Some(db.to_string()), local_mode.clone(), read_only, keys)
    })
    .await?
    {
        Opened::Owner(launched) => Ok(Ok(launched)),
        Opened::Attached(remote) => {
            let shown = borril_cli::input_history::display_db(db);
            check_attached(&remote, template_id, &shown).await?;
            let mut link = HostLink::ready(Ready {
                backend: Backend::Remote(remote.clone()),
                clients: Default::default(),
                template_id: template_id.to_string(),
                db: shown,
                who: who.clone(),
            });
            link.closed = remote.gone();
            Ok(Err((Started::Attached, link)))
        }
    }
}

fn owner(launched: Launched, template_id: String, who: Who) -> (Started, HostLink) {
    let attach = if who.writable {
        borrild::serve_attach_in_process(launched.runtime.clone(), launched.config.clone())
    } else {
        None
    };
    let link = HostLink::ready(Ready {
        backend: Backend::Local(launched.runtime.clone()),
        clients: launched.config.attached_clients.clone(),
        template_id,
        db: borril_cli::input_history::display_db(&launched.db.to_string()),
        who,
    });
    (Started::Local(Box::new(launched), attach), link)
}

async fn start(
    target: Target,
    who: Who,
    attach: bool,
    keys: &ShellKeys,
) -> Result<(Started, HostLink), String> {
    match target {
        Target::Hosted(t) => {
            let (host, link) = AgentHost::spawn(&t, !attach, keys).await?;
            Ok((Started::Hosted(host), link))
        }
        Target::Json { path, model, db } => {
            let model_name = model.clone().or_else(|| json_file_model(&path));
            let mut agent = agent_file::load(&path)?;
            if let Some(model) = model {
                agent = agent.model(model);
            }
            let template_id = agent.id().to_string();
            let launched = match own_or_attach(&db, &template_id, &who, attach, None, keys).await? {
                Ok(launched) => launched,
                Err(attached) => return Ok(attached),
            };
            if let Some(model) = &model_name
                && let Err(e) = ensure_provider(
                    &launched.runtime,
                    &launched.env_providers,
                    model,
                    FILE_MODEL,
                    who.writable,
                )
                .await
            {
                Started::Local(Box::new(launched), None).stop().await;
                return Err(e);
            }
            if let Err(e) = launched.runtime.register_agent(agent).await {
                Started::Local(Box::new(launched), None).stop().await;
                return Err(e.to_string());
            }
            Ok(owner(launched, template_id, who))
        }
        Target::Coding(coding) => {
            let launched = match own_or_attach(
                &coding.db,
                borril_agent::AGENT_ID,
                &who,
                attach,
                Some(&coding),
                keys,
            )
            .await?
            {
                Ok(launched) => launched,
                Err(attached) => return Ok(attached),
            };
            let (notices_tx, notices_rx) = tokio::sync::mpsc::unbounded_channel();
            let notices: HookNotices = Arc::new(move |line| {
                let _ = notices_tx.send(line);
            });
            if let Err(e) = register_coding(&launched, &coding, &who, notices).await {
                Started::Local(Box::new(launched), None).stop().await;
                return Err(e);
            }
            let (started, mut link) = owner(launched, borril_agent::AGENT_ID.into(), who);
            link.output = notices_rx;
            Ok((started, link))
        }
        Target::Personal { model, db } => {
            let launched = match own_or_attach(&db, "chat", &who, attach, None, keys).await? {
                Ok(launched) => launched,
                Err(attached) => return Ok(attached),
            };
            if let Err(e) = ensure_provider(
                &launched.runtime,
                &launched.env_providers,
                &model,
                BUILT_IN_MODEL,
                who.writable,
            )
            .await
            {
                Started::Local(Box::new(launched), None).stop().await;
                return Err(e);
            }
            let agent = personal_agent(&launched.runtime, &model);
            if let Err(e) = launched.runtime.register_agent(agent).await {
                Started::Local(Box::new(launched), None).stop().await;
                return Err(e.to_string());
            }
            Ok(owner(launched, "chat".into(), who))
        }
    }
}

/// The agent of `borril chat` on `model`, open to every model `runtime` has a provider for.
fn personal_agent(runtime: &BorrilRuntime, model: &str) -> AgentDef {
    AgentDef::personal("chat")
        .model(model)
        .switchable_models(borril_cli::soup::unpriced_models(runtime))
        .notebook(borril_runtime::NotebookConfig::default())
}

fn abstract_bus_warning(address: &str) -> Option<String> {
    address
        .split(';')
        .any(|a| a.starts_with("unix:abstract="))
        .then(|| {
            "the D-Bus session bus listens on an abstract socket, which the sandbox cannot hide \
         with a mount: a sandboxed command with network access can still reach the OS \
         keychain through it. Run the session bus on a path socket, or turn the sandbox's \
         network off"
                .to_string()
        })
}

fn provider_of(model: &str) -> &str {
    model.split_once('/').map_or("", |(provider, _)| provider)
}

const BUILT_IN_MODEL: &str = "--model or BORRIL_MODEL";
const FILE_MODEL: &str = "--model";

fn missing_credentials_message(provider: &str, model: &str, choose: &str) -> String {
    if provider == borril_cli::soup::PROVIDER {
        return format!(
            "{model} comes through provider-soup, which is not connected: run `borril connect \
             {provider}` in a terminal, or choose another model with {choose}"
        );
    }
    format!(
        "no credentials for the {provider:?} provider of {model}: run `borril connect \
         {provider}` to store its API key, or choose another model with {choose}. borril \
         reads provider keys only from its credential store, never from the environment; \
         `borril connect --list` shows what is stored"
    )
}

fn unknown_provider_message(provider: &str, model: &str, choose: &str) -> String {
    format!(
        "the {provider:?} provider of {model} is not in this command's model catalog, so \
         `borril connect` cannot help: define it under [catalog] in the config file this \
         command reads (`borril chat`, `borril run` and `borril repl` read only the file \
         BORRIL_CONFIG names), or choose another model with {choose}"
    )
}

struct PlaceholderProvider {
    id: String,
}

impl borril_providers::ModelProvider for PlaceholderProvider {
    fn id(&self) -> &str {
        &self.id
    }

    fn capabilities(&self, _model: &str) -> borril_providers::ProviderCapabilities {
        borril_providers::ScriptedProvider::default_capabilities()
    }

    fn open_session<'life0, 'async_trait>(
        &'life0 self,
        _cfg: borril_providers::SessionConfig,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<
                    Output = Result<
                        Box<dyn borril_providers::ProviderSession>,
                        borril_providers::ProviderError,
                    >,
                > + Send
                + 'async_trait,
        >,
    >
    where
        'life0: 'async_trait,
        Self: 'async_trait,
    {
        let id = self.id.clone();
        Box::pin(async move {
            Err(borril_providers::ProviderError::InvalidRequest {
                detail: format!(
                    "provider '{id}' is a read-only placeholder, so this view cannot run turns"
                ),
            })
        })
    }
}

async fn ensure_provider(
    runtime: &BorrilRuntime,
    env_providers: &[String],
    model: &str,
    choose: &str,
    writable: bool,
) -> Result<(), String> {
    let provider = provider_of(model);
    if env_providers.iter().any(|p| p == provider) {
        return Ok(());
    }
    if writable {
        if !provider.is_empty()
            && provider != borril_cli::soup::PROVIDER
            && runtime.catalog().provider(provider).is_none()
        {
            return Err(unknown_provider_message(provider, model, choose));
        }
        return Err(missing_credentials_message(provider, model, choose));
    }
    if !provider.is_empty()
        && !runtime
            .list_providers()
            .await
            .iter()
            .any(|p| p.id == provider)
    {
        runtime
            .register_provider(Arc::new(PlaceholderProvider {
                id: provider.to_string(),
            }))
            .await;
    }
    Ok(())
}

async fn register_coding(
    launched: &Launched,
    coding: &Coding,
    who: &Who,
    notices: HookNotices,
) -> Result<(), String> {
    ensure_provider(
        &launched.runtime,
        &launched.env_providers,
        &coding.model,
        BUILT_IN_MODEL,
        who.writable,
    )
    .await?;
    let mcp: Vec<String> = launched
        .prepared
        .config_file
        .as_ref()
        .map(|f| f.mcp_servers(launched.prepared.profile))
        .unwrap_or_default()
        .into_iter()
        .map(|server| server.name)
        .collect();
    let place = CodingPlace {
        runtime: &launched.runtime,
        db: &launched.db,
        file: launched.prepared.config_file.as_ref(),
        profile: launched.prepared.profile,
        mcp: &mcp,
    };
    install_coding(&place, coding, who, notices, false).await?;
    if coding.plan && who.writable {
        let id = borril_kernel::InstanceId::new(borril_agent::AGENT_ID, &who.user);
        launched
            .runtime
            .set_permission_mode(&id, Some(borril_runtime::PermissionMode::Plan))
            .await
            .map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// Where a coding agent is installed, beside its own settings.
struct CodingPlace<'a> {
    runtime: &'a BorrilRuntime,
    db: &'a borrild::StoreLocation,
    file: Option<&'a borril_runtime::ConfigFile>,
    profile: borril_runtime::Profile,
    mcp: &'a [String],
}

/// Registers the coding agent, its tools, rules and hooks, in place of the ones registered
/// before when it `replaces` them.
async fn install_coding(
    place: &CodingPlace<'_>,
    coding: &Coding,
    who: &Who,
    notices: HookNotices,
    replaces: bool,
) -> Result<(), String> {
    let CodingPlace {
        runtime: rt,
        db,
        file,
        profile,
        mcp,
    } = *place;
    let checkpoints = match db {
        _ if !who.writable => None,
        borrild::StoreLocation::Sqlite(path) => path
            .parent()
            .map(|dir| borril_plugins::Checkpoints::new(dir.join("checkpoints")).exclude(path)),
        _ => None,
    };
    let has_checkpoints = checkpoints.is_some();
    rt.set_template_permission_mode(borril_agent::AGENT_ID, coding.config.mode.permission_mode())
        .map_err(|e| e.to_string())?;
    let user = file
        .map(|f| f.permission_rules(profile))
        .unwrap_or_default();
    coding.rules.set(CodingRules {
        user,
        project: coding.extensions.project.clone(),
        config: coding.config.clone(),
    });
    coding
        .rules
        .apply(rt, coding.config.mode == borril_agent::Mode::AcceptEdits);
    if !coding.config.hooks.is_empty() || !coding.extensions.project.hooks.is_empty() {
        let hooks = ShellHooks::new(
            &coding.root,
            coding.config.hooks.clone(),
            coding.extensions.project.hooks.clone(),
            coding.hooks.trusted.clone(),
            coding.hooks.digest.clone(),
            notices.clone(),
        );
        rt.set_hook_timeout(hooks.time_budget());
        rt.register_hooks(Arc::new(hooks)).await;
    } else if replaces {
        rt.clear_hooks().await;
    }
    let sealed = borril_cli::connect::sealed_paths(env_var);
    let checkpoints = checkpoints.map(|c| sealed.iter().fold(c, |c, path| c.exclude(path)));
    let mut plugin = borril_agent::coding_plugin(&coding.root, &coding.config, checkpoints)
        .seal_keychain_service(borril_cli::credentials::SERVICE)
        .state(coding.state.clone());
    for path in sealed {
        plugin = plugin.seal_path(path);
    }
    let registered = if replaces {
        rt.replace_plugin(plugin).await
    } else {
        rt.register_plugin(plugin).await
    };
    registered.map_err(|e| e.to_string())?;
    let mcp: Vec<String> = mcp.iter().map(|name| format!("mcp-{name}")).collect();
    let definition = borril_agent::definition(&coding.config, &coding.model, &mcp)
        .switchable_models(borril_cli::soup::unpriced_models(rt));
    let agent = coding.extensions.with_skills(definition)?;
    let mut taken = reserved_commands();
    if has_checkpoints {
        taken.push("checkpoints".into());
    }
    let (agent, warnings) = coding.extensions.with_commands(agent, &taken);
    for warning in warnings {
        notices(format!("⚠ {warning}"));
    }
    rt.register_agent(agent).await.map_err(|e| e.to_string())?;
    Ok(())
}

fn agent_config_from_file(
    file: &borril_runtime::ConfigFile,
) -> Result<borril_agent::AgentConfig, String> {
    borril_agent::AgentConfig::from_table(&file.agent)
        .map_err(|e| format!("{}: {e}", file.path.display()))
}

fn load_agent_config(path: Option<&Path>) -> Result<borril_agent::AgentConfig, String> {
    match path
        .map(borril_runtime::ConfigFile::load)
        .transpose()
        .map_err(|e| e.to_string())?
    {
        Some(file) => agent_config_from_file(&file),
        None => Ok(borril_agent::AgentConfig::default()),
    }
}

fn load_extensions(root: &Path, secret_paths: &[String]) -> Result<Extensions, String> {
    Extensions::load_against(
        root,
        user_config_dir(env_var).as_deref(),
        &reserved_commands(),
        secret_paths,
    )
}

fn coding_config(
    args: &CodingArgs,
    path: Option<&Path>,
) -> Result<borril_agent::AgentConfig, String> {
    let mut config = load_agent_config(path)?;
    if let Some(model) = &args.model {
        config.model = Some(model.clone());
    }
    if let Some(effort) = &args.effort {
        config.effort = Some(borril_agent::parse_effort(effort)?);
    }
    if let Some(mode) = &args.mode {
        config.mode = mode.parse()?;
    }
    if args.no_sandbox {
        config.sandbox = false;
    }
    if args.no_notebook {
        config.notebook = None;
    }
    Ok(config)
}

fn coding_target(args: &CodingArgs, writable: bool) -> Result<Target, String> {
    let config_path = user_config_file(env_var);
    let config = coding_config(args, config_path.as_deref())?;
    let model = config
        .model
        .clone()
        .or_else(|| env_var("BORRIL_MODEL").filter(|m| !m.is_empty()))
        .unwrap_or_else(|| borril_agent::DEFAULT_MODEL.to_string());
    if !model.contains('/') {
        return Err(format!("the model must be provider/model, got {model:?}"));
    }
    let cwd = std::env::current_dir().map_err(|e| format!("no current directory: {e}"))?;
    let root = borril_agent::project_root(&cwd)
        .map_err(|e| format!("cannot resolve {}: {e}", cwd.display()))?;
    let db = if args.who.temp {
        ":memory:".to_string()
    } else {
        let db = match &args.db {
            Some(db) => PathBuf::from(db),
            None => borrild::attach::project_db_path(&root, env_var)?,
        };
        if writable && let Some(dir) = db.parent() {
            private_dir(dir)?;
        }
        db.to_string_lossy().into_owned()
    };
    let extensions = load_extensions(&root, &config.secret_paths)?;
    let hooks = ProjectHooks::new(&root, &extensions);
    Ok(Target::Coding(Box::new(Coding {
        root,
        db,
        config,
        config_path,
        model,
        plan: args.plan || args.mode.as_deref() == Some("plan"),
        extensions: Arc::new(extensions),
        hooks,
        args: args.clone(),
        state: borril_plugins::CodingState::default(),
        rules: RuleSource::default(),
    })))
}

async fn sandbox_notice(config: &borril_agent::AgentConfig) -> String {
    let network = if config.sandbox_network {
        "network on"
    } else {
        "no network"
    };
    match borril_agent::os_sandbox(config) {
        None => "⚠ bash is NOT sandboxed: commands can read and write whatever you can \
                 (turned off by --no-sandbox or [agent] sandbox = false)"
            .into(),
        Some(sandbox) => match sandbox.check().await {
            Ok(_) => {
                let missing: Vec<String> = sandbox
                    .missing_writable_paths()
                    .iter()
                    .map(|path| path.display().to_string())
                    .collect();
                let mut notice = format!(
                    "bash is sandboxed by bubblewrap: commands can write only the project \
                     ({network})"
                );
                if !missing.is_empty() {
                    notice.push_str(&format!(
                        "; these writable_paths don't exist, so commands can't write them: {}",
                        missing.join(", ")
                    ));
                }
                notice
            }
            Err(why) => format!(
                "⚠ bash is NOT sandboxed: commands can read and write whatever you can ({why})"
            ),
        },
    }
}

async fn cmd_agent(args: CodingArgs, keys: &ShellKeys) -> ExitCode {
    match agent_command(args, keys).await {
        Ok(code) | Err(code) => code,
    }
}

async fn agent_command(args: CodingArgs, keys: &ShellKeys) -> Result<ExitCode, ExitCode> {
    let output = output_of(&args.turn);
    let interactive = !is_one_turn(&args.message, &args.turn, output);
    let selected_theme = if interactive {
        match resolve_cli_theme(args.display.theme.as_deref()) {
            Ok(theme) => theme,
            Err(e) => return Err(turn_error(output, &e)),
        }
    } else {
        if let Err(e) = theme::validate_flag(args.display.theme.as_deref()) {
            return Err(turn_error(output, &e));
        }
        Theme::default()
    };
    let who = who_of(&args.who).map_err(|e| turn_error(output, &e))?;
    let owner_only = owner_only_flags(&args);
    if let Err(e) = check_read_only_owner_only(&who, &owner_only) {
        return Err(turn_error(output, &e));
    }
    let target = coding_target(&args, who.writable).map_err(|e| turn_error(output, &e))?;
    let Target::Coding(coding) = &target else {
        return Err(usage_error("not the coding agent"));
    };
    let warnings = extension_warnings(coding);
    if !interactive {
        for line in &warnings {
            eprintln!("borril: {}", clean_line(line));
        }
        return Ok(run_one_turn(target, who, args.message, &args.turn, &args.display, keys).await);
    }
    let mut notices = vec![format!(
        "project {}",
        clean_line(&coding.root.display().to_string())
    )];
    if who.writable {
        notices.push(sandbox_notice(&coding.config).await);
    }
    let trust = trust_prompt(coding);
    let shown = if trust.is_some() {
        &coding.extensions.warnings
    } else {
        &warnings
    };
    notices.extend(shown.iter().map(|w| format!("⚠ {}", clean_line(w))));
    let banner = Banner {
        notices,
        mode_name: Some((
            coding.config.mode.permission_mode(),
            coding.config.mode.name().to_string(),
        )),
        owner_only,
        trust,
        project_root: Some(coding.root.clone()),
        accept_edits: None,
        secrets: mention::SecretFiles::from_config(&coding.config),
        ..Banner::default()
    };
    Ok(exit_code(
        interactive_until_exit(
            target,
            who,
            &args.display,
            selected_theme,
            "agent".into(),
            banner,
            keys,
        )
        .await,
    ))
}

async fn cmd_chat(args: ChatArgs, keys: &ShellKeys) -> ExitCode {
    match chat_command(args, keys).await {
        Ok(code) | Err(code) => code,
    }
}

async fn chat_command(args: ChatArgs, keys: &ShellKeys) -> Result<ExitCode, ExitCode> {
    let output = output_of(&args.turn);
    let interactive = !is_one_turn(&args.message, &args.turn, output);
    let selected_theme = if interactive {
        match resolve_cli_theme(args.display.theme.as_deref()) {
            Ok(theme) => theme,
            Err(e) => return Err(turn_error(output, &e)),
        }
    } else {
        if let Err(e) = theme::validate_flag(args.display.theme.as_deref()) {
            return Err(turn_error(output, &e));
        }
        Theme::default()
    };
    let who = who_of(&args.who).map_err(|e| turn_error(output, &e))?;
    let target = chat_target(&args, who.writable).map_err(|e| turn_error(output, &e))?;
    if !interactive {
        return Ok(run_one_turn(target, who, args.message, &args.turn, &args.display, keys).await);
    }
    Ok(exit_code(
        interactive_until_exit(
            target,
            who,
            &args.display,
            selected_theme,
            "chat".into(),
            Banner::default(),
            keys,
        )
        .await,
    ))
}

fn is_one_turn(message: &Option<String>, turn: &TurnArgs, output: Output) -> bool {
    message.is_some()
        || output != Output::Text
        || turn.approve
        || turn.reject.is_some()
        || !turn.answer.is_empty()
        || !turn.answer_text.is_empty()
        || !std::io::stdin().is_terminal()
        || !std::io::stdout().is_terminal()
}

async fn run_one_turn(
    target: Target,
    who: Who,
    message: Option<String>,
    turn_args: &TurnArgs,
    display: &DisplayArgs,
    keys: &ShellKeys,
) -> ExitCode {
    let output = output_of(turn_args);
    let turn = match OneTurn::new(message, turn_args, display) {
        Ok(turn) => turn,
        Err(e) => return turn_error(output, &e),
    };
    run_target(target, who, turn, keys).await
}

#[derive(Clone, Default)]
struct Banner {
    notices: Vec<String>,
    mode_name: Option<(borril_runtime::PermissionMode, String)>,
    owner_only: Vec<&'static str>,
    trust: Option<ui::TrustPrompt>,
    project_root: Option<PathBuf>,
    accept_edits: Option<ui::AcceptEdits>,
    secrets: mention::SecretFiles,
    opened: ui::Opened,
    draft: ui::Draft,
    keys: ShellKeys,
}

fn accept_edits_switch(
    started: &Started,
    on: &Arc<AtomicBool>,
    rules: &RuleSource,
) -> Option<ui::AcceptEdits> {
    let Started::Local(launched, _) = started else {
        return None;
    };
    if rules.is_empty() {
        return None;
    }
    let runtime = launched.runtime.clone();
    let rules = rules.clone();
    let switch = ui::AcceptEdits::new(on.clone(), move |on| rules.apply(&runtime, on));
    switch.set(switch.is_on());
    Some(switch)
}

fn untrusted_hooks(coding: &Coding) -> bool {
    !coding.extensions.project.hooks.is_empty() && !coding.hooks.trusted.load(Ordering::SeqCst)
}

fn extension_warnings(coding: &Coding) -> Vec<String> {
    let mut warnings = coding.extensions.warnings.clone();
    if untrusted_hooks(coding) {
        let file = coding
            .extensions
            .project
            .path
            .as_deref()
            .unwrap_or(Path::new(".borril/borril.toml"))
            .display()
            .to_string();
        warnings.push(match (coding.hooks.answer, &coding.hooks.store) {
            (Some(false), Some(store)) => format!(
                "{file} has hooks you chose not to trust, so they are skipped; remove this \
                 project from {} to be asked again",
                store.path().display()
            ),
            _ => format!(
                "{file} has hooks you have not trusted, so they are skipped; run borril agent \
                 in a terminal to review them"
            ),
        });
    }
    warnings
}

fn trust_prompt(coding: &Coding) -> Option<ui::TrustPrompt> {
    if !untrusted_hooks(coding) || coding.hooks.answer.is_some() {
        return None;
    }
    let store = coding.hooks.store.clone()?;
    let hooks = &coding.extensions.project.hooks;
    let body = trust_dialog_body(hooks, &coding.root);
    let root = coding.root.clone();
    let digest = coding.hooks.digest.clone();
    let trusted = coding.hooks.trusted.clone();
    Some(ui::TrustPrompt {
        dialog: borril_kernel::Dialog {
            id: format!("trust_hooks_{}", &digest[..16]),
            title: format!(
                "Run this project's {} hook{}?",
                hooks.len(),
                if hooks.len() == 1 { "" } else { "s" }
            ),
            body,
            questions: vec![borril_kernel::DialogQuestion {
                id: "trust".into(),
                text: "Trust these hooks? Any change to them or the files they name asks again."
                    .into(),
                options: vec![
                    borril_kernel::DialogOption {
                        id: "skip".into(),
                        label: "Skip them".into(),
                        description: Some(
                            "Remembered too; the hooks never run until they change".into(),
                        ),
                    },
                    borril_kernel::DialogOption {
                        id: "trust".into(),
                        label: "Trust and run them".into(),
                        description: Some("Remembered for this project until they change".into()),
                    },
                ],
                multi_select: false,
                allow_free_text: false,
                recommended: Some("skip".into()),
            }],
        },
        confirm_option: "trust".into(),
        trusted: trusted.clone(),
        on_answer: Arc::new(move |trust| {
            store.record(&root, &digest, trust).map_err(|e| {
                format!("cannot save the answer in {}: {e}", store.path().display())
            })?;
            trusted.store(trust, Ordering::SeqCst);
            Ok(())
        }),
    })
}

fn json_file_model(path: &Path) -> Option<String> {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
        .and_then(|value| {
            value
                .get("model")
                .and_then(Value::as_str)
                .map(str::to_string)
        })
}

fn first_run_model(target: &Target) -> Option<String> {
    match target {
        Target::Coding(coding) => Some(coding.model.clone()),
        Target::Personal { model, .. } => Some(model.clone()),
        Target::Json { path, model, .. } => model.clone().or_else(|| json_file_model(path)),
        Target::Hosted(t) => t.model.clone(),
    }
}

fn first_run_ask(
    model: &str,
    catalog: &borril_providers::ModelCatalog,
    loaded: &borril_cli::credentials::Loaded,
) -> Option<String> {
    let provider = provider_of(model);
    let info = catalog.provider(provider);
    if provider == borril_cli::soup::PROVIDER {
        return (info.is_none() || !loaded.soup).then(|| provider.to_string());
    }
    (!borril_cli::connect::provider_ready(&info?, &loaded.given)).then(|| provider.to_string())
}

async fn first_run(target: Target, keys: &ShellKeys) -> Result<Target, String> {
    let Some(model) = first_run_model(&target) else {
        return Ok(target);
    };
    let keep = match target {
        Target::Coding(_) | Target::Personal { .. } => "pass --model or set BORRIL_MODEL",
        Target::Json { .. } | Target::Hosted(_) => "pass --model",
    };
    let keys = keys.clone();
    let switched = tokio::task::spawn_blocking(move || -> Result<Option<String>, String> {
        let creds = borril_cli::credentials::Credentials::from_env(env_var)?;
        let loaded = creds.load()?;
        let catalog = borril_cli::connect::cli_catalog(env_var)?;
        let Some(provider) = first_run_ask(&model, &catalog, &loaded) else {
            return Ok(None);
        };
        eprintln!("{model} needs credentials for {provider}, and none are stored.");
        let suggested = Some(provider.as_str());
        let access = borril_cli::connect::access(&keys, env_var)?;
        let Some(connected) =
            setup_interactive(&catalog, &creds, suggested, WhenReady::Use, &access)?
        else {
            return Ok(None);
        };
        let soup = connected.provider == borril_cli::soup::PROVIDER;
        if connected.model.is_none() && (soup || connected.provider == provider) {
            return Ok(None);
        }
        let model = connected
            .model
            .or_else(|| borril_cli::connect::model_for(&catalog, &connected.provider));
        match &model {
            Some(model) => eprintln!(
                "Using {} for this run; to keep it, {keep}.",
                clean_line(model)
            ),
            None => eprintln!(
                "{} lists no models; pick one with --model {}/MODEL.",
                connected.provider, connected.provider
            ),
        }
        Ok(model)
    })
    .await
    .map_err(|e| e.to_string())??;
    Ok(match (target, switched) {
        (Target::Coding(mut coding), Some(model)) => {
            coding.model = model;
            Target::Coding(coding)
        }
        (Target::Personal { db, .. }, Some(model)) => Target::Personal { model, db },
        (Target::Json { path, db, .. }, Some(model)) => Target::Json {
            path,
            model: Some(model),
            db,
        },
        (Target::Hosted(mut t), Some(model)) => {
            t.model = Some(model);
            Target::Hosted(t)
        }
        (target, _) => target,
    })
}

fn owner_only_flags(args: &CodingArgs) -> Vec<&'static str> {
    let mut flags = Vec::new();
    if args.plan || args.mode.is_some() {
        flags.push(if args.plan { "--plan" } else { "--mode" });
    }
    if args.no_sandbox {
        flags.push("--no-sandbox");
    }
    flags
}

fn check_read_only_owner_only(who: &Who, owner_only: &[&str]) -> Result<(), String> {
    if who.writable || owner_only.is_empty() {
        return Ok(());
    }
    let them = if owner_only.len() == 1 { "it" } else { "them" };
    Err(format!(
        "{} can't change {}'s agent: this view is read-only. Run borril agent without {them}, \
         or pass --write to change {}'s agent",
        owner_only.join(" and "),
        clean_line(&who.user),
        clean_line(&who.user)
    ))
}

/// Whether another process runs the agent already, with credentials of its own.
async fn is_served(target: &Target) -> bool {
    let db = match target {
        Target::Coding(coding) => Some(&coding.db),
        Target::Personal { db, .. } | Target::Json { db, .. } => Some(db),
        Target::Hosted(t) => t.db.as_ref().or(t.default_db.as_ref()),
    };
    match db.and_then(|db| borril_cli::link::attach_socket(db)) {
        Some(socket) => borrild::attach::connect(&socket).await.is_ok(),
        None => false,
    }
}

async fn interactive_until_exit(
    mut target: Target,
    who: Who,
    display: &DisplayArgs,
    selected_theme: Theme,
    label: String,
    banner: Banner,
    keys: &ShellKeys,
) -> Result<i32, String> {
    check_read_only_owner_only(&who, &banner.owner_only)?;
    let configured = match &target {
        Target::Coding(coding) => coding.model.clone(),
        _ => String::new(),
    };
    let (edits_on, rules) = match &target {
        Target::Coding(coding) => (
            coding.config.mode == borril_agent::Mode::AcceptEdits,
            coding.rules.clone(),
        ),
        _ => (false, RuleSource::default()),
    };
    let edits_on = Arc::new(AtomicBool::new(edits_on));
    let shell = Terminal::from_env();
    let mut may_ask = who.writable;
    loop {
        let begun = async {
            if may_ask && !is_served(&target).await {
                target = first_run(target.clone(), keys).await?;
                may_ask = false;
            }
            start(target.clone(), who.clone(), true, keys).await
        };
        let (started, mut link) = tokio::select! {
            begun = begun => begun?,
            code = stopped(None, &shell) => return Ok(i32::from(code)),
        };
        if matches!(started, Started::Attached) && !banner.owner_only.is_empty() {
            started.stop().await;
            return Err(format!(
                "{} can't change this project's agent: another process runs it and owns its \
                 mode and sandbox. Run borril agent without {}, use /plan in this terminal, \
                 or stop the other one first: `borril agents running` lists it",
                banner.owner_only.join(" and "),
                if banner.owner_only.len() == 1 {
                    "it"
                } else {
                    "them"
                }
            ));
        }
        let mut shown = banner.clone();
        shown.keys = keys.clone();
        shown.accept_edits = accept_edits_switch(&started, &edits_on, &rules);
        let open = OpenAgent::default();
        let (updates_tx, updates_rx) = tokio::sync::mpsc::unbounded_channel();
        link.updates = updates_rx;
        let settings = sync::Settings::new(
            &target,
            &started,
            configured.clone(),
            shown.accept_edits.clone(),
            display.theme.clone(),
            updates_tx,
            keys.clone(),
        );
        shown.opened = open.watcher(shell.clone(), settings, banner.project_root.clone());
        let closed = link.closed.clone();
        let code = interactive(
            link,
            display.into(),
            Some(selected_theme.clone()),
            label.clone(),
            shown,
            &shell,
            open.clone().save(),
        )
        .await;
        let code = match code {
            Ok(code @ (0 | ui::DETACHED)) => {
                open.leave(code == ui::DETACHED, &shell, closed).await;
                Ok(0)
            }
            code => code,
        };
        open.sync.lock().unwrap_or_else(|e| e.into_inner()).take();
        started.stop().await;
        drop(open);
        if code != Ok(ui::OWNER_GONE) {
            return code;
        }
    }
}

type Shown = (Ready, Option<Announced>);

/// The agent this terminal shows, once it is ready, and this process's description when it
/// is the one that runs it.
#[derive(Clone, Default)]
struct OpenAgent {
    shown: Arc<std::sync::Mutex<Option<Shown>>>,
    sync: Arc<std::sync::Mutex<Option<sync::Watching>>>,
}

impl OpenAgent {
    fn watcher(
        &self,
        shell: Terminal,
        settings: sync::Settings,
        project: Option<PathBuf>,
    ) -> ui::Opened {
        let open = self.clone();
        ui::Opened::new(move |ready| {
            let announced = match &ready.backend {
                Backend::Local(_) if ready.who.writable => {
                    borril_cli::link::attach_socket(&ready.db).and_then(|socket| {
                        let (agent, user) = (&ready.template_id, &ready.who.user);
                        Announced::new(&socket, agent, user, &ready.db, project.as_deref()).ok()
                    })
                }
                _ => None,
            };
            let can_detach = announced.is_some() && shell.can_leave();
            *open.shown.lock().unwrap_or_else(|e| e.into_inner()) =
                Some((ready.clone(), announced));
            *open.sync.lock().unwrap_or_else(|e| e.into_inner()) = Some(settings.watch(ready));
            can_detach
        })
    }

    /// Puts a running turn where the next start picks it up, for a process about to end.
    async fn save(self) {
        let taken = self.shown.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some((ready, announced)) = taken {
            if let Backend::Local(runtime) = &ready.backend {
                runtime.shutdown_with_timeout(SHUTDOWN_PATIENCE).await;
            }
            drop(announced);
        }
    }

    /// Leaves the agent the person is done with: runs on without the terminal while a turn
    /// does, or for as long as it takes when they asked to `detach`.
    async fn leave(&self, detach: bool, shell: &Terminal, closed: CancellationToken) {
        let taken = self.shown.lock().unwrap_or_else(|e| e.into_inner()).take();
        let Some((ready, announced)) = taken else {
            return;
        };
        let runtime = match &ready.backend {
            Backend::Local(runtime) => runtime.clone(),
            Backend::Remote(_) => {
                if !detach {
                    background::left(&ready.db).await;
                }
                return;
            }
        };
        let Some(mut announced) = announced.filter(|_| shell.can_leave()) else {
            return;
        };
        if !detach && !background::is_working(&runtime).await {
            return;
        }
        let id = borril_cli::link::attach_socket(&ready.db)
            .and_then(|socket| background::id_of(&socket))
            .unwrap_or_default();
        println!(
            "{} · borril agents attach {id} opens it again · borril agents stop {id} ends it",
            if detach {
                "the agent runs in the background"
            } else {
                "the agent finishes its turn in the background"
            }
        );
        let watch = Watch::new(runtime, ready.clients.clone());
        let stopped = stop_signals(None);
        if let Err(e) = shell.leave() {
            eprintln!("borril: cannot leave the terminal: {e}; stopping the agent");
            return;
        }
        let _ = announced.detached();
        watch.until_done(detach, closed, stopped).await;
    }
}

fn label(file: &str) -> String {
    let name = Path::new(file)
        .file_name()
        .map_or_else(|| file.to_string(), |n| n.to_string_lossy().into_owned());
    clean_line(&name)
}

/// Runs the interface until the person leaves, the agent's host goes away, a signal arrives or
/// the process the shell waits for is gone. When the interface doesn't end after one of the
/// last two, runs `save` and ends this process.
async fn interactive(
    link: HostLink,
    display: Display,
    selected_theme: Option<Theme>,
    label: String,
    banner: Banner,
    shell: &Terminal,
    save: impl Future<Output = ()> + Send + 'static,
) -> Result<i32, String> {
    let stdout = std::io::stdout();
    if !std::io::stdin().is_terminal() || !stdout.is_terminal() {
        return Err(
            "repl needs a terminal; use `borril run FILE -m MESSAGE` (or `borril chat -m \
             MESSAGE` for the personal agent) to send one message"
                .into(),
        );
    }
    let size = terminal::terminal_size_or((80, 24));
    let output = terminal::output();
    let selected = match selected_theme {
        Some(theme) => theme,
        None => resolve_cli_theme(display.theme.as_deref())?,
    };
    let hand_off = ui::HandOff::new();
    let in_tmux = borril_cli::tmux::is_around();
    let opts = UiOptions {
        reasoning: display.reasoning,
        tools: display.tools,
        output,
        theme: selected,
        label,
        notices: banner.notices,
        mode_name: banner.mode_name,
        trust: banner.trust,
        project_root: banner.project_root,
        accept_edits: banner.accept_edits,
        secrets: banner.secrets,
        hand_off: hand_off.clone(),
        opened: banner.opened,
        draft: banner.draft,
        capabilities: borril_cli::terminfo::Capabilities::current(),
        tmux: in_tmux,
        shell_keys: banner.keys,
    };
    let stopped = stopped(Some(hand_off), shell);
    let guard = RawTerminal::enter(output).map_err(|e| format!("cannot use the terminal: {e}"))?;
    let state = guard.screen_state();
    if in_tmux && borril_cli::tmux::writes_csi_u() {
        state.ask_tmux_for_keys();
    }
    let mut stopping = Stopping::watch(stopped, save, state.clone());
    let result = tokio::select! {
        result = ui::run(link, stdout, size, opts, state) => result,
        code = stopping.asked() => Ok(i32::from(code)),
    };
    drop(guard);
    drop(stopping);
    result.map_err(|e| format!("terminal error: {e}"))
}

fn exit_code(code: Result<i32, String>) -> ExitCode {
    match code {
        Ok(code) => ExitCode::from(u8::try_from(code).unwrap_or(EXIT_FAILED)),
        Err(e) => usage_error(&e),
    }
}

async fn cmd_repl(args: ReplArgs, keys: &ShellKeys) -> ExitCode {
    let terminal = std::io::stdin().is_terminal() && std::io::stdout().is_terminal();
    let selected_theme = if terminal {
        match resolve_cli_theme(args.display.theme.as_deref()) {
            Ok(theme) => theme,
            Err(e) => return usage_error(&e),
        }
    } else {
        if let Err(e) = theme::validate_flag(args.display.theme.as_deref()) {
            return usage_error(&e);
        }
        Theme::default()
    };
    let who = match who_of(&args.who) {
        Ok(w) => w,
        Err(e) => return usage_error(&e),
    };
    let (target, fresh) = match target(&args.file, &args.agent, &who, args.who.temp) {
        Ok(t) => t,
        Err(e) => return usage_error(&e),
    };
    if !terminal && let Target::Hosted(t) = &target {
        if !who.writable {
            return usage_error(&who.refusal());
        }
        let extra: Vec<&str> = [
            ("--no-reasoning", args.display.no_reasoning),
            ("--no-tools", args.display.no_tools),
        ]
        .into_iter()
        .filter_map(|(flag, on)| on.then_some(flag))
        .collect();
        let code = exit_code(borril_cli::host::line_repl(t, &extra).await);
        creation_hint(fresh, &args.file);
        return code;
    }
    let code = interactive_until_exit(
        target,
        who,
        &args.display,
        selected_theme,
        label(&args.file),
        Banner::default(),
        keys,
    )
    .await;
    creation_hint(fresh, &args.file);
    exit_code(code)
}

async fn cmd_attach(args: AttachArgs, keys: &ShellKeys) -> ExitCode {
    let selected_theme = match resolve_cli_theme(args.display.theme.as_deref()) {
        Ok(theme) => theme,
        Err(e) => return usage_error(&e),
    };
    let _ = borrild::sys::install_parent_death_signal(None);
    let (link, shutdown) = match attach(args.wire_in, args.wire_out, keys) {
        Ok(v) => v,
        Err(e) => return usage_error(&format!("cannot use the host's pipes: {e}")),
    };
    let code = interactive(
        link,
        (&args.display).into(),
        Some(selected_theme),
        clean_line(&args.label),
        Banner {
            keys: keys.clone(),
            ..Banner::default()
        },
        &Terminal::default(),
        {
            let shutdown = shutdown.clone();
            async move { shutdown.cancel() }
        },
    )
    .await;
    shutdown.cancel();
    exit_code(code)
}

async fn wait_ready(mut link: HostLink) -> Result<(Ready, HostLink), String> {
    loop {
        tokio::select! {
            ready = &mut link.ready => {
                let failure = match ready {
                    Ok(Ok(ready)) => return Ok((ready, link)),
                    Ok(Err(e)) => e,
                    Err(_) => "the agent's host exited before it was ready".into(),
                };
                for line in link.last_output().await {
                    eprintln!("{}", clean_line(&line));
                }
                return Err(failure);
            }
            Some(line) = link.output.recv() => eprintln!("{}", clean_line(&line)),
        }
    }
}

fn read_message(message: Option<String>) -> Result<String, String> {
    let message = match message {
        Some(m) => m,
        None => {
            if std::io::stdin().is_terminal() {
                return Err("no message; pass -m MESSAGE or pipe it on stdin".into());
            }
            let mut text = String::new();
            std::io::stdin()
                .read_to_string(&mut text)
                .map_err(|e| format!("cannot read stdin: {e}"))?;
            text
        }
    };
    if message.trim().is_empty() {
        return Err("the message is empty".into());
    }
    Ok(message)
}

fn suspended_report(
    report: &mut Value,
    interaction: &borril_kernel::PendingInteraction,
    root: Option<&Path>,
) -> u8 {
    report["status"] = json!("suspended");
    report["interaction_id"] = json!(interaction.interaction_id);
    report["kind"] = json!(interaction.kind);
    report["prompt"] = json!(interaction.prompt);
    report["payload"] = interaction.payload.clone();
    if !interaction.prompt.is_empty() {
        eprintln!("⏸ {}", clean_line(&interaction.prompt));
    }
    let dialog = borril_kernel::interaction_dialog(interaction);
    if let Some(dialog) = &dialog {
        report["dialog"] = serde_json::to_value(dialog).unwrap_or_default();
    }
    match dialog {
        Some(dialog) if interaction.kind == borril_kernel::ASK_USER_KIND => {
            for q in &dialog.questions {
                let options: Vec<String> = q
                    .options
                    .iter()
                    .map(|o| format!("{}={}", clean_line(&o.id), clean_line(&o.label)))
                    .collect();
                eprintln!(
                    "  {}: {} [{}]",
                    clean_line(&q.id),
                    clean_line(&q.text),
                    options.join(", ")
                );
            }
            eprintln!(
                "borril: turn waits for an answer (interaction {}); answer it with \
                 --answer QUESTION=OPTION or --answer-text QUESTION=TEXT, or decline with \
                 --reject REASON",
                clean_line(&interaction.interaction_id)
            );
        }
        _ => {
            for line in borril_cli::ui::approval_lines(interaction, root)
                .into_iter()
                .skip(1)
            {
                eprintln!(
                    "{}",
                    line.text
                        .replace(" · e shows them", " · --json shows the payload")
                );
            }
            eprintln!(
                "borril: turn suspended awaiting {} (interaction {}); resume it with \
                 --approve or --reject REASON",
                clean_line(&interaction.kind),
                clean_line(&interaction.interaction_id)
            );
        }
    }
    EXIT_SUSPENDED
}

fn finish_interrupted_output(
    out: &mut impl Write,
    err: &mut impl Write,
    show: bool,
    message_open: bool,
    reasoning_open: bool,
) {
    if show && message_open {
        let _ = writeln!(out);
        let _ = out.flush();
    }
    if reasoning_open {
        let _ = writeln!(err);
    }
    let _ = writeln!(err, "borril: interrupted");
    let _ = err.flush();
}

fn usage_line(usage: &borril_kernel::TokenUsage, cost: f64) -> String {
    format!(
        "in {} out {} · cache r {} w {} · {}",
        tokens(u64::from(usage.input_tokens)),
        tokens(u64::from(usage.output_tokens)),
        tokens(u64::from(usage.cached_read_tokens)),
        tokens(u64::from(usage.cache_write_tokens)),
        dollars(cost)
    )
}

async fn write_start_line(runtime: &BorrilRuntime, ready: &Ready, key: &str, output: Output) {
    if output != Output::Jsonl {
        return;
    }
    let model = runtime
        .template_primary_model(&ready.template_id)
        .await
        .map(|(provider, model)| format!("{provider}/{model}"));
    let _ = jsonl::write_line(
        &mut std::io::stdout(),
        &jsonl::start_line(&ready.template_id, key, model.as_deref()),
    );
}

async fn turn(
    runtime: &BorrilRuntime,
    ready: &Ready,
    key: &str,
    opts: OneTurn,
) -> Result<(u8, Value), String> {
    let root = opts.project_root.clone();
    let root = root.as_deref();
    let session = runtime.session(&ready.template_id, key);
    let mut report = json!({
        "user": key,
        "instance_id": session.instance_id().canonical(),
        "template_id": ready.template_id,
    });
    let pending = runtime
        .inspect(session.instance_id())
        .await
        .map_err(|e| e.to_string())?
        .and_then(|i| i.suspended_interaction);
    let output = opts.output;
    let mut stream = match (opts.reply, pending) {
        (Some(Reply::Decide(decision)), Some(pending)) => {
            let stream = session
                .resume(pending.interaction_id, decision)
                .await
                .map_err(|e| e.to_string())?;
            write_start_line(runtime, ready, key, output).await;
            stream
        }
        (Some(Reply::Answer(answers)), Some(pending)) => {
            let stream = session
                .answer(pending.interaction_id, answers)
                .await
                .map_err(|e| e.to_string())?;
            write_start_line(runtime, ready, key, output).await;
            stream
        }
        (Some(_), None) => {
            return Err(format!(
                "{}'s agent has no suspended turn to approve, reject or answer",
                clean_line(key)
            ));
        }
        (None, Some(pending)) => {
            write_start_line(runtime, ready, key, output).await;
            let code = suspended_report(&mut report, &pending, root);
            return Ok((code, report));
        }
        (None, None) => {
            let message = read_message(opts.message)?;
            let stream = session.send(message).await.map_err(|e| e.to_string())?;
            write_start_line(runtime, ready, key, output).await;
            stream
        }
    };
    let show = output == Output::Text;
    let lines = output == Output::Jsonl;
    let reasoning = show && opts.display.reasoning;
    let tools = show && opts.display.tools;
    let mut out = std::io::stdout();
    let mut err = std::io::stderr();
    let mut text = String::new();
    let mut streamed = false;
    let mut message_open = false;
    let mut reasoning_open = false;
    let mut cost = 0.0;
    let mut outcome = None;
    let mut watcher = tokio::spawn(stop_signals(None));
    loop {
        let event = tokio::select! {
            event = stream.next() => event,
            code = &mut watcher => {
                let code = code.unwrap_or(EXIT_INTERRUPTED);
                session.cancel().await;
                finish_interrupted_output(
                    &mut out,
                    &mut err,
                    show,
                    message_open,
                    reasoning_open,
                );
                report["status"] = json!("interrupted");
                return Ok((code, report));
            }
        };
        let Some(event) = event else { break };
        let line = lines.then(|| event.clone());
        match event {
            AgentEvent::MessageStart { .. } => {
                text.clear();
                streamed = false;
                if reasoning_open {
                    let _ = writeln!(err);
                    reasoning_open = false;
                }
            }
            AgentEvent::MessageDelta { delta, .. } => {
                text.push_str(&delta);
                streamed = true;
                if show {
                    let shown = clean(&delta);
                    if !shown.is_empty() {
                        let _ = write!(out, "{shown}");
                        let _ = out.flush();
                        message_open = true;
                    }
                }
            }
            AgentEvent::MessageEnd { text: full, .. } => {
                if show {
                    if !streamed {
                        let _ = write!(out, "{}", clean(&full));
                    }
                    let _ = writeln!(out);
                    message_open = false;
                }
                text = full;
            }
            AgentEvent::ReasoningDelta { delta, .. } if reasoning => {
                let shown = clean(&delta);
                if !shown.is_empty() {
                    let _ = write!(err, "{shown}");
                    let _ = err.flush();
                    reasoning_open = true;
                }
            }
            AgentEvent::ToolCallStarted {
                tool_name, args, ..
            } if tools => {
                if reasoning_open {
                    let _ = writeln!(err);
                    reasoning_open = false;
                }
                let _ = writeln!(
                    err,
                    "● {}({})",
                    clean_line(&tool_name),
                    truncate(&clean_line(&args.to_string()), 160)
                );
            }
            AgentEvent::Usage { cost_usd, .. } => cost += cost_usd,
            AgentEvent::Suspended { interaction, .. } => outcome = Some(Err(interaction)),
            AgentEvent::TurnFinished {
                outcome: o,
                cost: whole_turn,
                ..
            } => {
                if let Some(whole_turn) = whole_turn {
                    cost = CostBreakdown::from(whole_turn).total_usd;
                }
                outcome = Some(Ok(o));
            }
            _ => {}
        }
        if let Some(line) = line.and_then(jsonl::event_line) {
            let _ = jsonl::write_line(&mut out, &line);
        }
    }
    if reasoning_open {
        let _ = writeln!(err);
    }
    watcher.abort();
    report["turn_id"] = json!(stream.turn_id());
    report["cost_usd"] = json!(cost);
    let code = match outcome {
        Some(Ok(TurnOutcome::Completed { output, usage })) => {
            if opts.usage {
                eprintln!("{}", usage_line(&usage, cost));
            }
            report["status"] = json!("completed");
            report["text"] = json!(text);
            report["output"] = output;
            report["usage"] = serde_json::to_value(usage).unwrap_or_default();
            EXIT_COMPLETED
        }
        Some(Err(interaction)) => suspended_report(&mut report, &interaction, root),
        Some(Ok(TurnOutcome::Failed {
            code,
            detail,
            usage,
        })) => {
            if opts.usage {
                eprintln!("{}", usage_line(&usage, cost));
            }
            report["status"] = json!("failed");
            report["code"] = json!(format!("{code:?}"));
            report["detail"] = json!(detail);
            report["usage"] = serde_json::to_value(usage).unwrap_or_default();
            eprintln!("borril: turn failed ({code:?}): {}", clean_line(&detail));
            EXIT_FAILED
        }
        Some(Ok(TurnOutcome::GateFailed {
            last_draft,
            diagnostics,
            usage,
        })) => {
            if opts.usage {
                eprintln!("{}", usage_line(&usage, cost));
            }
            report["status"] = json!("failed");
            report["code"] = json!("GateFailed");
            report["detail"] = json!(diagnostics);
            report["last_draft"] = last_draft.clone();
            report["usage"] = serde_json::to_value(usage).unwrap_or_default();
            if opts.output == Output::Text {
                eprintln!(
                    "borril: the reply failed its checks: {}",
                    clean_line(&diagnostics)
                );
                let draft = match &last_draft {
                    Value::Null => String::new(),
                    Value::String(text) => text.clone(),
                    other => serde_json::to_string(other).unwrap_or_default(),
                };
                let draft = clean(&draft);
                if !draft.trim().is_empty() {
                    eprintln!("borril: last draft:");
                    for line in draft.trim_end().lines() {
                        eprintln!("  {}", clean_line(line));
                    }
                }
            }
            EXIT_FAILED
        }
        Some(Ok(TurnOutcome::BudgetExhausted { output, usage })) => {
            if opts.usage {
                eprintln!("{}", usage_line(&usage, cost));
            }
            let message = output
                .as_str()
                .map(str::to_string)
                .unwrap_or_else(|| serde_json::to_string(&output).unwrap_or_default());
            report["status"] = json!("failed");
            report["code"] = json!("BudgetExhausted");
            report["detail"] = json!(message);
            report["usage"] = serde_json::to_value(usage).unwrap_or_default();
            if opts.output == Output::Text {
                eprintln!("borril: {}", clean_line(&message));
            }
            EXIT_FAILED
        }
        Some(Ok(TurnOutcome::Suspended { interaction, .. })) => {
            suspended_report(&mut report, &interaction, root)
        }
        None => {
            report["status"] = json!("failed");
            report["detail"] = json!("turn ended without an outcome");
            if opts.output == Output::Text {
                eprintln!("borril: turn ended without an outcome");
            }
            EXIT_FAILED
        }
    };
    Ok((code, report))
}

async fn cmd_run(args: RunArgs, keys: &ShellKeys) -> ExitCode {
    let output = output_of(&args.turn);
    if let Err(e) = theme::validate_flag(args.display.theme.as_deref()) {
        return turn_error(output, &e);
    }
    let who = match who_of(&args.who) {
        Ok(w) => w,
        Err(e) => return turn_error(output, &e),
    };
    let turn = match OneTurn::new(args.message, &args.turn, &args.display) {
        Ok(turn) => turn,
        Err(e) => return turn_error(output, &e),
    };
    match target(&args.file, &args.agent, &who, args.who.temp) {
        Ok((t, fresh)) => {
            let code = run_target(t, who, turn, keys).await;
            creation_hint(fresh, &args.file);
            code
        }
        Err(e) => turn_error(output, &e),
    }
}

async fn run_target(target: Target, who: Who, mut opts: OneTurn, keys: &ShellKeys) -> ExitCode {
    let output = opts.output;
    if let Target::Coding(coding) = &target {
        opts.project_root = Some(coding.root.clone());
    }
    if !who.writable {
        return turn_error(output, &who.refusal());
    }
    let (started, link) = match start(target, who, false, keys).await {
        Ok(v) => v,
        Err(e) => return turn_error(output, &e),
    };
    let result = match wait_ready(link).await {
        Ok((ready, link)) => {
            let key = ready.who.user.clone();
            let Backend::Local(runtime) = ready.backend.clone() else {
                started.stop().await;
                return turn_error(output, &held_by_another(&ready.db).await);
            };
            let forward = tokio::spawn(async move {
                let mut output = link.output;
                while let Some(line) = output.recv().await {
                    eprintln!("{}", clean_line(&line));
                }
            });
            let session = borril_kernel::InstanceId::new(&ready.template_id, &key);
            let result = match borril_cli::soup::wake(&runtime, &session, keys).await {
                Ok(()) => turn(&runtime, &ready, &key, opts).await,
                Err(e) => Err(e),
            };
            forward.abort();
            result
        }
        Err(e) => Err(e),
    };
    started.stop().await;
    match result {
        Ok((code, report)) => {
            match output {
                Output::Json => println!("{report}"),
                Output::Jsonl => {
                    let _ = jsonl::write_line(&mut std::io::stdout(), &jsonl::result_line(&report));
                }
                Output::Text => {}
            }
            ExitCode::from(code)
        }
        Err(e) => turn_error(output, &e),
    }
}

fn source_db_path(raw: &str) -> Result<PathBuf, String> {
    match borrild::StoreLocation::parse(raw) {
        Ok(borrild::StoreLocation::Sqlite(path)) => Ok(path),
        Ok(borrild::StoreLocation::Memory) => {
            Err("an in-memory database keeps nothing stored to read".into())
        }
        Ok(location) => Err(format!(
            "borril agents reads SQLite files only, not {location}"
        )),
        Err(e) => Err(e),
    }
}

async fn locate(agent: Option<&str>, source: &Source) -> Result<(PathBuf, Option<String>), String> {
    let source_db = match source.db.as_deref() {
        Some(raw) => Some(source_db_path(raw)?.to_string_lossy().into_owned()),
        None => None,
    };
    let chat = || -> Result<PathBuf, String> {
        match &source_db {
            Some(db) => Ok(PathBuf::from(db)),
            None => env_chat_db(),
        }
    };
    let Some(agent) = agent else {
        return Ok((chat()?, None));
    };
    if !is_agent_file(agent) {
        return Ok((chat()?, Some(agent.to_string())));
    }
    let file = agent_path(agent);
    if !file.is_file() {
        return Err(format!("no such file: {}", file.display()));
    }
    let default = identity::default_db(&file, env_var("BORRIL_HOME"));
    if agent.ends_with(".json") {
        let template = agent_file::load(&file)?.id().to_string();
        let db = source_db.map_or(default, PathBuf::from);
        return Ok((db, Some(template)));
    }
    let (template, db) = borril_cli::host::describe(
        &interpreter(agent, source.python.as_deref(), source.node.as_deref()),
        agent,
        source_db.as_deref(),
        &default.to_string_lossy(),
    )
    .await?;
    match db {
        Some(db) => match borrild::StoreLocation::parse(&db) {
            Ok(borrild::StoreLocation::Sqlite(path)) => Ok((path, Some(template))),
            Ok(borrild::StoreLocation::Memory) => Err(format!(
                "{} keeps its agents in memory, so nothing is stored to read",
                clean_line(agent)
            )),
            _ if db.contains("://") => Err(format!(
                "{} keeps its agents in {}; borril agents reads SQLite files only",
                clean_line(agent),
                clean_line(&borril_cli::input_history::display_db(&db))
            )),
            _ => Err(format!(
                "{} keeps its agents in memory, so nothing is stored to read",
                clean_line(agent)
            )),
        },
        None => Err(format!(
            "{} keeps its agents in memory, so nothing is stored to read",
            clean_line(agent)
        )),
    }
}

async fn agents_list(args: ListArgs) -> Result<(), String> {
    let (db, template) = locate(args.file.as_deref(), &args.source).await?;
    let store = agents::open(&db)?;
    let rows = agents::list(&store, template.as_deref()).await?;
    if args.source.json {
        let rows: Vec<Value> = rows.iter().map(agents::row_json).collect();
        println!("{}", Value::Array(rows));
    } else if rows.is_empty() {
        println!("no agents in {}", db.display());
    } else {
        for line in agents::table(&rows, borril_runtime::time::now_epoch_ms()) {
            println!("{line}");
        }
    }
    Ok(())
}

async fn agent_row(
    agent: &AgentRef,
) -> Result<
    (
        borril_runtime::SqliteStore,
        borril_kernel::InstanceId,
        borril_runtime::InstanceInspection,
    ),
    String,
> {
    let (db, template) = locate(Some(&agent.agent), &agent.source).await?;
    let template = template.unwrap_or_default();
    let user = match &agent.user {
        Some(user) => user.clone(),
        None => login_name(env_var)
            .ok_or("cannot tell your login name from $USER or $LOGNAME; pass --user ID")?,
    };
    let store = agents::open(&db)?;
    let id = borril_kernel::InstanceId::new(template, user);
    let row = borril_runtime::BorrilStore::inspect_instance(&store, &id)
        .await
        .map_err(|e| e.to_string())?
        .ok_or_else(|| {
            format!(
                "no agent {} for user {} in {}",
                clean_line(&id.template_id),
                clean_line(&id.key),
                db.display()
            )
        })?;
    Ok((store, id, row))
}

async fn agents_show(agent: AgentRef) -> Result<(), String> {
    let (_, _, row) = agent_row(&agent).await?;
    if agent.source.json {
        let mut value = serde_json::to_value(&row).unwrap_or_default();
        if let Some(object) = value.as_object_mut() {
            object.remove("active_subagents");
        }
        println!("{value}");
    } else {
        for line in agents::details(&row, borril_runtime::time::now_epoch_ms()) {
            println!("{line}");
        }
    }
    Ok(())
}

async fn agents_history(args: HistoryArgs) -> Result<(), String> {
    let (store, id, row) = agent_row(&args.agent).await?;
    let messages = agents::messages(&store, &id).await?;
    let recent = history::last_exchanges(&messages, args.last);
    if args.agent.source.json {
        let items: Vec<Value> = recent.iter().map(agents::message_json).collect();
        println!(
            "{}",
            json!({
                "agent": id.template_id,
                "user": id.key,
                "summarized": agents::compacted(&row),
                "messages": items,
            })
        );
        return Ok(());
    }
    if agents::compacted(&row) || recent.len() < messages.len() {
        println!(
            "{}",
            if agents::compacted(&row) {
                "┄ earlier conversation summarized ┄"
            } else {
                "┄ earlier messages not shown ┄"
            }
        );
    }
    for message in recent {
        for line in history::render(message) {
            println!("{line}");
        }
    }
    Ok(())
}

fn refuse(code: u8, message: &str) -> ExitCode {
    eprintln!("borril: {}", clean_line(message));
    ExitCode::from(code)
}

fn confirm_delete(question: &str) -> bool {
    eprint!("{question} [y/N] ");
    let _ = std::io::stderr().flush();
    let mut answer = String::new();
    if std::io::stdin().read_line(&mut answer).is_err() {
        return false;
    }
    matches!(answer.trim().to_lowercase().as_str(), "y" | "yes")
}

fn left_behind(db: &Path, template: &str) -> Vec<String> {
    let mut kept = Vec::new();
    if template == borril_agent::AGENT_ID
        && let Some(dir) = db.parent().map(|dir| dir.join("checkpoints"))
        && dir.is_dir()
    {
        kept.push(format!(
            "the coding agent's file checkpoints in {}; /clear all in borril agent removes them",
            dir.display()
        ));
    }
    kept
}

async fn agents_delete(args: borril_cli::cli::DeleteArgs) -> ExitCode {
    let agent = &args.agent;
    let (db, template) = match locate(Some(&agent.agent), &agent.source).await {
        Ok((db, template)) => (db, template.unwrap_or_default()),
        Err(e) => return refuse(EXIT_FAILED, &e),
    };
    let user = if args.all_users {
        None
    } else {
        let who =
            match identity::resolve(agent.user.clone(), args.write, false, login_name(env_var)) {
                Ok(who) => who,
                Err(e) => return refuse(EXIT_USAGE, &e),
            };
        if !who.writable {
            return refuse(
                EXIT_USAGE,
                &format!(
                    "{} is not your login name; pass --write to delete {}'s agent",
                    who.user, who.user
                ),
            );
        }
        Some(who.user)
    };
    let rows = match agents::open(&db) {
        Ok(store) => match agents::list(&store, Some(&template)).await {
            Ok(rows) => rows,
            Err(e) => return refuse(EXIT_FAILED, &e),
        },
        Err(e) => return refuse(EXIT_FAILED, &e),
    };
    let rows: Vec<_> = rows
        .into_iter()
        .filter(|row| user.as_deref().is_none_or(|u| agents::user_of(row) == u))
        .collect();
    let whom = match &user {
        Some(user) => format!(
            "agent {} for user {}",
            clean_line(&template),
            clean_line(user)
        ),
        None => format!("agent {} for every user", clean_line(&template)),
    };
    let db_arg = borril_cli::input_history::display_db(&db.to_string_lossy());
    let data_dir = borril_runtime::paths::data_dir(env_var);
    let row_users: Vec<String> = rows.iter().map(agents::user_of).collect();
    let leftover: Vec<String> = match &data_dir {
        Some(dir) => {
            let candidates = match &user {
                Some(user) => vec![user.clone()],
                None => borril_cli::input_history::stored_users(dir, &template, &db_arg),
            };
            candidates
                .into_iter()
                .filter(|candidate| {
                    !row_users.contains(candidate)
                        && std::fs::symlink_metadata(borril_cli::input_history::path(
                            dir, &template, candidate, &db_arg,
                        ))
                        .is_ok()
                })
                .collect()
        }
        None => Vec::new(),
    };
    let mut kept = Vec::new();
    let mut cleaned = None;
    let skip_delete = rows.is_empty();
    if !args.yes {
        if !std::io::stdin().is_terminal() {
            return refuse(
                EXIT_USAGE,
                "stdin is not a terminal, so borril cannot ask; pass --yes to delete",
            );
        }
        let question = if !skip_delete {
            for line in agents::table(&rows, borril_runtime::time::now_epoch_ms()) {
                eprintln!("{line}");
            }
            let extra = if leftover.is_empty() {
                String::new()
            } else {
                format!(
                    ", and the input history left behind by {}",
                    clean_line(&leftover.join(", "))
                )
            };
            Some(format!(
                "Delete the {whom} in {}, with their sandbox workspaces and input history{extra}? \
                 This cannot be undone.",
                db.display()
            ))
        } else if !leftover.is_empty() {
            Some(format!(
                "Nothing is stored for the {whom} in {}, but input history is left behind by {}. \
                 Remove it?",
                db.display(),
                clean_line(&leftover.join(", "))
            ))
        } else {
            None
        };
        if let Some(question) = question
            && !confirm_delete(&question)
        {
            eprintln!("nothing deleted");
            return ExitCode::SUCCESS;
        }
    }
    let label = terminal_label(user.as_deref().unwrap_or("delete"));
    let remote = if skip_delete {
        None
    } else {
        match borril_cli::link::attach_socket(&db_arg) {
            Some(socket) => borril_cli::link::Remote::connect(&socket, false, label)
                .await
                .ok(),
            None => None,
        }
    };
    let (deleted, failure): (Vec<Value>, Option<String>) = if skip_delete {
        (Vec::new(), None)
    } else if let Some(remote) = remote {
        let Some(user) = &user else {
            return refuse(
                EXIT_USAGE,
                &format!(
                    "another process holds {} and serves it on its attach socket, which can \
                     delete one user's agent only; stop that process, or delete from the host \
                     with Agent.delete() or agent.delete",
                    db.display()
                ),
            );
        };
        if let Err(e) = check_attached(&remote, &template, &db_arg).await {
            return refuse(EXIT_USAGE, &e);
        }
        let link = Backend::Remote(remote).session(&template, user.clone());
        match link.delete_session().await {
            Ok(deletion) => (
                vec![deletion]
                    .into_iter()
                    .filter(|d| d["existed"] == true)
                    .collect(),
                None,
            ),
            Err(e) => (Vec::new(), Some(e)),
        }
    } else {
        let location = match borrild::StoreLocation::parse(&db_arg) {
            Ok(location) => location,
            Err(e) => return refuse(EXIT_FAILED, &e),
        };
        let opened = match location.open(borril_runtime::UpgradePolicy::Explicit).await {
            Ok(opened) => opened,
            Err(e) if e.downcast_ref::<borrild::DatabaseHeld>().is_some() => {
                return refuse(
                    EXIT_USAGE,
                    &format!(
                        "another process holds {} ({e}) and does not answer on its attach \
                         socket; stop it, then delete again",
                        db.display()
                    ),
                );
            }
            Err(e) => return refuse(EXIT_FAILED, &e.to_string()),
        };
        kept = left_behind(&db, &template);
        let sandbox_root = {
            let mut root = db.clone().into_os_string();
            root.push(".sandbox");
            PathBuf::from(root)
        };
        let mut builder = BorrilRuntime::builder()
            .store(opened.store.clone())
            .exclusive_store(true)
            .maintenance(false);
        if sandbox_root.is_dir() {
            builder = builder.plugin(borril_plugins::SandboxPlugin::new(&sandbox_root));
            cleaned = Some(sandbox_root);
        }
        let runtime = match builder.build().await {
            Ok(runtime) => runtime,
            Err(e) => return refuse(EXIT_FAILED, &e.to_string()),
        };
        let to_json = |deletions: Vec<borril_runtime::InstanceDeletion>| -> Vec<Value> {
            deletions
                .into_iter()
                .filter(|d| d.existed)
                .map(|d| serde_json::to_value(d).unwrap_or_default())
                .collect()
        };
        let outcome = match &user {
            Some(user) => match runtime
                .delete_instance(&borril_kernel::InstanceId::new(
                    template.clone(),
                    user.clone(),
                ))
                .await
            {
                Ok(deletion) => (to_json(vec![deletion]), None),
                Err(e) => (Vec::new(), Some(e.to_string())),
            },
            None => match runtime.delete_agent(&template).await {
                Ok(deleted) => (to_json(deleted), None),
                Err(borril_runtime::RuntimeError::AgentDeletionIncomplete {
                    deleted,
                    source,
                    ..
                }) => (to_json(deleted), Some(source.to_string())),
                Err(e) => (Vec::new(), Some(e.to_string())),
            },
        };
        let _ = runtime
            .shutdown_with_timeout(std::time::Duration::from_secs(5))
            .await;
        drop(opened);
        outcome
    };
    let mut history_failures = Vec::new();
    let mut history_removed = Vec::new();
    if let Some(dir) = data_dir {
        let mut targets: Vec<borril_kernel::InstanceId> = Vec::new();
        for deletion in &deleted {
            let Some(id) = deletion
                .get("instance_id")
                .and_then(Value::as_str)
                .and_then(|s| borrild::wire::parse_instance_id(s).ok())
            else {
                continue;
            };
            if !targets.iter().any(|t| t.canonical() == id.canonical()) {
                targets.push(id);
            }
        }
        if failure.is_none()
            && let Some(user) = &user
        {
            let id = borril_kernel::InstanceId::new(template.clone(), user.clone());
            if !targets.iter().any(|t| t.canonical() == id.canonical()) {
                targets.push(id);
            }
        }
        for left in &leftover {
            let id = borril_kernel::InstanceId::new(template.clone(), left.clone());
            if !targets.iter().any(|t| t.canonical() == id.canonical()) {
                targets.push(id);
            }
        }
        for id in targets {
            let existed = std::fs::symlink_metadata(borril_cli::input_history::path(
                &dir,
                &id.template_id,
                &id.key,
                &db_arg,
            ))
            .is_ok();
            match borril_cli::input_history::remove(&dir, &id.template_id, &id.key, &db_arg) {
                Ok(()) if existed && leftover.contains(&id.key) => {
                    history_removed.push(id.canonical());
                }
                Ok(()) => {}
                Err(e) => history_failures.push(json!({
                    "instance_id": id.canonical(),
                    "error": e.to_string(),
                })),
            }
        }
    }
    if agent.source.json {
        let mut report = json!({
            "agent": template,
            "user": user,
            "deleted": deleted,
            "sandbox_root": cleaned,
            "left_behind": kept,
        });
        if let Some(error) = &failure {
            report["error"] = json!(error);
        }
        if !history_failures.is_empty() {
            report["history_errors"] = json!(history_failures);
        }
        if !history_removed.is_empty() {
            report["leftover_history_removed"] = json!(history_removed);
        }
        println!("{report}");
    } else {
        for deletion in &deleted {
            println!(
                "deleted {} ({} entries)",
                clean_line(deletion["instance_id"].as_str().unwrap_or_default()),
                deletion["history_entries"]
            );
        }
        for id in &history_removed {
            println!(
                "removed the input history left behind by {}",
                clean_line(id)
            );
        }
        if deleted.is_empty() && failure.is_none() && history_removed.is_empty() {
            println!("nothing stored for {whom} in {}", db.display());
        }
        if let Some(root) = cleaned.filter(|_| !deleted.is_empty()) {
            println!("removed their sandbox workspaces under {}", root.display());
        }
        for line in &kept {
            println!("left behind: {line}");
        }
    }
    if let Some(error) = failure {
        return refuse(
            EXIT_FAILED,
            &format!(
                "{error}; {} deleted before it stopped, run the command again to finish",
                deleted.len()
            ),
        );
    }
    if !history_failures.is_empty() {
        let details: Vec<String> = history_failures
            .iter()
            .map(|f| {
                format!(
                    "{}: {}",
                    f["instance_id"].as_str().unwrap_or_default(),
                    f["error"].as_str().unwrap_or_default()
                )
            })
            .collect();
        return refuse(
            EXIT_FAILED,
            &format!(
                "could not remove the input history of {} deleted session{}: {}",
                history_failures.len(),
                if history_failures.len() == 1 { "" } else { "s" },
                details.join("; ")
            ),
        );
    }
    ExitCode::SUCCESS
}

fn config_rules(
    file: Option<&borril_runtime::ConfigFile>,
    profile: borril_runtime::Profile,
) -> Vec<String> {
    file.map(|f| {
        f.permission_rules(profile)
            .iter()
            .map(ToString::to_string)
            .collect()
    })
    .unwrap_or_default()
}

async fn agents_running(json: bool) {
    let running = background::running().await;
    if json {
        let rows: Vec<Value> = running.iter().map(background::json_of).collect();
        println!("{}", Value::Array(rows));
    } else if running.is_empty() {
        println!("no agent is running");
    } else {
        for line in background::table(&running, borril_runtime::time::now_epoch_ms()) {
            println!("{line}");
        }
    }
}

async fn agents_stop(ids: &[String], all: bool) -> Result<(), String> {
    let running = background::running().await;
    let targets = if all {
        running.iter().filter(|r| r.is_detached()).collect()
    } else {
        ids.iter()
            .map(|id| background::choose(&running, id))
            .collect::<Result<Vec<_>, _>>()?
    };
    if targets.is_empty() {
        println!("no agent runs in the background");
    }
    let mut failed = Vec::new();
    for target in targets {
        match background::stop(target).await {
            Ok(()) => println!("stopped {}", target.id),
            Err(e) => failed.push(e),
        }
    }
    if failed.is_empty() {
        Ok(())
    } else {
        Err(failed.join("; "))
    }
}

/// Runs a command that opens the interface in a process that can leave the terminal.
/// `None` means the command runs in this one.
fn detachable(command: &Command, keys: &ShellKeys) -> Option<ExitCode> {
    if let Command::Agents(AgentsCommand::Attach { id }) = command {
        if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
            return Some(usage_error("borril agents attach needs a terminal"));
        }
        let runtime = match tokio::runtime::Runtime::new() {
            Ok(runtime) => runtime,
            Err(e) => return Some(usage_error(&format!("cannot start: {e}"))),
        };
        let running = runtime.block_on(background::running());
        let record = match background::choose(&running, id) {
            Ok(one) => match &one.record {
                Some(record) => record,
                None => {
                    return Some(usage_error(&format!(
                        "{} runs inside another program; open it with borril repl FILE",
                        one.id
                    )));
                }
            },
            Err(e) => return Some(usage_error(&e)),
        };
        return background::run_detachable(
            &background::reopen_args(record),
            Some(&record.cwd),
            keys,
        )
        .map(ExitCode::from);
    }
    if !is_interactive(command) || Terminal::is_child() {
        return None;
    }
    let args: Vec<std::ffi::OsString> = std::env::args_os().skip(1).collect();
    background::run_detachable(&args, None, keys).map(ExitCode::from)
}

async fn cmd_agents(command: AgentsCommand) -> ExitCode {
    let result = match command {
        AgentsCommand::List(args) => agents_list(args).await,
        AgentsCommand::Show(args) => agents_show(args).await,
        AgentsCommand::History(args) => agents_history(args).await,
        AgentsCommand::Delete(args) => return agents_delete(args).await,
        AgentsCommand::Running { json } => {
            agents_running(json).await;
            Ok(())
        }
        AgentsCommand::Stop { ids, all } => agents_stop(&ids, all).await,
        AgentsCommand::Attach { .. } => {
            Err("cannot start a second borril process to open the agent".into())
        }
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("borril: {}", clean_line(&e));
            ExitCode::from(EXIT_FAILED)
        }
    }
}

struct Doctor {
    checks: Vec<Value>,
}

impl Doctor {
    fn check(&mut self, status: &str, name: &str, detail: impl Into<String>) {
        self.checks
            .push(json!({ "name": name, "status": status, "detail": detail.into() }));
    }

    fn failed(&self) -> bool {
        self.checks.iter().any(|c| c["status"] == "fail")
    }
}

fn doctor_limits(limits: &borril_runtime::EffectiveLimits) -> Vec<Value> {
    use borril_runtime::{Limit, LimitName};
    let mut out: Vec<Value> = limits
        .entries()
        .into_iter()
        .map(|(name, value, source)| {
            json!({
                "key": name.key(),
                "value": name.render(value),
                "source": source.to_string(),
            })
        })
        .collect();
    let ceiling = match limits.get(LimitName::TurnSpend) {
        Limit::At(cap) => borril_runtime::format_usd(
            cap.saturating_add(limits.get(LimitName::WrapUpAllowance).value().unwrap_or(0)),
        ),
        _ => "none".into(),
    };
    out.push(json!({
        "key": "turn_spend_ceiling",
        "value": ceiling,
        "source": "spend per turn + wrap-up allowance",
    }));
    out
}

fn env_set(name: &str) -> bool {
    std::env::var(name).is_ok_and(|v| !v.trim().is_empty())
}

fn db_problem(db: &str) -> Option<String> {
    if db == ":memory:" || db.contains("://") {
        return None;
    }
    let path = Path::new(db);
    let parent = match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p.to_path_buf(),
        _ => PathBuf::from("."),
    };
    if !parent.is_dir() {
        return Some(format!(
            "the directory for database {db} does not exist; create {}",
            parent.display()
        ));
    }
    let probe = parent.join(format!(".borril-doctor-{}", std::process::id()));
    match std::fs::File::create(&probe) {
        Ok(_) => {
            let _ = std::fs::remove_file(&probe);
            None
        }
        Err(_) => Some(format!(
            "the directory for database {db} is not writable: {}",
            parent.display()
        )),
    }
}

async fn schema_info(raw_db: &str, profile: &str, doctor: &mut Doctor) -> Value {
    let db = borril_cli::input_history::display_db(raw_db);
    let status = match borrild::StoreLocation::parse(raw_db) {
        Ok(location) => location.schema_status().await,
        Err(e) => Err(e),
    };
    let status = match status {
        Ok(status) => status,
        Err(_) if !raw_db.contains("://") && !Path::new(raw_db).exists() => {
            return json!({ "exists": false, "build": borril_runtime::store::upgrade::CURRENT_SCHEMA_VERSION });
        }
        Err(e) => {
            doctor.check("warn", "schema", e);
            return Value::Null;
        }
    };
    let pending = status.current > 0 && status.current < status.target;
    let newer = status.current > status.target;
    let production = profile == "production";
    if newer {
        doctor.check(
            "fail",
            "schema",
            format!(
                "the database has schema {}, newer than this build's {}: upgrade Borril",
                status.current, status.target
            ),
        );
    } else if pending && production {
        doctor.check(
            "fail",
            "schema",
            format!(
                "production refuses to start on schema {}: run borrild upgrade --db {db}",
                status.current
            ),
        );
    } else if pending {
        doctor.check(
            "warn",
            "schema",
            format!(
                "schema {} is upgraded to {} on next open, after a backup to {db}.schema{}.bak",
                status.current, status.target, status.current
            ),
        );
    }
    json!({
        "exists": true,
        "version": status.current,
        "build": status.target,
        "upgrade_pending": pending,
        "newer_than_build": newer,
        "production_refuses": newer || (pending && production),
    })
}

async fn node_report(doctor: &mut Doctor, flag: Option<&Path>) -> Value {
    let node = find_node(flag);
    let named = flag.is_some() || env_var("BORRIL_NODE").is_some_and(|v| !v.is_empty());
    let mut info = json!({
        "path": node.display().to_string(),
        "version": null,
        "sdk": false,
        "sdk_protocol_version": null,
    });
    let sdk = match probe_node(&node, Path::new(".")).await {
        Ok(sdk) => sdk,
        Err(e) => {
            if named {
                doctor.check("warn", "node", e);
            }
            return info;
        }
    };
    info["version"] = json!(sdk.version);
    let version = sdk.check_version(&node);
    let Ok(host) = &sdk.host else {
        if named && let Err(e) = version {
            doctor.check("warn", "node", e);
        }
        return info;
    };
    if let Err(e) = version {
        doctor.check("warn", "node", e);
        return info;
    }
    let protocol = node_sdk_protocol(&node, host).await;
    info["sdk"] = json!(protocol.is_some());
    info["sdk_protocol_version"] = json!(protocol);
    match protocol.as_deref() {
        Some(borrild::wire::PROTOCOL_VERSION) => {}
        Some(protocol) => doctor.check(
            "warn",
            "protocol",
            format!(
                "the TypeScript SDK speaks protocol {protocol} and borril {}; upgrade the older \
                 one with `npm install borril@latest` or `borril upgrade`",
                borrild::wire::PROTOCOL_VERSION
            ),
        ),
        None => doctor.check(
            "warn",
            "node",
            format!(
                "{} cannot load the borril npm package at {}",
                node.display(),
                host.display()
            ),
        ),
    }
    info
}

async fn doctor_report(args: &DoctorArgs) -> (Value, Doctor) {
    let mut doctor = Doctor { checks: Vec::new() };
    let python = find_python(args.python.as_deref(), Path::new("."));
    let probe = tokio::process::Command::new(&python)
        .args([
            "-c",
            "import sys; print(sys.version.split()[0]); import borril, borril.wire as w; \
             print(w.PROTOCOL_VERSION)",
        ])
        .output()
        .await;
    let mut python_info = json!({ "path": python.display().to_string() });
    match probe {
        Ok(out) => {
            let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
            let mut lines = stdout.lines();
            python_info["version"] = json!(lines.next());
            let sdk_protocol = lines.next().map(str::to_string);
            python_info["sdk"] = json!(sdk_protocol.is_some());
            python_info["sdk_protocol_version"] = json!(sdk_protocol);
            if !out.status.success() {
                doctor.check(
                    "warn",
                    "python",
                    format!(
                        "{} cannot import the borril SDK, which agents in .py files need; \
                         run `uv add borril` in the project or set BORRIL_PYTHON",
                        python.display()
                    ),
                );
            } else if sdk_protocol.as_deref() != Some(borrild::wire::PROTOCOL_VERSION) {
                doctor.check(
                    "warn",
                    "protocol",
                    format!(
                        "the Python SDK speaks protocol {} and borril {}; in a project that \
                         installed the borril package run its own with `uv run borril`, else \
                         run `borril upgrade`",
                        sdk_protocol.unwrap_or_default(),
                        borrild::wire::PROTOCOL_VERSION
                    ),
                );
            }
        }
        Err(e) => {
            python_info["sdk"] = json!(false);
            doctor.check(
                "warn",
                "python",
                format!(
                    "{}: {e}; agents in .py files will not run",
                    python.display()
                ),
            );
        }
    }
    let node_info = node_report(&mut doctor, args.node.as_deref()).await;
    let config_path = args.config.clone().or_else(|| user_config_file(env_var));
    let mut settings = DaemonOptions {
        profile: args.profile,
        config_path: config_path.clone(),
        ..DaemonOptions::default()
    };
    let profile_info = match settings.prepare() {
        Ok(prepared) => {
            if let Some(file) = &prepared.config_file
                && let Err(e) = theme::config_ui(file)
            {
                doctor.check("fail", "config", e);
            }
            json!({
                "name": prepared.profile.as_str(),
                "source": prepared.profile_source,
                "config_file": prepared.config_file.as_ref().map(|f| f.path.display().to_string()),
                "limits": doctor_limits(&prepared.limits),
                "permissions": config_rules(prepared.config_file.as_ref(), prepared.profile),
            })
        }
        Err(e) => {
            doctor.check("fail", "config", e);
            Value::Null
        }
    };
    let mut providers = Vec::new();
    let ignored: Vec<String> = env_var(borril_cli::connect::IGNORED_ENV)
        .unwrap_or_default()
        .split(',')
        .filter(|v| !v.is_empty())
        .map(str::to_string)
        .collect();
    let config_for_creds = config_path.clone();
    let store = tokio::task::spawn_blocking(move || {
        let creds = borril_cli::credentials::Credentials::from_env_with_config(
            env_var,
            config_for_creds.as_deref(),
        )?;
        let loaded = creds.load()?;
        let store = borril_cli::connect::store_in_use(&creds, &loaded);
        Ok::<_, String>((creds.path().to_path_buf(), loaded, store))
    })
    .await
    .map_err(|e| e.to_string())
    .and_then(|r| r);
    if let Ok((_, loaded, _)) = &store {
        for problem in &loaded.problems {
            doctor.check("warn", "credentials", problem.clone());
        }
    }
    let credentials = match &store {
        Ok((path, loaded, kind)) => json!({
            "store": kind,
            "file": path.display().to_string(),
            "providers": loaded.stored.iter().map(|s| s.provider.clone()).collect::<Vec<_>>(),
            "env_ignored": ignored,
        }),
        Err(e) => {
            doctor.check("fail", "credentials", e.clone());
            json!({ "env_ignored": ignored })
        }
    };
    let stored_of = |id: &str| {
        store
            .as_ref()
            .ok()
            .and_then(|(_, loaded, _)| loaded.stored.iter().find(|s| s.provider == id).cloned())
    };
    let catalog_opts = DaemonOptions {
        db: Some(":memory:".into()),
        profile: Some(borril_runtime::Profile::Development),
        config_path: config_path.clone(),
        ..DaemonOptions::default()
    };
    let loaded = store
        .as_ref()
        .map(|(_, loaded, _)| loaded.clone())
        .unwrap_or_default();
    match borril_cli::connect::launch_with_loaded(catalog_opts, &loaded, &ShellKeys::default())
        .await
        .map_err(|e| e.to_string())
    {
        Ok(launched) => {
            for info in launched.runtime.catalog().providers() {
                let registered = launched.env_providers.contains(&info.id);
                let stored = stored_of(&info.id);
                let api_key_env: serde_json::Map<String, Value> = info
                    .api_key_env
                    .iter()
                    .map(|n| (n.clone(), json!(ignored.contains(n))))
                    .collect();
                let base_url_env: serde_json::Map<String, Value> = info
                    .base_url_env
                    .iter()
                    .map(|n| (n.clone(), json!(env_set(n))))
                    .collect();
                providers.push(json!({
                    "id": info.id,
                    "name": info.name,
                    "registered": registered,
                    "stored": stored.as_ref().and_then(|s| s.key_in).map(|k| k.as_str()),
                    "base_url": stored.and_then(|s| s.base_url),
                    "api_key_env": api_key_env,
                    "base_url_env": base_url_env,
                    "models": info.models.keys().collect::<Vec<_>>(),
                }));
            }
            if launched.env_providers.is_empty() {
                doctor.check(
                    "fail",
                    "providers",
                    "no provider has credentials in Borril's credential store; run \
                     `borril connect PROVIDER`",
                );
            }
            Started::Local(Box::new(launched), None).stop().await;
        }
        Err(e) => doctor.check("fail", "runtime", e),
    }
    if !ignored.is_empty() {
        doctor.check(
            "warn",
            "environment",
            format!(
                "{} set in the environment and ignored: borril reads provider keys only from \
                 its credential store. Store a key with `borril connect PROVIDER`, then unset \
                 the variable, which any program you run can read",
                ignored.join(", ")
            ),
        );
    }
    if let Some(warning) = env_var("DBUS_SESSION_BUS_ADDRESS")
        .as_deref()
        .and_then(abstract_bus_warning)
    {
        doctor.check("warn", "session bus", warning);
    }
    let (db, db_source) = match (&args.db, env_chat_db()) {
        (Some(db), _) => (Some(db.clone()), "--db"),
        (None, Ok(path)) => (Some(path.to_string_lossy().into_owned()), "chat"),
        (None, Err(_)) => (None, "chat"),
    };
    match &db {
        Some(db) => {
            if let Some(problem) = db_problem(db) {
                let status = if db_source == "--db" { "fail" } else { "warn" };
                doctor.check(status, "db", problem);
            }
        }
        None => doctor.check(
            "warn",
            "db",
            "no place for the chat database; set BORRIL_HOME",
        ),
    }
    let profile_name = profile_info["name"].as_str().unwrap_or("development");
    let schema = match &db {
        Some(db) if db != ":memory:" => schema_info(db, profile_name, &mut doctor).await,
        _ => Value::Null,
    };
    let bwrap = borril_plugins::bwrap::find(Path::new("bwrap"));
    if bwrap.is_none() {
        doctor.check(
            "warn",
            "sandbox",
            "bwrap is not on PATH, so the sandbox plugin cannot run commands",
        );
    }
    let agent_bash = match borril_plugins::OsSandbox::new().check().await {
        Ok(_) => json!({ "sandboxed": true }),
        Err(why) => {
            doctor.check(
                "warn",
                "agent bash",
                format!("borril agent runs bash without a sandbox: {why}"),
            );
            json!({ "sandboxed": false, "reason": why })
        }
    };
    let agent_extensions = agent_extensions_report(
        &mut doctor,
        args.config.as_deref().or(config_path.as_deref()),
    );
    let report = json!({
        "version": env!("CARGO_PKG_VERSION"),
        "protocol_version": borrild::wire::PROTOCOL_VERSION,
        "python": python_info,
        "node": node_info,
        "profile": profile_info,
        "providers": providers,
        "keystore": credentials,
        "db": {
            "path": db.as_deref().map(borril_cli::input_history::display_db),
            "source": db_source,
            "schema": schema,
        },
        "sandbox": { "bwrap": bwrap.map(|p| p.display().to_string()) },
        "agent_bash": agent_bash,
        "agent": agent_extensions,
    });
    (report, doctor)
}

fn agent_extensions_report(doctor: &mut Doctor, configured: Option<&Path>) -> Value {
    let config = configured
        .map(Path::to_path_buf)
        .or_else(|| user_config_file(env_var));
    let mut secret_paths = borril_agent::AgentConfig::default().secret_paths;
    if let Some(path) = &config {
        match load_agent_config(Some(path)) {
            Ok(config) => secret_paths = config.secret_paths,
            Err(e) => doctor.check("fail", "agent config", e),
        }
    }
    let root = std::env::current_dir()
        .ok()
        .and_then(|cwd| borril_agent::project_root(&cwd).ok());
    let mut folders = Vec::new();
    if let Some(root) = &root {
        match load_extensions(root, &secret_paths) {
            Ok(ext) => {
                folders = ext
                    .folders
                    .iter()
                    .map(|f| f.display().to_string())
                    .collect();
                for warning in &ext.warnings {
                    doctor.check("warn", "agent extensions", warning.clone());
                }
                if let Some(path) = &ext.project.path {
                    folders.push(path.display().to_string());
                }
            }
            Err(e) => doctor.check("fail", "agent extensions", e),
        }
    }
    json!({
        "config": config.map(|p| p.display().to_string()),
        "extensions": folders,
    })
}

fn format_doctor(report: &Value) -> String {
    let text = |v: &Value| match v {
        Value::String(s) => clean_line(s),
        Value::Null => "-".into(),
        other => clean_line(&other.to_string()),
    };
    let mut lines = vec![format!(
        "borril {} (protocol {})",
        text(&report["version"]),
        text(&report["protocol_version"])
    )];
    let py = &report["python"];
    let sdk = if py["sdk"] == true {
        format!("borril SDK protocol {}", text(&py["sdk_protocol_version"]))
    } else {
        "no borril SDK".into()
    };
    lines.push(format!(
        "  python     {} (Python {}, {sdk})",
        text(&py["path"]),
        text(&py["version"])
    ));
    let node = &report["node"];
    lines.push(if node["version"].is_null() {
        format!("  node       {} (not found)", text(&node["path"]))
    } else {
        let sdk = if node["sdk"] == true {
            format!(
                "borril SDK protocol {}",
                text(&node["sdk_protocol_version"])
            )
        } else {
            "no borril SDK in this directory".into()
        };
        format!(
            "  node       {} (Node.js {}, {sdk})",
            text(&node["path"]),
            text(&node["version"])
        )
    });
    let profile = &report["profile"];
    if profile.is_object() {
        lines.push(format!(
            "  profile    {} (from {})",
            text(&profile["name"]),
            text(&profile["source"])
        ));
        lines.push(format!("  config     {}", text(&profile["config_file"])));
    }
    lines.push(format!(
        "  db         {} (from {})",
        text(&report["db"]["path"]),
        text(&report["db"]["source"])
    ));
    let schema = &report["db"]["schema"];
    if schema["exists"] == true {
        let state = if schema["newer_than_build"] == true {
            "newer than this build"
        } else if schema["upgrade_pending"] == true {
            "upgrade pending"
        } else {
            "up to date"
        };
        let refusal = if schema["production_refuses"] == true {
            ", production refuses to start"
        } else {
            ""
        };
        lines.push(format!(
            "  schema     v{} (this build v{}, {state}{refusal})",
            text(&schema["version"]),
            text(&schema["build"])
        ));
    } else if schema["exists"] == false {
        lines.push(format!(
            "  schema     no database yet (created at v{})",
            text(&schema["build"])
        ));
    }
    lines.push(format!(
        "  sandbox    {}",
        match &report["sandbox"]["bwrap"] {
            Value::String(p) => format!("bwrap at {}", clean_line(p)),
            _ => "bwrap not found".into(),
        }
    ));
    lines.push(format!(
        "  agent bash {}",
        if report["agent_bash"]["sandboxed"] == true {
            "sandboxed by bubblewrap: borril agent's commands can write only the project".into()
        } else {
            format!(
                "NOT sandboxed: borril agent's commands can read and write whatever you can ({})",
                clean_line(report["agent_bash"]["reason"].as_str().unwrap_or("unknown"))
            )
        }
    ));
    lines.push(format!(
        "  agent config {}",
        report["agent"]["config"]
            .as_str()
            .map_or_else(|| "none".to_string(), clean_line)
    ));
    let folders: Vec<String> = report["agent"]["extensions"]
        .as_array()
        .map(|f| f.iter().filter_map(Value::as_str).map(clean_line).collect())
        .unwrap_or_default();
    lines.push(format!(
        "  agent extensions {}",
        if folders.is_empty() {
            "none".to_string()
        } else {
            folders.join(", ")
        }
    ));
    if let Some(limits) = profile["limits"].as_array() {
        lines.push(String::new());
        lines.push(format!("limits ({})", text(&profile["name"])));
        let width = limits
            .iter()
            .map(|l| text(&l["key"]).chars().count())
            .max()
            .unwrap_or(0);
        for l in limits {
            lines.push(format!(
                "  {:<width$}  {:<20}  {}",
                text(&l["key"]),
                text(&l["value"]),
                text(&l["source"])
            ));
        }
    }
    if let Some(rules) = profile["permissions"].as_array() {
        lines.push(String::new());
        lines.push(format!("permission rules ({})", text(&profile["name"])));
        if rules.is_empty() {
            lines.push("  none in the config file".into());
        }
        for rule in rules {
            lines.push(format!("  {}", text(rule)));
        }
    }
    if let Some(store) = report["keystore"]["store"].as_str() {
        lines.push(String::new());
        lines.push(format!(
            "keystore  {}  {}",
            clean_line(store),
            text(&report["keystore"]["file"])
        ));
        lines
            .push("  borril reads provider keys only from here, never from the environment".into());
    }
    if let Some(providers) = report["providers"].as_array() {
        lines.push(String::new());
        lines.push("providers".into());
        let width = providers
            .iter()
            .map(|p| text(&p["id"]).chars().count())
            .max()
            .unwrap_or(0);
        let mut any_off = false;
        for p in providers {
            let state = if p["registered"] == true {
                "ready"
            } else {
                any_off = true;
                "off"
            };
            let mut env = Vec::new();
            match (p["stored"].as_str(), p["base_url"].as_str()) {
                (Some(store), _) => env.push(format!("key in {store}")),
                (None, Some(url)) => env.push(format!("base URL {}", clean_line(url))),
                _ => {}
            }
            if let Some(vars) = p["api_key_env"].as_object() {
                for (name, set) in vars {
                    if *set == true {
                        env.push(format!("{}=ignored", clean_line(name)));
                    }
                }
            }
            if let Some(vars) = p["base_url_env"].as_object() {
                for (name, set) in vars {
                    if *set == true {
                        env.push(format!("{}=set", clean_line(name)));
                    }
                }
            }
            lines.push(format!(
                "  {:<width$}  {state:<5}  {}",
                text(&p["id"]),
                env.join(" ")
            ));
        }
        if any_off {
            lines.push("  ready = registered; store credentials for off providers with `borril connect PROVIDER`".into());
        }
    }
    if let Some(checks) = report["checks"].as_array()
        && !checks.is_empty()
    {
        lines.push(String::new());
        lines.push("problems".into());
        for c in checks {
            lines.push(format!(
                "  {:<4}  {}: {}",
                text(&c["status"]),
                text(&c["name"]),
                text(&c["detail"])
            ));
        }
    }
    let warn = report["checks"]
        .as_array()
        .map(|checks| checks.iter().filter(|c| c["status"] == "warn").count())
        .unwrap_or(0);
    let fail = report["checks"]
        .as_array()
        .map(|checks| checks.iter().filter(|c| c["status"] == "fail").count())
        .unwrap_or(0);
    lines.push(String::new());
    lines.push(if report["ok"] == true {
        if warn > 0 {
            format!("ok ({warn} warning{})", if warn == 1 { "" } else { "s" })
        } else {
            "ok".into()
        }
    } else {
        format!(
            "some checks failed ({fail} failure{}, {warn} warning{})",
            if fail == 1 { "" } else { "s" },
            if warn == 1 { "" } else { "s" }
        )
    });
    lines.join("\n")
}

async fn cmd_doctor(args: DoctorArgs) -> ExitCode {
    let (mut report, doctor) = doctor_report(&args).await;
    report["ok"] = json!(!doctor.failed());
    report["checks"] = Value::Array(doctor.checks);
    let report = borril_runtime::OutputHygiene::from_env().mask_value(report);
    if args.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&report).unwrap_or_default()
        );
    } else {
        println!("{}", format_doctor(&report));
    }
    ExitCode::from(u8::from(report["ok"] != true))
}

fn completions(shell: clap_complete::Shell) -> ExitCode {
    let mut command = Cli::command();
    clap_complete::generate(shell, &mut command, "borril", &mut std::io::stdout());
    ExitCode::SUCCESS
}

fn offers_import(command: &Command) -> bool {
    std::io::stderr().is_terminal() && is_interactive(command)
}

fn is_interactive(command: &Command) -> bool {
    std::io::stdin().is_terminal()
        && std::io::stdout().is_terminal()
        && match command {
            Command::Agent(args) => !is_one_turn(&args.message, &args.turn, output_of(&args.turn)),
            Command::Chat(args) => !is_one_turn(&args.message, &args.turn, output_of(&args.turn)),
            Command::Repl(_) => true,
            _ => false,
        }
}

fn hints_ignored_keys(command: &Command) -> bool {
    matches!(
        command,
        Command::Agent(_)
            | Command::Chat(_)
            | Command::Repl(_)
            | Command::Run(_)
            | Command::Attach(_)
    )
}

fn import_keys(present: &[(String, String, String)]) {
    let creds = match borril_cli::credentials::Credentials::from_env(env_var) {
        Ok(creds) => creds,
        Err(e) => return eprintln!("borril: {e}"),
    };
    let stored = match creds.load() {
        Ok(loaded) => loaded.given,
        Err(e) => return eprintln!("borril: {e}"),
    };
    let catalog = match borril_cli::connect::cli_catalog(env_var) {
        Ok(catalog) => catalog,
        Err(e) => {
            eprintln!("borril: {e}");
            return;
        }
    };
    let mut seen = Vec::new();
    for (var, provider, value) in present {
        if stored.key(provider).is_some() || seen.contains(provider) {
            continue;
        }
        seen.push(provider.clone());
        let question = format!(
            "{var} is set, but borril no longer reads provider keys from the environment. \
             Import it into Borril's credential store?"
        );
        let answer = borril_cli::connect::ask(&question, "Import it", "Not now");
        if answer
            .as_ref()
            .is_err_and(|e| e.kind() == std::io::ErrorKind::Interrupted)
        {
            std::process::exit(i32::from(EXIT_INTERRUPTED));
        }
        let yes = answer.unwrap_or(false);
        let Some(info) = catalog.provider(provider) else {
            continue;
        };
        if !yes {
            eprintln!("{}", borril_cli::connect::ignored_hint(var, provider));
            continue;
        }
        match borril_cli::connect::store(&creds, &info, Some(value), None, None) {
            Ok((_, notice)) => eprintln!(
                "borril: {provider}: {}. Now unset {var} in your shell: any program you run \
                 can read it from there",
                notice.unwrap_or_else(|| "stored".into())
            ),
            Err(e) => eprintln!("borril: cannot store {var}: {e}"),
        }
    }
}

fn drop_provider_keys(command: &Command) {
    use std::os::unix::process::CommandExt;
    let catalog = borril_cli::connect::cli_catalog(env_var)
        .unwrap_or_else(|_| borril_providers::ModelCatalog::builtin_shared());
    let vars = borril_cli::connect::key_vars(&catalog);
    let present: Vec<(String, String, String)> = vars
        .iter()
        .filter_map(|(var, provider)| {
            std::env::var(var)
                .ok()
                .filter(|v| !v.trim().is_empty())
                .map(|value| (var.clone(), provider.clone(), value))
        })
        .collect();
    if vars.iter().all(|(var, _)| std::env::var_os(var).is_none()) {
        return;
    }
    if !present.is_empty() {
        if offers_import(command) {
            import_keys(&present);
        } else if hints_ignored_keys(command) {
            let stored = borril_cli::credentials::Credentials::from_env(env_var)
                .and_then(|creds| creds.load())
                .map(|loaded| loaded.given)
                .unwrap_or_default();
            for (var, provider, _) in &present {
                if stored.key(provider).is_none() {
                    eprintln!("{}", borril_cli::connect::ignored_hint(var, provider));
                }
            }
        }
    }
    let keys = ShellKeys::new(
        present
            .into_iter()
            .map(|(var, _, value)| (var, value))
            .collect(),
    );
    let mut names: Vec<&str> = Vec::new();
    for (var, _) in &vars {
        if std::env::var_os(var).is_some() {
            names.push(var);
        }
    }
    let mut errors = Vec::new();
    for exe in executables(std::env::current_exe()) {
        let mut args = std::env::args_os();
        let mut restart = std::process::Command::new(&exe);
        if let Some(arg0) = args.next() {
            restart.arg0(arg0);
        }
        restart.args(args);
        for (var, _) in &vars {
            restart.env_remove(var);
        }
        restart.env(borril_cli::connect::IGNORED_ENV, names.join(","));
        let held = keys.pass_to(&mut restart, Receiver::Itself);
        let error = restart.exec();
        drop(held);
        errors.push(format!("{}: {error}", exe.display()));
    }
    eprintln!(
        "borril: warning: could not restart without the provider keys ({}); {} stay in this \
         process's environment and reach the programs it runs, such as bash and hooks. \
         borril itself still ignores them; unset them to keep them from those programs",
        errors.join("; "),
        names.join(", ")
    );
}

mod stopping;
mod sync;
mod upgrade;

fn cmd_upgrade(args: borril_cli::cli::UpgradeArgs) -> ExitCode {
    let beside_self = args.prefix.is_none();
    let prefix = match args.prefix {
        Some(path) => path,
        None => match std::env::current_exe() {
            Ok(path) if path.file_name().is_some_and(|name| name == "borril") => {
                path.parent().unwrap().to_owned()
            }
            _ => return usage_error("cannot locate borril, pass --prefix DIR"),
        },
    };
    if let Some(env) = prefix
        .parent()
        .filter(|env| beside_self && env.join("pyvenv.cfg").is_file())
    {
        let command = if env.join("uv-receipt.toml").is_file() {
            "uv tool upgrade borril"
        } else {
            "uv add --upgrade borril"
        };
        eprintln!(
            "borril: this borril came with the borril Python package in {}; upgrade the package with `{command}`, or pass --prefix DIR to upgrade a separate install",
            env.display()
        );
        return ExitCode::FAILURE;
    }
    if beside_self && prefix.components().any(|c| c.as_os_str() == "node_modules") {
        eprintln!(
            "borril: this borril came with the borril npm package in {}; upgrade the package with `npm install borril@latest`, or pass --prefix DIR to upgrade a separate install",
            prefix.display()
        );
        return ExitCode::FAILURE;
    }
    let daemon = prefix.join("borrild");
    if args.databases_only {
        return upgrade::projects(&daemon);
    }
    let mut installer = std::process::Command::new("sh");
    installer
        .args([
            "-c",
            include_str!("../install.sh"),
            "borril upgrade",
            "--prefix",
        ])
        .arg(prefix)
        .arg("--channel")
        .arg(args.channel)
        .env_remove("BORRIL_RELEASE")
        .env_remove("BORRIL_CHANNEL");
    if let Some(tag) = args.release {
        installer.arg("--release").arg(tag);
    }
    if let Some(project) = args.project {
        installer.arg("--project").arg(project);
    } else if !args.no_sdk {
        if args.python.is_some()
            || ["BORRIL_PYTHON", "VIRTUAL_ENV"]
                .iter()
                .any(|key| std::env::var_os(key).is_some_and(|v| !v.is_empty()))
        {
            installer
                .arg("--python")
                .arg(find_python(args.python.as_deref(), Path::new(".")));
        } else {
            eprintln!(
                "No virtual environment selected. Use --python PATH or --project DIR to upgrade the SDK."
            );
        }
    }
    match installer.status() {
        Ok(status) if status.success() && args.skip_databases => ExitCode::SUCCESS,
        Ok(status) if status.success() => upgrade::projects(&daemon),
        Ok(status) => {
            eprintln!("borril: installer failed ({status}). No project databases upgraded.");
            ExitCode::FAILURE
        }
        Err(error) => usage_error(&format!("cannot start the installer: {error}")),
    }
}

fn main() -> ExitCode {
    if let Some(code) = borrild::run_python_worker_if_requested() {
        return ExitCode::from(code);
    }
    let mut command = Cli::command();
    if std::io::stdout().is_terminal() && std::io::stderr().is_terminal() {
        command = command.before_help(WORDMARK).before_long_help(WORDMARK);
    }
    let cli = match command
        .try_get_matches()
        .and_then(|matches| Cli::from_arg_matches(&matches))
    {
        Ok(cli) => cli,
        Err(e) => {
            let _ = e.print();
            return ExitCode::from(if e.use_stderr() { EXIT_USAGE } else { 0 });
        }
    };
    if let Command::Completions { shell } = cli.command {
        return completions(shell);
    }
    if let Err(code) = preflight_theme(&cli.command) {
        return code;
    }
    drop_provider_keys(&cli.command);
    let keys = ShellKeys::from_env();
    if let Command::Connect(args) = &cli.command {
        return match borril_cli::connect::command(args, &keys) {
            Ok(Some(line)) => {
                println!("{line}");
                ExitCode::SUCCESS
            }
            Ok(None) => ExitCode::SUCCESS,
            Err((message, code)) => {
                eprintln!("borril: {message}");
                ExitCode::from(code)
            }
        };
    }
    if let Some(code) = detachable(&cli.command, &keys) {
        return code;
    }
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => return usage_error(&format!("cannot start: {e}")),
    };
    let code = runtime.block_on(async move {
        match cli.command {
            Command::Repl(args) => cmd_repl(args, &keys).await,
            Command::Run(args) => cmd_run(args, &keys).await,
            Command::Chat(args) => cmd_chat(args, &keys).await,
            Command::Agent(args) => cmd_agent(args, &keys).await,
            Command::Attach(args) => cmd_attach(args, &keys).await,
            Command::Doctor(args) => cmd_doctor(args).await,
            Command::Upgrade(args) => cmd_upgrade(args),
            Command::Models(command) => match borril_cli::models::command(command).await {
                Ok(report) => {
                    print!("{report}");
                    ExitCode::SUCCESS
                }
                Err(message) => {
                    eprintln!("borril: {message}");
                    ExitCode::FAILURE
                }
            },
            Command::Agents(command) => cmd_agents(command).await,
            Command::Completions { shell } => completions(shell),
            Command::Connect(_) => ExitCode::SUCCESS,
        }
    });
    runtime.shutdown_timeout(std::time::Duration::from_secs(1));
    code
}

#[cfg(test)]
mod tests {
    use super::{
        BUILT_IN_MODEL, FILE_MODEL, abstract_bus_warning, chat_db, check_read_only_owner_only,
        ensure_provider, executables, finish_interrupted_output, owner_only_flags,
        resolve_cli_theme_with,
    };
    use borril_cli::cli::{Cli, Command};
    use borril_cli::identity::Who;
    use clap::Parser;
    use serde_json::json;
    use std::path::PathBuf;

    #[test]
    fn interrupted_output_closes_the_open_stream_and_never_writes_to_the_other() {
        let mut out = Vec::new();
        let mut err = Vec::new();
        finish_interrupted_output(&mut out, &mut err, true, false, true);
        assert!(
            out.is_empty(),
            "stderr reasoning must not add a stdout newline"
        );
        assert_eq!(String::from_utf8(err).unwrap(), "\nborril: interrupted\n");

        let mut out = Vec::new();
        let mut err = Vec::new();
        finish_interrupted_output(&mut out, &mut err, true, true, false);
        assert_eq!(String::from_utf8(out).unwrap(), "\n");
        assert_eq!(String::from_utf8(err).unwrap(), "borril: interrupted\n");

        let mut out = Vec::new();
        let mut err = Vec::new();
        finish_interrupted_output(&mut out, &mut err, true, true, true);
        assert_eq!(String::from_utf8(out).unwrap(), "\n");
        assert_eq!(String::from_utf8(err).unwrap(), "\nborril: interrupted\n");

        let mut out = Vec::new();
        let mut err = Vec::new();
        finish_interrupted_output(&mut out, &mut err, false, true, false);
        assert!(out.is_empty());
        assert_eq!(String::from_utf8(err).unwrap(), "borril: interrupted\n");
    }

    #[test]
    fn the_restart_falls_back_to_the_current_exe_and_never_requires_one() {
        let current = PathBuf::from("/usr/local/bin/borril");
        let found = executables(Ok(current.clone()));
        assert_eq!(found.last(), Some(&current));
        let none = executables(Err(std::io::Error::other("gone")));
        assert!(!none.contains(&current));
    }

    #[test]
    fn an_abstract_session_bus_is_flagged() {
        assert!(abstract_bus_warning("unix:abstract=/tmp/dbus-x,guid=1").is_some());
        assert!(abstract_bus_warning("unix:path=/run/user/1000/bus").is_none());
        assert!(
            abstract_bus_warning("unix:path=/run/user/1000/bus;unix:abstract=/tmp/x").is_some()
        );
    }

    fn from(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let pairs: Vec<(String, String)> = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        move |name| {
            pairs
                .iter()
                .find(|(k, _)| k == name)
                .map(|(_, v)| v.clone())
        }
    }

    #[test]
    fn the_chat_database_follows_borril_home_then_xdg_then_home() {
        let all = [
            ("BORRIL_HOME", "/b"),
            ("XDG_DATA_HOME", "/x"),
            ("HOME", "/h"),
        ];
        assert_eq!(chat_db(from(&all)).unwrap(), PathBuf::from("/b/chat.db"));
        assert_eq!(
            chat_db(from(&all[1..])).unwrap(),
            PathBuf::from("/x/borril/chat.db")
        );
        assert_eq!(
            chat_db(from(&[("BORRIL_HOME", " "), ("HOME", "/h")])).unwrap(),
            PathBuf::from("/h/.local/share/borril/chat.db")
        );
        assert!(chat_db(from(&[])).is_err());
    }

    #[test]
    fn interactive_theme_resolution_checks_env_and_config() {
        let dir = std::env::temp_dir().join(format!("borril-cli-theme-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let config = dir.join("borril.toml");
        std::fs::write(&config, "[ui]\ntheme = \"nope\"\n").unwrap();
        let config_path = config.to_string_lossy().into_owned();
        let from_config = |name: &str| {
            if name == "BORRIL_CONFIG" {
                Some(config_path.clone())
            } else {
                None
            }
        };
        let err = resolve_cli_theme_with(None, from_config).unwrap_err();
        assert!(err.contains("ui.theme"), "{err}");
        let bad_env = |name: &str| {
            if name == borril_cli::theme::THEME_ENV {
                Some("nope".to_string())
            } else {
                None
            }
        };
        let err = resolve_cli_theme_with(None, bad_env).unwrap_err();
        assert!(err.starts_with(borril_cli::theme::THEME_ENV), "{err}");
        let selected = resolve_cli_theme_with(Some("nord"), |name| {
            if name == borril_cli::theme::THEME_ENV {
                Some("nope".to_string())
            } else {
                None
            }
        })
        .unwrap();
        assert_eq!(selected.name, "nord");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_report_masks_credentials_from_the_environment() {
        let hygiene = borril_runtime::OutputHygiene::default()
            .with_env([("ANTHROPIC_API_KEY".into(), "sk-ant-very-secret".into())]);
        let report = json!({
            "a": "key sk-ant-very-secret leaked",
            "b": ["sk-ant-very-secret", "ANTHROPIC_API_KEY=set"],
            "c": { "d": 3 },
        });
        assert_eq!(
            hygiene.mask_value(report),
            json!({ "a": "key *** leaked", "b": ["***", "ANTHROPIC_API_KEY=set"], "c": { "d": 3 } })
        );
    }

    #[test]
    fn read_only_views_refuse_owner_only_agent_flags() {
        let read_only = Who {
            user: "bob".into(),
            source: "test".into(),
            writable: false,
            foreign: true,
        };
        for (argv, flag) in [
            (vec!["borril", "agent", "--plan"], "--plan"),
            (vec!["borril", "agent", "--mode", "auto"], "--mode"),
            (vec!["borril", "agent", "--no-sandbox"], "--no-sandbox"),
        ] {
            let parsed = Cli::try_parse_from(argv).unwrap();
            let Command::Agent(args) = parsed.command else {
                panic!("expected the agent command");
            };
            assert_eq!(owner_only_flags(&args), [flag]);
            let err = check_read_only_owner_only(&read_only, &owner_only_flags(&args)).unwrap_err();
            assert!(err.contains(flag), "{err}");
            assert!(err.contains("read-only"), "{err}");
            assert!(err.contains("--write"), "{err}");
        }
        let parsed = Cli::try_parse_from(["borril", "agent"]).unwrap();
        let Command::Agent(args) = parsed.command else {
            panic!("expected the agent command");
        };
        assert!(owner_only_flags(&args).is_empty());
        let writable = Who {
            writable: true,
            foreign: false,
            ..read_only.clone()
        };
        assert!(check_read_only_owner_only(&writable, &["--plan"]).is_ok());
        assert!(check_read_only_owner_only(&read_only, &[]).is_ok());
    }

    #[tokio::test]
    async fn read_only_views_register_a_placeholder_for_missing_credentials() {
        let runtime = borril_runtime::BorrilRuntime::builder()
            .provider(std::sync::Arc::new(
                borril_providers::ScriptedProvider::new("other", Vec::new()),
            ))
            .build()
            .await
            .unwrap();
        let model = "anthropic/claude-sonnet-5-5";
        let err = ensure_provider(&runtime, &[], model, BUILT_IN_MODEL, true)
            .await
            .unwrap_err();
        assert!(err.contains("no credentials for"), "{err}");
        assert!(err.contains("borril connect anthropic"), "{err}");
        let err = ensure_provider(&runtime, &[], "mock/demo", FILE_MODEL, true)
            .await
            .unwrap_err();
        assert!(err.contains("not in this command's model catalog"), "{err}");
        assert!(!err.contains("BORRIL_MODEL"), "{err}");
        assert!(err.contains("BORRIL_CONFIG"), "{err}");
        assert!(!err.contains("no credentials for"), "{err}");
        assert!(
            !runtime
                .list_providers()
                .await
                .iter()
                .any(|p| p.id == "mock")
        );
        ensure_provider(&runtime, &[], "mock/demo", FILE_MODEL, false)
            .await
            .unwrap();
        assert!(
            runtime
                .list_providers()
                .await
                .iter()
                .any(|p| p.id == "mock")
        );
        runtime
            .register_agent(borril_runtime::AgentDef::new("chat").model("mock/demo"))
            .await
            .unwrap();
        let outcome = runtime
            .session("chat", "bob")
            .invoke_command("model", json!({}))
            .await
            .unwrap();
        assert_eq!(outcome.result["current"]["model"], "demo");
        let err = runtime
            .session("chat", "bob")
            .run("hello")
            .await
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("placeholder") || err.contains("cannot run turns"),
            "{err}"
        );
    }

    fn first_run_asks(target: &super::Target, given: &borrild::GivenCredentials) -> Option<String> {
        let catalog = borril_providers::ModelCatalog::builtin_shared();
        let loaded = borril_cli::credentials::Loaded {
            given: given.clone(),
            ..Default::default()
        };
        super::first_run_model(target)
            .and_then(|model| super::first_run_ask(&model, &catalog, &loaded))
    }

    fn python_target(model: Option<&str>) -> super::Target {
        super::Target::Hosted(super::HostTarget {
            interpreter: super::Interpreter {
                language: super::Language::Python,
                program: PathBuf::from("python3"),
            },
            target: "agent.py".into(),
            agent: None,
            model: model.map(str::to_string),
            db: None,
            default_db: None,
            who: None,
        })
    }

    #[test]
    fn first_run_asks_only_for_an_unready_catalog_provider_of_the_target() {
        use super::{Coding, ProjectHooks, Target};
        use std::sync::Arc;
        use std::sync::atomic::AtomicBool;
        let none = borrild::GivenCredentials::new();
        let mut keyed = borrild::GivenCredentials::new();
        keyed.set_key("anthropic", "sk-test");

        let coding = Target::Coding(Box::new(Coding {
            root: PathBuf::from("/project"),
            db: ":memory:".into(),
            config: borril_agent::AgentConfig::default(),
            config_path: None,
            model: "anthropic/claude-test".into(),
            plan: false,
            extensions: Arc::new(super::Extensions::default()),
            hooks: ProjectHooks {
                trusted: Arc::new(AtomicBool::new(false)),
                store: None,
                digest: String::new(),
                answer: None,
            },
            args: match Cli::parse_from(["borril", "agent"]).command {
                Command::Agent(args) => args,
                other => panic!("{other:?}"),
            },
            state: Default::default(),
            rules: super::RuleSource::default(),
        }));
        assert_eq!(first_run_asks(&coding, &none).as_deref(), Some("anthropic"));
        assert_eq!(first_run_asks(&coding, &keyed), None);

        let personal = Target::Personal {
            model: "anthropic/claude-test".into(),
            db: ":memory:".into(),
        };
        assert_eq!(
            first_run_asks(&personal, &none).as_deref(),
            Some("anthropic")
        );
        assert_eq!(first_run_asks(&personal, &keyed), None);

        let dir = std::env::temp_dir().join(format!("borril-first-run-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("agent.json");
        std::fs::write(
            &file,
            json!({ "model": "anthropic/claude-test" }).to_string(),
        )
        .unwrap();
        let from_file = Target::Json {
            path: file.clone(),
            model: None,
            db: ":memory:".into(),
        };
        assert_eq!(
            first_run_asks(&from_file, &none).as_deref(),
            Some("anthropic")
        );
        let overridden = Target::Json {
            path: file,
            model: Some("no-such-provider/model".into()),
            db: ":memory:".into(),
        };
        assert_eq!(first_run_asks(&overridden, &none), None);
        let _ = std::fs::remove_dir_all(&dir);

        assert_eq!(first_run_asks(&python_target(None), &none), None);
        assert_eq!(
            first_run_asks(&python_target(Some("anthropic/claude-test")), &none).as_deref(),
            Some("anthropic")
        );
        assert_eq!(
            first_run_asks(&python_target(Some("no-such-provider/model")), &none),
            None
        );
        assert_eq!(
            first_run_asks(&python_target(Some("soup/openrouter/a/b")), &none).as_deref(),
            Some("soup")
        );
        assert_eq!(
            first_run_asks(&python_target(Some("model-without-provider")), &none),
            None
        );
    }
}
