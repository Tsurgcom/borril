use crate::actor::{AgentEventSubscription, EventBus, EventSubscription, turn_observer};
use crate::events::AgentEvent;
use crate::runtime::{BorrilRuntime, RuntimeInner};
use borril_kernel::{HostEvent, InstanceId};
use futures::stream::{self, BoxStream, StreamExt};
use std::collections::HashMap;
use std::sync::{Arc, Mutex as StdMutex, Weak};

#[derive(Default)]
pub(crate) struct InstanceBuses {
    slots: StdMutex<HashMap<String, BusSlot>>,
}

struct BusSlot {
    bus: EventBus,
    residencies: usize,
}

impl BusSlot {
    fn unused(&self) -> bool {
        self.residencies == 0 && !self.bus.has_receivers()
    }
}

impl InstanceBuses {
    fn slot<R>(&self, instance_id: &InstanceId, with: impl FnOnce(&mut BusSlot) -> R) -> R {
        let mut slots = self.slots.lock().unwrap_or_else(|e| e.into_inner());
        let slot = slots
            .entry(instance_id.canonical())
            .or_insert_with(|| BusSlot {
                bus: EventBus::new(),
                residencies: 0,
            });
        with(slot)
    }

    pub(crate) fn enter_residency(
        &self,
        runtime: &Arc<RuntimeInner>,
        instance_id: &InstanceId,
    ) -> EventBus {
        let watched = self.slot(instance_id, |slot| {
            slot.residencies += 1;
            slot.bus.clone()
        });
        EventBus::with_observer(turn_observer(instance_id.clone(), Arc::downgrade(runtime)))
            .relaying_to(watched)
    }

    pub(crate) fn leave_residency(&self, key: &str) {
        let mut slots = self.slots.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(slot) = slots.get_mut(key) {
            slot.residencies = slot.residencies.saturating_sub(1);
            if slot.unused() {
                slots.remove(key);
            }
        }
    }

    fn subscribe(&self, instance_id: &InstanceId) -> EventSubscription {
        self.slot(instance_id, |slot| slot.bus.subscribe())
    }

    pub(crate) fn emit_agent_event(&self, instance_id: &InstanceId, event: AgentEvent) {
        let slots = self.slots.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(slot) = slots.get(&instance_id.canonical()) {
            slot.bus.emit_agent_event(event);
        }
    }

    pub(crate) fn emit_host(&self, instance_id: &InstanceId, event: HostEvent) {
        let slots = self.slots.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(slot) = slots.get(&instance_id.canonical()) {
            slot.bus.emit_host(event);
        }
    }

    pub(crate) fn prune(&self, key: &str) {
        let mut slots = self.slots.lock().unwrap_or_else(|e| e.into_inner());
        if slots.get(key).is_some_and(BusSlot::unused) {
            slots.remove(key);
        }
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.slots.lock().unwrap_or_else(|e| e.into_inner()).len()
    }
}

/// Keeps an instance's event bus registered while a subscription to it lives, and frees the
/// bus once nothing subscribes and the instance is not loaded.
pub(crate) struct WatchGuard {
    runtime: Weak<RuntimeInner>,
    key: String,
}

impl Drop for WatchGuard {
    fn drop(&mut self) {
        if let Some(runtime) = self.runtime.upgrade() {
            runtime.buses.prune(&self.key);
        }
    }
}

/// Every event of one agent instance, whatever started the work.
///
/// Turns the host or any client dispatched, scheduled and proactive turns, idle, background and
/// manual compaction, undo and redo, answers to approvals and permission mode changes all
/// arrive here, in order, across hibernation and reloads. Events that arrived before the
/// subscription are not replayed: read the history for those. A subscriber that falls behind
/// gets an [`AgentEvent::Gap`] with the number of events it missed.
pub struct InstanceEvents {
    sub: AgentEventSubscription,
}

impl InstanceEvents {
    /// Waits for the next event, or returns `None` once the runtime is gone.
    pub async fn recv(&mut self) -> Option<AgentEvent> {
        self.sub.recv().await
    }

    /// Turns the subscription into a stream of events.
    pub fn into_stream(self) -> BoxStream<'static, AgentEvent> {
        stream::unfold(self, |mut events| async move {
            events.recv().await.map(|event| (event, events))
        })
        .boxed()
    }
}

impl BorrilRuntime {
    /// Subscribes to every event of an instance, whatever started the work.
    ///
    /// The subscription neither loads the instance nor keeps it loaded: an idle instance still
    /// hibernates, and its events reach the subscription again when it next loads. See
    /// [`InstanceEvents`].
    pub fn instance_events(&self, instance_id: &InstanceId) -> InstanceEvents {
        InstanceEvents {
            sub: self.subscribe_instance(instance_id).agent_only(),
        }
    }

    /// Subscribes to the host, text and rich event channels of an instance across turns and
    /// residencies, as [`instance_events`](Self::instance_events) does for rich events only.
    ///
    /// For relays such as `borrild` that forward each channel on its own terms.
    pub fn subscribe_instance(&self, instance_id: &InstanceId) -> EventSubscription {
        let inner = self.inner();
        inner.buses.subscribe(instance_id).guarded(WatchGuard {
            runtime: Arc::downgrade(inner),
            key: instance_id.canonical(),
        })
    }
}

#[cfg(test)]
mod tests {
    use crate::{AgentDef, BorrilRuntime};
    use borril_kernel::InstanceId;
    use borril_providers::ScriptedProvider;
    use std::sync::Arc;

    #[tokio::test]
    async fn a_bus_lives_only_while_watched_or_loaded() {
        let runtime = BorrilRuntime::builder()
            .provider(Arc::new(ScriptedProvider::new("scripted", vec![])))
            .agent(AgentDef::new("assistant").model("scripted/model"))
            .build()
            .await
            .unwrap();
        let id = InstanceId::new("assistant", "ada");
        let first = runtime.instance_events(&id);
        let second = runtime.subscribe_instance(&id);
        assert_eq!(runtime.inner().buses.len(), 1);
        drop(first);
        assert_eq!(runtime.inner().buses.len(), 1);
        drop(second);
        assert_eq!(runtime.inner().buses.len(), 0);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn subscribing_to_one_instance_never_closes_another_subscription() {
        let runtime = BorrilRuntime::builder()
            .provider(Arc::new(ScriptedProvider::new("scripted", vec![])))
            .agent(AgentDef::new("assistant").model("scripted/model"))
            .build()
            .await
            .unwrap();
        let tasks: Vec<_> = (0..4)
            .map(|worker| {
                let runtime = runtime.clone();
                tokio::spawn(async move {
                    for n in 0..2_000 {
                        let id = InstanceId::new("assistant", format!("{worker}-{n}"));
                        let mut events = runtime.subscribe_instance(&id);
                        assert_eq!(
                            events.host_rx.try_recv(),
                            Err(crate::event_channel::TryRecvError::Empty)
                        );
                    }
                })
            })
            .collect();
        for task in tasks {
            task.await.unwrap();
        }
        assert_eq!(runtime.inner().buses.len(), 0);
    }
}
