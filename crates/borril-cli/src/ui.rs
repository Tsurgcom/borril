mod answers;
mod approval;
mod commands;
mod events;
mod files;
mod help;
mod input;
mod jobs;
mod live;
mod local;
mod menu;
mod mode;
mod notebook;
mod options;
mod reports;
mod selectors;
mod session;
mod submit;
#[cfg(test)]
mod tests;

pub use approval::{Decision, approval_lines};
pub use commands::ui_command_names;
pub use options::{AcceptEdits, HandOff, HostLink, Ready, TrustPrompt, UiOptions};

use crate::editor::{Action, Editor};
use crate::highlight::Highlighter;
use crate::identity::Who;
use crate::link::{Backend, Link};
use crate::sanitize::clean_line;
use crate::screen::{Line, Output, Screen, Tone};
use crate::status::{Bar, Meter};
use crate::transcript::Transcript;
use borril_runtime::{AgentEvent, CommandInfo, ModelStatus};
use crossterm::event::{Event, EventStream, KeyEventKind};
use files::external_edit;
use futures::StreamExt;
use futures::stream::BoxStream;
use input::scroll_key;
use jobs::{Done, Job, run_job};
use live::DOT_FRAME;
use mode::Mode;
use std::collections::{HashMap, HashSet, VecDeque};
use std::io::Write;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::mpsc;

const PROMPT: &str = "› ";
const FRAME: Duration = Duration::from_millis(16);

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

    fn refusal(&self) -> String {
        self.who
            .as_ref()
            .map_or_else(String::new, |w| format!("read-only: {}", w.refusal()))
    }

    fn queue_job(&self, job: Job) {
        let _ = self.jobs.send(job);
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
