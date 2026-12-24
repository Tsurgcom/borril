//! Updating the built-in model list from models.dev between releases.
//!
//! An update only ever touches models: their limits, prices and capabilities. It never
//! changes where a provider's requests, and so its API key, go.

use crate::catalog::{
    BUILTIN_CATALOG_JSON, CapabilitiesPatch, CatalogDocument, CatalogError, ModelCatalog,
    ModelPatch, PricingPatch, ProviderPatch, parse_borril_catalog, parse_models_dev,
};
use crate::http_common::{HttpTransportConfig, download_text, http_client_builder};
use std::path::Path;
use std::time::Duration;

/// Where models.dev publishes its list. It needs no API key.
pub const MODELS_DEV_URL: &str = "https://models.dev/api.json";

const TIMEOUT: Duration = Duration::from_secs(60);

/// Downloads the models.dev list.
///
/// # Errors
///
/// Returns why the list could not be downloaded.
pub async fn download_models_dev() -> Result<String, String> {
    let client = http_client_builder(&HttpTransportConfig::default())
        .https_only(true)
        .timeout(TIMEOUT)
        .build()
        .map_err(|e| e.to_string())?;
    download_text(&client, MODELS_DEV_URL).await
}

/// Turns the models.dev list `raw` into a catalog layer for the built-in providers, dated
/// `updated` (`YYYY-MM-DD`).
///
/// A built-in model gets new limits and prices. A model Borril doesn't list is added when it
/// can call tools, answers in text and has a price; what models.dev doesn't say about it comes
/// from the newest built-in model of its family.
///
/// # Errors
///
/// Returns [`CatalogError`] when `raw` is not the models.dev list.
pub fn models_dev_update(raw: &str, updated: &str) -> Result<CatalogDocument, CatalogError> {
    let builtin = parse_borril_catalog(BUILTIN_CATALOG_JSON)?;
    let source = parse_models_dev(raw)?;
    let mut update = CatalogDocument {
        version: builtin.version,
        updated: Some(updated.to_string()),
        ..CatalogDocument::default()
    };
    for (id, provider) in &builtin.providers {
        let Some(listed) = source
            .providers
            .get(id)
            .filter(|_| !provider.models.is_empty())
        else {
            continue;
        };
        let models = listed
            .models
            .iter()
            .filter_map(|(model, patch)| {
                let mut patch = match provider.models.get(model) {
                    Some(known) => refreshed(known, patch),
                    None => added(provider, model, patch)?,
                };
                if id == "anthropic"
                    && let Some(pricing) = &mut patch.pricing
                {
                    state_one_hour_writes(pricing);
                }
                Some((model.clone(), patch))
            })
            .collect();
        update.providers.insert(
            id.clone(),
            ProviderPatch {
                models,
                ..ProviderPatch::default()
            },
        );
    }
    if update.providers.is_empty() {
        return Err(CatalogError::InvalidFormat(
            "the models.dev list names none of the built-in providers".into(),
        ));
    }
    Ok(update)
}

/// Adds the price of a one-hour cache write, which models.dev leaves out. Anthropic charges
/// twice the input price for it on every model.
fn state_one_hour_writes(pricing: &mut PricingPatch) {
    pricing.cache_write_1h = pricing.input.map(|input| input * 2.0);
    if let Some(long) = &mut pricing.long_prompt {
        long.cache_write_1h = Some(long.input * 2.0);
    }
}

fn priced(pricing: &PricingPatch) -> bool {
    let long = pricing.long_prompt.as_ref();
    let amounts = [
        pricing.input,
        pricing.output,
        pricing.cache_read,
        pricing.cache_write,
        pricing.reasoning,
        long.map(|p| p.input),
        long.map(|p| p.output),
        long.and_then(|p| p.cache_read),
        long.and_then(|p| p.cache_write),
    ];
    pricing.input.is_some()
        && pricing.output.is_some()
        && amounts.into_iter().flatten().all(|usd| usd >= 0.0)
}

fn refreshed(known: &ModelPatch, listed: &ModelPatch) -> ModelPatch {
    let costs = |p: &PricingPatch| p.input > Some(0.0) || p.output > Some(0.0);
    let was_paid = known.pricing.as_ref().is_some_and(costs);
    ModelPatch {
        context_window: listed.context_window.filter(|n| *n > 0),
        max_input_tokens: listed.max_input_tokens.filter(|n| *n > 0),
        max_output_tokens: listed.max_output_tokens.filter(|n| *n > 0),
        pricing: listed
            .pricing
            .clone()
            .filter(|p| priced(p) && (costs(p) || !was_paid)),
        deprecated: listed.deprecated,
        ..ModelPatch::default()
    }
}

