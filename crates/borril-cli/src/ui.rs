use crate::dialog::{DialogView, Step};
use crate::diff;
use crate::editor::{Action, Editor, MenuItem, MenuKind};
use crate::highlight::Highlighter;
use crate::history;
use crate::identity::Who;
use crate::link::{Backend, Link, Restore, Submitted};
use crate::markdown::Markdown;
use crate::mention;
use crate::sanitize::{clean, clean_line, truncate};
use crate::screen::{Line, Live, Output, Screen, Span, Tone};
use crate::status::{Bar, Meter, Reach, Status, bar, mode_name, status_line};
use crate::theme::{Hue, Style, Theme};
use crate::transcript::{Transcript, key_arg, user_lines};
use borril_kernel::{
    ALWAYS_OPTION, APPROVE_OPTION, ASK_USER_KIND, ContentPart, DialogAnswer, FailureCode,
    PendingInteraction, PermissionMode, TurnOutcome, interaction_dialog,
};
use borril_runtime::{
    AgentEvent, CheckpointTarget, CommandInfo, CommandKind, CommandOutcome, CommandSource,
    ConfirmationRequired, FileChangeKind, GapChannel, MessageSource, RestorePlan, RestoreRequest,
    SkipReason,
};
use crossterm::event::{Event, EventStream, KeyEventKind};
use futures::StreamExt;
use futures::stream::BoxStream;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet, VecDeque};
use std::io::Write;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

const PROMPT: &str = "› ";
const EXCHANGES_ON_OPEN: usize = 3;
const FRAME: Duration = Duration::from_millis(16);
const SPINNER_FRAME: Duration = Duration::from_millis(120);
const SPINNER: &[&str] = &["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
const APPROVAL_DIFF_LINES: usize = 40;
const REPLAY_LINES: usize = 400;
const APPROVAL_ARG_LINES: usize = 12;
const CONTINUE_MESSAGE: &str = "Your previous turn stopped during a tool call and did not \
finish. The tool may or may not have run: check its effects before you run it again, then \
continue the task.";
#[derive(Clone, Copy)]
struct MenuText {
    description: &'static str,
    hint: Option<&'static str>,
}

#[derive(Clone, Copy)]
enum LocalAction {
    Exit,
    Help,
    Status,
    Expand,
    Reasoning,
    Plan,
    Clear,
    Connect,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum OutcomeAction {
    Export,
    HeadMove,
    Checkpoints,
    Model,
    Compact,
    Clear,
}

#[derive(Clone, Copy)]
struct CommandSpec {
    name: &'static str,
    menu: Option<MenuText>,
    added: bool,
    hidden: bool,
    read_only: bool,
    read_only_bare: bool,
    offline: bool,
    ui: bool,
    action: Option<LocalAction>,
    outcome: Option<OutcomeAction>,
    repeat: bool,
}

impl CommandSpec {
    const fn new(name: &'static str) -> Self {
        Self {
            name,
            menu: None,
            added: false,
            hidden: false,
            read_only: false,
            read_only_bare: false,
            offline: false,
            ui: false,
            action: None,
            outcome: None,
            repeat: false,
        }
    }

    const fn menu(mut self, description: &'static str, hint: Option<&'static str>) -> Self {
        self.menu = Some(MenuText { description, hint });
        self
    }

    const fn added(mut self) -> Self {
        self.added = true;
        self
    }

    const fn hidden(mut self) -> Self {
        self.hidden = true;
        self
    }

    const fn read_only(mut self) -> Self {
        self.read_only = true;
        self
    }

    const fn bare(mut self) -> Self {
        self.read_only_bare = true;
        self
    }

    const fn offline(mut self) -> Self {
        self.offline = true;
        self
    }

    const fn ui(mut self) -> Self {
        self.ui = true;
        self
    }

    const fn action(mut self, action: LocalAction) -> Self {
        self.action = Some(action);
        self
    }

    const fn outcome(mut self, outcome: OutcomeAction) -> Self {
        self.outcome = Some(outcome);
        self
    }

    const fn repeat(mut self) -> Self {
        self.repeat = true;
        self
    }
}

const COMMANDS: &[CommandSpec] = &[
    CommandSpec::new("plan")
        .menu(
            "Toggle plan mode: the agent reads and plans without changing anything",
            None,
        )
        .added()
        .ui()
        .action(LocalAction::Plan),
    CommandSpec::new("expand")
        .menu(
            "Show a tool call's full output; 1 is the latest (also Ctrl+O)",
            Some("[n]"),
        )
        .added()
        .ui()
        .read_only()
        .action(LocalAction::Expand),
    CommandSpec::new("connect")
        .menu(
            "Store a model provider's API key and use it; the key is asked for, never typed \
             after the command",
            None,
        )
        .added()
        .ui()
        .offline()
        .read_only()
        .action(LocalAction::Connect),
    CommandSpec::new("clear")
        .menu("Clear this agent's conversation and memory", None)
        .ui()
        .read_only()
        .action(LocalAction::Clear),
    CommandSpec::new("quit")
        .ui()
        .offline()
        .read_only()
        .action(LocalAction::Exit),
    CommandSpec::new("new").hidden(),
    CommandSpec::new("fork").hidden(),
    CommandSpec::new("sessions").hidden(),
    CommandSpec::new("resume").hidden(),
    CommandSpec::new("delete")
        .hidden()
        .outcome(OutcomeAction::Clear),
    CommandSpec::new("help")
        .offline()
        .read_only()
        .action(LocalAction::Help),
    CommandSpec::new("exit")
        .offline()
        .read_only()
        .action(LocalAction::Exit),
    CommandSpec::new("status")
        .read_only()
        .action(LocalAction::Status),
    CommandSpec::new("reasoning")
        .read_only()
        .action(LocalAction::Reasoning),
    CommandSpec::new("model")
        .read_only()
        .bare()
        .outcome(OutcomeAction::Model)
        .repeat(),
    CommandSpec::new("effort").outcome(OutcomeAction::Model),
    CommandSpec::new("export")
        .read_only()
        .outcome(OutcomeAction::Export),
    CommandSpec::new("undo").outcome(OutcomeAction::HeadMove),
    CommandSpec::new("redo").outcome(OutcomeAction::HeadMove),
    CommandSpec::new("checkpoints")
        .read_only()
        .outcome(OutcomeAction::Checkpoints),
    CommandSpec::new("compact").outcome(OutcomeAction::Compact),
];

fn command_spec(name: &str) -> Option<&'static CommandSpec> {
    COMMANDS.iter().find(|spec| spec.name == name)
}

/// The names of the commands this interface adds to an agent's own, which custom commands
/// may not take.
pub fn ui_command_names() -> Vec<String> {
    COMMANDS
        .iter()
        .filter(|spec| spec.ui)
        .map(|spec| spec.name.to_string())
        .collect()
}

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
    /// How to write to the terminal: redrawn in place, or appended as plain text.
    pub output: Output,
    /// The colours.
    pub theme: Theme,
    /// What the interface is attached to, for the banner, such as `agent.py`.
    pub label: String,
    /// Lines the banner shows under the header when this terminal runs the agent, such as
    /// whether commands are sandboxed. An attached terminal says the owner decides instead.
    pub notices: Vec<String>,
    /// Shows the conversation's permission mode in the banner, as it is stored, so a plan
    /// mode set earlier shows too; the name given is used when the mode is the one paired with
    /// it and this terminal runs the agent, such as `accept-edits` for `ask`.
    pub mode_name: Option<(PermissionMode, String)>,
    /// A question to ask once the agent is ready, when this terminal runs it.
    pub trust: Option<TrustPrompt>,
}

/// Asks whether to trust something the project brought, such as its hooks, through the
/// dialog every other question uses.
#[derive(Clone)]
pub struct TrustPrompt {
    /// What is asked: a title, the commands in the body and one question.
    pub dialog: borril_kernel::Dialog,
    /// The option that trusts.
    pub confirm_option: String,
    /// Set once the user trusts it; the prompt is not shown while it is set.
    pub trusted: Arc<std::sync::atomic::AtomicBool>,
    /// Records the answer, `true` to trust, or returns why it couldn't.
    pub on_answer: Arc<dyn Fn(bool) -> Result<(), String> + Send + Sync>,
}

