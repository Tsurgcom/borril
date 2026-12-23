//! The interactive terminal interface: one user's conversation with one agent.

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
mod run;
mod selectors;
mod session;
mod submit;
#[cfg(test)]
mod tests;

pub use approval::{Decision, approval_lines};
pub use commands::ui_command_names;
pub use options::{
    AcceptEdits, Draft, HandOff, HostLink, Opened, Ready, TrustPrompt, UiOptions, Update,
};
pub use run::run;

use crate::editor::{Action, Editor};
use crate::highlight::Highlighter;
use crate::identity::Who;
use crate::link::{Backend, Link};
use crate::sanitize::clean_line;
use crate::screen::{Line, Output, Screen, Tone};
use crate::status::{Bar, Meter};
use crate::transcript::Transcript;
use borril_runtime::{AgentEvent, CommandInfo, ModelStatus};
use futures::stream::BoxStream;
use jobs::Job;
use mode::Mode;
use run::Errand;
use std::collections::{HashMap, HashSet, VecDeque};
use std::io::Write;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;
use tokio::sync::mpsc;

const PROMPT: &str = "› ";

/// What [`run`] returns when the process this terminal attached to went away, so the caller
/// can take the agent over or attach to whoever did.
pub const OWNER_GONE: i32 = -1;

/// What [`run`] returns when the person asked to leave the agent running.
pub const DETACHED: i32 = -2;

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
    prices: crate::completions::Prices,
    /// The providers of provider-soup whose models `/model` may lack.
    unavailable: Vec<crate::soup::Unavailable>,
    pending: VecDeque<Action>,
    mode: Mode,
    events: Option<BoxStream<'static, AgentEvent>>,
    order: VecDeque<String>,
    finished: HashSet<String>,
    last_finished: Option<String>,
    transcript: Transcript,
    streamed: HashSet<String>,
    /// The last entry shown when this terminal joined a running turn, until it sees a reply.
    joined: Option<u64>,
    waiting: HashMap<String, String>,
    activity: String,
    busy_since: Option<Instant>,
    meter: Meter,
    status: Bar,
    plan: bool,
    jobs: mpsc::UnboundedSender<Job>,
    files: mpsc::UnboundedSender<Vec<String>>,
    listing_files: bool,
    notes: mpsc::UnboundedSender<Vec<String>>,
    listing_notes: bool,
    last_interrupt: Option<Instant>,
    last_click: Option<(Instant, u16, u16)>,
    note: Option<(&'static str, Instant)>,
    errand: Option<Errand>,
    exit: bool,
    detach: bool,
    can_detach: bool,
    history_path: Option<PathBuf>,
    history_user: Option<String>,
    dialog_draft: Option<String>,
    /// When a question interrupted a draft; Enter does not answer it for a moment after that.
    interrupted: Option<Instant>,
    pending_trust: Option<TrustPrompt>,
}

fn notice(text: &str, tone: Tone) -> Line {
    Line::new(clean_line(text), tone).prose(2)
}

impl<W: Write> Ui<W> {
    fn new(
        screen: Screen<W>,
        opts: UiOptions,
        jobs: mpsc::UnboundedSender<Job>,
        files: mpsc::UnboundedSender<Vec<String>>,
        notes: mpsc::UnboundedSender<Vec<String>>,
    ) -> Self {
        let mut editor = Editor::new();
        editor.set_completion(opts.output == Output::Full);
        editor.set_text(&opts.draft.take());
        Self {
            backend: None,
            screen,
            editor,
            transcript: Transcript::new(Some(Arc::new(Highlighter::new())), opts.tools),
            opts,
            template_id: None,
            who: None,
            session: None,
            commands: Vec::new(),
            model_status: None,
            prices: crate::completions::Prices::new(),
            unavailable: Vec::new(),
            pending: VecDeque::new(),
            mode: Mode::Normal,
            events: None,
            order: VecDeque::new(),
            finished: HashSet::new(),
            last_finished: None,
            streamed: HashSet::new(),
            joined: None,
            waiting: HashMap::new(),
            activity: String::new(),
            busy_since: None,
            meter: Meter::default(),
            status: Bar::default(),
            plan: false,
            jobs,
            files,
            listing_files: false,
            notes,
            listing_notes: false,
            last_interrupt: None,
            last_click: None,
            note: None,
            errand: None,
            exit: false,
            detach: false,
            can_detach: false,
            history_path: None,
            history_user: None,
            dialog_draft: None,
            interrupted: None,
            pending_trust: None,
        }
    }

    fn print(&mut self, lines: Vec<Line>) {
        self.screen.print(lines);
    }

    fn say(&mut self, text: impl Into<String>, tone: Tone) {
        let lines = self.transcript.note(notice(&text.into(), tone));
        self.print(lines);
    }

    /// Prints lines that stand on their own, set apart from what comes before and after.
    fn report(&mut self, lines: Vec<Line>) {
        let lines = self.transcript.report(lines);
        self.print(lines);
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
