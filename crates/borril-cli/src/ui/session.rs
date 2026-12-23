//! Opening the agent's conversation, replaying it, and keeping its state in step.

use super::jobs::Job;
use super::mode::Mode;
use super::options::Ready;
use super::{Ui, notice};
use crate::cli::WORDMARK;
use crate::editor::Action;
use crate::graphemes::width;
use crate::history;
use crate::link::{Backend, Link};
use crate::sanitize::clean_line;
use crate::screen::{Line, Span, Tone};
use crate::soup;
use crate::status::{Meter, Reach, mode_name};
use crate::terminfo::Charset;
use crate::theme::{Hue, Style};
use borril_kernel::{FailureCode, FrameEntryKind, PermissionMode, TurnOutcome};
use borril_runtime::ModelStatus;
use std::io::Write;
use std::time::Instant;

const EXCHANGES_ON_OPEN: usize = 3;
const REPLAY_LINES: usize = 400;
const KEYS_HINT: &str = "/ for commands · @ for files · % for notebook documents · /help for keys";
const TITLE_ROWS: usize = 1;
const WELCOME_ROWS: usize = 1;
/// The gap, the input box and the status bar.
const PINNED_ROWS: usize = 5;

impl<W: Write> Ui<W> {
    pub(super) async fn load_model_status(&mut self) {
        let Some(session) = self.session.clone() else {
            return;
        };
        let Ok(status) = session.model_status().await else {
            return;
        };
        let through_soup = |status: &ModelStatus| status.current.provider == soup::PROVIDER;
        let was = self.model_status.as_ref().is_some_and(through_soup);
        let opening = self.model_status.is_none();
        if self.writable()
            && let Some(Backend::Local(runtime)) = self.backend.clone()
        {
            if through_soup(&status) && !was {
                let keys = self.opts.shell_keys.clone();
                self.queue_job(Job::PrepareSoup(runtime.catalog().clone(), keys));
            }
            if opening && let Some(lost) = soup::lost_model(&runtime, session.instance_id()).await {
                self.say(
                    format!(
                        "⚠ provider-soup does not offer {} any more, so this conversation uses \
                         {}; choose another with /model",
                        lost.chosen, lost.instead
                    ),
                    Tone::Notice,
                );
            }
        }
        if let Some(Backend::Local(runtime)) = &self.backend {
            let priced = status.allowed.iter().filter_map(|m| {
                let mut info = runtime.catalog().resolve_model(Some(&m.provider), &m.model);
                info.pricing = runtime.pricing().lookup(&m.provider, &m.model);
                let price = soup::price_of(&info)?;
                Some((format!("{}/{}", m.provider, m.model), price))
            });
            self.prices = priced.collect();
        }
        self.status.model = Some(status.current.clone());
        self.model_status = Some(status);
        self.sync_completions();
    }

