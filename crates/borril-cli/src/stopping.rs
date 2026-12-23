//! What ends a command from outside: signals, and losing the process the shell waits for.

use borril_cli::background::Terminal;
use borril_cli::terminal::{self, ScreenState};
use borril_cli::ui::HandOff;
use std::future::Future;
use std::time::Duration;
use tokio::signal::unix::{Signal, SignalKind, signal};
use tokio::sync::oneshot;
use tokio_util::sync::{CancellationToken, DropGuard};

const UNRESPONSIVE: Duration = Duration::from_secs(3);
const SAVING: Duration = Duration::from_secs(6);
const RESTORING: Duration = Duration::from_secs(1);

/// Exit status of a command its terminal left.
const HUNG_UP: u8 = 129;

/// Resolves with the exit status when a signal asks this process to stop. An interrupt that
/// belongs to what `hand_off` gave the terminal to does not count.
pub(super) fn stop_signals(hand_off: Option<HandOff>) -> impl Future<Output = u8> + Send + 'static {
    let mut interrupt = signal(SignalKind::interrupt()).ok();
    let mut quit = signal(SignalKind::quit()).ok();
    let mut terminate = signal(SignalKind::terminate()).ok();
    let mut hangup = signal(SignalKind::hangup()).ok();
    async move {
        tokio::select! {
            () = wait_interrupt(&mut interrupt, hand_off.as_ref()) => super::EXIT_INTERRUPTED,
            () = wait_signal(&mut quit) => 131,
            () = wait_signal(&mut terminate) => 143,
            () = wait_signal(&mut hangup) => HUNG_UP,
        }
    }
}

/// Resolves like [`stop_signals`], and also when the process the shell waits for is gone.
pub(super) fn stopped(
    hand_off: Option<HandOff>,
    shell: &Terminal,
) -> impl Future<Output = u8> + Send + 'static {
    let signalled = stop_signals(hand_off);
    let shell = shell.clone();
    async move {
        tokio::select! {
            code = signalled => code,
            () = shell.lost() => HUNG_UP,
        }
    }
}

async fn wait_interrupt(signal: &mut Option<Signal>, hand_off: Option<&HandOff>) {
    loop {
        wait_signal(signal).await;
        if !hand_off.is_some_and(HandOff::owns_interrupt) {
            return;
        }
    }
}

async fn wait_signal(signal: &mut Option<Signal>) {
    match signal {
        Some(signal) => drop(signal.recv().await),
        None => std::future::pending().await,
    }
}

/// Waits, on a task of its own, for what asks the interface to end. The thread that draws it
/// can be stuck in a terminal that is gone or takes no output, and would never look.
pub(super) struct Stopping {
    asked: oneshot::Receiver<u8>,
    _interface: DropGuard,
}

impl Stopping {
    /// Passes on what `stopped` resolves with. When the interface has not dropped this value a
    /// few seconds later, runs `save`, puts the terminal back and ends the process.
    pub(super) fn watch(
        stopped: impl Future<Output = u8> + Send + 'static,
        save: impl Future<Output = ()> + Send + 'static,
        screen: ScreenState,
    ) -> Self {
        let ended = CancellationToken::new();
        let interface = ended.clone().drop_guard();
        let (ask, asked) = oneshot::channel();
        tokio::spawn(async move {
            let code = tokio::select! {
                code = stopped => code,
                () = ended.cancelled() => return,
            };
            let _ = ask.send(code);
            tokio::select! {
                () = ended.cancelled() => return,
                () = tokio::time::sleep(UNRESPONSIVE) => {}
            }
            let _ = tokio::time::timeout(SAVING, save).await;
            let restored =
                tokio::task::spawn_blocking(move || terminal::restore(terminal::output(), &screen));
            let _ = tokio::time::timeout(RESTORING, restored).await;
            std::process::exit(code.into());
        });
        Self {
            asked,
            _interface: interface,
        }
    }

    /// Resolves with the exit status when the interface has to end.
    pub(super) async fn asked(&mut self) -> u8 {
        match (&mut self.asked).await {
            Ok(code) => code,
            Err(_) => std::future::pending().await,
        }
    }
}
