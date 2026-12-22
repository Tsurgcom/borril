//! A bounded broadcast channel that takes memory only for events nobody has read yet.
//!
//! It behaves like `tokio::sync::broadcast`: every receiver sees every event sent after it
//! subscribed, and one that falls more than the capacity behind is told how many events it
//! missed. Unlike it, an idle channel holds no buffer, so a loaded agent waiting on its model
//! costs almost nothing.

use std::collections::VecDeque;
use std::fmt;
use std::sync::{Arc, Mutex, MutexGuard};
use tokio::sync::Notify;

const KEPT_SLOTS: usize = 8;

/// Why [`Receiver::recv`] returned no event.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RecvError {
    /// Every sender is gone and every event was read.
    Closed,
    /// The receiver fell behind and missed this many events; the next call continues with the
    /// oldest one still held.
    Lagged(u64),
}

/// Why [`Receiver::try_recv`] returned no event.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TryRecvError {
    /// No event is waiting.
    Empty,
    /// Every sender is gone and every event was read.
    Closed,
    /// The receiver fell behind and missed this many events; the next call continues with the
    /// oldest one still held.
    Lagged(u64),
}

struct Slot<T> {
    event: T,
    unread: usize,
}

struct State<T> {
    slots: VecDeque<Slot<T>>,
    next: u64,
    receivers: usize,
    senders: usize,
}

impl<T> State<T> {
    fn oldest(&self) -> u64 {
        self.next - self.slots.len() as u64
    }

    fn drop_read(&mut self) {
        while self.slots.front().is_some_and(|slot| slot.unread == 0) {
            self.slots.pop_front();
        }
        if self.slots.is_empty() && self.slots.capacity() > KEPT_SLOTS {
            self.slots = VecDeque::new();
        }
    }
}

struct Shared<T> {
    state: Mutex<State<T>>,
    arrived: Notify,
    capacity: usize,
}

impl<T> Shared<T> {
    fn lock(&self) -> MutexGuard<'_, State<T>> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// Sends events to every [`Receiver`] of a channel.
pub struct Sender<T>(Arc<Shared<T>>);

/// Reads the events sent to a channel since it subscribed.
pub struct Receiver<T> {
    shared: Arc<Shared<T>>,
    next: u64,
}

/// Creates a channel that holds at most `capacity` unread events.
///
/// # Panics
///
/// Panics when `capacity` is zero.
pub fn channel<T: Clone>(capacity: usize) -> (Sender<T>, Receiver<T>) {
    assert!(capacity > 0, "an event channel needs room for one event");
    let sender = Sender(Arc::new(Shared {
        state: Mutex::new(State {
            slots: VecDeque::new(),
            next: 0,
            receivers: 0,
            senders: 1,
        }),
        arrived: Notify::new(),
        capacity,
    }));
    let receiver = sender.subscribe();
    (sender, receiver)
}

impl<T: Clone> Sender<T> {
    /// Sends an event and returns how many receivers will see it, or gives it back when there
    /// are none.
    ///
    /// # Errors
    ///
    /// Returns the event when nobody is subscribed.
    pub fn send(&self, event: T) -> Result<usize, T> {
        let (receivers, evicted) = {
            let mut state = self.0.lock();
            let receivers = state.receivers;
            if receivers == 0 {
                return Err(event);
            }
            let evicted = if state.slots.len() == self.0.capacity {
                state.slots.pop_front()
            } else {
                None
            };
            state.slots.push_back(Slot {
                event,
                unread: receivers,
            });
            state.next += 1;
            (receivers, evicted)
        };
        drop(evicted);
        self.0.arrived.notify_waiters();
        Ok(receivers)
    }

    /// Adds a receiver that sees every event sent from now on.
    pub fn subscribe(&self) -> Receiver<T> {
        let mut state = self.0.lock();
        state.receivers += 1;
        Receiver {
            shared: self.0.clone(),
            next: state.next,
        }
    }
}

impl<T> Sender<T> {
    /// Returns how many receivers are subscribed.
    pub fn receiver_count(&self) -> usize {
        self.0.lock().receivers
    }