    pub(super) async fn reload_after_clear(&mut self) {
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
        self.last_finished = None;
        self.streamed.clear();
        self.joined = None;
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

    pub(super) fn show_recovery(&mut self) {
        if matches!(self.mode, Mode::Recover) {
            return;
        }
        self.say(
            "⚠ the last turn stopped before a tool call's result was stored and needs recovery: \
             the tool may have run, and Borril runs it again only if it declares that safe",
            Tone::Notice,
        );
        if self.writable() && matches!(self.mode, Mode::Normal) {
            self.set_mode(Mode::Recover);
        }
    }

    /// Draws the last exchanges stored after entry `from`, and returns whether there are any.
    async fn replay(&mut self, session: &Link, from: u64, turn_running: bool) -> bool {
        let entries = history::read_all(from, |after, limit| {
            let session = session.clone();
            async move { session.entries(after, limit).await }
        })
        .await
        .unwrap_or_default();
        let last = entries.last().map_or(from, |entry| entry.seq);
        self.joined = turn_running.then_some(last);
        let messages = history::messages(&entries);
        let had_messages = !messages.is_empty();
        let recent = history::last_exchanges(&messages, EXCHANGES_ON_OPEN);
        let from = recent.first().map_or(u64::MAX, |m| m.seq);
        if recent.len() < messages.len() {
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

    /// Shows the reply of a joined turn that ended without one seen here: it was announced
    /// before this terminal listened and stored only after it had read the history.
    pub(super) async fn show_missed_reply(&mut self) {
        let (Some(joined), Some(session)) = (self.joined.take(), self.session.clone()) else {
            return;
        };
        let mut entries = history::read_all(joined, |after, limit| {
            let session = session.clone();
            async move { session.entries(after, limit).await }
        })
        .await
        .unwrap_or_default();
        entries.retain(|entry| matches!(entry.kind, FrameEntryKind::AssistantText { .. }));
        let lines = self.transcript.replay_with_label(&entries, true, None);
        self.print(lines);
    }

    /// Opens the transcript with the Borril wordmark, when the terminal can draw it and has
    /// room for it with the header and the input box below.
    pub(super) fn show_wordmark(&mut self) {
        let mut opening: Vec<Line> = WORDMARK
            .lines()
            .map(|row| Line::styled(vec![Span::new(row, Style::hue(Hue::Accent))]))
            .collect();
        let wide = opening
            .iter()
            .any(|line| width(&line.text) >= self.screen.cols());
        if wide || self.opts.capabilities.charset != Charset::Unicode {
            return;
        }
        opening.push(Line::blank());
        let mut header: Vec<Line> = self
            .opts
            .notices
            .iter()
            .map(|line| notice(line, Tone::Dim))
            .collect();
        header.push(notice(KEYS_HINT, Tone::Dim));
        let single_rows = TITLE_ROWS + WELCOME_ROWS + usize::from(self.opts.mode_name.is_some());
        let rows = self.screen.rows_of(&opening) + self.screen.rows_of(&header) + single_rows;
        if rows + PINNED_ROWS <= self.screen.rows() {
            self.screen.print_opening(opening);
        }
    }

    fn welcome(&self) -> Line {
        if !self.writable() {
            return notice(
                "No conversation stored yet. This view is read-only.",
                Tone::Dim,
            );
        }
        Line::styled(vec![
            Span::new("● ", Style::hue(Hue::Accent)),
            Span::new("New conversation", Style::hue(Hue::Accent).bold()),
            Span::new(
                " · type a message to begin, or / for commands",
                Style::default(),
            ),
        ])
        .prose(2)
    }

    pub(super) async fn open(&mut self) {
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
                    self.print(vec![self.welcome()]);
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
        let cleared = info.compaction_summary.is_none();
        if !cleared {
            self.say("┄ earlier conversation summarized ┄", Tone::Dim);
        }
        let from = if cleared { info.checkpoint_seq } else { 0 };
        let open = running || info.suspended_interaction.is_some();
        let history = self.replay(&session, from, open).await;
        if let Some(interaction) = info.suspended_interaction {
            self.say("this agent is waiting for an answer:", Tone::Notice);
            self.await_answer(interaction);
        } else if !running
            && let Ok(Some((_, TurnOutcome::Failed { code, .. }))) = session.last_outcome().await
            && code == FailureCode::RecoveryRequired
        {
            self.show_recovery();
        } else if !history && !open && matches!(self.mode, Mode::Normal) {
            self.print(vec![self.welcome()]);
        }
    }

    pub(super) async fn on_ready(&mut self, ready: Ready) {
        self.can_detach = self.opts.opened.call(&ready);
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
        self.print(vec![Line::styled(header).prose(2)]);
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
        self.say(KEYS_HINT, Tone::Dim);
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

    pub(super) fn take_status(&mut self, info: &borril_runtime::InstanceInspection) {
        if let Some(model) = &info.model {
            self.status.model = Some(model.clone());
        }
        if self.plan {
            self.status.mode = Some(PermissionMode::Plan);
        }
        if info.context.is_some() {
            self.status.context = info.context;
        }
        self.status.total_usd = info.chat_usage.total_cost_usd;
        self.status.turn_usd = info
            .last_turn_usage
            .as_ref()
            .filter(|_| match &self.last_finished {
                Some(turn) => info.last_turn_id.as_ref() == Some(turn),
                None => info.chat_usage.total_calls > 0,
            })
            .map(|u| u.total_cost_usd);
        self.status.subagents = info.active_subagents;
    }

    pub(super) fn track(&mut self, turn_id: String) {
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

    pub(super) fn settle(&mut self, turn_id: &str) {
        self.order.retain(|t| t != turn_id);
        if !self.order.is_empty() {
            self.activity = "thinking".into();
        } else {
            self.busy_since = None;
            self.editor.set_busy(false);
        }
    }

    pub(super) async fn resync(&mut self) {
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
        let cleared = info
            .filter(|i| i.compaction_summary.is_none())
            .map_or(0, |i| i.checkpoint_seq);
        let from = history::last_exchanges(&messages, 1)
            .first()
            .map_or(0, |m| m.seq.saturating_sub(1))
            .max(cleared);
        let suspended = info.and_then(|i| i.suspended_interaction.clone());
        self.replay(&session, from, running || suspended.is_some())
            .await;
        match suspended {
            Some(interaction) => self.await_answer(interaction),
            None if matches!(self.mode, Mode::Approve(..)) => self.set_mode(Mode::Normal),
            None => {}
        }
    }

    pub(super) fn own_label(&self) -> Option<&str> {
        self.session.as_ref().map(Link::label)
    }
}
