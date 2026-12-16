use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TreeRole {
    Root,
    Child,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BudgetReservation {
    Normal { remaining: usize },
    FinalCompletion,
    Exhausted,
}

#[derive(Debug)]
pub struct ExecutionTreeBudget {
    capacity: usize,
    remaining: AtomicUsize,
    spend_cap_microdollars: Option<u64>,
    spent_microdollars: AtomicU64,
}

impl ExecutionTreeBudget {
    pub fn new(total_steps: usize) -> Self {
        Self::with_spend_cap(total_steps, None)
    }

    pub fn with_spend_cap(total_steps: usize, spend_cap_microdollars: Option<u64>) -> Self {
        Self {
            capacity: total_steps,
            remaining: AtomicUsize::new(total_steps),
            spend_cap_microdollars,
            spent_microdollars: AtomicU64::new(0),
        }
    }

    pub fn spend_cap_microdollars(&self) -> Option<u64> {
        self.spend_cap_microdollars
    }

    pub fn spent_microdollars(&self) -> u64 {
        self.spent_microdollars.load(Ordering::Acquire)
    }

    pub fn record_spend(&self, microdollars: u64) {
        if microdollars > 0 {
            self.spent_microdollars
                .fetch_add(microdollars, Ordering::AcqRel);
        }
    }

    pub fn seed_spent(&self, microdollars: u64) {
        self.spent_microdollars
            .fetch_max(microdollars, Ordering::AcqRel);
    }

    pub fn spend_exhausted(&self) -> bool {
        self.spend_cap_microdollars
            .is_some_and(|cap| self.spent_microdollars() >= cap)
    }

    pub fn remaining(&self) -> usize {
        self.remaining.load(Ordering::Acquire)
    }

    pub fn capacity(&self) -> usize {
        self.capacity
    }

    pub fn reset(&self) {
        self.remaining.store(self.capacity, Ordering::Release);
        self.spent_microdollars.store(0, Ordering::Release);
    }

    pub fn refund(&self) {
        let mut current = self.remaining.load(Ordering::Acquire);
        while current < self.capacity {
            match self.remaining.compare_exchange_weak(
                current,
                current + 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return,
                Err(actual) => current = actual,
            }
        }
    }

    pub fn reserve(&self, role: TreeRole) -> BudgetReservation {
        let mut current = self.remaining.load(Ordering::Acquire);
        loop {
            match role {
                TreeRole::Child => {
                    if current <= 1 {
                        return BudgetReservation::Exhausted;
                    }
                    match self.remaining.compare_exchange_weak(
                        current,
                        current - 1,
                        Ordering::AcqRel,
                        Ordering::Acquire,
                    ) {
                        Ok(_) => {
                            return BudgetReservation::Normal {
                                remaining: current - 1,
                            };
                        }
                        Err(actual) => current = actual,
                    }
                }
                TreeRole::Root => {
                    if current == 0 {
                        return BudgetReservation::Exhausted;
                    }
                    match self.remaining.compare_exchange_weak(
                        current,
                        current - 1,
                        Ordering::AcqRel,
                        Ordering::Acquire,
                    ) {
                        Ok(_) => {
                            if current == 1 {
                                return BudgetReservation::FinalCompletion;
                            }
                            return BudgetReservation::Normal {
                                remaining: current - 1,
                            };
                        }
                        Err(actual) => current = actual,
                    }
                }
            }
        }
    }
}
