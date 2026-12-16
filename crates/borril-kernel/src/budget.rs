use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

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

/// The prices one model call is reserved at: the highest a token of each side can cost.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CallPrice {
    /// Micro-dollars per million input tokens: the larger of the uncached input and cache-write
    /// prices.
    pub input_per_mtok_microdollars: u64,
    /// Micro-dollars per million output tokens: the larger of the output and reasoning prices.
    pub output_per_mtok_microdollars: u64,
}

impl CallPrice {
    /// Returns the most a call with these token counts can cost, rounded up.
    pub fn cost(&self, input_tokens: u64, output_tokens: u64) -> u64 {
        let total = u128::from(input_tokens) * u128::from(self.input_per_mtok_microdollars)
            + u128::from(output_tokens) * u128::from(self.output_per_mtok_microdollars);
        u64::try_from(total.div_ceil(1_000_000)).unwrap_or(u64::MAX)
    }

    fn output_tokens_within(&self, microdollars: u64) -> u64 {
        if self.output_per_mtok_microdollars == 0 {
            return u64::MAX;
        }
        let tokens =
            u128::from(microdollars) * 1_000_000 / u128::from(self.output_per_mtok_microdollars);
        u64::try_from(tokens).unwrap_or(u64::MAX)
    }
}

/// Which spend limit a model call is reserved against.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SpendLimit {
    /// The turn's spend cap. Every call before the cap is reached, and every call of a child.
    #[default]
    Cap,
    /// The cap plus the wrap-up allowance: the root agent's calls once the cap was reached.
    Ceiling,
}

/// The answer to [`ExecutionTreeBudget::reserve_call`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SpendReservation {
    /// The call may run with at most `max_output_tokens`, and `reserved` micro-dollars are held
    /// for it until it settles.
    Granted {
        reserved: u64,
        max_output_tokens: u64,
    },
    /// The call would fit once calls already reserved settle; ask again then.
    Contended,
    /// The call does not fit under the limit even with the smallest useful output.
    DoesNotFit,
}

/// The fewest output tokens a call is sent with; a call that can't afford them does not run.
pub const MIN_CALL_OUTPUT_TOKENS: u64 = 1_024;

#[derive(Debug)]
pub struct ExecutionTreeBudget {
    capacity: usize,
    remaining: AtomicUsize,
    spend_cap_microdollars: Option<u64>,
    allowance_microdollars: u64,
    settled_microdollars: AtomicU64,
    committed_microdollars: AtomicU64,
    wrap_up: AtomicBool,
    generation: AtomicU64,
}

impl ExecutionTreeBudget {
    pub fn new(total_steps: usize) -> Self {
        Self::with_spend_cap(total_steps, None, 0)
    }

    pub fn with_spend_cap(
        total_steps: usize,
        spend_cap_microdollars: Option<u64>,
        allowance_microdollars: u64,
    ) -> Self {
        Self {
            capacity: total_steps,
            remaining: AtomicUsize::new(total_steps),
            spend_cap_microdollars,
            allowance_microdollars,
            settled_microdollars: AtomicU64::new(0),
            committed_microdollars: AtomicU64::new(0),
            wrap_up: AtomicBool::new(false),
            generation: AtomicU64::new(0),
        }
    }

    pub fn spend_cap_microdollars(&self) -> Option<u64> {
        self.spend_cap_microdollars
    }

    pub fn allowance_microdollars(&self) -> u64 {
        self.allowance_microdollars
    }

    /// Returns the cap plus the wrap-up allowance, which no call is ever reserved past.
    pub fn ceiling_microdollars(&self) -> Option<u64> {
        self.spend_cap_microdollars
            .map(|cap| cap.saturating_add(self.allowance_microdollars))
    }

    /// Returns what settled calls cost.
    pub fn spent_microdollars(&self) -> u64 {
        self.settled_microdollars.load(Ordering::Acquire)
    }

    /// Returns what settled calls cost plus what running calls hold.
    pub fn committed_microdollars(&self) -> u64 {
        self.committed_microdollars.load(Ordering::Acquire)
    }

    pub fn seed_spent(&self, microdollars: u64) {
        self.settled_microdollars
            .fetch_max(microdollars, Ordering::AcqRel);
        self.committed_microdollars
            .fetch_max(microdollars, Ordering::AcqRel);
    }

