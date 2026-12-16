use crate::editor::{Action, Editor, MenuItem, QUEUE_PREFIX};
use crate::history;
use crate::identity::Who;
use crate::link::{Backend, Link, Restore, Submitted};
use crate::sanitize::{clean, clean_line, truncate};
use crate::screen::{Line, Live, Screen, Tone};
use crate::status::{LiveTool, Meter, Status, status_line};
use borril_kernel::{PendingInteraction, PermissionMode, TurnOutcome};
use borril_runtime::{
    AgentEvent, CheckpointTarget, CommandInfo, CommandKind, CommandOutcome, CommandSource,
    FileChangeKind, MessageSource, RestorePlan, RestoreRequest, SkipReason,
};
use crossterm::event::{Event, EventStream, KeyEventKind};
use futures::StreamExt;
use futures::stream::BoxStream;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet, VecDeque};
use std::io::Write;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

const PROMPT: &str = "› ";
const LIVE_TAIL_CHARS: usize = 600;
const EXCHANGES_ON_OPEN: usize = 3;
const HIDDEN_COMMANDS: &[&str] = &["new", "fork", "sessions", "resume", "delete"];
const READ_ONLY_COMMANDS: &[&str] = &[
    "help",
    "exit",
    "quit",
    "status",
    "reasoning",
    "model",
    "export",
    "checkpoints",
];

/// The agent the interface talks to, once its host has registered it.
#[derive(Clone)]
pub struct Ready {
    /// The process that runs the agent: this one, or the one this terminal attached to.
    pub backend: Backend,
    /// Template of the agent.
    pub template_id: String,
    /// The user whose agent to open, and whether it may be written to.
    pub who: Who,
    /// Where the agent is stored, as shown in the header.
    pub db: String,
}

/// What the interface learns from the process that hosts the agent.
pub struct HostLink {
    /// Resolves once the agent is registered, or with the reason it could not be.
    pub ready: oneshot::Receiver<Result<Ready, String>>,
    /// Lines the host printed, shown dimmed above the prompt.
    pub output: mpsc::UnboundedReceiver<String>,
    /// Cancelled when the host is gone and tools can no longer run.
    pub closed: CancellationToken,
}

impl HostLink {
    /// A link to an agent that is registered already and needs no host process.
    pub fn ready(ready: Ready) -> Self {
        let (tx, rx) = oneshot::channel();
        let _ = tx.send(Ok(ready));
        let (_out_tx, output) = mpsc::unbounded_channel();
        Self {
            ready: rx,
            output,
            closed: CancellationToken::new(),
        }
    }
}

/// Display settings of the interface.
#[derive(Clone, Debug)]
pub struct UiOptions {
    /// Show the model's reasoning as it streams.
    pub reasoning: bool,
    /// Show tool calls and their results.
    pub tools: bool,
    /// Use colours.
    pub color: bool,
    /// What the interface is attached to, for the banner, such as `agent.py`.
    pub label: String,
}

/// An answer to a suspended turn.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Decision {
    /// Run the call once.
    Approve,
    /// Run the call, and add the rule the runtime suggests for it to the conversation, such
    /// as `bash(git status*)`, so matching calls run without asking. A call no rule describes
    /// safely, such as a compound shell command, runs once.
    ApproveAlways,
    /// Refuse, telling the model why.
    Reject(String),
}

/// Asks the person what to do with a suspended turn.
///
/// The terminal implementation asks a yes or no question. Hosts that decide approvals
/// elsewhere, such as with a policy or a judge model, can plug in their own.
pub trait Approver: Send {
    /// Lines that describe the pending interaction.
    fn describe(&self, interaction: &PendingInteraction) -> Vec<Line>;
    /// The prompt shown while waiting for an answer to `interaction`.
    fn prompt(&self, interaction: &PendingInteraction) -> String;
    /// Turns the typed answer into a decision, or explains what to type instead.
    ///
    /// # Errors
    ///
    /// Returns a hint when the answer is not understood.
    fn decide(&self, interaction: &PendingInteraction, answer: &str) -> Result<Decision, String>;
}

/// Asks `[y]es / [n]o / [a]lways` in the terminal.
pub struct TerminalApprover;

fn is_plan_approval(interaction: &PendingInteraction) -> bool {
    interaction.kind == borril_runtime::PLAN_APPROVAL_KIND
}

fn tool_name(interaction: &PendingInteraction) -> Option<String> {
    interaction
        .payload
        .get("tool_name")
        .and_then(Value::as_str)
        .map(str::to_string)
}

impl Approver for TerminalApprover {
    fn describe(&self, interaction: &PendingInteraction) -> Vec<Line> {
        let mut lines = vec![Line::new(
            format!("? {}", clean_line(&interaction.prompt)),
            Tone::Notice,
        )];
        if is_plan_approval(interaction) {
            let plan = interaction
                .payload
                .get("plan")
                .and_then(Value::as_str)
                .unwrap_or_default();
            for line in clean(plan).lines() {
                lines.push(Line::new(format!("  {line}"), Tone::Plain));
            }
            return lines;
        }
        if let Some(name) = tool_name(interaction) {
            let args = interaction
                .payload
                .get("args")
                .map(|a| serde_json::to_string_pretty(a).unwrap_or_default())
                .unwrap_or_default();
            lines.push(Line::new(format!("  {}", clean_line(&name)), Tone::Tool));
            for line in clean(&args).lines() {
                lines.push(Line::new(format!("    {line}"), Tone::Dim));
            }
        }
        lines
    }

    fn prompt(&self, interaction: &PendingInteraction) -> String {
        if is_plan_approval(interaction) {
            return "approve the plan and leave plan mode? [y]es / [n]o [feedback] › ".to_string();
        }
        "approve? [y]es / [n]o [reason] / [a]lways › ".to_string()
    }

    fn decide(&self, interaction: &PendingInteraction, answer: &str) -> Result<Decision, String> {
        let answer = answer.trim();
        let (word, rest) = answer.split_once(' ').unwrap_or((answer, ""));
        match word.to_lowercase().as_str() {
            "y" | "yes" => Ok(Decision::Approve),
            "a" | "always" if is_plan_approval(interaction) => {
                Err("answer y, or n with feedback for the plan".to_string())
            }
            "a" | "always" => match tool_name(interaction) {
                Some(_) => Ok(Decision::ApproveAlways),
                None => Ok(Decision::Approve),
            },
            "n" | "no" => Ok(Decision::Reject(if rest.trim().is_empty() {
                "denied by user".to_string()
            } else {
                rest.trim().to_string()
            })),
            _ => Err("answer y, n (optionally with a reason) or a".to_string()),
        }
    }
}

enum Job {
    Submit(Link, String),
    AfterTurn(Link, String),
    Invoke(Link, String, Value),
    Resume(Link, PendingInteraction, Decision),
    PlanRestore(Link, CheckpointTarget),
    Restore(Link, RestorePlan),
}

enum Done {
    Turn(String),
    Command(CommandOutcome),
    Answered,
    RestorePlan(Restore),
    Restored(Restore),
    Failed(String),
}