    /// Returns whether both senders belong to the same channel.
    pub fn same_channel(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl<T> Clone for Sender<T> {
    fn clone(&self) -> Self {
        self.0.lock().senders += 1;
        Self(self.0.clone())
    }
}

impl<T> Drop for Sender<T> {
    fn drop(&mut self) {
        let last = {
            let mut state = self.0.lock();
            state.senders -= 1;
            state.senders == 0
        };
        if last {
            self.0.arrived.notify_waiters();
        }
    }
}

impl<T: Clone> Receiver<T> {
    /// Takes the next event without waiting.
    ///
    /// # Errors
    ///
    /// See [`TryRecvError`].
    pub fn try_recv(&mut self) -> Result<T, TryRecvError> {
        let mut state = self.shared.lock();
        let oldest = state.oldest();
        if self.next < oldest {
            let missed = oldest - self.next;
            self.next = oldest;
            return Err(TryRecvError::Lagged(missed));
        }
        let index = (self.next - oldest) as usize;
        let Some(slot) = state.slots.get_mut(index) else {
            return Err(if state.senders == 0 {
                TryRecvError::Closed
            } else {
                TryRecvError::Empty
            });
        };
        self.next += 1;
        slot.unread -= 1;
        if slot.unread > 0 || index > 0 {
            return Ok(slot.event.clone());
        }
        let taken = state.slots.pop_front().map(|slot| slot.event);
        state.drop_read();
        taken.ok_or(TryRecvError::Empty)
    }

    /// Waits for the next event.
    ///
    /// Dropping the future loses no event.
    ///
    /// # Errors
    ///
    /// See [`RecvError`].
    pub async fn recv(&mut self) -> Result<T, RecvError> {
        let shared = self.shared.clone();
        loop {
            let arrived = shared.arrived.notified();
            tokio::pin!(arrived);
            arrived.as_mut().enable();
            match self.try_recv() {
                Ok(event) => return Ok(event),
                Err(TryRecvError::Lagged(missed)) => return Err(RecvError::Lagged(missed)),
                Err(TryRecvError::Closed) => return Err(RecvError::Closed),
                Err(TryRecvError::Empty) => arrived.await,
            }
        }
    }
}

impl<T> Drop for Receiver<T> {
    fn drop(&mut self) {
        let mut state = self.shared.lock();
        state.receivers -= 1;
        let unread_from = self.next.saturating_sub(state.oldest()) as usize;
        for slot in state.slots.iter_mut().skip(unread_from) {
            slot.unread -= 1;
        }
        state.drop_read();
    }
}

impl<T> fmt::Debug for Sender<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Sender").finish_non_exhaustive()
    }
}

impl<T> fmt::Debug for Receiver<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Receiver").finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_receiver_sees_every_event_and_read_events_are_freed() {
        let (tx, mut a) = channel(4);
        let mut b = tx.subscribe();
        assert_eq!(tx.send(1), Ok(2));
        assert_eq!(tx.send(2), Ok(2));
        assert_eq!((a.try_recv(), a.try_recv()), (Ok(1), Ok(2)));
        assert_eq!(a.try_recv(), Err(TryRecvError::Empty));
        assert_eq!(tx.0.lock().slots.len(), 2);
        assert_eq!((b.try_recv(), b.try_recv()), (Ok(1), Ok(2)));
        assert!(tx.0.lock().slots.is_empty());
    }

    #[test]
    fn a_slow_receiver_learns_what_it_missed_and_continues() {
        let (tx, mut rx) = channel(2);
        for n in 0..5 {
            tx.send(n).unwrap();
        }
        assert_eq!(rx.try_recv(), Err(TryRecvError::Lagged(3)));
        assert_eq!((rx.try_recv(), rx.try_recv()), (Ok(3), Ok(4)));
    }

    #[test]
    fn dropping_a_receiver_frees_what_only_it_had_not_read() {
        let (tx, mut a) = channel(4);
        let b = tx.subscribe();
        tx.send(1).unwrap();
        tx.send(2).unwrap();
        a.try_recv().unwrap();
        drop(b);
        assert_eq!(tx.0.lock().slots.len(), 1);
        assert_eq!(a.try_recv(), Ok(2));
        drop(a);
        assert_eq!(tx.send(3), Err(3));
    }

    #[test]
    fn a_receiver_that_fell_behind_can_be_dropped() {
        let (tx, rx) = channel(2);
        let mut other = tx.subscribe();
        for n in 0..5 {
            tx.send(n).unwrap();
        }
        drop(rx);
        assert_eq!(other.try_recv(), Err(TryRecvError::Lagged(3)));
        assert_eq!((other.try_recv(), other.try_recv()), (Ok(3), Ok(4)));
        assert!(tx.0.lock().slots.is_empty());
    }

    #[test]
    fn an_idle_channel_keeps_no_large_buffer() {
        let (tx, mut rx) = channel(512);
        assert_eq!(tx.0.lock().slots.capacity(), 0);
        for n in 0..500 {
            tx.send(n).unwrap();
        }
        while rx.try_recv().is_ok() {}
        assert!(tx.0.lock().slots.capacity() <= KEPT_SLOTS);
    }

    #[tokio::test]
    async fn waiting_receivers_wake_for_events_and_for_the_end() {
        let (tx, mut rx) = channel(4);
        let reader = tokio::spawn(async move { (rx.recv().await, rx.recv().await) });
        tokio::task::yield_now().await;
        tx.send(7).unwrap();
        tokio::task::yield_now().await;
        drop(tx);
        assert_eq!(reader.await.unwrap(), (Ok(7), Err(RecvError::Closed)));
    }
}
