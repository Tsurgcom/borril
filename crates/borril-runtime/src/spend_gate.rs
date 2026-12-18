use borril_kernel::{CallPrice, ExecutionTreeBudget, SpendLimit, SpendReservation};
use borril_providers::{PricingRegistry, ProviderRequestOverrides};
use std::sync::Arc;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

pub(crate) const OUTPUT_RESERVATION_CAP: u32 = 32_768;

const CONTENDED_RETRY: Duration = Duration::from_millis(25);

pub(crate) fn call_price(
    pricing: &PricingRegistry,
    provider: &str,
    model: &str,
) -> Option<CallPrice> {
    let p = pricing.lookup(provider, model)?;
    let per_mtok = |usd: f64| (usd.max(0.0) * 1_000_000.0).ceil() as u64;
    Some(CallPrice {
        input_per_mtok_microdollars: per_mtok(p.input_per_mtok_usd.max(p.cache_write_per_mtok_usd)),
        output_per_mtok_microdollars: per_mtok(
            p.output_per_mtok_usd
                .max(p.reasoning_per_mtok_usd.unwrap_or(0.0)),
        ),
    })
}

pub(crate) fn padded_input_tokens(estimated: u32) -> u64 {
    u64::from(estimated) * 6 / 5 + 256
}

pub(crate) fn spend_limit_for(budget: &ExecutionTreeBudget) -> SpendLimit {
    if budget.in_wrap_up() {
        SpendLimit::Ceiling
    } else {
        SpendLimit::Cap
    }
}

#[derive(Clone)]
pub(crate) struct SpendGate {
    pub budget: Arc<ExecutionTreeBudget>,
    pub pricing: Arc<PricingRegistry>,
    pub limit: SpendLimit,
}

pub(crate) enum Gated {
    Run(HeldSpend),
    Unaffordable,
    Cancelled,
}

impl SpendGate {
    pub(crate) async fn reserve(
        &self,
        provider: &str,
        model: &str,
        estimated_input_tokens: u32,
        max_output_tokens: u32,
        cancel: &CancellationToken,
    ) -> Gated {
        let capped = self.budget.spend_cap_microdollars().is_some();
        let price = call_price(&self.pricing, provider, model);
        let (Some(price), true) = (price, capped) else {
            return Gated::Run(HeldSpend::free(self.budget.clone()));
        };
        let wanted = max_output_tokens.clamp(1, OUTPUT_RESERVATION_CAP);
        let generation = self.budget.generation();
        loop {
            match self.budget.reserve_call(
                price,
                padded_input_tokens(estimated_input_tokens),
                u64::from(wanted),
                self.limit,
            ) {
                SpendReservation::Granted {
                    reserved,
                    max_output_tokens,
                } => {
                    return Gated::Run(HeldSpend {
                        budget: self.budget.clone(),
                        generation,
                        reserved,
                        max_output_tokens: Some(u32::try_from(max_output_tokens).unwrap_or(wanted)),
                        settled: false,
                    });
                }
                SpendReservation::DoesNotFit => return Gated::Unaffordable,
                SpendReservation::Contended => {
                    tokio::select! {
                        () = cancel.cancelled() => return Gated::Cancelled,
                        () = tokio::time::sleep(CONTENDED_RETRY) => {}
                    }
                }
            }
        }
    }
}

/// A model call's reserved spend. Settling replaces it with the call's actual cost; dropped
/// unsettled, the whole reservation counts as spent, since the call may have been billed.
pub(crate) struct HeldSpend {
    budget: Arc<ExecutionTreeBudget>,
    generation: u64,
    reserved: u64,
    max_output_tokens: Option<u32>,
    settled: bool,
}

impl HeldSpend {
    fn free(budget: Arc<ExecutionTreeBudget>) -> Self {
        Self {
            generation: budget.generation(),
            budget,
            reserved: 0,
            max_output_tokens: None,
            settled: false,
        }
    }

    pub(crate) fn apply(&self, overrides: &mut ProviderRequestOverrides) {
        if let Some(granted) = self.max_output_tokens {
            overrides.max_output_tokens = Some(
                overrides
                    .max_output_tokens
                    .map_or(granted, |own| own.min(granted)),
            );
        }
    }

    pub(crate) fn granted_output(&self) -> Option<u32> {
        self.max_output_tokens
    }

    pub(crate) fn settle(mut self, actual_microdollars: u64) {
        self.settled = true;
        if actual_microdollars > self.reserved && self.reserved > 0 {
            tracing::warn!(
                reserved = self.reserved,
                actual = actual_microdollars,
                "a model call cost more than its reservation"
            );
        }
        self.budget
            .settle_for(self.generation, self.reserved, actual_microdollars);
    }

    pub(crate) fn release(self) {
        self.settle(0);
    }
}

impl Drop for HeldSpend {
    fn drop(&mut self) {
        if !self.settled {
            self.budget
                .settle_for(self.generation, self.reserved, self.reserved);
        }
    }
}
