//! Puts the terminal in the state the interface needs, and back on every way out.

use crate::sanitize::{clean_line, truncate};
use crate::screen::Output;
use crate::tmux;
use crossterm::event::{
    DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
};
use crossterm::execute;
use crossterm::terminal::{disable_raw_mode, enable_raw_mode};
use rustix::termios::{LocalModes, OptionalActions, Termios, tcgetattr, tcsetattr};
use std::io::Write;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use tokio::sync::Notify;

/// Enters the alternate screen, turns off wrapping at the right edge, so a character the
/// terminal draws wider than expected cannot spill onto the next row, and asks for key reports
/// that tell Shift+Enter from Enter. Terminals keep those reports per screen, so they are asked
/// for after entering.
pub(crate) const ENTER_FULL_SCREEN: &str = "\u{1b}[?1049h\u{1b}[?7l\u{1b}[>1u";

/// Undoes [`ENTER_FULL_SCREEN`].
pub(crate) const LEAVE_FULL_SCREEN: &str = "\u{1b}[<1u\u{1b}[?7h\u{1b}[?1049l";

type PanicHook = Box<dyn Fn(&std::panic::PanicHookInfo<'_>) + Sync + Send + 'static>;

/// Tracks whether the screen set the terminal title and is on the alternate screen, so
/// restoring the terminal resets and leaves only what was changed, and the panics of
/// background tasks, which must not write over the screen.
#[derive(Clone, Debug, Default)]
pub struct ScreenState {
    shared: Arc<Shared>,
}

#[derive(Debug, Default)]
struct Shared {
    title: AtomicBool,
    alternate: AtomicBool,
    tmux_keys: AtomicBool,
    panics: Mutex<Vec<String>>,
    panicked: Notify,
}

impl ScreenState {
    /// Makes a state with no title set and the normal screen shown.
    pub fn new() -> Self {
        Self::default()
    }

    /// Asks tmux to report keys such as Shift+Enter while the full-screen view is shown.
    pub fn ask_tmux_for_keys(&self) {
        self.shared.tmux_keys.store(true, Ordering::Relaxed);
    }

    /// What enters the full-screen view.
    pub(crate) fn enter_sequence(&self) -> String {
        let keys = self.shared.tmux_keys.load(Ordering::Relaxed);
        ENTER_FULL_SCREEN.to_string() + if keys { tmux::REPORT_KEYS } else { "" }
    }

    /// Undoes [`enter_sequence`](Self::enter_sequence).
    pub(crate) fn leave_sequence(&self) -> String {
        let keys = self.shared.tmux_keys.load(Ordering::Relaxed);
        let stop = if keys { tmux::STOP_REPORTING_KEYS } else { "" };
        stop.to_string() + LEAVE_FULL_SCREEN
    }

    pub(crate) fn set_title(&self, shown: bool) {
        self.shared.title.store(shown, Ordering::Relaxed);
    }

    pub(crate) fn set_alternate(&self, shown: bool) {
        self.shared.alternate.store(shown, Ordering::Relaxed);
    }

    pub(crate) fn is_title_set(&self) -> bool {
        self.shared.title.load(Ordering::Relaxed)
    }

    pub(crate) fn is_alternate(&self) -> bool {
        self.shared.alternate.load(Ordering::Relaxed)
    }

    fn take_title(&self) -> bool {
        self.shared.title.swap(false, Ordering::Relaxed)
    }

    fn take_alternate(&self) -> bool {
        self.shared.alternate.swap(false, Ordering::Relaxed)
    }

    fn record_panic(&self, message: String) {
        self.shared
            .panics
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(message);
        self.shared.panicked.notify_one();
    }

    fn take_panics(&self) -> Vec<String> {
        let mut panics = self
            .shared
            .panics
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        std::mem::take(&mut panics)
    }

    /// Waits for background tasks to panic and returns their messages.
    pub(crate) async fn background_panics(&self) -> Vec<String> {
        self.shared.panicked.notified().await;
        self.take_panics()
    }
}

struct HookGuard {
    previous: Arc<Mutex<Option<PanicHook>>>,
}

impl HookGuard {
    /// Restores the terminal when the thread that calls this panics, before the message is
    /// printed. A panic of any other thread ends one task and not the interface, so it is
    /// recorded in `state` instead of written over the screen.
    fn install(state: ScreenState, restore: impl Fn() + Send + Sync + 'static) -> Self {
        let interface = std::thread::current().id();
        let previous = Arc::new(Mutex::new(Some(std::panic::take_hook())));
        let hook_previous = Arc::clone(&previous);
        std::panic::set_hook(Box::new(move |info| {
            if std::thread::current().id() != interface {
                state.record_panic(info.to_string());
                return;
            }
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
    state: ScreenState,
    hooks: HookGuard,
}

/// Leaves raw mode, the alternate screen, mouse capture and bracketed paste, for exit paths
/// that skip destructors.
///
/// Resets the title if it was set, ends any synchronized update, resets text attributes and
/// shows the cursor, then turns off mouse capture, leaves the full-screen view if the screen
/// is on it, and turns off paste and raw mode. Plain output only turns off bracketed paste, so
/// it gets no colours, cursor movement or title changes.
pub fn restore(output: Output, state: &ScreenState) {
    let mut stdout = std::io::stdout();
    restore_escapes(
        &mut stdout,
        output,
        state.take_title(),
        state.take_alternate().then(|| state.leave_sequence()),
    );
    let _ = disable_raw_mode();
}

/// How the terminal was set before another process of this program drew on it.
pub struct Untouched(Termios);

impl Untouched {
    /// Reads how the terminal on stdin is set, or returns `None` when stdin is not one.
    pub fn now() -> Option<Self> {
        tcgetattr(std::io::stdin()).ok().map(Self)
    }

    /// Puts the terminal back when that process ended without doing so, as a killed one does.
    pub fn restore(&self) {
        let line_mode = |settings: &Termios| settings.local_modes.contains(LocalModes::ICANON);
        let Ok(left) = tcgetattr(std::io::stdin()) else {
            return;
        };
        if line_mode(&left) || !line_mode(&self.0) {
            return;
        }
        let _ = tcsetattr(std::io::stdin(), OptionalActions::Now, &self.0);
        let state = ScreenState::new();
        if tmux::is_around() && tmux::writes_csi_u() {
            state.ask_tmux_for_keys();
        }
        let leave = Some(state.leave_sequence());
        restore_escapes(&mut std::io::stdout(), output(), true, leave);
    }
}

/// Enters raw mode again after [`restore`], such as when an external editor exits.
///
/// Bracketed paste is enabled for plain output too, so a pasted block arrives as one paste
/// instead of keys that could answer a prompt line by line. Full output also captures the
/// mouse, so the wheel scrolls the transcript and a drag selects it; holding Shift, or Option
/// on macOS, still selects with the terminal's own selection. Plain output writes no other
/// escape sequences.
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
    execute!(&mut *out, EnableMouseCapture)
}

fn restore_escapes<W: Write>(
    out: &mut W,
    output: Output,
    title_shown: bool,
    leave: Option<String>,
) {
    if output == Output::Plain {
        let _ = execute!(&mut *out, DisableBracketedPaste);
        return;
    }
    if title_shown {
        let _ = out.write_all(title_reset_sequence().as_bytes());
    }
    let _ = out.write_all(b"\x1b[?2026l\x1b[0m\x1b[?25h");
    let _ = out.flush();
    let _ = execute!(&mut *out, DisableMouseCapture);
    if let Some(leave) = leave {
        let _ = out.write_all(leave.as_bytes());
    }
    let _ = execute!(&mut *out, DisableBracketedPaste);
}

impl RawTerminal {
    /// Enters raw mode with bracketed paste for both outputs and mouse capture for full output.
    ///
    /// A panic on this thread restores the terminal before its message is printed. One on
    /// another thread is kept for the interface to show, or printed when the terminal is
    /// restored.
    ///
    /// # Errors
    ///
    /// Returns an error if the terminal cannot be switched to raw mode.
    pub fn enter(output: Output) -> std::io::Result<Self> {
        let state = ScreenState::new();
        let hook_state = state.clone();
        let hooks = HookGuard::install(state.clone(), move || restore(output, &hook_state));
        let guard = Self {
            output,
            state,
            hooks,
        };
        resume(output)?;
        Ok(guard)
    }

    /// Returns the screen state this guard restores on exit, shared with the screen that sets
    /// the title and enters the alternate screen.
    pub fn screen_state(&self) -> ScreenState {
        self.state.clone()
    }
}

impl Drop for RawTerminal {
    fn drop(&mut self) {
        restore(self.output, &self.state);
        self.hooks.restore();
        for message in self.state.take_panics() {
            eprintln!("{message}");
        }
    }
}

/// How to draw on a terminal whose environment says `no_color` (the value of `NO_COLOR`)
/// and `term` (the value of `TERM`).
///
/// A `dumb` terminal or a set `NO_COLOR` gets plain appended text, with no colours and no
/// cursor movement; any other terminal gets the full-screen view, in colour.
/// Both keep bracketed paste enabled so a pasted block is never taken for typed keys.
pub fn output_for(no_color: Option<&str>, term: Option<&str>) -> Output {
    if no_color.is_some_and(|v| !v.is_empty()) || term == Some("dumb") {
        Output::Plain
    } else {
        Output::Full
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
        assert_eq!(output_for(None, Some("xterm-256color")), Output::Full);
        assert_eq!(output_for(Some(""), None), Output::Full);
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
        let leave = || Some(ScreenState::new().leave_sequence());
        restore_escapes(&mut restore_buf, Output::Plain, true, leave());
        let restore_text = String::from_utf8(restore_buf).unwrap();
        assert!(restore_text.contains("\x1b[?2004l"), "{restore_text:?}");
        assert!(!restore_text.contains("\x1b]0;"), "{restore_text:?}");
        assert!(!restore_text.contains("\x1b[?2026l"), "{restore_text:?}");
        assert!(!restore_text.contains("\x1b[?1000l"), "{restore_text:?}");
        assert!(!restore_text.contains("\x1b[<1u"), "{restore_text:?}");
        assert!(!restore_text.contains("\x1b[?1049l"), "{restore_text:?}");
    }

    #[test]
    fn full_output_enables_and_restores_terminal_modes_in_order() {
        let mut setup = Vec::new();
        enable_escapes(&mut setup, Output::Full).unwrap();
        let setup = String::from_utf8(setup).unwrap();
        assert!(setup.contains("\x1b[?1000h"), "{setup:?}");
        assert!(setup.contains("\x1b[?2004h"), "{setup:?}");
        assert!(!setup.contains("\x1b[>1u"), "{setup:?}");

        let mut normal = Vec::new();
        restore_escapes(&mut normal, Output::Full, false, None);
        let normal = String::from_utf8(normal).unwrap();
        assert!(!normal.contains("\x1b]0;"), "{normal:?}");
        assert!(!normal.contains("\x1b[?1049l"), "{normal:?}");
        assert!(!normal.contains("\x1b[<1u"), "{normal:?}");

        let mut full = Vec::new();
        let leave = Some(ScreenState::new().leave_sequence());
        restore_escapes(&mut full, Output::Full, true, leave);
        let full = String::from_utf8(full).unwrap();
        let title = full.find(title_reset_sequence()).unwrap();
        let sync = full.find("\x1b[?2026l\x1b[0m\x1b[?25h").unwrap();
        let mouse = full.find("\x1b[?1000l").unwrap();
        let view = full.find(LEAVE_FULL_SCREEN).unwrap();
        let paste = full.find("\x1b[?2004l").unwrap();
        assert!(
            title < sync && sync < mouse && mouse < view && view < paste,
            "{full:?}"
        );
    }

    #[test]
    fn keyboard_reports_are_asked_for_on_the_screen_that_uses_them() {
        let at = |text: &str, part: &str| text.find(part).unwrap();
        assert!(at(ENTER_FULL_SCREEN, "\x1b[?1049h") < at(ENTER_FULL_SCREEN, "\x1b[>1u"));
        assert!(at(LEAVE_FULL_SCREEN, "\x1b[<1u") < at(LEAVE_FULL_SCREEN, "\x1b[?1049l"));
        let state = ScreenState::new();
        assert_eq!(state.enter_sequence(), ENTER_FULL_SCREEN);
        assert_eq!(state.leave_sequence(), LEAVE_FULL_SCREEN);
        state.ask_tmux_for_keys();
        assert!(state.enter_sequence().ends_with("\x1b[>4;1m"));
        assert!(state.leave_sequence().starts_with("\x1b[>4;0m"));
    }

    #[test]
    fn screen_state_is_taken_once() {
        let state = ScreenState::new();
        assert!(!state.take_title() && !state.take_alternate());
        state.set_title(true);
        state.set_alternate(true);
        assert!(state.is_title_set() && state.is_alternate());
        assert!(state.take_title() && state.take_alternate());
        assert!(!state.take_title() && !state.take_alternate());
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
        let state = ScreenState::new();
        let guard = HookGuard::install(state.clone(), move || {
            restore_calls.lock().unwrap().push("restore");
        });
        let _ = std::thread::spawn(|| panic!("a background task")).join();
        assert_eq!(*calls.lock().unwrap(), Vec::<&str>::new());
        let recorded = state.take_panics();
        assert!(
            recorded.iter().any(|m| m.contains("a background task")),
            "{recorded:?}"
        );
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
