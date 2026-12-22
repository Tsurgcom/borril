//! What is drawn around the transcript: the busy line, a waiting dialog, the menu, the input
//! box and the status bar.

use super::Ui;
use super::menu::menu_block;
use super::mode::Mode;
use crate::graphemes::width;
use crate::sanitize::{clean_line, truncate_width};
use crate::screen::{Block, Line, Live, Output, Span, Tone};
use crate::status::bar;
use crate::theme::{Hue, Style};
use borril_kernel::is_approval_kind;
use std::io::Write;
use std::time::{Duration, Instant};

pub(super) const DOT_FRAME: Duration = Duration::from_millis(600);
const DOT: [&str; 2] = ["● ", "○ "];
const DOT_COLUMNS: usize = 2;
const MIN_ACTIVITY_COLUMNS: usize = 8;

/// The line shown while a turn runs: what it does, for how long, and as many of the hints as
/// fit in `cols`.
pub(super) fn busy_line_for(
    activity: &str,
    elapsed_secs: u64,
    queued: usize,
    frame: usize,
    cols: usize,
) -> Line {
    if cols <= DOT_COLUMNS {
        return Line::blank();
    }
    let elapsed = format!(" · {}", crate::status::duration(elapsed_secs));
    let numbers = if queued > 0 {
        format!("{elapsed} · {queued} queued")
    } else {
        elapsed.clone()
    };
    let notes = [
        format!("{numbers} · esc interrupts · enter steers · alt+enter queues"),
        format!("{numbers} · esc interrupts"),
        numbers,
        elapsed,
    ]
    .into_iter()
    .find(|notes| DOT_COLUMNS + MIN_ACTIVITY_COLUMNS + width(notes) <= cols)
    .unwrap_or_default();
    let room = cols - DOT_COLUMNS - width(&notes);
    Line::styled(vec![
        Span::new(DOT[frame % DOT.len()], Style::default()),
        Span::new(
            truncate_width(&clean_line(activity), room),
            Style::default().bold(),
        ),
        Span::new(notes, Style::hue(Hue::Muted).dim()),
    ])
}

impl<W: Write> Ui<W> {
    pub(super) fn refresh(&mut self) {
        if self.session.is_some()
            && matches!(self.mode, Mode::Normal)
            && let Some(prompt) = self.pending_trust.take()
            && self.writable()
        {
            self.show_trust(prompt);
        }
        let full = self.opts.output == Output::Full;
        self.editor.set_menu_rows(self.menu_rows());
        let tail = match self.session {
            Some(_) => self.transcript.live(),
            None => Vec::new(),
        };
        let menu = self.editor.menu().filter(|_| full && self.menu_rows() > 0);
        self.note = self.note.filter(|(_, until)| Instant::now() < *until);
        let live = Live {
            tail,
            dock: self.dock(full),
            prompt: self.prompt(),
            name: crate::identity::shown_name(&self.user()),
            input: self.editor.text(),
            cursor: self.editor.cursor(),
            placeholder: self.placeholder(),
            menu: menu.map_or_else(Block::default, |menu| menu_block(&menu, self.text_cols())),
            status: (full && self.session.is_some()).then(|| self.status_line()),
            note: self.note.map(|(note, _)| note.to_string()),
            mode: self.mode_badge(),
        };
        self.screen.set_live(live);
    }

    fn text_cols(&self) -> usize {
        self.screen.cols().saturating_sub(1)
    }

    /// The approval mode drawn above the input box, on a terminal high enough for it.
    fn mode_badge(&self) -> Option<Span> {
        crate::status::mode_badge(self.status.mode, self.accept_edits_on() == Some(true))
            .filter(|_| self.session.is_some() && self.screen.has_gap())
    }

    fn dock(&self, full: bool) -> Block {
        let mut dock = Block::default();
        if self.session.is_none() {
            let loading = format!("○ loading {}…", self.opts.label);
            dock.lines.push(Line::new(loading, Tone::Dim));
        } else if self.busy() {
            dock.lines.push(self.busy_line());
        }
        let Some(view) = self.dialog_view().filter(|_| full) else {
            return dock;
        };
        let approval = matches!(
            &self.mode,
            Mode::Approve(interaction, Some(_)) if is_approval_kind(&interaction.kind)
        );
        let first = dock.lines.len();
        if approval {
            dock.focus = Some(first + view.selected_option());
            dock.lines.extend(view.option_lines(true));
        } else {
            dock.keep = Some(first);
            dock.focus = Some(first + 1 + view.selected_option());
            dock.lines.extend(view.question_lines(true));
        }
        dock
    }

    fn busy_line(&self) -> Line {
        let elapsed = self.busy_since.map_or(Duration::ZERO, |t| t.elapsed());
        busy_line_for(
            &self.activity,
            elapsed.as_secs(),
            self.order.len().saturating_sub(1),
            (elapsed.as_millis() / DOT_FRAME.as_millis()) as usize,
            self.mode_badge().map_or(self.text_cols(), |badge| {
                self.text_cols().saturating_sub(width(&badge.text) + 2)
            }),
        )
    }

    fn status_line(&self) -> Line {
        let mut status = self.status.clone();
        status.read_only = !self.writable();
        if self.screen.has_gap() {
            status.mode = None;
        }
        if self.busy() {
            status.turn_usd = Some(self.meter.turn_cost_usd);
            status.context = self.meter.context.or(status.context);
        }
        bar(&status, self.text_cols())
    }

    fn placeholder(&self) -> Option<String> {
        if !self.editor.is_empty() {
            return match self.mode {
                Mode::Normal | Mode::Recover => self.editor.placeholder(),
                _ => None,
            };
        }
        Some(match self.mode {
            Mode::Normal if !self.writable() && self.who.is_some() => "Read-only view".to_string(),
            Mode::Normal => format!("Send a message to {}", self.agent_name()),
            _ => self.prompt().trim_end_matches(['›', ' ']).to_string(),
        })
    }

    pub(super) fn menu_rows(&self) -> usize {
        self.screen.rows().saturating_sub(7).min(12)
    }

    fn agent_name(&self) -> String {
        clean_line(self.template_id.as_deref().unwrap_or(&self.opts.label))
    }
}
