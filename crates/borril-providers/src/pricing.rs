use crate::catalog::ModelCatalog;
use borril_kernel::TokenUsage;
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
    pub output_per_mtok_usd: f64,
    pub reasoning_per_mtok_usd: Option<f64>,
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
    #[serde(alias = "reasoning")]
    reasoning_per_mtok_usd: Option<f64>,
}

impl From<StatedPricing> for ModelPricing {
    fn from(stated: StatedPricing) -> Self {
        let input = stated.input_per_mtok_usd;
        Self {
            input_per_mtok_usd: input,
            cached_read_per_mtok_usd: stated.cached_read_per_mtok_usd.unwrap_or(input),
            cache_write_per_mtok_usd: stated.cache_write_per_mtok_usd.unwrap_or(input),
            output_per_mtok_usd: stated.output_per_mtok_usd,
            reasoning_per_mtok_usd: stated.reasoning_per_mtok_usd,
        }
    }
}

impl ModelPricing {
    pub const FREE: Self = Self {
        input_per_mtok_usd: 0.0,
        cached_read_per_mtok_usd: 0.0,
        cache_write_per_mtok_usd: 0.0,
        output_per_mtok_usd: 0.0,
        reasoning_per_mtok_usd: Some(0.0),
    };

    pub fn calculate(&self, usage: &TokenUsage) -> CostBreakdown {
        let uncached_in = usage.uncached_input_tokens() as f64;
        let cached_read = usage.cached_read_tokens as f64;
        let cache_write = usage.cache_write_tokens as f64;
        let output = usage.output_tokens as f64;
        let reasoning = usage.reasoning_tokens as f64;

        let input_usd = (uncached_in / 1_000_000.0) * self.input_per_mtok_usd;
        let cached_read_usd = (cached_read / 1_000_000.0) * self.cached_read_per_mtok_usd;
        let cache_write_usd = (cache_write / 1_000_000.0) * self.cache_write_per_mtok_usd;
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
            reasoning_tokens: 0,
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
        assert_eq!(gpt6.cost_microdollars, 80_500);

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
                cache_write_per_mtok_usd: 1.0,
                output_per_mtok_usd: 2.0,
                reasoning_per_mtok_usd: None,
            },
        );
        let override_cost = reg.calculate("ollama", "deepseek-v4-pro:8b", &usage);
        assert!(override_cost.cost_microdollars > 0);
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
