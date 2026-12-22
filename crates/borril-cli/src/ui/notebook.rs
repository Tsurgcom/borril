//! The `/notebook` command.

use super::Ui;
use crate::sanitize::clean_line;
use crate::screen::{Line, Span, Tone};
use crate::theme::{Hue, Style};
use std::io::Write;

impl<W: Write> Ui<W> {
    pub(super) async fn notebook_command(&mut self, arg: &str) {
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
                        self.report(lines);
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
                        self.report(lines);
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
                        self.editor.files_changed();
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
}
