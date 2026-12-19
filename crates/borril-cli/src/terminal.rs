use crate::sanitize::{clean_line, truncate};
use crate::screen::Output;
use crossterm::event::{
    DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
    KeyboardEnhancementFlags, PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags,
};
use crossterm::execute;
use crossterm::terminal::{disable_raw_mode, enable_raw_mode};
use std::io::Write;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

type PanicHook = Box<dyn Fn(&std::panic::PanicHookInfo<'_>) + Sync + Send + 'static>;

/// Tracks whether the terminal title was set, so restoring resets it only when it was.
#[derive(Clone, Debug)]
pub struct TitleState(Arc<AtomicBool>);

impl Default for TitleState {
    fn default() -> Self {
        Self(Arc::new(AtomicBool::new(false)))
    }
}

impl TitleState {
    /// Makes a title state with no title set.
    pub fn new() -> Self {
        Self::default()
    }

    pub(crate) fn set(&self, shown: bool) {
        self.0.store(shown, Ordering::Relaxed);
    }

    #[cfg(test)]
    pub(crate) fn is_set(&self) -> bool {
        self.0.load(Ordering::Relaxed)
    }

    pub(crate) fn take(&self) -> bool {
        self.0.swap(false, Ordering::Relaxed)
    }
}

struct HookGuard {
    previous: Arc<Mutex<Option<PanicHook>>>,
}

impl HookGuard {
    fn install(restore: impl Fn() + Send + Sync + 'static) -> Self {
        let previous = Arc::new(Mutex::new(Some(std::panic::take_hook())));
        let hook_previous = Arc::clone(&previous);
        std::panic::set_hook(Box::new(move |info| {
            restore();
            let guard = match hook_previous.lock() {
                Ok(guard) => guard,
                Err(poisoned) => poisoned.into_inner(),
            };
            if let Some(previous) = guard.as_ref() {
                previous(info);
            }
        }));
        Self { previous }
    }

    fn restore(&self) {
        let previous = {
            let mut guard = match self.previous.lock() {
                Ok(guard) => guard,
                Err(poisoned) => poisoned.into_inner(),
            };
            guard.take()
        };
        if let Some(previous) = previous {
            let _ = std::panic::take_hook();
            std::panic::set_hook(previous);
        }
    }
}

impl Drop for HookGuard {
    fn drop(&mut self) {
        self.restore();
    }
}

/// Puts the terminal in raw mode until dropped, restoring it on every exit path.
pub struct RawTerminal {
    output: Output,
    title: TitleState,
    hooks: HookGuard,
}

/// Leaves raw mode, mouse capture and bracketed paste, for exit paths that skip destructors.
///
/// Ends any synchronized update, resets text attributes and resets the title if it was set
/// before turning off mouse capture, paste, keyboard enhancement and raw mode. Plain output
/// only turns off bracketed paste, so it gets no colours, cursor movement or title changes.
pub fn restore(output: Output, title: &TitleState) {
    let mut stdout = std::io::stdout();
    restore_escapes(&mut stdout, output, title.take());
    let _ = disable_raw_mode();
}

/// Enters raw mode again after [`restore`], such as when an external editor exits.
///
/// Bracketed paste is enabled for plain output too, so a pasted block arrives as one paste
/// instead of keys that could answer a prompt line by line. Rich output also enables keyboard
/// enhancement flags, while mouse capture is turned on only while a menu needs it; plain output
/// writes no other escape sequences.
///
/// # Errors
///
/// Returns an error if the terminal cannot be switched to raw mode or the terminal modes
/// cannot be enabled. On such an error raw mode is turned off again.
pub fn resume(output: Output) -> std::io::Result<()> {
    enable_raw_mode()?;
    let mut stdout = std::io::stdout();
    if let Err(err) = enable_escapes(&mut stdout, output) {
        let _ = execute!(&mut stdout, DisableBracketedPaste);
        let _ = disable_raw_mode();
        return Err(err);
    }
    Ok(())
}

fn enable_escapes<W: Write>(out: &mut W, output: Output) -> std::io::Result<()> {
    execute!(&mut *out, EnableBracketedPaste)?;
    if output == Output::Plain {
        return Ok(());
    }
    let _ = execute!(
        &mut *out,
        PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES)
    );
    Ok(())
}

pub(crate) fn write_mouse_capture<W: Write>(
    out: &mut W,
    output: Output,
    enabled: bool,
) -> std::io::Result<()> {
    if output == Output::Plain {
        return Ok(());
    }
    if enabled {
        execute!(&mut *out, EnableMouseCapture)
    } else {
        execute!(&mut *out, DisableMouseCapture)
    }
}

fn restore_escapes<W: Write>(out: &mut W, output: Output, title_shown: bool) {
    if output == Output::Plain {
        let _ = execute!(&mut *out, DisableBracketedPaste);
        return;
    }
    if title_shown {
        let _ = out.write_all(title_reset_sequence().as_bytes());
    }
    let _ = out.write_all(b"\x1b[?2026l\x1b[0m");
    let _ = out.flush();
    let _ = execute!(
        &mut *out,
        DisableMouseCapture,
        DisableBracketedPaste,
        PopKeyboardEnhancementFlags
    );
}