async fn wait_until_settled(link: &Link) {
    loop {
        match link.inspect().await {
            Ok(Some(info))
                if info.suspended_interaction.is_none()
                    && (info.active_turn.is_some()
                        || info.mailbox_queued > 0
                        || info.mailbox_claimed > 0) => {}
            _ => return,
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

fn submitted(result: Result<Submitted, String>) -> Result<Done, String> {
    result.map(|input| match input {
        Submitted::Turn(turn_id) => Done::Turn(turn_id),
        Submitted::Command(outcome) => Done::Command(outcome),
    })
}

async fn run_job(job: Job) -> Done {
    let result: Result<Done, String> = match job {
        Job::Submit(link, text) => submitted(link.submit(&text).await),
        Job::AfterTurn(link, text) => {
            wait_until_settled(&link).await;
            submitted(link.submit(&text).await)
        }
        Job::Invoke(link, name, args) => link.invoke_command(&name, args).await.map(Done::Command),
        Job::Resume(link, interaction, decision) => link
            .answer(&interaction, decision)
            .await
            .map(|()| Done::Answered),
        Job::PlanRestore(link, target) => Ok(Done::RestorePlan(
            link.restore_files(RestoreRequest {
                to: Some(target),
                dry_run: true,
                force: Vec::new(),
            })
            .await,
        )),
        Job::Restore(link, plan) => Ok(Done::Restored(
            link.restore_files(RestoreRequest {
                to: Some(plan.target),
                dry_run: false,
                force: plan.conflicts,
            })
            .await,
        )),
    };
    result.unwrap_or_else(Done::Failed)
}

enum Mode {
    Normal,
    Approve(PendingInteraction),
    ConfirmDelete,
    ConfirmRestore(RestorePlan),
}

struct Ui<W: Write> {
    backend: Option<Backend>,
    screen: Screen<W>,
    editor: Editor,
    opts: UiOptions,
    approver: Box<dyn Approver>,
    template_id: Option<String>,
    who: Option<Who>,
    session: Option<Link>,
    commands: Vec<CommandInfo>,
    pending: VecDeque<Action>,
    mode: Mode,
    events: Option<BoxStream<'static, AgentEvent>>,
    order: VecDeque<String>,
    finished: HashSet<String>,
    partial: Option<(Tone, String)>,
    streamed_items: HashMap<String, bool>,
    activity: String,
    meter: Meter,
    live_tool: Option<LiveTool>,
    plan: bool,
    jobs: mpsc::UnboundedSender<Job>,
    last_interrupt: Option<Instant>,
    exit: bool,
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn model_value_name(model: &Value) -> String {
    match serde_json::from_value::<borril_kernel::ModelRef>(model.clone()) {
        Ok(model) => clean_line(&crate::status::model_name(&model)),
        Err(_) => "an unknown model".to_string(),
    }
}

/// Describes the result of `/model` or `/effort`: the models an agent allows with the current
/// one marked, or what a switch changed and what it costs.
///
/// Each line comes with whether it is a notice the user should not miss.
pub fn model_lines(result: &Value) -> Vec<(String, bool)> {
    let mut lines = Vec::new();
    if let Some(allowed) = result.get("allowed").and_then(Value::as_array) {
        let current = result.get("current").cloned().unwrap_or(Value::Null);
        let switched = result.get("overridden").and_then(Value::as_bool) == Some(true);
        lines.push((
            format!(
                "model {}{}",
                model_value_name(&current),
                if switched {
                    format!(
                        " (switched from {})",
                        model_value_name(result.get("definition").unwrap_or(&Value::Null))
                    )
                } else {
                    String::new()
                }
            ),
            false,
        ));
        for model in allowed {
            let provider = model.get("provider").and_then(Value::as_str).unwrap_or("");
            let name = model.get("model").and_then(Value::as_str).unwrap_or("");
            let is_current = current.get("provider").and_then(Value::as_str) == Some(provider)
                && current.get("model").and_then(Value::as_str) == Some(name);
            let efforts: Vec<&str> = model
                .get("reasoning_efforts")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .collect();
            let efforts = if efforts.is_empty() {
                String::new()
            } else {
                format!("  efforts: {}", efforts.join(", "))
            };
            lines.push((
                clean_line(&format!(
                    "  {} {provider}/{name}{efforts}",
                    if is_current { "▸" } else { " " }
                )),
                false,
            ));
        }
        lines.push((
            "switch with /model NAME [effort], /effort LEVEL, or /model default".to_string(),
            false,
        ));
        return lines;
    }
    let current = result.get("current").cloned().unwrap_or(Value::Null);
    lines.push((
        format!("⇄ model {} from the next turn", model_value_name(&current)),
        false,
    ));
    if result
        .get("compacts_before_next_turn")
        .and_then(Value::as_bool)
        == Some(true)
    {
        lines.push((
            "  the history is over the new model's threshold and is summarized first".to_string(),
            true,
        ));
    }
    let cold = result
        .get("cold_prefix_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    if cold > 0 {
        let cost = result
            .get("cold_prefix_cost_microdollars")
            .and_then(Value::as_u64)
            .map(|micro| format!(", about {}", crate::status::dollars(micro as f64 / 1e6)))
            .unwrap_or_default();
        lines.push((
            format!(
                "  the next turn reads {} prompt tokens without a cache hit{cost}",
                crate::status::tokens(cold)
            ),
            false,
        ));
    }
    lines
}

/// Describes an undo or redo report: how many turns moved and what stays done.
pub fn head_move_lines(verb: &str, report: &Value) -> Vec<(String, bool)> {
    let turns = report
        .get("turn_ids")
        .and_then(Value::as_array)
        .map_or(0, Vec::len);
    let mut lines = vec![(
        format!(
            "{} {verb} {turns} turn{}",
            if verb == "undid" { "↶" } else { "↷" },
            if turns == 1 { "" } else { "s" }
        ),
        false,
    )];
    if verb != "undid" {
        return lines;
    }
    for effect in report
        .get("side_effects")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let text = match effect.get("kind").and_then(Value::as_str) {
            Some("tool_call") => format!(
                "  ⚠ {} ran{} and is not undone",
                clean_line(
                    effect
                        .get("tool_name")
                        .and_then(Value::as_str)
                        .unwrap_or("a tool")
                ),
                if effect.get("is_error").and_then(Value::as_bool) == Some(true) {
                    " (with an error)"
                } else {
                    ""
                }
            ),
            Some("profile_patch") => "  ⚠ a profile change stays in the profile".to_string(),
            _ => "  ⚠ a side effect stays done".to_string(),
        };
        lines.push((text, true));
    }
    lines
}

fn plural(n: usize, word: &str) -> String {
    format!("{n} {word}{}", if n == 1 { "" } else { "s" })
}

/// The checkpoint that matches the conversation after `/undo` or `/redo` reported `report`:
/// before the first turn undone, or after the last turn redone.
pub fn restore_target(command: &str, report: &Value) -> Option<CheckpointTarget> {
    let turns = report.get("turn_ids").and_then(Value::as_array)?;
    match command {
        "undo" => turns.first()?.as_str().map(CheckpointTarget::before),
        "redo" => turns.last()?.as_str().map(CheckpointTarget::after),
        _ => None,
    }
}

/// Describes what restoring files after an undo or redo would change, and what blocks it.
pub fn restore_plan_lines(plan: &RestorePlan) -> Vec<(String, bool)> {
    let mut lines = vec![(
        format!(
            "  files the agent changed: {} to put back",
            plan.changes.len()
        ),
        false,
    )];
    for change in &plan.changes {
        let mark = match change.kind {
            FileChangeKind::Modify => "~",
            FileChangeKind::Create => "+",
            FileChangeKind::Delete => "-",
        };
        lines.push((format!("    {mark} {}", clean_line(&change.path)), false));
    }
    lines.extend(skipped_lines(plan).into_iter().map(|l| (l, true)));
    if !plan.conflicts.is_empty() {
        lines.push((
            format!(
                "  ⚠ {} changed outside the agent since; restoring overwrites them:",
                plural(plan.conflicts.len(), "file")
            ),
            true,
        ));
        for path in &plan.conflicts {
            lines.push((format!("    ! {}", clean_line(path)), true));
        }
    }
    lines
}

/// Describes the paths a restore leaves as they are, such as nested repositories.
pub fn skipped_lines(plan: &RestorePlan) -> Vec<String> {
    plan.skipped
        .iter()
        .map(|s| {
            let why = match s.reason {
                SkipReason::NestedRepository => {
                    "a nested git repository; its files are not checkpointed"
                }
                SkipReason::TooLarge => "too large to checkpoint",
            };
            format!("  ⚠ not restored: {} ({why})", clean_line(&s.path))
        })
        .collect()
}

/// The question asked before files are restored.
pub fn restore_prompt(plan: &RestorePlan) -> String {
    let files = plural(plan.changes.len() + plan.conflicts.len(), "file");
    if plan.conflicts.is_empty() {
        format!("also restore {files}? [y/N] › ")
    } else {
        format!("also restore {files}, overwriting the changes outside the agent? [a]ll / [N]o › ")
    }
}

/// Whether `answer` agrees to the restore `plan` asks about. With conflicts, only `a` or
/// `all` agrees, because restoring them overwrites the user's own changes.
pub fn restore_answer(plan: &RestorePlan, answer: &str) -> bool {
    let answer = answer.trim().to_lowercase();
    if plan.conflicts.is_empty() {
        matches!(answer.as_str(), "y" | "yes")
    } else {
        matches!(answer.as_str(), "a" | "all")
    }
}

/// Describes a finished restore.
pub fn restored_lines(plan: &RestorePlan) -> Vec<(String, bool)> {
    if plan.applied {
        vec![(
            format!("⟲ restored {}", plural(plan.changes.len(), "file")),
            false,
        )]
    } else if !plan.conflicts.is_empty() {
        vec![(
            format!(
                "nothing restored: {} changed again meanwhile",
                plan.conflicts
                    .iter()
                    .map(|p| clean_line(p))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            true,
        )]
    } else {
        vec![("files already match".to_string(), false)]
    }
}

/// Describes the turns `/checkpoints` lists, oldest first.
pub fn checkpoint_lines(result: &Value) -> Vec<String> {
    let turns = result.as_array().cloned().unwrap_or_default();
    if turns.is_empty() {
        return vec!["no file checkpoints yet".to_string()];
    }
    let mut lines = vec![format!(
        "file checkpoints for {}:",
        plural(turns.len(), "turn")
    )];
    for (i, turn) in turns.iter().enumerate() {
        let changed: Vec<String> = turn
            .get("changed")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(clean_line)
            .collect();
        let detail = if turn.get("after").and_then(Value::as_bool) != Some(true) {
            "unfinished".to_string()
        } else if changed.is_empty() {
            "no files changed".to_string()
        } else if changed.len() > 4 {
            format!("{}, … {} more", changed[..3].join(", "), changed.len() - 3)
        } else {
            changed.join(", ")
        };
        lines.push(format!("  {:>3}. {detail}", i + 1));
    }
    lines
}

fn compact_json(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        other => serde_json::to_string(other).unwrap_or_default(),
    }
}

impl<W: Write> Ui<W> {
    fn print(&mut self, lines: Vec<Line>) {
        let _ = self.screen.print(&lines);
    }

    fn say(&mut self, text: impl Into<String>, tone: Tone) {
        self.print(vec![Line::new(clean_line(&text.into()), tone)]);
    }

    fn echo_user(&mut self, text: &str) {
        let lines = text
            .split('\n')
            .enumerate()
            .map(|(i, part)| {
                let prefix = if i == 0 { PROMPT } else { "  " };
                Line::new(format!("{prefix}{}", clean_line(part)), Tone::Plain)
            })
            .collect();
        self.print(lines);
    }

    fn busy(&self) -> bool {
        !self.order.is_empty()
    }

    fn refresh(&mut self) {
        let mut above = Vec::new();
        if let Some((tone, text)) = &self.partial
            && !text.is_empty()
        {
            let chars = text.chars().count();
            let tail: String = text
                .chars()
                .skip(chars.saturating_sub(LIVE_TAIL_CHARS))
                .collect();
            above.push(Line::new(tail, *tone));
        }
        if self.session.is_none() {
            above.push(Line::new(
                format!("● loading {}…", self.opts.label),
                Tone::Dim,
            ));
        } else if self.busy() {
            let queued = self.order.len().saturating_sub(1);
            let mut text = format!(
                "● {} · Enter steers · {QUEUE_PREFIX} or Alt+Enter queues · Ctrl-C cancels",
                self.activity
            );
            if queued > 0 {
                text.push_str(&format!(" · {queued} queued"));
            }
            text.push_str(&format!(" · {}", self.meter.summary()));
            if let Some(tool) = &self.live_tool
                && self.opts.tools
            {
                above.push(Line::new(tool.line(160), Tone::Tool));
            }
            above.push(Line::new(text, Tone::Dim));
        }
        let prompt = match &self.mode {
            Mode::Normal if self.plan => format!("plan {PROMPT}"),
            Mode::Normal => PROMPT.to_string(),
            Mode::Approve(interaction) => self.approver.prompt(interaction),
            Mode::ConfirmDelete => format!(
                "clear this agent's conversation and memory for {}? [y/N] › ",
                clean_line(&self.user())
            ),
            Mode::ConfirmRestore(plan) => restore_prompt(plan),
        };
        let mut below = Vec::new();
        if let Some((items, selected)) = self.editor.menu() {
            for (i, item) in items.iter().enumerate() {
                let hint = item.hint.as_deref().unwrap_or("");
                let text = format!(
                    "{} /{:<14} {:<16} {}",
                    if i == selected { "▸" } else { " " },
                    item.name,
                    hint,
                    item.description
                );
                below.push(Line::new(
                    truncate(&text, 120),
                    if i == selected {
                        Tone::Prompt
                    } else {
                        Tone::Dim
                    },
                ));
            }
        }
        let _ = self.screen.set_live(Live {
            above,
            prompt,
            input: self.editor.text().replace('\n', "↵"),
            cursor: self.editor.cursor(),
            below,
        });
    }

    fn flush_partial(&mut self) {
        if let Some((tone, text)) = self.partial.take()
            && !text.is_empty()
        {
            self.print(vec![Line::new(text, tone)]);
        }
    }

    fn push_text(&mut self, tone: Tone, delta: &str) {
        if self.partial.as_ref().is_some_and(|(t, _)| *t != tone) {
            self.flush_partial();
        }
        let (_, buffer) = self.partial.get_or_insert_with(|| (tone, String::new()));
        buffer.push_str(&clean(delta));
        if let Some(pos) = buffer.rfind('\n') {
            let done: String = buffer[..pos].to_string();
            let rest = buffer[pos + 1..].to_string();
            *buffer = rest;
            self.print(vec![Line::new(done, tone)]);
        }
    }

    fn user(&self) -> String {
        self.who
            .as_ref()
            .map(|w| w.user.clone())
            .unwrap_or_default()
    }

    fn writable(&self) -> bool {
        self.who.as_ref().is_some_and(|w| w.writable)
    }

    fn set_commands(&mut self, commands: Vec<CommandInfo>) {
        let clear = commands
            .iter()
            .find(|c| c.name == "delete")
            .map(|c| CommandInfo {
                name: "clear".into(),
                description: "Clear this agent's conversation and memory".into(),
                kind: CommandKind::Ui,
                args_schema: json!({ "type": "object", "properties": {} }),
                arg_hint: None,
                ..c.clone()
            });
        let plan = CommandInfo {
            name: "plan".into(),
            description: "Toggle plan mode: the agent reads and plans without changing anything"
                .into(),
            kind: CommandKind::Ui,
            source: CommandSource::Builtin,
            plugin: None,
            args_schema: json!({ "type": "object", "properties": {} }),
            arg_hint: None,
        };
        let commands: Vec<CommandInfo> = commands
            .into_iter()
            .filter(|c| !HIDDEN_COMMANDS.contains(&c.name.as_str()))
            .chain(clear)
            .chain(std::iter::once(plan))
            .collect();
        self.editor.set_commands(
            commands
                .iter()
                .map(|c| MenuItem {
                    name: c.name.clone(),
                    hint: c.arg_hint.clone(),
                    description: clean_line(&c.description),
                })
                .collect(),
        );
        self.commands = commands;
    }

    async fn reload_commands(&mut self) {
        if let (Some(template), Some(backend)) = (&self.template_id, &self.backend)
            && let Ok(commands) = backend.commands(template).await
        {
            self.set_commands(commands);
        }
    }

    async fn open(&mut self) {
        let (Some(template), Some(backend)) = (self.template_id.clone(), self.backend.clone())
        else {
            return;
        };
        let session = backend.session(&template, self.user());
        self.session = Some(session.clone());
        self.mode = Mode::Normal;
        match session.events().await {
            Ok(events) => self.events = Some(events),
            Err(e) => self.say(format!("✗ live events: {}", clean_line(&e)), Tone::Error),
        }
        self.plan = session.permission_mode().await.ok() == Some(PermissionMode::Plan);
        let Ok(Some(info)) = session.inspect().await else {
            return;
        };
        if let Some(turn) = &info.active_turn
            && info.suspended_interaction.is_none()
        {
            self.order.push_back(turn.turn_id.clone());
            self.activity = "working".into();
        }
        let entries = history::read_all(0, |after, limit| {
            let session = session.clone();
            async move { session.entries(after, limit).await }
        })
        .await
        .unwrap_or_default();
        let messages = history::messages(&entries);
        let recent = history::last_exchanges(&messages, EXCHANGES_ON_OPEN);
        if info.compaction_summary.is_some()
            || info.checkpoint_seq > 0
            || recent.len() < messages.len()
        {
            let text = if info.compaction_summary.is_some() || info.checkpoint_seq > 0 {
                "┄ earlier conversation summarized ┄"
            } else {
                "┄ earlier messages not shown ┄"
            };
            self.say(text, Tone::Dim);
        }
        let lines: Vec<Line> = recent
            .iter()
            .flat_map(|m| {
                let tone = match m.speaker {
                    history::Speaker::User => Tone::Plain,
                    history::Speaker::Agent => Tone::Dim,
                };
                history::render(m)
                    .into_iter()
                    .map(move |l| Line::new(l, tone))
            })
            .collect();
        self.print(lines);
        if let Some(interaction) = info.suspended_interaction {
            self.say("this agent is waiting for an answer:", Tone::Notice);
            let lines = self.approver.describe(&interaction);
            self.print(lines);
            if self.writable() {
                self.mode = Mode::Approve(interaction);
            }
        }
    }

    async fn on_ready(&mut self, ready: Ready) {
        self.backend = Some(ready.backend.clone());
        self.template_id = Some(ready.template_id.clone());
        self.reload_commands().await;
        let who = ready.who;
        let attached = ready.backend.remote().is_some();
        self.say(
            format!(
                "{} · agent {} · user {} ({}) · {}",
                self.opts.label, ready.template_id, who.user, who.source, ready.db
            ),
            Tone::Dim,
        );
        if attached {
            self.say(
                "⇄ attached: another process holds this agent and runs its tools; turns, \
                 approvals and answers are shared with every terminal",
                Tone::Notice,
            );
        }
        self.say("/help lists commands · Ctrl-D exits", Tone::Dim);
        if !who.writable {
            self.say(format!("read-only: {}", who.refusal()), Tone::Notice);
        } else if who.foreign {
            self.say(
                format!("✎ writing into {}'s conversation", who.user),
                Tone::Notice,
            );
        }
        self.who = Some(who);
        self.open().await;
        while let Some(action) = self.pending.pop_front() {
            self.on_action(action).await;
        }
    }

    fn command_kind(&self, name: &str) -> Option<CommandKind> {
        self.commands
            .iter()
            .find(|c| c.name == name)
            .map(|c| c.kind)
    }

    async fn show_status(&mut self) {
        let Some(session) = &self.session else {
            return;
        };
        match session.inspect().await {
            Ok(Some(info)) => {
                let mut status = Status::from(&info);
                status.plan = self.plan;
                let line = status_line(&status, now_ms());
                self.say(line, Tone::Dim);
            }
            Ok(None) => self.say(
                format!("nothing stored for {} yet", clean_line(&self.user())),
                Tone::Dim,
            ),
            Err(e) => self.say(format!("status: {e}"), Tone::Error),
        }
    }

    fn help(&mut self) {
        let mut lines = vec![Line::new("commands:", Tone::Dim)];
        for c in &self.commands {
            let kind = match c.kind {
                CommandKind::Ui => "",
                CommandKind::Session => "session",
                CommandKind::Prompt => "prompt",
                CommandKind::Skill => "skill",
                CommandKind::Handler => "handler",
            };
            lines.push(Line::new(
                format!(
                    "  /{:<14} {:<16} {:<8} {}",
                    c.name,
                    c.arg_hint.as_deref().unwrap_or(""),
                    kind,
                    clean_line(&c.description)
                ),
                Tone::Dim,
            ));
        }
        lines.push(Line::new(
            format!(
                "Shift+Enter adds a line. While the agent works, Enter steers it; start a line with \
                 {QUEUE_PREFIX} or press Alt+Enter to send it after the turn instead"
            ),
            Tone::Dim,
        ));
        self.print(lines);
    }

    async fn local_command(&mut self, name: &str) -> bool {
        match name {
            "exit" | "quit" => self.exit = true,
            "help" => self.help(),
            "status" => self.show_status().await,
            "reasoning" => {
                self.opts.reasoning = !self.opts.reasoning;
                let state = if self.opts.reasoning {
                    "shown"
                } else {
                    "hidden"
                };
                self.say(format!("reasoning {state}"), Tone::Dim);
            }
            "plan" if self.writable() => self.toggle_plan().await,
            "plan" => {
                let refusal = self.refusal();
                self.say(refusal, Tone::Notice);
            }
            "clear" if self.writable() => self.mode = Mode::ConfirmDelete,
            "clear" => {
                let refusal = self.refusal();
                self.say(refusal, Tone::Notice);
            }
            _ => return false,
        }
        true
    }

    async fn toggle_plan(&mut self) {
        let Some(session) = self.session.clone() else {
            return;
        };
        let mode = if self.plan {
            match session.set_permission_mode(None).await {
                Ok(()) if session.permission_mode().await.ok() == Some(PermissionMode::Plan) => {
                    session.set_permission_mode(Some(PermissionMode::Ask)).await
                }
                other => other,
            }
        } else {
            session
                .set_permission_mode(Some(PermissionMode::Plan))
                .await
        };
        match mode {
            Ok(()) => {
                self.plan = !self.plan;
                let text = if self.plan {
                    "plan mode on: the agent reads and plans without changing anything"
                } else {
                    "plan mode off"
                };
                self.say(text, Tone::Dim);
            }
            Err(e) => self.say(format!("plan: {e}"), Tone::Error),
        }
    }

    fn refusal(&self) -> String {
        self.who
            .as_ref()
            .map_or_else(String::new, |w| format!("read-only: {}", w.refusal()))
    }

    fn queue_job(&self, job: Job) {
        let _ = self.jobs.send(job);
    }

    async fn submit(&mut self, line: String, queue: bool) {
        let Some(session) = self.session.clone() else {
            self.pending.push_back(if queue {
                Action::Queue(line)
            } else {
                Action::Submit(line)
            });
            return;
        };
        let trimmed = line.trim_start();
        if let Some(command) = trimmed.strip_prefix('/') {
            let (name, rest) = command.split_once(' ').unwrap_or((command, ""));
            if HIDDEN_COMMANDS.contains(&name) {
                self.say(
                    format!(
                        "/{name} is not available here: each agent keeps one conversation \
                         per user; /clear empties it"
                    ),
                    Tone::Notice,
                );
                return;
            }
            let reads_only =
                READ_ONLY_COMMANDS.contains(&name) && !(name == "model" && !rest.trim().is_empty());
            if !self.writable() && !reads_only && name != "clear" {
                let refusal = self.refusal();
                self.say(refusal, Tone::Notice);
                return;
            }
            let local = self.command_kind(name) == Some(CommandKind::Ui)
                || (self.commands.is_empty() && matches!(name, "exit" | "quit" | "help"));
            if local && self.local_command(name).await {
                return;
            }
            match self.command_kind(name) {
                Some(CommandKind::Session) => {
                    if self.busy() {
                        self.say(format!("/{name} runs when the turn ends"), Tone::Dim);
                    }
                    self.activity = format!("running /{name}");
                    self.queue_job(Job::AfterTurn(session, line));
                    return;
                }
                Some(_) => {
                    self.activity = format!("running /{name}");
                    self.queue_job(Job::Submit(session, line));
                    return;
                }
                None => {}
            }
        }
        if !self.writable() {
            let refusal = self.refusal();
            self.say(refusal, Tone::Notice);
            return;
        }
        if self.busy() && !queue {
            match session.steer(line.clone()).await {
                Ok(true) => self.say(format!("↳ {}", clean_line(&line)), Tone::Dim),
                Ok(false) => self.say(
                    format!(
                        "the turn can't take that now; press ↑ and send it with {QUEUE_PREFIX} \
                         to queue it"
                    ),
                    Tone::Notice,
                ),
                Err(e) => self.say(format!("steer: {e}"), Tone::Error),
            }
            return;
        }
        self.echo_user(&line);
        self.queue_job(Job::Submit(session, line));
    }

    async fn on_action(&mut self, action: Action) {
        match action {
            Action::None => {}
            Action::ClearScreen => {
                let _ = self.screen.clear();
            }
            Action::Exit => self.exit = true,
            Action::Interrupt => {
                if self.busy() {
                    if let Some(session) = &self.session {
                        session.cancel().await;
                    }
                    self.say("cancelling…", Tone::Dim);
                } else if !self.editor.text().is_empty() {
                    self.editor.set_text("");
                } else if self
                    .last_interrupt
                    .is_some_and(|t| t.elapsed() < Duration::from_secs(2))
                {
                    self.exit = true;
                } else {
                    self.last_interrupt = Some(Instant::now());
                    self.say("press Ctrl-C again or Ctrl-D to exit", Tone::Dim);
                }
            }
            Action::Submit(line) | Action::Queue(line)
                if matches!(self.mode, Mode::ConfirmDelete) =>
            {
                self.mode = Mode::Normal;
                if matches!(line.trim().to_lowercase().as_str(), "y" | "yes") {
                    if let Some(session) = self.session.clone() {
                        self.queue_job(Job::Invoke(
                            session,
                            "delete".into(),
                            json!({ "confirm": true }),
                        ));
                    }
                } else {
                    self.say("kept the conversation", Tone::Dim);
                }
            }
            Action::Submit(line) | Action::Queue(line)
                if matches!(self.mode, Mode::ConfirmRestore(_)) =>
            {
                let Mode::ConfirmRestore(plan) = std::mem::replace(&mut self.mode, Mode::Normal)
                else {
                    return;
                };
                match (restore_answer(&plan, &line), self.session.clone()) {
                    (true, Some(session)) => self.queue_job(Job::Restore(session, plan)),
                    _ => self.say("files left as they are", Tone::Dim),
                }
            }
            Action::Submit(line) if matches!(self.mode, Mode::Approve(_)) => {
                let Mode::Approve(interaction) = &self.mode else {
                    return;
                };
                let interaction = interaction.clone();
                match self.approver.decide(&interaction, &line) {
                    Ok(decision) => {
                        self.mode = Mode::Normal;
                        if let Some(session) = self.session.clone() {
                            self.queue_job(Job::Resume(session, interaction.clone(), decision));
                        }
                    }
                    Err(hint) => self.say(hint, Tone::Notice),
                }
            }
            Action::Submit(line) => self.submit(line, false).await,
            Action::Queue(line) => self.submit(line, true).await,
        }
    }

    fn track(&mut self, turn_id: String) {
        if self.finished.contains(&turn_id) || self.order.contains(&turn_id) {
            return;
        }
        if self.order.is_empty() {
            self.activity = "thinking".into();
        }
        self.order.push_back(turn_id);
    }

    fn settle(&mut self, turn_id: &str) {
        self.order.retain(|t| t != turn_id);
        if !self.order.is_empty() {
            self.activity = "thinking".into();
        }
    }

    async fn resync(&mut self) {
        let Some(session) = self.session.clone() else {
            return;
        };
        let Ok(info) = session.inspect().await else {
            return;
        };
        let info = info.as_ref();
        self.order.clear();
        if let Some(turn) = info.and_then(|i| i.active_turn.as_ref())
            && info.is_some_and(|i| i.suspended_interaction.is_none())
        {
            self.track(turn.turn_id.clone());
        }
        match info.and_then(|i| i.suspended_interaction.clone()) {
            Some(interaction) if self.writable() => self.mode = Mode::Approve(interaction),
            _ if matches!(self.mode, Mode::Approve(_)) => self.mode = Mode::Normal,
            _ => {}
        }
    }

    fn own_label(&self) -> Option<&str> {
        self.session.as_ref().map(Link::label)
    }

    async fn render(&mut self, event: AgentEvent) {
        match event {
            AgentEvent::TurnStarted { turn_id, .. } => {
                self.track(turn_id);
                self.activity = "thinking".into();
                self.meter.start_turn();
            }
            AgentEvent::ToolCallArgsDelta {
                call_id,
                tool_name,
                delta,
                ..
            } => {
                if self.live_tool.as_ref().is_none_or(|t| t.call_id != call_id) {
                    self.live_tool = Some(LiveTool {
                        call_id,
                        name: clean_line(&tool_name),
                        ..LiveTool::default()
                    });
                }
                if let Some(tool) = self.live_tool.as_mut() {
                    tool.push_args(&clean_line(&delta));
                }
                self.activity = format!("writing {}", clean_line(&tool_name));
            }
            AgentEvent::ToolCallProgress {
                call_id, progress, ..
            } => {
                if let Some(tool) = self.live_tool.as_mut()
                    && tool.call_id == call_id
                {
                    let text = progress
                        .message
                        .clone()
                        .unwrap_or_else(|| compact_json(&progress.data));
                    tool.progress = Some(truncate(&clean_line(&text), 120));
                }
            }
            AgentEvent::Usage {
                cost_usd, context, ..
            } => self.meter.record(cost_usd, context),
            AgentEvent::CompactionStarted { .. } => {
                self.activity = "compacting the history".into();
            }
            AgentEvent::CompactionFailed { detail, .. } => {
                self.flush_partial();
                self.say(
                    format!("⟲ compaction failed: {}", clean_line(&detail)),
                    Tone::Dim,
                );
            }
            AgentEvent::MessageStart { item_id, .. } => {
                self.flush_partial();
                self.streamed_items.insert(item_id, false);
                self.activity = "writing".into();
            }
            AgentEvent::MessageDelta { item_id, delta, .. } => {
                self.streamed_items.insert(item_id, true);
                self.push_text(Tone::Plain, &delta);
            }
            AgentEvent::MessageEnd { item_id, text, .. } => {
                if self.streamed_items.remove(&item_id) != Some(true) && !text.is_empty() {
                    self.push_text(Tone::Plain, &text);
                }
                self.flush_partial();
            }
            AgentEvent::ReasoningDelta { delta, .. } => {
                self.activity = "reasoning".into();
                if self.opts.reasoning {
                    self.push_text(Tone::Dim, &delta);
                }
            }
            AgentEvent::ToolCallStarted {
                call_id,
                tool_name,
                args,
                ..
            } => {
                self.flush_partial();
                self.live_tool = Some(LiveTool {
                    call_id,
                    name: clean_line(&tool_name),
                    ..LiveTool::default()
                });
                self.activity = format!("running {}", clean_line(&tool_name));
                if self.opts.tools {
                    self.say(
                        truncate(
                            &format!(
                                "⏺ {}({})",
                                clean_line(&tool_name),
                                clean_line(&compact_json(&args))
                            ),
                            200,
                        ),
                        Tone::Tool,
                    );
                }
            }
            AgentEvent::ToolCallFinished {
                call_id,
                result,
                is_error,
                ..
            } => {
                if self
                    .live_tool
                    .as_ref()
                    .is_some_and(|t| t.call_id == call_id)
                {
                    self.live_tool = None;
                }
                self.activity = "thinking".into();
                if self.opts.tools {
                    let text = truncate(&clean_line(&compact_json(&result)), 160);
                    self.say(
                        format!("  ⎿ {text}"),
                        if is_error { Tone::Error } else { Tone::Dim },
                    );
                }
            }
            AgentEvent::ToolJudged {
                tool_name,
                decision,
                ..
            } => {
                self.flush_partial();
                self.say(
                    format!(
                        "⚖ {} {:?}: {}",
                        clean_line(&tool_name),
                        decision.verdict,
                        clean_line(&decision.reason)
                    ),
                    Tone::Dim,
                );
            }
            AgentEvent::Retrying {
                attempt, reason, ..
            } => {
                self.flush_partial();
                self.say(
                    format!("↻ retrying (attempt {attempt}): {}", clean_line(&reason)),
                    Tone::Dim,
                );
            }
            AgentEvent::StreamReset { reason, .. } => {
                self.partial = None;
                self.live_tool = None;
                self.say(
                    format!("↻ the reply restarted: {}", clean_line(&reason)),
                    Tone::Dim,
                );
            }
            AgentEvent::Compaction { reason, .. } => {
                self.flush_partial();
                self.say(
                    format!("⟲ compacted the history ({reason:?})").to_lowercase(),
                    Tone::Dim,
                );
            }
            AgentEvent::SubagentProgress {
                subagent_id,
                status,
                ..
            } => self.say(
                format!(
                    "  ↳ subagent {} {}",
                    clean_line(&subagent_id),
                    clean_line(&status)
                ),
                Tone::Dim,
            ),
            AgentEvent::Suspended {
                turn_id,
                interaction,
            } => {
                self.settle(&turn_id);
                self.flush_partial();
                let lines = self.approver.describe(&interaction);
                self.print(lines);
                if self.writable() {
                    self.mode = Mode::Approve(interaction);
                }
            }
            AgentEvent::TurnFinished { turn_id, outcome } => {
                self.finished.insert(turn_id.clone());
                self.settle(&turn_id);
                self.flush_partial();
                self.live_tool = None;
                match outcome {
                    TurnOutcome::Failed { code, detail, .. } => {
                        self.say(format!("✗ {code:?}: {}", clean_line(&detail)), Tone::Error)
                    }
                    TurnOutcome::GateFailed { .. } => {
                        self.say("✗ the reply failed its checks", Tone::Error)
                    }
                    _ => {}
                }
                self.show_status().await;
            }
            AgentEvent::Gap { missed, .. } => {
                self.say(format!("(missed {missed} events)"), Tone::Dim);
                self.resync().await;
            }
            AgentEvent::TurnsUndone { report } => self.say(
                format!("↶ undid {} turn(s)", report.turn_ids.len()),
                Tone::Dim,
            ),
            AgentEvent::TurnsRedone { report } => self.say(
                format!("↷ redid {} turn(s)", report.turn_ids.len()),
                Tone::Dim,
            ),
            AgentEvent::InteractionAnswered {
                turn_id,
                interaction_id,
                approved,
                by,
            } => {
                if matches!(&self.mode, Mode::Approve(i) if i.interaction_id == interaction_id) {
                    self.mode = Mode::Normal;
                }
                self.track(turn_id);
                if let Some(by) = by
                    && Some(by.as_str()) != self.own_label()
                {
                    let verdict = if approved { "approved" } else { "refused" };
                    self.say(format!("✓ {verdict} by {}", clean_line(&by)), Tone::Notice);
                }
            }
            AgentEvent::UserMessage {
                text,
                attachments,
                source,
                steer,
                ..
            } => {
                let who = match source {
                    MessageSource::Host { by: Some(by) }
                        if Some(by.as_str()) == self.own_label() =>
                    {
                        return;
                    }
                    MessageSource::Host { by: Some(by) } => by,
                    MessageSource::Host { by: None } => "the host".into(),
                    MessageSource::Schedule => "a schedule".into(),
                    MessageSource::Proactive => "a proactive check".into(),
                    MessageSource::Agent { from } => from,
                };
                if steer {
                    self.say(format!("↳ {} (from {who})", clean_line(&text)), Tone::Dim);
                } else {
                    self.echo_user(&text);
                    self.say(format!("  from {who}"), Tone::Dim);
                }
                if !attachments.is_empty() {
                    let names: Vec<String> = attachments
                        .iter()
                        .map(|a| {
                            a.filename
                                .clone()
                                .or_else(|| a.media_type.clone())
                                .unwrap_or_else(|| a.kind.clone())
                        })
                        .collect();
                    self.say(format!("  + {}", names.join(", ")), Tone::Dim);
                }
            }
            AgentEvent::PermissionModeChanged { mode } => {
                let plan = mode == PermissionMode::Plan;
                if plan != self.plan {
                    self.say(
                        if plan {
                            "plan mode on"
                        } else {
                            "plan mode off"
                        },
                        Tone::Dim,
                    );
                }
                self.plan = plan;
            }
        }
    }

    async fn on_done(&mut self, done: Done) {
        match done {
            Done::Turn(turn_id) => self.track(turn_id),
            Done::Answered => {}
            Done::Failed(error) => self.say(format!("✗ {}", clean_line(&error)), Tone::Error),
            Done::Command(outcome) => self.on_outcome(outcome).await,
            Done::RestorePlan(Ok(Some(plan)))
                if !plan.changes.is_empty() || !plan.conflicts.is_empty() =>
            {
                for (text, warning) in restore_plan_lines(&plan) {
                    self.say(text, if warning { Tone::Notice } else { Tone::Dim });
                }
                self.mode = Mode::ConfirmRestore(plan);
            }
            Done::RestorePlan(Ok(Some(plan))) if !plan.skipped.is_empty() => {
                for line in skipped_lines(&plan) {
                    self.say(line, Tone::Notice);
                }
            }
            Done::RestorePlan(Ok(_)) => {}
            Done::RestorePlan(Err(e)) => self.say(
                format!("files not checked: {}", clean_line(&e)),
                Tone::Notice,
            ),
            Done::Restored(Ok(None)) => self.say("✗ restore: no checkpoint", Tone::Error),
            Done::Restored(Ok(Some(plan))) => {
                for (text, warning) in restored_lines(&plan) {
                    self.say(text, if warning { Tone::Notice } else { Tone::Dim });
                }
            }
            Done::Restored(Err(e)) => {
                self.say(format!("✗ restore: {}", clean_line(&e)), Tone::Error)
            }
        }
        if !self.busy() {
            self.activity.clear();
        }
    }

    async fn on_outcome(&mut self, outcome: CommandOutcome) {
        let tone = if outcome.is_error {
            Tone::Error
        } else {
            Tone::Dim
        };
        match outcome.name.as_str() {
            "export" if !outcome.is_error => {
                let key = self
                    .session
                    .as_ref()
                    .map(|s| s.instance_id().key.clone())
                    .unwrap_or_default();
                let safe: String = key
                    .chars()
                    .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
                    .collect();
                let path = format!("borril-export-{safe}-{}.json", now_ms());
                let body = serde_json::to_string_pretty(&outcome.result).unwrap_or_default();
                match std::fs::write(&path, body) {
                    Ok(()) => self.say(format!("exported to {path}"), Tone::Dim),
                    Err(e) => self.say(format!("export: {e}"), Tone::Error),
                }
            }
            "undo" | "redo" if !outcome.is_error => {
                let verb = if outcome.name == "undo" {
                    "undid"
                } else {
                    "redid"
                };
                for (text, warning) in head_move_lines(verb, &outcome.result) {
                    self.say(text, if warning { Tone::Notice } else { Tone::Dim });
                }
                if self.commands.iter().any(|c| c.name == "checkpoints")
                    && let Some(session) = self.session.clone()
                    && let Some(target) = restore_target(&outcome.name, &outcome.result)
                {
                    self.queue_job(Job::PlanRestore(session, target));
                }
            }
            "checkpoints" if !outcome.is_error => {
                for line in checkpoint_lines(&outcome.result) {
                    self.say(line, Tone::Dim);
                }
            }
            "model" | "effort" if !outcome.is_error => {
                for (text, notice) in model_lines(&outcome.result) {
                    self.say(text, if notice { Tone::Notice } else { Tone::Dim });
                }
            }
            "compact" => {
                let status = outcome
                    .result
                    .get("status")
                    .and_then(Value::as_str)
                    .unwrap_or("done");
                self.say(format!("⟲ compact: {}", clean_line(status)), tone);
                self.show_status().await;
            }
            "delete" if !outcome.is_error => self.say(
                format!(
                    "cleared {}'s conversation and memory; the agent continues empty",
                    clean_line(&self.user())
                ),
                tone,
            ),
            "delete" => self.say(format!("clear: {}", compact_json(&outcome.result)), tone),
            _ => {
                if !outcome.result.is_null() {
                    let text = match &outcome.result {
                        Value::String(s) => s.clone(),
                        other => serde_json::to_string_pretty(other).unwrap_or_default(),
                    };
                    self.print(
                        clean(&text)
                            .lines()
                            .map(|l| Line::new(l.to_string(), tone))
                            .collect(),
                    );
                }
            }
        }
        self.reload_commands().await;
    }
}

/// What [`run`] returns when the process this terminal attached to went away, so the caller
/// can take the agent over or attach to whoever did.
pub const OWNER_GONE: i32 = -1;

async fn next_event(events: &mut Option<BoxStream<'static, AgentEvent>>) -> Option<AgentEvent> {
    match events {
        Some(events) => events.next().await,
        None => std::future::pending().await,
    }
}

/// Runs the interactive terminal interface until the user exits or the host goes away.
///
/// Returns the process exit status: 0 when the user exited, 1 when the host failed or
/// exited first, and [`OWNER_GONE`] when the process this terminal attached to went away.
///
/// # Errors
///
/// Returns an error if the terminal cannot be read or written.
pub async fn run<W: Write>(
    mut link: HostLink,
    out: W,
    cols: usize,
    opts: UiOptions,
    approver: Box<dyn Approver>,
) -> std::io::Result<i32> {
    let (jobs_tx, mut jobs_rx) = mpsc::unbounded_channel::<Job>();
    let (done_tx, mut done_rx) = mpsc::unbounded_channel::<Done>();
    let worker = tokio::spawn(async move {
        while let Some(job) = jobs_rx.recv().await {
            if done_tx.send(run_job(job).await).is_err() {
                break;
            }
        }
    });
    let color = opts.color;
    let mut ui = Ui {
        backend: None,
        screen: Screen::new(out, cols, color),
        editor: Editor::new(),
        opts,
        approver,
        template_id: None,
        who: None,
        session: None,
        commands: Vec::new(),
        pending: VecDeque::new(),
        mode: Mode::Normal,
        events: None,
        order: VecDeque::new(),
        finished: HashSet::new(),
        partial: None,
        streamed_items: HashMap::new(),
        activity: String::new(),
        meter: Meter::default(),
        live_tool: None,
        plan: false,
        jobs: jobs_tx,
        last_interrupt: None,
        exit: false,
    };
    ui.refresh();
    let mut keys = EventStream::new();
    let mut ready_pending = true;
    let mut code = 0;
    loop {
        tokio::select! {
            event = keys.next() => match event {
                Some(Ok(Event::Key(key))) if key.kind != KeyEventKind::Release => {
                    let action = ui.editor.handle(key);
                    ui.on_action(action).await;
                }
                Some(Ok(Event::Paste(text))) => ui.editor.paste(&text),
                Some(Ok(Event::Resize(cols, _))) => ui.screen.resize(cols as usize),
                Some(Ok(_)) => {}
                Some(Err(e)) => return Err(e),
                None => ui.exit = true,
            },
            result = &mut link.ready, if ready_pending => {
                ready_pending = false;
                match result {
                    Ok(Ok(info)) => ui.on_ready(info).await,
                    Ok(Err(message)) => {
                        ui.say(format!("✗ {}", clean_line(&message)), Tone::Error);
                        code = 1;
                        ui.exit = true;
                    }
                    Err(_) => {
                        ui.say("✗ the agent's host exited before it was ready", Tone::Error);
                        code = 1;
                        ui.exit = true;
                    }
                }
            }
            Some(line) = link.output.recv() => {
                ui.say(format!("│ {}", clean_line(&line)), Tone::Dim);
            }
            () = link.closed.cancelled(), if !ui.exit && !ready_pending => {
                ui.flush_partial();
                if ui.backend.as_ref().is_some_and(|b| b.remote().is_some()) {
                    ui.say(
                        "⚠ the process that held this agent went away",
                        Tone::Notice,
                    );
                    code = OWNER_GONE;
                } else {
                    ui.say("✗ the agent's host process exited", Tone::Error);
                    code = 1;
                }
                ui.exit = true;
            }
            event = next_event(&mut ui.events), if ui.events.is_some() => match event {
                Some(event) => ui.render(event).await,
                None => ui.events = None,
            },
            Some(done) = done_rx.recv() => ui.on_done(done).await,
        }
        if ui.exit {
            break;
        }
        ui.refresh();
    }
    let _ = ui.screen.finish();
    worker.abort();
    Ok(code)
}

#[cfg(test)]
mod tests {
    use super::{
        Approver, Decision, FileChangeKind, RestorePlan, TerminalApprover, checkpoint_lines,
        head_move_lines, model_lines, restore_answer, restore_plan_lines, restore_prompt,
        restore_target, restored_lines,
    };
    use borril_kernel::{OnSteerPolicy, PendingInteraction};
    use serde_json::json;

    #[test]
    fn a_plan_approval_shows_the_plan_and_takes_yes_or_feedback() {
        let interaction = PendingInteraction {
            interaction_id: "plan_p1".into(),
            kind: borril_runtime::PLAN_APPROVAL_KIND.into(),
            prompt: "Approve this plan and leave plan mode?".into(),
            payload: json!({ "plan": "1. Edit main.rs\n2. Run the tests" }),
            on_steer: OnSteerPolicy::Keep,
        };
        let approver = TerminalApprover;
        let lines: Vec<String> = approver
            .describe(&interaction)
            .into_iter()
            .map(|l| l.text)
            .collect();
        assert_eq!(
            lines,
            vec![
                "? Approve this plan and leave plan mode?",
                "  1. Edit main.rs",
                "  2. Run the tests",
            ]
        );
        assert!(approver.prompt(&interaction).contains("plan"));
        assert!(matches!(
            approver.decide(&interaction, "y"),
            Ok(Decision::Approve)
        ));
        assert!(matches!(
            approver.decide(&interaction, "n keep the old API"),
            Ok(Decision::Reject(reason)) if reason == "keep the old API"
        ));
        assert!(approver.decide(&interaction, "a").is_err());
    }

    #[test]
    fn the_model_list_marks_the_current_model_and_its_efforts() {
        let status = json!({
            "current": { "provider": "anthropic", "model": "claude-opus-5-5", "reasoning_effort": "high" },
            "definition": { "provider": "anthropic", "model": "claude-sonnet-5-5" },
            "overridden": true,
            "allowed": [
                { "provider": "anthropic", "model": "claude-sonnet-5-5", "priced": true },
                { "provider": "anthropic", "model": "claude-opus-5-5",
                  "reasoning_efforts": ["low", "high"], "priced": true },
            ],
        });
        let lines: Vec<String> = model_lines(&status).into_iter().map(|(l, _)| l).collect();
        assert_eq!(
            lines[0],
            "model anthropic/claude-opus-5-5 high (switched from anthropic/claude-sonnet-5-5)"
        );
        assert_eq!(lines[1], "    anthropic/claude-sonnet-5-5");
        assert_eq!(
            lines[2],
            "  ▸ anthropic/claude-opus-5-5  efforts: low, high"
        );
        assert!(lines[3].contains("/effort"));
    }

    #[test]
    fn a_switch_reports_the_compaction_and_the_cold_prefix() {
        let switch = json!({
            "previous": { "provider": "anthropic", "model": "claude-sonnet-5-5" },
            "current": { "provider": "anthropic", "model": "claude-haiku-5-5" },
            "overridden": true,
            "compacts_before_next_turn": true,
            "cold_prefix_tokens": 42_000,
            "cold_prefix_cost_microdollars": 52_500,
        });
        let lines = model_lines(&switch);
        assert_eq!(
            lines[0],
            (
                "⇄ model anthropic/claude-haiku-5-5 from the next turn".to_string(),
                false
            )
        );
        assert!(lines[1].1);
        assert_eq!(
            lines[2].0,
            "  the next turn reads 42.0k prompt tokens without a cache hit, about $0.0525"
        );
        let effort_only = json!({
            "current": { "provider": "a", "model": "m", "reasoning_effort": "low" },
            "cold_prefix_tokens": 0,
        });
        assert_eq!(model_lines(&effort_only).len(), 1);
    }

    fn plan(changes: &[(&str, FileChangeKind)], conflicts: &[&str]) -> RestorePlan {
        RestorePlan {
            target: borril_runtime::CheckpointTarget::before("t1"),
            changes: changes
                .iter()
                .map(|(path, kind)| borril_runtime::FileChange {
                    path: (*path).into(),
                    kind: *kind,
                })
                .collect(),
            conflicts: conflicts.iter().map(|p| (*p).into()).collect(),
            skipped: Vec::new(),
            applied: false,
        }
    }

    #[test]
    fn a_restore_plan_lists_the_files_and_asks_harder_when_it_overwrites_user_edits() {
        let clean = plan(
            &[
                ("a.rs", FileChangeKind::Modify),
                ("new.rs", FileChangeKind::Delete),
            ],
            &[],
        );
        let lines: Vec<String> = restore_plan_lines(&clean)
            .into_iter()
            .map(|l| l.0)
            .collect();
        assert_eq!(
            lines,
            [
                "  files the agent changed: 2 to put back",
                "    ~ a.rs",
                "    - new.rs"
            ]
        );
        assert_eq!(restore_prompt(&clean), "also restore 2 files? [y/N] › ");
        assert!(restore_answer(&clean, " Y "));
        assert!(!restore_answer(&clean, ""));
        assert!(!restore_answer(&clean, "a"));

        let conflicted = plan(&[("a.rs", FileChangeKind::Create)], &["mine.rs"]);
        let lines = restore_plan_lines(&conflicted);
        assert_eq!(lines[1].0, "    + a.rs");
        assert!(lines[2].1, "conflicts are warnings");
        assert_eq!(lines[3].0, "    ! mine.rs");
        assert!(restore_prompt(&conflicted).contains("[a]ll / [N]o"));
        assert!(!restore_answer(&conflicted, "y"));
        assert!(restore_answer(&conflicted, "all"));

        let mut nested = plan(&[("a.rs", FileChangeKind::Modify)], &[]);
        nested.skipped.push(borril_runtime::SkippedPath {
            path: "vendor/lib".into(),
            reason: borril_runtime::SkipReason::NestedRepository,
        });
        let lines = restore_plan_lines(&nested);
        assert_eq!(
            lines[2],
            (
                "  ⚠ not restored: vendor/lib (a nested git repository; its files are not \
                 checkpointed)"
                    .to_string(),
                true
            )
        );
    }

    #[test]
    fn undo_restores_to_before_its_first_turn_and_redo_to_after_its_last() {
        let report = json!({ "turn_ids": ["t1", "t2"] });
        assert_eq!(
            restore_target("undo", &report),
            Some(borril_runtime::CheckpointTarget::before("t1"))
        );
        assert_eq!(
            restore_target("redo", &report),
            Some(borril_runtime::CheckpointTarget::after("t2"))
        );
        assert_eq!(restore_target("undo", &json!({})), None);
    }

    #[test]
    fn a_finished_restore_and_the_checkpoint_list_read_plainly() {
        let mut done = plan(&[("a.rs", FileChangeKind::Modify)], &[]);
        done.applied = true;
        assert_eq!(restored_lines(&done)[0].0, "⟲ restored 1 file");
        let blocked = plan(&[], &["a.rs"]);
        assert_eq!(
            restored_lines(&blocked)[0].0,
            "nothing restored: a.rs changed again meanwhile"
        );
        assert_eq!(checkpoint_lines(&json!([])), ["no file checkpoints yet"]);
        let listed = checkpoint_lines(&json!([
            { "turn_id": "t1", "before": true, "after": true, "changed": ["a", "b", "c", "d", "e"] },
            { "turn_id": "t2", "before": true, "after": false, "changed": [] },
        ]));
        assert_eq!(
            listed,
            [
                "file checkpoints for 2 turns:",
                "    1. a, b, c, … 2 more",
                "    2. unfinished"
            ]
        );
    }

    #[test]
    fn an_undo_report_names_the_turns_and_what_stays_done() {
        let report = json!({
            "turn_ids": ["t1", "t2"],
            "side_effects": [
                { "kind": "tool_call", "turn_id": "t1", "call_id": "c1",
                  "tool_name": "send\u{1b}[2Jmail", "is_error": false },
                { "kind": "profile_patch", "turn_id": "t2", "patch": {} },
            ],
        });
        let lines = head_move_lines("undid", &report);
        assert_eq!(lines[0], ("↶ undid 2 turns".to_string(), false));
        assert_eq!(lines[1].0, "  ⚠ sendmail ran and is not undone");
        assert!(lines[2].0.contains("profile change"));
        assert!(lines[1].1 && lines[2].1);
        assert_eq!(
            head_move_lines("redid", &json!({ "turn_ids": ["t1"] })),
            vec![("↷ redid 1 turn".to_string(), false)]
        );
    }
}
