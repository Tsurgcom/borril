//! What the program that runs the interface gives it: the agent, the host link and the
//! display settings.

use crate::identity::Who;
use crate::link::Backend;
use crate::mention;
use crate::screen::Output;
use crate::theme::Theme;
use borril_kernel::PermissionMode;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

/// The agent the interface talks to, once its host has registered it.
#[derive(Clone)]
pub struct Ready {
    /// The process that runs the agent: this one, or the one this terminal attached to.
    pub backend: Backend,
    /// Counts the terminals attached to this process, when it runs the agent.
    pub clients: borrild::attach::AttachedClients,
    /// Template of the agent.
    pub template_id: String,
    /// The user whose agent to open, and whether it may be written to.
    pub who: Who,
    /// Where the agent is stored, as shown in the header.
    pub db: String,
}

const LAST_OUTPUT_WAIT: std::time::Duration = std::time::Duration::from_secs(2);

/// What the interface learns from the process that hosts the agent.
pub struct HostLink {
    /// Resolves once the agent is registered, or with the reason it could not be.
    pub ready: oneshot::Receiver<Result<Ready, String>>,
    /// Lines the host printed, shown dimmed above the prompt.
    pub output: mpsc::UnboundedReceiver<String>,
    /// Settings that changed while the interface is open.
    pub updates: mpsc::UnboundedReceiver<Update>,
    /// Cancelled when the host is gone and tools can no longer run.
    pub closed: CancellationToken,
}

/// A change of settings while the interface is open.
#[derive(Clone, Debug)]
pub enum Update {
    /// The agent's settings were read again.
    Settings {
        /// What to tell the person; a line that starts with `⚠` stands out.
        lines: Vec<String>,
        /// The secret files from now on, for a coding agent.
        secrets: Option<mention::SecretFiles>,
    },
    /// The configured theme changed.
    Theme(Theme),
}

impl HostLink {
    /// What the host still prints after a failed start, until it closes its output.
    ///
    /// The reason for the failure is often among these lines, and they can arrive after the
    /// failure itself. A host that keeps its output open is waited for at most two seconds.
    pub async fn last_output(&mut self) -> Vec<String> {
        let mut lines = Vec::new();
        let _ = tokio::time::timeout(LAST_OUTPUT_WAIT, async {
            while let Some(line) = self.output.recv().await {
                lines.push(line);
            }
        })
        .await;
        lines
    }

    /// A link to an agent that is registered already and needs no host process.
    pub fn ready(ready: Ready) -> Self {
        let (tx, rx) = oneshot::channel();
        let _ = tx.send(Ok(ready));
        let (_out_tx, output) = mpsc::unbounded_channel();
        Self {
            ready: rx,
            output,
            updates: mpsc::unbounded_channel().1,
            closed: CancellationToken::new(),
        }
    }
}

/// Display settings of the interface.
#[derive(Clone, Debug)]
pub struct UiOptions {
    /// Show the model's reasoning as it streams.
    pub reasoning: bool,
    /// Show tool calls and their results.
    pub tools: bool,
    /// How to write to the terminal: redrawn in place, or appended as plain text.
    pub output: Output,
    /// The colours.
    pub theme: Theme,
    /// What the interface is attached to, for the banner, such as `agent.py`.
    pub label: String,
    /// Lines the banner shows under the header when this terminal runs the agent, such as
    /// whether commands are sandboxed. An attached terminal says the owner decides instead.
    pub notices: Vec<String>,
    /// Shows the conversation's permission mode in the banner, as it is stored, so a plan
    /// mode set earlier shows too; the name given is used when the mode is the one paired with
    /// it and this terminal runs the agent, such as `accept-edits` for `ask`.
    pub mode_name: Option<(PermissionMode, String)>,
    /// A question to ask once the agent is ready, when this terminal runs it.
    pub trust: Option<TrustPrompt>,
    /// The project the coding tools resolve paths in, when the agent is the coding agent:
    /// approvals of file edits then show their target against it and the lines they replace.
    pub project_root: Option<PathBuf>,
    /// Switches the rules that let edits inside the project run in `ask` mode, when this
    /// terminal runs a coding agent started in `accept-edits`: `/approvals` then offers
    /// `accept-edits` and drops the rules for any other choice.
    pub accept_edits: Option<AcceptEdits>,
    /// The files an `@` mention masks or refuses as secret.
    pub secrets: mention::SecretFiles,
    /// Marks when the terminal is handed to `/connect` or an external editor.
    pub hand_off: HandOff,
    /// Called once the agent is ready.
    pub opened: Opened,
    /// The unsent message, for the interface that follows when the agent's owner goes away.
    pub draft: Draft,
    /// What the terminal can draw: its character set, colour depth and background.
    pub capabilities: crate::terminfo::Capabilities,
    /// Whether the terminal is a tmux pane. tmux ignores the clipboard sequence programs
    /// write unless its `set-clipboard` is `on`, so copied text goes through `tmux` itself.
    pub tmux: bool,
    /// The provider keys of the shell, which `/connect` hands to provider-soup alone.
    pub shell_keys: crate::shell_keys::ShellKeys,
}

