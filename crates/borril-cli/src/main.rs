use borril_cli::agent_file;
use borril_cli::host::{PythonHost, PythonTarget, attach, find_python};
use borril_cli::sanitize::{clean, clean_line, truncate};
use borril_cli::terminal::{RawTerminal, color_enabled};
use borril_cli::ui::{self, HostLink, Ready, TerminalApprover, UiOptions};
use borril_kernel::{DenialSource, ResumeDecision, TurnOutcome};
use borril_runtime::{AgentDef, AgentEvent, BorrilRuntime};
use borrild::launch::{DaemonOptions, Launched, launch};
use futures::StreamExt;
use serde_json::json;
use std::collections::{HashMap, HashSet};
use std::io::{IsTerminal, Read, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use tokio_util::sync::CancellationToken;

const EXIT_COMPLETED: u8 = 0;
const EXIT_FAILED: u8 = 1;
const EXIT_USAGE: u8 = 2;
const EXIT_SUSPENDED: u8 = 3;
const EXIT_INTERRUPTED: u8 = 130;

const USAGE: &str = "\
usage:
  borril repl FILE.py[:agent] | FILE.json   chat with an agent in the terminal
  borril run FILE.py[:agent] | FILE.json [MESSAGE]
                                            run one turn (MESSAGE or stdin)
  borril chat [MESSAGE]                     talk to the built-in personal agent;
                                            with MESSAGE or piped input, one turn
  borril doctor                             check the setup

options:
  --agent NAME       the Agent variable in a Python file
  --session KEY      session to open (repl: a fresh one; run and chat: default)
  --model P/M        model as provider/model, overriding the agent's; chat uses
                     $BORRIL_MODEL, else anthropic/claude-sonnet-5-5
  --db PATH          database for sessions (default: the agent's, or in memory;
                     chat: $BORRIL_HOME/chat.db, else $XDG_DATA_HOME/borril/chat.db,
                     else ~/.local/share/borril/chat.db)
  --python PATH      Python interpreter (default: $BORRIL_PYTHON, the active
                     virtual environment, or python3)
  --no-reasoning     hide the model's reasoning
  --no-tools         hide tool calls
  run and chat: --json, --approve, --reject REASON

In the chat, type / for commands. While the agent works, Enter steers it;
start a line with >> or press Alt+Enter to send it after the turn instead.
When input is not a terminal, `repl FILE.py` runs the Python SDK's line REPL.
`borril run FILE.py` still starts Python, so it pays Python's start-up time.

exit status of run: 0 completed, 1 failed, 2 usage error, 3 suspended awaiting
approval, 130 interrupted";

const VALUE_FLAGS: &[&str] = &[
    "--agent",
    "--session",
    "--model",
    "--db",
    "--python",
    "--reject",
    "--wire-in",
    "--wire-out",
    "--label",
];
const SWITCHES: &[&str] = &["--json", "--approve", "--no-reasoning", "--no-tools"];

struct Args {
    command: String,
    positional: Vec<String>,
    values: HashMap<String, String>,
    switches: HashSet<String>,
}

impl Args {
    fn parse(raw: Vec<String>) -> Result<Option<Self>, String> {
        let mut iter = raw.into_iter();
        let Some(command) = iter.next() else {
            return Ok(None);
        };
        if matches!(command.as_str(), "-h" | "--help" | "help") {
            return Ok(None);
        }
        let mut args = Self {
            command,
            positional: Vec::new(),
            values: HashMap::new(),
            switches: HashSet::new(),
        };
        while let Some(arg) = iter.next() {
            if VALUE_FLAGS.contains(&arg.as_str()) {
                let value = iter.next().ok_or(format!("{arg} needs a value"))?;
                args.values.insert(arg, value);
            } else if SWITCHES.contains(&arg.as_str()) {
                args.switches.insert(arg);
            } else if arg == "-h" || arg == "--help" {
                return Ok(None);
            } else if arg.starts_with("--") {
                return Err(format!("unknown option {arg}"));
            } else {
                args.positional.push(arg);
            }
        }
        Ok(Some(args))
    }

    fn value(&self, flag: &str) -> Option<String> {
        self.values.get(flag).cloned()
    }

    fn on(&self, flag: &str) -> bool {
        self.switches.contains(flag)
    }
}

fn usage_error(message: &str) -> ExitCode {
    eprintln!("borril: {message}");
    ExitCode::from(EXIT_USAGE)
}

enum Target {
    Python(PythonTarget),
    Json(PathBuf),
    Personal { model: String, db: PathBuf },
}

const CHAT_MODEL: &str = "anthropic/claude-sonnet-5-5";

fn chat_db(var: impl Fn(&str) -> Option<String>) -> Result<PathBuf, String> {
    let set = |name: &str| var(name).filter(|v| !v.trim().is_empty());
    if let Some(home) = set("BORRIL_HOME") {
        return Ok(PathBuf::from(home).join("chat.db"));
    }
    if let Some(data) = set("XDG_DATA_HOME") {
        return Ok(PathBuf::from(data).join("borril").join("chat.db"));
    }
    if let Some(home) = set("HOME") {
        return Ok(PathBuf::from(home)
            .join(".local")
            .join("share")
            .join("borril")
            .join("chat.db"));
    }
    Err("no place for the chat database; pass --db PATH or set BORRIL_HOME".into())
}

fn chat_target(args: &Args) -> Result<Target, String> {
    let model = args
        .value("--model")
        .or_else(|| std::env::var("BORRIL_MODEL").ok().filter(|m| !m.is_empty()))
        .unwrap_or_else(|| CHAT_MODEL.to_string());
    if !model.contains('/') {
        return Err(format!("the model must be provider/model, got {model:?}"));
    }
    let db = match args.value("--db") {
        Some(db) => PathBuf::from(db),
        None => chat_db(|name| std::env::var(name).ok())?,
    };
    if let Some(dir) = db.parent().filter(|d| !d.as_os_str().is_empty()) {
        use std::os::unix::fs::DirBuilderExt;
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)
            .map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
    }
    Ok(Target::Personal { model, db })
}

