//! The commands the interface runs itself, without asking the agent.

use super::approval::{approval_choices, parse_approval_mode};
use super::commands::{LocalAction, command_spec};
use super::help::{command_help, help_lines};
use super::jobs::Job;
use super::mode::Mode;
use super::{Ui, Update};
use crate::link::Backend;
use crate::sanitize::clean_line;
use crate::screen::{Line, Span, Tone};
use crate::status::{Status, dollars, mode_name, status_report};
use crate::theme::{Hue, Style, Theme, ThemeCommand, parse_theme_command};
use borril_kernel::PermissionMode;
use std::io::Write;

impl<W: Write> Ui<W> {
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
                self.report(status_report(&status, borril_runtime::time::now_epoch_ms()));
            }
            Ok(None) => self.say(
                format!("nothing stored for {} yet", clean_line(&self.user())),
                Tone::Dim,
            ),
            Err(e) => self.say(format!("✗ status: {e}"), Tone::Error),
        }
    }

    pub(super) fn turn_summary(&self) -> Line {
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
        Line::styled(spans).prose(2)
    }

    pub(super) async fn show_turn_summary(&mut self) {
        let Some(session) = &self.session else {
            return;
        };
        if let Ok(Some(info)) = session.inspect().await {
            self.take_status(&info);
            let lines = self.transcript.note(self.turn_summary());
            self.print(lines);
        }
    }

    pub(super) fn help(&mut self, rest: &str) {
        let cols = self.screen.cols().saturating_sub(1).max(20);
        let raw = rest.trim().trim_start_matches('/');
        if raw.is_empty() {
            self.report(help_lines(&self.commands, cols));
            return;
        }
        let name = match raw.to_ascii_lowercase() {
            quit if quit == "quit" => "exit".to_string(),
            name => name,
        };
        match self.commands.iter().find(|c| c.name == name) {
            Some(command) => self.report(command_help(&[command], cols)),
            None => self.say(format!("✗ unknown command /{raw}"), Tone::Error),
        }
    }

    pub(super) fn expand(&mut self, back: usize) {
        match self.transcript.expand(back) {
            Some(lines) => self.report(lines),
            None => self.say("no tool output to expand", Tone::Dim),
        }
    }

    pub(super) async fn local_command(&mut self, name: &str, rest: &str) -> bool {
        let Some(action) = command_spec(name).and_then(|spec| spec.action) else {
            return false;
        };
        match action {
            LocalAction::Exit => self.exit = true,
            LocalAction::Detach => self.detach(),
            LocalAction::Agents => self.agents_command(rest).await,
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
            LocalAction::Clear if !self.writable() => {
                let refusal = self.refusal();
                self.say(refusal, Tone::Notice);
            }
            LocalAction::Clear => match rest.trim().to_ascii_lowercase().as_str() {
                "" => {
                    let Some(session) = self.session.clone() else {
                        return true;
                    };
                    if self.busy() {
                        self.say("/clear runs when the turn ends", Tone::Dim);
                    }
                    self.activity = "running /clear".into();
                    self.queue_job(Job::AfterTurn(session, "/clear".into()));
                }
                "all" => self.set_mode(Mode::ConfirmDelete),
                _ => self.say(
                    "✗ /clear starts a new chat; /clear all also erases the agent's memory",
                    Tone::Error,
                ),
            },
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
                Some(Backend::Local(_)) => self.errand = Some(super::run::Errand::Connect),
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

    fn detach(&mut self) {
        let attached = self.backend.as_ref().is_some_and(|b| b.remote().is_some());
        if !attached && !self.can_detach {
            self.say(
                "✗ /detach needs an agent other terminals can attach to: not a --temp one, a \
                 read-only view, one on Postgres, or one whose attach socket could not be \
                 made, as when the path in XDG_RUNTIME_DIR is too long",
                Tone::Error,
            );
            return;
        }
        self.detach = true;
        self.exit = true;
    }

    async fn agents_command(&mut self, rest: &str) {
        let words: Vec<&str> = rest.split_whitespace().collect();
        let running = crate::background::running().await;
        match words[..] {
            [] => {
                let now = borril_runtime::time::now_epoch_ms();
                let mut lines: Vec<Line> = crate::background::table(&running, now)
                    .into_iter()
                    .map(|row| Line::new(row, Tone::Dim))
                    .collect();
                if running.is_empty() {
                    lines = vec![Line::new("no agent is running", Tone::Dim)];
                }
                self.report(lines);
            }
            ["stop", id] => {
                let outcome = match crate::background::choose(&running, id) {
                    Ok(one) if u32::try_from(one.pid) == Ok(std::process::id()) => {
                        Err("that is this agent; leave it with /exit".to_string())
                    }
                    Ok(one) => crate::background::stop(one).await.map(|()| one.id.clone()),
                    Err(e) => Err(e),
                };
                match outcome {
                    Ok(id) => self.say(format!("stopped {id}"), Tone::Dim),
                    Err(e) => self.say(format!("✗ {}", clean_line(&e)), Tone::Error),
                }
            }
            _ => self.say("✗ /agents takes nothing, or stop ID", Tone::Error),
        }
    }

    fn set_theme(&mut self, theme: Theme) {
        let name = theme.name;
        self.opts.theme = theme.clone();
        self.screen.set_theme(theme);
        self.sync_completions();
        self.say(format!("theme {name}"), Tone::Dim);
    }

    pub(super) async fn take_update(&mut self, update: Update) {
        match update {
            Update::Theme(theme) => self.set_theme(theme),
            Update::Settings { lines, secrets } => {
                if let Some(secrets) = secrets {
                    self.opts.secrets = secrets;
                }
                self.reload_commands().await;
                self.load_model_status().await;
                if let Some(session) = self.session.clone()
                    && let Ok(mode) = session.permission_mode().await
                {
                    self.status.mode = Some(mode);
                }
                self.sync_completions();
                for line in lines {
                    let tone = if line.starts_with('⚠') {
                        Tone::Notice
                    } else {
                        Tone::Dim
                    };
                    self.say(clean_line(&line), tone);
                }
            }
        }
    }

    pub(super) fn theme_command(&mut self, arg: &str) {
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
                self.report(lines);
            }
            Ok(ThemeCommand::Select(theme)) => {
                self.set_theme(theme);
            }
            Err(e) => self.say(format!("✗ {e}"), Tone::Error),
        }
    }

    pub(super) async fn approvals_command(&mut self, arg: &str) {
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

    pub(super) async fn connected(&mut self, connected: crate::connect::Connected) {
        if !self.writable() {
            let refusal = self.refusal();
            self.say(refusal, Tone::Notice);
            return;
        }
        let Some(Backend::Local(runtime)) = self.backend.clone() else {
            return;
        };
        let keys = self.opts.shell_keys.clone();
        if let Err(e) = crate::connect::apply(&runtime, &connected, &keys).await {
            self.say(format!("✗ {}", clean_line(&e)), Tone::Error);
            return;
        }
        self.say(
            format!("connected {}", clean_line(&connected.provider)),
            Tone::Dim,
        );
        if connected.provider == crate::soup::PROVIDER {
            self.queue_job(Job::PrepareSoup(runtime.catalog().clone(), keys));
        }
        if let Some(model) = connected.model {
            if let Some(session) = self.session.clone() {
                self.say(format!("switching to {}", clean_line(&model)), Tone::Dim);
                self.queue_job(Job::Switch(session, model));
            }
            return;
        }
        if connected.provider == crate::soup::PROVIDER {
            return;
        }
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

    pub(super) fn set_plan(&mut self, plan: bool) {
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
}