    /// Returns whether the turn has reached its spend cap and is wrapping up.
    pub fn in_wrap_up(&self) -> bool {
        self.wrap_up.load(Ordering::Acquire)
    }

    /// Marks the cap as reached. Returns whether this call was the one that crossed it.
    pub fn enter_wrap_up(&self) -> bool {
        self.spend_cap_microdollars.is_some() && !self.wrap_up.swap(true, Ordering::AcqRel)
    }

    /// Returns whether settled spend has passed `permille` thousandths of the cap.
    pub fn spend_warning_reached(&self, permille: u32) -> bool {
        self.spend_cap_microdollars.is_some_and(|cap| {
            let point = u128::from(cap) * u128::from(permille.min(1_000)) / 1_000;
            u128::from(self.spent_microdollars()) >= point
        })
    }

    fn limit(&self, limit: SpendLimit) -> Option<u64> {
        match limit {
            SpendLimit::Cap => self.spend_cap_microdollars,
            SpendLimit::Ceiling => self.ceiling_microdollars(),
        }
    }

    /// Reserves a model call's worst-case cost against `limit`, atomically across the tree.
    ///
    /// The call is wanted with `max_output_tokens`; when that does not fit, the output is
    /// shrunk to what does, down to [`MIN_CALL_OUTPUT_TOKENS`]. Without a cap every call is
    /// granted with nothing held.
    pub fn reserve_call(
        &self,
        price: CallPrice,
        input_tokens: u64,
        max_output_tokens: u64,
        limit: SpendLimit,
    ) -> SpendReservation {
        let Some(limit) = self.limit(limit) else {
            return SpendReservation::Granted {
                reserved: 0,
                max_output_tokens,
            };
        };
        let floor = MIN_CALL_OUTPUT_TOKENS.min(max_output_tokens);
        let input_cost = price.cost(input_tokens, 0);
        let mut current = self.committed_microdollars.load(Ordering::Acquire);
        loop {
            let available = limit.saturating_sub(current);
            let output = if price.cost(input_tokens, max_output_tokens) <= available {
                max_output_tokens
            } else if price.cost(input_tokens, floor) <= available {
                price
                    .output_tokens_within(available - input_cost)
                    .min(max_output_tokens)
                    .max(floor)
            } else {
                let settled_room = limit.saturating_sub(self.spent_microdollars());
                return if current > self.spent_microdollars()
                    && price.cost(input_tokens, floor) <= settled_room
                {
                    SpendReservation::Contended
                } else {
                    SpendReservation::DoesNotFit
                };
            };
            let reserved = price.cost(input_tokens, output).min(available);
            match self.committed_microdollars.compare_exchange_weak(
                current,
                current + reserved,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => {
                    return SpendReservation::Granted {
                        reserved,
                        max_output_tokens: output,
                    };
                }
                Err(actual) => current = actual,
            }
        }
    }

    /// Returns the turn this budget is counting; it changes when the budget is reset for the
    /// next turn.
    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }

    /// Settles a reservation taken during `generation`. A call that outlived its turn settles
    /// into nothing, so it never frees room another turn reserved.
    pub fn settle_for(&self, generation: u64, reserved: u64, actual: u64) {
        if generation == self.generation() {
            self.settle(reserved, actual);
        }
    }

    /// Replaces a call's reservation with what it actually cost, in one step.
    pub fn settle(&self, reserved: u64, actual: u64) {
        self.settled_microdollars
            .fetch_add(actual, Ordering::AcqRel);
        let _ = self
            .committed_microdollars
            .try_update(Ordering::AcqRel, Ordering::Acquire, |c| {
                Some(c.saturating_sub(reserved).saturating_add(actual))
            });
    }

    pub fn remaining(&self) -> usize {
        self.remaining.load(Ordering::Acquire)
    }

    pub fn capacity(&self) -> usize {
        self.capacity
    }

    pub fn reset(&self) {
        self.remaining.store(self.capacity, Ordering::Release);
        self.settled_microdollars.store(0, Ordering::Release);
        self.committed_microdollars.store(0, Ordering::Release);
        self.wrap_up.store(false, Ordering::Release);
        self.generation.fetch_add(1, Ordering::AcqRel);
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
