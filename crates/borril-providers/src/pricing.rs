use crate::catalog::ModelCatalog;
use borril_kernel::{TokenUsage, TurnCost};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::sync::RwLock;

/// What a model costs, in US dollars per million tokens. Read without a cache price, cached
/// tokens cost as much as other input.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(from = "StatedPricing")]
pub struct ModelPricing {
    pub input_per_mtok_usd: f64,
    pub cached_read_per_mtok_usd: f64,
    pub cache_write_per_mtok_usd: f64,
    /// What writing tokens that the provider keeps for an hour costs. Without it, they cost
    /// as much as other cache writes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_write_1h_per_mtok_usd: Option<f64>,
    pub output_per_mtok_usd: f64,
    pub reasoning_per_mtok_usd: Option<f64>,
    /// The prices of a request with a long prompt, when they differ.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub long_prompt: Option<LongPromptPricing>,
}

/// What a request costs once its prompt passes a size, in US dollars per million tokens. The
/// prices apply to the whole request.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(from = "StatedLongPrompt")]
pub struct LongPromptPricing {
    /// The largest prompt, cached tokens included, that still costs the normal price.
    pub above_input_tokens: u32,
    pub input_per_mtok_usd: f64,
    pub cached_read_per_mtok_usd: f64,
    pub cache_write_per_mtok_usd: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_write_1h_per_mtok_usd: Option<f64>,
    pub output_per_mtok_usd: f64,
}

#[derive(Deserialize)]
struct StatedLongPrompt {
    above_input_tokens: u32,
    #[serde(alias = "input")]
    input_per_mtok_usd: f64,
    #[serde(alias = "cache_read")]
    cached_read_per_mtok_usd: Option<f64>,
    #[serde(alias = "cache_write")]
    cache_write_per_mtok_usd: Option<f64>,
    #[serde(alias = "cache_write_1h")]
    cache_write_1h_per_mtok_usd: Option<f64>,
    #[serde(alias = "output")]
    output_per_mtok_usd: f64,
}

impl From<StatedLongPrompt> for LongPromptPricing {
    fn from(stated: StatedLongPrompt) -> Self {
        let input = stated.input_per_mtok_usd;
        Self {
            above_input_tokens: stated.above_input_tokens,
            input_per_mtok_usd: input,
            cached_read_per_mtok_usd: stated.cached_read_per_mtok_usd.unwrap_or(input),
            cache_write_per_mtok_usd: stated.cache_write_per_mtok_usd.unwrap_or(input),
            cache_write_1h_per_mtok_usd: stated.cache_write_1h_per_mtok_usd,
            output_per_mtok_usd: stated.output_per_mtok_usd,
        }
    }
}

#[derive(Deserialize)]
struct StatedPricing {
    #[serde(alias = "input")]
    input_per_mtok_usd: f64,
    #[serde(alias = "cache_read")]
    cached_read_per_mtok_usd: Option<f64>,
    #[serde(alias = "cache_write")]
    cache_write_per_mtok_usd: Option<f64>,
    #[serde(alias = "output")]
    output_per_mtok_usd: f64,
    #[serde(alias = "cache_write_1h")]
    cache_write_1h_per_mtok_usd: Option<f64>,
    #[serde(alias = "reasoning")]
    reasoning_per_mtok_usd: Option<f64>,
    long_prompt: Option<LongPromptPricing>,
}

impl From<StatedPricing> for ModelPricing {
    fn from(stated: StatedPricing) -> Self {
        let input = stated.input_per_mtok_usd;
        Self {
            input_per_mtok_usd: input,
            cached_read_per_mtok_usd: stated.cached_read_per_mtok_usd.unwrap_or(input),
            cache_write_per_mtok_usd: stated.cache_write_per_mtok_usd.unwrap_or(input),
            cache_write_1h_per_mtok_usd: stated.cache_write_1h_per_mtok_usd,
            output_per_mtok_usd: stated.output_per_mtok_usd,
            reasoning_per_mtok_usd: stated.reasoning_per_mtok_usd,
            long_prompt: stated.long_prompt,
        }
    }
}

impl ModelPricing {
    pub const FREE: Self = Self {
        input_per_mtok_usd: 0.0,
        cached_read_per_mtok_usd: 0.0,
        cache_write_per_mtok_usd: 0.0,
        cache_write_1h_per_mtok_usd: None,
        output_per_mtok_usd: 0.0,
        reasoning_per_mtok_usd: Some(0.0),
        long_prompt: None,
    };