type OnReady = dyn Fn(&Ready) -> bool + Send + Sync;

/// What to do with the agent once it is ready, beside showing it.
#[derive(Clone, Default)]
pub struct Opened(Option<Arc<OnReady>>);

impl Opened {
    /// Calls `then` when the agent is ready. It returns whether this process can go on
    /// running the agent without the terminal.
    pub fn new(then: impl Fn(&Ready) -> bool + Send + Sync + 'static) -> Self {
        Self(Some(Arc::new(then)))
    }

    pub(super) fn call(&self, ready: &Ready) -> bool {
        self.0.as_ref().is_some_and(|then| then(ready))
    }
}

impl std::fmt::Debug for Opened {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("Opened").field(&self.0.is_some()).finish()
    }
}

/// An unsent message on its way from one interface to the next in the same terminal.
#[derive(Clone, Debug, Default)]
pub struct Draft(Arc<Mutex<String>>);

impl Draft {
    pub(super) fn keep(&self, text: String) {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = text;
    }

    pub(super) fn take(&self) -> String {
        std::mem::take(&mut *self.0.lock().unwrap_or_else(PoisonError::into_inner))
    }
}

const HAND_OFF_GRACE_MS: u64 = 1_000;

/// Says when the interface has handed the terminal to a prompt or an external editor, so a
/// Ctrl-C typed there cancels that instead of ending the session.
#[derive(Clone, Debug, Default)]
pub struct HandOff {
    active: Arc<AtomicBool>,
    ended_ms: Arc<AtomicU64>,
}

impl HandOff {
    /// Creates a marker with nothing handed off.
    pub fn new() -> Self {
        Self::default()
    }

    pub(super) fn begin(&self) {
        self.active.store(true, Ordering::SeqCst);
    }

    pub(super) fn end(&self) {
        self.ended_ms
            .store(borril_runtime::time::now_epoch_ms(), Ordering::SeqCst);
        self.active.store(false, Ordering::SeqCst);
    }

    /// Whether an interrupt arriving now belongs to what holds the terminal, or to one that
    /// just gave it back, rather than to the session.
    pub fn owns_interrupt(&self) -> bool {
        self.active.load(Ordering::SeqCst)
            || borril_runtime::time::now_epoch_ms()
                .saturating_sub(self.ended_ms.load(Ordering::SeqCst))
                < HAND_OFF_GRACE_MS
    }
}

/// Turns the `accept-edits` rules of the coding agent this terminal runs on or off.
#[derive(Clone)]
pub struct AcceptEdits {
    on: Arc<AtomicBool>,
    apply: Arc<dyn Fn(bool) + Send + Sync>,
}

impl AcceptEdits {
    /// Creates a switch whose state is `on` and that installs the rules through `apply`.
    pub fn new(on: Arc<AtomicBool>, apply: impl Fn(bool) + Send + Sync + 'static) -> Self {
        Self {
            on,
            apply: Arc::new(apply),
        }
    }

    /// Whether edits inside the project run without asking.
    pub fn is_on(&self) -> bool {
        self.on.load(Ordering::SeqCst)
    }

    /// Turns the rules on or off.
    pub fn set(&self, on: bool) {
        self.on.store(on, Ordering::SeqCst);
        (self.apply)(on);
    }
}

impl std::fmt::Debug for AcceptEdits {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AcceptEdits")
            .field("on", &self.is_on())
            .finish_non_exhaustive()
    }
}

/// Asks whether to trust something the project brought, such as its hooks, through the
/// dialog every other question uses.
#[derive(Clone)]
pub struct TrustPrompt {
    /// What is asked: a title, the commands in the body and one question.
    pub dialog: borril_kernel::Dialog,
    /// The option that trusts.
    pub confirm_option: String,
    /// Set once the user trusts it; the prompt is not shown while it is set.
    pub trusted: Arc<std::sync::atomic::AtomicBool>,
    /// Records the answer, `true` to trust, or returns why it couldn't.
    pub on_answer: Arc<dyn Fn(bool) -> Result<(), String> + Send + Sync>,
}

impl std::fmt::Debug for TrustPrompt {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TrustPrompt")
            .field("dialog", &self.dialog)
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn link() -> (HostLink, mpsc::UnboundedSender<String>) {
        let (_, ready) = oneshot::channel();
        let (tx, output) = mpsc::unbounded_channel();
        let closed = CancellationToken::new();
        let link = HostLink {
            ready,
            output,
            updates: mpsc::unbounded_channel().1,
            closed,
        };
        (link, tx)
    }

    #[tokio::test]
    async fn a_reason_printed_after_the_failure_is_still_read() {
        let (mut link, tx) = link();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            let _ = tx.send("provider 'x' is not registered".to_string());
        });
        assert_eq!(link.last_output().await, ["provider 'x' is not registered"]);
    }

    #[tokio::test]
    async fn a_host_that_keeps_its_output_open_does_not_hold_the_exit() {
        let (mut link, tx) = link();
        tx.send("one".to_string()).unwrap();
        assert_eq!(link.last_output().await, ["one"]);
        drop(tx);
    }
}