fn target(args: &Args) -> Result<Target, String> {
    let Some(raw) = args.positional.first() else {
        return Err("name an agent file: FILE.py, FILE.py:agent or FILE.json".into());
    };
    if let Some(model) = args.value("--model")
        && !model.contains('/')
    {
        return Err(format!("--model must be provider/model, got {model:?}"));
    }
    if raw.ends_with(".json") {
        let path = PathBuf::from(raw);
        if !path.is_file() {
            return Err(format!("no such file: {raw}"));
        }
        return Ok(Target::Json(path));
    }
    let file = match raw.split_once(".py:") {
        Some((stem, _)) => format!("{stem}.py"),
        None => raw.clone(),
    };
    if !Path::new(&file).is_file() {
        return Err(format!("no such file: {file}"));
    }
    Ok(Target::Python(PythonTarget {
        python: find_python(args.value("--python").as_deref().map(Path::new)),
        target: raw.clone(),
        agent: args.value("--agent"),
        model: args.value("--model"),
        db: args.value("--db"),
        session: args.value("--session"),
    }))
}

async fn local_runtime(db: Option<String>) -> Result<Launched, String> {
    let opts = DaemonOptions {
        db: db.unwrap_or_else(|| ":memory:".to_string()),
        ..DaemonOptions::default()
    };
    launch(opts).await.map_err(|e| e.to_string())
}

enum Started {
    Python(PythonHost),
    Local(Box<Launched>),
}

impl Started {
    async fn stop(self) {
        match self {
            Self::Python(host) => host.stop().await,
            Self::Local(launched) => {
                let _ = launched
                    .runtime
                    .shutdown_with_timeout(std::time::Duration::from_secs(5))
                    .await;
                if launched.temporary_sandbox {
                    let _ = std::fs::remove_dir_all(&launched.sandbox_root);
                }
            }
        }
    }
}

