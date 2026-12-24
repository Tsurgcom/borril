use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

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
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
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

/// What the model calls and searches of a turn cost, each priced on its own when it ended.
///
/// The parts can add up to less than the total: a search fee belongs to none of them, and after
/// a crash in the middle of a turn only the total of the earlier calls is known.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnCost {
    /// The cost of every call, in micro-dollars.
    pub total_microdollars: u64,
    pub input_nanodollars: u64,
    pub cached_read_nanodollars: u64,
    pub cache_write_nanodollars: u64,
    pub output_nanodollars: u64,
    pub reasoning_nanodollars: u64,
    /// What reading from the prompt cache saved, which is not part of the total.
    pub cache_savings_nanodollars: u64,
    /// Whether every call had a known price. A call without one adds nothing to the total.
    pub pricing_known: bool,
}

impl Default for TurnCost {
    fn default() -> Self {
        Self {
            total_microdollars: 0,
            input_nanodollars: 0,
            cached_read_nanodollars: 0,
            cache_write_nanodollars: 0,
            output_nanodollars: 0,
            reasoning_nanodollars: 0,
            cache_savings_nanodollars: 0,
            pricing_known: true,
        }
    }
}

impl TurnCost {
    /// Adds the cost of other calls.
    pub fn add(&mut self, other: &TurnCost) {
        let sum = |a: &mut u64, b: u64| *a = a.saturating_add(b);
        sum(&mut self.total_microdollars, other.total_microdollars);
        sum(&mut self.input_nanodollars, other.input_nanodollars);
        sum(
            &mut self.cached_read_nanodollars,
            other.cached_read_nanodollars,
        );
        sum(
            &mut self.cache_write_nanodollars,
            other.cache_write_nanodollars,
        );
        sum(&mut self.output_nanodollars, other.output_nanodollars);
        sum(&mut self.reasoning_nanodollars, other.reasoning_nanodollars);
        sum(
            &mut self.cache_savings_nanodollars,
            other.cache_savings_nanodollars,
        );
        self.pricing_known &= other.pricing_known;
    }
}

/// The steps and money one turn may use, shared with its subagents.
#[derive(Debug)]
pub struct ExecutionTreeBudget {
    shared: Arc<SharedBudget>,
    cost: Mutex<TurnCost>,
    parent: Option<Arc<ExecutionTreeBudget>>,
}

