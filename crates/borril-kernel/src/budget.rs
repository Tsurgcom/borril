use std::sync::atomic::{AtomicUsize, Ordering};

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
}

impl ExecutionTreeBudget {
    pub fn new(total_steps: usize) -> Self {
        Self {
            capacity: total_steps,
            remaining: AtomicUsize::new(total_steps),
        }
    }

    pub fn remaining(&self) -> usize {
        self.remaining.load(Ordering::Acquire)
    }

    pub fn capacity(&self) -> usize {
        self.capacity
    }

    pub fn reset(&self) {
        self.remaining.store(self.capacity, Ordering::Release);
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
