//! The loop that reads the terminal, the agent and the host, and decides when to draw.

use super::files::external_edit;
use super::input::scroll_key;
use super::jobs::{Done, Job, run_job};
use super::live::DOT_FRAME;
use super::mode::Mode;
use super::{DETACHED, HostLink, OWNER_GONE, Ui, UiOptions};
use crate::connect::{Connected, WhenReady};
use crate::editor::Action;
use crate::link::Backend;
use crate::sanitize::clean_line;
use crate::screen::{Live, Output, Screen, Tone};
use crate::terminal::{self, ScreenState};
use borril_runtime::{AgentEvent, Profile};
use crossterm::event::{Event, EventStream, KeyEvent, KeyEventKind};
use futures::StreamExt;
use futures::stream::BoxStream;
use std::io::Write;
use std::time::Duration;
use tokio::sync::mpsc;
use tokio::time::Instant;

const FRAME: Duration = Duration::from_millis(16);
const DRAG_STEP: Duration = Duration::from_millis(40);

/// Something that needs the terminal for itself for a while.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Errand {
    /// Edits the draft in the user's editor.
    Editor,
    /// Asks for a provider's credentials.
    Connect,
}

enum Outcome {
    Edited(Result<String, String>),
    Connected(Result<Option<Connected>, String>),
}

async fn next_event(events: &mut Option<BoxStream<'static, AgentEvent>>) -> Option<AgentEvent> {
    match events {
        Some(events) => events.next().await,
        None => std::future::pending().await,
    }
}

async fn wake_at(at: Option<Instant>) {
    match at {
        Some(at) => tokio::time::sleep_until(at).await,
        None => std::future::pending().await,
    }
}

/// Runs the interactive terminal interface until the user exits or the host goes away.
///
/// Returns the process exit status: 0 when the user exited, 1 when the host failed or
/// exited first, [`DETACHED`] after `/detach`, and [`OWNER_GONE`] when the process this terminal attached to went away.
///
/// A change is drawn at once unless the last frame is less than 16 ms old, so a fast stream
/// or a burst of keys redraws the screen at most about 60 times a second, and an idle
/// interface draws nothing.
///
/// # Errors
///
/// Returns an error if the terminal cannot be read or written.
pub async fn run<W: Write>(
    mut link: HostLink,
    out: W,
    (cols, rows): (usize, usize),
    opts: UiOptions,
    state: ScreenState,
) -> std::io::Result<i32> {
    let (jobs_tx, mut jobs_rx) = mpsc::unbounded_channel::<Job>();
    let (done_tx, mut done_rx) = mpsc::unbounded_channel::<Done>();
    let (files_tx, mut files_rx) = mpsc::unbounded_channel::<Vec<String>>();
    let (notes_tx, mut notes_rx) = mpsc::unbounded_channel::<Vec<String>>();
    let worker = tokio::spawn(async move {
        while let Some(job) = jobs_rx.recv().await {
            if job.is_aside() {
                let done_tx = done_tx.clone();
                tokio::spawn(async move { done_tx.send(run_job(job).await) });
            } else if done_tx.send(run_job(job).await).is_err() {
                break;
            }
        }
    });
    let mut screen = Screen::new(out, cols, rows, opts.output, opts.theme.clone());
    screen.set_state(state.clone());
    screen.set_capabilities(opts.capabilities.clone());
    let mut ui = Ui::new(screen, opts, jobs_tx, files_tx, notes_tx);
    ui.show_wordmark();
    ui.draw()?;
    let mut keys = EventStream::new();
    let mut ready_pending = true;
    let mut code = 0;
    let mut changed = false;
    let mut drawn = Instant::now();
    while !ui.exit {
        let wake = if changed { Some(FRAME) } else { ui.wait() };
        changed |= tokio::select! {
            event = keys.next() => match event {
                Some(event) => ui.on_terminal_event(event?).await?,
                None => {
                    ui.exit = true;
                    false
                }
            },
            result = &mut link.ready, if ready_pending => {
                ready_pending = false;
                let failure = match result {
                    Ok(Ok(info)) => {
                        ui.on_ready(info).await;
                        None
                    }
                    Ok(Err(message)) => Some(clean_line(&message)),
                    Err(_) => Some("the agent's host exited before it was ready".to_string()),
                };
                if let Some(message) = failure {
                    for line in link.last_output().await {
                        ui.say(format!("│ {}", clean_line(&line)), Tone::Dim);
                    }
                    ui.say(format!("✗ {message}"), Tone::Error);
                    code = 1;
                    ui.exit = true;
                }
                true
            }
            Some(line) = link.output.recv() => {
                ui.say(format!("│ {}", clean_line(&line)), Tone::Dim);
                true
            }
            Some(update) = link.updates.recv() => {
                ui.take_update(update).await;
                true
            }
            () = link.closed.cancelled(), if !ready_pending => {
                ui.flush_text();
                if ui.backend.as_ref().is_some_and(|b| b.remote().is_some()) {
                    ui.say("⚠ the process that held this agent went away", Tone::Notice);
                    code = OWNER_GONE;
                } else {
                    ui.say("✗ the agent's host process exited", Tone::Error);
                    code = 1;
                }
                ui.exit = true;
                true
            }
            event = next_event(&mut ui.events) => {
                match event {
                    Some(event) => ui.render(event).await,
                    None => ui.events = None,
                }
                true
            }
            Some(done) = done_rx.recv() => {
                ui.on_done(done).await;
                true
            }
            Some(files) = files_rx.recv() => {
                ui.files_listed(files);
                true
            }
            Some(notes) = notes_rx.recv() => {
                ui.notes_listed(notes);
                true
            }
            messages = state.background_panics() => {
                for message in messages {
                    ui.say(format!("✗ {message}"), Tone::Error);
                }
                true
            }
            () = wake_at(wake.map(|after| drawn + after)) => {
                ui.screen.select_on();
                true
            }
        };
        if let Some(errand) = ui.errand.take() {
            drop(keys);
            ui.run_errand(errand, &state).await?;
            keys = EventStream::new();
        }
        if changed && !ui.exit && drawn.elapsed() >= FRAME {
            ui.draw()?;
            changed = false;
            drawn = Instant::now();
        }
    }
    if code == OWNER_GONE {
        ui.keep_draft();
    }
    let _ = ui.close();
    worker.abort();
    if ui.detach && code == 0 {
        code = DETACHED;
    }
    Ok(code)
}

