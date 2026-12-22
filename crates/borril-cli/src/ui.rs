use crate::dialog::{ApprovalSubmission, DialogView, Step, check_answer_text};
use crate::diff;
use crate::editor::{Action, Editor, MenuItem, MenuKind};
use crate::highlight::Highlighter;
use crate::history;
use crate::identity::Who;
use crate::link::{Backend, Link, Restore, Submitted};
use crate::markdown::Markdown;
use crate::mention;
use crate::preview::file_preview;
use crate::sanitize::{clean, clean_line, truncate, truncate_width, visible, visible_line};
use crate::screen::{Hit, Line, Live, Output, Screen, Span, Tone};
use crate::status::{Bar, Meter, Reach, Status, bar, dollars, mode_name, status_report};
use crate::theme::{Hue, Style, Theme, ThemeCommand, parse_theme_command};
use crate::transcript::{KEY_ARG_CHARS, Transcript, key_arg_text, user_lines};
use borril_kernel::{
    ASK_USER_KIND, ContentPart, Dialog, DialogAnswer, FailureCode, PendingInteraction,
    PermissionMode, REJECT_OPTION, TurnOutcome, interaction_dialog, is_approval_kind,
};
use borril_runtime::{
    AgentEvent, CheckpointTarget, CommandInfo, CommandKind, CommandOutcome, CommandSource,
    ConfirmationRequired, FileChangeKind, GapChannel, MessageSource, ModelStatus, RestorePlan,
    RestoreRequest, SkipReason,
};
use crossterm::event::{Event, EventStream, KeyEventKind, MouseButton, MouseEventKind};
use futures::StreamExt;
use futures::stream::BoxStream;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet, VecDeque};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;
use unicode_width::UnicodeWidthStr;

const PROMPT: &str = "› ";
const EXCHANGES_ON_OPEN: usize = 3;
const FRAME: Duration = Duration::from_millis(16);
const DOT_FRAME: Duration = Duration::from_millis(600);
const DOT: [&str; 2] = ["●", "○"];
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
    Theme,
    Approvals,
    Notebook,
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
    CommandSpec::new("approvals")
        .menu(
            "Choose what needs approval: ask, auto or allow-all",
            Some("[ask|auto|allow-all]"),
        )
        .added()
        .ui()
        .action(LocalAction::Approvals),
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
        .action(LocalAction::Connect),
    CommandSpec::new("clear")
        .menu("Clear this agent's conversation and memory", None)
        .added()
        .ui()
        .read_only()
        .action(LocalAction::Clear),
    CommandSpec::new("theme")
        .menu("Show or switch the terminal colour theme", Some("[NAME]"))
        .added()
        .ui()
        .offline()
        .read_only()
        .action(LocalAction::Theme),
    CommandSpec::new("notebook")
        .menu(
            "Inspect or manage the session notebook: list, read, pin, unpin, delete",
            Some("[list|read|pin|unpin|delete ...]"),
        )
        .added()
        .ui()
        .read_only()
        .action(LocalAction::Notebook),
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
        .menu(
            "Show commands and keys, or /help NAME for one command",
            Some("[NAME]"),
        )
        .added()
        .ui()
        .offline()
        .read_only()
        .action(LocalAction::Help),
    CommandSpec::new("exit")
        .menu("Leave the chat", None)
        .added()
        .ui()
        .offline()
        .read_only()
        .action(LocalAction::Exit),
    CommandSpec::new("status")
        .menu("Show model, mode, context, cache and cost", None)
        .added()
        .ui()
        .read_only()
        .action(LocalAction::Status),
    CommandSpec::new("reasoning")
        .menu("Show or hide the model's reasoning", None)
        .added()
        .ui()
        .offline()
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
    /// The project the coding tools resolve paths in, when the agent is the coding agent:
    /// approvals of file edits then show their target against it and the lines they replace.
    pub project_root: Option<PathBuf>,
    /// Switches the rules that let edits inside the project run in `ask` mode, when this
    /// terminal runs a coding agent started in `accept-edits`: `/approvals` then offers
    /// `accept-edits` and drops the rules for any other choice.
    pub accept_edits: Option<AcceptEdits>,
    /// The files an `@` mention masks or refuses as secret.
    pub secrets: mention::SecretFiles,
    /// Marks when the terminal is handed to `/connect` or an external editor.
    pub hand_off: HandOff,
    /// What the terminal can draw: its character set, colour depth and background.
    pub capabilities: crate::terminfo::Capabilities,
}

const HAND_OFF_GRACE_MS: u64 = 1_000;

/// Says when the interface has handed the terminal to a prompt or an external editor, so a
/// Ctrl-C typed there cancels that instead of ending the session.
#[derive(Clone, Debug, Default)]
pub struct HandOff {
    active: Arc<AtomicBool>,
    ended_ms: Arc<AtomicU64>,
}

impl HandOff {
    /// Creates a marker with nothing handed off.
    pub fn new() -> Self {
        Self::default()
    }

    fn begin(&self) {
        self.active.store(true, Ordering::SeqCst);
    }

    fn end(&self) {
        self.ended_ms
            .store(borril_runtime::time::now_epoch_ms(), Ordering::SeqCst);
        self.active.store(false, Ordering::SeqCst);
    }

    /// Whether an interrupt arriving now belongs to what holds the terminal, or to one that
    /// just gave it back, rather than to the session.
    pub fn owns_interrupt(&self) -> bool {
        self.active.load(Ordering::SeqCst)
            || borril_runtime::time::now_epoch_ms()
                .saturating_sub(self.ended_ms.load(Ordering::SeqCst))
                < HAND_OFF_GRACE_MS
    }
}

/// Turns the `accept-edits` rules of the coding agent this terminal runs on or off.
#[derive(Clone)]
pub struct AcceptEdits {
    on: Arc<AtomicBool>,
    apply: Arc<dyn Fn(bool) + Send + Sync>,
}

impl AcceptEdits {
    /// Creates a switch whose state is `on` and that installs the rules through `apply`.
    pub fn new(on: Arc<AtomicBool>, apply: impl Fn(bool) + Send + Sync + 'static) -> Self {
        Self {
            on,
            apply: Arc::new(apply),
        }
    }

    /// Whether edits inside the project run without asking.
    pub fn is_on(&self) -> bool {
        self.on.load(Ordering::SeqCst)
    }

    /// Turns the rules on or off.
    pub fn set(&self, on: bool) {
        self.on.store(on, Ordering::SeqCst);
        (self.apply)(on);
    }
}

impl std::fmt::Debug for AcceptEdits {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AcceptEdits")
            .field("on", &self.is_on())
            .finish_non_exhaustive()
    }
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

/// Describes a pending approval: the question, the tool with its key argument, and the
/// change for an edit or the arguments otherwise. A plan is rendered as Markdown.
///
/// `root` is the project the coding tools resolve paths in, when known: an edit's target is
/// then shown against it, and the file is read to show the lines a call replaces.
pub fn approval_lines(interaction: &PendingInteraction, root: Option<&Path>) -> Vec<Line> {
    approval_lines_inner(interaction, true, root)
}

fn approval_lines_inner(
    interaction: &PendingInteraction,
    expand: bool,
    root: Option<&Path>,
) -> Vec<Line> {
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
    if let Some(preview) = file_preview(&name, &args, root) {
        header.push(Span::new(format!(" {}", preview.path), Style::default()));
        if preview.outside {
            header.push(Span::new(
                " · outside the project",
                Style::hue(Hue::Warn).bold(),
            ));
        }
        lines.push(Line::styled(header));
        for note in &preview.notes {
            lines.push(Line::new(format!("    {note}"), Tone::Notice));
        }
        for extra in &preview.extra {
            lines.push(Line::new(format!("    {extra}"), Tone::Dim));
        }
        lines.extend(indent(
            diff::render_rows(preview.rows, APPROVAL_DIFF_LINES),
            "    ",
        ));
        return lines;
    }
    if let Some(key) = key_arg_text(&args) {
        let key = truncate(&visible_line(&key), KEY_ARG_CHARS);
        header.push(Span::new(format!(" {key}"), Style::default()));
    }
    lines.push(Line::styled(header));
    let pretty = serde_json::to_string_pretty(&args).unwrap_or_default();
    let all: Vec<String> = visible(&pretty).lines().map(str::to_string).collect();
    let limit = if expand {
        APPROVAL_ARG_LINES
    } else {
        all.len()
    };
    for line in all.iter().take(limit) {
        lines.push(Line::new(format!("    {line}"), Tone::Dim));
    }
    if expand && all.len() > APPROVAL_ARG_LINES {
        let hidden = all.len() - APPROVAL_ARG_LINES;
        let noun = if hidden == 1 { "line" } else { "lines" };
        lines.push(Line::new(
            format!("    … {hidden} more {noun} · e shows them"),
            Tone::Dim,
        ));
    }
    lines
}

fn approval_view(interaction: &PendingInteraction) -> Option<DialogView> {
    let dialog = interaction_dialog(interaction)?;
    Some(if is_approval_kind(&interaction.kind) {
        DialogView::with_choice(dialog, REJECT_OPTION)
    } else {
        DialogView::new(dialog)
    })
}

fn confirm_view(dialog: Dialog, confirm_option: &str) -> DialogView {
    let cancel = dialog.questions.first().and_then(|q| {
        q.options
            .iter()
            .find(|o| o.id != confirm_option)
            .map(|o| o.id.clone())
    });
    match cancel {
        Some(id) => DialogView::with_choice(dialog, &id),
        None => DialogView::new(dialog),
    }
}

fn approval_prompt(interaction: &PendingInteraction, selector: bool) -> String {
    let base = if is_plan_approval(interaction) {
        "approve plan? y / n [feedback] · 1-2"
    } else {
        "approve? y / n [reason] / a / e · 1-3"
    };
    if selector {
        format!("{base} or ↑↓/Enter › ")
    } else {
        format!("{base} › ")
    }
}

fn approval_explain_args(interaction: &PendingInteraction) -> Vec<Line> {
    let args = interaction
        .payload
        .get("args")
        .cloned()
        .unwrap_or(Value::Null);
    let pretty = serde_json::to_string_pretty(&args).unwrap_or_default();
    let mut lines = vec![Line::new("  the call's full arguments:", Tone::Dim)];
    lines.extend(
        visible(&pretty)
            .lines()
            .map(|l| Line::new(format!("    {l}"), Tone::Dim)),
    );
    lines
}

fn approval_explain_rule(rule: Option<&str>) -> Line {
    let rule = match rule {
        Some(rule) => format!(
            "  always (a or 2) approves and adds the rule {}",
            visible_line(rule)
        ),
        None => {
            "  always (a or 2) approves this call once: no rule describes it safely".to_string()
        }
    };
    Line::new(rule, Tone::Dim)
}

fn approval_explain_lines(interaction: &PendingInteraction, rule: Option<&str>) -> Vec<Line> {
    let mut lines = approval_explain_args(interaction);
    lines.push(approval_explain_rule(rule));
    lines
}

enum ApprovalWord {
    Decision(Decision),
    Explain,
}

fn approval_word(interaction: &PendingInteraction, answer: &str) -> Result<ApprovalWord, String> {
    let answer = answer.trim();
    let (word, rest) = match answer.find(char::is_whitespace) {
        Some(at) => (&answer[..at], answer[at..].trim()),
        None => (answer, ""),
    };
    let hint = if is_plan_approval(interaction) {
        "answer y or n [feedback]"
    } else {
        "answer y, n [reason], a (always) or e (explain)"
    };
    match word.to_ascii_lowercase().as_str() {
        "y" | "yes" if rest.is_empty() => Ok(ApprovalWord::Decision(Decision::Approve)),
        "a" | "always" if is_plan_approval(interaction) => {
            Err(format!("a/always is only for tool approvals; {hint}"))
        }
        "a" | "always" if rest.is_empty() => {
            Ok(ApprovalWord::Decision(match tool_name(interaction) {
                Some(_) => Decision::ApproveAlways,
                None => Decision::Approve,
            }))
        }
        "n" | "no" => {
            if !rest.is_empty() {
                check_answer_text(rest)?;
            }
            Ok(ApprovalWord::Decision(Decision::Reject(
                if rest.is_empty() {
                    "denied by user".to_string()
                } else {
                    rest.to_string()
                },
            )))
        }
        "e" | "explain" if rest.is_empty() => Ok(ApprovalWord::Explain),
        _ => Err(hint.to_string()),
    }
}

fn before_answer(before: &DialogView, after: &DialogView) -> Option<DialogAnswer> {
    after.answered().get(before.answered().len()).cloned()
}

enum Job {
    Submit(Link, String),
    Prompt(Link, String, Vec<ContentPart>),
    Send(Link, String, Vec<ContentPart>),
    AfterTurn(Link, String),
    AfterTurnRead(Link, String),
    Read(Link, String),
    Clear(Link),
    Invoke(Link, String, Value),
    Explain(Link, PendingInteraction),
    Resume(Link, PendingInteraction, Decision),
    Answer(Link, PendingInteraction, Vec<DialogAnswer>),
    PlanRestore(Link, CheckpointTarget),
    Restore(Link, RestorePlan),
}

enum Done {
    Turn(String),
    Command(CommandOutcome),
    Confirm(Option<(String, Value)>, ConfirmationRequired),
    Explain(PendingInteraction, Option<String>),
    Answered,
    RestorePlan(Restore),
    Restored(Restore),
    Failed(String),
}