    /// Returns the prices of a request whose prompt is `input_tokens` long, cached tokens
    /// included.
    pub fn for_prompt(&self, input_tokens: u64) -> Self {
        let normal = Self {
            long_prompt: None,
            ..*self
        };
        match self.long_prompt {
            Some(long) if input_tokens > u64::from(long.above_input_tokens) => Self {
                input_per_mtok_usd: long.input_per_mtok_usd,
                cached_read_per_mtok_usd: long.cached_read_per_mtok_usd,
                cache_write_per_mtok_usd: long.cache_write_per_mtok_usd,
                cache_write_1h_per_mtok_usd: long.cache_write_1h_per_mtok_usd,
                output_per_mtok_usd: long.output_per_mtok_usd,
                ..normal
            },
            _ => normal,
        }
    }

    /// Returns what one request cost.
    pub fn calculate(&self, usage: &TokenUsage) -> CostBreakdown {
        self.for_prompt(u64::from(usage.input_tokens)).cost(usage)
    }

    fn cost(&self, usage: &TokenUsage) -> CostBreakdown {
        let uncached_in = usage.uncached_input_tokens() as f64;
        let cached_read = usage.cached_read_tokens as f64;
        let cache_write_1h = usage.cache_write_1h_tokens.min(usage.cache_write_tokens) as f64;
        let cache_write = usage.cache_write_tokens as f64 - cache_write_1h;
        let output = usage.output_tokens as f64;
        let reasoning = usage.reasoning_tokens as f64;

        let input_usd = (uncached_in / 1_000_000.0) * self.input_per_mtok_usd;
        let cached_read_usd = (cached_read / 1_000_000.0) * self.cached_read_per_mtok_usd;
        let cache_write_usd = (cache_write / 1_000_000.0) * self.cache_write_per_mtok_usd
            + (cache_write_1h / 1_000_000.0)
                * self
                    .cache_write_1h_per_mtok_usd
                    .unwrap_or(self.cache_write_per_mtok_usd);
        let output_usd = (output / 1_000_000.0) * self.output_per_mtok_usd;
        let reasoning_rate = self
            .reasoning_per_mtok_usd
            .unwrap_or(self.output_per_mtok_usd);
        let reasoning_usd = if self.reasoning_per_mtok_usd.is_some() {
            (reasoning / 1_000_000.0) * (reasoning_rate - self.output_per_mtok_usd).max(0.0)
        } else {
            0.0
        };

        let total_usd = input_usd + cached_read_usd + cache_write_usd + output_usd + reasoning_usd;
        let uncached_equiv_for_reads = (cached_read / 1_000_000.0) * self.input_per_mtok_usd;
        let cache_savings_usd = (uncached_equiv_for_reads - cached_read_usd).max(0.0);
        let cost_microdollars = (total_usd * 1_000_000.0).round().max(0.0) as i64;

        CostBreakdown {
            input_usd,
            cached_read_usd,
            cache_write_usd,
            output_usd,
            reasoning_usd,
            total_usd,
            cache_savings_usd,
            cost_microdollars,
            pricing_known: true,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct CostBreakdown {
    pub input_usd: f64,
    pub cached_read_usd: f64,
    pub cache_write_usd: f64,
    pub output_usd: f64,
    pub reasoning_usd: f64,
    pub total_usd: f64,
    pub cache_savings_usd: f64,
    pub cost_microdollars: i64,
    pub pricing_known: bool,
}

impl From<CostBreakdown> for TurnCost {
    fn from(cost: CostBreakdown) -> Self {
        let nanos = |usd: f64| (usd * 1e9).round().max(0.0) as u64;
        Self {
            total_microdollars: u64::try_from(cost.cost_microdollars).unwrap_or(0),
            input_nanodollars: nanos(cost.input_usd),
            cached_read_nanodollars: nanos(cost.cached_read_usd),
            cache_write_nanodollars: nanos(cost.cache_write_usd),
            output_nanodollars: nanos(cost.output_usd),
            reasoning_nanodollars: nanos(cost.reasoning_usd),
            cache_savings_nanodollars: nanos(cost.cache_savings_usd),
            pricing_known: cost.pricing_known,
        }
    }
}

impl From<TurnCost> for CostBreakdown {
    fn from(cost: TurnCost) -> Self {
        let usd = |nanos: u64| nanos as f64 / 1e9;
        Self {
            input_usd: usd(cost.input_nanodollars),
            cached_read_usd: usd(cost.cached_read_nanodollars),
            cache_write_usd: usd(cost.cache_write_nanodollars),
            output_usd: usd(cost.output_nanodollars),
            reasoning_usd: usd(cost.reasoning_nanodollars),
            total_usd: cost.total_microdollars as f64 / 1e6,
            cache_savings_usd: usd(cost.cache_savings_nanodollars),
            cost_microdollars: i64::try_from(cost.total_microdollars).unwrap_or(i64::MAX),
            pricing_known: cost.pricing_known,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PricingEntry {
    pub model_pattern: String,
    pub pricing: ModelPricing,
}

pub struct PricingRegistry {
    catalog: ModelCatalog,
    overrides: RwLock<HashMap<String, ModelPricing>>,
}

impl Default for PricingRegistry {
    fn default() -> Self {
        Self::with_builtin_defaults()
    }
}

impl PricingRegistry {
    pub fn with_builtin_defaults() -> Self {
        Self::from_catalog(ModelCatalog::with_builtin_defaults())
    }

    pub fn from_catalog(catalog: ModelCatalog) -> Self {
        Self {
            catalog,
            overrides: RwLock::new(HashMap::new()),
        }
    }

    pub fn catalog(&self) -> &ModelCatalog {
        &self.catalog
    }

    pub fn register(&self, model_pattern: impl Into<String>, pricing: ModelPricing) {
        let key = model_pattern
            .into()
            .trim()
            .trim_end_matches('*')
            .to_ascii_lowercase();
        if key.is_empty() {
            return;
        }
        let mut guard = self.overrides.write().unwrap_or_else(|e| e.into_inner());
        guard.insert(key, pricing);
    }

    pub fn lookup(&self, provider_id: &str, model: &str) -> Option<ModelPricing> {
        let norm_provider = provider_id.trim().to_ascii_lowercase();
        let norm_model = model.trim().to_ascii_lowercase();
        let scoped_key = format!("{norm_provider}:{norm_model}");
        let stripped = norm_model
            .rsplit_once('/')
            .map(|(_, tail)| tail)
            .unwrap_or(&norm_model);

        {
            let guard = self.overrides.read().unwrap_or_else(|e| e.into_inner());
            if !guard.is_empty() {
                if let Some(p) = guard.get(&scoped_key) {
                    return Some(*p);
                }
                if let Some(p) = guard.get(&norm_model) {
                    return Some(*p);
                }
                if let Some(p) = guard.get(stripped) {
                    return Some(*p);
                }
                let mut best: Option<(usize, ModelPricing)> = None;
                for (pattern, pricing) in guard.iter() {
                    if (scoped_key.starts_with(pattern)
                        || norm_model.starts_with(pattern)
                        || stripped.starts_with(pattern))
                        && best.is_none_or(|(len, _)| pattern.len() > len)
                    {
                        best = Some((pattern.len(), *pricing));
                    }
                }
                if let Some((_, p)) = best {
                    return Some(p);
                }
            }
        }

        let provider_hint = if norm_provider.is_empty() {
            None
        } else {
            Some(provider_id)
        };
        let resolved = self.catalog.resolve_model(provider_hint, model);
        resolved.pricing
    }

    /// Returns what one request cost.
    pub fn calculate(&self, provider_id: &str, model: &str, usage: &TokenUsage) -> CostBreakdown {
        match self.lookup(provider_id, model) {
            Some(pricing) => pricing.calculate(usage),
            None => CostBreakdown::default(),
        }
    }

    pub fn list(&self) -> Vec<PricingEntry> {
        let mut combined: BTreeMap<String, ModelPricing> = BTreeMap::new();
        for model in self.catalog.all_models() {
            if let Some(pricing) = model.pricing {
                combined.insert(format!("{}:{}", model.provider, model.id), pricing);
            }
        }
        let guard = self.overrides.read().unwrap_or_else(|e| e.into_inner());
        for (k, v) in guard.iter() {
            combined.insert(k.clone(), *v);
        }
        combined
            .into_iter()
            .map(|(model_pattern, pricing)| PricingEntry {
                model_pattern,
                pricing,
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::{ModelPatch, PricingPatch};

    #[test]
    fn pricing_registry_reads_catalog_and_avoids_double_billing_cached_tokens() {
        let reg = PricingRegistry::with_builtin_defaults();
        let usage = TokenUsage {
            input_tokens: 1_000_000,
            cached_read_tokens: 800_000,
            cache_write_tokens: 100_000,
            output_tokens: 100_000,
            ..TokenUsage::default()
        };
        let cost = reg.calculate("anthropic", "claude-sonnet-4-5-20250929", &usage);
        assert!(cost.pricing_known);
        assert_eq!(cost.cost_microdollars, 2_415_000);
        assert!((cost.cache_savings_usd - 2.16).abs() < 1e-6);

        let opus46 = reg.lookup("anthropic", "claude-opus-4-6").unwrap();
        assert_eq!(opus46.input_per_mtok_usd, 5.0);
        assert_eq!(opus46.output_per_mtok_usd, 25.0);

        let opus5 = reg.lookup("anthropic", "claude-opus-5").unwrap();
        assert_eq!(opus5.input_per_mtok_usd, 5.0);
        assert_eq!(opus5.output_per_mtok_usd, 25.0);

        let opus55 = reg.lookup("anthropic", "claude-opus-5-5").unwrap();
        assert_eq!(opus55.input_per_mtok_usd, 4.0);
        assert_eq!(opus55.output_per_mtok_usd, 20.0);

        let opus56 = reg.lookup("anthropic", "claude-opus-5-6").unwrap();
        assert_eq!(opus56.input_per_mtok_usd, 4.0);
        assert_eq!(opus56.cached_read_per_mtok_usd, 0.20);

        let sonnet56 = reg.lookup("anthropic", "claude-sonnet-5-6").unwrap();
        assert_eq!(sonnet56.input_per_mtok_usd, 2.0);
        assert_eq!(sonnet56.cached_read_per_mtok_usd, 0.10);

        let fable52 = reg.lookup("anthropic", "claude-fable-5-2").unwrap();
        assert_eq!(fable52.input_per_mtok_usd, 8.0);
        assert_eq!(fable52.cached_read_per_mtok_usd, 0.20);

        let c5 = reg.calculate("anthropic", "claude-sonnet-5-5", &usage);
        assert!(c5.pricing_known);
        assert_eq!(c5.cost_microdollars, 1_530_000);

        let gpt6 = reg.calculate("openai", "gpt-6-luna", &usage);
        assert!(gpt6.pricing_known);
        assert_eq!(gpt6.cost_microdollars, 136_000);
        let short = TokenUsage {
            input_tokens: 100_000,
            cached_read_tokens: 80_000,
            cache_write_tokens: 10_000,
            output_tokens: 10_000,
            ..TokenUsage::default()
        };
        let gpt6 = reg.calculate("openai", "gpt-6-luna", &short);
        assert_eq!(gpt6.cost_microdollars, 8_050);

        let gem4 = reg.calculate("gemini", "gemini-4-hydrogen", &usage);
        assert!(gem4.pricing_known);

        let ds4 = reg.calculate("deepseek", "deepseek-flash", &usage);
        assert!(ds4.pricing_known);

        let local_cost = reg.calculate("ollama", "deepseek-v4-pro:8b", &usage);
        assert!(local_cost.pricing_known);
        assert_eq!(local_cost.cost_microdollars, 0);

        reg.register(
            "ollama:deepseek-v4-pro:8b",
            ModelPricing {
                input_per_mtok_usd: 1.0,
                cached_read_per_mtok_usd: 0.1,
                output_per_mtok_usd: 2.0,
                ..ModelPricing::FREE
            },
        );
        let override_cost = reg.calculate("ollama", "deepseek-v4-pro:8b", &usage);
        assert!(override_cost.cost_microdollars > 0);
    }

    #[test]
    fn tokens_written_for_an_hour_cost_the_one_hour_price() {
        let reg = PricingRegistry::with_builtin_defaults();
        let usage = TokenUsage {
            input_tokens: 30_000,
            cache_write_tokens: 30_000,
            cache_write_1h_tokens: 20_000,
            ..TokenUsage::default()
        };
        let cost = reg.calculate("anthropic", "claude-opus-5-6", &usage);
        assert_eq!(cost.cost_microdollars, 50_000 + 160_000);
        let unstated = ModelPricing {
            cache_write_per_mtok_usd: 5.0,
            ..ModelPricing::FREE
        };
        assert_eq!(unstated.calculate(&usage).cost_microdollars, 150_000);

        let anthropic = ModelCatalog::with_builtin_defaults()
            .provider("anthropic")
            .unwrap();
        for (id, model) in &anthropic.models {
            let p = model.pricing.unwrap();
            let twice_the_input = Some(p.input_per_mtok_usd * 2.0);
            assert_eq!(p.cache_write_1h_per_mtok_usd, twice_the_input, "{id}");
        }
    }

    #[test]
    fn another_input_price_replaces_the_dearer_prices_that_belonged_to_the_old_one() {
        let pricing = |stated: &str| {
            let catalog = ModelCatalog::with_builtin_defaults();
            let layer = format!(
                r#"{{"providers":{{"anthropic":{{"models":{{"claude-haiku-5-5":{{"pricing":{stated}}}}}}}}}}}"#
            );
            catalog.merge_json_str(&layer).unwrap();
            let info = catalog.resolve_model(Some("anthropic"), "claude-haiku-5-5");
            info.pricing.unwrap()
        };
        let listed = pricing("{}");
        assert!(listed.long_prompt.is_some());
        assert_eq!(pricing(r#"{"input": 0.1}"#), listed);

        let own = pricing(r#"{"input": 0, "output": 0, "cache_read": 0, "cache_write": 0}"#);
        assert_eq!(own.long_prompt, None);
        assert_eq!(own.cache_write_1h_per_mtok_usd, None);
        let long =
            r#"{"input": 0.2, "long_prompt": {"above_input_tokens": 5, "input": 1, "output": 2}}"#;
        assert_eq!(pricing(long).long_prompt.unwrap().above_input_tokens, 5);
    }

    #[test]
    fn a_long_prompt_costs_its_own_price_for_the_whole_request() {
        let reg = PricingRegistry::with_builtin_defaults();
        let usage = TokenUsage {
            input_tokens: 100_000,
            cached_read_tokens: 60_000,
            cache_write_tokens: 40_000,
            output_tokens: 1_000,
            ..TokenUsage::default()
        };
        let cost = |model: &str, usage: &TokenUsage| {
            reg.calculate("anthropic", model, usage).cost_microdollars
        };
        assert_eq!(cost("claude-haiku-5-5", &usage), 600 + 5_000 + 500);
        let longer = TokenUsage {
            input_tokens: 110_000,
            cached_read_tokens: 70_000,
            ..usage
        };
        assert_eq!(cost("claude-haiku-5-5", &longer), 3_500 + 25_000 + 2_500);
        assert_eq!(
            cost("claude-opus-5-6", &longer),
            14_000 + 200_000 + 20_000,
            "a model with one price keeps it"
        );
    }

    #[test]
    fn cached_tokens_cost_as_much_as_input_unless_a_price_says_otherwise() {
        let read = |raw: &str| serde_json::from_str::<ModelPricing>(raw).unwrap();
        let usage = TokenUsage {
            input_tokens: 1_000_000,
            cached_read_tokens: 600_000,
            cache_write_tokens: 400_000,
            ..TokenUsage::default()
        };
        let short = read(r#"{"input": 3.0, "output": 15.0}"#);
        assert_eq!(short.calculate(&usage).cost_microdollars, 3_000_000);
        assert_eq!(short.calculate(&usage).cache_savings_usd, 0.0);
        let stated = read(r#"{"input": 3.0, "output": 15.0, "cache_read": 0, "cache_write": 0}"#);
        assert_eq!(stated.calculate(&usage).cost_microdollars, 0);
        let again = read(&serde_json::to_string(&short).unwrap());
        assert_eq!(again, short);

        let catalog = ModelCatalog::with_builtin_defaults();
        for model in catalog.all_models() {
            let Some(pricing) = model.pricing else {
                continue;
            };
            let free = pricing.input_per_mtok_usd == 0.0;
            assert!(
                free || pricing.cached_read_per_mtok_usd > 0.0,
                "{}/{}",
                model.provider,
                model.id
            );
        }
    }

    #[test]
    fn pricing_registry_reflects_live_catalog_upserts() {
        let cat = ModelCatalog::with_builtin_defaults();
        let reg = PricingRegistry::from_catalog(cat.clone());
        cat.upsert_model(
            "anthropic",
            "claude-opus-5-5",
            ModelPatch {
                pricing: Some(PricingPatch {
                    input: Some(2.5),
                    ..PricingPatch::default()
                }),
                ..ModelPatch::default()
            },
        );
        let p = reg.lookup("anthropic", "claude-opus-5-5").unwrap();
        assert_eq!(p.input_per_mtok_usd, 2.5);
        assert_eq!(p.output_per_mtok_usd, 20.0);
    }
}