impl std::fmt::Debug for TrustPrompt {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TrustPrompt")
            .field("dialog", &self.dialog)
            .finish_non_exhaustive()
    }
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

/// Asks `[y]es / [n]o / [a]lways / [e]xplain` in the terminal, showing the call's key
/// argument and, for an edit, its diff.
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

fn indent(lines: Vec<Line>, by: &str) -> Vec<Line> {
    lines
        .into_iter()
        .map(|line| {
            let mut spans = vec![Span::new(by, Style::default())];
            spans.extend(line.spans());
            Line::styled(spans)
        })
        .collect()
}

/// The change a call's arguments describe, as a unified diff: a string replacement, a list
/// of them, or a whole file's new content, whatever the tool is called.
pub fn args_diff(args: &Value) -> Option<String> {
    let pair = |v: &Value| {
        let made = diff::unified(
            v.get("old_string")?.as_str()?,
            v.get("new_string")?.as_str()?,
        );
        Some(
            made.lines()
                .filter(|l| !l.starts_with("@@"))
                .map(|l| format!("{l}\n"))
                .collect::<String>(),
        )
    };
    if let Some(d) = pair(args) {
        return Some(d);
    }
    if let Some(edits) = args.get("edits").and_then(Value::as_array) {
        let all: Vec<String> = edits.iter().filter_map(pair).collect();
        if !all.is_empty() {
            return Some(all.join(""));
        }
    }
    let content = args
        .get("content")
        .or_else(|| args.get("text"))
        .and_then(Value::as_str)?;
    args.get("path").or_else(|| args.get("file_path"))?;
    Some(content.lines().map(|l| format!("+{l}\n")).collect())
}

/// Describes a pending approval: the question, the tool with its key argument, and the
/// change for an edit or the arguments otherwise. A plan is rendered as Markdown.
pub fn approval_lines(interaction: &PendingInteraction) -> Vec<Line> {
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
        lines.extend(indent(Markdown::render(plan, None), "  "));
        return lines;
    }
    let Some(name) = tool_name(interaction) else {
        return lines;
    };
    let args = interaction
        .payload
        .get("args")
        .cloned()
        .unwrap_or(Value::Null);
    let mut header = vec![
        Span::new("  ⏺ ", Style::hue(Hue::Warn)),
        Span::new(clean_line(&name), Style::hue(Hue::Tool).bold()),
    ];
    if let Some(key) = key_arg(&args) {
        header.push(Span::new(format!(" {key}"), Style::default()));
    }
    lines.push(Line::styled(header));
    if let Some(change) = args_diff(&args) {
        lines.extend(indent(diff::render(&change, APPROVAL_DIFF_LINES), "    "));
        return lines;
    }
    let pretty = serde_json::to_string_pretty(&args).unwrap_or_default();
    let all: Vec<String> = clean(&pretty).lines().map(str::to_string).collect();
    for line in all.iter().take(APPROVAL_ARG_LINES) {
        lines.push(Line::new(format!("    {line}"), Tone::Dim));
    }
    if all.len() > APPROVAL_ARG_LINES {
        lines.push(Line::new(
            format!(
                "    … {} more lines · e shows them",
                all.len() - APPROVAL_ARG_LINES
            ),
            Tone::Dim,
        ));
    }
    lines
}

impl TerminalApprover {
    fn describe(&self, interaction: &PendingInteraction) -> Vec<Line> {
        approval_lines(interaction)
    }

    fn prompt(&self, interaction: &PendingInteraction) -> String {
        if is_plan_approval(interaction) {
            return "approve the plan and leave plan mode? [y]es / [n]o [feedback] › ".to_string();
        }
        "approve? [y]es / [n]o [reason] / [a]lways / [e]xplain › ".to_string()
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
            _ => Err("answer y, n (optionally with a reason), a or e".to_string()),
        }
    }
}

fn approval_decision(answers: &[DialogAnswer]) -> Decision {
    let answer = answers.first();
    let text = answer
        .and_then(|a| a.text.as_deref())
        .map(str::trim)
        .filter(|t| !t.is_empty());
    match answer.and_then(|a| a.selected.first()).map(String::as_str) {
        Some(APPROVE_OPTION) => Decision::Approve,
        Some(ALWAYS_OPTION) => Decision::ApproveAlways,
        _ => Decision::Reject(text.unwrap_or("denied by user").to_string()),
    }
}

fn before_answer(before: &DialogView, after: &DialogView) -> Option<DialogAnswer> {
    after.answered().get(before.answered().len()).cloned()
}

enum Job {
    Submit(Link, String),
    Send(Link, String, Vec<ContentPart>),
    AfterTurn(Link, String),
    Invoke(Link, String, Value),
    Resume(Link, PendingInteraction, Decision),
    Answer(Link, PendingInteraction, Vec<DialogAnswer>),
    Explain(Link, PendingInteraction),
    PlanRestore(Link, CheckpointTarget),
    Restore(Link, RestorePlan),
}