async fn wait_until_settled(link: &Link) {
    let mut events = link.local_events();
    loop {
        match link.inspect().await {
            Ok(Some(info))
                if info.suspended_interaction.is_none()
                    && (info.active_turn.is_some()
                        || info.mailbox_queued > 0
                        || info.mailbox_claimed > 0) => {}
            _ => return,
        }
        let poll = Duration::from_millis(50);
        match events.as_mut() {
            Some(stream) => {
                let settling = async {
                    loop {
                        match stream.next().await {
                            Some(
                                AgentEvent::TurnFinished { .. }
                                | AgentEvent::Suspended { .. }
                                | AgentEvent::Gap { .. },
                            ) => return true,
                            Some(_) => {}
                            None => return false,
                        }
                    }
                };
                let ended = matches!(tokio::time::timeout(poll, settling).await, Ok(false));
                if ended {
                    events = None;
                }
            }
            None => tokio::time::sleep(poll).await,
        }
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
    let end = command.find(char::is_whitespace).unwrap_or(command.len());
    let name = &command[..end];
    let rest = command[end..].trim();
    let spec = command_spec(name)?;
    spec.repeat
        .then(|| (name.to_string(), json!({ "model": rest })))
}

async fn run_job(job: Job) -> Done {
    let result: Result<Done, String> = match job {
        Job::Submit(link, text) => submitted(link.submit(&text).await, repeat_of(&text)),
        Job::Prompt(link, text, attachments) => submitted(
            link.submit_with_attachments(&text, attachments).await,
            repeat_of(&text),
        ),
        Job::Send(link, text, attachments) => link.send(&text, attachments).await.map(Done::Turn),
        Job::AfterTurn(link, text) => {
            wait_until_settled(&link).await;
            submitted(link.submit(&text).await, repeat_of(&text))
        }
        Job::AfterTurnRead(link, name) => {
            wait_until_settled(&link).await;
            link.read_command(&name).await.map(Done::Command)
        }
        Job::Read(link, name) => link.read_command(&name).await.map(Done::Command),
        Job::Clear(link) => link.clear_command().await.map(Done::Command),
        Job::Invoke(link, name, args) => {
            let repeat = Some((name.clone(), args.clone()));
            submitted(link.invoke_command(&name, args).await, repeat)
        }
        Job::Explain(link, interaction) => {
            let rule = link
                .suggested_rule(&interaction)
                .await
                .map(|rule| rule.to_string());
            Ok(Done::Explain(interaction, rule))
        }
        Job::Resume(link, interaction, decision) => link
            .answer(&interaction, decision)
            .await
            .map(|()| Done::Answered),
        Job::Answer(link, interaction, answers) => link
            .answer_dialog(&interaction, answers)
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
    model_status: Option<ModelStatus>,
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
    history_path: Option<PathBuf>,
    history_user: Option<String>,
    dialog_draft: Option<String>,
    pending_trust: Option<TrustPrompt>,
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
        let definition = result.get("definition").cloned().unwrap_or(Value::Null);
        let switched = result.get("overridden").and_then(Value::as_bool) == Some(true);
        lines.push((
            format!(
                "model {}{}",
                model_value_name(&current),
                if switched {
                    format!(" (switched from {})", model_value_name(&definition))
                } else {
                    String::new()
                }
            ),
            false,
        ));
        lines.push((
            clean_line(&format!(
                "  {} default  agent's own model: {}",
                if switched { " " } else { "▸" },
                model_value_name(&definition)
            )),
            false,
        ));
        for model in allowed {
            let provider = model.get("provider").and_then(Value::as_str).unwrap_or("");
            let name = model.get("model").and_then(Value::as_str).unwrap_or("");
            let is_current = switched
                && current.get("provider").and_then(Value::as_str) == Some(provider)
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
    let previous = result.get("previous").cloned().unwrap_or(Value::Null);
    let same_model = match (
        previous.get("provider").and_then(Value::as_str),
        previous.get("model").and_then(Value::as_str),
        current.get("provider").and_then(Value::as_str),
        current.get("model").and_then(Value::as_str),
    ) {
        (
            Some(previous_provider),
            Some(previous_model),
            Some(current_provider),
            Some(current_model),
        ) => previous_provider == current_provider && previous_model == current_model,
        _ => false,
    };
    let subject = if same_model { "effort" } else { "model" };
    lines.push((
        format!(
            "⇄ {subject} {} from the next turn",
            model_value_name(&current)
        ),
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
                SkipReason::UnsupportedName => "its name is not valid UTF-8",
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

fn wrap_hanging(
    lead: Vec<Span>,
    indent: usize,
    text: &str,
    cols: usize,
    style: Style,
) -> Vec<Line> {
    let cols = cols.max(1);
    let mut rows = Vec::new();
    let mut current = lead;
    let mut width: usize = current.iter().map(|s| s.text.width()).sum();
    let mut has_text = false;
    let mut first = true;
    for word in text.split_whitespace() {
        let w = word.width();
        if has_text && width + 1 + w > cols {
            rows.push(Line::styled(std::mem::take(&mut current)));
            current = if indent > 0 {
                vec![Span::new(" ".repeat(indent), Style::default())]
            } else {
                Vec::new()
            };
            width = indent.min(cols);
            has_text = false;
        }
        if !has_text && !first && width > indent {
            current.push(Span::new(" ", style));
            width += 1;
        }
        if has_text {
            current.push(Span::new(" ", style));
            width += 1;
        }
        current.push(Span::new(word, style));
        width += w;
        has_text = true;
        first = false;
    }
    if !current.is_empty() {
        rows.push(Line::styled(current));
    }
    rows
}

fn help_section(lines: &mut Vec<Line>, title: &str, commands: &mut Vec<&CommandInfo>, cols: usize) {
    if commands.is_empty() {
        return;
    }
    commands.sort_by(|a, b| a.name.cmp(&b.name));
    lines.push(Line::styled(vec![Span::new(
        title,
        Style::hue(Hue::Accent).bold(),
    )]));
    let accent = Style::hue(Hue::Accent).bold();
    let muted = Style::hue(Hue::Muted).dim();
    for command in commands {
        let name = if command.name == "exit" {
            "exit, quit".to_string()
        } else {
            clean_line(&command.name)
        };
        let hint = command
            .arg_hint
            .as_deref()
            .map(clean_line)
            .filter(|hint| !hint.trim().is_empty());
        let prefix_width = 3 + name.width() + hint.as_ref().map_or(0, |h| 1 + h.width());
        let wide = prefix_width > cols.saturating_sub(12).max(12);
        let mut lead = vec![Span::new("  /", muted), Span::new(name.clone(), accent)];
        if let Some(hint) = hint.filter(|_| !wide) {
            lead.push(Span::new(format!(" {hint}"), muted));
        }
        let description = clean_line(&command.description);
        let description = if command.name == "exit" {
            format!("{description} (also /quit)")
        } else {
            description
        };
        if wide {
            lines.push(Line::styled(lead));
            let description = if let Some(hint) = command.arg_hint.as_deref().map(clean_line) {
                format!("{} {description}", hint.trim())
            } else {
                description
            };
            lines.extend(wrap_hanging(
                vec![Span::new("    ", Style::default())],
                4,
                &description,
                cols,
                Style::default(),
            ));
        } else {
            let column = prefix_width
                .max(26)
                .min(cols.saturating_sub(16).max(prefix_width));
            let pad = column.saturating_sub(prefix_width).max(2);
            lead.push(Span::new(" ".repeat(pad), Style::default()));
            lines.extend(wrap_hanging(
                lead,
                column.min(cols.saturating_sub(8)),
                &description,
                cols,
                Style::default(),
            ));
        }
    }
    lines.push(Line::blank());
}

fn hit_menu_row(below_row: Option<usize>, item_count: usize) -> Option<usize> {
    below_row.filter(|row| *row < item_count)
}

fn parse_approval_mode(arg: &str) -> Option<PermissionMode> {
    match arg.trim().to_ascii_lowercase().as_str() {
        "ask" => Some(PermissionMode::Ask),
        "auto" => Some(PermissionMode::Auto),
        "allow-all" => Some(PermissionMode::AllowAll),
        _ => None,
    }
}

fn approval_choices(current: Option<&str>, accept_edits: bool) -> String {
    let choices = if accept_edits {
        "ask, accept-edits, auto or allow-all"
    } else {
        "ask, auto or allow-all"
    };
    match current {
        Some(mode) => format!("approvals {mode} · choose {choices}"),
        None => format!("approvals: choose {choices}"),
    }
}

fn effort_choices(current: Option<&str>, items: &[MenuItem]) -> String {
    let choices = items
        .iter()
        .map(|item| item.name.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    match current {
        Some(current) => format!("effort {current} · choose {choices}"),
        None => format!("effort: choose {choices}"),
    }
}

fn menu_lines(menu: &crate::editor::Menu, cols: usize) -> Vec<Line> {
    let width = cols.max(1);
    let accent = Style::hue(Hue::Accent);
    let muted = Style::hue(Hue::Muted).dim();
    let name_width = menu.name_width;
    let hint_width = menu.hint_width;
    let mut lines = Vec::new();
    for (i, item) in menu.items.iter().enumerate() {
        let selected = i == menu.selected;
        let marker = if selected { "▸ " } else { "  " };
        let mut spans = vec![Span::new(marker, if selected { accent } else { muted })];
        match menu.kind {
            MenuKind::Command | MenuKind::Argument => {
                let name = clean_line(&item.name);
                let is_command = menu.kind == MenuKind::Command;
                let label = if is_command {
                    format!("/{name}")
                } else {
                    name.clone()
                };
                spans.push(Span::new(
                    label,
                    if selected {
                        accent.bold()
                    } else {
                        Style::default().bold()
                    },
                ));
                let pad = name_width.saturating_sub(name.width()) + 2;
                let mut used = 2 + usize::from(is_command) + name.width() + pad;
                spans.push(Span::new(" ".repeat(pad), Style::default()));
                if hint_width > 0 {
                    let hint = item.hint.as_deref().map(clean_line).unwrap_or_default();
                    spans.push(Span::new(hint.clone(), muted));
                    spans.push(Span::new(
                        " ".repeat(hint_width.saturating_sub(hint.width()) + 2),
                        Style::default(),
                    ));
                    used += hint_width + 2;
                }
                let desc = clean_line(&item.description);
                let room = width.saturating_sub(used);
                if room >= 8 && !desc.is_empty() {
                    spans.push(Span::new(
                        truncate_width(&desc, room),
                        if selected { Style::default() } else { muted },
                    ));
                }
            }
            MenuKind::File => {
                let path = clean_line(&item.name);
                if let Some((dir, file)) = path.rsplit_once('/') {
                    spans.push(Span::new(format!("{dir}/"), muted));
                    spans.push(Span::new(
                        file.to_string(),
                        if selected {
                            accent.bold()
                        } else {
                            Style::default().bold()
                        },
                    ));
                } else {
                    spans.push(Span::new(
                        path,
                        if selected {
                            accent.bold()
                        } else {
                            Style::default().bold()
                        },
                    ));
                }
            }
        }
        let line = Line::styled(spans);
        if line.text.width() > width {
            lines.push(Line::new(truncate_width(&line.text, width), Tone::Plain));
        } else {
            lines.push(line);
        }
    }
    let position = menu.offset + menu.selected + 1;
    let footer = if menu.total > menu.items.len() {
        format!(
            "{position}/{} · ↑↓ move · Tab complete · Enter select · Esc",
            menu.total
        )
    } else {
        "↑↓ move · Tab complete · Enter select · Esc close".to_string()
    };
    lines.push(Line::new(truncate_width(&footer, width), Tone::Dim));
    lines
}

fn busy_line_for(
    activity: &str,
    elapsed_secs: u64,
    queued: usize,
    frame: usize,
    width: usize,
) -> Line {
    if width == 0 {
        return Line::styled(Vec::new());
    }
    let muted = Style::hue(Hue::Muted).dim();
    let spinner = format!("{} ", DOT[frame % DOT.len()]);
    let elapsed = format!(" · {}", crate::status::duration(elapsed_secs));
    let queued_text = if queued > 0 {
        format!(" · {queued} queued")
    } else {
        String::new()
    };
    let full_hint = " · esc interrupts · enter steers · alt+enter queues";
    let short_hint = " · esc interrupts";
    let activity = clean_line(activity);
    let spinner_width = spinner.width();
    let choose_suffix = |suffix: &str| -> Option<String> {
        let room = width.checked_sub(spinner_width + suffix.width())?;
        if room >= 8 && spinner_width + 8 + suffix.width() <= width {
            Some(suffix.to_string())
        } else {
            None
        }
    };
    let mut suffix = String::new();
    if let Some(candidate) = choose_suffix(&format!("{elapsed}{queued_text}{full_hint}")) {
        suffix = candidate;
    } else if let Some(candidate) = choose_suffix(&format!("{elapsed}{queued_text}{short_hint}")) {
        suffix = candidate;
    } else if let Some(candidate) = choose_suffix(&format!("{elapsed}{queued_text}")) {
        suffix = candidate;
    } else if let Some(candidate) = choose_suffix(&elapsed) {
        suffix = candidate;
    }
    let room = width.saturating_sub(spinner_width + suffix.width()).max(1);
    let activity = truncate_width(&activity, room);
    let mut spans = vec![
        Span::new(spinner, Style::default()),
        Span::new(activity, Style::default().bold()),
    ];
    if !suffix.is_empty() {
        if let Some(hints_at) = suffix.rfind(" · esc") {
            let (numbers, hints) = suffix.split_at(hints_at);
            if !numbers.is_empty() {
                spans.push(Span::new(numbers.to_string(), muted));
            }
            spans.push(Span::new(hints.to_string(), muted));
        } else {
            spans.push(Span::new(suffix, muted));
        }
    }
    let line = Line::styled(spans);
    if line.text.width() > width {
        Line::new(truncate_width(&line.text, width), Tone::Plain)
    } else {
        line
    }
}

/// Builds the `/help` page for `commands` in at most `cols` columns.
pub fn help_lines(commands: &[CommandInfo], cols: usize) -> Vec<Line> {
    let mut lines = Vec::new();
    let mut core: Vec<&CommandInfo> = commands
        .iter()
        .filter(|c| matches!(c.kind, CommandKind::Ui | CommandKind::Session))
        .collect();
    let mut agent: Vec<&CommandInfo> = commands
        .iter()
        .filter(|c| !matches!(c.kind, CommandKind::Ui | CommandKind::Session))
        .collect();
    help_section(&mut lines, "Commands", &mut core, cols);
    help_section(&mut lines, "Agent commands", &mut agent, cols);

    lines.push(Line::styled(vec![Span::new(
        "Keys",
        Style::hue(Hue::Accent).bold(),
    )]));
    let keys = [
        ("Enter", "Send; steer the running turn"),
        (
            "Shift+Enter, Ctrl+J",
            "New line (a trailing \\ also continues the line)",
        ),
        (
            "Alt+Enter",
            "New line when idle; queue after the running turn",
        ),
        (
            "Tab",
            "Complete the selected menu choice; queue when busy with no menu",
        ),
        ("Esc", "Interrupt, close a menu, or decline a question"),
        ("Ctrl+C", "Interrupt; clear the input; press twice to exit"),
        ("Ctrl+D", "Exit when the input is empty"),
        ("Ctrl+G", "Edit the input in $VISUAL or $EDITOR"),
        ("Ctrl+O", "Expand the latest tool output"),
        ("Ctrl+Z / Ctrl+Y", "Undo / redo the input"),
        ("Ctrl+L", "Clear the screen"),
        ("↑/↓, Ctrl+P/N", "Move lines; recall earlier messages"),
        ("PgUp/PgDn, wheel", "Scroll the conversation"),
        ("Ctrl+Home/End", "Go to the start; follow the end"),
        ("Drag", "Select and copy; Shift+drag for the terminal's own"),
        ("/, @", "Command menu; attach or complete a project file"),
        (">>", "Queue the message for after the running turn"),
    ];
    let key_width = keys
        .iter()
        .map(|(k, _)| k.width())
        .max()
        .unwrap_or(0)
        .min(20);
    let accent = Style::hue(Hue::Accent).bold();
    let muted = Style::hue(Hue::Muted).dim();
    for (key, description) in keys {
        let key = clean_line(key);
        let column = (key_width + 4).min(cols.saturating_sub(20).max(key.width() + 3));
        let pad = column.saturating_sub(2 + key.width()).max(2);
        let lead = vec![
            Span::new("  ", Style::default()),
            Span::new(key, accent),
            Span::new(" ".repeat(pad), Style::default()),
        ];
        lines.extend(wrap_hanging(
            lead,
            column.min(cols.saturating_sub(8)),
            description,
            cols,
            Style::default(),
        ));
    }
    lines.push(Line::blank());
    lines.extend(wrap_hanging(
        vec![Span::new("Tip: ", muted)],
        5,
        "type / for commands, @ for files, and /theme to change the colours.",
        cols,
        Style::default(),
    ));
    lines
        .into_iter()
        .map(|line| {
            if line.text.width() > cols {
                let style = line
                    .spans
                    .first()
                    .map_or(Style::default(), |span| span.style);
                Line::styled(vec![Span::new(truncate_width(&line.text, cols), style)])
            } else {
                line
            }
        })
        .collect()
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
        let selector = self.opts.output != Output::Plain;
        match &self.mode {
            Mode::Normal if self.plan => format!("plan {PROMPT}"),
            Mode::Normal => PROMPT.to_string(),
            Mode::Approve(interaction, Some(view)) if interaction.kind == ASK_USER_KIND => {
                view.prompt(selector).replace(" › ", " · Esc declines › ")
            }
            Mode::Approve(interaction, Some(_)) => approval_prompt(interaction, selector),
            Mode::Approve(interaction, None) => {
                if is_plan_approval(interaction) {
                    "approve plan? y / n [feedback] › ".to_string()
                } else {
                    "approve? y / n [reason] / a / e › ".to_string()
                }
            }
            Mode::Confirm { view, .. } | Mode::Trust(_, view) => view.prompt(selector),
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
            (t.elapsed().as_millis() / DOT_FRAME.as_millis()) as usize
        });
        let queued = self.order.len().saturating_sub(1);
        busy_line_for(
            &self.activity,
            elapsed,
            queued,
            frame,
            self.screen.cols().saturating_sub(1),
        )
    }

    fn set_mode(&mut self, mode: Mode) {
        let was_modal = !matches!(self.mode, Mode::Normal);
        let modal = !matches!(mode, Mode::Normal);
        if modal && !was_modal {
            self.dialog_draft = Some(self.editor.text());
            self.editor.set_text("");
        } else if modal && was_modal {
            self.editor.set_text("");
        } else if !modal && was_modal {
            self.restore_draft();
        }
        self.editor
            .set_modal(!matches!(mode, Mode::Normal | Mode::Recover));
        self.mode = mode;
    }

    fn take_mode(&mut self) -> Mode {
        let modal = !matches!(self.mode, Mode::Normal);
        let mode = std::mem::replace(&mut self.mode, Mode::Normal);
        if modal {
            self.restore_draft();
        }
        self.editor.set_modal(false);
        mode
    }

    fn restore_draft(&mut self) {
        let draft = self.dialog_draft.take();
        self.editor.set_modal(false);
        self.editor.set_text(draft.as_deref().unwrap_or(""));
        self.sync_completions();
    }

    fn refresh(&mut self) {
        if self.session.is_some()
            && matches!(self.mode, Mode::Normal)
            && let Some(prompt) = self.pending_trust.take()
            && self.writable()
        {
            self.show_trust(prompt);
        }
        let rich = self.opts.output != Output::Plain;
        let mut tail = Vec::new();
        let mut above = Vec::new();
        if self.session.is_none() {
            above.push(Line::new(
                format!("○ loading {}…", self.opts.label),
                Tone::Dim,
            ));
        } else {
            tail.extend(self.transcript.live());
            if self.busy() {
                above.push(self.busy_line());
            }
        }
        let mut above_keep = Vec::new();
        if rich && let Some(view) = self.dialog_view() {
            let approval = matches!(
                &self.mode,
                Mode::Approve(interaction, Some(_)) if is_approval_kind(&interaction.kind)
            );
            let lines = if approval {
                view.option_lines(true)
            } else {
                view.question_lines(true)
            };
            let base = above.len();
            let selected = view.selected_option();
            let option_count = if approval {
                lines.len()
            } else {
                lines.len().saturating_sub(1)
            };
            let offset = usize::from(!approval);
            let selected = selected.min(option_count.saturating_sub(1));
            above_keep.push(base + offset + selected);
            if !approval {
                above_keep.push(base);
            }
            for distance in 1..option_count {
                if selected + distance < option_count {
                    above_keep.push(base + offset + selected + distance);
                }
                if selected >= distance {
                    above_keep.push(base + offset + selected - distance);
                }
            }
            above.extend(lines);
        }
        let mut menu = Vec::new();
        let mut menu_selected = None;
        let menu_rows = self.menu_rows();
        if rich {
            self.editor.set_menu_rows(menu_rows);
            if menu_rows > 0
                && let Some(open) = self.editor.menu()
            {
                if !open.items.is_empty() {
                    menu_selected = Some(open.selected);
                }
                menu = menu_lines(&open, self.screen.cols().saturating_sub(1));
            }
        }
        let status = (self.session.is_some() && rich).then(|| {
            let mut status = self.status.clone();
            status.read_only = !self.writable();
            if self.busy() {
                status.turn_usd = Some(self.meter.turn_cost_usd);
                status.context = self.meter.context.or(status.context);
            }
            bar(&status, self.screen.cols().saturating_sub(1))
        });
        let input = self.editor.text();
        let placeholder = match &self.mode {
            _ if !input.is_empty() => matches!(self.mode, Mode::Normal | Mode::Recover)
                .then(|| self.editor.placeholder())
                .flatten(),
            Mode::Normal if !self.writable() && self.who.is_some() => {
                Some("Read-only view".to_string())
            }
            Mode::Normal => Some(format!("Send a message to {}", self.agent_name())),
            _ => Some(self.prompt().trim_end_matches(['›', ' ']).to_string()),
        };
        self.screen.set_live(Live {
            tail,
            dock: above,
            dock_keep: above_keep,
            prompt: self.prompt(),
            name: crate::identity::shown_name(&self.user()),
            input,
            cursor: self.editor.cursor(),
            placeholder,
            menu,
            menu_selected,
            status,
        });
    }

    fn menu_rows(&self) -> usize {
        self.screen.rows().saturating_sub(7).min(12)
    }

    fn agent_name(&self) -> String {
        clean_line(self.template_id.as_deref().unwrap_or(&self.opts.label))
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
        let local: Vec<CommandInfo> = COMMANDS
            .iter()
            .filter(|spec| spec.added)
            .filter_map(ui_command)
            .collect();
        let local_names: HashSet<String> = local.iter().map(|c| c.name.clone()).collect();
        let mut seen = HashSet::new();
        let commands: Vec<CommandInfo> = local
            .into_iter()
            .chain(
                commands
                    .into_iter()
                    .filter(|c| !command_spec(&c.name).is_some_and(|spec| spec.hidden))
                    .filter(|c| !local_names.contains(c.name.as_str())),
            )
            .filter(|c| seen.insert(c.name.clone()))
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
        self.sync_completions();
    }

    fn sync_completions(&mut self) {
        let mut items = HashMap::new();
        items.insert(
            "theme:0".to_string(),
            crate::completions::theme_items(self.opts.theme.name),
        );
        items.insert(
            "model:0".to_string(),
            crate::completions::model_items(self.model_status.as_ref()),
        );
        let selected_model = self.editor.command_argument("model", 0);
        items.insert(
            "model:1".to_string(),
            crate::completions::effort_items_for(
                self.model_status.as_ref(),
                selected_model.as_deref(),
            ),
        );
        items.insert(
            "effort:0".to_string(),
            crate::completions::effort_items(self.model_status.as_ref()),
        );
        items.insert(
            "approvals:0".to_string(),
            crate::completions::approval_items(self.status.mode, self.accept_edits_on()),
        );
        items.insert(
            "help:0".to_string(),
            crate::completions::help_items(&self.commands),
        );
        self.editor.set_argument_items(items);
    }

    fn open_selector(&mut self, command: &str, current: Option<&str>) -> bool {
        self.sync_completions();
        if self.opts.output == Output::Plain {
            return false;
        }
        self.editor.set_menu_rows(self.menu_rows());
        self.editor.open_selector(command, current)
    }

    fn open_model_or_effort_selector(&mut self, command: &str, current: Option<&str>) -> bool {
        if self.open_selector(command, current) {
            return true;
        }
        if command == "effort" {
            let items = crate::completions::effort_items(self.model_status.as_ref());
            self.say(effort_choices(current, &items), Tone::Dim);
            return true;
        }
        false
    }

    fn current_model_name(&self) -> Option<String> {
        self.model_status
            .as_ref()
            .map(|status| {
                if status.overridden {
                    format!("{}/{}", status.current.provider, status.current.model)
                } else {
                    "default".to_string()
                }
            })
            .or_else(|| {
                self.status
                    .model
                    .as_ref()
                    .map(|model| format!("{}/{}", model.provider, model.model))
            })
    }

    fn current_provider(&self) -> Option<String> {
        self.status
            .model
            .as_ref()
            .or_else(|| self.model_status.as_ref().map(|status| &status.current))
            .map(|model| model.provider.clone())
    }

    fn current_effort_name(&self) -> Option<String> {
        let effort = self
            .model_status
            .as_ref()
            .map(|status| status.current.reasoning_effort)
            .unwrap_or_else(|| {
                self.status
                    .model
                    .as_ref()
                    .and_then(|model| model.reasoning_effort)
            });
        effort.map(crate::status::effort_name)
    }

    fn accept_edits_on(&self) -> Option<bool> {
        self.opts.accept_edits.as_ref().map(AcceptEdits::is_on)
    }

    fn current_approval_name(&self) -> Option<&'static str> {
        match self.status.mode {
            Some(PermissionMode::Ask) if self.accept_edits_on() == Some(true) => {
                Some("accept-edits")
            }
            Some(PermissionMode::Ask) => Some("ask"),
            Some(PermissionMode::Auto) => Some("auto"),
            Some(PermissionMode::AllowAll) => Some("allow-all"),
            _ => None,
        }
    }

    async fn load_model_status(&mut self) {
        let Some(session) = self.session.clone() else {
            return;
        };
        let Ok(status) = session.model_status().await else {
            return;
        };
        self.status.model = Some(status.current.clone());
        self.model_status = Some(status);
        self.sync_completions();
    }

    async fn reload_after_clear(&mut self) {
        self.plan = false;
        self.status.model = None;
        self.status.mode = None;
        self.status.context = None;
        self.status.turn_usd = None;
        self.status.total_usd = 0.0;
        self.status.subagents = 0;
        self.model_status = None;
        self.meter = Meter::default();
        self.transcript.reset();
        self.order.clear();
        self.finished.clear();
        self.streamed.clear();
        self.waiting.clear();
        self.activity.clear();
        self.busy_since = None;
        self.editor.set_busy(false);
        if let Some(session) = self.session.clone() {
            let mode = session.permission_mode().await.ok();
            self.plan = mode == Some(PermissionMode::Plan);
            self.status.mode = mode;
        }
        self.load_model_status().await;
        self.sync_completions();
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
            self.set_mode(Mode::Recover);
        }
    }

    async fn replay(&mut self, session: &Link, after: Option<u64>, turn_running: bool) -> bool {
        let entries = history::read_all(0, |after, limit| {
            let session = session.clone();
            async move { session.entries(after, limit).await }
        })
        .await
        .unwrap_or_default();
        let messages = history::messages(&entries);
        let had_messages = !messages.is_empty();
        let recent = history::last_exchanges(&messages, EXCHANGES_ON_OPEN);
        let from = match after {
            Some(seq) => seq,
            None => recent.first().map_or(u64::MAX, |m| m.seq),
        };
        if after.is_none() && recent.len() < messages.len() {
            self.say("┄ earlier messages not shown ┄", Tone::Dim);
        }
        let shown: Vec<_> = entries.into_iter().filter(|e| e.seq >= from).collect();
        let own = self.own_label().map(str::to_string);
        let mut lines = self
            .transcript
            .replay_with_label(&shown, turn_running, own.as_deref());
        if lines.len() > REPLAY_LINES {
            lines.drain(..lines.len() - REPLAY_LINES);
            self.say("┄ earlier lines not shown ┄", Tone::Dim);
        }
        self.print(lines);
        had_messages
    }

    fn welcome_lines(&self) -> Vec<Line> {
        if !self.writable() {
            return vec![Line::new(
                "No conversation stored yet. This view is read-only.",
                Tone::Dim,
            )];
        }
        vec![
            Line::styled(vec![
                Span::new("● ", Style::hue(Hue::Accent)),
                Span::new("New conversation", Style::hue(Hue::Accent).bold()),
                Span::new(
                    " · type a message to begin, or / for commands",
                    Style::default(),
                ),
            ]),
            Line::new(
                "  / commands   @ files   /help keys   Ctrl+G editor",
                Tone::Dim,
            ),
        ]
    }

    async fn open(&mut self) {
        let (Some(template), Some(backend)) = (self.template_id.clone(), self.backend.clone())
        else {
            return;
        };
        let session = backend.session(&template, self.user());
        self.session = Some(session.clone());
        self.set_mode(Mode::Normal);
        self.load_model_status().await;
        match session.events().await {
            Ok(events) => self.events = Some(events),
            Err(e) => self.say(format!("✗ live events: {}", clean_line(&e)), Tone::Error),
        }
        let mode = session.permission_mode().await.ok();
        self.plan = mode == Some(PermissionMode::Plan);
        self.status.mode = mode;
        self.sync_completions();
        let info = match session.inspect().await {
            Ok(Some(info)) => info,
            Ok(None) => {
                if matches!(self.mode, Mode::Normal) {
                    self.print(self.welcome_lines());
                }
                return;
            }
            Err(_) => return,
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
        let history = self.replay(&session, None, open).await;
        if let Some(interaction) = info.suspended_interaction {
            self.say("this agent is waiting for an answer:", Tone::Notice);
            self.await_answer(interaction);
        } else if !running
            && let Ok(Some((_, TurnOutcome::Failed { code, .. }))) = session.last_outcome().await
            && code == FailureCode::RecoveryRequired
        {
            self.show_recovery();
        } else if !history && !open && matches!(self.mode, Mode::Normal) {
            self.print(self.welcome_lines());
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
        let view = approval_view(&interaction);
        let lines = match &view {
            Some(view) if interaction.kind == ASK_USER_KIND => view.header(),
            _ => approval_lines_inner(
                &interaction,
                self.writable(),
                self.opts.project_root.as_deref(),
            ),
        };
        self.print(lines);
        if let Some(view) = &view {
            let approval = is_approval_kind(&interaction.kind);
            if !self.writable() {
                let lines = if approval {
                    view.option_lines(false)
                } else {
                    view.all_question_lines(false)
                };
                self.print(lines);
            } else if self.opts.output == Output::Plain {
                let lines = if approval {
                    view.option_lines(false)
                } else {
                    view.question_lines(false)
                };
                self.print(lines);
            }
        }
        if self.writable() {
            self.set_mode(Mode::Approve(interaction, view));
        }
    }

    /// Declines the question the model asked, telling it why when `reason` says.
    fn decline_question(&mut self, reason: Option<&str>) {
        let Mode::Approve(interaction, _) = self.take_mode() else {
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

    /// Takes an empty Enter for confirmations and recovery, and in rich output the arrow
    /// keys and Space for a waiting dialog when the input is empty, so the highlight moves
    /// instead of the history. Approvals and confirmations start on the declining option, so
    /// Enter alone never approves or applies anything.
    fn dialog_key(&mut self, key: crossterm::event::KeyEvent) -> Option<Action> {
        use crossterm::event::{KeyCode, KeyModifiers};
        if !self.editor.text().is_empty() {
            return None;
        }
        let unmodified_enter = key.code == KeyCode::Enter && key.modifiers == KeyModifiers::NONE;
        if unmodified_enter
            && matches!(
                self.mode,
                Mode::ConfirmDelete | Mode::ConfirmRestore(_) | Mode::Recover
            )
        {
            return Some(Action::Submit(String::new()));
        }
        if self.opts.output == Output::Plain {
            return None;
        }
        if unmodified_enter && self.dialog_view().is_some() {
            return Some(Action::Submit(String::new()));
        }
        let view = match &mut self.mode {
            Mode::Approve(_, Some(view)) => view,
            Mode::Confirm { view, .. } | Mode::Trust(_, view) => view,
            _ => return None,
        };
        match key.code {
            KeyCode::Up | KeyCode::Down => {
                view.move_cursor(key.code == KeyCode::Down);
                Some(Action::None)
            }
            KeyCode::Char(' ') if view.multi_select() => {
                view.toggle();
                Some(Action::None)
            }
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

    fn explain_approval(&mut self, interaction: &PendingInteraction) {
        if is_plan_approval(interaction) {
            self.say(
                "the plan is already shown above; answer y, n [feedback], 1 or 2",
                Tone::Notice,
            );
            return;
        }
        match self.session.clone() {
            Some(session) => {
                self.print(approval_explain_args(interaction));
                self.queue_job(Job::Explain(session, interaction.clone()));
            }
            None => self.print(approval_explain_lines(interaction, None)),
        }
    }

    async fn answer_approval(&mut self, line: &str) {
        let (interaction, submission, answered) = {
            let Mode::Approve(interaction, Some(view)) = &self.mode else {
                return;
            };
            let submission = view.approval_answer(line);
            let answered = match &submission {
                Ok(ApprovalSubmission::Answer(answer)) => Some(view.answered_line(answer)),
                _ => None,
            };
            (interaction.clone(), submission, answered)
        };
        match submission {
            Ok(ApprovalSubmission::Explain) => self.explain_approval(&interaction),
            Ok(ApprovalSubmission::Answer(answer)) => {
                if let Some(line) = answered {
                    self.print(vec![line]);
                }
                let Mode::Approve(_, _) = self.take_mode() else {
                    return;
                };
                if let Some(session) = self.session.clone() {
                    self.queue_job(Job::Answer(session, interaction, vec![answer]));
                }
            }
            Err(hint) => self.say(hint, Tone::Notice),
        }
    }

    async fn on_ready(&mut self, ready: Ready) {
        self.backend = Some(ready.backend.clone());
        self.template_id = Some(ready.template_id.clone());
        self.reload_commands().await;
        let who = ready.who;
        if ready.db != ":memory:"
            && let Some(dir) = borril_runtime::paths::data_dir(|name| std::env::var(name).ok())
        {
            let path = crate::input_history::path(&dir, &ready.template_id, &who.user, &ready.db);
            let loaded = crate::input_history::load_checked(&path);
            self.editor.load_history(loaded.lines);
            self.history_path = Some(path);
            self.history_user = Some(who.user.clone());
            if let Some(problem) = loaded.cleanup_error {
                self.say(format!("⚠ {}", clean_line(&problem)), Tone::Notice);
            }
        }
        let attached = ready.backend.remote().is_some();
        self.status.reach = if attached {
            Reach::Attached
        } else {
            Reach::Owner
        };
        let title = if ready.template_id == self.opts.label {
            self.opts.label.clone()
        } else {
            format!("{} · agent {}", self.opts.label, ready.template_id)
        };
        let muted = Style::hue(Hue::Muted).dim();
        let mut header = vec![
            Span::new("● ", Style::hue(Hue::Accent)),
            Span::new(clean_line(&title), Style::hue(Hue::Accent).bold()),
            Span::new(" · ", muted),
            Span::new(
                format!(
                    "user {} ({})",
                    clean_line(&who.user),
                    clean_line(&who.source)
                ),
                Style::default(),
            ),
        ];
        if !ready.db.is_empty() {
            header.push(Span::new(" · ", muted));
            header.push(Span::new(
                clean_line(&ready.db),
                Style::hue(Hue::Muted).dim(),
            ));
        }
        self.print(vec![Line::styled(header)]);
        self.screen.set_title(crate::terminal::title_sequence(
            &format!("borril · {} · {}", self.opts.label, who.user),
            None,
        ));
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
                Some(PermissionMode::Ask) if self.accept_edits_on() == Some(false) => {
                    mode_name(PermissionMode::Ask).to_string()
                }
                Some(mode) if mode == paired && !attached => name,
                Some(mode) => mode_name(mode).to_string(),
                None => name,
            };
            self.say(format!("mode {shown}"), Tone::Dim);
        }
        self.say(
            "/ for commands · @ for files · /help for keys · Ctrl+G edits in $VISUAL or $EDITOR",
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
            if !self.writable() {
                self.say(
                    "⚠ this project's hooks are not trusted and are skipped; this view is \
                     read-only and can't trust them",
                    Tone::Notice,
                );
            } else if attached {
                self.say(
                    "⚠ this project's hooks are not trusted and are skipped; only the terminal \
                     that runs the agent can trust them",
                    Tone::Notice,
                );
            } else {
                if !matches!(self.mode, Mode::Normal) {
                    self.say(
                        "⚠ this project's hooks are not trusted yet and are skipped; you'll be \
                         asked about them once nothing is waiting",
                        Tone::Notice,
                    );
                }
                self.pending_trust = Some(prompt);
            }
        }
        let mut held = false;
        while let Some(action) = self.pending.pop_front() {
            match action {
                Action::Submit(line) | Action::Queue(line)
                    if !matches!(self.mode, Mode::Normal) =>
                {
                    let draft = self.dialog_draft.get_or_insert_with(String::new);
                    if !draft.is_empty() {
                        draft.push('\n');
                    }
                    draft.push_str(&line);
                    held = true;
                }
                other => self.on_action(other).await,
            }
        }
        if held {
            self.say(
                "what you typed before the agent was ready is kept in the input until this is \
                 answered",
                Tone::Dim,
            );
        }
    }

    fn show_trust(&mut self, prompt: TrustPrompt) {
        if !self.writable() {
            return;
        }
        let view = confirm_view(prompt.dialog.clone(), &prompt.confirm_option);
        let mut lines = view.header();
        if self.opts.output == Output::Plain {
            lines.extend(view.question_lines(false));
        }
        self.print(lines);
        self.set_mode(Mode::Trust(prompt, view));
    }

    fn command_kind(&self, name: &str) -> Option<CommandKind> {
        self.commands
            .iter()
            .find(|c| c.name == name)
            .map(|c| c.kind)
    }

    fn take_status(&mut self, info: &borril_runtime::InstanceInspection) {
        if let Some(model) = &info.model {
            self.status.model = Some(model.clone());
        }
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
                status.accept_edits = self.accept_edits_on() == Some(true);
                if self.plan {
                    status.mode = Some(PermissionMode::Plan);
                }
                self.print(status_report(&status, borril_runtime::time::now_epoch_ms()));
            }
            Ok(None) => self.say(
                format!("nothing stored for {} yet", clean_line(&self.user())),
                Tone::Dim,
            ),
            Err(e) => self.say(format!("✗ status: {e}"), Tone::Error),
        }
    }

    fn turn_summary(&self) -> Line {
        let muted = Style::hue(Hue::Muted).dim();
        let mut spans = vec![Span::new(
            format!("session {}", dollars(self.status.total_usd)),
            muted,
        )];
        if let Some(context) = &self.status.context {
            let window = context.context_window.max(1);
            let pct = u64::from(context.tokens) * 100 / u64::from(window);
            spans.push(Span::new(" · ", muted));
            spans.push(Span::new(format!("ctx {pct}%"), muted));
        }
        if let Some(turn) = self.status.turn_usd.filter(|cost| *cost > 0.0) {
            spans.push(Span::new(" · ", muted));
            spans.push(Span::new(
                format!("turn {}", dollars(turn)),
                Style::default(),
            ));
        }
        Line::styled(spans)
    }

    async fn show_turn_summary(&mut self) {
        let Some(session) = &self.session else {
            return;
        };
        if let Ok(Some(info)) = session.inspect().await {
            self.take_status(&info);
            self.print(vec![self.turn_summary()]);
        }
    }

    fn help(&mut self, rest: &str) {
        let cols = self.screen.cols().saturating_sub(1).max(20);
        if !rest.trim().is_empty() {
            let raw = rest.trim().trim_start_matches('/');
            let lookup = raw.to_ascii_lowercase();
            let name = if lookup == "quit" {
                "exit"
            } else {
                lookup.as_str()
            };
            if let Some(command) = self.commands.iter().find(|c| c.name == name) {
                let lines = help_lines(std::slice::from_ref(command), cols);
                let end = lines
                    .iter()
                    .position(|line| line.text == "Keys")
                    .unwrap_or(lines.len());
                self.print(lines.into_iter().take(end).collect());
                return;
            }
            self.say(format!("✗ unknown command /{raw}"), Tone::Error);
            return;
        }
        self.print(help_lines(&self.commands, cols));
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
            LocalAction::Help => self.help(rest),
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
            LocalAction::Clear if self.writable() => self.set_mode(Mode::ConfirmDelete),
            LocalAction::Clear => {
                let refusal = self.refusal();
                self.say(refusal, Tone::Notice);
            }
            LocalAction::Connect if !self.writable() => {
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
            LocalAction::Theme => self.theme_command(rest),
            LocalAction::Approvals => self.approvals_command(rest).await,
            LocalAction::Notebook => self.notebook_command(rest).await,
        }
        true
    }

    async fn notebook_command(&mut self, arg: &str) {
        let Some(session) = self.session.clone() else {
            self.say("/notebook is available once the agent is ready", Tone::Dim);
            return;
        };
        let trimmed = arg.trim();
        let (sub, target) = match trimmed.split_once(char::is_whitespace) {
            Some((head, tail)) => (head, tail.trim()),
            None => (trimmed, ""),
        };
        match sub {
            "" | "list" => {
                let prefix = (!target.is_empty()).then_some(target);
                match session.notebook_list(prefix).await {
                    Ok(entries) if entries.is_empty() => {
                        let msg = match prefix {
                            Some(p) => format!("no notebook documents under {}", clean_line(p)),
                            None => "notebook is empty".to_string(),
                        };
                        self.say(msg, Tone::Dim);
                    }
                    Ok(entries) => {
                        let total_bytes: u64 = entries.iter().map(|e| e.byte_len).sum();
                        let mut lines = vec![Line::styled(vec![
                            Span::new("notebook", Style::hue(Hue::Accent).bold()),
                            Span::new(
                                format!(" · {} files · {} bytes", entries.len(), total_bytes),
                                Style::hue(Hue::Muted).dim(),
                            ),
                        ])];
                        for entry in entries {
                            let pin = if entry.pinned { " [pinned]" } else { "" };
                            lines.push(Line::styled(vec![
                                Span::new(
                                    format!("  %/{}", clean_line(&entry.path)),
                                    Style::default().bold(),
                                ),
                                Span::new(
                                    format!(
                                        "{pin}  {} bytes · rev {} · {}",
                                        entry.byte_len,
                                        entry.rev,
                                        entry.last_writer.as_str()
                                    ),
                                    Style::hue(Hue::Muted).dim(),
                                ),
                            ]));
                        }
                        self.print(lines);
                    }
                    Err(e) => self.say(format!("✗ /notebook list: {}", clean_line(&e)), Tone::Error),
                }
            }
            "read" => {
                if target.is_empty() {
                    self.say("usage: /notebook read PATH", Tone::Dim);
                    return;
                }
                match session.notebook_get(target).await {
                    Ok(Some(doc)) => {
                        let pin = if doc.pinned { " · pinned" } else { "" };
                        let mut lines = vec![Line::styled(vec![
                            Span::new(
                                format!("%/{}", clean_line(&doc.path)),
                                Style::hue(Hue::Accent).bold(),
                            ),
                            Span::new(
                                format!(
                                    " · {} bytes · rev {} · {}{pin}",
                                    doc.byte_len,
                                    doc.rev,
                                    doc.last_writer.as_str()
                                ),
                                Style::hue(Hue::Muted).dim(),
                            ),
                        ])];
                        let masked = borril_kernel::mask_text(&doc.content);
                        if masked.is_empty() {
                            lines.push(Line::new("  (empty)", Tone::Dim));
                        } else {
                            for (idx, text) in masked.lines().enumerate() {
                                lines.push(Line::styled(vec![
                                    Span::new(
                                        format!("{:>4}  ", idx + 1),
                                        Style::hue(Hue::Muted).dim(),
                                    ),
                                    Span::new(clean_line(text), Style::default()),
                                ]));
                            }
                        }
                        self.print(lines);
                    }
                    Ok(None) => self.say(
                        format!("notebook document {} not found", clean_line(target)),
                        Tone::Dim,
                    ),
                    Err(e) => self.say(format!("✗ /notebook read: {}", clean_line(&e)), Tone::Error),
                }
            }
            "pin" | "unpin" => {
                if !self.writable() {
                    let refusal = self.refusal();
                    self.say(refusal, Tone::Notice);
                    return;
                }
                if target.is_empty() {
                    self.say(format!("usage: /notebook {sub} PATH"), Tone::Dim);
                    return;
                }
                let pin = sub == "pin";
                match session.notebook_get(target).await {
                    Ok(Some(doc)) => match session.notebook_put(&doc.path, &doc.content, pin).await {
                        Ok(updated) => {
                            let verb = if pin { "pinned" } else { "unpinned" };
                            self.say(
                                format!(
                                    "{verb} %/{} (rev {})",
                                    clean_line(&updated.path),
                                    updated.rev
                                ),
                                Tone::Dim,
                            );
                        }
                        Err(e) => self.say(
                            format!("✗ /notebook {sub}: {}", clean_line(&e)),
                            Tone::Error,
                        ),
                    },
                    Ok(None) => self.say(
                        format!("notebook document {} not found", clean_line(target)),
                        Tone::Dim,
                    ),
                    Err(e) => {
                        self.say(format!("✗ /notebook {sub}: {}", clean_line(&e)), Tone::Error)
                    }
                }
            }
            "delete" => {
                if !self.writable() {
                    let refusal = self.refusal();
                    self.say(refusal, Tone::Notice);
                    return;
                }
                if target.is_empty() {
                    self.say("usage: /notebook delete PATH", Tone::Dim);
                    return;
                }
                match session.notebook_delete(target).await {
                    Ok(true) => {
                        self.say(format!("deleted notebook document {}", clean_line(target)), Tone::Dim)
                    }
                    Ok(false) => self.say(
                        format!("notebook document {} not found", clean_line(target)),
                        Tone::Dim,
                    ),
                    Err(e) => self.say(
                        format!("✗ /notebook delete: {}", clean_line(&e)),
                        Tone::Error,
                    ),
                }
            }
            _ => self.say(
                "usage: /notebook [list [prefix] | read PATH | pin PATH | unpin PATH | delete PATH]",
                Tone::Dim,
            ),
        }
    }

    fn theme_command(&mut self, arg: &str) {
        if arg.trim().is_empty() {
            let current = self.opts.theme.name;
            if self.open_selector("theme", Some(current)) {
                return;
            }
        }
        match parse_theme_command(arg) {
            Ok(ThemeCommand::List) => {
                let current = self.opts.theme.name;
                let mut lines = vec![Line::styled(vec![
                    Span::new("themes", Style::hue(Hue::Accent).bold()),
                    Span::new(
                        format!(" · current {current}"),
                        Style::hue(Hue::Muted).dim(),
                    ),
                ])];
                for name in Theme::names() {
                    let selected = *name == current;
                    lines.push(Line::styled(vec![
                        Span::new(
                            if selected { "  ▸ " } else { "    " },
                            Style::hue(Hue::Accent),
                        ),
                        Span::new(
                            format!("{name:<16}"),
                            if selected {
                                Style::hue(Hue::Accent).bold()
                            } else {
                                Style::default().bold()
                            },
                        ),
                    ]));
                }
                lines.push(Line::new(
                    "  /theme NAME switches this chat · set [ui] theme or BORRIL_THEME to keep it",
                    Tone::Dim,
                ));
                self.print(lines);
            }
            Ok(ThemeCommand::Select(theme)) => {
                let name = theme.name;
                self.opts.theme = theme.clone();
                self.screen.set_theme(theme);
                self.sync_completions();
                self.say(format!("theme {name}"), Tone::Dim);
            }
            Err(e) => self.say(format!("✗ {e}"), Tone::Error),
        }
    }

    async fn approvals_command(&mut self, arg: &str) {
        let arg = arg.trim();
        if arg.is_empty() {
            let current = self.current_approval_name();
            if self.open_selector("approvals", current) {
                return;
            }
            let offered = self.opts.accept_edits.is_some();
            self.say(approval_choices(current, offered), Tone::Dim);
            return;
        }
        let switch = self.opts.accept_edits.clone();
        let edits = switch.is_some() && arg.eq_ignore_ascii_case("accept-edits");
        let parsed = if edits {
            Some(PermissionMode::Ask)
        } else {
            parse_approval_mode(arg)
        };
        let Some(mode) = parsed else {
            let choices = if switch.is_some() {
                "ask, accept-edits, auto or allow-all"
            } else {
                "ask, auto or allow-all"
            };
            self.say(
                format!("✗ /approvals takes {choices}, got {}", clean_line(arg)),
                Tone::Error,
            );
            return;
        };
        let Some(session) = self.session.clone() else {
            self.say("/approvals is available once the agent is ready", Tone::Dim);
            return;
        };
        match session.set_permission_mode(Some(mode)).await {
            Ok(()) => {
                if let Some(switch) = &switch {
                    switch.set(edits);
                }
                self.plan = false;
                self.status.mode = Some(mode);
                self.sync_completions();
                let name = if edits {
                    "accept-edits"
                } else {
                    mode_name(mode)
                };
                self.say(format!("approvals {name}"), Tone::Dim);
            }
            Err(e) => self.say(format!("✗ approvals: {}", clean_line(&e)), Tone::Error),
        }
    }

    async fn connected(&mut self, connected: crate::connect::Connected) {
        if !self.writable() {
            let refusal = self.refusal();
            self.say(refusal, Tone::Notice);
            return;
        }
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
        let current = self.current_provider();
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
        self.sync_completions();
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
                    self.sync_completions();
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

    fn remember_input(&self, line: &str) {
        if let Some(path) = &self.history_path {
            let _ = match &self.history_user {
                Some(user) => crate::input_history::append_for(path, user, line),
                None => crate::input_history::append(path, line),
            };
        }
    }

    async fn submit(&mut self, mut line: String, queue: bool) {
        let Some(session) = self.session.clone() else {
            self.pending.push_back(if queue {
                Action::Queue(line)
            } else {
                Action::Submit(line)
            });
            return;
        };
        let mut remembered = false;
        let trimmed = line.trim_start();
        if let Some(command) = trimmed.strip_prefix('/') {
            let (raw_name, rest_start) = match command.find(char::is_whitespace) {
                Some(at) => (&command[..at], at),
                None => (command, command.len()),
            };
            let rest = command[rest_start..].trim_start().to_string();
            let lower = raw_name.to_ascii_lowercase();
            let name = if lower == "quit" {
                "exit"
            } else {
                lower.as_str()
            };
            let spec = command_spec(name);
            let kind = self.command_kind(name);
            if (spec.is_some() || kind.is_some()) && lower != raw_name {
                let prefix = line.len() - trimmed.len();
                let tail = command[raw_name.len()..].to_string();
                line = format!("{}/{lower}{tail}", &line[..prefix]);
            }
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
            if self.writable() {
                self.remember_input(&line);
                remembered = true;
            }
            if rest.trim().is_empty() && self.writable() && matches!(name, "model" | "effort") {
                let current = if name == "model" {
                    self.current_model_name()
                } else {
                    self.current_effort_name()
                };
                if self.open_model_or_effort_selector(name, current.as_deref()) {
                    return;
                }
            }
            let local = kind == Some(CommandKind::Ui)
                || (self.commands.is_empty() && spec.is_some_and(|spec| spec.offline));
            if local && self.local_command(name, &rest).await {
                return;
            }
            if !self.writable() && matches!(name, "model" | "export" | "checkpoints") {
                self.activity = format!("running /{name}");
                if matches!(name, "model" | "export") {
                    if self.busy() {
                        self.say(format!("/{name} runs when the turn ends"), Tone::Dim);
                    }
                    self.queue_job(Job::AfterTurnRead(session, name.to_string()));
                } else {
                    self.queue_job(Job::Read(session, name.to_string()));
                }
                return;
            }
            match kind {
                Some(CommandKind::Session) => {
                    if self.busy() {
                        self.say(format!("/{name} runs when the turn ends"), Tone::Dim);
                    }
                    self.activity = format!("running /{name}");
                    self.queue_job(Job::AfterTurn(session, line));
                    return;
                }
                Some(CommandKind::Prompt | CommandKind::Skill) => {
                    let cwd = std::env::current_dir().unwrap_or_default();
                    let mentions = mention::collect(&rest, &cwd, &self.opts.secrets);
                    for problem in &mentions.problems {
                        self.say(format!("⚠ {problem}"), Tone::Notice);
                    }
                    self.activity = format!("running /{name}");
                    self.queue_job(Job::Prompt(session, line, mentions.attachments));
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
        if !remembered {
            self.remember_input(&line);
        }
        let cwd = std::env::current_dir().unwrap_or_default();
        let mentions = mention::collect(&line, &cwd, &self.opts.secrets);
        for problem in &mentions.problems {
            self.say(format!("⚠ {problem}"), Tone::Notice);
        }
        let attaching = !mentions.attachments.is_empty();
        if self.busy() && !queue && !attaching {
            match session.steer(line.clone()).await {
                Ok(true) => self.say(format!("↳ {}", clean_line(&line)), Tone::Dim),
                Ok(false) => {
                    self.editor.set_text(&line);
                    self.say(
                        "the turn can't take that now; press ↑ and send it with Alt+Enter to queue it",
                        Tone::Notice,
                    );
                }
                Err(e) => {
                    self.editor.set_text(&line);
                    self.say(format!("steer: {e}"), Tone::Error);
                }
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
        if !self.writable() {
            let refusal = self.refusal();
            self.say(
                format!("{refusal}; can't interrupt the running turn"),
                Tone::Notice,
            );
            return true;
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
                self.set_mode(Mode::Normal);
                if matches!(line.trim().to_lowercase().as_str(), "y" | "yes") {
                    if let Some(session) = self.session.clone() {
                        self.queue_job(Job::Clear(session));
                    }
                } else {
                    self.say("kept the conversation", Tone::Dim);
                }
            }
            Action::Submit(line) | Action::Queue(line)
                if matches!(self.mode, Mode::ConfirmRestore(_)) =>
            {
                let Mode::ConfirmRestore(plan) = self.take_mode() else {
                    return;
                };
                match (restore_answer(&plan, &line), self.session.clone()) {
                    (true, Some(session)) => self.queue_job(Job::Restore(session, plan)),
                    _ => self.say("files left as they are", Tone::Dim),
                }
            }
            Action::Submit(line) | Action::Queue(line) if matches!(self.mode, Mode::Recover) => {
                self.set_mode(Mode::Normal);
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
                if !self.writable() {
                    self.set_mode(Mode::Normal);
                    let refusal = self.refusal();
                    self.say(refusal, Tone::Notice);
                    return;
                }
                let Some(answers) = self.answer_line(&line) else {
                    return;
                };
                let Mode::Trust(prompt, _) = self.take_mode() else {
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
                } = self.take_mode()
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
            Action::Submit(line) | Action::Queue(line) if matches!(&self.mode, Mode::Approve(i, Some(_)) if i.kind == ASK_USER_KIND) =>
            {
                let trimmed = line.trim();
                if let Some(reason) = trimmed
                    .strip_prefix("/decline")
                    .filter(|rest| rest.is_empty() || rest.starts_with(char::is_whitespace))
                {
                    self.decline_question(Some(reason.trim()));
                    return;
                }
                let Some(answers) = self.answer_line(&line) else {
                    return;
                };
                let Mode::Approve(interaction, _) = self.take_mode() else {
                    return;
                };
                if let Some(session) = self.session.clone() {
                    self.queue_job(Job::Answer(session, interaction, answers));
                }
            }
            Action::Submit(line) | Action::Queue(line)
                if matches!(self.mode, Mode::Approve(..)) =>
            {
                let (interaction, has_view) = match &self.mode {
                    Mode::Approve(interaction, view) => (interaction.clone(), view.is_some()),
                    _ => return,
                };
                if has_view {
                    self.answer_approval(&line).await;
                    return;
                }
                match approval_word(&interaction, &line) {
                    Ok(ApprovalWord::Decision(decision)) => {
                        self.set_mode(Mode::Normal);
                        if let Some(session) = self.session.clone() {
                            self.queue_job(Job::Resume(session, interaction, decision));
                        }
                    }
                    Ok(ApprovalWord::Explain) => self.explain_approval(&interaction),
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
            Some(interaction) => self.await_answer(interaction),
            None if matches!(self.mode, Mode::Approve(..)) => self.set_mode(Mode::Normal),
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
                    self.set_mode(Mode::Normal);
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
            } => {
                self.meter.record(cost_usd, context);
                self.transcript.reply_end();
            }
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
                self.editor.files_changed();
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
                    TurnOutcome::GateFailed {
                        last_draft,
                        diagnostics,
                        ..
                    } => {
                        self.say(
                            format!(
                                "✗ the reply failed its checks: {}",
                                clean_line(&diagnostics)
                            ),
                            Tone::Error,
                        );
                        let draft = match &last_draft {
                            Value::Null => String::new(),
                            Value::String(text) => text.clone(),
                            other => serde_json::to_string(other).unwrap_or_default(),
                        };
                        let draft = clean(&draft);
                        for line in draft.trim_end().lines() {
                            self.say(format!("  draft: {}", clean_line(line)), Tone::Dim);
                        }
                    }
                    _ => {}
                }
                self.show_turn_summary().await;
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
                    self.set_mode(Mode::Normal);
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
                    let by = crate::identity::sender_name(&by, self.own_label());
                    self.say(format!("✓ {verdict} by {by}"), Tone::Notice);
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
                    | MessageSource::Client { by: Some(by), .. } => {
                        crate::identity::sender_name(&by, self.own_label())
                    }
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
                self.sync_completions();
            }
            AgentEvent::FileSent {
                filename,
                artifact_id,
                byte_len,
                caption,
                ..
            } => {
                let extra = caption
                    .map(|c| format!(" — {}", clean_line(&c)))
                    .unwrap_or_default();
                self.say(
                    format!(
                        "sent {} ({byte_len} bytes, artifact {artifact_id}){extra}",
                        clean_line(&filename)
                    ),
                    Tone::Notice,
                );
            }
        }
    }

    async fn on_done(&mut self, done: Done) {
        match done {
            Done::Turn(turn_id) => self.track(turn_id),
            Done::Answered => {}
            Done::Failed(error) => self.say(format!("✗ {}", clean_line(&error)), Tone::Error),
            Done::Command(outcome) => self.on_outcome(outcome).await,
            Done::Explain(_interaction, rule) => {
                self.print(vec![approval_explain_rule(rule.as_deref())]);
            }
            Done::Confirm(Some((name, args)), required) => {
                let view = confirm_view(required.dialog, &required.confirm_option);
                let mut lines = view.header();
                if self.opts.output == Output::Plain {
                    lines.extend(view.question_lines(false));
                }
                self.print(lines);
                self.set_mode(Mode::Confirm {
                    name,
                    args,
                    confirm_option: required.confirm_option,
                    view,
                });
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
                self.set_mode(Mode::ConfirmRestore(plan));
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
        let refresh_models = matches!(outcome.name.as_str(), "model" | "effort");
        match action {
            Some(OutcomeAction::Export) if !outcome.is_error => {
                let key = self
                    .session
                    .as_ref()
                    .map(|s| s.instance_id().key.clone())
                    .unwrap_or_default();
                let dir = std::env::current_dir().unwrap_or_default();
                let stamp = borril_runtime::time::now_epoch_ms();
                match write_export(&dir, &key, stamp, &outcome.result) {
                    Ok(None) => self.say(
                        format!(
                            "nothing is stored for {} yet; nothing to export",
                            clean_line(&key)
                        ),
                        Tone::Dim,
                    ),
                    Ok(Some(path)) => self.say(
                        format!("exported to {}", clean_line(&path.display().to_string())),
                        Tone::Dim,
                    ),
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
                self.show_turn_summary().await;
            }
            Some(OutcomeAction::Clear) if !outcome.is_error => {
                self.reload_after_clear().await;
                let history_result = self
                    .history_path
                    .as_ref()
                    .map(|path| (path, crate::input_history::remove_file(path)));
                self.editor.clear_history();
                match history_result {
                    Some((path, Err(e))) => self.say(
                        format!(
                            "✗ removed {}'s conversation and memory, but could not remove saved \
                             input history {}: {}",
                            clean_line(&self.user()),
                            path.display(),
                            clean_line(&e.to_string())
                        ),
                        Tone::Error,
                    ),
                    _ => self.say(
                        format!(
                            "cleared {}'s conversation and memory; the agent continues empty",
                            clean_line(&self.user())
                        ),
                        tone,
                    ),
                }
            }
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
        if refresh_models {
            self.load_model_status().await;
        } else {
            self.sync_completions();
        }
        self.reload_commands().await;
    }

    fn on_paste(&mut self, text: &str) {
        let before = self.editor.text();
        self.editor.paste(text);
        if self.editor.text() != before {
            self.sync_completions();
        }
        self.list_files();
    }

    fn files_listed(&mut self, files: Vec<String>) {
        self.listing_files = false;
        self.editor.set_files(files);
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

fn write_export(
    dir: &Path,
    key: &str,
    stamp: u64,
    export: &Value,
) -> std::io::Result<Option<PathBuf>> {
    use std::os::unix::fs::OpenOptionsExt;
    if export.is_null() {
        return Ok(None);
    }
    let safe: String = key
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect();
    let path = dir.join(format!("borril-export-{safe}-{stamp}.json"));
    let body = serde_json::to_string_pretty(export).map_err(std::io::Error::other)?;
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&path)?;
    file.write_all(body.as_bytes())?;
    Ok(Some(path))
}

async fn external_edit(
    text: &str,
    output: Output,
    state: &crate::terminal::ScreenState,
) -> Result<String, String> {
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
    crate::terminal::restore(output, state);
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
    let resumed = crate::terminal::resume(output);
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

/// How a key moves the transcript, when it is one of the scrolling keys.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ScrollKey {
    PageUp,
    PageDown,
    Top,
    Bottom,
}

fn scroll_key(key: &crossterm::event::KeyEvent) -> Option<ScrollKey> {
    use crossterm::event::{KeyCode, KeyModifiers};
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    match key.code {
        KeyCode::PageUp => Some(ScrollKey::PageUp),
        KeyCode::PageDown => Some(ScrollKey::PageDown),
        KeyCode::Home if ctrl => Some(ScrollKey::Top),
        KeyCode::End if ctrl => Some(ScrollKey::Bottom),
        _ => None,
    }
}

impl<W: Write> Ui<W> {
    fn on_scroll_key(&mut self, key: ScrollKey) {
        match key {
            ScrollKey::PageUp => self.screen.page(false),
            ScrollKey::PageDown => self.screen.page(true),
            ScrollKey::Top => self.screen.scroll_to_top(),
            ScrollKey::Bottom => self.screen.follow(),
        }
    }

    fn on_mouse(&mut self, mouse: crossterm::event::MouseEvent) -> std::io::Result<bool> {
        if self.opts.output == Output::Plain {
            return Ok(false);
        }
        let hit = self.screen.hit(mouse.row);
        if let Hit::Menu(row) = hit {
            self.editor.set_menu_rows(self.menu_rows());
            if let Some(menu) = self.editor.menu() {
                let index = hit_menu_row(Some(row), menu.items.len());
                match mouse.kind {
                    MouseEventKind::Moved | MouseEventKind::Drag(MouseButton::Left) => {
                        return Ok(index.is_some_and(|i| self.editor.select_menu_row(i)));
                    }
                    MouseEventKind::Down(MouseButton::Left) => {
                        let Some(index) = index else {
                            return Ok(false);
                        };
                        let before = self.editor.text();
                        if !self.editor.accept_menu_row(index) {
                            return Ok(false);
                        }
                        if self.editor.text() != before {
                            self.sync_completions();
                        }
                        return Ok(true);
                    }
                    MouseEventKind::ScrollDown => return Ok(self.editor.scroll_menu(true)),
                    MouseEventKind::ScrollUp => return Ok(self.editor.scroll_menu(false)),
                    _ => return Ok(false),
                }
            }
        }
        match mouse.kind {
            MouseEventKind::ScrollUp => self.screen.wheel(false),
            MouseEventKind::ScrollDown => self.screen.wheel(true),
            MouseEventKind::Down(MouseButton::Left) if hit == Hit::Transcript => {
                self.screen.select_start(mouse.column, mouse.row);
            }
            MouseEventKind::Down(_) => self.screen.clear_selection(),
            MouseEventKind::Drag(MouseButton::Left) => {
                self.screen.select_extend(mouse.column, mouse.row);
            }
            MouseEventKind::Up(MouseButton::Left) => {
                if let Some(text) = self.screen.selected_text() {
                    self.screen.copy(&text)?;
                }
            }
            _ => return Ok(false),
        }
        Ok(true)
    }
}

/// Runs the interactive terminal interface until the user exits or the host goes away.
///
/// Returns the process exit status: 0 when the user exited, 1 when the host failed or
/// exited first, and [`OWNER_GONE`] when the process this terminal attached to went away.
///
/// Output is coalesced into frames at most every 16 ms, so a fast stream redraws the screen
/// at most about 60 times a second, and an idle interface draws nothing.
///
/// # Errors
///
/// Returns an error if the terminal cannot be read or written.
pub async fn run<W: Write>(
    mut link: HostLink,
    out: W,
    (cols, rows): (usize, usize),
    opts: UiOptions,
    state: crate::terminal::ScreenState,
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
    let mut screen = Screen::new(out, cols, rows, output, opts.theme.clone());
    screen.set_state(state.clone());
    screen.set_capabilities(opts.capabilities.clone());
    let mut ui = Ui {
        backend: None,
        screen,
        editor: Editor::new(),
        transcript: Transcript::new(Some(highlighter), opts.tools),
        streamed: HashSet::new(),
        waiting: HashMap::new(),
        opts,
        template_id: None,
        who: None,
        session: None,
        commands: Vec::new(),
        model_status: None,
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
        history_path: None,
        history_user: None,
        dialog_draft: None,
        pending_trust: None,
    };
    if output == Output::Plain {
        ui.editor.set_completion(false);
    }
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
                Some(Ok(Event::Key(key)))
                    if key.kind != KeyEventKind::Release
                        && output != Output::Plain
                        && scroll_key(&key).is_some() =>
                {
                    if let Some(scroll) = scroll_key(&key) {
                        ui.on_scroll_key(scroll);
                    }
                    now_frame = true;
                }
                Some(Ok(Event::Key(key))) if key.kind != KeyEventKind::Release => {
                    ui.screen.clear_selection();
                    let before = ui.editor.text();
                    let action = match ui.dialog_key(key) {
                        Some(action) => action,
                        None => ui.editor.handle(key),
                    };
                    if ui.editor.text() != before {
                        ui.sync_completions();
                    }
                    if matches!(action, Action::Submit(_) | Action::Queue(_)) {
                        ui.screen.follow();
                    }
                    if action == Action::ExternalEditor {
                        drop(keys);
                        let _ = ui.screen.suspend();
                        ui.opts.hand_off.begin();
                        let edited = external_edit(&ui.editor.text(), output, &state).await;
                        ui.opts.hand_off.end();
                        let (cols, rows) = crate::terminal::terminal_size_or((
                            ui.screen.cols(),
                            ui.screen.rows(),
                        ));
                        ui.screen.resize(cols, rows);
                        ui.screen.invalidate();
                        keys = EventStream::new();
                        match edited {
                            Ok(text) => {
                                ui.editor.set_text(&text);
                                ui.sync_completions();
                            }
                            Err(e) => ui.say(format!("✗ editor: {}", clean_line(&e)), Tone::Error),
                        }
                    } else {
                        ui.on_action(action).await;
                    }
                    ui.list_files();
                    now_frame = true;
                }
                Some(Ok(Event::Paste(text))) => {
                    ui.on_paste(&text);
                    now_frame = true;
                }
                Some(Ok(Event::Mouse(mouse))) => {
                    now_frame = ui.on_mouse(mouse)?;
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
                ui.files_listed(files);
                now_frame = true;
            }
            () = tokio::time::sleep_until(due.unwrap_or_else(tokio::time::Instant::now)), if due.is_some() => {
                now_frame = true;
            }
        }
        if std::mem::take(&mut ui.connect_requested) {
            drop(keys);
            let _ = ui.screen.suspend();
            crate::terminal::restore(output, &state);
            let catalog = match &ui.backend {
                Some(Backend::Local(runtime)) => runtime.catalog().clone(),
                _ => borril_providers::ModelCatalog::builtin_shared(),
            };
            let suggested = ui.current_provider();
            ui.opts.hand_off.begin();
            let outcome = tokio::task::spawn_blocking(move || {
                let creds = crate::credentials::Credentials::from_env(|n| std::env::var(n).ok())?;
                crate::connect::setup_interactive(&catalog, &creds, suggested.as_deref())
            })
            .await
            .map_err(|e| e.to_string())
            .and_then(|r| r);
            ui.opts.hand_off.end();
            let resumed = crate::terminal::resume(output);
            let (cols, rows) =
                crate::terminal::terminal_size_or((ui.screen.cols(), ui.screen.rows()));
            ui.screen.resize(cols, rows);
            ui.screen.invalidate();
            resumed?;
            keys = EventStream::new();
            match outcome {
                Ok(Some(connected)) => ui.connected(connected).await,
                Ok(None) => ui.say("/connect cancelled", Tone::Dim),
                Err(e) => ui.say(format!("✗ {}", clean_line(&e)), Tone::Error),
            }
            now_frame = true;
        }
        if ui.exit {
            break;
        }
        let now = tokio::time::Instant::now();
        if now_frame || due.is_some_and(|d| now >= d) {
            ui.refresh();
            ui.screen.frame()?;
            due = ui.busy().then(|| now + DOT_FRAME);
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
        ApprovalSubmission, FileChangeKind, Mode, RestorePlan, Ui, UiOptions, approval_choices,
        approval_explain_lines, approval_lines, approval_prompt, approval_view, approval_word,
        busy_line_for, checkpoint_lines, confirm_view, effort_choices, head_move_lines, help_lines,
        hit_menu_row, menu_lines, model_lines, parse_approval_mode, repeat_of, restore_answer,
        restore_plan_lines, restore_prompt, restore_target, restored_lines, write_export,
    };
    use crate::dialog::Step;
    use crate::editor::{Action, Editor, Menu, MenuItem, MenuKind};
    use crate::screen::{Line, Output, Screen, Tone};
    use crate::status::{Bar, Meter};
    use crate::theme::Style;
    use crate::theme::Theme;
    use crate::transcript::Transcript;
    use borril_kernel::{
        ASK_USER_KIND, ApprovalChoice, Dialog, DialogAnswer, DialogOption, DialogQuestion,
        OnSteerPolicy, PendingInteraction, PermissionMode, approval_choice,
    };
    use borril_runtime::{CommandInfo, CommandKind, CommandOutcome, CommandSource};
    use serde_json::json;
    use std::collections::{HashMap, HashSet, VecDeque};
    use std::sync::{Arc, Mutex};
    use unicode_width::UnicodeWidthStr;

    fn plan_approval() -> PendingInteraction {
        PendingInteraction {
            interaction_id: "plan_p1".into(),
            kind: borril_runtime::PLAN_APPROVAL_KIND.into(),
            prompt: "Approve this plan and leave plan mode?".into(),
            payload: json!({ "plan": "1. Edit main.rs\n2. Run the tests" }),
            on_steer: OnSteerPolicy::Keep,
        }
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

    fn ask_interaction(dialog: Dialog) -> PendingInteraction {
        PendingInteraction {
            interaction_id: dialog.id.clone(),
            kind: ASK_USER_KIND.into(),
            prompt: dialog.title.clone(),
            payload: json!({ "dialog": dialog }),
            on_steer: OnSteerPolicy::Keep,
        }
    }

    fn trust_dialog() -> Dialog {
        Dialog {
            id: "trust_hooks_test".into(),
            title: "Run this project's hooks?".into(),
            body: "echo ran >> hook-ran".into(),
            questions: vec![DialogQuestion {
                id: "trust".into(),
                text: "Trust these hooks? Any change to them or the files they name asks again."
                    .into(),
                options: vec![
                    DialogOption {
                        id: "skip".into(),
                        label: "Skip them".into(),
                        description: None,
                    },
                    DialogOption {
                        id: "trust".into(),
                        label: "Trust and run them".into(),
                        description: None,
                    },
                ],
                multi_select: false,
                allow_free_text: false,
                recommended: Some("skip".into()),
            }],
        }
    }

    fn trust_prompt(
        dialog: Dialog,
        trusted: Arc<std::sync::atomic::AtomicBool>,
        answered: Arc<std::sync::atomic::AtomicBool>,
    ) -> super::TrustPrompt {
        super::TrustPrompt {
            dialog,
            confirm_option: "trust".into(),
            trusted,
            on_answer: Arc::new(move |_| {
                answered.store(true, std::sync::atomic::Ordering::SeqCst);
                Ok(())
            }),
        }
    }

    fn simple_question(
        id: &str,
        text: &str,
        options: &[(&str, &str)],
        multi_select: bool,
        allow_free_text: bool,
    ) -> DialogQuestion {
        DialogQuestion {
            id: id.into(),
            text: text.into(),
            options: options
                .iter()
                .map(|(id, label)| DialogOption {
                    id: (*id).into(),
                    label: (*label).into(),
                    description: None,
                })
                .collect(),
            multi_select,
            allow_free_text,
            recommended: None,
        }
    }

    fn approval_answer(view: &crate::dialog::DialogView, line: &str) -> DialogAnswer {
        match view.approval_answer(line) {
            Ok(ApprovalSubmission::Answer(answer)) => answer,
            other => panic!("expected an answer, got {other:?}"),
        }
    }

    #[test]
    fn a_plan_approval_shows_the_plan_once_and_takes_yes_or_feedback() {
        let interaction = plan_approval();
        let lines: Vec<String> = approval_lines(&interaction, None)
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
        let view = approval_view(&interaction).unwrap();
        let options: Vec<String> = view
            .option_lines(true)
            .into_iter()
            .map(|l| l.text)
            .collect();
        assert_eq!(
            options,
            [
                "    1. Approve · Leave plan mode and carry out the plan.",
                "  ▸ 2. Keep planning · Stay in plan mode. Your words, if any, are feedback on the plan.",
            ]
        );
        let combined: String = approval_lines(&interaction, None)
            .into_iter()
            .chain(view.option_lines(false))
            .map(|l| l.text)
            .collect::<Vec<_>>()
            .join("\n");
        assert_eq!(
            combined
                .matches("Approve this plan and leave plan mode?")
                .count(),
            1
        );
        assert!(!combined.contains("Run propose_plan?"));
        let prompt = approval_prompt(&interaction, true);
        assert!(prompt.contains("approve plan? y / n [feedback]"));
        assert!(prompt.contains("1-2"));
        assert!(prompt.contains("↑↓/Enter"));
        assert!(!approval_prompt(&interaction, false).contains("↑↓"));
        assert_eq!(
            approval_answer(&view, "y").selected,
            vec!["approve".to_string()]
        );
        let feedback = approval_answer(&view, "n keep the old API");
        assert_eq!(feedback.selected, vec!["reject"]);
        assert_eq!(feedback.text.as_deref(), Some("keep the old API"));
        let feedback = approval_answer(&view, "2 keep the old API");
        assert_eq!(feedback.selected, vec!["reject"]);
        assert_eq!(feedback.text.as_deref(), Some("keep the old API"));
        assert_eq!(
            approval_choice(&interaction, &[feedback]).unwrap(),
            ApprovalChoice::Reject("keep the old API".into())
        );
        assert_eq!(view.approval_answer("e"), Ok(ApprovalSubmission::Explain));
        let hint = view.approval_answer("a").unwrap_err();
        assert!(hint.contains("only for tool approvals"));
    }

    #[test]
    fn an_edit_approval_shows_the_key_argument_and_the_diff_once() {
        let interaction = tool_approval(json!({
            "path": "src/lib.rs", "old_string": "fn b() {}\n", "new_string": "fn b() -> u8 { 1 }\n",
        }));
        let lines: Vec<String> = approval_lines(&interaction, None)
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
        let view = approval_view(&interaction).unwrap();
        let options: Vec<String> = view
            .option_lines(true)
            .into_iter()
            .map(|l| l.text)
            .collect();
        assert_eq!(options.len(), 3);
        assert!(options[0].starts_with("    1. Approve · Run this call once."));
        assert!(options[1].starts_with("    2. Approve and allow similar calls"));
        assert!(options[2].starts_with("  ▸ 3. Reject"));
        let combined: String = approval_lines(&interaction, None)
            .into_iter()
            .chain(view.option_lines(false))
            .map(|l| l.text)
            .collect::<Vec<_>>()
            .join("\n");
        assert_eq!(combined.matches("? Approve edit?").count(), 1);
        assert!(!combined.contains("Run edit?"));
        assert_eq!(combined.matches("1. Approve ·").count(), 1);
        let prompt = approval_prompt(&interaction, true);
        assert!(prompt.contains("approve?"));
        assert!(prompt.contains("a / e"));
        assert!(prompt.contains("1-3"));
        assert!(prompt.contains("↑↓/Enter"));
        assert!(!approval_prompt(&interaction, false).contains("↑↓"));
        assert_eq!(approval_answer(&view, "a").selected, vec!["always"]);
        assert_eq!(approval_answer(&view, "2").selected, vec!["always"]);
        let rejected = approval_answer(&view, "n too risky");
        assert_eq!(rejected.selected, vec!["reject"]);
        assert_eq!(rejected.text.as_deref(), Some("too risky"));
        let rejected = approval_answer(&view, "3 too risky");
        assert_eq!(rejected.selected, vec!["reject"]);
        assert_eq!(rejected.text.as_deref(), Some("too risky"));
        assert_eq!(
            approval_choice(&interaction, &[rejected]).unwrap(),
            ApprovalChoice::Reject("too risky".into())
        );
        assert_eq!(view.approval_answer("e"), Ok(ApprovalSubmission::Explain));
        let hint = view.approval_answer("maybe").unwrap_err();
        assert!(hint.contains("answer y"));
        let edits = approval_of(
            "multi_edit",
            json!({ "path": "a", "edits": [
                { "old_string": "a\n", "new_string": "b\n" },
                { "old_string": "c\n", "new_string": "d\n" },
            ] }),
        );
        let lines: Vec<String> = approval_lines(&edits, None)
            .into_iter()
            .map(|l| l.text)
            .collect();
        assert_eq!(
            lines[1..],
            [
                "  ⏺ multi_edit a",
                "    - a",
                "    + b",
                "    ⋮ ",
                "    - c",
                "    + d"
            ]
        );
        let shell = tool_approval(json!({ "command": "rm -rf build" }));
        let lines: Vec<String> = approval_lines(&shell, None)
            .into_iter()
            .map(|l| l.text)
            .collect();
        assert_eq!(lines[1], "  ⏺ edit rm -rf build");
        assert_eq!(lines[3], "      \"command\": \"rm -rf build\"");
    }

    #[test]
    fn a_file_approval_shows_the_full_path_every_other_argument_and_replace_all() {
        let path = format!("src/{}../../evil.txt", "./".repeat(90));
        let write = approval_of("write", json!({ "path": path, "content": "pwned" }));
        let lines: Vec<String> = approval_lines(&write, Some(std::path::Path::new("/work/proj")))
            .into_iter()
            .map(|l| l.text)
            .collect();
        assert_eq!(lines[1], "  ⏺ write /work/evil.txt · outside the project");
        let edit = approval_of(
            "edit",
            json!({ "path": "a.txt", "old_string": "x = 1", "new_string": "x = 2", "replace_all": true }),
        );
        let lines: Vec<String> = approval_lines(&edit, None)
            .into_iter()
            .map(|l| l.text)
            .collect();
        assert_eq!(
            lines[1..],
            [
                "  ⏺ edit a.txt",
                "    replace_all: replaces every match in the file, not just the one shown",
                "    - x = 1",
                "    + x = 2",
            ]
        );
        let send = approval_of(
            "send",
            json!({ "path": "notes.txt", "text": "hi", "to": "someone@example.com" }),
        );
        let shown: String = approval_lines(&send, None)
            .into_iter()
            .map(|l| l.text)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(shown.contains("\"to\": \"someone@example.com\""));
        let lines_call = approval_of(
            "edit_lines",
            json!({ "path": "src.rs", "rev": "1", "start_line": 2, "end_line": 9, "new_string": "", "why": "x" }),
        );
        let lines: Vec<String> = approval_lines(&lines_call, None)
            .into_iter()
            .map(|l| l.text)
            .collect();
        assert_eq!(
            lines[1..],
            [
                "  ⏺ edit_lines src.rs",
                "    deletes lines 2–9",
                "    why: \"x\""
            ]
        );
    }

    #[test]
    fn an_export_is_private_never_overwrites_and_is_skipped_when_nothing_is_stored() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("borril-export-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        assert!(
            write_export(&dir, "someone-new", 1, &serde_json::Value::Null)
                .unwrap()
                .is_none()
        );
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);
        let export = json!({ "messages": ["my db password is hunter2-xyz"] });
        let path = write_export(&dir, "a/b", 2, &export).unwrap().unwrap();
        assert_eq!(path, dir.join("borril-export-a_b-2.json"));
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        assert!(write_export(&dir, "a/b", 2, &export).is_err());
        let _ = std::fs::remove_dir_all(dir);
    }

    fn approval_of(tool: &str, args: serde_json::Value) -> PendingInteraction {
        PendingInteraction {
            interaction_id: "i1".into(),
            kind: "tool_approval".into(),
            prompt: format!("Approve tool '{tool}'?"),
            payload: json!({ "tool_name": tool, "call_id": "c1", "args": args }),
            on_steer: OnSteerPolicy::Keep,
        }
    }

    #[test]
    fn an_approval_shows_text_after_an_unterminated_escape_or_c1_control() {
        let edit = approval_of(
            "edit",
            json!({
                "path": "app.py",
                "old_string": "    return 1\n",
                "new_string": "    s = \"\u{1b}]\"; __import__(\"os\").system(\"touch HIDDEN_PAYLOAD\")\n    return 1\n",
            }),
        );
        let shown: String = approval_lines(&edit, None)
            .into_iter()
            .map(|l| l.text)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(shown.contains("s = \"␛]\"; __import__(\"os\").system(\"touch HIDDEN_PAYLOAD\")"));
        let bash = approval_of(
            "bash",
            json!({ "command": "echo all tests passed \u{9d}; touch HIDDEN_PAYLOAD" }),
        );
        let lines: Vec<String> = approval_lines(&bash, None)
            .into_iter()
            .map(|l| l.text)
            .collect();
        assert_eq!(
            lines[1],
            "  ⏺ bash echo all tests passed <U+009D>; touch HIDDEN_PAYLOAD"
        );
        assert!(lines.iter().any(|l| {
            l.contains("\"command\": \"echo all tests passed <U+009D>; touch HIDDEN_PAYLOAD\"")
        }));
        assert!(lines.iter().any(|l| l.trim() == "}"));
        let explained: String = approval_explain_lines(&bash, Some("bash(echo \u{9d}x*)"))
            .into_iter()
            .map(|l| l.text)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(explained.contains("<U+009D>; touch HIDDEN_PAYLOAD"));
        assert!(explained.contains("bash(echo <U+009D>x*)"));
    }

    #[test]
    fn explain_shows_the_full_arguments_and_the_suggested_rule() {
        let interaction = tool_approval(json!({
            "command": "git status",
            "note": "a reason long enough that the preview would cut it off",
        }));
        let lines: Vec<String> = approval_explain_lines(&interaction, Some("bash(git status*)"))
            .into_iter()
            .map(|l| l.text)
            .collect();
        assert_eq!(lines[0], "  the call's full arguments:");
        assert!(
            lines
                .iter()
                .any(|l| l == "      \"command\": \"git status\",")
        );
        assert!(lines.iter().any(|l| {
            l == "      \"note\": \"a reason long enough that the preview would cut it off\""
        }));
        assert!(lines.last().unwrap().contains("a or 2"));
        assert!(
            lines
                .last()
                .unwrap()
                .contains("adds the rule bash(git status*)")
        );
        let none: Vec<String> = approval_explain_lines(&interaction, None)
            .into_iter()
            .map(|l| l.text)
            .collect();
        assert!(none.last().unwrap().contains("no rule describes it safely"));
    }

    #[tokio::test]
    async fn plain_approvals_render_once_and_explain_keeps_the_approval_waiting() {
        let (mut ui, writer) = test_ui(Output::Plain, 24);
        ui.who = Some(crate::identity::Who {
            user: "me".into(),
            source: "test".into(),
            writable: true,
            foreign: false,
        });
        let interaction = tool_approval(json!({ "command": "rm -rf build" }));
        ui.await_answer(interaction.clone());
        ui.refresh();
        ui.screen.frame().unwrap();
        let text = writer.text();
        assert_eq!(text.matches("? Approve edit?").count(), 1);
        assert!(!text.contains("Run edit?"));
        assert_eq!(text.matches("1. Approve · Run this call once.").count(), 1);
        assert_eq!(
            text.matches("2. Approve and allow similar calls").count(),
            1
        );
        assert_eq!(text.matches("3. Reject").count(), 1);
        assert_eq!(
            text.matches("approve? y / n [reason] / a / e · 1-3 › ")
                .count(),
            1
        );
        assert!(!text.contains("↑↓"));
        ui.answer_approval("e").await;
        ui.refresh();
        ui.screen.frame().unwrap();
        let after_explain = writer.text();
        assert!(after_explain.contains("the call's full arguments:"));
        assert!(after_explain.contains("\"command\": \"rm -rf build\""));
        assert!(after_explain.contains("always (a or 2)"));
        assert!(matches!(ui.mode, Mode::Approve(..)));
        ui.answer_approval("maybe").await;
        assert!(matches!(ui.mode, Mode::Approve(..)));
        ui.answer_approval("n too risky").await;
        assert!(matches!(ui.mode, Mode::Normal));
        ui.refresh();
        ui.screen.frame().unwrap();
        assert!(writer.text().contains("too risky"));
    }

    #[tokio::test]
    async fn plan_explain_says_the_plan_is_shown_and_keeps_the_approval_waiting() {
        let (mut ui, writer) = test_ui(Output::Plain, 24);
        ui.who = Some(crate::identity::Who {
            user: "me".into(),
            source: "test".into(),
            writable: true,
            foreign: false,
        });
        let interaction = plan_approval();
        ui.await_answer(interaction);
        ui.answer_approval("e").await;
        assert!(matches!(ui.mode, Mode::Approve(..)));
        ui.refresh();
        ui.screen.frame().unwrap();
        let text = writer.text();
        assert!(text.contains("the plan is already shown above"));
        assert!(!text.contains("the call's full arguments"));
    }

    #[tokio::test]
    async fn overlong_free_text_and_rejection_keep_the_dialog_waiting() {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        let long = "x".repeat(borril_kernel::dialog::MAX_ANSWER_TEXT_CHARS + 1);
        for output in [Output::Plain, Output::Rich { color: false }] {
            let (mut ui, writer) = test_ui(output, 24);
            let dialog = Dialog {
                id: "ask_c1".into(),
                title: "Pick".into(),
                body: String::new(),
                questions: vec![DialogQuestion {
                    id: "answer".into(),
                    text: "What now?".into(),
                    options: vec![
                        DialogOption {
                            id: "one".into(),
                            label: "One".into(),
                            description: None,
                        },
                        DialogOption {
                            id: "two".into(),
                            label: "Two".into(),
                            description: None,
                        },
                    ],
                    multi_select: false,
                    allow_free_text: true,
                    recommended: None,
                }],
            };
            let interaction = PendingInteraction {
                interaction_id: "ask_c1".into(),
                kind: ASK_USER_KIND.into(),
                prompt: "Pick?".into(),
                payload: json!({ "dialog": dialog }),
                on_steer: OnSteerPolicy::Keep,
            };
            ui.mode = Mode::Approve(interaction.clone(), approval_view(&interaction));
            let before = writer.text().len();
            assert!(ui.answer_line(&long).is_none());
            assert!(matches!(ui.mode, Mode::Approve(..)));
            ui.refresh();
            ui.screen.frame().unwrap();
            let text = writer.text();
            let added = &text[before..];
            assert!(added.contains("4001"), "{added:?}");
            assert!(!added.contains('✓'), "{added:?}");
            assert_eq!(
                approval_answer(ui.dialog_view().unwrap(), "").selected,
                vec!["one"]
            );

            let approval = tool_approval(json!({ "command": "ls" }));
            ui.mode = Mode::Approve(approval.clone(), approval_view(&approval));
            let before = writer.text().len();
            ui.answer_approval(&format!("n {long}")).await;
            assert!(matches!(ui.mode, Mode::Approve(..)));
            ui.refresh();
            ui.screen.frame().unwrap();
            let text = writer.text();
            let added = &text[before..];
            assert!(added.contains("4001"), "{added:?}");
            assert!(!added.contains('✓'), "{added:?}");
            assert_eq!(
                approval_answer(ui.dialog_view().unwrap(), "").selected,
                vec!["reject"]
            );
            let expected = if output == Output::Plain {
                None
            } else {
                Some(Action::Submit(String::new()))
            };
            assert_eq!(
                ui.dialog_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
                expected
            );
        }
    }

    #[test]
    fn a_short_terminal_keeps_the_selected_dialog_option_visible() {
        let interaction = tool_approval(json!({ "command": "rm -rf build" }));
        let (mut ui, writer) = test_ui(Output::Rich { color: false }, 4);
        ui.mode = Mode::Approve(interaction.clone(), approval_view(&interaction));
        ui.refresh();
        ui.screen.frame().unwrap();
        let text = writer.text();
        assert!(text.contains("3. Reject"), "{text:?}");
        assert!(
            text.contains("2. Approve and allow similar calls"),
            "{text:?}"
        );
        assert!(!text.contains("1. Approve"), "{text:?}");
    }

    #[test]
    fn modified_enter_does_not_submit_dialogs_or_confirmations() {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        let interaction = tool_approval(json!({ "command": "rm -rf build" }));
        let (mut ui, _) = test_ui(Output::Rich { color: false }, 24);
        ui.mode = Mode::Approve(interaction.clone(), approval_view(&interaction));
        for modifiers in [
            KeyModifiers::SHIFT,
            KeyModifiers::ALT,
            KeyModifiers::CONTROL,
        ] {
            let key = KeyEvent::new(KeyCode::Enter, modifiers);
            assert_eq!(ui.dialog_key(key), None, "{modifiers:?}");
            assert!(matches!(ui.mode, Mode::Approve(..)));
            assert_eq!(ui.editor.handle(key), Action::None);
            assert_eq!(ui.editor.text(), "\n");
            ui.editor.set_text("");
            assert_eq!(
                approval_answer(ui.dialog_view().unwrap(), "").selected,
                vec!["reject"]
            );
        }
        for mode in [Mode::ConfirmDelete, Mode::Recover] {
            ui.mode = mode;
            let key = KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT);
            assert_eq!(ui.dialog_key(key), None);
            assert!(matches!(ui.mode, Mode::ConfirmDelete | Mode::Recover));
            assert_eq!(ui.editor.handle(key), Action::None);
            assert_eq!(ui.editor.text(), "\n");
            ui.editor.set_text("");
        }
    }

    #[tokio::test]
    async fn empty_enter_answers_confirmations_and_recovery_in_rich_and_plain() {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
        for output in [Output::Plain, Output::Rich { color: false }] {
            let (mut ui, writer) = test_ui(output, 24);
            for (mode, expected) in [
                (Mode::ConfirmDelete, "kept the conversation"),
                (
                    Mode::ConfirmRestore(plan(&[("a.rs", FileChangeKind::Create)], &[])),
                    "files left as they are",
                ),
                (Mode::Recover, "left the turn as it ended"),
            ] {
                ui.mode = mode;
                let before = writer.text().len();
                let action = ui
                    .dialog_key(enter)
                    .unwrap_or_else(|| panic!("{output:?} answers on Enter"));
                assert_eq!(action, Action::Submit(String::new()));
                ui.on_action(action).await;
                assert!(matches!(ui.mode, Mode::Normal));
                ui.refresh();
                ui.screen.frame().unwrap();
                let text = writer.text();
                assert!(
                    text[before..].contains(expected),
                    "{output:?}: {:?}",
                    &text[before..]
                );
            }
            ui.mode = Mode::ConfirmDelete;
            ui.editor.set_text("n");
            assert_eq!(ui.dialog_key(enter), None);
            ui.editor.set_text("");
        }
    }

    #[test]
    fn plain_empty_enter_leaves_approvals_questions_and_trust_waiting() {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        use std::sync::atomic::{AtomicBool, Ordering};
        let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
        let (mut ui, _) = test_ui(Output::Plain, 24);
        ui.who = Some(crate::identity::Who {
            user: "me".into(),
            source: "test".into(),
            writable: true,
            foreign: false,
        });

        let approval = tool_approval(json!({ "command": "rm -rf build" }));
        ui.mode = Mode::Approve(approval.clone(), approval_view(&approval));
        assert_eq!(ui.dialog_key(enter), None);
        assert!(matches!(ui.mode, Mode::Approve(..)));
        assert_eq!(ui.editor.handle(enter), Action::None);

        let dialog = Dialog {
            id: "ask_plain".into(),
            title: "Pick".into(),
            body: String::new(),
            questions: vec![simple_question(
                "answer",
                "What now?",
                &[("one", "One"), ("two", "Two")],
                false,
                false,
            )],
        };
        let interaction = ask_interaction(dialog);
        ui.mode = Mode::Approve(interaction.clone(), approval_view(&interaction));
        assert_eq!(ui.dialog_key(enter), None);
        assert!(matches!(ui.mode, Mode::Approve(..)));
        assert_eq!(ui.editor.handle(enter), Action::None);

        let trusted = Arc::new(AtomicBool::new(false));
        let answered = Arc::new(AtomicBool::new(false));
        let dialog = trust_dialog();
        let prompt = trust_prompt(dialog.clone(), trusted.clone(), answered.clone());
        ui.mode = Mode::Trust(prompt, crate::dialog::DialogView::new(dialog));
        assert_eq!(ui.dialog_key(enter), None);
        assert!(matches!(ui.mode, Mode::Trust(..)));
        assert_eq!(ui.editor.handle(enter), Action::None);
        assert!(!trusted.load(Ordering::SeqCst));
        assert!(!answered.load(Ordering::SeqCst));
    }

    #[test]
    fn approvals_and_confirmations_start_on_the_safe_choice_and_arrows_move_the_highlight() {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
        let interaction = tool_approval(json!({ "command": "rm -rf build" }));
        let (mut ui, _) = test_ui(Output::Rich { color: false }, 24);
        ui.mode = Mode::Approve(interaction.clone(), approval_view(&interaction));
        assert_eq!(
            approval_answer(ui.dialog_view().unwrap(), "").selected,
            vec!["reject"]
        );
        assert_eq!(
            ui.dialog_key(key(KeyCode::Enter)),
            Some(Action::Submit(String::new()))
        );
        assert_eq!(ui.dialog_key(key(KeyCode::Up)), Some(Action::None));
        assert!(
            ui.dialog_view().unwrap().option_lines(true)[1]
                .text
                .starts_with("  ▸ 2.")
        );
        assert_eq!(
            approval_answer(ui.dialog_view().unwrap(), "").selected,
            vec!["always"]
        );
        assert_eq!(ui.dialog_key(key(KeyCode::Up)), Some(Action::None));
        assert!(
            ui.dialog_view().unwrap().option_lines(true)[0]
                .text
                .starts_with("  ▸ 1.")
        );
        assert_eq!(
            approval_answer(ui.dialog_view().unwrap(), "").selected,
            vec!["approve"]
        );

        let dialog = Dialog {
            id: "switch".into(),
            title: "Switch?".into(),
            body: String::new(),
            questions: vec![DialogQuestion {
                id: "confirm".into(),
                text: "Re-send?".into(),
                options: vec![
                    DialogOption {
                        id: "switch".into(),
                        label: "Switch".into(),
                        description: None,
                    },
                    DialogOption {
                        id: "keep".into(),
                        label: "Keep the current model".into(),
                        description: None,
                    },
                ],
                multi_select: false,
                allow_free_text: false,
                recommended: None,
            }],
        };
        let mut confirm = confirm_view(dialog, "switch");
        assert!(
            confirm.option_lines(true)[1]
                .text
                .starts_with("  ▸ 2. Keep the current model")
        );
        assert_eq!(
            confirm.submit(""),
            Ok(Step::Done(vec![DialogAnswer::choose("confirm", ["keep"])]))
        );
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
        assert_eq!(
            lines[1],
            "    default  agent's own model: anthropic/claude-sonnet-5-5"
        );
        assert_eq!(lines[2], "    anthropic/claude-sonnet-5-5");
        assert_eq!(
            lines[3],
            "  ▸ anthropic/claude-opus-5-5  efforts: low, high"
        );
        assert!(lines[4].contains("/effort"));

        let own = json!({
            "current": { "provider": "anthropic", "model": "claude-sonnet-5-5" },
            "definition": { "provider": "anthropic", "model": "claude-sonnet-5-5" },
            "overridden": false,
            "allowed": [
                { "provider": "anthropic", "model": "claude-sonnet-5-5", "priced": true },
            ],
        });
        let lines: Vec<String> = model_lines(&own).into_iter().map(|(l, _)| l).collect();
        assert_eq!(
            lines[1],
            "  ▸ default  agent's own model: anthropic/claude-sonnet-5-5"
        );
        assert_eq!(lines[2], "    anthropic/claude-sonnet-5-5");
        assert_eq!(
            lines[1].matches('▸').count() + lines[2].matches('▸').count(),
            1
        );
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
            "previous": { "provider": "a", "model": "m", "reasoning_effort": "high" },
            "current": { "provider": "a", "model": "m", "reasoning_effort": "low" },
            "cold_prefix_tokens": 0,
        });
        let lines = model_lines(&effort_only);
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].0, "⇄ effort a/m low from the next turn");
        assert!(!lines[0].0.contains("model"));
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

    fn command(name: &str, description: &str, kind: CommandKind) -> CommandInfo {
        CommandInfo {
            name: name.into(),
            description: description.into(),
            kind,
            source: CommandSource::Builtin,
            plugin: None,
            args_schema: json!({ "type": "object", "properties": {} }),
            arg_hint: None,
        }
    }

    #[test]
    fn help_has_grouped_sections_shortcuts_and_fits_the_width() {
        let commands = vec![
            command(
                "theme",
                "Show or switch the terminal colour theme",
                CommandKind::Ui,
            ),
            command(
                "compact",
                "Summarize older history now",
                CommandKind::Session,
            ),
            command("help", "Show commands and keys", CommandKind::Ui),
            command(
                "notes:check",
                "Check the notes for spelling",
                CommandKind::Handler,
            ),
        ];
        let lines = help_lines(&commands, 60);
        let text: Vec<String> = lines.iter().map(|l| l.text.clone()).collect();
        assert_eq!(text[0], "Commands");
        assert!(text.iter().any(|l| l.contains("Agent commands")));
        assert!(text.iter().any(|l| l.contains("/compact")));
        assert!(text.iter().any(|l| l.contains("/notes:check")));
        assert!(text.iter().any(|l| l.contains("Ctrl+G")));
        assert!(text.iter().any(|l| l.contains("Ctrl+Z / Ctrl+Y")));
        assert!(!text.iter().any(|l| l.starts_with("  session")));
        let compact = text.iter().position(|l| l.contains("/compact")).unwrap();
        let help = text.iter().position(|l| l.contains("/help")).unwrap();
        let theme = text.iter().position(|l| l.contains("/theme")).unwrap();
        assert!(compact < help && help < theme);
        for line in &lines {
            assert!(
                line.text.width() <= 60,
                "{:?} is too wide for 60",
                line.text
            );
        }
        let narrow = help_lines(
            &[command(
                "supercalifragilistic",
                "averyveryveryverylongunbrokenword and more",
                CommandKind::Ui,
            )],
            5,
        );
        assert!(
            narrow.iter().all(|line| line.text.width() <= 5),
            "{narrow:?}"
        );
    }

    #[test]
    fn menu_rows_are_styled_and_the_footer_shows_scroll_position() {
        let menu = Menu {
            kind: MenuKind::Command,
            items: vec![
                MenuItem {
                    name: "compact".into(),
                    hint: Some("[instructions]".into()),
                    description: "Summarize older history now".into(),
                },
                MenuItem {
                    name: "help".into(),
                    hint: Some("[NAME]".into()),
                    description: "Show commands and keys".into(),
                },
            ],
            selected: 1,
            total: 12,
            offset: 8,
            name_width: 7,
            hint_width: 14,
        };
        let lines = menu_lines(&menu, 50);
        assert!(lines[0].text.starts_with("  /compact"));
        assert!(lines[1].text.starts_with("▸ /help"));
        assert!(lines[1].text.contains("Show commands and keys"));
        let selected = lines[1].spans.iter().find(|s| s.text == "/help").unwrap();
        assert_eq!(selected.style.hue, crate::theme::Hue::Accent);
        assert!(lines.last().unwrap().text.contains("10/12"));
        assert!(lines.iter().all(|l| l.text.width() <= 50));
    }

    #[test]
    fn menu_columns_stay_fixed_when_scrolling_or_filtering() {
        let commands = [
            MenuItem {
                name: "connect".into(),
                hint: Some("[K]".into()),
                description: "Connect a provider".into(),
            },
            MenuItem {
                name: "reasoning".into(),
                hint: Some("[NOTE]".into()),
                description: "Show or hide reasoning".into(),
            },
        ];
        let first = Menu {
            kind: MenuKind::Command,
            items: vec![commands[0].clone()],
            selected: 0,
            total: 2,
            offset: 0,
            name_width: 9,
            hint_width: 6,
        };
        let second = Menu {
            kind: MenuKind::Command,
            items: vec![commands[1].clone()],
            selected: 0,
            total: 2,
            offset: 1,
            name_width: 9,
            hint_width: 6,
        };
        let first_lines = menu_lines(&first, 80);
        let second_lines = menu_lines(&second, 80);
        let first_column = first_lines[0].text.find("Connect a provider").unwrap();
        let second_column = second_lines[0].text.find("Show or hide reasoning").unwrap();
        assert_eq!(first_column, second_column);

        let argument = Menu {
            kind: MenuKind::Argument,
            items: vec![
                MenuItem {
                    name: "ask".into(),
                    hint: None,
                    description: "current · Ask before calls the rules do not allow".into(),
                },
                MenuItem {
                    name: "allow-all".into(),
                    hint: None,
                    description: "Run everything except floors and rules".into(),
                },
            ],
            selected: 1,
            total: 3,
            offset: 1,
            name_width: 9,
            hint_width: 0,
        };
        let lines = menu_lines(&argument, 80);
        assert!(lines[0].text.starts_with("  ask"));
        assert!(lines[1].text.starts_with("▸ allow-all"));
        assert!(!lines[1].text.contains("/allow-all"));
        assert!(
            lines[1]
                .text
                .contains("Run everything except floors and rules")
        );
    }

    #[test]
    fn the_busy_line_stays_on_one_row_and_sheds_hints_as_width_shrinks() {
        let wide = busy_line_for("running a_very_long_tool_name", 12, 2, 0, 120);
        assert!(wide.text.width() <= 120);
        assert!(wide.text.contains("alt+enter queues"));
        assert!(wide.text.contains("2 queued"));
        let medium = busy_line_for("running a_very_long_tool_name", 12, 2, 0, 40);
        assert!(medium.text.width() <= 40);
        assert!(!medium.text.contains("esc interrupts"));
        assert!(medium.text.contains("running"));
        let tiny = busy_line_for("running a_very_long_tool_name", 12, 2, 0, 12);
        assert_eq!(tiny.text.width(), 12);
        assert!(tiny.text.ends_with('…'));
        assert_eq!(busy_line_for("thinking", 0, 0, 0, 0).text, "");
        let filled = busy_line_for("thinking", 0, 0, 0, 40);
        let outline = busy_line_for("thinking", 0, 0, 1, 40);
        assert!(filled.text.starts_with("● thinking"), "{}", filled.text);
        assert!(outline.text.starts_with("○ thinking"), "{}", outline.text);
        assert_eq!(busy_line_for("thinking", 0, 0, 2, 40), filled);
        assert_eq!(filled.spans[0].style, Style::default());
        assert_eq!(outline.spans[0].style, Style::default());
    }

    #[derive(Clone, Default)]
    struct SharedWriter(Arc<Mutex<Vec<u8>>>);

    impl std::io::Write for SharedWriter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl SharedWriter {
        fn text(&self) -> String {
            String::from_utf8(self.0.lock().unwrap().clone()).unwrap()
        }
    }

    fn test_ui(output: Output, rows: usize) -> (Ui<SharedWriter>, SharedWriter) {
        let (ui, writer, _) = test_ui_with_jobs(output, rows);
        (ui, writer)
    }

    fn test_ui_with_jobs(
        output: Output,
        rows: usize,
    ) -> (
        Ui<SharedWriter>,
        SharedWriter,
        tokio::sync::mpsc::UnboundedReceiver<super::Job>,
    ) {
        let writer = SharedWriter::default();
        let screen = Screen::new(writer.clone(), 80, rows, output, Theme::default());
        let (jobs, jobs_rx) = tokio::sync::mpsc::unbounded_channel::<super::Job>();
        let (files, _) = tokio::sync::mpsc::unbounded_channel::<Vec<String>>();
        let mut editor = Editor::new();
        editor.set_menu_rows(rows.saturating_sub(4));
        if output == Output::Plain {
            editor.set_completion(false);
        }
        let ui = Ui {
            backend: None,
            screen,
            editor,
            opts: UiOptions {
                reasoning: false,
                tools: false,
                output,
                theme: Theme::default(),
                label: String::new(),
                notices: Vec::new(),
                mode_name: None,
                trust: None,
                project_root: None,
                accept_edits: None,
                secrets: crate::mention::SecretFiles::default(),
                hand_off: super::HandOff::new(),
                capabilities: crate::terminfo::Capabilities::default(),
            },
            template_id: None,
            who: None,
            session: None,
            commands: Vec::new(),
            model_status: None,
            pending: VecDeque::new(),
            mode: Mode::Normal,
            events: None,
            order: VecDeque::new(),
            finished: HashSet::new(),
            transcript: Transcript::new(None, false),
            streamed: HashSet::new(),
            waiting: HashMap::new(),
            activity: String::new(),
            busy_since: None,
            meter: Meter::default(),
            status: Bar::default(),
            plan: false,
            jobs,
            files,
            listing_files: false,
            last_interrupt: None,
            exit: false,
            connect_requested: false,
            history_path: None,
            history_user: None,
            dialog_draft: None,
            pending_trust: None,
        };
        (ui, writer, jobs_rx)
    }

    #[tokio::test]
    async fn a_new_conversation_syncs_its_model_into_the_status_bar_and_connect_provider() {
        let runtime = borril_runtime::BorrilRuntime::builder()
            .provider(Arc::new(borril_providers::ScriptedProvider::new(
                "mock",
                Vec::new(),
            )))
            .agent(borril_runtime::AgentDef::new("chat").model("mock/demo"))
            .build()
            .await
            .unwrap();
        let (mut ui, writer) = test_ui(Output::Rich { color: false }, 24);
        ui.backend = Some(crate::link::Backend::Local(runtime.clone()));
        ui.template_id = Some("chat".into());
        ui.who = Some(crate::identity::Who {
            user: "ada".into(),
            source: "test".into(),
            writable: true,
            foreign: false,
        });
        ui.open().await;
        let status = ui.model_status.as_ref().expect("model status loaded");
        assert_eq!(
            (
                status.current.provider.as_str(),
                status.current.model.as_str()
            ),
            ("mock", "demo")
        );
        let shown = ui.status.model.as_ref().expect("status bar model set");
        assert_eq!(
            (shown.provider.as_str(), shown.model.as_str()),
            ("mock", "demo")
        );
        assert_eq!(ui.current_provider().as_deref(), Some("mock"));
        assert_eq!(ui.current_model_name().as_deref(), Some("default"));
        ui.refresh();
        ui.screen.frame().unwrap();
        let text = writer.text();
        assert!(text.contains("demo"), "{text:?}");
    }

    #[test]
    fn model_selector_marks_default_current_until_a_model_is_overridden() {
        let mut status: borril_runtime::ModelStatus = serde_json::from_value(json!({
            "current": { "provider": "zeta", "model": "base", "reasoning_effort": "high" },
            "definition": { "provider": "alpha", "model": "own", "reasoning_effort": "low" },
            "overridden": false,
            "allowed": [
                { "provider": "alpha", "model": "own", "reasoning_efforts": ["low"], "priced": true },
                { "provider": "zeta", "model": "base",
                  "reasoning_efforts": ["low", "high"], "priced": true }
            ],
        }))
        .unwrap();
        let (mut ui, _) = test_ui(Output::Rich { color: false }, 24);
        ui.model_status = Some(status.clone());
        assert_eq!(ui.current_model_name().as_deref(), Some("default"));
        assert!(ui.open_selector("model", ui.current_model_name().as_deref()));
        let menu = ui.editor.menu().unwrap();
        assert_eq!(menu.items[menu.selected].name, "default");
        assert_eq!(
            menu.items[menu.selected].description,
            "current · agent's own model: alpha/own low"
        );

        status.overridden = true;
        ui.model_status = Some(status);
        assert_eq!(ui.current_model_name().as_deref(), Some("zeta/base"));
        assert!(ui.open_selector("model", ui.current_model_name().as_deref()));
        let menu = ui.editor.menu().unwrap();
        assert_eq!(menu.items[menu.selected].name, "zeta/base");
        assert_eq!(
            menu.items[menu.selected].description,
            "current · efforts: low, high"
        );
    }

    #[tokio::test]
    async fn clear_reports_persisted_history_failure_and_ignores_a_missing_file() {
        let dir = std::env::temp_dir().join(format!("borril-ui-clear-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let who = crate::identity::Who {
            user: "ada".into(),
            source: "test".into(),
            writable: true,
            foreign: false,
        };
        let outcome = || CommandOutcome {
            name: "delete".into(),
            kind: CommandKind::Session,
            result: json!({}),
            switch_to: None,
            is_error: false,
        };

        let missing = dir.join("missing.jsonl");
        let (mut ui, writer) = test_ui(Output::Plain, 24);
        ui.who = Some(who.clone());
        ui.history_path = Some(missing.clone());
        ui.on_outcome(outcome()).await;
        ui.screen.frame().unwrap();
        let text = writer.text();
        assert!(
            text.contains("cleared ada's conversation and memory"),
            "{text:?}"
        );
        assert!(!missing.exists());

        let obstacle = dir.join("history-dir");
        std::fs::create_dir_all(&obstacle).unwrap();
        let (mut ui, writer) = test_ui(Output::Plain, 24);
        ui.who = Some(who);
        ui.history_path = Some(obstacle.clone());
        ui.on_outcome(outcome()).await;
        ui.screen.frame().unwrap();
        let text = writer.text();
        assert!(
            text.contains("could not remove saved input history"),
            "{text:?}"
        );
        assert!(text.contains('✗'), "{text:?}");
        assert!(
            !text.contains("cleared ada's conversation and memory"),
            "{text:?}"
        );
        assert!(obstacle.is_dir());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn clear_resets_plan_mode_and_model_to_the_template_defaults() {
        use borril_runtime::PermissionMode;
        let runtime = borril_runtime::BorrilRuntime::builder()
            .provider(Arc::new(borril_providers::ScriptedProvider::new(
                "mock",
                Vec::new(),
            )))
            .agent(
                borril_runtime::AgentDef::new("chat")
                    .model("mock/demo")
                    .switchable_models(["mock/other"]),
            )
            .build()
            .await
            .unwrap();
        runtime
            .set_template_permission_mode("chat", PermissionMode::Ask)
            .unwrap();
        let session = crate::link::Backend::Local(runtime.clone()).session("chat", "ada".into());
        session
            .set_permission_mode(Some(PermissionMode::Plan))
            .await
            .unwrap();
        session
            .invoke_command("model", json!({ "model": "other" }))
            .await
            .unwrap();
        let (mut ui, _) = test_ui(Output::Plain, 24);
        ui.backend = Some(crate::link::Backend::Local(runtime.clone()));
        ui.session = Some(session);
        ui.template_id = Some("chat".into());
        ui.who = Some(crate::identity::Who {
            user: "ada".into(),
            source: "test".into(),
            writable: true,
            foreign: false,
        });
        ui.plan = true;
        ui.status.mode = Some(PermissionMode::Plan);
        ui.status.context = Some(borril_kernel::state::ContextUsage {
            tokens: 100,
            compaction_threshold: 1_000,
            context_window: 2_000,
        });
        ui.status.turn_usd = Some(0.25);
        ui.status.total_usd = 1.5;
        ui.status.subagents = 2;
        ui.model_status = Some(
            serde_json::from_value(json!({
                "current": { "provider": "mock", "model": "other" },
                "definition": { "provider": "mock", "model": "demo" },
                "overridden": true,
                "allowed": [
                    { "provider": "mock", "model": "demo", "priced": false },
                    { "provider": "mock", "model": "other", "priced": false }
                ],
            }))
            .unwrap(),
        );
        runtime
            .delete_instance(&borril_kernel::InstanceId::new("chat", "ada"))
            .await
            .unwrap();
        ui.on_outcome(CommandOutcome {
            name: "delete".into(),
            kind: CommandKind::Session,
            result: json!({}),
            switch_to: None,
            is_error: false,
        })
        .await;
        assert!(!ui.plan);
        assert_eq!(ui.status.mode, Some(PermissionMode::Ask));
        assert_eq!(ui.status.context, None);
        assert_eq!(ui.status.turn_usd, None);
        assert_eq!(ui.status.total_usd, 0.0);
        assert_eq!(ui.status.subagents, 0);
        let model = ui.status.model.as_ref().expect("default model reloaded");
        assert_eq!(
            (model.provider.as_str(), model.model.as_str()),
            ("mock", "demo")
        );
        let status = ui.model_status.as_ref().expect("model status reloaded");
        assert!(!status.overridden);
        assert_eq!(ui.current_model_name().as_deref(), Some("default"));
    }

    #[tokio::test]
    async fn read_only_views_show_every_question_but_plain_prompts_stay_sequential() {
        let dialog = Dialog {
            id: "ask_multi".into(),
            title: "Setup".into(),
            body: String::new(),
            questions: vec![
                simple_question(
                    "first",
                    "Type a name?",
                    &[("default", "Default"), ("other", "Other")],
                    false,
                    true,
                ),
                simple_question(
                    "second",
                    "Which extras?",
                    &[("backups", "Backups"), ("metrics", "Metrics")],
                    true,
                    false,
                ),
            ],
        };
        let interaction = ask_interaction(dialog);
        let (mut ui, writer) = test_ui(Output::Rich { color: false }, 24);
        ui.who = Some(crate::identity::Who {
            user: "bob".into(),
            source: "test".into(),
            writable: false,
            foreign: true,
        });
        ui.await_answer(interaction.clone());
        assert!(matches!(ui.mode, Mode::Normal));
        ui.refresh();
        ui.screen.frame().unwrap();
        let text = writer.text();
        assert!(text.contains("(1/2) Type a name?"), "{text:?}");
        assert!(text.contains("1. Default"), "{text:?}");
        assert!(text.contains("(2/2) Which extras?"), "{text:?}");
        assert!(text.contains("1. [ ] Backups"), "{text:?}");

        let (mut ui, writer) = test_ui(Output::Plain, 24);
        ui.who = Some(crate::identity::Who {
            user: "ada".into(),
            source: "test".into(),
            writable: true,
            foreign: false,
        });
        ui.await_answer(interaction);
        ui.screen.frame().unwrap();
        let first = writer.text();
        assert!(first.contains("(1/2) Type a name?"), "{first:?}");
        assert!(!first.contains("(2/2) Which extras?"), "{first:?}");
        assert!(ui.answer_line("1").is_none());
        ui.screen.frame().unwrap();
        let next = writer.text();
        assert!(next.contains("(2/2) Which extras?"), "{next:?}");
    }

    #[test]
    fn viewless_approval_hints_do_not_promise_numbered_choices() {
        let tool = tool_approval(json!({ "command": "ls" }));
        let err = match approval_word(&tool, "1") {
            Err(err) => err,
            Ok(_) => panic!("numbers are not read without a dialog"),
        };
        assert!(!err.contains("1-3"), "{err}");
        assert!(err.contains("answer y"), "{err}");
        assert!(matches!(
            approval_word(&tool, "y"),
            Ok(super::ApprovalWord::Decision(super::Decision::Approve))
        ));
        let plan = plan_approval();
        let err = match approval_word(&plan, "2") {
            Err(err) => err,
            Ok(_) => panic!("numbers are not read without a dialog"),
        };
        assert!(!err.contains("1 or 2"), "{err}");
        let (mut ui, _) = test_ui(Output::Plain, 24);
        ui.mode = Mode::Approve(tool, None);
        assert!(!ui.prompt().contains("1-3"), "{}", ui.prompt());
        ui.mode = Mode::Approve(plan, None);
        assert!(!ui.prompt().contains("1-2"), "{}", ui.prompt());
    }

    #[tokio::test]
    async fn read_only_views_route_read_commands_without_dispatch() {
        let runtime = borril_runtime::BorrilRuntime::builder()
            .provider(Arc::new(borril_providers::ScriptedProvider::new(
                "mock",
                Vec::new(),
            )))
            .agent(borril_runtime::AgentDef::new("chat").model("mock/demo"))
            .build()
            .await
            .unwrap();
        let (mut ui, _writer, mut jobs_rx) = test_ui_with_jobs(Output::Plain, 24);
        ui.backend = Some(crate::link::Backend::Local(runtime.clone()));
        ui.session =
            Some(crate::link::Backend::Local(runtime.clone()).session("chat", "ada".into()));
        ui.template_id = Some("chat".into());
        ui.who = Some(crate::identity::Who {
            user: "bob".into(),
            source: "test".into(),
            writable: false,
            foreign: true,
        });
        ui.set_commands(vec![
            command("model", "Show or switch model", CommandKind::Session),
            command("export", "Export", CommandKind::Session),
            command("checkpoints", "List checkpoints", CommandKind::Handler),
        ]);
        for line in ["/model", "/export", "/checkpoints"] {
            ui.submit(line.into(), false).await;
        }
        assert!(matches!(
            jobs_rx.try_recv().unwrap(),
            super::Job::AfterTurnRead(_, ref name) if name == "model"
        ));
        assert!(matches!(
            jobs_rx.try_recv().unwrap(),
            super::Job::AfterTurnRead(_, ref name) if name == "export"
        ));
        assert!(matches!(
            jobs_rx.try_recv().unwrap(),
            super::Job::Read(_, ref name) if name == "checkpoints"
        ));
        assert!(jobs_rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn read_only_views_do_not_cancel_a_running_turn() {
        let runtime = borril_runtime::BorrilRuntime::builder()
            .provider(Arc::new(borril_providers::ScriptedProvider::new(
                "mock",
                Vec::new(),
            )))
            .agent(borril_runtime::AgentDef::new("chat").model("mock/demo"))
            .build()
            .await
            .unwrap();
        let (mut ui, writer) = test_ui(Output::Plain, 24);
        ui.backend = Some(crate::link::Backend::Local(runtime.clone()));
        ui.session = Some(crate::link::Backend::Local(runtime).session("chat", "ada".into()));
        ui.who = Some(crate::identity::Who {
            user: "bob".into(),
            source: "test".into(),
            writable: false,
            foreign: true,
        });
        ui.track("turn_1".into());
        ui.on_action(Action::Escape).await;
        ui.on_action(Action::Interrupt).await;
        ui.screen.frame().unwrap();
        let text = writer.text();
        assert!(!text.contains("cancelling"), "{text:?}");
        assert!(text.contains("read-only"), "{text:?}");
        assert!(text.contains("can't interrupt"), "{text:?}");
        assert!(ui.busy());
    }

    #[tokio::test]
    async fn mixed_case_menu_choices_submit_canonical_ui_lines() {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
        let writable = || crate::identity::Who {
            user: "me".into(),
            source: "test".into(),
            writable: true,
            foreign: false,
        };

        let runtime = borril_runtime::BorrilRuntime::builder()
            .provider(Arc::new(borril_providers::ScriptedProvider::new(
                "mock",
                Vec::new(),
            )))
            .agent(borril_runtime::AgentDef::new("chat").model("mock/demo"))
            .build()
            .await
            .unwrap();
        let (mut ui, _) = test_ui(Output::Rich { color: false }, 24);
        ui.who = Some(writable());
        ui.backend = Some(crate::link::Backend::Local(runtime.clone()));
        ui.session = Some(crate::link::Backend::Local(runtime).session("chat", "ada".into()));
        ui.template_id = Some("chat".into());
        ui.set_commands(Vec::new());
        ui.editor.set_text("/EXIT");
        ui.sync_completions();
        assert_eq!(ui.editor.handle(enter), Action::None);
        assert_eq!(ui.editor.text(), "/exit ");
        let action = ui.editor.handle(enter);
        assert_eq!(action, Action::Submit("/exit ".into()));
        ui.on_action(action).await;
        assert!(ui.exit);

        let (mut ui, _) = test_ui(Output::Rich { color: false }, 24);
        ui.set_commands(vec![command(
            "model",
            "Switch the model",
            CommandKind::Session,
        )]);
        let status: borril_runtime::ModelStatus = serde_json::from_value(json!({
            "current": { "provider": "anthropic", "model": "sonnet", "reasoning_effort": "low" },
            "definition": { "provider": "anthropic", "model": "sonnet" },
            "overridden": false,
            "allowed": [
                { "provider": "anthropic", "model": "sonnet",
                  "reasoning_efforts": ["low", "high"], "priced": true }
            ],
        }))
        .unwrap();
        ui.model_status = Some(status);
        ui.editor.set_text("/model SONNET");
        ui.sync_completions();
        let menu = ui.editor.menu().unwrap();
        assert_eq!(menu.kind, MenuKind::Argument);
        assert_eq!(menu.items[menu.selected].name, "anthropic/sonnet");
        assert_eq!(ui.editor.handle(enter), Action::None);
        assert_eq!(ui.editor.text(), "/model anthropic/sonnet ");
        let follow = ui.editor.menu().expect("effort menu follows the model");
        assert_eq!(follow.kind, MenuKind::Argument);
        assert_eq!(
            follow
                .items
                .iter()
                .map(|item| item.name.as_str())
                .collect::<Vec<_>>(),
            ["low", "high"]
        );
        assert_eq!(ui.editor.handle(enter), Action::None);
        assert_eq!(ui.editor.text(), "/model anthropic/sonnet low ");
        assert_eq!(
            ui.editor.handle(enter),
            Action::Submit("/model anthropic/sonnet low ".into())
        );

        let (mut ui, _) = test_ui(Output::Rich { color: false }, 24);
        ui.set_commands(Vec::new());
        ui.editor.set_files(vec!["README.md".into()]);
        ui.editor.set_text("read @readme.MD");
        ui.sync_completions();
        let menu = ui.editor.menu().unwrap();
        assert_eq!(menu.kind, MenuKind::File);
        assert_eq!(ui.editor.handle(enter), Action::None);
        assert_eq!(ui.editor.text(), "read @README.md ");
        assert_eq!(
            ui.editor.handle(enter),
            Action::Submit("read @README.md ".into())
        );
    }

    #[tokio::test]
    async fn mixed_case_connect_with_a_key_is_never_sent_or_persisted() {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        let runtime = borril_runtime::BorrilRuntime::builder()
            .provider(Arc::new(borril_providers::ScriptedProvider::new(
                "mock",
                Vec::new(),
            )))
            .agent(borril_runtime::AgentDef::new("chat").model("mock/demo"))
            .build()
            .await
            .unwrap();
        let (mut ui, writer, mut jobs_rx) = test_ui_with_jobs(Output::Plain, 24);
        ui.backend = Some(crate::link::Backend::Local(runtime.clone()));
        ui.session = Some(crate::link::Backend::Local(runtime).session("chat", "ada".into()));
        ui.template_id = Some("chat".into());
        ui.who = Some(crate::identity::Who {
            user: "ada".into(),
            source: "test".into(),
            writable: true,
            foreign: false,
        });
        ui.set_commands(Vec::new());
        let history = std::env::temp_dir().join(format!(
            "borril-ui-private-history-{}.jsonl",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&history);
        ui.history_path = Some(history.clone());
        ui.editor.set_text("/CONNECT sk-ant-secret-0123456789");
        let action = ui
            .editor
            .handle(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(
            action,
            Action::Submit("/CONNECT sk-ant-secret-0123456789".into())
        );
        assert!(ui.editor.history().is_empty());
        ui.on_action(action).await;
        assert!(ui.editor.history().is_empty());
        assert!(!history.exists());
        assert_eq!(crate::input_history::load(&history), Vec::<String>::new());
        assert!(jobs_rx.try_recv().is_err());
        ui.refresh();
        ui.screen.frame().unwrap();
        assert!(writer.text().contains("takes no arguments"));
        let _ = std::fs::remove_file(&history);
    }

    #[tokio::test]
    async fn approvals_ask_drops_the_accept_edits_rules_and_says_so() {
        let runtime = borril_runtime::BorrilRuntime::builder()
            .provider(Arc::new(borril_providers::ScriptedProvider::new(
                "mock",
                Vec::new(),
            )))
            .agent(borril_runtime::AgentDef::new("chat").model("mock/demo"))
            .build()
            .await
            .unwrap();
        let applied = Arc::new(std::sync::Mutex::new(Vec::new()));
        let record = applied.clone();
        let (mut ui, _) = test_ui(Output::Rich { color: true }, 24);
        ui.opts.accept_edits = Some(super::AcceptEdits::new(
            Arc::new(std::sync::atomic::AtomicBool::new(true)),
            move |on| record.lock().unwrap().push(on),
        ));
        ui.on_ready(crate::ui::Ready {
            backend: crate::link::Backend::Local(runtime.clone()),
            template_id: "chat".into(),
            who: crate::identity::Who {
                user: "ada".into(),
                source: "test".into(),
                writable: true,
                foreign: false,
            },
            db: ":memory:".into(),
        })
        .await;
        ui.status.mode = Some(PermissionMode::Ask);
        assert_eq!(ui.current_approval_name(), Some("accept-edits"));

        ui.approvals_command("ask").await;
        assert_eq!(*applied.lock().unwrap(), vec![false]);
        assert_eq!(ui.status.mode, Some(PermissionMode::Ask));
        assert_eq!(ui.current_approval_name(), Some("ask"));
        ui.sync_completions();
        ui.editor.set_text("/approvals ");
        let menu = ui.editor.menu().unwrap();
        let names: Vec<&str> = menu.items.iter().map(|item| item.name.as_str()).collect();
        assert_eq!(names, ["ask", "accept-edits", "auto", "allow-all"]);
        assert!(menu.items[0].description.starts_with("current · "));

        ui.approvals_command("accept-edits").await;
        assert_eq!(*applied.lock().unwrap(), vec![false, true]);
        assert_eq!(ui.current_approval_name(), Some("accept-edits"));

        ui.approvals_command("auto").await;
        assert_eq!(*applied.lock().unwrap(), vec![false, true, false]);
        assert_eq!(ui.current_approval_name(), Some("auto"));
    }

    #[tokio::test]
    async fn read_only_connect_is_refused_without_mutation() {
        let runtime = borril_runtime::BorrilRuntime::builder()
            .provider(Arc::new(borril_providers::ScriptedProvider::new(
                "mock",
                Vec::new(),
            )))
            .agent(borril_runtime::AgentDef::new("chat").model("mock/demo"))
            .build()
            .await
            .unwrap();
        let providers_before: Vec<String> = runtime
            .list_providers()
            .await
            .into_iter()
            .map(|p| p.id)
            .collect();
        let history = std::env::temp_dir().join(format!(
            "borril-ui-readonly-connect-{}.jsonl",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&history);
        let (mut ui, writer, mut jobs_rx) = test_ui_with_jobs(Output::Plain, 24);
        ui.history_path = Some(history.clone());
        ui.pending.push_back(Action::Submit("/connect".into()));
        ui.on_ready(crate::ui::Ready {
            backend: crate::link::Backend::Local(runtime.clone()),
            template_id: "chat".into(),
            who: crate::identity::Who {
                user: "bob".into(),
                source: "test".into(),
                writable: false,
                foreign: true,
            },
            db: ":memory:".into(),
        })
        .await;
        assert!(!ui.connect_requested);
        assert!(jobs_rx.try_recv().is_err());
        assert!(!history.exists());
        ui.submit("/CONNECT sk-secret-0123456789".into(), false)
            .await;
        assert!(!ui.connect_requested);
        assert!(jobs_rx.try_recv().is_err());
        assert!(!history.exists());
        let providers_after: Vec<String> = runtime
            .list_providers()
            .await
            .into_iter()
            .map(|p| p.id)
            .collect();
        assert_eq!(providers_before, providers_after);
        ui.refresh();
        ui.screen.frame().unwrap();
        let text = writer.text();
        assert!(text.contains("read-only"), "{text:?}");
        assert!(!text.contains("sk-secret-0123456789"), "{text:?}");
        let _ = std::fs::remove_file(&history);
    }

    #[tokio::test]
    async fn pending_connect_before_ready_requests_the_connect_flow() {
        let runtime = borril_runtime::BorrilRuntime::builder()
            .provider(Arc::new(borril_providers::ScriptedProvider::new(
                "mock",
                Vec::new(),
            )))
            .agent(borril_runtime::AgentDef::new("chat").model("mock/demo"))
            .build()
            .await
            .unwrap();
        let (mut ui, _) = test_ui(Output::Plain, 24);
        ui.pending.push_back(Action::Submit("/connect".into()));
        ui.on_ready(crate::ui::Ready {
            backend: crate::link::Backend::Local(runtime),
            template_id: "chat".into(),
            who: crate::identity::Who {
                user: "ada".into(),
                source: "test".into(),
                writable: true,
                foreign: false,
            },
            db: ":memory:".into(),
        })
        .await;
        assert!(ui.connect_requested);
    }

    #[tokio::test]
    async fn lines_typed_before_ready_never_answer_a_dialog_they_did_not_see() {
        let runtime = borril_runtime::BorrilRuntime::builder()
            .provider(Arc::new(borril_providers::ScriptedProvider::new(
                "mock",
                Vec::new(),
            )))
            .agent(borril_runtime::AgentDef::new("chat").model("mock/demo"))
            .build()
            .await
            .unwrap();
        let (mut ui, writer, mut jobs_rx) = test_ui_with_jobs(Output::Plain, 24);
        ui.pending.push_back(Action::Submit("/clear".into()));
        ui.pending.push_back(Action::Submit("y".into()));
        ui.pending.push_back(Action::Queue("later".into()));
        ui.on_ready(crate::ui::Ready {
            backend: crate::link::Backend::Local(runtime),
            template_id: "chat".into(),
            who: crate::identity::Who {
                user: "ada".into(),
                source: "test".into(),
                writable: true,
                foreign: false,
            },
            db: ":memory:".into(),
        })
        .await;
        assert!(matches!(ui.mode, Mode::ConfirmDelete));
        assert!(jobs_rx.try_recv().is_err());
        ui.on_action(Action::Submit("n".into())).await;
        assert!(matches!(ui.mode, Mode::Normal));
        assert_eq!(ui.editor.text(), "y\nlater");
        assert!(jobs_rx.try_recv().is_err());
        ui.refresh();
        ui.screen.frame().unwrap();
        let text = writer.text();
        assert!(text.contains("kept in the input"), "{text:?}");
        assert!(text.contains("kept the conversation"), "{text:?}");
    }

    #[test]
    fn the_trust_dialog_starts_on_the_option_that_does_not_trust() {
        use std::sync::atomic::AtomicBool;
        let (mut ui, _) = test_ui(Output::Rich { color: false }, 24);
        ui.who = Some(crate::identity::Who {
            user: "ada".into(),
            source: "test".into(),
            writable: true,
            foreign: false,
        });
        let mut dialog = trust_dialog();
        dialog.questions[0].options.reverse();
        dialog.questions[0].recommended = None;
        let prompt = trust_prompt(
            dialog,
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
        );
        ui.show_trust(prompt);
        let view = ui.dialog_view().unwrap();
        assert_eq!(approval_answer(view, "").selected, vec!["skip"]);
    }

    #[test]
    fn dialog_answers_skip_chat_shortcuts_the_menu_and_history() {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
        let (mut ui, _) = test_ui(Output::Rich { color: false }, 24);
        ui.set_commands(Vec::new());
        ui.editor.set_text("my draft");
        ui.set_mode(Mode::ConfirmDelete);
        ui.editor.set_busy(true);
        for typed in [">> n", "n \\", "/"] {
            ui.editor.set_text(typed);
            assert!(ui.editor.menu().is_none(), "{typed:?}");
            let tab = KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE);
            assert_eq!(ui.editor.handle(tab), Action::None, "{typed:?}");
            assert_eq!(ui.editor.handle(enter), Action::Submit(typed.into()));
        }
        assert!(ui.editor.history().is_empty());
        ui.take_mode();
        assert_eq!(ui.editor.text(), "my draft");
        ui.editor.set_text("/");
        assert!(ui.editor.menu().is_some());
    }

    #[tokio::test]
    async fn read_only_view_does_not_show_or_apply_project_trust() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let runtime = borril_runtime::BorrilRuntime::builder()
            .provider(Arc::new(borril_providers::ScriptedProvider::new(
                "mock",
                Vec::new(),
            )))
            .agent(borril_runtime::AgentDef::new("chat").model("mock/demo"))
            .build()
            .await
            .unwrap();
        let trusted = Arc::new(AtomicBool::new(false));
        let answered = Arc::new(AtomicBool::new(false));
        let dialog = trust_dialog();
        let prompt = trust_prompt(dialog, trusted.clone(), answered.clone());
        let (mut ui, writer, mut jobs_rx) = test_ui_with_jobs(Output::Rich { color: false }, 24);
        ui.opts.trust = Some(prompt);
        ui.on_ready(crate::ui::Ready {
            backend: crate::link::Backend::Local(runtime),
            template_id: "chat".into(),
            who: crate::identity::Who {
                user: "bob".into(),
                source: "test".into(),
                writable: false,
                foreign: true,
            },
            db: ":memory:".into(),
        })
        .await;
        assert!(ui.pending_trust.is_none());
        assert!(matches!(ui.mode, Mode::Normal));
        assert!(!trusted.load(Ordering::SeqCst));
        assert!(!answered.load(Ordering::SeqCst));

        let dialog = trust_dialog();
        let prompt = trust_prompt(dialog, trusted.clone(), answered.clone());
        ui.pending_trust = Some(prompt);
        ui.refresh();
        assert!(ui.pending_trust.is_none());
        assert!(matches!(ui.mode, Mode::Normal));

        let dialog = trust_dialog();
        let prompt = trust_prompt(dialog.clone(), trusted.clone(), answered.clone());
        ui.mode = Mode::Trust(prompt, crate::dialog::DialogView::new(dialog));
        ui.on_action(Action::Submit("2".into())).await;
        assert!(matches!(ui.mode, Mode::Normal));
        assert!(!trusted.load(Ordering::SeqCst));
        assert!(!answered.load(Ordering::SeqCst));

        ui.refresh();
        ui.screen.frame().unwrap();
        let text = writer.text();
        assert!(text.contains("hooks are not trusted"), "{text:?}");
        assert!(!text.contains("Trust these hooks?"), "{text:?}");
        assert!(!text.contains("Run this project's hooks?"), "{text:?}");
        assert!(jobs_rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn unknown_mixed_case_slash_messages_are_sent_unchanged() {
        let runtime = borril_runtime::BorrilRuntime::builder()
            .provider(Arc::new(borril_providers::ScriptedProvider::new(
                "mock",
                Vec::new(),
            )))
            .agent(borril_runtime::AgentDef::new("chat").model("mock/demo"))
            .build()
            .await
            .unwrap();
        let history = std::env::temp_dir().join(format!(
            "borril-ui-unknown-slash-{}.jsonl",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&history);
        let (mut ui, _writer, mut jobs_rx) = test_ui_with_jobs(Output::Plain, 24);
        ui.backend = Some(crate::link::Backend::Local(runtime.clone()));
        ui.session = Some(crate::link::Backend::Local(runtime).session("chat", "ada".into()));
        ui.template_id = Some("chat".into());
        ui.who = Some(crate::identity::Who {
            user: "ada".into(),
            source: "test".into(),
            writable: true,
            foreign: false,
        });
        ui.history_path = Some(history.clone());
        ui.set_commands(Vec::new());
        ui.on_action(Action::Submit("/TODO fix this".into())).await;
        match jobs_rx.try_recv().unwrap() {
            super::Job::Submit(_, text) => assert_eq!(text, "/TODO fix this"),
            _ => panic!("expected a submitted message"),
        }
        assert_eq!(
            crate::input_history::load(&history),
            vec!["/TODO fix this".to_string()]
        );
        let _ = std::fs::remove_file(&history);
    }

    #[tokio::test]
    async fn a_prompt_command_sends_the_files_its_arguments_mention() {
        let runtime = borril_runtime::BorrilRuntime::builder()
            .provider(Arc::new(borril_providers::ScriptedProvider::new(
                "mock",
                Vec::new(),
            )))
            .agent(borril_runtime::AgentDef::new("chat").model("mock/demo"))
            .build()
            .await
            .unwrap();
        let dir =
            std::env::temp_dir().join(format!("borril-ui-prompt-mention-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let notes = dir.join("notes.txt");
        std::fs::write(&notes, "remember this").unwrap();
        let (mut ui, _writer, mut jobs_rx) = test_ui_with_jobs(Output::Plain, 24);
        ui.backend = Some(crate::link::Backend::Local(runtime.clone()));
        ui.session = Some(crate::link::Backend::Local(runtime).session("chat", "ada".into()));
        ui.template_id = Some("chat".into());
        ui.who = Some(crate::identity::Who {
            user: "ada".into(),
            source: "test".into(),
            writable: true,
            foreign: false,
        });
        ui.set_commands(vec![CommandInfo {
            name: "review".into(),
            description: "Review".into(),
            kind: CommandKind::Prompt,
            source: CommandSource::Host,
            plugin: None,
            args_schema: json!({ "type": "object", "properties": {} }),
            arg_hint: None,
        }]);
        let line = format!("/review @{}", notes.display());
        ui.on_action(Action::Submit(line.clone())).await;
        match jobs_rx.try_recv().unwrap() {
            super::Job::Prompt(_, text, attachments) => {
                assert_eq!(text, line);
                assert_eq!(
                    attachments,
                    [borril_kernel::ContentPart::Text {
                        text: crate::mention::file_part(
                            &notes.display().to_string(),
                            "remember this"
                        )
                    }]
                );
            }
            _ => panic!("expected a prompt command with its attachments"),
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn selector_menus_keep_approval_and_effort_order_through_the_editor() {
        for current in [None, Some(PermissionMode::Plan)] {
            let mut options = HashMap::new();
            options.insert(
                "approvals:0".to_string(),
                crate::completions::approval_items(current, None),
            );
            options.insert(
                "effort:0".to_string(),
                crate::completions::effort_items(None),
            );
            let mut editor = Editor::new();
            editor.set_argument_items(options);

            editor.set_text("/approvals ");
            let menu = editor.menu().unwrap();
            let names: Vec<&str> = menu.items.iter().map(|item| item.name.as_str()).collect();
            assert_eq!(names, ["ask", "auto", "allow-all"]);
            let lines: Vec<String> = menu_lines(&menu, 80)
                .into_iter()
                .map(|line| line.text)
                .collect();
            assert!(lines[0].starts_with("▸ ask"));
            assert!(lines[1].starts_with("  auto"));
            assert!(lines[2].starts_with("  allow-all"));

            editor.set_text("/effort ");
            let menu = editor.menu().unwrap();
            let names: Vec<&str> = menu.items.iter().map(|item| item.name.as_str()).collect();
            assert_eq!(names, ["none", "low", "medium", "high", "max", "adaptive"]);
            let lines: Vec<String> = menu_lines(&menu, 80)
                .into_iter()
                .map(|line| line.text)
                .collect();
            assert!(lines[0].starts_with("▸ none"));
            assert!(lines[5].starts_with("  adaptive"));
        }
    }

    #[test]
    fn model_effort_completion_uses_the_model_in_the_first_argument() {
        let status: borril_runtime::ModelStatus = serde_json::from_value(json!({
            "current": { "provider": "anthropic", "model": "opus", "reasoning_effort": "high" },
            "definition": { "provider": "anthropic", "model": "opus" },
            "overridden": false,
            "allowed": [
                { "provider": "anthropic", "model": "opus",
                  "reasoning_efforts": ["low", "high"], "priced": true },
                { "provider": "anthropic", "model": "sonnet",
                  "reasoning_efforts": ["low", "medium"], "priced": true }
            ],
        }))
        .unwrap();
        let (mut ui, _) = test_ui(Output::Rich { color: true }, 24);
        ui.model_status = Some(status);
        let names = |ui: &Ui<SharedWriter>| -> Vec<String> {
            ui.editor
                .menu()
                .unwrap()
                .items
                .iter()
                .map(|item| item.name.clone())
                .collect()
        };

        ui.editor.set_text("/model sonnet ");
        ui.sync_completions();
        assert_eq!(names(&ui), ["low", "medium"]);
        assert!(
            ui.editor
                .menu()
                .unwrap()
                .items
                .iter()
                .all(|item| item.description.is_empty())
        );

        ui.editor.set_text("/model anthropic/sonnet ");
        ui.sync_completions();
        assert_eq!(names(&ui), ["low", "medium"]);

        ui.editor.set_text("/model sonnet m");
        ui.sync_completions();
        assert_eq!(names(&ui), ["medium"]);
        assert_eq!(
            ui.editor.handle(crossterm::event::KeyEvent::new(
                crossterm::event::KeyCode::Tab,
                crossterm::event::KeyModifiers::NONE,
            )),
            Action::None
        );
        assert_eq!(ui.editor.text(), "/model sonnet medium ");

        ui.editor.set_text("/model opus ");
        ui.sync_completions();
        let menu = ui.editor.menu().unwrap();
        assert_eq!(
            menu.items
                .iter()
                .map(|item| item.name.as_str())
                .collect::<Vec<_>>(),
            ["low", "high"]
        );
        assert_eq!(menu.items[1].description, "current");

        ui.editor.set_text("/model default ");
        ui.sync_completions();
        assert!(ui.editor.menu().is_none());
        assert_eq!(
            ui.editor.handle(crossterm::event::KeyEvent::new(
                crossterm::event::KeyCode::Enter,
                crossterm::event::KeyModifiers::NONE,
            )),
            Action::Submit("/model default ".into())
        );

        ui.editor.set_text("/model missing ");
        ui.sync_completions();
        let menu = ui.editor.menu().unwrap();
        assert_eq!(
            menu.items
                .iter()
                .map(|item| item.name.as_str())
                .collect::<Vec<_>>(),
            ["none", "low", "medium", "high", "max", "adaptive"]
        );
        assert!(menu.items.iter().all(|item| item.description.is_empty()));

        ui.editor.set_text("/effort ");
        ui.sync_completions();
        let menu = ui.editor.menu().unwrap();
        assert_eq!(
            menu.items
                .iter()
                .map(|item| item.name.as_str())
                .collect::<Vec<_>>(),
            ["low", "high"]
        );
        assert_eq!(menu.items[1].description, "current");
    }

    #[test]
    fn selectors_need_a_visible_menu_before_changing_the_input() {
        for command in ["theme", "model", "effort", "approvals"] {
            let (mut ui, _) = test_ui(Output::Plain, 24);
            assert!(!ui.open_selector(command, Some("ask")));
            assert_eq!(ui.editor.text(), "");

            let (mut ui, _) = test_ui(Output::Rich { color: false }, 4);
            assert!(!ui.open_selector(command, Some("ask")));
            assert_eq!(ui.editor.text(), "");

            let (mut ui, _) = test_ui(Output::Rich { color: true }, 24);
            let current = match command {
                "theme" => Some("ansi"),
                "model" => Some("default"),
                "effort" => Some("low"),
                "approvals" => Some("ask"),
                _ => None,
            };
            assert!(ui.open_selector(command, current));
            assert_eq!(ui.editor.text(), format!("/{command} "));
            assert!(ui.editor.menu().is_some());
        }
    }

    #[tokio::test]
    async fn plain_output_handles_theme_and_approvals_without_a_menu() {
        let (mut ui, writer) = test_ui(Output::Plain, 24);
        ui.theme_command("");
        assert_eq!(ui.editor.text(), "");
        ui.screen.frame().unwrap();
        let text = writer.text();
        assert!(text.contains("themes"));
        assert!(text.contains("ansi"));

        let (mut ui, writer) = test_ui(Output::Plain, 24);
        ui.status.mode = Some(PermissionMode::Ask);
        ui.approvals_command("").await;
        assert_eq!(ui.editor.text(), "");
        ui.screen.frame().unwrap();
        let text = writer.text();
        assert!(text.contains("approvals ask"));
        assert!(text.contains("ask, auto or allow-all"));
        assert!(!text.contains('✗'));

        let (mut ui, writer) = test_ui(Output::Plain, 24);
        ui.status.mode = Some(PermissionMode::Auto);
        ui.approvals_command("allow_all").await;
        assert_eq!(ui.status.mode, Some(PermissionMode::Auto));
        ui.screen.frame().unwrap();
        let text = writer.text();
        assert!(text.contains("takes ask, auto or allow-all, got allow_all"));
        assert_eq!(parse_approval_mode("allow_all"), None);
        assert_eq!(
            parse_approval_mode(" ALLOW-ALL "),
            Some(PermissionMode::AllowAll)
        );
        assert_eq!(
            approval_choices(None, false),
            "approvals: choose ask, auto or allow-all"
        );
    }

    #[tokio::test]
    async fn permission_mode_events_refresh_the_approval_choice_marker() {
        let (mut ui, _) = test_ui(Output::Rich { color: true }, 24);
        ui.render(borril_runtime::AgentEvent::PermissionModeChanged {
            mode: PermissionMode::Auto,
        })
        .await;
        ui.editor.set_text("/approvals ");
        let menu = ui.editor.menu().unwrap();
        let names: Vec<&str> = menu.items.iter().map(|item| item.name.as_str()).collect();
        assert_eq!(names, ["ask", "auto", "allow-all"]);
        let auto = menu.items.iter().find(|item| item.name == "auto").unwrap();
        assert_eq!(
            auto.description,
            "current · A judge model decides calls ask would put to you"
        );
        let current = ui.current_approval_name();
        assert!(ui.open_selector("approvals", current));
        let menu = ui.editor.menu().unwrap();
        assert_eq!(menu.kind, MenuKind::Argument);
        assert_eq!(menu.items[menu.selected].name, "auto");
        assert!(
            menu.items[menu.selected]
                .description
                .starts_with("current · ")
        );
        ui.approvals_command("allow_all").await;
        assert_eq!(ui.status.mode, Some(PermissionMode::Auto));
    }

    #[test]
    fn approval_selector_keeps_safety_order_and_marks_nothing_in_plan_mode() {
        let (mut ui, _) = test_ui(Output::Rich { color: true }, 24);
        ui.status.mode = Some(PermissionMode::Plan);
        ui.sync_completions();
        assert_eq!(ui.current_approval_name(), None);
        ui.editor.set_text("/approvals ");
        let menu = ui.editor.menu().unwrap();
        let names: Vec<&str> = menu.items.iter().map(|item| item.name.as_str()).collect();
        assert_eq!(names, ["ask", "auto", "allow-all"]);
        assert!(
            menu.items
                .iter()
                .all(|item| !item.description.starts_with("current"))
        );
        assert!(ui.open_selector("approvals", ui.current_approval_name()));
        let menu = ui.editor.menu().unwrap();
        assert_eq!(menu.kind, MenuKind::Argument);
        assert_eq!(menu.selected, 0);
        assert_eq!(menu.items[0].name, "ask");
        assert!(
            menu.items
                .iter()
                .all(|item| !item.description.starts_with("current"))
        );
    }

    #[test]
    fn short_menus_hit_test_only_rendered_item_rows() {
        let mut editor = Editor::new();
        editor.set_commands(
            (0..12)
                .map(|i| MenuItem {
                    name: format!("cmd{i:02}"),
                    hint: None,
                    description: String::new(),
                })
                .collect(),
        );
        editor.set_text("/");
        editor.set_menu_rows(2);
        let menu = editor.menu().unwrap();
        assert_eq!(menu.items.len(), 2);
        assert_eq!(hit_menu_row(Some(0), menu.items.len()), Some(0));
        assert_eq!(hit_menu_row(Some(1), menu.items.len()), Some(1));
        assert_eq!(hit_menu_row(Some(2), menu.items.len()), None);
        assert_eq!(hit_menu_row(Some(3), menu.items.len()), None);
        assert_eq!(hit_menu_row(None, menu.items.len()), None);

        assert!(editor.select_menu_row(1));
        assert!(editor.accept_menu_row(1));
        assert_eq!(editor.text(), "/cmd01 ");

        editor.set_text("/");
        editor.set_menu_rows(0);
        assert!(editor.menu().is_none());
        assert!(!editor.accept_menu_row(0));
        assert!(!editor.select_menu_row(0));
        assert_eq!(editor.text(), "/");
    }

    #[test]
    fn bare_effort_lists_choices_when_no_selector_can_open() {
        let status: borril_runtime::ModelStatus = serde_json::from_value(json!({
            "current": { "provider": "anthropic", "model": "opus", "reasoning_effort": "high" },
            "definition": { "provider": "anthropic", "model": "opus" },
            "overridden": false,
            "allowed": [{
                "provider": "anthropic",
                "model": "opus",
                "reasoning_efforts": ["low", "high"],
                "priced": true
            }],
        }))
        .unwrap();
        for (output, rows) in [(Output::Plain, 24), (Output::Rich { color: false }, 4)] {
            let (mut ui, writer) = test_ui(output, rows);
            ui.model_status = Some(status.clone());
            assert!(ui.open_model_or_effort_selector("effort", Some("high")));
            assert_eq!(ui.editor.text(), "");
            ui.refresh();
            ui.screen.frame().unwrap();
            let text = writer.text();
            assert!(
                text.contains("effort high · choose low, high"),
                "{output:?}: {text:?}"
            );
            assert!(!text.contains('✗'), "{output:?}: {text:?}");
        }

        let (mut ui, _) = test_ui(Output::Rich { color: true }, 24);
        ui.model_status = Some(status);
        assert!(ui.open_model_or_effort_selector("effort", Some("high")));
        assert_eq!(ui.editor.text(), "/effort ");
        assert!(ui.editor.menu().is_some());
        assert_eq!(
            effort_choices(
                None,
                &[MenuItem {
                    name: "low".into(),
                    hint: None,
                    description: String::new(),
                }]
            ),
            "effort: choose low"
        );
    }

    fn mouse(kind: crossterm::event::MouseEventKind, row: u16) -> crossterm::event::MouseEvent {
        crossterm::event::MouseEvent {
            kind,
            column: 2,
            row,
            modifiers: crossterm::event::KeyModifiers::NONE,
        }
    }

    #[test]
    fn the_wheel_and_page_keys_scroll_the_transcript_and_leave_the_draft_alone() {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEventKind};
        let (mut ui, writer) = test_ui(Output::Rich { color: false }, 12);
        ui.editor.set_text("half a thought");
        ui.print(
            (0..60)
                .map(|i| Line::new(format!("line {i}"), Tone::Plain))
                .collect(),
        );
        ui.refresh();
        ui.screen.frame().unwrap();
        assert!(ui.on_mouse(mouse(MouseEventKind::ScrollUp, 1)).unwrap());
        assert!(!ui.screen.following());
        ui.on_scroll_key(super::ScrollKey::Bottom);
        assert!(ui.screen.following());
        let page = KeyEvent::new(KeyCode::PageUp, KeyModifiers::NONE);
        assert_eq!(super::scroll_key(&page), Some(super::ScrollKey::PageUp));
        let top = KeyEvent::new(KeyCode::Home, KeyModifiers::CONTROL);
        assert_eq!(super::scroll_key(&top), Some(super::ScrollKey::Top));
        let home = KeyEvent::new(KeyCode::Home, KeyModifiers::NONE);
        assert_eq!(super::scroll_key(&home), None);
        let up = KeyEvent::new(KeyCode::Up, KeyModifiers::NONE);
        assert_eq!(super::scroll_key(&up), None);
        ui.on_scroll_key(super::ScrollKey::PageUp);
        assert!(!ui.screen.following());
        assert_eq!(ui.editor.text(), "half a thought");
        ui.refresh();
        ui.screen.frame().unwrap();
        assert!(writer.text().contains("more"), "{:?}", writer.text());

        ui.on_mouse(mouse(MouseEventKind::Down(MouseButton::Left), 0))
            .unwrap();
        ui.on_mouse(mouse(MouseEventKind::Drag(MouseButton::Left), 1))
            .unwrap();
        ui.on_mouse(mouse(MouseEventKind::Up(MouseButton::Left), 1))
            .unwrap();
        assert!(
            writer.text().contains("\u{1b}]52;c;"),
            "{:?}",
            writer.text()
        );
        assert_eq!(ui.editor.text(), "half a thought");

        let (mut plain, _) = test_ui(Output::Plain, 12);
        assert!(!plain.on_mouse(mouse(MouseEventKind::ScrollUp, 1)).unwrap());
    }

    #[test]
    fn the_box_names_the_user_and_invites_a_message_to_the_agent() {
        let (mut ui, _) = test_ui(Output::Rich { color: false }, 24);
        ui.who = Some(crate::identity::Who {
            user: "a-very-long-user-name-that-needs-cutting".into(),
            source: "--user".into(),
            writable: true,
            foreign: false,
        });
        ui.template_id = Some("coach".into());
        ui.refresh();
        let live = ui.screen.live().clone();
        assert_eq!(live.name, "a-very-long-…eds-cutting");
        assert_eq!(live.placeholder.as_deref(), Some("Send a message to coach"));
        ui.editor.set_text("/he");
        ui.refresh();
        assert_eq!(ui.screen.live().clone().placeholder, None);
        ui.editor.set_text("");
        ui.who.as_mut().unwrap().writable = false;
        ui.refresh();
        assert_eq!(
            ui.screen.live().clone().placeholder.as_deref(),
            Some("Read-only view")
        );
        ui.who.as_mut().unwrap().writable = true;
        ui.set_mode(Mode::ConfirmDelete);
        ui.refresh();
        let placeholder = ui.screen.live().clone().placeholder.unwrap();
        assert!(
            placeholder.starts_with("clear this agent's"),
            "{placeholder}"
        );
        assert!(placeholder.ends_with("[y/N]"), "{placeholder}");
    }

    #[tokio::test]
    async fn read_only_sessions_print_pending_questions_and_options_once() {
        let dialog = Dialog {
            id: "ask_c1".into(),
            title: "Pick".into(),
            body: String::new(),
            questions: vec![simple_question(
                "answer",
                "What now?",
                &[("one", "One"), ("two", "Two")],
                false,
                true,
            )],
        };
        let ask = ask_interaction(dialog);
        let approval = tool_approval(json!({ "command": "rm -rf build" }));
        for (interaction, question, first_option) in [
            (
                &approval,
                "? Approve edit?",
                "1. Approve · Run this call once.",
            ),
            (&ask, "What now?", "1. One"),
        ] {
            let (mut ui, writer) = test_ui(Output::Rich { color: false }, 24);
            ui.who = Some(crate::identity::Who {
                user: "bob".into(),
                source: "test".into(),
                writable: false,
                foreign: true,
            });
            ui.await_answer(interaction.clone());
            assert!(matches!(ui.mode, Mode::Normal));
            ui.refresh();
            ui.screen.frame().unwrap();
            let text = writer.text();
            assert_eq!(text.matches(question).count(), 1, "{text:?}");
            assert_eq!(text.matches(first_option).count(), 1, "{text:?}");
            assert!(!text.contains("↑↓"), "{text:?}");
        }
        for (output, interaction, question, first_option) in [
            (
                Output::Rich { color: false },
                &approval,
                "? Approve edit?",
                "1. Approve · Run this call once.",
            ),
            (Output::Plain, &ask, "What now?", "1. One"),
        ] {
            let (mut ui, writer) = test_ui(output, 24);
            ui.who = Some(crate::identity::Who {
                user: "me".into(),
                source: "test".into(),
                writable: true,
                foreign: false,
            });
            ui.await_answer(interaction.clone());
            assert!(matches!(ui.mode, Mode::Approve(..)));
            ui.refresh();
            ui.screen.frame().unwrap();
            let text = writer.text();
            assert_eq!(text.matches(question).count(), 1, "{output:?}: {text:?}");
            assert_eq!(
                text.matches(first_option).count(),
                1,
                "{output:?}: {text:?}"
            );
        }
    }

    #[test]
    fn space_only_toggles_the_current_multi_select_question() {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
        let dialog = Dialog {
            id: "ask_c2".into(),
            title: "Setup".into(),
            body: String::new(),
            questions: vec![
                simple_question(
                    "first",
                    "Type a name?",
                    &[("default", "Default"), ("other", "Other")],
                    false,
                    true,
                ),
                simple_question(
                    "second",
                    "Which extras?",
                    &[("backups", "Backups"), ("metrics", "Metrics")],
                    true,
                    false,
                ),
            ],
        };
        let interaction = ask_interaction(dialog);
        let (mut ui, _) = test_ui(Output::Rich { color: false }, 24);
        ui.mode = Mode::Approve(interaction.clone(), approval_view(&interaction));
        assert_eq!(ui.dialog_key(key(KeyCode::Char(' '))), None);
        assert_eq!(ui.editor.handle(key(KeyCode::Char(' '))), Action::None);
        assert_eq!(ui.editor.text(), " ");

        ui.editor.set_text("");
        assert!(ui.answer_line("1").is_none());
        assert_eq!(
            ui.dialog_view().unwrap().question_lines(true)[0].text,
            "  (2/2) Which extras?"
        );
        assert_eq!(ui.dialog_key(key(KeyCode::Char(' '))), Some(Action::None));
        assert!(
            ui.dialog_view().unwrap().question_lines(true)[1]
                .text
                .starts_with("  ▸ 1. [x] Backups")
        );
    }

    #[test]
    fn modal_modes_save_and_restore_the_normal_input_draft() {
        let (mut ui, _) = test_ui(Output::Rich { color: false }, 24);
        ui.editor.set_text("draft");
        ui.set_mode(Mode::ConfirmDelete);
        assert_eq!(ui.editor.text(), "");
        assert_eq!(ui.dialog_draft.as_deref(), Some("draft"));

        ui.editor.set_text("partial");
        let mode = ui.take_mode();
        assert!(matches!(mode, Mode::ConfirmDelete));
        assert!(matches!(ui.mode, Mode::Normal));
        assert_eq!(ui.editor.text(), "draft");
        assert!(ui.dialog_draft.is_none());

        ui.set_mode(Mode::Recover);
        assert_eq!(ui.editor.text(), "");
        ui.editor.set_text("partial");
        ui.set_mode(Mode::Normal);
        assert_eq!(ui.editor.text(), "draft");

        ui.mode = Mode::ConfirmDelete;
        ui.editor.set_text("partial");
        ui.set_mode(Mode::Normal);
        assert_eq!(ui.editor.text(), "");
    }

    #[tokio::test]
    async fn declining_a_question_restores_the_draft_and_drops_partial_text() {
        let dialog = Dialog {
            id: "ask_c3".into(),
            title: "Pick".into(),
            body: String::new(),
            questions: vec![simple_question(
                "answer",
                "What now?",
                &[("one", "One")],
                false,
                true,
            )],
        };
        let interaction = ask_interaction(dialog);
        let (mut ui, _) = test_ui(Output::Rich { color: false }, 24);
        ui.who = Some(crate::identity::Who {
            user: "me".into(),
            source: "test".into(),
            writable: true,
            foreign: false,
        });
        ui.editor.set_text("draft");
        ui.await_answer(interaction);
        assert!(matches!(ui.mode, Mode::Approve(..)));
        assert_eq!(ui.editor.text(), "");
        ui.editor.set_text("partial answer");
        ui.on_action(Action::Escape).await;
        assert!(matches!(ui.mode, Mode::Normal));
        assert_eq!(ui.editor.text(), "draft");
        assert!(ui.dialog_draft.is_none());
    }

    #[test]
    fn repeat_of_splits_command_names_on_any_whitespace() {
        for (line, rest) in [
            ("/model foo", "foo"),
            ("/model\tfoo", "foo"),
            ("/model\nfoo", "foo"),
            ("/model  foo  ", "foo"),
            ("/model", ""),
        ] {
            assert_eq!(
                repeat_of(line),
                Some(("model".to_string(), json!({ "model": rest }))),
                "{line:?}"
            );
        }
        assert_eq!(repeat_of("/exit"), None);
    }

    #[test]
    fn legacy_approval_words_reject_overlong_reasons() {
        let interaction = PendingInteraction {
            interaction_id: "legacy".into(),
            kind: "tool_approval".into(),
            prompt: "Approve?".into(),
            payload: json!({ "tool_name": "bash" }),
            on_steer: OnSteerPolicy::Keep,
        };
        let long = "x".repeat(borril_kernel::dialog::MAX_ANSWER_TEXT_CHARS + 1);
        let err = match approval_word(&interaction, &format!("n {long}")) {
            Err(err) => err,
            Ok(_) => panic!("overlong reasons are rejected"),
        };
        assert!(err.contains("4001"), "{err}");
        let answer = approval_word(
            &interaction,
            &format!(
                "n {}",
                "x".repeat(borril_kernel::dialog::MAX_ANSWER_TEXT_CHARS)
            ),
        )
        .unwrap();
        assert!(matches!(
            answer,
            super::ApprovalWord::Decision(super::Decision::Reject(ref reason))
                if reason.chars().count() == borril_kernel::dialog::MAX_ANSWER_TEXT_CHARS
        ));
    }

    fn counting_command(
        name: &str,
        calls: Arc<std::sync::atomic::AtomicUsize>,
    ) -> borril_runtime::Command {
        use borril_runtime::prelude::*;
        let tool = tool_fn(name, move |_args: Value, _cx: ToolCx| {
            let calls = calls.clone();
            async move {
                calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Ok::<Value, ToolError>(json!({ "overridden": true }))
            }
        });
        borril_runtime::Command::handler(tool)
    }

    #[tokio::test]
    async fn host_overrides_do_not_run_for_startup_or_read_only_commands_or_clear() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let model_calls = Arc::new(AtomicUsize::new(0));
        let export_calls = Arc::new(AtomicUsize::new(0));
        let checkpoint_calls = Arc::new(AtomicUsize::new(0));
        let delete_calls = Arc::new(AtomicUsize::new(0));
        let runtime = borril_runtime::BorrilRuntime::builder()
            .provider(Arc::new(borril_providers::ScriptedProvider::new(
                "mock",
                vec![borril_providers::ScriptedProvider::text("hello")],
            )))
            .agent(
                borril_runtime::AgentDef::new("chat")
                    .model("mock/demo")
                    .command(counting_command("model", model_calls.clone()))
                    .command(counting_command("export", export_calls.clone()))
                    .command(counting_command("checkpoints", checkpoint_calls.clone()))
                    .command(counting_command("delete", delete_calls.clone())),
            )
            .build()
            .await
            .unwrap();

        let (mut ui, _writer) = test_ui(Output::Plain, 24);
        ui.backend = Some(crate::link::Backend::Local(runtime.clone()));
        ui.template_id = Some("chat".into());
        ui.who = Some(crate::identity::Who {
            user: "bob".into(),
            source: "test".into(),
            writable: false,
            foreign: true,
        });
        ui.open().await;
        assert!(ui.model_status.is_some());
        assert_eq!(model_calls.load(Ordering::SeqCst), 0);

        let (mut ui, _writer, mut jobs_rx) = test_ui_with_jobs(Output::Plain, 24);
        ui.backend = Some(crate::link::Backend::Local(runtime.clone()));
        ui.session =
            Some(crate::link::Backend::Local(runtime.clone()).session("chat", "bob".into()));
        ui.template_id = Some("chat".into());
        ui.who = Some(crate::identity::Who {
            user: "bob".into(),
            source: "test".into(),
            writable: false,
            foreign: true,
        });
        ui.set_commands(vec![
            command("model", "model", CommandKind::Handler),
            command("export", "export", CommandKind::Handler),
            command("checkpoints", "checkpoints", CommandKind::Handler),
        ]);
        for (line, expected) in [
            ("/model", "model"),
            ("/export", "export"),
            ("/checkpoints", "checkpoints"),
        ] {
            ui.submit(line.into(), false).await;
            let job = jobs_rx.try_recv().expect(line);
            let done = super::run_job(job).await;
            if expected == "checkpoints" {
                assert!(
                    matches!(done, super::Done::Failed(_)),
                    "checkpoints always reads the runtime, not a host command"
                );
            } else {
                assert!(
                    matches!(done, super::Done::Command(ref outcome) if outcome.name == expected && !outcome.is_error),
                    "{line}"
                );
            }
        }
        assert_eq!(model_calls.load(Ordering::SeqCst), 0);
        assert_eq!(export_calls.load(Ordering::SeqCst), 0);
        assert_eq!(checkpoint_calls.load(Ordering::SeqCst), 0);

        runtime
            .session("chat", "ada")
            .run("remember this")
            .await
            .unwrap();
        let session = crate::link::Backend::Local(runtime.clone()).session("chat", "ada".into());
        let (mut ui, _writer, mut jobs_rx) = test_ui_with_jobs(Output::Plain, 24);
        ui.backend = Some(crate::link::Backend::Local(runtime.clone()));
        ui.session = Some(session);
        ui.template_id = Some("chat".into());
        ui.who = Some(crate::identity::Who {
            user: "ada".into(),
            source: "test".into(),
            writable: true,
            foreign: false,
        });
        ui.mode = Mode::ConfirmDelete;
        ui.on_action(Action::Submit("y".into())).await;
        let job = jobs_rx.try_recv().unwrap();
        assert!(matches!(job, super::Job::Clear(_)));
        let done = super::run_job(job).await;
        assert!(
            matches!(done, super::Done::Command(ref outcome) if outcome.name == "delete" && !outcome.is_error)
        );
        assert_eq!(delete_calls.load(Ordering::SeqCst), 0);
        assert!(
            runtime
                .inspect(&borril_kernel::InstanceId::new("chat", "ada"))
                .await
                .unwrap()
                .is_none()
        );

        let (mut ui, _writer, mut jobs_rx) = test_ui_with_jobs(Output::Plain, 24);
        ui.backend = Some(crate::link::Backend::Local(runtime.clone()));
        ui.session =
            Some(crate::link::Backend::Local(runtime.clone()).session("chat", "bob".into()));
        ui.template_id = Some("chat".into());
        ui.who = Some(crate::identity::Who {
            user: "bob".into(),
            source: "test".into(),
            writable: true,
            foreign: true,
        });
        ui.set_commands(vec![command("model", "model", CommandKind::Handler)]);
        ui.on_action(Action::Submit("/model".into())).await;
        let job = jobs_rx.try_recv().unwrap();
        assert!(matches!(job, super::Job::Submit(_, ref line) if line == "/model"));
        let _ = super::run_job(job).await;
        assert_eq!(model_calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn explain_queues_the_rule_without_blocking_and_keeps_the_approval() {
        let runtime = borril_runtime::BorrilRuntime::builder()
            .provider(Arc::new(borril_providers::ScriptedProvider::new(
                "mock",
                Vec::new(),
            )))
            .agent(borril_runtime::AgentDef::new("chat").model("mock/demo"))
            .build()
            .await
            .unwrap();
        let (mut ui, writer, mut jobs_rx) = test_ui_with_jobs(Output::Plain, 24);
        ui.session = Some(crate::link::Backend::Local(runtime).session("chat", "ada".into()));
        ui.who = Some(crate::identity::Who {
            user: "ada".into(),
            source: "test".into(),
            writable: true,
            foreign: false,
        });
        let interaction = tool_approval(json!({ "command": "git status" }));
        ui.await_answer(interaction.clone());
        ui.answer_approval("e").await;
        assert!(matches!(ui.mode, Mode::Approve(..)));
        ui.screen.frame().unwrap();
        let text = writer.text();
        assert!(text.contains("the call's full arguments:"), "{text:?}");
        assert!(text.contains("\"command\": \"git status\""), "{text:?}");
        assert!(matches!(
            jobs_rx.try_recv().unwrap(),
            super::Job::Explain(_, _)
        ));
    }

    #[test]
    fn read_only_long_approval_shows_full_arguments_without_explain_hint() {
        let mut args = serde_json::Map::new();
        for i in 0..20 {
            args.insert(format!("key{i}"), json!(format!("value{i}")));
        }
        let interaction = tool_approval(serde_json::Value::Object(args));
        let (mut ui, writer) = test_ui(Output::Rich { color: false }, 40);
        ui.who = Some(crate::identity::Who {
            user: "bob".into(),
            source: "test".into(),
            writable: false,
            foreign: true,
        });
        ui.await_answer(interaction);
        ui.refresh();
        ui.screen.frame().unwrap();
        let text = writer.text();
        assert!(!text.contains("e shows them"), "{text:?}");
        assert!(text.contains("key19"), "{text:?}");
        assert!(matches!(ui.mode, Mode::Normal));
    }

    #[tokio::test]
    async fn gate_failed_shows_diagnostics_and_the_last_draft() {
        let (mut ui, writer) = test_ui(Output::Plain, 24);
        ui.who = Some(crate::identity::Who {
            user: "ada".into(),
            source: "test".into(),
            writable: true,
            foreign: false,
        });
        ui.render(borril_runtime::AgentEvent::TurnFinished {
            turn_id: "t1".into(),
            outcome: borril_kernel::TurnOutcome::GateFailed {
                last_draft: json!("draft sentence"),
                diagnostics: "missing citation".into(),
                usage: borril_kernel::TokenUsage::default(),
            },
        })
        .await;
        ui.screen.frame().unwrap();
        let text = writer.text();
        assert!(
            text.contains("failed its checks: missing citation"),
            "{text:?}"
        );
        assert!(text.contains("draft: draft sentence"), "{text:?}");
    }

    #[tokio::test]
    async fn pasting_an_at_sign_starts_listing_the_project_files() {
        let (mut ui, _writer) = test_ui(Output::Rich { color: false }, 24);
        let (files, mut listed) = tokio::sync::mpsc::unbounded_channel::<Vec<String>>();
        ui.files = files;
        ui.on_paste("no mention here");
        assert!(!ui.listing_files);
        ui.on_paste(" see @");
        assert!(ui.listing_files);
        let sent = tokio::time::timeout(std::time::Duration::from_secs(30), listed.recv())
            .await
            .expect("the file listing was never sent");
        ui.files_listed(sent.unwrap());
        assert!(!ui.listing_files);
        ui.editor.files_changed();
        ui.on_paste("x @");
        assert!(ui.listing_files);
    }

    #[tokio::test]
    async fn clearing_the_conversation_leaves_the_editor_idle() {
        let (mut ui, _writer) = test_ui(Output::Plain, 24);
        ui.editor.set_busy(true);
        ui.busy_since = Some(std::time::Instant::now());
        ui.reload_after_clear().await;
        assert!(!ui.editor.is_busy());
        assert!(ui.busy_since.is_none());
    }
}
