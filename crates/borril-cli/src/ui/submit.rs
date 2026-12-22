//! What Enter and the other editor actions do: send a message, run a command, steer or
//! interrupt the running turn, or answer the question that waits.

use super::Ui;
use super::approval::{ApprovalWord, approval_word};
use super::commands::command_spec;
use super::jobs::Job;
use super::mode::Mode;
use super::reports::restore_answer;
use super::run::Errand;
use crate::editor::Action;
use crate::link::Link;
use crate::mention::{self, Mentions};
use crate::sanitize::clean_line;
use crate::screen::Tone;
use borril_kernel::ASK_USER_KIND;
use borril_runtime::CommandKind;
use serde_json::json;
use std::io::Write;
use std::time::{Duration, Instant};

const CONTINUE_MESSAGE: &str = "Your previous turn stopped during a tool call and did not \
finish. The tool may or may not have run: check its effects before you run it again, then \
continue the task.";

impl<W: Write> Ui<W> {
    fn echo(&mut self, text: &str, names: &[String]) {
        let lines = self.transcript.user(text, names, None);
        self.print(lines);
    }

    /// Finds what `line` mentions: files after `@` and notebook documents after `%`.
    async fn mentions(&mut self, session: &Link, line: &str) -> Mentions {
        let cwd = std::env::current_dir().unwrap_or_default();
        let mut found = mention::collect(line, &cwd, &self.opts.secrets);
        let named = mention::notes_named(line);
        if !named.is_empty()
            && let Ok(entries) = session.notebook_list(None).await
        {
            let paths: Vec<String> = entries.into_iter().map(|entry| entry.path).collect();
            for name in named {
                let Some(path) = mention::note_path(&name, &paths) else {
                    if name.contains('/') || name.contains('.') {
                        found
                            .problems
                            .push(format!("%{name} names no notebook document"));
                    }
                    continue;
                };
                match session.notebook_get(path).await {
                    Ok(Some(doc)) => found.attach_note(path, &doc.content),
                    Ok(None) => {}
                    Err(e) => found.problems.push(format!("%/{path} can't be read: {e}")),
                }
            }
        }
        for problem in &found.problems {
            self.say(format!("⚠ {problem}"), Tone::Notice);
        }
        found
    }

    fn remember_input(&self, line: &str) {
        if let Some(path) = &self.history_path {
            let _ = match &self.history_user {
                Some(user) => crate::input_history::append_for(path, user, line),
                None => crate::input_history::append(path, line),
            };
        }
    }

    pub(super) async fn submit(&mut self, mut line: String, queue: bool) {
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
                         per user; /clear starts it afresh"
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
                    let mentions = self.mentions(&session, &rest).await;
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
        let mentions = self.mentions(&session, &line).await;
        let attaching = !mentions.attachments.is_empty();
        if self.busy() && !queue && !attaching {
            match session.steer(line.clone()).await {
                Ok(true) => {
                    let lines = self.transcript.steer(&line, None);
                    self.print(lines);
                }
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

    pub(super) async fn on_action(&mut self, action: Action) {
        match action {
            Action::None => {}
            Action::ExternalEditor => self.errand = Some(Errand::Editor),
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
                if !self.editor.is_empty() {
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
}