#[derive(Debug)]
struct SharedBudget {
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
            shared: Arc::new(SharedBudget {
                capacity: total_steps,
                remaining: AtomicUsize::new(total_steps),
                spend_cap_microdollars,
                allowance_microdollars,
                settled_microdollars: AtomicU64::new(0),
                committed_microdollars: AtomicU64::new(0),
                wrap_up: AtomicBool::new(false),
                generation: AtomicU64::new(0),
            }),
            cost: Mutex::new(TurnCost::default()),
            parent: None,
        }
    }

    /// Returns a subagent's view of `parent`: it uses up the same steps and money, and counts
    /// what its own turn costs.
    pub fn for_child(parent: Arc<Self>) -> Self {
        Self {
            shared: parent.shared.clone(),
            cost: Mutex::new(TurnCost::default()),
            parent: Some(parent),
        }
    }

    fn lock_cost(&self) -> MutexGuard<'_, TurnCost> {
        self.cost.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Returns what the calls of the turn and of its subagents cost.
    pub fn cost(&self) -> TurnCost {
        *self.lock_cost()
    }

    /// Adds the cost of a call made during `generation` to its turn and to the turns above it.
    /// Unlike [`settle`](Self::settle), this never counts a reservation.
    pub fn add_cost_for(&self, generation: u64, cost: &TurnCost) {
        if generation != self.generation() {
            return;
        }
        let mut budget = Some(self);
        while let Some(current) = budget {
            current.lock_cost().add(cost);
            budget = current.parent.as_deref();
        }
    }

    /// Starts counting the cost of another turn, leaving the limits as they are.
    pub fn reset_cost(&self) {
        *self.lock_cost() = TurnCost::default();
    }

    /// Restores what the turn cost before it was suspended or interrupted. The turns above it
    /// restore their own.
    pub fn seed_cost(&self, before: TurnCost) {
        let mut cost = self.lock_cost();
        if before.total_microdollars >= cost.total_microdollars {
            let pricing_known = cost.pricing_known && before.pricing_known;
            *cost = TurnCost {
                pricing_known,
                ..before
            };
        }
    }

    pub fn spend_cap_microdollars(&self) -> Option<u64> {
        self.shared.spend_cap_microdollars
    }

    pub fn allowance_microdollars(&self) -> u64 {
        self.shared.allowance_microdollars
    }

    /// Returns the cap plus the wrap-up allowance, which no call is ever reserved past.
    pub fn ceiling_microdollars(&self) -> Option<u64> {
        self.shared
            .spend_cap_microdollars
            .map(|cap| cap.saturating_add(self.shared.allowance_microdollars))
    }

    /// Returns what settled calls cost.
    pub fn spent_microdollars(&self) -> u64 {
        self.shared.settled_microdollars.load(Ordering::Acquire)
    }

    /// Returns what settled calls cost plus what running calls hold.
    pub fn committed_microdollars(&self) -> u64 {
        self.shared.committed_microdollars.load(Ordering::Acquire)
    }

    pub fn seed_spent(&self, microdollars: u64) {
        self.shared
            .settled_microdollars
            .fetch_max(microdollars, Ordering::AcqRel);
        self.shared
            .committed_microdollars
            .fetch_max(microdollars, Ordering::AcqRel);
    }

    /// Returns whether the turn has reached its spend cap and is wrapping up.
    pub fn in_wrap_up(&self) -> bool {
        self.shared.wrap_up.load(Ordering::Acquire)
    }

    /// Marks the cap as reached. Returns whether this call was the one that crossed it.
    pub fn enter_wrap_up(&self) -> bool {
        self.shared.spend_cap_microdollars.is_some()
            && !self.shared.wrap_up.swap(true, Ordering::AcqRel)
    }

    /// Returns whether settled spend has passed `permille` thousandths of the cap.
    pub fn spend_warning_reached(&self, permille: u32) -> bool {
        self.shared.spend_cap_microdollars.is_some_and(|cap| {
            let point = u128::from(cap) * u128::from(permille.min(1_000)) / 1_000;
            u128::from(self.spent_microdollars()) >= point
        })
    }

    fn limit(&self, limit: SpendLimit) -> Option<u64> {
        match limit {
            SpendLimit::Cap => self.shared.spend_cap_microdollars,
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
        let mut current = self.shared.committed_microdollars.load(Ordering::Acquire);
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
            match self.shared.committed_microdollars.compare_exchange_weak(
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
        self.shared.generation.load(Ordering::Acquire)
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
        self.shared
            .settled_microdollars
            .fetch_add(actual, Ordering::AcqRel);
        let _ = self.shared.committed_microdollars.try_update(
            Ordering::AcqRel,
            Ordering::Acquire,
            |c| Some(c.saturating_sub(reserved).saturating_add(actual)),
        );
    }

    pub fn remaining(&self) -> usize {
        self.shared.remaining.load(Ordering::Acquire)
    }

    pub fn capacity(&self) -> usize {
        self.shared.capacity
    }

    pub fn reset(&self) {
        self.shared
            .remaining
            .store(self.shared.capacity, Ordering::Release);
        self.shared.settled_microdollars.store(0, Ordering::Release);
        self.shared
            .committed_microdollars
            .store(0, Ordering::Release);
        self.shared.wrap_up.store(false, Ordering::Release);
        self.reset_cost();
        self.shared.generation.fetch_add(1, Ordering::AcqRel);
    }

    pub fn refund(&self) {
        let mut current = self.shared.remaining.load(Ordering::Acquire);
        while current < self.shared.capacity {
            match self.shared.remaining.compare_exchange_weak(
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
        let mut current = self.shared.remaining.load(Ordering::Acquire);
        loop {
            match role {
                TreeRole::Child => {
                    if current <= 1 {
                        return BudgetReservation::Exhausted;
                    }
                    match self.shared.remaining.compare_exchange_weak(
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
                    match self.shared.remaining.compare_exchange_weak(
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
