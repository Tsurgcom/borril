use crate::screen::Output;
use crossterm::event::{
    DisableBracketedPaste, EnableBracketedPaste, KeyboardEnhancementFlags,
    PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags,
};
use crossterm::execute;
use crossterm::terminal::{disable_raw_mode, enable_raw_mode};

/// Puts the terminal in raw mode until dropped, restoring it on every exit path.
pub struct RawTerminal;

/// Leaves raw mode and bracketed paste, for exit paths that skip destructors.
pub fn restore() {
    let _ = execute!(
        std::io::stdout(),
        DisableBracketedPaste,
        PopKeyboardEnhancementFlags
    );
    let _ = disable_raw_mode();
}

/// Enters raw mode again after [`restore`], such as when an external editor exits. A plain
/// terminal gets no bracketed paste or keyboard flags, since it may not understand them.
///
/// # Errors
///
/// Returns an error if the terminal cannot be switched to raw mode.
pub fn resume(plain: bool) -> std::io::Result<()> {
    enable_raw_mode()?;
    if !plain {
        execute!(std::io::stdout(), EnableBracketedPaste)?;
        let _ = execute!(
            std::io::stdout(),
            PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES)
        );
    }
    Ok(())
}

impl RawTerminal {
    /// Enters raw mode, with bracketed paste unless the terminal is `plain`, and makes a
    /// panic restore the terminal before its message is printed.
    ///
    /// # Errors
    ///
    /// Returns an error if the terminal cannot be switched to raw mode.
    pub fn enter(plain: bool) -> std::io::Result<Self> {
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            restore();
            previous(info);
        }));
        resume(plain)?;
        Ok(Self)
    }
}

impl Drop for RawTerminal {
    fn drop(&mut self) {
        restore();
    }
}

/// How to draw on a terminal whose environment says `no_color` (the value of `NO_COLOR`)
/// and `term` (the value of `TERM`).
///
/// A `dumb` terminal or a set `NO_COLOR` gets plain appended text, with no colours and no
/// cursor movement; any other terminal gets the live region redrawn in place, in colour.
pub fn output_for(no_color: Option<&str>, term: Option<&str>) -> Output {
    if no_color.is_some_and(|v| !v.is_empty()) || term == Some("dumb") {
        Output::Plain
    } else {
        Output::Rich { color: true }
    }
}

/// How to draw on this process's terminal, from `NO_COLOR` and `TERM`.
pub fn output() -> Output {
    let no_color = std::env::var("NO_COLOR").ok();
    let term = std::env::var("TERM").ok();
    output_for(no_color.as_deref(), term.as_deref())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dumb_terminals_and_no_color_get_plain_output() {
        assert_eq!(
            output_for(None, Some("xterm-256color")),
            Output::Rich { color: true }
        );
        assert_eq!(output_for(Some(""), None), Output::Rich { color: true });
        assert_eq!(output_for(Some("1"), Some("xterm")), Output::Plain);
        assert_eq!(output_for(None, Some("dumb")), Output::Plain);
    }
}