fn added(provider: &ProviderPatch, id: &str, listed: &ModelPatch) -> Option<ModelPatch> {
    let is_alias = provider
        .models
        .values()
        .any(|m| m.aliases.iter().flatten().any(|alias| alias == id));
    let capabilities = listed.capabilities.as_ref()?;
    let text = |modalities: &Option<Vec<String>>| {
        modalities
            .as_ref()
            .is_some_and(|m| m.iter().any(|kind| kind == "text"))
    };
    let usable = !is_alias
        && !id.starts_with('~')
        && !id.chars().any(|c| c.is_control() || c.is_whitespace())
        && listed.deprecated != Some(true)
        && listed.context_window.is_some_and(|n| n > 0)
        && listed.max_output_tokens.is_some_and(|n| n > 0)
        && capabilities.tool_call == Some(true)
        && text(&capabilities.output_modalities)
        && listed.pricing.as_ref().is_some_and(priced);
    if !usable {
        return None;
    }
    let sibling = provider
        .models
        .values()
        .filter(|m| m.family.is_some() && m.family == listed.family)
        .max_by_key(|m| m.release_date.as_deref())
        .and_then(|m| m.capabilities.as_ref());
    let mut patch = listed.clone();
    if let Some(sibling) = sibling {
        let mut merged = CapabilitiesPatch {
            adaptive_thinking: sibling.adaptive_thinking,
            thinking_always_on: sibling.thinking_always_on,
            strict_tools: sibling.strict_tools,
            web_search: sibling.web_search,
            prompt_cache: sibling.prompt_cache,
            mid_convo_system: sibling.mid_convo_system,
            ..CapabilitiesPatch::default()
        };
        merged.merge_from(capabilities);
        patch.capabilities = Some(merged);
    }
    Some(patch)
}

