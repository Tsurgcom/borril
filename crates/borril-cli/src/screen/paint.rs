//! Writes styled text in the theme's colours and the terminal's character set.

use super::line::{Line, Span};
use crate::terminfo::{Capabilities, Colors};
use crate::theme::{Style, Theme};
use crossterm::queue;
use crossterm::style::{Attribute, SetAttribute, SetBackgroundColor, SetForegroundColor};
use std::io::Write;

/// What decides how a [`Style`] looks on this terminal.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Painter {
    pub theme: Theme,
    pub caps: Capabilities,
}

impl Painter {
    pub fn line(&self, out: &mut impl Write, line: &Line) -> std::io::Result<()> {
        for (text, style) in line.pieces() {
            self.text(out, text, style)?;
        }
        Ok(())
    }

    pub fn row(&self, out: &mut impl Write, row: &[Span]) -> std::io::Result<()> {
        for span in row {
            self.text(out, &span.text, span.style)?;
        }
        Ok(())
    }

    fn text(&self, out: &mut impl Write, text: &str, style: Style) -> std::io::Result<()> {
        self.start(out, style)?;
        if text.contains(char::is_control) {
            let text = text.replace(char::is_control, "");
            out.write_all(&self.caps.charset.encode(&text))?;
        } else {
            out.write_all(&self.caps.charset.encode(text))?;
        }
        if style != Style::default() {
            queue!(out, SetAttribute(Attribute::Reset))?;
        }
        Ok(())
    }

    fn start(&self, out: &mut impl Write, style: Style) -> std::io::Result<()> {
        let Capabilities { colors, light, .. } = self.caps;
        let back = self.theme.background(style.back, colors, light);
        let faint = back.is_none() && self.theme.faint(style.hue);
        for (on, attribute) in [
            (style.inverse, Attribute::Reverse),
            (style.bold, Attribute::Bold),
            (style.dim || faint, Attribute::Dim),
            (style.italic, Attribute::Italic),
            (style.underline, Attribute::Underlined),
            (style.strike, Attribute::CrossedOut),
        ] {
            if on {
                queue!(out, SetAttribute(attribute))?;
            }
        }
        let color = match back {
            None => self.theme.ink(style.hue, colors, light),
            Some(_) if colors == Colors::Basic => None,
            Some(_) => self.theme.color_on_background(style.hue, light),
        };
        if let Some(back) = back {
            queue!(out, SetBackgroundColor(back))?;
        }
        if let Some(color) = color {
            queue!(out, SetForegroundColor(color))?;
        }
        Ok(())
    }
}
