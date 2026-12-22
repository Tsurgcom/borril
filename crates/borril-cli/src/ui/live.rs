//! What is drawn around the transcript: the busy line, a waiting dialog, the menu, the input
//! box and the status bar.

use super::Ui;
use super::menu::menu_lines;
use super::mode::Mode;
use crate::sanitize::{clean_line, truncate_width};
use crate::screen::{Line, Live, Output, Span, Tone};
use crate::status::bar;
use crate::theme::{Hue, Style};
use borril_kernel::is_approval_kind;
use std::io::Write;
use std::time::Duration;
use unicode_width::UnicodeWidthStr;

pub(super) const DOT_FRAME: Duration = Duration::from_millis(600);
const DOT: [&str; 2] = ["●", "○"];

pub(super) fn busy_line_for(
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

impl<W: Write> Ui<W> {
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

    pub(super) fn refresh(&mut self) {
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

    pub(super) fn menu_rows(&self) -> usize {
        self.screen.rows().saturating_sub(7).min(12)
    }

    fn agent_name(&self) -> String {
        clean_line(self.template_id.as_deref().unwrap_or(&self.opts.label))
    }
}
