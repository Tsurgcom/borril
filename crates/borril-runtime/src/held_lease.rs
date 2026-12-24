use borril_kernel::InstanceId;
use std::collections::HashMap;
use std::sync::{Arc, Mutex as StdMutex};

/// The instances that this runtime claims or runs something under.
///
/// An instance is in here from before its claim reaches the store until nothing uses the lease
/// any more. So a lease of this runtime in the store whose instance is missing here belongs to
/// nobody, and the recovery sweep releases it.
#[derive(Clone, Default)]
pub(crate) struct HeldLeases(Arc<StdMutex<HashMap<String, usize>>>);

/// Keeps an instance in [`HeldLeases`] until it is dropped.
pub(crate) struct HeldLease {
    key: String,
    held: HeldLeases,
}

impl HeldLeases {
    pub(crate) fn hold(&self, instance_id: &InstanceId) -> HeldLease {
        let key = instance_id.canonical();
        *self
            .0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(key.clone())
            .or_default() += 1;
        HeldLease {
            key,
            held: self.clone(),
        }
    }

    pub(crate) fn contains(&self, instance_id: &InstanceId) -> bool {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains_key(&instance_id.canonical())
    }
}

impl Drop for HeldLease {
    fn drop(&mut self) {
        let mut held = self.held.0.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(count) = held.get_mut(&self.key) {
            *count -= 1;
            if *count == 0 {
                held.remove(&self.key);
            }
        }
    }
}