async fn start(
    target: Target,
    args: &Args,
    default_key: Option<&str>,
) -> Result<(Started, HostLink), String> {
    match target {
        Target::Python(t) => {
            let (host, link) = PythonHost::spawn(&t)
                .map_err(|e| format!("cannot start {}: {e}", t.python.display()))?;
            Ok((Started::Python(host), link))
        }
        Target::Json(path) => {
            let mut agent = agent_file::load(&path)?;
            if let Some(model) = args.value("--model") {
                agent = agent.model(model);
            }
            let launched = local_runtime(args.value("--db")).await?;
            let template_id = agent.id().to_string();
            launched
                .runtime
                .register_agent(agent)
                .await
                .map_err(|e| e.to_string())?;
            let link = HostLink::ready(Ready {
                runtime: launched.runtime.clone(),
                template_id,
                key: args.value("--session").or(default_key.map(str::to_string)),
            });
            Ok((Started::Local(Box::new(launched)), link))
        }
        Target::Personal { model, db } => {
            let launched = local_runtime(Some(db.to_string_lossy().into_owned())).await?;
            let provider = model.split_once('/').map_or("", |(p, _)| p);
            if !launched.env_providers.iter().any(|p| p == provider) {
                Started::Local(Box::new(launched)).stop().await;
                return Err(format!(
                    "no credentials for the {provider:?} provider of {model}; set its API key \
                     (for Anthropic, ANTHROPIC_API_KEY) or choose another with --model or \
                     BORRIL_MODEL. `borril doctor` lists the providers it found"
                ));
            }
            let agent = AgentDef::personal("chat").model(model);
            if let Err(e) = launched.runtime.register_agent(agent).await {
                Started::Local(Box::new(launched)).stop().await;
                return Err(e.to_string());
            }
            let link = HostLink::ready(Ready {
                runtime: launched.runtime.clone(),
                template_id: "chat".into(),
                key: args.value("--session").or(default_key.map(str::to_string)),
            });
            Ok((Started::Local(Box::new(launched)), link))
        }
    }
}

async fn cmd_chat(args: Args) -> ExitCode {
    let target = match chat_target(&args) {
        Ok(t) => t,
        Err(e) => return usage_error(&e),
    };
    let one_turn = !args.positional.is_empty()
        || args.on("--json")
        || args.on("--approve")
        || args.value("--reject").is_some()
        || !std::io::stdin().is_terminal()
        || !std::io::stdout().is_terminal();
    if one_turn {
        return run_target(target, args).await;
    }
    let (started, link) = match start(target, &args, Some("default")).await {
        Ok(v) => v,
        Err(e) => return usage_error(&e),
    };
    let code = interactive(link, &args, "chat".into()).await;
    started.stop().await;
    exit_code(code)
}

fn label(args: &Args) -> String {
    args.positional
        .first()
        .map(|p| {
            let name = Path::new(p)
                .file_name()
                .map_or_else(|| p.clone(), |n| n.to_string_lossy().into_owned());
            clean_line(&name)
        })
        .unwrap_or_else(|| "agent".into())
}

async fn interactive(link: HostLink, args: &Args, label: String) -> Result<i32, String> {
    let stdout = std::io::stdout();
    if !std::io::stdin().is_terminal() || !stdout.is_terminal() {
        return Err("repl needs a terminal; use `borril run` to send one message".into());
    }
    let cols = crossterm::terminal::size()
        .map(|(c, _)| c as usize)
        .unwrap_or(80);
    let opts = UiOptions {
        reasoning: !args.on("--no-reasoning"),
        tools: !args.on("--no-tools"),
        color: color_enabled(),
        label,
    };
    let guard = RawTerminal::enter().map_err(|e| format!("cannot use the terminal: {e}"))?;
    let signalled = async {
        use tokio::signal::unix::{SignalKind, signal};
        let (Ok(mut term), Ok(mut hup)) = (
            signal(SignalKind::terminate()),
            signal(SignalKind::hangup()),
        ) else {
            return std::future::pending().await;
        };
        tokio::select! {
            _ = term.recv() => {}
            _ = hup.recv() => {}
        }
    };
    let result = tokio::select! {
        result = ui::run(link, stdout, cols, opts, Box::new(TerminalApprover)) => result,
        () = signalled => Ok(143),
    };
    drop(guard);
    result.map_err(|e| format!("terminal error: {e}"))
}

fn exit_code(code: Result<i32, String>) -> ExitCode {
    match code {
        Ok(code) => ExitCode::from(u8::try_from(code).unwrap_or(EXIT_FAILED)),
        Err(e) => usage_error(&e),
    }
}

