use borril_kernel::{
    CallPrice, ExecutionTreeBudget, ModelRef, SpendLimit, SpendReservation, TurnCost,
};
use borril_providers::{CacheRetention, PricingRegistry, ProviderRequestOverrides};
use std::sync::Arc;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

pub(crate) const OUTPUT_RESERVATION_CAP: u32 = 32_768;

const CONTENDED_RETRY: Duration = Duration::from_millis(25);

/// What to reserve for `calls` model calls of at most `input_tokens` each.
pub(crate) struct CallEstimate<'a> {
    pub provider: &'a str,
    pub model: &'a str,
    /// Another model that may take some of the calls. The dearer price counts for all of them.
    pub other_model: Option<&'a ModelRef>,
    pub input_tokens: u32,
    pub calls: u32,
    pub max_output_tokens: u32,
    pub cache_retention: CacheRetention,
}

fn call_price(pricing: &PricingRegistry, call: &CallEstimate<'_>) -> Option<CallPrice> {
    let price = model_price(pricing, call, call.provider, call.model);
    let other = call
        .other_model
        .and_then(|m| model_price(pricing, call, &m.provider, &m.model));
    match (price, other) {
        (Some(a), Some(b)) => Some(CallPrice {
            input_per_mtok_microdollars: a
                .input_per_mtok_microdollars
                .max(b.input_per_mtok_microdollars),
            output_per_mtok_microdollars: a
                .output_per_mtok_microdollars
                .max(b.output_per_mtok_microdollars),
        }),
        (price, other) => price.or(other),
    }
}

fn model_price(
    pricing: &PricingRegistry,
    call: &CallEstimate<'_>,
    provider: &str,
    model: &str,
) -> Option<CallPrice> {
    let p = pricing
        .lookup(provider, model)?
        .for_prompt(padded_input_tokens(call.input_tokens));
    let cache_write = match call.cache_retention {
        CacheRetention::Extended => p.cache_write_1h_per_mtok_usd,
        CacheRetention::Standard | CacheRetention::None => None,
    }
    .unwrap_or(p.cache_write_per_mtok_usd);
    let per_mtok = |usd: f64| (usd.max(0.0) * 1_000_000.0).ceil() as u64;
    Some(CallPrice {
        input_per_mtok_microdollars: per_mtok(p.input_per_mtok_usd.max(cache_write)),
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
        call: CallEstimate<'_>,
        cancel: &CancellationToken,
    ) -> Gated {
        let capped = self.budget.spend_cap_microdollars().is_some();
        let price = call_price(&self.pricing, &call);
        let (Some(price), true) = (price, capped) else {
            return Gated::Run(HeldSpend::free(self.budget.clone()));
        };
        let input_tokens = padded_input_tokens(call.input_tokens.saturating_mul(call.calls));
        let wanted = call.max_output_tokens.clamp(1, OUTPUT_RESERVATION_CAP);
        let generation = self.budget.generation();
        loop {
            match self
                .budget
                .reserve_call(price, input_tokens, u64::from(wanted), self.limit)
            {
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

    /// Adds what a call that broke off is known to have used to the turn's cost. The limits
    /// still count its whole reservation, since it may have been billed for more.
    pub(crate) fn broke_off(self, cost: impl Into<TurnCost>) {
        self.budget.add_cost_for(self.generation, &cost.into());
    }

    pub(crate) fn settle(mut self, cost: impl Into<TurnCost>) {
        self.settled = true;
        let cost = cost.into();
        let actual_microdollars = cost.total_microdollars;
        if actual_microdollars > self.reserved && self.reserved > 0 {
            tracing::warn!(
                reserved = self.reserved,
                actual = actual_microdollars,
                "a model call cost more than its reservation"
            );
        }
        self.budget
            .settle_for(self.generation, self.reserved, actual_microdollars);
        self.budget.add_cost_for(self.generation, &cost);
    }

    pub(crate) fn release(self) {
        self.settle(TurnCost::default());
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_reservation_covers_the_dearest_price_the_call_can_have() {
        let pricing = PricingRegistry::with_builtin_defaults();
        let input_price = |input_tokens, calls, cache_retention| {
            let call = CallEstimate {
                provider: "anthropic",
                model: "claude-haiku-5-5",
                other_model: None,
                input_tokens,
                calls,
                max_output_tokens: 1,
                cache_retention,
            };
            call_price(&pricing, &call)
                .unwrap()
                .input_per_mtok_microdollars
        };
        assert_eq!(input_price(10_000, 1, CacheRetention::Standard), 125_000);
        assert_eq!(input_price(10_000, 1, CacheRetention::Extended), 200_000);
        assert_eq!(input_price(100_000, 1, CacheRetention::Standard), 625_000);
        assert_eq!(input_price(100_000, 1, CacheRetention::Extended), 1_000_000);
        assert_eq!(
            input_price(60_000, 2, CacheRetention::Standard),
            125_000,
            "two short calls don't make a long prompt"
        );
    }
}