impl RawTerminal {
    /// Enters raw mode with bracketed paste for both outputs and keyboard enhancement for rich
    /// output, and makes a panic restore the terminal before its message is printed.
    ///
    /// # Errors
    ///
    /// Returns an error if the terminal cannot be switched to raw mode.
    pub fn enter(output: Output) -> std::io::Result<Self> {
        let title = TitleState::new();
        let hook_title = title.clone();
        let hooks = HookGuard::install(move || restore(output, &hook_title));
        let guard = Self {
            output,
            title,
            hooks,
        };
        resume(output)?;
        Ok(guard)
    }

    /// Returns the title state this guard restores on exit, shared with the screen that sets
    /// the title.
    pub fn title_state(&self) -> TitleState {
        self.title.clone()
    }
}

impl Drop for RawTerminal {
    fn drop(&mut self) {
        restore(self.output, &self.title);
        self.hooks.restore();
    }
}

/// How to draw on a terminal whose environment says `no_color` (the value of `NO_COLOR`)
/// and `term` (the value of `TERM`).
///
/// A `dumb` terminal or a set `NO_COLOR` gets plain appended text, with no colours and no
/// cursor movement; any other terminal gets the live region redrawn in place, in colour.
/// Both keep bracketed paste enabled so a pasted block is never taken for typed keys.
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

/// Builds an OSC 2 sequence that sets the terminal window title to `label` and, when present,
/// `activity`, joined by ` · `.
///
/// Both parts are cleaned with [`clean_line`] so escape sequences, control characters and
/// bidirectional overrides never reach the terminal. Empty parts are dropped, the title is
/// shortened to at most 120 characters, and an empty result falls back to `borril`.
pub fn title_sequence(label: &str, activity: Option<&str>) -> String {
    let normalize = |text: &str| {
        clean_line(text)
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
    };
    let label = normalize(label);
    let label = label.trim();
    let activity = activity.map(normalize);
    let activity = activity.as_deref().map(str::trim).unwrap_or("");
    let mut title = String::new();
    if !label.is_empty() {
        title.push_str(label);
    }
    if !activity.is_empty() {
        if !title.is_empty() {
            title.push_str(" · ");
        }
        title.push_str(activity);
    }
    let title = if title.is_empty() {
        "borril".to_string()
    } else {
        title
    };
    let title = truncate(&title, 120);
    format!("\u{1b}]2;{title}\u{7}")
}

/// Returns the sequence that resets the terminal window title to the terminal's default.
pub fn title_reset_sequence() -> &'static str {
    "\u{1b}]0;\u{7}"
}