enum Done {
    Turn(String),
    Command(CommandOutcome),
    Confirm(Option<(String, Value)>, ConfirmationRequired),
    Answered,
    Explained(Option<String>),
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

fn submitted(
    result: Result<Submitted, String>,
    repeat: Option<(String, Value)>,
) -> Result<Done, String> {
    result.map(|input| match input {
        Submitted::Turn(turn_id) => Done::Turn(turn_id),
        Submitted::Command(outcome) => Done::Command(outcome),
        Submitted::Confirm(required) => Done::Confirm(repeat, required),
    })
}

/// The command a typed line runs, as it is repeated once the person confirms it.
fn repeat_of(line: &str) -> Option<(String, Value)> {
    let command = line.trim().strip_prefix('/')?;
    let (name, rest) = command.split_once(' ').unwrap_or((command, ""));
    let spec = command_spec(name)?;
    spec.repeat
        .then(|| (name.to_string(), json!({ "model": rest.trim() })))
}

async fn run_job(job: Job) -> Done {
    let result: Result<Done, String> = match job {
        Job::Submit(link, text) => submitted(link.submit(&text).await, repeat_of(&text)),
        Job::Send(link, text, attachments) => link.send(&text, attachments).await.map(Done::Turn),
        Job::AfterTurn(link, text) => {
            wait_until_settled(&link).await;
            submitted(link.submit(&text).await, repeat_of(&text))
        }
        Job::Invoke(link, name, args) => {
            let repeat = Some((name.clone(), args.clone()));
            submitted(link.invoke_command(&name, args).await, repeat)
        }
        Job::Resume(link, interaction, decision) => link
            .answer(&interaction, decision)
            .await
            .map(|()| Done::Answered),
        Job::Answer(link, interaction, answers) => link
            .answer_dialog(&interaction, answers)
            .await
            .map(|()| Done::Answered),
        Job::Explain(link, interaction) => Ok(Done::Explained(
            link.suggested_rule(&interaction)
                .await
                .map(|r| r.to_string()),
        )),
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
    Approve(PendingInteraction, Option<DialogView>),
    Confirm {
        name: String,
        args: Value,
        confirm_option: String,
        view: DialogView,
    },
    ConfirmDelete,
    ConfirmRestore(RestorePlan),
    Trust(TrustPrompt, DialogView),
    Recover,
}

struct Ui<W: Write> {
    backend: Option<Backend>,
    screen: Screen<W>,
    editor: Editor,
    opts: UiOptions,
    template_id: Option<String>,
    who: Option<Who>,
    session: Option<Link>,
    commands: Vec<CommandInfo>,
    pending: VecDeque<Action>,
    mode: Mode,
    events: Option<BoxStream<'static, AgentEvent>>,
    order: VecDeque<String>,
    finished: HashSet<String>,
    transcript: Transcript,
    streamed: HashSet<String>,
    waiting: HashMap<String, String>,
    activity: String,
    busy_since: Option<Instant>,
    meter: Meter,
    status: Bar,
    plan: bool,
    jobs: mpsc::UnboundedSender<Job>,
    files: mpsc::UnboundedSender<Vec<String>>,
    listing_files: bool,
    last_interrupt: Option<Instant>,
    exit: bool,
    connect_requested: bool,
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

fn ui_command(spec: &CommandSpec) -> Option<CommandInfo> {
    let menu = spec.menu?;
    Some(CommandInfo {
        name: spec.name.into(),
        description: menu.description.into(),
        kind: CommandKind::Ui,
        source: CommandSource::Builtin,
        plugin: None,
        args_schema: json!({ "type": "object", "properties": {} }),
        arg_hint: menu.hint.map(str::to_string),
    })
}

impl<W: Write> Ui<W> {
    fn print(&mut self, lines: Vec<Line>) {
        self.screen.print(&lines);
    }

    fn say(&mut self, text: impl Into<String>, tone: Tone) {
        self.print(vec![Line::new(clean_line(&text.into()), tone)]);
    }

    fn busy(&self) -> bool {
        !self.order.is_empty()
    }

    fn prompt(&self) -> String {
        match &self.mode {
            Mode::Normal if self.plan => format!("plan {PROMPT}"),
            Mode::Normal => PROMPT.to_string(),
            Mode::Approve(interaction, Some(view)) if interaction.kind == ASK_USER_KIND => {
                view.prompt().replace(" › ", " · Esc declines › ")
            }
            Mode::Approve(interaction, _) => TerminalApprover.prompt(interaction),
            Mode::Confirm { view, .. } | Mode::Trust(_, view) => view.prompt(),
            Mode::ConfirmDelete => format!(
                "clear this agent's conversation and memory for {}? [y/N] › ",
                clean_line(&self.user())
            ),
            Mode::ConfirmRestore(plan) => restore_prompt(plan),
            Mode::Recover => {
                "continue the interrupted turn? [c]ontinue / [d]ismiss, or type a message › "
                    .to_string()
            }
        }
    }

    fn busy_line(&self) -> Line {
        let elapsed = self.busy_since.map_or(0, |t| t.elapsed().as_secs());
        let frame = self.busy_since.map_or(0, |t| {
            (t.elapsed().as_millis() / SPINNER_FRAME.as_millis()) as usize
        });
        let queued = self.order.len().saturating_sub(1);
        let mut hints = format!(
            " · {} · esc interrupts · enter steers · alt+enter queues",
            crate::status::duration(elapsed)
        );
        if queued > 0 {
            hints.push_str(&format!(" · {queued} queued"));
        }
        Line::styled(vec![
            Span::new(
                format!("{} ", SPINNER[frame % SPINNER.len()]),
                Style::hue(Hue::Accent),
            ),
            Span::new(self.activity.clone(), Style::hue(Hue::Accent)),
            Span::new(hints, Style::hue(Hue::Muted).dim()),
        ])
    }

    fn refresh(&mut self) {
        let mut above = Vec::new();
        if self.session.is_none() {
            above.push(Line::new(
                format!("● loading {}…", self.opts.label),
                Tone::Dim,
            ));
        } else {
            above.extend(self.transcript.live());
            if self.busy() {
                above.push(self.busy_line());
            }
        }
        if self.opts.output != Output::Plain
            && let Some(view) = self.dialog_view()
        {
            above.extend(view.question_lines(true));
        }
        let mut below = Vec::new();
        if let Some(menu) = self.editor.menu() {
            for (i, item) in menu.items.iter().enumerate() {
                let text = match menu.kind {
                    MenuKind::Command => format!(
                        "{} /{:<14} {:<16} {}",
                        if i == menu.selected { "▸" } else { " " },
                        item.name,
                        item.hint.as_deref().unwrap_or(""),
                        item.description
                    ),
                    MenuKind::File => format!(
                        "{} @{}",
                        if i == menu.selected { "▸" } else { " " },
                        clean_line(&item.name)
                    ),
                };
                below.push(Line::new(
                    truncate(&text, self.screen.cols().saturating_sub(1).max(20)),
                    if i == menu.selected {
                        Tone::Prompt
                    } else {
                        Tone::Dim
                    },
                ));
            }
        }
        if self.session.is_some() && self.opts.output != Output::Plain {
            let mut status = self.status.clone();
            status.read_only = !self.writable();
            if self.busy() {
                status.turn_usd = Some(self.meter.turn_cost_usd);
                status.context = self.meter.context.or(status.context);
            }
            below.push(bar(&status, self.screen.cols().saturating_sub(1)));
        }
        self.screen.set_live(Live {
            above,
            prompt: self.prompt(),
            input: self.editor.text(),
            cursor: self.editor.cursor(),
            below,
        });
    }

    fn flush_text(&mut self) {
        let lines = self.transcript.flush();
        self.print(lines);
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
        let clear = commands.iter().find(|c| c.name == "delete").and_then(|c| {
            let spec = command_spec("clear")?;
            let menu = spec.menu?;
            Some(CommandInfo {
                name: spec.name.into(),
                description: menu.description.into(),
                kind: CommandKind::Ui,
                args_schema: json!({ "type": "object", "properties": {} }),
                arg_hint: None,
                ..c.clone()
            })
        });
        let local: Vec<CommandInfo> = COMMANDS
            .iter()
            .filter(|spec| spec.added)
            .filter_map(ui_command)
            .collect();
        let commands: Vec<CommandInfo> = commands
            .into_iter()
            .filter(|c| !command_spec(&c.name).is_some_and(|spec| spec.hidden))
            .chain(clear)
            .chain(local)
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

    fn show_recovery(&mut self) {
        if matches!(self.mode, Mode::Recover) {
            return;
        }
        self.say(
            "⚠ the last turn stopped during a tool call and needs recovery: the tool may have \
             run, and Borril never runs it twice",
            Tone::Notice,
        );
        if self.writable() && matches!(self.mode, Mode::Normal) {
            self.mode = Mode::Recover;
        }
    }

    async fn replay(&mut self, session: &Link, after: Option<u64>, turn_running: bool) {
        let entries = history::read_all(0, |after, limit| {
            let session = session.clone();
            async move { session.entries(after, limit).await }
        })
        .await
        .unwrap_or_default();
        let messages = history::messages(&entries);
        let recent = history::last_exchanges(&messages, EXCHANGES_ON_OPEN);
        let from = match after {
            Some(seq) => seq,
            None => recent.first().map_or(u64::MAX, |m| m.seq),
        };
        if after.is_none() && recent.len() < messages.len() {
            self.say("┄ earlier messages not shown ┄", Tone::Dim);
        }
        let shown: Vec<_> = entries.into_iter().filter(|e| e.seq >= from).collect();
        let mut lines = self.transcript.replay(&shown, turn_running);
        if lines.len() > REPLAY_LINES {
            lines.drain(..lines.len() - REPLAY_LINES);
            self.say("┄ earlier lines not shown ┄", Tone::Dim);
        }
        self.print(lines);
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
        let mode = session.permission_mode().await.ok();
        self.plan = mode == Some(PermissionMode::Plan);
        self.status.mode = mode;
        let Ok(Some(info)) = session.inspect().await else {
            return;
        };
        self.take_status(&info);
        let running = info.active_turn.is_some() && info.suspended_interaction.is_none();
        if let Some(turn) = &info.active_turn
            && running
        {
            self.track(turn.turn_id.clone());
            self.activity = "working".into();
        }
        if info.compaction_summary.is_some() || info.checkpoint_seq > 0 {
            self.say("┄ earlier conversation summarized ┄", Tone::Dim);
        }
        let open = running || info.suspended_interaction.is_some();
        self.replay(&session, None, open).await;
        if let Some(interaction) = info.suspended_interaction {
            self.say("this agent is waiting for an answer:", Tone::Notice);
            self.await_answer(interaction);
        } else if !running
            && let Ok(Some((_, TurnOutcome::Failed { code, .. }))) = session.last_outcome().await
            && code == FailureCode::RecoveryRequired
        {
            self.show_recovery();
        }
    }

    fn mark_waiting(&mut self, interaction: &PendingInteraction) -> Vec<Line> {
        match (
            interaction.payload.get("call_id").and_then(Value::as_str),
            tool_name(interaction),
        ) {
            (Some(call_id), Some(name)) => {
                self.waiting
                    .insert(interaction.interaction_id.clone(), call_id.to_string());
                self.transcript.tool_waiting(
                    call_id,
                    &name,
                    interaction.payload.get("args").unwrap_or(&Value::Null),
                )
            }
            _ => self.transcript.flush(),
        }
    }

    fn await_answer(&mut self, interaction: PendingInteraction) {
        let lines = self.mark_waiting(&interaction);
        self.print(lines);
        let view = interaction_dialog(&interaction).map(DialogView::new);
        let lines = match &view {
            Some(view) if interaction.kind == ASK_USER_KIND => view.header(),
            _ => TerminalApprover.describe(&interaction),
        };
        self.print(lines);
        if let Some(view) = &view
            && self.opts.output == Output::Plain
        {
            let lines = view.question_lines(false);
            self.print(lines);
        }
        if self.writable() {
            self.mode = Mode::Approve(interaction, view);
        }
    }

    /// Declines the question the model asked, telling it why when `reason` says.
    fn decline_question(&mut self, reason: Option<&str>) {
        let Mode::Approve(interaction, _) = std::mem::replace(&mut self.mode, Mode::Normal) else {
            return;
        };
        let reason = reason
            .filter(|r| !r.is_empty())
            .unwrap_or("declined by user")
            .to_string();
        self.say(format!("  ✗ declined: {}", clean_line(&reason)), Tone::Dim);
        if let Some(session) = self.session.clone() {
            self.queue_job(Job::Resume(session, interaction, Decision::Reject(reason)));
        }
    }

    fn dialog_view(&self) -> Option<&DialogView> {
        match &self.mode {
            Mode::Approve(_, view) => view.as_ref(),
            Mode::Confirm { view, .. } | Mode::Trust(_, view) => Some(view),
            _ => None,
        }
    }

    /// Takes the arrow keys, space and an empty Enter while a dialog waits and the input is
    /// empty, so the highlight moves instead of the history. An approval takes an empty Enter
    /// only once the highlight has moved, so Enter alone never approves a call.
    fn dialog_key(&mut self, key: crossterm::event::KeyEvent) -> Option<Action> {
        use crossterm::event::KeyCode;
        if self.opts.output == Output::Plain || !self.editor.text().is_empty() {
            return None;
        }
        let (view, approval) = match &mut self.mode {
            Mode::Approve(interaction, Some(view)) => (view, interaction.kind != ASK_USER_KIND),
            Mode::Confirm { view, .. } | Mode::Trust(_, view) => (view, false),
            _ => return None,
        };
        match key.code {
            KeyCode::Up | KeyCode::Down => {
                view.move_cursor(key.code == KeyCode::Down);
                Some(Action::None)
            }
            KeyCode::Char(' ') => {
                view.toggle();
                Some(Action::None)
            }
            KeyCode::Enter if approval && !view.moved() => None,
            KeyCode::Enter => Some(Action::Submit(String::new())),
            _ => None,
        }
    }

    /// Answers the waiting dialog with a typed line, or the highlight when it is empty.
    /// Returns the answers once every question is answered.
    fn answer_line(&mut self, line: &str) -> Option<Vec<DialogAnswer>> {
        let plain = self.opts.output == Output::Plain;
        let view = match &mut self.mode {
            Mode::Approve(_, Some(view)) => view,
            Mode::Confirm { view, .. } | Mode::Trust(_, view) => view,
            _ => return None,
        };
        let before = view.clone();
        match view.submit(line) {
            Ok(Step::Next) => {
                let mut lines = Vec::new();
                if let Some(last) = before_answer(&before, view) {
                    lines.push(before.answered_line(&last));
                }
                if plain {
                    lines.extend(view.question_lines(false));
                }
                self.print(lines);
                None
            }
            Ok(Step::Done(answers)) => {
                if let Some(last) = answers.last() {
                    let line = before.answered_line(last);
                    self.print(vec![line]);
                }
                Some(answers)
            }
            Err(hint) => {
                self.say(hint, Tone::Notice);
                None
            }
        }
    }

    async fn on_ready(&mut self, ready: Ready) {
        self.backend = Some(ready.backend.clone());
        self.template_id = Some(ready.template_id.clone());
        self.reload_commands().await;
        let who = ready.who;
        let attached = ready.backend.remote().is_some();
        self.status.reach = if attached {
            Reach::Attached
        } else {
            Reach::Owner
        };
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
        if attached && !self.opts.notices.is_empty() {
            self.say(
                "the process that owns this agent decides its tools and whether bash is \
                 sandboxed; its terminal shows how",
                Tone::Dim,
            );
        } else {
            for line in self.opts.notices.clone() {
                let tone = if line.starts_with('⚠') {
                    Tone::Notice
                } else {
                    Tone::Dim
                };
                self.say(line, tone);
            }
        }
        if let Some((paired, name)) = self.opts.mode_name.clone() {
            let stored = ready
                .backend
                .session(&ready.template_id, who.user.clone())
                .permission_mode()
                .await
                .ok();
            let shown = match stored {
                Some(mode) if mode == paired && !attached => name,
                Some(mode) => mode_name(mode).to_string(),
                None => name,
            };
            self.say(format!("mode {shown}"), Tone::Dim);
        }
        self.say(
            "/help lists commands · @ attaches a file · Ctrl-G opens $EDITOR · Ctrl-D exits",
            Tone::Dim,
        );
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
        if let Some(prompt) = self.opts.trust.take()
            && !prompt.trusted.load(std::sync::atomic::Ordering::SeqCst)
        {
            if attached || !matches!(self.mode, Mode::Normal) {
                self.say(
                    "⚠ this project's hooks are not trusted yet and are skipped; you'll be \
                     asked about them when this terminal runs the agent with nothing waiting",
                    Tone::Notice,
                );
            } else {
                self.show_trust(prompt);
            }
        }
        while let Some(action) = self.pending.pop_front() {
            self.on_action(action).await;
        }
    }

    fn show_trust(&mut self, prompt: TrustPrompt) {
        let view = DialogView::new(prompt.dialog.clone());
        let mut lines = view.header();
        if self.opts.output == Output::Plain {
            lines.extend(view.question_lines(false));
        }
        self.print(lines);
        self.mode = Mode::Trust(prompt, view);
    }

    fn command_kind(&self, name: &str) -> Option<CommandKind> {
        self.commands
            .iter()
            .find(|c| c.name == name)
            .map(|c| c.kind)
    }

    fn take_status(&mut self, info: &borril_runtime::InstanceInspection) {
        self.status.model = info.model.clone();
        if self.plan {
            self.status.mode = Some(PermissionMode::Plan);
        }
        if info.context.is_some() {
            self.status.context = info.context;
        }
        self.status.total_usd = info.usage_summary.total_cost_usd;
        self.status.turn_usd = info.last_turn_usage.as_ref().map(|u| u.total_cost_usd);
        self.status.subagents = info.active_subagents;
    }

    async fn show_status(&mut self) {
        let Some(session) = &self.session else {
            return;
        };
        match session.inspect().await {
            Ok(Some(info)) => {
                self.take_status(&info);
                let mut status = Status::from(&info);
                status.plan = self.plan;
                let line = status_line(&status, borril_runtime::time::now_epoch_ms());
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
        for keys in [
            "keys: Enter sends · Shift+Enter, Ctrl+J or a trailing \\ adds a line · Alt+Enter adds \
             a line, or queues while the agent works",
            "      while the agent works Enter steers it, and Alt+Enter, Tab or a leading >> \
             queue the message for after the turn · Esc interrupts",
            "      @path attaches a file or image · Ctrl+G edits in $EDITOR · Ctrl+O expands the \
             latest tool output · ↑/↓ history",
        ] {
            lines.push(Line::new(keys, Tone::Dim));
        }
        self.print(lines);
    }

    fn expand(&mut self, back: usize) {
        match self.transcript.expand(back) {
            Some(lines) => self.print(lines),
            None => self.say("no tool output to expand", Tone::Dim),
        }
    }

    async fn local_command(&mut self, name: &str, rest: &str) -> bool {
        let Some(action) = command_spec(name).and_then(|spec| spec.action) else {
            return false;
        };
        match action {
            LocalAction::Exit => self.exit = true,
            LocalAction::Help => self.help(),
            LocalAction::Status => self.show_status().await,
            LocalAction::Expand => self.expand(rest.trim().parse().unwrap_or(1)),
            LocalAction::Reasoning => {
                self.opts.reasoning = !self.opts.reasoning;
                let state = if self.opts.reasoning {
                    "shown"
                } else {
                    "hidden"
                };
                self.say(format!("reasoning {state}"), Tone::Dim);
            }
            LocalAction::Plan if self.writable() => self.toggle_plan().await,
            LocalAction::Plan => {
                let refusal = self.refusal();
                self.say(refusal, Tone::Notice);
            }
            LocalAction::Clear if self.writable() => self.mode = Mode::ConfirmDelete,
            LocalAction::Clear => {
                let refusal = self.refusal();
                self.say(refusal, Tone::Notice);
            }
            LocalAction::Connect if !rest.trim().is_empty() => self.say(
                "✗ /connect takes no arguments: it asks for the key without showing it, so the \
                 key stays out of the input history, the transcript and /export",
                Tone::Error,
            ),
            LocalAction::Connect => match &self.backend {
                Some(Backend::Local(_)) => self.connect_requested = true,
                Some(Backend::Remote(_)) => self.say(
                    "/connect works only in the terminal that runs the agent: this one is \
                     attached to another process, and a key never crosses the attach socket. \
                     Run /connect there, or `borril connect PROVIDER` and restart it",
                    Tone::Notice,
                ),
                None => self.say("/connect is available once the agent is ready", Tone::Dim),
            },
        }
        true
    }

    async fn connected(&mut self, connected: crate::connect::Connected) {
        let Some(Backend::Local(runtime)) = self.backend.clone() else {
            return;
        };
        if let Err(e) = crate::connect::apply(&runtime, &connected).await {
            self.say(format!("✗ {}", clean_line(&e)), Tone::Error);
            return;
        }
        self.say(
            format!("connected {}", clean_line(&connected.provider)),
            Tone::Dim,
        );
        let registered: Vec<String> = runtime
            .list_providers()
            .await
            .into_iter()
            .map(|p| p.id)
            .collect();
        let current = self.status.model.as_ref().map(|m| m.provider.clone());
        if current.as_ref().is_some_and(|p| registered.contains(p)) {
            return;
        }
        match crate::connect::model_for(runtime.catalog(), &connected.provider) {
            Some(model) => {
                if let Some(session) = self.session.clone() {
                    self.say(format!("switching to {}", clean_line(&model)), Tone::Dim);
                    self.queue_job(Job::Submit(session, format!("/model {model}")));
                }
            }
            None => self.say(
                format!(
                    "{} lists no models; choose one with /model {}/MODEL",
                    clean_line(&connected.provider),
                    clean_line(&connected.provider)
                ),
                Tone::Dim,
            ),
        }
    }

    fn set_plan(&mut self, plan: bool) {
        self.plan = plan;
        self.status.mode = if plan {
            Some(PermissionMode::Plan)
        } else {
            self.status.mode.filter(|m| *m != PermissionMode::Plan)
        };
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
                self.set_plan(!self.plan);
                if !self.plan {
                    self.status.mode = session.permission_mode().await.ok();
                }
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

    fn echo(&mut self, text: &str, names: &[String]) {
        self.print(user_lines(text, names, None));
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
            let spec = command_spec(name);
            if spec.is_some_and(|spec| spec.hidden) {
                self.say(
                    format!(
                        "/{name} is not available here: each agent keeps one conversation \
                         per user; /clear empties it"
                    ),
                    Tone::Notice,
                );
                return;
            }
            let reads_only = spec.is_some_and(|spec| {
                spec.read_only && !(spec.read_only_bare && !rest.trim().is_empty())
            });
            if !self.writable() && !reads_only {
                let refusal = self.refusal();
                self.say(refusal, Tone::Notice);
                return;
            }
            let local = self.command_kind(name) == Some(CommandKind::Ui)
                || (self.commands.is_empty() && spec.is_some_and(|spec| spec.offline));
            if local && self.local_command(name, rest).await {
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
        let cwd = std::env::current_dir().unwrap_or_default();
        let mentions = mention::collect(&line, &cwd);
        for problem in &mentions.problems {
            self.say(format!("⚠ {problem}"), Tone::Notice);
        }
        let attaching = !mentions.attachments.is_empty();
        if self.busy() && !queue && !attaching {
            match session.steer(line.clone()).await {
                Ok(true) => self.say(format!("↳ {}", clean_line(&line)), Tone::Dim),
                Ok(false) => self.say(
                    "the turn can't take that now; press ↑ and send it with Alt+Enter to queue it",
                    Tone::Notice,
                ),
                Err(e) => self.say(format!("steer: {e}"), Tone::Error),
            }
            return;
        }
        if self.busy() && !queue {
            self.say(
                "attachments can't join a running turn; queued for after it",
                Tone::Dim,
            );
        }
        self.echo(&line, &mentions.names);
        if attaching {
            self.queue_job(Job::Send(session, line, mentions.attachments));
        } else {
            self.queue_job(Job::Submit(session, line));
        }
    }

    fn interrupt_turn(&mut self) -> bool {
        if !self.busy() {
            return false;
        }
        if let Some(session) = self.session.clone() {
            tokio::spawn(async move { session.cancel().await });
        }
        self.say("cancelling…", Tone::Dim);
        true
    }

    async fn on_action(&mut self, action: Action) {
        match action {
            Action::None | Action::ExternalEditor => {}
            Action::ClearScreen => {
                let _ = self.screen.clear();
            }
            Action::Exit => self.exit = true,
            Action::Expand => self.expand(1),
            Action::Escape if matches!(&self.mode, Mode::Approve(i, _) if i.kind == ASK_USER_KIND) =>
            {
                self.decline_question(None);
            }
            Action::Escape => {
                self.interrupt_turn();
            }
            Action::Interrupt if self.interrupt_turn() => {}
            Action::Interrupt => {
                if !self.editor.text().is_empty() {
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
            Action::Submit(line) | Action::Queue(line) if matches!(self.mode, Mode::Recover) => {
                self.mode = Mode::Normal;
                match line.trim().to_lowercase().as_str() {
                    "c" | "continue" => {
                        if let Some(session) = self.session.clone() {
                            self.echo("continue", &[]);
                            self.queue_job(Job::Send(
                                session,
                                CONTINUE_MESSAGE.to_string(),
                                Vec::new(),
                            ));
                        }
                    }
                    "d" | "dismiss" | "" => self.say("left the turn as it ended", Tone::Dim),
                    _ => self.submit(line, false).await,
                }
            }
            Action::Submit(line) | Action::Queue(line) if matches!(self.mode, Mode::Trust(..)) => {
                let Some(answers) = self.answer_line(&line) else {
                    return;
                };
                let Mode::Trust(prompt, _) = std::mem::replace(&mut self.mode, Mode::Normal) else {
                    return;
                };
                let trust = answers.first().and_then(|a| a.selected.first())
                    == Some(&prompt.confirm_option);
                match (prompt.on_answer)(trust) {
                    Ok(()) if trust => {
                        self.say("the project's hooks are trusted and run", Tone::Dim)
                    }
                    Ok(()) => self.say(
                        "the project's hooks are skipped until they change",
                        Tone::Dim,
                    ),
                    Err(e) => self.say(format!("✗ {}", clean_line(&e)), Tone::Error),
                }
            }
            Action::Submit(line) | Action::Queue(line)
                if matches!(self.mode, Mode::Confirm { .. }) =>
            {
                let Some(answers) = self.answer_line(&line) else {
                    return;
                };
                let Mode::Confirm {
                    name,
                    mut args,
                    confirm_option,
                    view,
                } = std::mem::replace(&mut self.mode, Mode::Normal)
                else {
                    return;
                };
                let option = answers
                    .first()
                    .and_then(|a| a.selected.first())
                    .cloned()
                    .unwrap_or_default();
                if option != confirm_option {
                    self.say(format!("/{name} cancelled"), Tone::Dim);
                    return;
                }
                args["confirm"] = json!({ "dialog_id": view.dialog().id, "option": option });
                if let Some(session) = self.session.clone() {
                    self.activity = format!("running /{name}");
                    self.queue_job(Job::Invoke(session, name, args));
                }
            }
            Action::Submit(line) if matches!(&self.mode, Mode::Approve(i, Some(_)) if i.kind == ASK_USER_KIND) =>
            {
                if let Some(reason) = line.trim().strip_prefix("/decline") {
                    self.decline_question(Some(reason.trim()));
                    return;
                }
                let Some(answers) = self.answer_line(&line) else {
                    return;
                };
                let Mode::Approve(interaction, _) = std::mem::replace(&mut self.mode, Mode::Normal)
                else {
                    return;
                };
                if let Some(session) = self.session.clone() {
                    self.queue_job(Job::Answer(session, interaction, answers));
                }
            }
            Action::Submit(line) if matches!(self.mode, Mode::Approve(..)) => {
                let Mode::Approve(interaction, view) = &self.mode else {
                    return;
                };
                let interaction = interaction.clone();
                if !is_plan_approval(&interaction)
                    && matches!(line.trim().to_lowercase().as_str(), "e" | "explain")
                {
                    let args = interaction
                        .payload
                        .get("args")
                        .cloned()
                        .unwrap_or(Value::Null);
                    let pretty = serde_json::to_string_pretty(&args).unwrap_or_default();
                    let mut lines = vec![Line::new("  the call's full arguments:", Tone::Dim)];
                    lines.extend(
                        clean(&pretty)
                            .lines()
                            .map(|l| Line::new(format!("    {l}"), Tone::Dim)),
                    );
                    self.print(lines);
                    if let Some(session) = self.session.clone() {
                        self.queue_job(Job::Explain(session, interaction));
                    }
                    return;
                }
                let by_choice = view.is_some()
                    && (line.trim().is_empty()
                        || line
                            .split(|c: char| c == ',' || c.is_whitespace())
                            .filter(|t| !t.is_empty())
                            .all(|t| t.parse::<usize>().is_ok()));
                let decision = if by_choice {
                    match self.answer_line(&line) {
                        Some(answers) => Ok(approval_decision(&answers)),
                        None => return,
                    }
                } else {
                    TerminalApprover.decide(&interaction, &line)
                };
                match decision {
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
            self.busy_since = Some(Instant::now());
        }
        self.order.push_back(turn_id);
        self.editor.set_busy(true);
    }

    fn settle(&mut self, turn_id: &str) {
        self.order.retain(|t| t != turn_id);
        if !self.order.is_empty() {
            self.activity = "thinking".into();
        } else {
            self.busy_since = None;
            self.editor.set_busy(false);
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
        self.settle("");
        let running =
            info.is_some_and(|i| i.active_turn.is_some() && i.suspended_interaction.is_none());
        if let Some(turn) = info.and_then(|i| i.active_turn.as_ref())
            && running
        {
            self.track(turn.turn_id.clone());
        }
        self.transcript.reset();
        self.say("┄ reloaded the last exchange from history ┄", Tone::Dim);
        let entries = history::read_all(0, |after, limit| {
            let session = session.clone();
            async move { session.entries(after, limit).await }
        })
        .await
        .unwrap_or_default();
        let messages = history::messages(&entries);
        let from = history::last_exchanges(&messages, 1).first().map(|m| m.seq);
        let suspended = info.and_then(|i| i.suspended_interaction.clone());
        self.replay(&session, from, running || suspended.is_some())
            .await;
        match suspended {
            Some(interaction) => {
                let lines = self.mark_waiting(&interaction);
                self.print(lines);
                if self.writable() {
                    let view = interaction_dialog(&interaction).map(DialogView::new);
                    self.mode = Mode::Approve(interaction, view);
                }
            }
            None if matches!(self.mode, Mode::Approve(..)) => self.mode = Mode::Normal,
            None => {}
        }
    }

    fn own_label(&self) -> Option<&str> {
        self.session.as_ref().map(Link::label)
    }

    fn show_head_move(&mut self, verb: &str, report: &borril_kernel::HeadMoveReport) {
        let report = serde_json::to_value(report).unwrap_or_default();
        for (text, warning) in head_move_lines(verb, &report) {
            self.say(text, if warning { Tone::Notice } else { Tone::Dim });
        }
    }

    async fn render(&mut self, event: AgentEvent) {
        match event {
            AgentEvent::TurnStarted { turn_id, .. } => {
                self.track(turn_id);
                self.activity = "thinking".into();
                self.meter.start_turn();
                if matches!(self.mode, Mode::Recover) {
                    self.mode = Mode::Normal;
                }
            }
            AgentEvent::ToolCallArgsDelta {
                call_id,
                tool_name,
                delta,
                ..
            } => {
                let lines = self.transcript.tool_args(&call_id, &tool_name, &delta);
                self.print(lines);
                self.activity = format!("writing {}", clean_line(&tool_name));
            }
            AgentEvent::ToolCallProgress {
                call_id, progress, ..
            } => {
                let text = progress
                    .message
                    .clone()
                    .unwrap_or_else(|| compact_json(&progress.data));
                self.transcript.tool_progress(&call_id, &text);
            }
            AgentEvent::Usage {
                cost_usd, context, ..
            } => self.meter.record(cost_usd, context),
            AgentEvent::CompactionStarted { .. } => {
                self.activity = "compacting the history".into();
            }
            AgentEvent::CompactionFailed { detail, .. } => {
                self.say(
                    format!("⟲ compaction failed: {}", clean_line(&detail)),
                    Tone::Dim,
                );
            }
            AgentEvent::MessageStart { .. } => {
                let lines = self.transcript.next_step();
                self.print(lines);
                self.activity = "writing".into();
            }
            AgentEvent::MessageDelta { item_id, delta, .. } => {
                self.streamed.insert(item_id);
                let lines = self.transcript.message_delta(&delta);
                self.print(lines);
            }
            AgentEvent::MessageEnd { item_id, text, .. } => {
                let unstreamed = !self.streamed.remove(&item_id) && !text.is_empty();
                let lines = self
                    .transcript
                    .message_end(unstreamed.then_some(text.as_str()));
                self.print(lines);
            }
            AgentEvent::ReasoningDelta { delta, .. } => {
                self.activity = "reasoning".into();
                if self.opts.reasoning {
                    let lines = self.transcript.reasoning_delta(&delta);
                    self.print(lines);
                }
            }
            AgentEvent::ToolCallStarted {
                call_id,
                tool_name,
                args,
                ..
            } => {
                let lines = self.transcript.tool_started(&call_id, &tool_name, &args);
                self.print(lines);
                self.activity = format!("running {}", clean_line(&tool_name));
            }
            AgentEvent::ToolCallFinished {
                call_id,
                tool_name,
                result,
                is_error,
                duration_ms,
                details,
                ..
            } => {
                let lines = self.transcript.tool_finished(
                    &call_id,
                    &tool_name,
                    &result,
                    is_error,
                    Some(duration_ms),
                    details,
                );
                self.print(lines);
                self.activity = "thinking".into();
            }
            AgentEvent::ToolJudged {
                tool_name,
                decision,
                ..
            } => {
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
                self.say(
                    format!("↻ retrying (attempt {attempt}): {}", clean_line(&reason)),
                    Tone::Dim,
                );
            }
            AgentEvent::StreamReset { reason, .. } => {
                self.transcript.reset_stream();
                self.say(
                    format!("↻ the reply restarted: {}", clean_line(&reason)),
                    Tone::Dim,
                );
            }
            AgentEvent::Compaction { reason, .. } => {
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
                self.await_answer(interaction);
            }
            AgentEvent::TurnFinished { turn_id, outcome } => {
                self.finished.insert(turn_id.clone());
                self.settle(&turn_id);
                let lines = self.transcript.end_turn(false);
                self.print(lines);
                match outcome {
                    TurnOutcome::Failed {
                        code: FailureCode::RecoveryRequired,
                        ..
                    } => self.show_recovery(),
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
            AgentEvent::Gap {
                channel: GapChannel::Delta,
                ..
            } => {}
            AgentEvent::Gap { missed, .. } => {
                self.say(format!("(missed {missed} events)"), Tone::Dim);
                self.resync().await;
            }
            AgentEvent::TurnsUndone { report } => self.show_head_move("undid", &report),
            AgentEvent::TurnsRedone { report } => self.show_head_move("redid", &report),
            AgentEvent::InteractionAnswered {
                turn_id,
                interaction_id,
                approved,
                answers,
                by,
                ..
            } => {
                if matches!(&self.mode, Mode::Approve(i, _) if i.interaction_id == interaction_id) {
                    self.mode = Mode::Normal;
                }
                let answered = answers.is_some();
                if let Some(call_id) = self.waiting.remove(&interaction_id)
                    && !approved
                    && !answered
                {
                    let lines = self.transcript.tool_refused(&call_id);
                    self.print(lines);
                }
                self.track(turn_id);
                if let Some(by) = by
                    && Some(by.as_str()) != self.own_label()
                {
                    let verdict = match (answered, approved) {
                        (true, _) => "answered",
                        (false, true) => "approved",
                        (false, false) => "refused",
                    };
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
                    MessageSource::Host { by: Some(by), .. }
                    | MessageSource::Client { by: Some(by), .. }
                        if Some(by.as_str()) == self.own_label() =>
                    {
                        return;
                    }
                    MessageSource::Host { by: Some(by), .. }
                    | MessageSource::Client { by: Some(by), .. } => by,
                    MessageSource::Host { by: None, .. } => "the host".into(),
                    MessageSource::Client { by: None, .. } => "a client".into(),
                    MessageSource::Schedule => "a schedule".into(),
                    MessageSource::Proactive => "a proactive check".into(),
                    MessageSource::Agent { from } => from,
                };
                if steer {
                    self.say(format!("↳ {} (from {who})", clean_line(&text)), Tone::Dim);
                    return;
                }
                let names: Vec<String> = attachments
                    .iter()
                    .map(|a| {
                        a.filename
                            .clone()
                            .or_else(|| a.media_type.clone())
                            .unwrap_or_else(|| a.kind.clone())
                    })
                    .collect();
                self.print(user_lines(&text, &names, Some(&who)));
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
                self.set_plan(plan);
                self.status.mode = Some(mode);
            }
        }
    }

    async fn on_done(&mut self, done: Done) {
        match done {
            Done::Turn(turn_id) => self.track(turn_id),
            Done::Answered => {}
            Done::Explained(rule) => self.say(
                match rule {
                    Some(rule) => format!("  a approves and adds the rule {}", clean_line(&rule)),
                    None => "  a approves this call once: no rule describes it safely".into(),
                },
                Tone::Dim,
            ),
            Done::Failed(error) => self.say(format!("✗ {}", clean_line(&error)), Tone::Error),
            Done::Command(outcome) => self.on_outcome(outcome).await,
            Done::Confirm(Some((name, args)), required) => {
                let view = DialogView::new(required.dialog);
                let mut lines = view.header();
                if self.opts.output == Output::Plain {
                    lines.extend(view.question_lines(false));
                }
                self.print(lines);
                self.mode = Mode::Confirm {
                    name,
                    args,
                    confirm_option: required.confirm_option,
                    view,
                };
            }
            Done::Confirm(None, required) => self.say(
                format!(
                    "✗ {} needs a confirmation",
                    clean_line(&required.dialog.title)
                ),
                Tone::Error,
            ),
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
        let action = command_spec(&outcome.name).and_then(|spec| spec.outcome);
        match action {
            Some(OutcomeAction::Export) if !outcome.is_error => {
                let key = self
                    .session
                    .as_ref()
                    .map(|s| s.instance_id().key.clone())
                    .unwrap_or_default();
                let safe: String = key
                    .chars()
                    .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
                    .collect();
                let path = format!(
                    "borril-export-{safe}-{}.json",
                    borril_runtime::time::now_epoch_ms()
                );
                let body = serde_json::to_string_pretty(&outcome.result).unwrap_or_default();
                match std::fs::write(&path, body) {
                    Ok(()) => self.say(format!("exported to {path}"), Tone::Dim),
                    Err(e) => self.say(format!("export: {e}"), Tone::Error),
                }
            }
            Some(OutcomeAction::HeadMove) if !outcome.is_error => {
                if self.commands.iter().any(|c| c.name == "checkpoints")
                    && let Some(session) = self.session.clone()
                    && let Some(target) = restore_target(&outcome.name, &outcome.result)
                {
                    self.queue_job(Job::PlanRestore(session, target));
                }
            }
            Some(OutcomeAction::Checkpoints) if !outcome.is_error => {
                for line in checkpoint_lines(&outcome.result) {
                    self.say(line, Tone::Dim);
                }
            }
            Some(OutcomeAction::Model) if !outcome.is_error => {
                for (text, notice) in model_lines(&outcome.result) {
                    self.say(text, if notice { Tone::Notice } else { Tone::Dim });
                }
                if let Some(Ok(model)) = outcome
                    .result
                    .get("current")
                    .map(|m| serde_json::from_value(m.clone()))
                {
                    self.status.model = Some(model);
                }
            }
            Some(OutcomeAction::Compact) => {
                let status = outcome
                    .result
                    .get("status")
                    .and_then(Value::as_str)
                    .unwrap_or("done");
                self.say(format!("⟲ compact: {}", clean_line(status)), tone);
                self.show_status().await;
            }
            Some(OutcomeAction::Clear) if !outcome.is_error => self.say(
                format!(
                    "cleared {}'s conversation and memory; the agent continues empty",
                    clean_line(&self.user())
                ),
                tone,
            ),
            Some(OutcomeAction::Clear) => {
                self.say(format!("clear: {}", compact_json(&outcome.result)), tone)
            }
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

    fn list_files(&mut self) {
        if self.listing_files || !self.editor.wants_files() {
            return;
        }
        self.listing_files = true;
        let files = self.files.clone();
        tokio::task::spawn_blocking(move || {
            let root = std::env::current_dir().unwrap_or_default();
            let _ = files.send(mention::list_files(&root, mention::MAX_FILES));
        });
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

async fn external_edit(text: &str) -> Result<String, String> {
    use std::os::unix::fs::OpenOptionsExt;
    let stamp = borril_runtime::time::now_epoch_ms();
    let path =
        std::env::temp_dir().join(format!("borril-message-{}-{stamp}.md", std::process::id()));
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&path)
        .map_err(|e| e.to_string())?;
    file.write_all(text.as_bytes()).map_err(|e| e.to_string())?;
    drop(file);
    crate::terminal::restore();
    let editor = std::env::var("VISUAL")
        .or_else(|_| std::env::var("EDITOR"))
        .unwrap_or_else(|_| "vi".to_string());
    let status = tokio::process::Command::new("sh")
        .arg("-c")
        .arg(format!("{editor} \"$1\""))
        .arg("sh")
        .arg(&path)
        .status()
        .await;
    let resumed = crate::terminal::resume();
    let edited = std::fs::read_to_string(&path);
    let _ = std::fs::remove_file(&path);
    resumed.map_err(|e| e.to_string())?;
    match status {
        Ok(status) if status.success() => edited
            .map(|t| t.trim_end_matches('\n').to_string())
            .map_err(|e| e.to_string()),
        Ok(status) => Err(format!("{editor} exited with {status}")),
        Err(e) => Err(format!("{editor}: {e}")),
    }
}

/// Runs the interactive terminal interface until the user exits or the host goes away.
///
/// Returns the process exit status: 0 when the user exited, 1 when the host failed or
/// exited first, and [`OWNER_GONE`] when the process this terminal attached to went away.
///
/// Output is coalesced into frames at most every 16 ms, so a fast stream redraws the live
/// region at most about 60 times a second, and an idle interface draws nothing.
///
/// # Errors
///
/// Returns an error if the terminal cannot be read or written.
pub async fn run<W: Write>(
    mut link: HostLink,
    out: W,
    (cols, rows): (usize, usize),
    opts: UiOptions,
) -> std::io::Result<i32> {
    let (jobs_tx, mut jobs_rx) = mpsc::unbounded_channel::<Job>();
    let (done_tx, mut done_rx) = mpsc::unbounded_channel::<Done>();
    let (files_tx, mut files_rx) = mpsc::unbounded_channel::<Vec<String>>();
    let worker = tokio::spawn(async move {
        while let Some(job) = jobs_rx.recv().await {
            if done_tx.send(run_job(job).await).is_err() {
                break;
            }
        }
    });
    let highlighter = Arc::new(Highlighter::new());
    let output = opts.output;
    let mut ui = Ui {
        backend: None,
        screen: Screen::new(out, cols, rows, output, opts.theme.clone()),
        editor: Editor::new(),
        transcript: Transcript::new(Some(highlighter), opts.tools),
        streamed: HashSet::new(),
        waiting: HashMap::new(),
        opts,
        template_id: None,
        who: None,
        session: None,
        commands: Vec::new(),
        pending: VecDeque::new(),
        mode: Mode::Normal,
        events: None,
        order: VecDeque::new(),
        finished: HashSet::new(),
        activity: String::new(),
        busy_since: None,
        meter: Meter::default(),
        status: Bar::default(),
        plan: false,
        jobs: jobs_tx,
        files: files_tx,
        listing_files: false,
        last_interrupt: None,
        exit: false,
        connect_requested: false,
    };
    ui.refresh();
    ui.screen.frame()?;
    let mut keys = EventStream::new();
    let mut ready_pending = true;
    let mut code = 0;
    let mut due: Option<tokio::time::Instant> = None;
    loop {
        let mut now_frame = false;
        tokio::select! {
            event = keys.next() => match event {
                Some(Ok(Event::Key(key))) if key.kind != KeyEventKind::Release => {
                    let action = match ui.dialog_key(key) {
                        Some(action) => action,
                        None => ui.editor.handle(key),
                    };
                    if action == Action::ExternalEditor {
                        drop(keys);
                        let _ = ui.screen.finish();
                        let edited = external_edit(&ui.editor.text()).await;
                        keys = EventStream::new();
                        ui.screen.invalidate();
                        match edited {
                            Ok(text) => ui.editor.set_text(&text),
                            Err(e) => ui.say(format!("✗ editor: {}", clean_line(&e)), Tone::Error),
                        }
                    } else {
                        ui.on_action(action).await;
                    }
                    if std::mem::take(&mut ui.connect_requested) {
                        drop(keys);
                        let _ = ui.screen.finish();
                        crate::terminal::restore();
                        let catalog = match &ui.backend {
                            Some(Backend::Local(runtime)) => runtime.catalog().clone(),
                            _ => borril_providers::ModelCatalog::builtin_shared(),
                        };
                        let suggested = ui.status.model.as_ref().map(|m| m.provider.clone());
                        let outcome = tokio::task::spawn_blocking(move || {
                            let creds = crate::credentials::Credentials::from_env(|n| {
                                std::env::var(n).ok()
                            })?;
                            crate::connect::setup_interactive(&catalog, &creds, suggested.as_deref())
                        })
                        .await
                        .map_err(|e| e.to_string())
                        .and_then(|r| r);
                        let resumed = crate::terminal::resume();
                        keys = EventStream::new();
                        ui.screen.invalidate();
                        resumed?;
                        match outcome {
                            Ok(Some(connected)) => ui.connected(connected).await,
                            Ok(None) => ui.say("/connect cancelled", Tone::Dim),
                            Err(e) => ui.say(format!("✗ {}", clean_line(&e)), Tone::Error),
                        }
                    }
                    ui.list_files();
                    now_frame = true;
                }
                Some(Ok(Event::Paste(text))) => {
                    ui.editor.paste(&text);
                    now_frame = true;
                }
                Some(Ok(Event::Resize(cols, rows))) => {
                    ui.screen.resize(cols as usize, rows as usize);
                    now_frame = true;
                }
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
                now_frame = true;
            }
            Some(line) = link.output.recv() => {
                ui.say(format!("│ {}", clean_line(&line)), Tone::Dim);
            }
            () = link.closed.cancelled(), if !ui.exit && !ready_pending => {
                ui.flush_text();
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
            Some(done) = done_rx.recv() => {
                ui.on_done(done).await;
                now_frame = true;
            }
            Some(files) = files_rx.recv() => {
                ui.editor.set_files(files);
                now_frame = true;
            }
            () = tokio::time::sleep_until(due.unwrap_or_else(tokio::time::Instant::now)), if due.is_some() => {
                now_frame = true;
            }
        }
        if ui.exit {
            break;
        }
        let now = tokio::time::Instant::now();
        if now_frame || due.is_some_and(|d| now >= d) {
            ui.refresh();
            ui.screen.frame()?;
            due = ui.busy().then(|| now + SPINNER_FRAME);
        } else if due.is_none_or(|d| d > now + FRAME) {
            due = Some(now + FRAME);
        }
    }
    let lines = ui.transcript.end_turn(true);
    ui.print(lines);
    let _ = ui.screen.finish();
    worker.abort();
    Ok(code)
}

#[cfg(test)]
mod tests {
    use super::{
        Decision, FileChangeKind, RestorePlan, TerminalApprover, args_diff, checkpoint_lines,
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

    fn tool_approval(args: serde_json::Value) -> PendingInteraction {
        PendingInteraction {
            interaction_id: "i1".into(),
            kind: "tool_approval".into(),
            prompt: "Approve edit?".into(),
            payload: json!({ "tool_name": "edit", "call_id": "c1", "args": args }),
            on_steer: OnSteerPolicy::Keep,
        }
    }

    #[test]
    fn an_edit_approval_shows_the_key_argument_and_the_diff() {
        let interaction = tool_approval(json!({
            "path": "src/lib.rs", "old_string": "fn b() {}\n", "new_string": "fn b() -> u8 { 1 }\n",
        }));
        let approver = TerminalApprover;
        let lines: Vec<String> = approver
            .describe(&interaction)
            .into_iter()
            .map(|l| l.text)
            .collect();
        assert_eq!(
            lines,
            [
                "? Approve edit?",
                "  ⏺ edit src/lib.rs",
                "    - fn b() {}",
                "    + fn b() -> u8 { 1 }",
            ]
        );
        assert!(approver.prompt(&interaction).contains("[e]xplain"));
        assert!(matches!(
            approver.decide(&interaction, "a"),
            Ok(Decision::ApproveAlways)
        ));
        let write = json!({ "path": "new.txt", "content": "hello\n" });
        assert_eq!(args_diff(&write).unwrap(), "+hello\n");
        let edits = json!({ "path": "a", "edits": [
            { "old_string": "a\n", "new_string": "b\n" },
            { "old_string": "c\n", "new_string": "d\n" },
        ] });
        assert_eq!(args_diff(&edits).unwrap(), "-a\n+b\n-c\n+d\n");
        assert!(args_diff(&json!({ "command": "ls" })).is_none());
        let shell = tool_approval(json!({ "command": "rm -rf build" }));
        let lines: Vec<String> = approver
            .describe(&shell)
            .into_iter()
            .map(|l| l.text)
            .collect();
        assert_eq!(lines[1], "  ⏺ edit rm -rf build");
        assert_eq!(lines[3], "      \"command\": \"rm -rf build\"");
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