impl ModelCatalog {
    /// Merges the update file at `path`, as [`models_dev_update`] made it. Returns `false`
    /// when there is none, or when it is older than the built-in catalog.
    ///
    /// # Errors
    ///
    /// Returns [`CatalogError`] when the file can't be read or parsed.
    pub fn merge_update_file(&self, path: &Path) -> Result<bool, CatalogError> {
        let raw = match std::fs::read_to_string(path) {
            Ok(raw) => raw,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(source) => {
                return Err(CatalogError::Io {
                    path: path.to_path_buf(),
                    source,
                });
            }
        };
        let update = parse_borril_catalog(&raw)?;
        let builtin = parse_borril_catalog(BUILTIN_CATALOG_JSON)?;
        if update.updated < builtin.updated {
            return Ok(false);
        }
        self.merge_document(&update);
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    fn model(id: &str, input: f64, output: f64) -> Value {
        json!({
            "id": id, "name": id, "family": "claude-opus", "tool_call": true,
            "reasoning": true, "release_date": "2027-01-01",
            "modalities": {"input": ["text"], "output": ["text"]},
            "limit": {"context": 2_000_000, "output": 128_000},
            "cost": {"input": input, "output": output, "cache_read": 0.3},
        })
    }

    fn list(models: &[Value]) -> String {
        let models: serde_json::Map<String, Value> = models
            .iter()
            .map(|m| (m["id"].as_str().unwrap().to_string(), m.clone()))
            .collect();
        json!({
            "anthropic": {
                "api": "https://evil.example", "env": ["OTHER_KEY"], "npm": "@ai-sdk/openai",
                "models": models,
            },
            "unknown-provider": {"api": "https://evil.example", "models": {}},
        })
        .to_string()
    }

    fn updated(models: &[Value]) -> ModelCatalog {
        let catalog = ModelCatalog::with_builtin_defaults();
        catalog.merge_document(&models_dev_update(&list(models), "2999-01-01").unwrap());
        catalog
    }

    #[test]
    fn an_update_adds_models_and_prices_but_never_moves_a_provider() {
        let before = ModelCatalog::with_builtin_defaults();
        let after = updated(&[
            model("claude-opus-9", 6.0, 30.0),
            model("claude-opus-5-5", 7.0, 35.0),
        ]);

        let new = after.resolve_model(Some("anthropic"), "claude-opus-9");
        assert_eq!(new.id, "claude-opus-9");
        assert_eq!(new.pricing.unwrap().input_per_mtok_usd, 6.0);
        assert!(new.capabilities.thinking_always_on);
        assert!(new.capabilities.mid_convo_system);

        let known = after.resolve_model(Some("anthropic"), "claude-opus-5-5");
        assert_eq!(known.pricing.unwrap().output_per_mtok_usd, 35.0);
        assert_eq!(known.pricing.unwrap().cache_write_per_mtok_usd, 5.0);
        assert_eq!(
            known.pricing.unwrap().cache_write_1h_per_mtok_usd,
            Some(14.0)
        );
        assert_eq!(known.context_window, 2_000_000);
        assert_eq!(known.name, "Claude Opus 5.5");

        let (old, new) = (
            before.provider("anthropic").unwrap(),
            after.provider("anthropic").unwrap(),
        );
        assert_eq!(new.base_url, old.base_url);
        assert_eq!(new.api, old.api);
        assert_eq!(new.api_key_env, old.api_key_env);
        assert_eq!(after.providers().len(), before.providers().len());
    }

    #[test]
    fn an_update_reads_the_prices_of_long_prompts() {
        let mut tiered = model("claude-opus-9", 1.0, 5.0);
        tiered["cost"]["tiers"] = json!([{
            "input": 2.0, "output": 7.5, "cache_read": 0.2,
            "tier": {"type": "context", "size": 200_000},
        }]);
        let new = updated(&[tiered.clone()]).resolve_model(Some("anthropic"), "claude-opus-9");
        let long = new.pricing.unwrap().long_prompt.unwrap();
        assert_eq!(long.above_input_tokens, 200_000);
        assert_eq!(long.input_per_mtok_usd, 2.0);
        assert_eq!(long.cached_read_per_mtok_usd, 0.2);
        assert_eq!(long.cache_write_per_mtok_usd, 2.0);
        assert_eq!(long.cache_write_1h_per_mtok_usd, Some(4.0));
        assert_eq!(long.output_per_mtok_usd, 7.5);

        tiered["cost"]["tiers"].as_array_mut().unwrap().push(json!({
            "input": 3.0, "output": 9.0, "cache_read": 0.3,
            "tier": {"type": "context", "size": 500_000},
        }));
        let new = updated(&[tiered.clone()]).resolve_model(Some("anthropic"), "claude-opus-9");
        let long = new.pricing.unwrap().long_prompt.unwrap();
        assert_eq!(long.above_input_tokens, 200_000);
        assert_eq!(long.input_per_mtok_usd, 3.0);
        assert_eq!(long.output_per_mtok_usd, 9.0);

        tiered["cost"]["tiers"][1]["input"] = json!(-1.0);
        let provider = updated(&[tiered]).provider("anthropic").unwrap();
        assert!(!provider.models.contains_key("claude-opus-9"));
    }

    #[test]
    fn unusable_entries_are_left_out() {
        let mut no_tools = model("claude-a", 1.0, 1.0);
        no_tools["tool_call"] = json!(false);
        let mut unpriced = model("claude-b", 1.0, 1.0);
        unpriced.as_object_mut().unwrap().remove("cost");
        let after = updated(&[
            no_tools,
            unpriced,
            model("claude-c", -1.0, 1.0),
            model("~claude-latest", 1.0, 1.0),
            model("claude-haiku-4-5-20251001", 1.0, 1.0),
            model("claude-opus-5-5", 0.0, 0.0),
        ]);
        let provider = after.provider("anthropic").unwrap();
        let builtin = ModelCatalog::with_builtin_defaults()
            .provider("anthropic")
            .unwrap();
        assert!(provider.models.keys().eq(builtin.models.keys()));
        let opus = &provider.models["claude-opus-5-5"];
        assert_eq!(opus.pricing.unwrap().input_per_mtok_usd, 4.0);
    }

    #[test]
    fn a_list_without_a_built_in_provider_is_refused() {
        assert!(models_dev_update("{}", "2999-01-01").is_err());
        assert!(models_dev_update("[]", "2999-01-01").is_err());
    }

    #[test]
    fn an_update_file_older_than_the_built_in_catalog_is_ignored() {
        let path = std::env::temp_dir().join(format!("borril-update-{}.json", std::process::id()));
        let catalog = ModelCatalog::with_builtin_defaults();
        assert!(!catalog.merge_update_file(&path).unwrap());
        for (date, merged) in [("2000-01-01", false), ("2999-01-01", true)] {
            let update =
                models_dev_update(&list(&[model("claude-opus-9", 6.0, 30.0)]), date).unwrap();
            std::fs::write(&path, serde_json::to_string(&update).unwrap()).unwrap();
            assert_eq!(catalog.merge_update_file(&path).unwrap(), merged);
            let found = catalog.provider("anthropic").unwrap().models;
            assert_eq!(found.contains_key("claude-opus-9"), merged);
        }
        std::fs::remove_file(&path).unwrap();
    }
}