/// Returns the terminal's `(columns, rows)`, or `default` when the size cannot be read or is
/// zero.
pub fn terminal_size_or(default: (usize, usize)) -> (usize, usize) {
    match crossterm::terminal::size() {
        Ok((cols, rows)) if cols > 0 && rows > 0 => (usize::from(cols), usize::from(rows)),
        _ => default,
    }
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

    #[test]
    fn plain_output_enables_only_bracketed_paste() {
        let mut setup = Vec::new();
        enable_escapes(&mut setup, Output::Plain).unwrap();
        let setup = String::from_utf8(setup).unwrap();
        assert!(setup.contains("\x1b[?2004h"), "{setup:?}");
        assert!(!setup.contains("\x1b[?1000h"), "{setup:?}");
        assert!(!setup.contains("\x1b[>1u"), "{setup:?}");
        let mut restore_buf = Vec::new();
        restore_escapes(&mut restore_buf, Output::Plain, true);
        let restore_text = String::from_utf8(restore_buf).unwrap();
        assert!(restore_text.contains("\x1b[?2004l"), "{restore_text:?}");
        assert!(!restore_text.contains("\x1b]0;"), "{restore_text:?}");
        assert!(!restore_text.contains("\x1b[?2026l"), "{restore_text:?}");
        assert!(!restore_text.contains("\x1b[?1000l"), "{restore_text:?}");
        assert!(!restore_text.contains("\x1b[<1u"), "{restore_text:?}");
    }

    #[test]
    fn rich_output_enables_and_restores_terminal_modes_in_order() {
        let mut setup = Vec::new();
        enable_escapes(&mut setup, Output::Rich { color: true }).unwrap();
        let setup = String::from_utf8(setup).unwrap();
        assert!(!setup.contains("\x1b[?1000h"), "{setup:?}");
        assert!(setup.contains("\x1b[?2004h"), "{setup:?}");
        assert!(setup.contains("\x1b[>1u"), "{setup:?}");

        let mut without_title = Vec::new();
        restore_escapes(&mut without_title, Output::Rich { color: true }, false);
        let without_title = String::from_utf8(without_title).unwrap();
        assert!(!without_title.contains("\x1b]0;"), "{without_title:?}");

        let mut with_title = Vec::new();
        restore_escapes(&mut with_title, Output::Rich { color: true }, true);
        let with_title = String::from_utf8(with_title).unwrap();
        let title = with_title.find(title_reset_sequence()).unwrap();
        let sync = with_title.find("\x1b[?2026l\x1b[0m").unwrap();
        let mouse = with_title.find("\x1b[?1000l").unwrap();
        let paste = with_title.find("\x1b[?2004l").unwrap();
        let keyboard = with_title.find("\x1b[<1u").unwrap();
        assert!(
            title < sync && sync < mouse && mouse < paste && paste < keyboard,
            "{with_title:?}"
        );
    }

    #[test]
    fn mouse_capture_is_toggled_only_for_rich_output() {
        let mut plain = Vec::new();
        write_mouse_capture(&mut plain, Output::Plain, true).unwrap();
        write_mouse_capture(&mut plain, Output::Plain, false).unwrap();
        assert!(plain.is_empty());

        let mut rich = Vec::new();
        write_mouse_capture(&mut rich, Output::Rich { color: true }, true).unwrap();
        write_mouse_capture(&mut rich, Output::Rich { color: true }, false).unwrap();
        let rich = String::from_utf8(rich).unwrap();
        let enable = rich.find("\x1b[?1000h").unwrap();
        let disable = rich.find("\x1b[?1000l").unwrap();
        assert!(enable < disable, "{rich:?}");
        assert_eq!(rich.matches("\x1b[?1000h").count(), 1);
        assert_eq!(rich.matches("\x1b[?1000l").count(), 1);
    }

    #[test]
    fn title_state_is_taken_once() {
        let state = TitleState::new();
        assert!(!state.take());
        state.set(true);
        assert!(state.take());
        assert!(!state.take());
    }

    #[test]
    fn panic_hook_guard_runs_restore_and_restores_previous_hook() {
        let original = std::panic::take_hook();
        let calls = Arc::new(Mutex::new(Vec::new()));
        let previous_calls = Arc::clone(&calls);
        std::panic::set_hook(Box::new(move |_| {
            previous_calls.lock().unwrap().push("previous");
        }));
        let restore_calls = Arc::clone(&calls);
        let guard = HookGuard::install(move || {
            restore_calls.lock().unwrap().push("restore");
        });
        let _ = std::panic::catch_unwind(|| {
            std::panic::panic_any("probe");
        });
        assert_eq!(*calls.lock().unwrap(), vec!["restore", "previous"]);
        drop(guard);
        calls.lock().unwrap().clear();
        let _ = std::panic::catch_unwind(|| {
            std::panic::panic_any("probe");
        });
        assert_eq!(*calls.lock().unwrap(), vec!["previous"]);
        let _ = std::panic::take_hook();
        std::panic::set_hook(original);
    }

    #[test]
    fn title_strips_escapes_controls_and_bidi() {
        assert_eq!(
            title_sequence("\u{1b}[31mred\u{1b}[0m\u{202e}\u{7}", None),
            "\u{1b}]2;red\u{7}"
        );
        assert_eq!(
            title_sequence("a\rb\u{0}c\u{202a}", Some("\u{1b}]0;hack\u{7}")),
            "\u{1b}]2;abc\u{7}"
        );
        assert_eq!(
            title_sequence("line\none", Some("tab\there")),
            "\u{1b}]2;line one · tab here\u{7}"
        );
    }

    #[test]
    fn title_falls_back_when_parts_are_empty() {
        assert_eq!(title_sequence("", None), "\u{1b}]2;borril\u{7}");
        assert_eq!(title_sequence("   ", Some("")), "\u{1b}]2;borril\u{7}");
        assert_eq!(
            title_sequence("\u{1b}]0;only\u{7}", Some("\u{9b}2J")),
            "\u{1b}]2;borril\u{7}"
        );
    }

    #[test]
    fn title_joins_label_and_activity() {
        assert_eq!(
            title_sequence("borril", Some("working")),
            "\u{1b}]2;borril · working\u{7}"
        );
        assert_eq!(title_sequence("borril", Some("  ")), "\u{1b}]2;borril\u{7}");
        assert_eq!(
            title_sequence(" ", Some("working")),
            "\u{1b}]2;working\u{7}"
        );
    }

    #[test]
    fn title_truncates_to_120_characters() {
        let long = "x".repeat(200);
        let seq = title_sequence(&long, None);
        assert!(seq.starts_with("\u{1b}]2;"));
        assert!(seq.ends_with('\u{7}'));
        let title = &seq["\u{1b}]2;".len()..seq.len() - 1];
        assert_eq!(title.chars().count(), 120);
        assert!(title.ends_with('…'));

        let joined = title_sequence(&"y".repeat(80), Some(&"z".repeat(80)));
        let title = &joined["\u{1b}]2;".len()..joined.len() - 1];
        assert_eq!(title.chars().count(), 120);
        assert!(title.contains(" · "));
    }

    #[test]
    fn title_reset_sequence_resets_the_title() {
        assert_eq!(title_reset_sequence(), "\u{1b}]0;\u{7}");
    }
}