impl<W: Write> Ui<W> {
    pub(super) fn draw(&mut self) -> std::io::Result<()> {
        self.refresh();
        self.screen.frame()
    }

    /// Ends the view and leaves the transcript in the terminal, with what was still streaming.
    pub(super) fn close(&mut self) -> std::io::Result<()> {
        let unfinished = match self.opts.output {
            Output::Full => self.transcript.live(),
            Output::Plain => self.transcript.end_turn(true),
        };
        self.screen.set_live(Live::default());
        self.print(unfinished);
        self.screen.finish()
    }

    /// Hands the unsent message to the interface that follows, not a half-typed answer to a
    /// question, which that interface asks again.
    pub(super) fn keep_draft(&mut self) {
        let draft = match self.mode {
            Mode::Normal => self.editor.text(),
            _ => self.dialog_draft.take().unwrap_or_default(),
        };
        self.opts.draft.keep(draft);
    }

    /// How long after a frame something on it changes by itself: the dot of a running turn,
    /// a note that goes away or a selection dragged past an edge.
    pub(super) fn wait(&mut self) -> Option<Duration> {
        let note = self
            .note
            .map(|(_, until)| until.saturating_duration_since(std::time::Instant::now()));
        [
            self.busy().then_some(DOT_FRAME),
            self.screen.select_scrolls().then_some(DRAG_STEP),
            note,
        ]
        .into_iter()
        .flatten()
        .min()
    }

    /// Handles what the terminal sent, and returns whether there may be something to draw.
    async fn on_terminal_event(&mut self, event: Event) -> std::io::Result<bool> {
        match event {
            Event::Key(key) if key.kind != KeyEventKind::Release => self.on_key(key).await,
            Event::Paste(text) => self.on_paste(&text),
            Event::Mouse(mouse) => return self.on_mouse(mouse),
            Event::Resize(cols, rows) => self.screen.resize(cols.into(), rows.into()),
            _ => return Ok(false),
        }
        Ok(true)
    }

    async fn on_key(&mut self, key: KeyEvent) {
        self.note = None;
        if self.opts.output == Output::Full
            && let Some(scroll) = scroll_key(&key)
        {
            self.on_scroll_key(scroll);
            return;
        }
        self.screen.clear_selection();
        let before = self.editor.command_text();
        let action = match self.dialog_key(key) {
            Some(action) => action,
            None => self.editor.handle(key),
        };
        let command = self.editor.command_text();
        if command.is_some() && command != before {
            self.sync_completions();
        }
        if matches!(action, Action::Submit(_) | Action::Queue(_)) {
            self.screen.follow();
        }
        self.on_action(action).await;
        self.list_mentions();
    }

    /// Gives the terminal to an errand and takes it back when that ends.
    async fn run_errand(&mut self, errand: Errand, state: &ScreenState) -> std::io::Result<()> {
        let output = self.opts.output;
        self.screen.suspend()?;
        terminal::restore(output, state);
        self.opts.hand_off.begin();
        let outcome = match errand {
            Errand::Editor => Outcome::Edited(external_edit(&self.editor.text()).await),
            Errand::Connect => Outcome::Connected(self.ask_credentials().await),
        };
        self.opts.hand_off.end();
        terminal::resume(output)?;
        let size = (self.screen.cols(), self.screen.rows());
        let (cols, rows) = terminal::terminal_size_or(size);
        self.screen.resize(cols, rows);
        self.screen.invalidate();
        match outcome {
            Outcome::Edited(Ok(text)) => {
                self.editor.set_text(&text);
                self.sync_completions();
                self.list_mentions();
            }
            Outcome::Edited(Err(e)) => {
                self.say(format!("✗ editor: {}", clean_line(&e)), Tone::Error);
            }
            Outcome::Connected(Ok(Some(connected))) => self.connected(connected).await,
            Outcome::Connected(Ok(None)) => self.say("/connect cancelled", Tone::Dim),
            Outcome::Connected(Err(e)) => self.say(format!("✗ {}", clean_line(&e)), Tone::Error),
        }
        Ok(())
    }

    async fn ask_credentials(&self) -> Result<Option<Connected>, String> {
        let catalog = match &self.backend {
            Some(Backend::Local(runtime)) => runtime.catalog().clone(),
            _ => borril_providers::ModelCatalog::builtin_shared(),
        };
        let suggested = self.current_provider();
        let production = match &self.backend {
            Some(Backend::Local(runtime)) => runtime.limits().profile() == Profile::Production,
            _ => false,
        };
        let access = crate::soup::Access {
            keys: self.opts.shell_keys.clone(),
            production,
        };
        tokio::task::spawn_blocking(move || {
            let creds = crate::credentials::Credentials::from_env(|n| std::env::var(n).ok())?;
            let suggested = suggested.as_deref();
            let when = WhenReady::Replace;
            crate::connect::setup_interactive(&catalog, &creds, suggested, when, &access)
        })
        .await
        .map_err(|e| e.to_string())?
    }
}
