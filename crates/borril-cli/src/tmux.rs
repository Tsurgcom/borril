//! What the interface asks of tmux itself when it runs in one of its panes.

use std::io::Write;
use std::process::{Command, Stdio};

/// Asks tmux to report keys such as Shift+Enter, which it otherwise sends as plain Enter.
pub(crate) const REPORT_KEYS: &str = "\u{1b}[>4;1m";
/// Undoes [`REPORT_KEYS`].
pub(crate) const STOP_REPORTING_KEYS: &str = "\u{1b}[>4;0m";

/// Whether this process runs in a tmux pane.
pub fn is_around() -> bool {
    std::env::var_os("TMUX").is_some_and(|socket| !socket.is_empty())
}

/// Whether tmux writes reported keys in the `csi-u` format. Its other format is one the
/// interface cannot read, so keys must not be asked for in it.
pub fn writes_csi_u() -> bool {
    Command::new("tmux")
        .args(["show-options", "-sv", "extended-keys-format"])
        .stdin(Stdio::null())
        .output()
        .is_ok_and(|shown| shown.stdout.trim_ascii() == b"csi-u")
}

/// Puts `text` in a new tmux buffer and, where tmux may, on the terminal's clipboard.
///
/// # Errors
///
/// Returns an error if tmux cannot be started.
pub fn copy(text: &str) -> std::io::Result<bool> {
    let mut tmux = Command::new("tmux")
        .args(["load-buffer", "-w", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    let written = match tmux.stdin.take() {
        Some(mut stdin) => stdin.write_all(text.as_bytes()),
        None => Ok(()),
    };
    Ok(tmux.wait()?.success() && written.is_ok())
}