async fn cmd_repl(args: Args) -> ExitCode {
    let target = match target(&args) {
        Ok(t) => t,
        Err(e) => return usage_error(&e),
    };
    let label = label(&args);
    let terminal = std::io::stdin().is_terminal() && std::io::stdout().is_terminal();
    if !terminal && let Target::Python(t) = &target {
        let extra: Vec<&str> = ["--no-reasoning", "--no-tools"]
            .into_iter()
            .filter(|f| args.on(f))
            .collect();
        return match borril_cli::host::python_line_repl(t, &extra).await {
            Ok(code) => ExitCode::from(u8::try_from(code).unwrap_or(EXIT_FAILED)),
            Err(e) => usage_error(&format!("cannot start {}: {e}", t.python.display())),
        };
    }
    let (started, link) = match start(target, &args, None).await {
        Ok(v) => v,
        Err(e) => return usage_error(&e),
    };
    let code = interactive(link, &args, label).await;
    started.stop().await;
    exit_code(code)
}

async fn cmd_attach(args: Args) -> ExitCode {
    let fd = |flag: &str| args.value(flag).and_then(|v| v.parse::<i32>().ok());
    let (Some(read_fd), Some(write_fd)) = (fd("--wire-in"), fd("--wire-out")) else {
        return usage_error("attach needs --wire-in FD and --wire-out FD");
    };
    let _ = borrild::sys::install_parent_death_signal(None);
    let (link, shutdown) = match attach(read_fd, write_fd) {
        Ok(v) => v,
        Err(e) => return usage_error(&format!("cannot use the host's pipes: {e}")),
    };
    let label = args.value("--label").unwrap_or_else(|| "agent".into());
    let code = interactive(link, &args, clean_line(&label)).await;
    shutdown.cancel();
    exit_code(code)
}

async fn wait_ready(mut link: HostLink) -> Result<(Ready, HostLink), String> {
    loop {
        tokio::select! {
            ready = &mut link.ready => {
                return match ready {
                    Ok(Ok(ready)) => Ok((ready, link)),
                    Ok(Err(e)) => Err(e),
                    Err(_) => Err("the agent's host exited before it was ready".into()),
                };
            }
            Some(line) = link.output.recv() => eprintln!("{}", clean_line(&line)),
        }
    }
}

fn message_index(args: &Args) -> usize {
    usize::from(args.command != "chat")
}

fn read_message(args: &Args) -> Result<String, String> {
    let message = match args.positional.get(message_index(args)) {
        Some(m) => m.clone(),
        None => {
            if std::io::stdin().is_terminal() {
                return Err("no message; pass MESSAGE or pipe it on stdin".into());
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

fn decision(args: &Args) -> Option<ResumeDecision> {
    if args.on("--approve") {
        return Some(ResumeDecision::Approve);
    }
    args.value("--reject").map(|reason| ResumeDecision::Reject {
        source: DenialSource::User,
        reason: if reason.is_empty() {
            "denied by user".into()
        } else {
            reason
        },
    })
}

async fn turn(
    runtime: &BorrilRuntime,
    ready: &Ready,
    key: &str,
    args: &Args,
) -> Result<(u8, serde_json::Value), String> {
    let session = runtime.session(&ready.template_id, key);
    let mut stream = match decision(args) {
        Some(decision) => {
            let pending = runtime
                .inspect(session.instance_id())
                .await
                .map_err(|e| e.to_string())?
                .and_then(|i| i.suspended_interaction)
                .ok_or("this session has no suspended turn to approve or reject")?;
            session
                .resume(pending.interaction_id, decision)
                .await
                .map_err(|e| e.to_string())?
        }
        None => session
            .send(read_message(args)?)
            .await
            .map_err(|e| e.to_string())?,
    };
    let show = !args.on("--json");
    let reasoning = show && !args.on("--no-reasoning");
    let tools = show && !args.on("--no-tools");
    let mut out = std::io::stdout();
    let mut err = std::io::stderr();
    let mut text = String::new();
    let mut streamed = false;
    let mut cost = 0.0;
    let mut outcome = None;
    let interrupted = CancellationToken::new();
    let watcher = {
        let interrupted = interrupted.clone();
        tokio::spawn(async move {
            if tokio::signal::ctrl_c().await.is_ok() {
                interrupted.cancel();
            }
        })
    };
    loop {
        let event = tokio::select! {
            event = stream.next() => event,
            () = interrupted.cancelled() => {
                session.cancel().await;
                if show {
                    let _ = writeln!(out);
                }
                eprintln!("borril: interrupted");
                return Ok((EXIT_INTERRUPTED, json!({ "status": "interrupted" })));
            }
        };
        let Some(event) = event else { break };
        match event {
            AgentEvent::MessageStart { .. } => {
                text.clear();
                streamed = false;
            }
            AgentEvent::MessageDelta { delta, .. } => {
                text.push_str(&delta);
                streamed = true;
                if show {
                    let _ = write!(out, "{}", clean(&delta));
                    let _ = out.flush();
                }
            }
            AgentEvent::MessageEnd { text: full, .. } => {
                if show {
                    if !streamed {
                        let _ = write!(out, "{}", clean(&full));
                    }
                    let _ = writeln!(out);
                }
                text = full;
            }
            AgentEvent::ReasoningDelta { delta, .. } if reasoning => {
                let _ = write!(err, "{}", clean(&delta));
            }
            AgentEvent::ToolCallStarted {
                tool_name, args, ..
            } if tools => {
                let _ = writeln!(
                    err,
                    "⏺ {}({})",
                    clean_line(&tool_name),
                    truncate(&clean_line(&args.to_string()), 160)
                );
            }
            AgentEvent::Usage { cost_usd, .. } => cost += cost_usd,
            AgentEvent::Suspended { interaction, .. } => outcome = Some(Err(interaction)),
            AgentEvent::TurnFinished { outcome: o, .. } => outcome = Some(Ok(o)),
            _ => {}
        }
    }
    watcher.abort();
    let mut report = json!({
        "session": key,
        "instance_id": session.instance_id().canonical(),
        "template_id": ready.template_id,
        "turn_id": stream.turn_id(),
        "cost_usd": cost,
    });
    let code = match outcome {
        Some(Ok(TurnOutcome::Completed { output, usage })) => {
            report["status"] = json!("completed");
            report["text"] = json!(text);
            report["output"] = output;
            report["usage"] = serde_json::to_value(usage).unwrap_or_default();
            EXIT_COMPLETED
        }
        Some(Err(interaction)) => {
            report["status"] = json!("suspended");
            report["interaction_id"] = json!(interaction.interaction_id);
            report["kind"] = json!(interaction.kind);
            report["prompt"] = json!(interaction.prompt);
            report["payload"] = interaction.payload.clone();
            eprintln!(
                "borril: turn suspended awaiting {} (interaction {}); resume it with \
                 --approve or --reject REASON",
                clean_line(&interaction.kind),
                clean_line(&interaction.interaction_id)
            );
            EXIT_SUSPENDED
        }
        Some(Ok(TurnOutcome::Failed { code, detail, .. })) => {
            report["status"] = json!("failed");
            report["code"] = json!(format!("{code:?}"));
            report["detail"] = json!(detail);
            eprintln!("borril: turn failed ({code:?}): {}", clean_line(&detail));
            EXIT_FAILED
        }
        Some(Ok(other)) => {
            report["status"] = json!("failed");
            report["detail"] = json!(format!("{other:?}"));
            EXIT_FAILED
        }
        None => {
            report["status"] = json!("failed");
            EXIT_FAILED
        }
    };
    Ok((code, report))
}

async fn cmd_run(args: Args) -> ExitCode {
    match target(&args) {
        Ok(t) => run_target(t, args).await,
        Err(e) => usage_error(&e),
    }
}

async fn run_target(target: Target, args: Args) -> ExitCode {
    let deciding = args.on("--approve") || args.value("--reject").is_some();
    if args.on("--approve") && args.value("--reject").is_some() {
        return usage_error("pass either --approve or --reject");
    }
    if deciding && args.positional.len() > message_index(&args) {
        return usage_error("pass either MESSAGE or --approve/--reject");
    }
    let (started, link) = match start(target, &args, Some("default")).await {
        Ok(v) => v,
        Err(e) => return usage_error(&e),
    };
    let result = match wait_ready(link).await {
        Ok((ready, link)) => {
            let key = ready.key.clone().unwrap_or_else(|| "default".into());
            let runtime = ready.runtime.clone();
            let forward = tokio::spawn(async move {
                let mut output = link.output;
                while let Some(line) = output.recv().await {
                    eprintln!("{}", clean_line(&line));
                }
            });
            let result = turn(&runtime, &ready, &key, &args).await;
            forward.abort();
            result
        }
        Err(e) => Err(e),
    };
    started.stop().await;
    match result {
        Ok((code, report)) => {
            if args.on("--json") {
                println!("{report}");
            }
            ExitCode::from(code)
        }
        Err(e) => usage_error(&e),
    }
}

struct Report {
    lines: Vec<String>,
    failed: bool,
}

impl Report {
    fn check(&mut self, state: &str, name: &str, detail: impl Into<String>) {
        if state == "FAIL" {
            self.failed = true;
        }
        self.lines
            .push(format!("{state:<4} {name:<10} {}", detail.into()));
    }
}

async fn cmd_doctor(args: Args) -> ExitCode {
    let mut report = Report {
        lines: vec![format!("borril {}", env!("CARGO_PKG_VERSION"))],
        failed: false,
    };
    let python = find_python(args.value("--python").as_deref().map(Path::new));
    let probe = tokio::process::Command::new(&python)
        .args(["-c", "import borril, sys; print(sys.version.split()[0])"])
        .output()
        .await;
    match probe {
        Ok(out) if out.status.success() => report.check(
            "ok",
            "python",
            format!(
                "{} (Python {}, borril SDK importable)",
                python.display(),
                String::from_utf8_lossy(&out.stdout).trim()
            ),
        ),
        Ok(_) => report.check(
            "warn",
            "python",
            format!(
                "{} cannot import the borril SDK, which agents in .py files need; \
                 install it or set BORRIL_PYTHON",
                python.display()
            ),
        ),
        Err(e) => report.check(
            "warn",
            "python",
            format!("{}: {e}; only .json agents will run", python.display()),
        ),
    }
    match local_runtime(Some(":memory:".into())).await {
        Ok(launched) => {
            let providers = launched.env_providers.join(", ");
            if providers.is_empty() {
                report.check(
                    "FAIL",
                    "providers",
                    "no provider credentials in the environment, such as ANTHROPIC_API_KEY",
                );
            } else {
                report.check("ok", "providers", providers);
            }
            Started::Local(Box::new(launched)).stop().await;
        }
        Err(e) => report.check("FAIL", "runtime", e),
    }
    let bwrap = std::env::var_os("PATH")
        .is_some_and(|p| std::env::split_paths(&p).any(|d| d.join("bwrap").is_file()));
    if bwrap {
        report.check("ok", "sandbox", "bwrap found");
    } else {
        report.check(
            "warn",
            "sandbox",
            "bwrap is not on PATH, so the sandbox plugin cannot run commands",
        );
    }
    for line in &report.lines {
        println!("{line}");
    }
    ExitCode::from(u8::from(report.failed))
}

fn main() -> ExitCode {
    let raw: Vec<String> = std::env::args().skip(1).collect();
    if raw.first().map(String::as_str) == Some("--version") {
        println!("borril {}", env!("CARGO_PKG_VERSION"));
        return ExitCode::SUCCESS;
    }
    let args = match Args::parse(raw) {
        Ok(Some(args)) => args,
        Ok(None) => {
            println!("{USAGE}");
            return ExitCode::SUCCESS;
        }
        Err(e) => return usage_error(&e),
    };
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => return usage_error(&format!("cannot start: {e}")),
    };
    let code = runtime.block_on(async move {
        match args.command.as_str() {
            "repl" => cmd_repl(args).await,
            "run" => cmd_run(args).await,
            "chat" => cmd_chat(args).await,
            "attach" => cmd_attach(args).await,
            "doctor" => cmd_doctor(args).await,
            other => usage_error(&format!("unknown command {other:?}; see borril --help")),
        }
    });
    runtime.shutdown_timeout(std::time::Duration::from_secs(1));
    code
}

#[cfg(test)]
mod tests {
    use super::chat_db;
    use std::path::PathBuf;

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
}
