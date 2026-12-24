use crate::pricing::{LongPromptPricing, ModelPricing};
use crate::{
    AnthropicConfig, AnthropicMessagesProvider, CacheMode, ModelProvider, OpenAiCompatConfig,
    OpenAiCompatProvider, OpenAiResponsesConfig, OpenAiResponsesProvider, ProviderError,
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock, RwLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use thiserror::Error;

pub(crate) const BUILTIN_CATALOG_JSON: &str = include_str!("../data/models.default.json");

pub(crate) const DEFAULT_ANTHROPIC_BASE_URL: &str = "https://api.anthropic.com";
pub(crate) const DEFAULT_ANTHROPIC_API_VERSION: &str = "2026-10-21";
pub(crate) const DEFAULT_OPENAI_BASE_URL: &str = "https://api.openai.com/v1";

/// Provider API-key environment variables allowed by default for host-registered providers.
///
/// Daemons should merge catalog provider `api_key_env` entries with this list rather than
/// keeping their own copy.
pub const DEFAULT_ALLOWED_API_KEY_ENVS: &[&str] = &[
    "ANTHROPIC_API_KEY",
    "OPENAI_API_KEY",
    "GEMINI_API_KEY",
    "GOOGLE_API_KEY",
    "DEEPSEEK_API_KEY",
    "OPENROUTER_API_KEY",
    "GROQ_API_KEY",
    "MISTRAL_API_KEY",
    "XAI_API_KEY",
    "TOGETHER_API_KEY",
    "FIREWORKS_API_KEY",
    "COHERE_API_KEY",
    "PERPLEXITY_API_KEY",
    "CEREBRAS_API_KEY",
];

/// Provider base-URL origins allowed by default alongside [`DEFAULT_ALLOWED_API_KEY_ENVS`].
///
/// Daemons should merge catalog provider `base_url` entries with this list rather than
/// keeping their own copy.
pub const DEFAULT_ALLOWED_API_KEY_BASE_URLS: &[&str] = &[
    "https://api.anthropic.com",
    "https://api.openai.com",
    "https://generativelanguage.googleapis.com",
    "https://api.deepseek.com",
    "https://openrouter.ai",
    "https://api.groq.com",
    "https://api.mistral.ai",
    "https://api.x.ai",
    "https://api.together.xyz",
    "https://api.fireworks.ai",
    "https://api.cohere.com",
    "https://api.perplexity.ai",
    "https://api.cerebras.ai",
];

fn default_context_window() -> u32 {
    128_000
}

fn default_max_output_tokens() -> u32 {
    16_384
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ProviderApi {
    #[serde(rename = "anthropic_messages", alias = "anthropic")]
    AnthropicMessages,
    #[serde(rename = "openai_responses", alias = "openai")]
    OpenAiResponses,
    #[serde(
        rename = "openai_chat",
        alias = "openai_compat",
        alias = "openai_completions"
    )]
    OpenAiChat,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ModelCapabilities {
    pub reasoning: bool,
    pub reasoning_efforts: Vec<String>,
    pub adaptive_thinking: bool,
    pub thinking_always_on: bool,
    /// The inputs the model accepts, or `None` when neither its entry nor its provider's
    /// defaults say.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub input_modalities: Option<Vec<String>>,
    pub output_modalities: Vec<String>,
    pub tool_call: bool,
    /// Whether the model follows a JSON schema for its answer, or `None` when neither its
    /// entry nor its provider's defaults say.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub structured_output: Option<bool>,
    pub strict_tools: bool,
    /// Whether the provider can run a web search for the model with its own search tool,
    /// through [`ModelProvider::web_search`](crate::ModelProvider::web_search).
    pub web_search: bool,
    pub prompt_cache: bool,
    pub mid_convo_system: bool,
    pub temperature: Option<bool>,
    pub interleaved_reasoning_field: Option<String>,
}

impl Default for ModelCapabilities {
    fn default() -> Self {
        Self {
            reasoning: false,
            reasoning_efforts: Vec::new(),
            adaptive_thinking: false,
            thinking_always_on: false,
            input_modalities: None,
            output_modalities: vec!["text".into()],
            tool_call: true,
            structured_output: None,
            strict_tools: false,
            web_search: false,
            prompt_cache: false,
            mid_convo_system: true,
            temperature: None,
            interleaved_reasoning_field: None,
        }
    }
}

impl ModelCapabilities {
    pub fn supports_vision(&self) -> bool {
        self.input_modalities
            .as_ref()
            .is_none_or(|modalities| modalities.iter().any(|m| m.eq_ignore_ascii_case("image")))
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ModelInfo {
    pub id: String,
    pub provider: String,
    pub name: String,
    pub family: Option<String>,
    pub aliases: Vec<String>,
    pub context_window: u32,
    /// The most prompt tokens the provider accepts, when it is smaller than the context window.
    pub max_input_tokens: Option<u32>,
    pub max_output_tokens: u32,
    pub pricing: Option<ModelPricing>,
    pub capabilities: ModelCapabilities,
    pub knowledge_cutoff: Option<String>,
    pub release_date: Option<String>,
    pub deprecated: bool,
    pub known: bool,
    pub extra: Value,
}

impl ModelInfo {
    /// Returns the most prompt tokens a request may carry: the context window, or the provider's
    /// smaller input limit when it has one.
    pub fn input_window(&self) -> u32 {
        self.max_input_tokens
            .map_or(self.context_window, |limit| limit.min(self.context_window))
    }

    /// Returns whether a request may ask the provider for strict JSON-schema output: false only
    /// when the catalog lists the model with `structured_output` set to false.
    pub fn accepts_output_schema(&self) -> bool {
        !self.known || self.capabilities.structured_output != Some(false)
    }

    /// Returns whether a request may send the model images: false only when the catalog lists
    /// the model with input modalities that leave out `image`.
    pub fn accepts_images(&self) -> bool {
        !self.known || self.capabilities.supports_vision()
    }
}

impl Default for ModelInfo {
    fn default() -> Self {
        Self {
            id: String::new(),
            provider: String::new(),
            name: String::new(),
            family: None,
            aliases: Vec::new(),
            context_window: default_context_window(),
            max_input_tokens: None,
            max_output_tokens: default_max_output_tokens(),
            pricing: None,
            capabilities: ModelCapabilities::default(),
            knowledge_cutoff: None,
            release_date: None,
            deprecated: false,
            known: false,
            extra: Value::Null,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ProviderInfo {
    pub id: String,
    #[serde(default)]
    pub name: Option<String>,
    pub api: ProviderApi,
    #[serde(default)]
    pub base_url: String,
    #[serde(default)]
    pub base_url_env: Vec<String>,
    #[serde(default)]
    pub api_key_env: Vec<String>,
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    #[serde(default)]
    pub options: Map<String, Value>,
    #[serde(default)]
    pub model_defaults: Option<ModelPatch>,
    #[serde(default)]
    pub models: BTreeMap<String, ModelInfo>,
}

impl ProviderInfo {
    pub fn option_bool(&self, key: &str) -> Option<bool> {
        self.options.get(key).and_then(Value::as_bool)
    }

    pub fn option_str(&self, key: &str) -> Option<&str> {
        self.options.get(key).and_then(Value::as_str)
    }

    pub fn option_u64(&self, key: &str) -> Option<u64> {
        self.options.get(key).and_then(Value::as_u64)
    }

    pub fn cache_mode(&self) -> CacheMode {
        match self
            .option_str("cache_mode")
            .and_then(parse_cache_mode_option)
        {
            Some(mode) => mode,
            None => match self.api {
                ProviderApi::AnthropicMessages => CacheMode::ExplicitBreakpoints,
                ProviderApi::OpenAiResponses | ProviderApi::OpenAiChat => CacheMode::ImplicitPrefix,
            },
        }
    }
}

fn parse_cache_mode_option(value: &str) -> Option<CacheMode> {
    match value {
        "ExplicitBreakpoints" | "explicit_breakpoints" => Some(CacheMode::ExplicitBreakpoints),
        "ExplicitHandle" | "explicit_handle" => Some(CacheMode::ExplicitHandle),
        "LocalSlot" | "local_slot" => Some(CacheMode::LocalSlot),
        _ => None,
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct PricingPatch {
    #[serde(alias = "input_per_mtok_usd")]
    pub input: Option<f64>,
    #[serde(alias = "output_per_mtok_usd")]
    pub output: Option<f64>,
    #[serde(alias = "cached_read_per_mtok_usd")]
    pub cache_read: Option<f64>,
    #[serde(alias = "cache_write_per_mtok_usd")]
    pub cache_write: Option<f64>,
    #[serde(alias = "cache_write_1h_per_mtok_usd")]
    pub cache_write_1h: Option<f64>,
    #[serde(alias = "reasoning_per_mtok_usd")]
    pub reasoning: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub long_prompt: Option<LongPromptPatch>,
}

/// The prices of a request whose prompt has more than `above_input_tokens` tokens. A layer
/// that states them replaces those of the layer below as a whole.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct LongPromptPatch {
    pub above_input_tokens: u32,
    #[serde(alias = "input_per_mtok_usd")]
    pub input: f64,
    #[serde(alias = "output_per_mtok_usd")]
    pub output: f64,
    #[serde(default, alias = "cached_read_per_mtok_usd")]
    pub cache_read: Option<f64>,
    #[serde(default, alias = "cache_write_per_mtok_usd")]
    pub cache_write: Option<f64>,
    #[serde(default, alias = "cache_write_1h_per_mtok_usd")]
    pub cache_write_1h: Option<f64>,
}

impl From<LongPromptPricing> for LongPromptPatch {
    fn from(p: LongPromptPricing) -> Self {
        Self {
            above_input_tokens: p.above_input_tokens,
            input: p.input_per_mtok_usd,
            output: p.output_per_mtok_usd,
            cache_read: Some(p.cached_read_per_mtok_usd),
            cache_write: Some(p.cache_write_per_mtok_usd),
            cache_write_1h: p.cache_write_1h_per_mtok_usd,
        }
    }
}

impl From<LongPromptPatch> for LongPromptPricing {
    fn from(p: LongPromptPatch) -> Self {
        Self {
            above_input_tokens: p.above_input_tokens,
            input_per_mtok_usd: p.input,
            cached_read_per_mtok_usd: p.cache_read.unwrap_or(p.input),
            cache_write_per_mtok_usd: p.cache_write.unwrap_or(p.input),
            cache_write_1h_per_mtok_usd: p.cache_write_1h,
            output_per_mtok_usd: p.output,
        }
    }
}

/// Returns the size where the first tier starts and the prices of the last. A model with more
/// than one is then counted too high between them, never too low.
fn first_size_and_last_prices<'a>(
    tiers: impl Iterator<Item = (u64, &'a Value)> + Clone,
) -> Option<(u64, &'a Value)> {
    let (size, _) = tiers.clone().min_by_key(|(size, _)| *size)?;
    let (_, prices) = tiers.max_by_key(|(size, _)| *size)?;
    Some((size, prices))
}

fn long_prompt_tier(cost: &Map<String, Value>) -> Option<LongPromptPatch> {
    let tiers = cost.get("tiers")?.as_array()?;
    let (size, tier) = first_size_and_last_prices(tiers.iter().filter_map(|tier| {
        let is_context = tier.pointer("/tier/type")?.as_str()? == "context";
        let size = tier.pointer("/tier/size")?.as_u64()?;
        is_context.then_some((size, tier))
    }))?;
    let usd = |key: &str| tier.get(key).and_then(Value::as_f64);
    Some(LongPromptPatch {
        above_input_tokens: size.try_into().ok()?,
        input: usd("input")?,
        output: usd("output")?,
        cache_read: usd("cache_read"),
        cache_write: usd("cache_write"),
        cache_write_1h: None,
    })
}

impl PricingPatch {
    /// Applies the prices `other` states. Another `input` price also drops the long-prompt and
    /// one-hour prices of this layer, which belong to the old one.
    pub fn merge_from(&mut self, other: &PricingPatch) {
        if other.input.is_some() {
            if other.input != self.input {
                self.long_prompt = None;
                self.cache_write_1h = None;
            }
            self.input = other.input;
        }
        if other.output.is_some() {
            self.output = other.output;
        }
        if other.cache_read.is_some() {
            self.cache_read = other.cache_read;
        }
        if other.cache_write.is_some() {
            self.cache_write = other.cache_write;
        }
        if other.cache_write_1h.is_some() {
            self.cache_write_1h = other.cache_write_1h;
        }
        if other.reasoning.is_some() {
            self.reasoning = other.reasoning;
        }
        if other.long_prompt.is_some() {
            self.long_prompt = other.long_prompt;
        }
    }

    pub fn from_model_pricing(p: ModelPricing) -> Self {
        Self {
            input: Some(p.input_per_mtok_usd),
            output: Some(p.output_per_mtok_usd),
            cache_read: Some(p.cached_read_per_mtok_usd),
            cache_write: Some(p.cache_write_per_mtok_usd),
            cache_write_1h: p.cache_write_1h_per_mtok_usd,
            reasoning: p.reasoning_per_mtok_usd,
            long_prompt: p.long_prompt.map(LongPromptPatch::from),
        }
    }

    pub fn to_model_pricing(&self) -> Option<ModelPricing> {
        let input = self.input?;
        let output = self.output.unwrap_or(0.0);
        Some(ModelPricing {
            input_per_mtok_usd: input,
            cached_read_per_mtok_usd: self.cache_read.unwrap_or(input),
            cache_write_per_mtok_usd: self.cache_write.unwrap_or(input),
            cache_write_1h_per_mtok_usd: self.cache_write_1h,
            output_per_mtok_usd: output,
            reasoning_per_mtok_usd: self.reasoning,
            long_prompt: self.long_prompt.map(LongPromptPricing::from),
        })
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct CapabilitiesPatch {
    pub reasoning: Option<bool>,
    pub reasoning_efforts: Option<Vec<String>>,
    pub adaptive_thinking: Option<bool>,
    pub thinking_always_on: Option<bool>,
    pub input_modalities: Option<Vec<String>>,
    pub output_modalities: Option<Vec<String>>,
    pub tool_call: Option<bool>,
    pub structured_output: Option<bool>,
    pub strict_tools: Option<bool>,
    pub web_search: Option<bool>,
    pub prompt_cache: Option<bool>,
    pub mid_convo_system: Option<bool>,
    pub temperature: Option<bool>,
    pub interleaved_reasoning_field: Option<String>,
}

impl CapabilitiesPatch {
    pub fn merge_from(&mut self, other: &CapabilitiesPatch) {
        if other.reasoning.is_some() {
            self.reasoning = other.reasoning;
        }
        if other.reasoning_efforts.is_some() {
            self.reasoning_efforts = other.reasoning_efforts.clone();
        }
        if other.adaptive_thinking.is_some() {
            self.adaptive_thinking = other.adaptive_thinking;
        }
        if other.thinking_always_on.is_some() {
            self.thinking_always_on = other.thinking_always_on;
        }
        if other.input_modalities.is_some() {
            self.input_modalities = other.input_modalities.clone();
        }
        if other.output_modalities.is_some() {
            self.output_modalities = other.output_modalities.clone();
        }
        if other.tool_call.is_some() {
            self.tool_call = other.tool_call;
        }
        if other.structured_output.is_some() {
            self.structured_output = other.structured_output;
        }
        if other.strict_tools.is_some() {
            self.strict_tools = other.strict_tools;
        }
        if other.web_search.is_some() {
            self.web_search = other.web_search;
        }
        if other.prompt_cache.is_some() {
            self.prompt_cache = other.prompt_cache;
        }
        if other.mid_convo_system.is_some() {
            self.mid_convo_system = other.mid_convo_system;
        }
        if other.temperature.is_some() {
            self.temperature = other.temperature;
        }
        if other.interleaved_reasoning_field.is_some() {
            self.interleaved_reasoning_field = other.interleaved_reasoning_field.clone();
        }
    }

    pub fn apply_to(&self, target: &mut ModelCapabilities) {
        if let Some(v) = self.reasoning {
            target.reasoning = v;
        }
        if let Some(ref v) = self.reasoning_efforts {
            target.reasoning_efforts = v.clone();
        }
        if let Some(v) = self.adaptive_thinking {
            target.adaptive_thinking = v;
        }
        if let Some(v) = self.thinking_always_on {
            target.thinking_always_on = v;
        }
        if let Some(ref v) = self.input_modalities {
            target.input_modalities = Some(v.clone());
        }
        if let Some(ref v) = self.output_modalities {
            target.output_modalities = v.clone();
        }
        if let Some(v) = self.tool_call {
            target.tool_call = v;
        }
        if let Some(v) = self.structured_output {
            target.structured_output = Some(v);
        }
        if let Some(v) = self.strict_tools {
            target.strict_tools = v;
        }
        if let Some(v) = self.web_search {
            target.web_search = v;
        }
        if let Some(v) = self.prompt_cache {
            target.prompt_cache = v;
        }
        if let Some(v) = self.mid_convo_system {
            target.mid_convo_system = v;
        }
        if let Some(v) = self.temperature {
            target.temperature = Some(v);
        }
        if let Some(ref v) = self.interleaved_reasoning_field {
            target.interleaved_reasoning_field = Some(v.clone());
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ModelPatch {
    pub id: Option<String>,
    pub name: Option<String>,
    pub family: Option<String>,
    pub aliases: Option<Vec<String>>,
    pub context_window: Option<u32>,
    pub max_input_tokens: Option<u32>,
    pub max_output_tokens: Option<u32>,
    pub pricing: Option<PricingPatch>,
    pub capabilities: Option<CapabilitiesPatch>,
    pub knowledge_cutoff: Option<String>,
    pub release_date: Option<String>,
    pub deprecated: Option<bool>,
    pub extra: Option<Value>,
}

impl ModelPatch {
    pub fn merge_from(&mut self, other: &ModelPatch) {
        if other.id.is_some() {
            self.id = other.id.clone();
        }
        if other.name.is_some() {
            self.name = other.name.clone();
        }
        if other.family.is_some() {
            self.family = other.family.clone();
        }
        if other.aliases.is_some() {
            self.aliases = other.aliases.clone();
        }
        if other.context_window.is_some() {
            self.context_window = other.context_window;
        }
        if other.max_input_tokens.is_some() {
            self.max_input_tokens = other.max_input_tokens;
        }
        if other.max_output_tokens.is_some() {
            self.max_output_tokens = other.max_output_tokens;
        }
        if let Some(ref p) = other.pricing {
            self.pricing
                .get_or_insert_with(PricingPatch::default)
                .merge_from(p);
        }
        if let Some(ref c) = other.capabilities {
            self.capabilities
                .get_or_insert_with(CapabilitiesPatch::default)
                .merge_from(c);
        }
        if other.knowledge_cutoff.is_some() {
            self.knowledge_cutoff = other.knowledge_cutoff.clone();
        }
        if other.release_date.is_some() {
            self.release_date = other.release_date.clone();
        }
        if other.deprecated.is_some() {
            self.deprecated = other.deprecated;
        }
        if let Some(ref extra) = other.extra {
            merge_json_values(self.extra.get_or_insert(Value::Null), extra);
        }
    }

    pub fn from_model_info(info: &ModelInfo) -> Self {
        Self {
            id: Some(info.id.clone()),
            name: Some(info.name.clone()),
            family: info.family.clone(),
            aliases: Some(info.aliases.clone()),
            context_window: Some(info.context_window),
            max_input_tokens: info.max_input_tokens,
            max_output_tokens: Some(info.max_output_tokens),
            pricing: info.pricing.map(PricingPatch::from_model_pricing),
            capabilities: Some(CapabilitiesPatch {
                reasoning: Some(info.capabilities.reasoning),
                reasoning_efforts: Some(info.capabilities.reasoning_efforts.clone()),
                adaptive_thinking: Some(info.capabilities.adaptive_thinking),
                thinking_always_on: Some(info.capabilities.thinking_always_on),
                input_modalities: info.capabilities.input_modalities.clone(),
                output_modalities: Some(info.capabilities.output_modalities.clone()),
                tool_call: Some(info.capabilities.tool_call),
                structured_output: info.capabilities.structured_output,
                strict_tools: Some(info.capabilities.strict_tools),
                web_search: Some(info.capabilities.web_search),
                prompt_cache: Some(info.capabilities.prompt_cache),
                mid_convo_system: Some(info.capabilities.mid_convo_system),
                temperature: info.capabilities.temperature,
                interleaved_reasoning_field: info.capabilities.interleaved_reasoning_field.clone(),
            }),
            knowledge_cutoff: info.knowledge_cutoff.clone(),
            release_date: info.release_date.clone(),
            deprecated: Some(info.deprecated),
            extra: if info.extra.is_null() {
                None
            } else {
                Some(info.extra.clone())
            },
        }
    }

    fn materialize(
        &self,
        provider_id: &str,
        model_id: &str,
        global_defaults: &ModelPatch,
        provider_defaults: Option<&ModelPatch>,
        known: bool,
    ) -> ModelInfo {
        let mut combined = global_defaults.clone();
        if let Some(pd) = provider_defaults {
            combined.merge_from(pd);
        }
        combined.merge_from(self);

        let mut capabilities = ModelCapabilities::default();
        if let Some(ref cp) = combined.capabilities {
            cp.apply_to(&mut capabilities);
        }
        let stated = |pick: fn(&CapabilitiesPatch) -> bool| {
            provider_defaults
                .into_iter()
                .chain(std::iter::once(self))
                .any(|patch| patch.capabilities.as_ref().is_some_and(pick))
        };
        if !stated(|c| c.input_modalities.is_some()) {
            capabilities.input_modalities = None;
        }
        if !stated(|c| c.structured_output.is_some()) {
            capabilities.structured_output = None;
        }

        ModelInfo {
            id: combined.id.unwrap_or_else(|| model_id.to_string()),
            provider: provider_id.to_string(),
            name: combined.name.unwrap_or_else(|| model_id.to_string()),
            family: combined.family,
            aliases: combined.aliases.unwrap_or_default(),
            context_window: combined
                .context_window
                .unwrap_or_else(default_context_window),
            max_input_tokens: combined.max_input_tokens,
            max_output_tokens: combined
                .max_output_tokens
                .unwrap_or_else(default_max_output_tokens),
            pricing: combined
                .pricing
                .as_ref()
                .and_then(PricingPatch::to_model_pricing),
            capabilities,
            knowledge_cutoff: combined.knowledge_cutoff,
            release_date: combined.release_date,
            deprecated: combined.deprecated.unwrap_or(false),
            known,
            extra: combined.extra.unwrap_or(Value::Null),
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ProviderPatch {
    pub id: Option<String>,
    pub name: Option<String>,
    pub api: Option<ProviderApi>,
    pub base_url: Option<String>,
    pub base_url_env: Option<Vec<String>>,
    pub api_key_env: Option<Vec<String>>,
    pub headers: Option<BTreeMap<String, String>>,
    pub options: Option<Map<String, Value>>,
    pub model_defaults: Option<ModelPatch>,
    pub models: BTreeMap<String, ModelPatch>,
}

impl ProviderPatch {
    pub fn merge_from(&mut self, other: &ProviderPatch) {
        if other.id.is_some() {
            self.id = other.id.clone();
        }
        if other.name.is_some() {
            self.name = other.name.clone();
        }
        if other.api.is_some() {
            self.api = other.api;
        }
        if other.base_url.is_some() {
            self.base_url = other.base_url.clone();
        }
        if other.base_url_env.is_some() {
            self.base_url_env = other.base_url_env.clone();
        }
        if other.api_key_env.is_some() {
            self.api_key_env = other.api_key_env.clone();
        }
        if let Some(ref headers) = other.headers {
            let map = self.headers.get_or_insert_with(BTreeMap::new);
            for (k, v) in headers {
                map.insert(k.clone(), v.clone());
            }
        }
        if let Some(ref opts) = other.options {
            let map = self.options.get_or_insert_with(Map::new);
            for (k, v) in opts {
                map.insert(k.clone(), v.clone());
            }
        }
        if let Some(ref md) = other.model_defaults {
            self.model_defaults
                .get_or_insert_with(ModelPatch::default)
                .merge_from(md);
        }
        for (model_id, patch) in &other.models {
            self.models
                .entry(model_id.clone())
                .or_default()
                .merge_from(patch);
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct CatalogDocument {
    pub version: Option<u32>,
    /// The day its models and prices were last checked, as `YYYY-MM-DD`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub updated: Option<String>,
    pub model_defaults: Option<ModelPatch>,
    pub providers: BTreeMap<String, ProviderPatch>,
}

impl CatalogDocument {
    pub fn merge_from(&mut self, other: &CatalogDocument) {
        if other.version.is_some() {
            self.version = other.version;
        }
        if other.updated.is_some() {
            self.updated = other.updated.clone();
        }
        if let Some(ref md) = other.model_defaults {
            self.model_defaults
                .get_or_insert_with(ModelPatch::default)
                .merge_from(md);
        }
        for (pid, patch) in &other.providers {
            self.providers
                .entry(pid.clone())
                .or_default()
                .merge_from(patch);
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RemoteCatalogFormat {
    Borril,
    ModelsDev,
    OpenRouter,
    OpenAiModels,
}

#[derive(Clone, Debug)]
pub struct RemoteCatalogSource {
    pub url: String,
    pub format: RemoteCatalogFormat,
    pub provider_id: Option<String>,
    pub headers: Vec<(String, String)>,
    pub cache_path: Option<PathBuf>,
    pub ttl: Duration,
}

impl RemoteCatalogSource {
    pub fn new(url: impl Into<String>, format: RemoteCatalogFormat) -> Self {
        Self {
            url: url.into(),
            format,
            provider_id: None,
            headers: Vec::new(),
            cache_path: None,
            ttl: Duration::from_secs(6 * 3600),
        }
    }

    pub fn with_provider_id(mut self, provider_id: impl Into<String>) -> Self {
        self.provider_id = Some(provider_id.into());
        self
    }

    pub fn with_cache_path(mut self, path: impl Into<PathBuf>, ttl: Duration) -> Self {
        self.cache_path = Some(path.into());
        self.ttl = ttl;
        self
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RefreshOutcome {
    pub updated: bool,
    pub from_cache: bool,
    pub not_modified: bool,
    pub warnings: Vec<String>,
}

#[derive(Debug, Error)]
pub enum CatalogError {
    #[error("failed to read catalog file {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("failed to parse catalog JSON: {0}")]
    Json(#[from] serde_json::Error),
    #[error("invalid catalog format: {0}")]
    InvalidFormat(String),
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct RemoteCacheEnvelope {
    fetched_at_unix_secs: u64,
    #[serde(default)]
    etag: Option<String>,
    #[serde(default)]
    last_modified: Option<String>,
    body: String,
}

#[derive(Clone, Debug)]
struct CatalogState {
    doc: CatalogDocument,
    default_context_window: u32,
}

impl CatalogState {
    fn from_document(doc: CatalogDocument) -> Self {
        let default_ctx = doc
            .model_defaults
            .as_ref()
            .and_then(|d| d.context_window)
            .unwrap_or_else(default_context_window);
        Self {
            doc,
            default_context_window: default_ctx,
        }
    }

    fn effective_global_defaults(&self) -> ModelPatch {
        let mut base = self.doc.model_defaults.clone().unwrap_or_default();
        if base.context_window.is_none() {
            base.context_window = Some(self.default_context_window);
        }
        base
    }

    fn materialize_provider(&self, id: &str, patch: &ProviderPatch) -> ProviderInfo {
        let global = self.effective_global_defaults();
        let mut models = BTreeMap::new();
        for (mid, mpatch) in &patch.models {
            models.insert(
                mid.clone(),
                mpatch.materialize(id, mid, &global, patch.model_defaults.as_ref(), true),
            );
        }
        ProviderInfo {
            id: patch.id.clone().unwrap_or_else(|| id.to_string()),
            name: patch.name.clone(),
            api: patch.api.unwrap_or(ProviderApi::OpenAiChat),
            base_url: patch.base_url.clone().unwrap_or_default(),
            base_url_env: patch.base_url_env.clone().unwrap_or_default(),
            api_key_env: patch.api_key_env.clone().unwrap_or_default(),
            headers: patch.headers.clone().unwrap_or_default(),
            options: patch.options.clone().unwrap_or_default(),
            model_defaults: patch.model_defaults.clone(),
            models,
        }
    }
}

#[derive(Clone, Debug)]
pub struct ModelCatalog {
    inner: Arc<RwLock<CatalogState>>,
}

impl Default for ModelCatalog {
    fn default() -> Self {
        Self::with_builtin_defaults()
    }
}

static SHARED_BUILTIN_CATALOG: OnceLock<ModelCatalog> = OnceLock::new();

pub(crate) struct CacheLifetimes {
    pub default_secs: u32,
    pub idle_compaction_secs: Option<u32>,
    pub extended_secs: Option<u32>,
}

impl ModelCatalog {
    pub fn builtin_shared() -> Self {
        SHARED_BUILTIN_CATALOG
            .get_or_init(Self::with_builtin_defaults)
            .clone()
    }

    pub fn with_builtin_defaults() -> Self {
        let doc = parse_borril_catalog(BUILTIN_CATALOG_JSON)
            .expect("embedded data/models.default.json must be valid JSON");
        Self {
            inner: Arc::new(RwLock::new(CatalogState::from_document(doc))),
        }
    }

    pub fn empty() -> Self {
        Self {
            inner: Arc::new(RwLock::new(CatalogState::from_document(
                CatalogDocument::default(),
            ))),
        }
    }

    pub fn from_env() -> (Self, Vec<String>) {
        Self::from_env_with_update(None)
    }

    /// Builds the catalog from the built-in one, the update file at `update` and then the
    /// files in `BORRIL_MODELS`. Returns a warning for each file that failed.
    pub fn from_env_with_update(update: Option<&Path>) -> (Self, Vec<String>) {
        let catalog = Self::with_builtin_defaults();
        let mut warnings = Vec::new();

        if let Some(path) = update
            && let Err(e) = catalog.merge_update_file(path)
        {
            warnings.push(format!("model update {}: {e}", path.display()));
        }

        if let Ok(paths_val) = std::env::var("BORRIL_MODELS") {
            for path in std::env::split_paths(&paths_val) {
                if path.as_os_str().is_empty() {
                    continue;
                }
                if let Err(e) = catalog.merge_file(&path) {
                    warnings.push(format!("BORRIL_MODELS {}: {e}", path.display()));
                }
            }
        }

        (catalog, warnings)
    }

    pub fn set_default_context_window(&self, context_window: u32) {
        let mut guard = self.inner.write().unwrap_or_else(|e| e.into_inner());
        guard.default_context_window = context_window;
        guard
            .doc
            .model_defaults
            .get_or_insert_with(ModelPatch::default)
            .context_window = Some(context_window);
    }

    pub fn merge_document(&self, doc: &CatalogDocument) {
        let mut guard = self.inner.write().unwrap_or_else(|e| e.into_inner());
        guard.doc.merge_from(doc);
        if let Some(ctx) = doc.model_defaults.as_ref().and_then(|d| d.context_window) {
            guard.default_context_window = ctx;
        }
    }

    pub fn merge_json_str(&self, json: &str) -> Result<(), CatalogError> {
        let doc = parse_borril_catalog(json)?;
        self.merge_document(&doc);
        Ok(())
    }

    pub fn merge_file(&self, path: impl AsRef<Path>) -> Result<(), CatalogError> {
        let path_ref = path.as_ref();
        let raw = std::fs::read_to_string(path_ref).map_err(|source| CatalogError::Io {
            path: path_ref.to_path_buf(),
            source,
        })?;
        self.merge_json_str(&raw)
    }

    pub fn upsert_provider(&self, provider_id: impl Into<String>, patch: ProviderPatch) {
        let pid = provider_id.into();
        let mut guard = self.inner.write().unwrap_or_else(|e| e.into_inner());
        guard
            .doc
            .providers
            .entry(pid)
            .or_default()
            .merge_from(&patch);
    }

    pub fn upsert_model(
        &self,
        provider_id: impl Into<String>,
        model_id: impl Into<String>,
        patch: ModelPatch,
    ) {
        let pid = provider_id.into();
        let mid = model_id.into();
        let mut guard = self.inner.write().unwrap_or_else(|e| e.into_inner());
        let provider = guard.doc.providers.entry(pid).or_default();
        provider.models.entry(mid).or_default().merge_from(&patch);
    }

    pub fn upsert_model_info(&self, info: ModelInfo) {
        let pid = info.provider.clone();
        let mid = info.id.clone();
        let patch = ModelPatch::from_model_info(&info);
        self.upsert_model(pid, mid, patch);
    }

    pub fn provider(&self, id: &str) -> Option<ProviderInfo> {
        let guard = self.inner.read().unwrap_or_else(|e| e.into_inner());
        let needle = id.trim().to_ascii_lowercase();
        let (key, patch) = guard
            .doc
            .providers
            .iter()
            .find(|(k, _)| k.to_ascii_lowercase() == needle)?;
        Some(guard.materialize_provider(key, patch))
    }

    pub(crate) fn cache_lifetimes(&self, provider_id: &str) -> CacheLifetimes {
        let info = self.provider(provider_id);
        let secs = |key| {
            info.as_ref()?
                .option_u64(key)
                .map(|v| u32::try_from(v).unwrap_or(u32::MAX))
        };
        CacheLifetimes {
            default_secs: secs("cache_ttl_secs").unwrap_or(300),
            idle_compaction_secs: secs("idle_compaction_ttl_secs"),
            extended_secs: secs("extended_cache_ttl_secs"),
        }
    }

    pub fn providers(&self) -> Vec<ProviderInfo> {
        let guard = self.inner.read().unwrap_or_else(|e| e.into_inner());
        guard
            .doc
            .providers
            .iter()
            .map(|(k, v)| guard.materialize_provider(k, v))
            .collect()
    }

    pub fn all_models(&self) -> Vec<ModelInfo> {
        let guard = self.inner.read().unwrap_or_else(|e| e.into_inner());
        let global = guard.effective_global_defaults();
        let mut out = Vec::new();
        for (pid, p) in &guard.doc.providers {
            for (mid, mp) in &p.models {
                out.push(mp.materialize(pid, mid, &global, p.model_defaults.as_ref(), true));
            }
        }
        out
    }

    pub fn resolve_model(&self, provider_hint: Option<&str>, model_id: &str) -> ModelInfo {
        let guard = self.inner.read().unwrap_or_else(|e| e.into_inner());
        let global = guard.effective_global_defaults();
        let raw_model = model_id.trim();
        let norm_model = raw_model.to_ascii_lowercase();

        let norm_hint = provider_hint
            .map(|p| normalize_provider_alias(p.trim()))
            .filter(|p| !p.is_empty());

        let split_qualified = norm_model
            .split_once('/')
            .map(|(p, rest)| (normalize_provider_alias(p), rest.to_string()));

        let find_provider = |pid: &str| -> Option<(&String, &ProviderPatch)> {
            guard
                .doc
                .providers
                .iter()
                .find(|(k, _)| k.to_ascii_lowercase() == pid)
        };

        let materialize = |pk: &String, pp: &ProviderPatch, mk: &String, mp: &ModelPatch| {
            mp.materialize(pk, mk, &global, pp.model_defaults.as_ref(), true)
        };

        let resolve_provider = |pid: &str, query: &str, match_aliases: bool| -> Option<ModelInfo> {
            let (pk, pp) = find_provider(pid)?;
            let (mk, mp) = if match_aliases {
                find_alias_in_provider(pp, query)?
            } else {
                find_exact_in_provider(pp, query)?
            };
            Some(materialize(pk, pp, mk, mp))
        };

        let resolve_any = |query: &str, match_aliases: bool| -> Option<ModelInfo> {
            guard.doc.providers.iter().find_map(|(pk, pp)| {
                if should_block_cross_provider_match(&guard, norm_hint.as_deref(), pk) {
                    return None;
                }
                let (mk, mp) = if match_aliases {
                    find_alias_in_provider(pp, query)?
                } else {
                    find_exact_in_provider(pp, query)?
                };
                Some(materialize(pk, pp, mk, mp))
            })
        };

        if let Some(ref pid) = norm_hint
            && let Some(info) = resolve_provider(pid, &norm_model, false)
        {
            return info;
        }
        if let Some(info) = resolve_any(&norm_model, false) {
            return info;
        }

        if let Some(ref pid) = norm_hint
            && let Some(info) = resolve_provider(pid, &norm_model, true)
        {
            return info;
        }
        if let Some(info) = resolve_any(&norm_model, true) {
            return info;
        }

        if let Some((ref q_prov, ref q_model)) = split_qualified {
            if let Some(info) = resolve_provider(q_prov, q_model, false)
                .or_else(|| resolve_provider(q_prov, q_model, true))
            {
                return info;
            }
            if let Some(ref pid) = norm_hint
                && let Some(info) = resolve_provider(pid, q_model, false)
                    .or_else(|| resolve_provider(pid, q_model, true))
            {
                return info;
            }
        }

        let search_tail = split_qualified
            .as_ref()
            .map(|(_, rest)| rest.as_str())
            .unwrap_or(norm_model.as_str());

        if let Some(ref pid) = norm_hint
            && let Some((pk, pp)) = find_provider(pid)
            && let Some((mk, mp)) = find_longest_prefix_in_provider(pp, &norm_model, search_tail)
        {
            return materialize(pk, pp, mk, mp);
        }

        let hint_blocks_global = norm_hint
            .as_deref()
            .and_then(find_provider)
            .is_some_and(|(_, pp)| is_local_provider_patch(pp));

        if !hint_blocks_global {
            let mut best: Option<(usize, &String, &ProviderPatch, &String, &ModelPatch)> = None;
            for (pk, pp) in &guard.doc.providers {
                if let Some((plen, mk, mp)) =
                    find_longest_prefix_with_len(pp, &norm_model, search_tail)
                    && best.is_none_or(|(b_len, ..)| plen > b_len)
                {
                    best = Some((plen, pk, pp, mk, mp));
                }
            }
            if let Some((_, pk, pp, mk, mp)) = best {
                return materialize(pk, pp, mk, mp);
            }
        }

        let provider_defaults = norm_hint
            .as_deref()
            .and_then(find_provider)
            .and_then(|(_, pp)| pp.model_defaults.as_ref());
        let provider_name = provider_hint.unwrap_or("");
        ModelPatch::default().materialize(
            provider_name,
            raw_model,
            &global,
            provider_defaults,
            false,
        )
    }

    pub async fn refresh_remote(
        &self,
        source: &RemoteCatalogSource,
        client: &reqwest::Client,
    ) -> RefreshOutcome {
        let mut outcome = RefreshOutcome::default();
        let now_secs = now_unix_secs();

        let cached = source.cache_path.as_deref().and_then(read_cache_envelope);

        if let Some(ref env) = cached
            && now_secs.saturating_sub(env.fetched_at_unix_secs) < source.ttl.as_secs()
        {
            match parse_remote_catalog(&env.body, source.format, source.provider_id.as_deref()) {
                Ok(doc) => {
                    self.merge_document(&doc);
                    outcome.from_cache = true;
                    outcome.updated = true;
                    return outcome;
                }
                Err(e) => {
                    outcome.warnings.push(format!(
                        "cached catalog {} failed to parse: {e}",
                        source.url
                    ));
                }
            }
        }

        let mut req = client.get(&source.url);
        for (k, v) in &source.headers {
            req = req.header(k.as_str(), v.as_str());
        }
        if let Some(ref env) = cached {
            if let Some(ref etag) = env.etag {
                req = req.header("if-none-match", etag.as_str());
            }
            if let Some(ref lm) = env.last_modified {
                req = req.header("if-modified-since", lm.as_str());
            }
        }

        match req.send().await {
            Ok(resp) if resp.status() == reqwest::StatusCode::NOT_MODIFIED => {
                outcome.not_modified = true;
                if let Some(mut env) = cached {
                    env.fetched_at_unix_secs = now_secs;
                    if let Some(ref path) = source.cache_path {
                        let _ = write_cache_envelope(path, &env);
                    }
                    match parse_remote_catalog(
                        &env.body,
                        source.format,
                        source.provider_id.as_deref(),
                    ) {
                        Ok(doc) => {
                            self.merge_document(&doc);
                            outcome.from_cache = true;
                            outcome.updated = true;
                        }
                        Err(e) => outcome
                            .warnings
                            .push(format!("304 cache parse failed for {}: {e}", source.url)),
                    }
                }
            }
            Ok(resp) if resp.status().is_success() => {
                let etag = resp
                    .headers()
                    .get("etag")
                    .and_then(|v| v.to_str().ok())
                    .map(String::from);
                let last_modified = resp
                    .headers()
                    .get("last-modified")
                    .and_then(|v| v.to_str().ok())
                    .map(String::from);
                match resp.text().await {
                    Ok(body) => {
                        match parse_remote_catalog(
                            &body,
                            source.format,
                            source.provider_id.as_deref(),
                        ) {
                            Ok(doc) => {
                                self.merge_document(&doc);
                                outcome.updated = true;
                                if let Some(ref path) = source.cache_path {
                                    let env = RemoteCacheEnvelope {
                                        fetched_at_unix_secs: now_secs,
                                        etag,
                                        last_modified,
                                        body,
                                    };
                                    if let Err(e) = write_cache_envelope(path, &env) {
                                        outcome.warnings.push(format!(
                                            "failed to write catalog cache {}: {e}",
                                            path.display()
                                        ));
                                    }
                                }
                            }
                            Err(e) => {
                                outcome.warnings.push(format!(
                                    "failed to parse remote catalog {}: {e}",
                                    source.url
                                ));
                                self.fallback_merge_stale_cache(
                                    source,
                                    cached.as_ref(),
                                    &mut outcome,
                                );
                            }
                        }
                    }
                    Err(e) => {
                        outcome.warnings.push(format!(
                            "failed reading remote catalog body {}: {e}",
                            source.url
                        ));
                        self.fallback_merge_stale_cache(source, cached.as_ref(), &mut outcome);
                    }
                }
            }
            Ok(resp) => {
                outcome.warnings.push(format!(
                    "remote catalog {} returned HTTP {}",
                    source.url,
                    resp.status()
                ));
                self.fallback_merge_stale_cache(source, cached.as_ref(), &mut outcome);
            }
            Err(e) => {
                outcome.warnings.push(format!(
                    "failed to fetch remote catalog {}: {e}",
                    source.url
                ));
                self.fallback_merge_stale_cache(source, cached.as_ref(), &mut outcome);
            }
        }

        outcome
    }

    fn fallback_merge_stale_cache(
        &self,
        source: &RemoteCatalogSource,
        cached: Option<&RemoteCacheEnvelope>,
        outcome: &mut RefreshOutcome,
    ) {
        if let Some(env) = cached
            && let Ok(doc) =
                parse_remote_catalog(&env.body, source.format, source.provider_id.as_deref())
        {
            self.merge_document(&doc);
            outcome.from_cache = true;
        }
    }
}

pub fn build_provider<F>(
    info: &ProviderInfo,
    catalog: &ModelCatalog,
    env_lookup: F,
) -> Result<Arc<dyn ModelProvider>, ProviderError>
where
    F: Fn(&str) -> Option<String>,
{
    let lookup_non_empty = |names: &[String]| -> Option<String> {
        for name in names {
            if let Some(val) = env_lookup(name) {
                let trimmed = val.trim();
                if !trimmed.is_empty() {
                    return Some(trimmed.to_string());
                }
            }
        }
        None
    };

    let base_url =
        lookup_non_empty(&info.base_url_env).unwrap_or_else(|| info.base_url.trim().to_string());
    if base_url.is_empty() {
        return Err(ProviderError::InvalidRequest {
            detail: format!("provider '{}' is missing a base_url", info.id),
        });
    }

    let api_key = lookup_non_empty(&info.api_key_env);
    let extra_headers: Vec<(String, String)> = info
        .headers
        .iter()
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();

    match info.api {
        ProviderApi::AnthropicMessages => {
            let key = api_key.ok_or_else(|| ProviderError::AuthFatal {
                detail: format!(
                    "provider '{}' requires an API key (env: {:?})",
                    info.id, info.api_key_env
                ),
            })?;
            let mut cfg = AnthropicConfig::new(key);
            cfg.id = info.id.clone();
            cfg.base_url = base_url;
            if let Some(ver) = info.option_str("api_version") {
                cfg.api_version = ver.to_string();
            }
            if let Some(mt) = info.option_u64("max_tokens") {
                cfg.max_tokens = mt as u32;
            }
            if let Some(extra_body) = info.options.get("extra_body").and_then(Value::as_object) {
                cfg.extra_body = extra_body.clone();
            }
            cfg.extra_headers = extra_headers;
            Ok(Arc::new(AnthropicMessagesProvider::with_catalog(
                cfg,
                catalog.clone(),
            )))
        }
        ProviderApi::OpenAiResponses => {
            let key = match api_key {
                Some(key) => key,
                None if info.api_key_env.is_empty() => String::new(),
                None => {
                    return Err(ProviderError::AuthFatal {
                        detail: format!(
                            "provider '{}' requires an API key (env: {:?})",
                            info.id, info.api_key_env
                        ),
                    });
                }
            };
            let mut cfg = OpenAiResponsesConfig::new(key);
            cfg.id = info.id.clone();
            cfg.base_url = base_url;
            if let Some(stateful) = info.option_bool("stateful_continuation") {
                cfg.stateful_continuation = stateful;
            }
            if let Some(strict) = info.option_bool("strict_tools") {
                cfg.strict_tools = Some(strict);
            }
            if let Some(mt) = info.option_u64("max_output_tokens") {
                cfg.max_output_tokens = Some(mt as u32);
            }
            if let Some(extra_body) = info.options.get("extra_body").and_then(Value::as_object) {
                cfg.extra_body = extra_body.clone();
            }
            cfg.extra_headers = extra_headers;
            Ok(Arc::new(OpenAiResponsesProvider::with_catalog(
                cfg,
                catalog.clone(),
            )))
        }
        ProviderApi::OpenAiChat => {
            let mut cfg = OpenAiCompatConfig::from_provider_info(info, api_key);
            cfg.base_url = base_url;
            if !extra_headers.is_empty() {
                cfg.extra_headers = extra_headers;
            }
            Ok(Arc::new(OpenAiCompatProvider::with_catalog(
                cfg,
                catalog.clone(),
            )))
        }
    }
}

pub fn build_provider_from_env(
    info: &ProviderInfo,
    catalog: &ModelCatalog,
) -> Result<Arc<dyn ModelProvider>, ProviderError> {
    build_provider(info, catalog, |var| std::env::var(var).ok())
}

pub fn parse_remote_catalog(
    raw: &str,
    format: RemoteCatalogFormat,
    provider_id: Option<&str>,
) -> Result<CatalogDocument, CatalogError> {
    match format {
        RemoteCatalogFormat::Borril => parse_borril_catalog(raw),
        RemoteCatalogFormat::ModelsDev => parse_models_dev(raw),
        RemoteCatalogFormat::OpenRouter => {
            parse_openrouter_models(raw, provider_id.unwrap_or("openrouter"))
        }
        RemoteCatalogFormat::OpenAiModels => {
            parse_openai_models(raw, provider_id.unwrap_or("openai_compat"))
        }
    }
}

pub fn parse_borril_catalog(raw: &str) -> Result<CatalogDocument, CatalogError> {
    Ok(serde_json::from_str::<CatalogDocument>(raw)?)
}

pub fn parse_models_dev(raw: &str) -> Result<CatalogDocument, CatalogError> {
    let root: Value = serde_json::from_str(raw)?;
    let obj = root.as_object().ok_or_else(|| {
        CatalogError::InvalidFormat("models.dev root must be a JSON object".into())
    })?;

    let mut doc = CatalogDocument::default();
    for (raw_pid, pval) in obj {
        let Some(pobj) = pval.as_object() else {
            continue;
        };
        let pid = normalize_provider_alias(raw_pid);
        let npm = pobj.get("npm").and_then(Value::as_str).unwrap_or("");
        let api = if pid == "anthropic" || npm.contains("anthropic") {
            ProviderApi::AnthropicMessages
        } else if pid == "openai" || npm == "@ai-sdk/openai" {
            ProviderApi::OpenAiResponses
        } else {
            ProviderApi::OpenAiChat
        };

        let api_key_env: Option<Vec<String>> = pobj
            .get("env")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(String::from)
                    .collect()
            })
            .filter(|v: &Vec<String>| !v.is_empty());

        let base_url = pobj.get("api").and_then(Value::as_str).map(String::from);

        let mut models = BTreeMap::new();
        if let Some(m_map) = pobj.get("models").and_then(Value::as_object) {
            for (mid, mval) in m_map {
                let Some(mobj) = mval.as_object() else {
                    continue;
                };
                let context_window = mval
                    .pointer("/limit/context")
                    .and_then(Value::as_u64)
                    .map(|v| v as u32);
                let max_input_tokens = mval
                    .pointer("/limit/input")
                    .and_then(Value::as_u64)
                    .map(|v| v as u32);
                let max_output_tokens = mval
                    .pointer("/limit/output")
                    .and_then(Value::as_u64)
                    .map(|v| v as u32);

                let pricing = mobj
                    .get("cost")
                    .and_then(Value::as_object)
                    .map(|c| PricingPatch {
                        input: c.get("input").and_then(Value::as_f64),
                        output: c.get("output").and_then(Value::as_f64),
                        cache_read: c.get("cache_read").and_then(Value::as_f64),
                        cache_write: c.get("cache_write").and_then(Value::as_f64),
                        cache_write_1h: None,
                        reasoning: c.get("reasoning").and_then(Value::as_f64),
                        long_prompt: long_prompt_tier(c),
                    });

                let reasoning_efforts = mobj
                    .get("reasoning_options")
                    .and_then(Value::as_array)
                    .and_then(|arr| {
                        arr.iter().find_map(|opt| {
                            if opt.get("type").and_then(Value::as_str) == Some("effort") {
                                opt.get("values").and_then(Value::as_array).map(|vals| {
                                    vals.iter()
                                        .filter_map(Value::as_str)
                                        .map(String::from)
                                        .collect::<Vec<_>>()
                                })
                            } else {
                                None
                            }
                        })
                    });

                let input_modalities = mval
                    .pointer("/modalities/input")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(Value::as_str)
                            .map(String::from)
                            .collect()
                    });
                let output_modalities = mval
                    .pointer("/modalities/output")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(Value::as_str)
                            .map(String::from)
                            .collect()
                    });
                let interleaved_field = mval
                    .pointer("/interleaved/field")
                    .and_then(Value::as_str)
                    .map(String::from);

                let capabilities = CapabilitiesPatch {
                    reasoning: mobj.get("reasoning").and_then(Value::as_bool),
                    reasoning_efforts,
                    adaptive_thinking: None,
                    thinking_always_on: None,
                    input_modalities,
                    output_modalities,
                    tool_call: mobj.get("tool_call").and_then(Value::as_bool),
                    structured_output: mobj.get("structured_output").and_then(Value::as_bool),
                    strict_tools: None,
                    web_search: None,
                    prompt_cache: pricing.as_ref().and_then(|p| p.cache_read.map(|_| true)),
                    mid_convo_system: None,
                    temperature: mobj.get("temperature").and_then(Value::as_bool),
                    interleaved_reasoning_field: interleaved_field,
                };

                let deprecated = mobj
                    .get("status")
                    .and_then(Value::as_str)
                    .map(|s| s.eq_ignore_ascii_case("deprecated"));

                models.insert(
                    mid.clone(),
                    ModelPatch {
                        id: Some(mid.clone()),
                        name: mobj.get("name").and_then(Value::as_str).map(String::from),
                        family: mobj.get("family").and_then(Value::as_str).map(String::from),
                        aliases: None,
                        context_window,
                        max_input_tokens,
                        max_output_tokens,
                        pricing,
                        capabilities: Some(capabilities),
                        knowledge_cutoff: mobj
                            .get("knowledge")
                            .and_then(Value::as_str)
                            .map(String::from),
                        release_date: mobj
                            .get("release_date")
                            .and_then(Value::as_str)
                            .map(String::from),
                        deprecated,
                        extra: None,
                    },
                );
            }
        }

        doc.providers.insert(
            pid.clone(),
            ProviderPatch {
                id: Some(pid),
                name: pobj.get("name").and_then(Value::as_str).map(String::from),
                api: Some(api),
                base_url,
                base_url_env: None,
                api_key_env,
                headers: None,
                options: None,
                model_defaults: None,
                models,
            },
        );
    }

    Ok(doc)
}

fn openrouter_long_prompt(
    pricing: &Map<String, Value>,
    input: f64,
    output: f64,
) -> Option<LongPromptPatch> {
    let overrides = pricing.get("overrides")?.as_array()?;
    let (min_tokens, long) = first_size_and_last_prices(
        overrides
            .iter()
            .filter_map(|o| Some((o.get("min_prompt_tokens")?.as_u64()?, o))),
    )?;
    let usd = |key: &str| parse_per_token_to_mtok(long.get(key));
    Some(LongPromptPatch {
        above_input_tokens: min_tokens.saturating_sub(1).try_into().ok()?,
        input: usd("prompt").unwrap_or(input),
        output: usd("completion").unwrap_or(output),
        cache_read: usd("input_cache_read"),
        cache_write: usd("input_cache_write"),
        cache_write_1h: usd("input_cache_write_1h"),
    })
}

pub fn parse_openrouter_models(
    raw: &str,
    provider_id: &str,
) -> Result<CatalogDocument, CatalogError> {
    let root: Value = serde_json::from_str(raw)?;
    let data = root.get("data").and_then(Value::as_array).ok_or_else(|| {
        CatalogError::InvalidFormat("OpenRouter catalog must contain a `data` array".into())
    })?;

    let mut models = BTreeMap::new();
    for item in data {
        let Some(obj) = item.as_object() else {
            continue;
        };
        let Some(id) = obj.get("id").and_then(Value::as_str) else {
            continue;
        };
        let context_window = obj
            .get("context_length")
            .and_then(Value::as_u64)
            .or_else(|| {
                item.pointer("/top_provider/context_length")
                    .and_then(Value::as_u64)
            })
            .map(|v| v as u32);
        let max_output_tokens = item
            .pointer("/top_provider/max_completion_tokens")
            .and_then(Value::as_u64)
            .map(|v| v as u32);

        let pricing = obj.get("pricing").and_then(Value::as_object).and_then(|p| {
            let input = parse_per_token_to_mtok(p.get("prompt"))?;
            let output = parse_per_token_to_mtok(p.get("completion")).unwrap_or(0.0);
            let cache_read = parse_per_token_to_mtok(p.get("input_cache_read"));
            let cache_write = parse_per_token_to_mtok(p.get("input_cache_write"));
            Some(PricingPatch {
                input: Some(input),
                output: Some(output),
                cache_read,
                cache_write,
                cache_write_1h: parse_per_token_to_mtok(p.get("input_cache_write_1h")),
                reasoning: None,
                long_prompt: openrouter_long_prompt(p, input, output),
            })
        });

        let supported_params: Vec<&str> = obj
            .get("supported_parameters")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();

        let input_modalities = item
            .pointer("/architecture/input_modalities")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .map(String::from)
                    .collect()
            });
        let output_modalities = item
            .pointer("/architecture/output_modalities")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .map(String::from)
                    .collect()
            });

        let has_params = !supported_params.is_empty();
        let capabilities = CapabilitiesPatch {
            reasoning: if has_params {
                Some(
                    supported_params.contains(&"reasoning")
                        || supported_params.contains(&"include_reasoning"),
                )
            } else {
                None
            },
            tool_call: if has_params {
                Some(supported_params.contains(&"tools"))
            } else {
                None
            },
            structured_output: if has_params {
                Some(
                    supported_params.contains(&"structured_outputs")
                        || supported_params.contains(&"response_format"),
                )
            } else {
                None
            },
            input_modalities,
            output_modalities,
            prompt_cache: pricing.as_ref().and_then(|p| p.cache_read.map(|_| true)),
            ..CapabilitiesPatch::default()
        };

        models.insert(
            id.to_string(),
            ModelPatch {
                id: Some(id.to_string()),
                name: obj.get("name").and_then(Value::as_str).map(String::from),
                context_window,
                max_output_tokens,
                pricing,
                capabilities: Some(capabilities),
                ..ModelPatch::default()
            },
        );
    }

    let mut doc = CatalogDocument::default();
    doc.providers.insert(
        provider_id.to_string(),
        ProviderPatch {
            id: Some(provider_id.to_string()),
            models,
            ..ProviderPatch::default()
        },
    );
    Ok(doc)
}

pub fn parse_openai_models(raw: &str, provider_id: &str) -> Result<CatalogDocument, CatalogError> {
    read_openai_models(&serde_json::from_str(raw)?, provider_id)
}

/// Reads what an OpenAI-compatible server answers at `/v1/models` as a catalog layer for
/// `provider_id`.
///
/// # Errors
///
/// Returns an error when the answer has no `data` array.
pub fn read_openai_models(
    root: &Value,
    provider_id: &str,
) -> Result<CatalogDocument, CatalogError> {
    let data = root.get("data").and_then(Value::as_array).ok_or_else(|| {
        CatalogError::InvalidFormat("OpenAI /v1/models listing must contain `data` array".into())
    })?;

    let mut models = BTreeMap::new();
    for item in data {
        let Some(obj) = item.as_object() else {
            continue;
        };
        let Some(id) = obj.get("id").and_then(Value::as_str) else {
            continue;
        };
        let context_window = obj
            .get("max_model_len")
            .or_else(|| obj.get("context_length"))
            .or_else(|| obj.get("context_window"))
            .and_then(listed_tokens);
        let max_output_tokens = obj
            .get("max_output_tokens")
            .or_else(|| obj.get("max_completion_tokens"))
            .and_then(listed_tokens);
        let name = obj
            .get("display_name")
            .or_else(|| obj.get("name"))
            .and_then(Value::as_str)
            .unwrap_or(id);

        models.insert(
            id.to_string(),
            ModelPatch {
                id: Some(id.to_string()),
                name: Some(name.to_string()),
                context_window,
                max_output_tokens,
                ..ModelPatch::default()
            },
        );
    }

    let mut doc = CatalogDocument::default();
    doc.providers.insert(
        provider_id.to_string(),
        ProviderPatch {
            id: Some(provider_id.to_string()),
            models,
            ..ProviderPatch::default()
        },
    );
    Ok(doc)
}

fn listed_tokens(value: &Value) -> Option<u32> {
    let tokens = value.as_u64().filter(|tokens| *tokens > 0)?;
    Some(u32::try_from(tokens).unwrap_or(u32::MAX))
}

fn normalize_provider_alias(id: &str) -> String {
    match id.to_ascii_lowercase().as_str() {
        "google" | "google-ai" | "google_ai" => "gemini".into(),
        "openai_responses" | "openai_chat" => "openai".into(),
        "llamacpp" | "llama-cpp" => "llama_cpp".into(),
        other => other.to_string(),
    }
}

fn is_local_provider_patch(pp: &ProviderPatch) -> bool {
    if let Some(opts) = &pp.options
        && opts
            .get("cache_mode")
            .and_then(Value::as_str)
            .and_then(parse_cache_mode_option)
            == Some(CacheMode::LocalSlot)
    {
        return true;
    }
    if let Some(md) = &pp.model_defaults
        && let Some(p) = &md.pricing
        && p.input == Some(0.0)
        && p.output == Some(0.0)
    {
        return true;
    }
    false
}

fn should_block_cross_provider_match(
    state: &CatalogState,
    norm_hint: Option<&str>,
    candidate_provider: &str,
) -> bool {
    let Some(hint) = norm_hint else {
        return false;
    };
    if hint == candidate_provider.to_ascii_lowercase() {
        return false;
    }
    state
        .doc
        .providers
        .iter()
        .find(|(k, _)| k.to_ascii_lowercase() == hint)
        .is_some_and(|(_, pp)| is_local_provider_patch(pp))
}

fn find_exact_in_provider<'a>(
    pp: &'a ProviderPatch,
    norm_query: &str,
) -> Option<(&'a String, &'a ModelPatch)> {
    pp.models.get_key_value(norm_query).or_else(|| {
        pp.models
            .iter()
            .find(|(m, _)| m.eq_ignore_ascii_case(norm_query))
    })
}

fn find_alias_in_provider<'a>(
    pp: &'a ProviderPatch,
    norm_query: &str,
) -> Option<(&'a String, &'a ModelPatch)> {
    pp.models.iter().find(|(_, mp)| {
        mp.aliases
            .as_ref()
            .is_some_and(|aliases| aliases.iter().any(|a| a.eq_ignore_ascii_case(norm_query)))
    })
}

fn prefix_matches(query: &str, candidate: &str) -> bool {
    if candidate.is_empty() || !query.starts_with(candidate) {
        return false;
    }
    if query.len() == candidate.len() {
        return true;
    }
    matches!(
        query.as_bytes()[candidate.len()],
        b'-' | b'.' | b':' | b'@' | b'_' | b'/'
    )
}

fn find_longest_prefix_with_len<'a>(
    pp: &'a ProviderPatch,
    norm_query: &str,
    tail_query: &str,
) -> Option<(usize, &'a String, &'a ModelPatch)> {
    let mut best: Option<(usize, &'a String, &'a ModelPatch)> = None;
    for (mk, mp) in &pp.models {
        let mk_low = mk.to_ascii_lowercase();
        if (prefix_matches(norm_query, &mk_low) || prefix_matches(tail_query, &mk_low))
            && best.is_none_or(|(blen, ..)| mk_low.len() > blen)
        {
            best = Some((mk_low.len(), mk, mp));
        }
        if let Some(aliases) = &mp.aliases {
            for alias in aliases {
                let a_low = alias.to_ascii_lowercase();
                if (prefix_matches(norm_query, &a_low) || prefix_matches(tail_query, &a_low))
                    && best.is_none_or(|(blen, ..)| a_low.len() > blen)
                {
                    best = Some((a_low.len(), mk, mp));
                }
            }
        }
    }
    best
}

fn find_longest_prefix_in_provider<'a>(
    pp: &'a ProviderPatch,
    norm_query: &str,
    tail_query: &str,
) -> Option<(&'a String, &'a ModelPatch)> {
    find_longest_prefix_with_len(pp, norm_query, tail_query).map(|(_, mk, mp)| (mk, mp))
}

fn parse_per_token_to_mtok(val: Option<&Value>) -> Option<f64> {
    let num = match val? {
        Value::Number(n) => n.as_f64()?,
        Value::String(s) => s.trim().parse::<f64>().ok()?,
        _ => return None,
    };
    if !num.is_finite() || num < 0.0 {
        return None;
    }
    Some((num * 1_000_000.0 * 1_000_000.0).round() / 1_000_000.0)
}

fn merge_json_values(target: &mut Value, patch: &Value) {
    match (target, patch) {
        (Value::Object(t_map), Value::Object(p_map)) => {
            for (k, v) in p_map {
                merge_json_values(t_map.entry(k.clone()).or_insert(Value::Null), v);
            }
        }
        (t, p) => *t = p.clone(),
    }
}

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn read_cache_envelope(path: &Path) -> Option<RemoteCacheEnvelope> {
    let raw = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(&raw).ok()
}

fn write_cache_envelope(path: &Path, env: &RemoteCacheEnvelope) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension("tmp");
    let data = serde_json::to_string(env).map_err(std::io::Error::other)?;
    std::fs::write(&tmp, data)?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[test]
    fn embedded_fallback_endpoints_match_builtin_catalog() {
        let cat = ModelCatalog::with_builtin_defaults();
        let anthropic = cat.provider("anthropic").unwrap();
        assert_eq!(anthropic.base_url, DEFAULT_ANTHROPIC_BASE_URL);
        assert_eq!(
            anthropic.option_str("api_version"),
            Some(DEFAULT_ANTHROPIC_API_VERSION)
        );
        let openai = cat.provider("openai").unwrap();
        assert_eq!(openai.base_url, DEFAULT_OPENAI_BASE_URL);
    }

    #[test]
    fn a_model_list_gives_names_and_limits_and_ignores_empty_ones() {
        let doc = parse_openai_models(
            r#"{"data": [
                {"id": "groq/openai/gpt-oss", "display_name": "GPT OSS",
                 "context_window": 131072, "max_output_tokens": 65536},
                {"id": "openrouter/vendor/large", "name": "Vendor: Large"},
                {"id": "local/tiny", "context_window": 0, "max_output_tokens": null}
            ]}"#,
            "soup",
        )
        .unwrap();
        let catalog = ModelCatalog::with_builtin_defaults();
        catalog.merge_document(&doc);
        let model = catalog.resolve_model(Some("soup"), "groq/openai/gpt-oss");
        assert_eq!((model.provider.as_str(), model.known), ("soup", true));
        assert_eq!(model.name, "GPT OSS");
        assert_eq!(model.context_window, 131_072);
        assert_eq!(model.max_output_tokens, 65_536);
        let large = catalog.resolve_model(Some("soup"), "openrouter/vendor/large");
        assert_eq!(large.name, "Vendor: Large");
        let tiny = &doc.providers["soup"].models["local/tiny"];
        assert_eq!(tiny.name.as_deref(), Some("local/tiny"));
        assert_eq!((tiny.context_window, tiny.max_output_tokens), (None, None));
    }

    #[test]
    fn builtin_catalog_loads_all_core_providers_and_resolves_models() {
        let cat = ModelCatalog::with_builtin_defaults();
        for pid in [
            "anthropic",
            "openai",
            "gemini",
            "deepseek",
            "openrouter",
            "groq",
            "ollama",
            "llama_cpp",
            "vllm",
        ] {
            assert!(cat.provider(pid).is_some(), "missing provider {pid}");
        }

        let opus = cat.resolve_model(Some("anthropic"), "claude-opus-5-5");
        assert!(opus.known);
        assert_eq!(opus.context_window, 1_000_000);
        assert!(opus.capabilities.adaptive_thinking);
        assert!(opus.capabilities.mid_convo_system);
        assert_eq!(opus.pricing.unwrap().input_per_mtok_usd, 4.0);

        let haiku = cat.resolve_model(Some("anthropic"), "claude-haiku-4-5");
        assert!(haiku.known);
        assert_eq!(haiku.context_window, 200_000);
        assert!(!haiku.capabilities.adaptive_thinking);
        assert!(!haiku.capabilities.mid_convo_system);

        let haiku_dated = cat.resolve_model(Some("anthropic"), "claude-haiku-4-5-20251001");
        assert!(haiku_dated.known);
        assert_eq!(haiku_dated.id, "claude-haiku-4-5");

        let qualified = cat.resolve_model(None, "anthropic/claude-opus-4-6");
        assert!(qualified.known);
        assert_eq!(qualified.pricing.unwrap().input_per_mtok_usd, 5.0);

        let prefixed = cat.resolve_model(Some("anthropic"), "claude-opus-5-5-20261201");
        assert!(prefixed.known);
        assert_eq!(prefixed.id, "claude-opus-5-5");

        cat.set_default_context_window(64_000);
        let unknown = cat.resolve_model(Some("custom_gw"), "totally-unknown-model-v9");
        assert!(!unknown.known);
        assert_eq!(unknown.context_window, 64_000);

        let local = cat.resolve_model(Some("ollama"), "deepseek-v4-pro:8b");
        assert!(!local.known);
        assert_eq!(local.pricing.unwrap().input_per_mtok_usd, 0.0);
    }

    #[test]
    fn deep_merge_overrides_only_specified_fields() {
        let cat = ModelCatalog::with_builtin_defaults();
        let before = cat.resolve_model(Some("anthropic"), "claude-opus-5-5");
        assert_eq!(before.context_window, 1_000_000);
        assert_eq!(before.pricing.unwrap().output_per_mtok_usd, 20.0);

        cat.merge_json_str(
            r#"{
                "providers": {
                    "anthropic": {
                        "models": {
                            "claude-opus-5-5": {
                                "pricing": { "input": 3.5 }
                            }
                        }
                    },
                    "my_vllm": {
                        "api": "openai_chat",
                        "base_url": "http://gpu-box:8000/v1",
                        "models": {
                            "qwen3-coder-32b": {
                                "context_window": 131072,
                                "max_output_tokens": 16384,
                                "capabilities": { "tool_call": true, "reasoning": true }
                            }
                        }
                    }
                }
            }"#,
        )
        .unwrap();

        let after = cat.resolve_model(Some("anthropic"), "claude-opus-5-5");
        assert_eq!(after.pricing.unwrap().input_per_mtok_usd, 3.5);
        assert_eq!(after.pricing.unwrap().output_per_mtok_usd, 20.0);
        assert_eq!(after.context_window, 1_000_000);
        assert!(after.capabilities.adaptive_thinking);

        let custom = cat.resolve_model(Some("my_vllm"), "qwen3-coder-32b");
        assert!(custom.known);
        assert_eq!(custom.context_window, 131_072);
        assert!(custom.capabilities.reasoning);
    }

    #[test]
    fn remote_format_adapters_parse_all_four_formats() {
        let borril_doc = parse_remote_catalog(
            r#"{"providers":{"acme":{"api":"openai_chat","base_url":"https://acme.test/v1","models":{"acme-1":{"context_window":32768}}}}}"#,
            RemoteCatalogFormat::Borril,
            None,
        )
        .unwrap();
        assert_eq!(
            borril_doc.providers["acme"].models["acme-1"].context_window,
            Some(32_768)
        );

        let mdev_doc = parse_remote_catalog(
            r#"{
                "google": {
                    "id": "google",
                    "name": "Google",
                    "env": ["GEMINI_API_KEY"],
                    "npm": "@ai-sdk/google",
                    "models": {
                        "gemini-test-1": {
                            "id": "gemini-test-1",
                            "name": "Gemini Test 1",
                            "reasoning": true,
                            "reasoning_options": [{"type": "effort", "values": ["low", "high"]}],
                            "tool_call": true,
                            "modalities": {"input": ["text", "image"], "output": ["text"]},
                            "limit": {"context": 500000, "output": 32768},
                            "cost": {"input": 1.25, "output": 5.0, "cache_read": 0.125}
                        }
                    }
                }
            }"#,
            RemoteCatalogFormat::ModelsDev,
            None,
        )
        .unwrap();
        let gm = &mdev_doc.providers["gemini"].models["gemini-test-1"];
        assert_eq!(gm.context_window, Some(500_000));
        assert_eq!(gm.pricing.as_ref().unwrap().input, Some(1.25));
        assert_eq!(
            gm.capabilities.as_ref().unwrap().reasoning_efforts,
            Some(vec!["low".into(), "high".into()])
        );

        let or_doc = parse_remote_catalog(
            r#"{
                "data": [{
                    "id": "vendor/smart-model",
                    "name": "Smart Model",
                    "context_length": 200000,
                    "top_provider": {"max_completion_tokens": 16384},
                    "supported_parameters": ["tools", "reasoning", "structured_outputs"],
                    "architecture": {"input_modalities": ["text", "image"]},
                    "pricing": {
                        "prompt": "0.000003",
                        "completion": "0.000015",
                        "input_cache_read": "0.0000003",
                        "input_cache_write_1h": "0.000006",
                        "overrides": [{
                            "min_prompt_tokens": 150000,
                            "prompt": "0.000006",
                            "completion": "0.00003",
                            "input_cache_read": "0.0000006"
                        }, {
                            "min_prompt_tokens": 100000,
                            "prompt": "0.000004",
                            "completion": "0.00002",
                            "input_cache_read": "0.0000004"
                        }]
                    }
                }]
            }"#,
            RemoteCatalogFormat::OpenRouter,
            Some("openrouter"),
        )
        .unwrap();
        let orm = &or_doc.providers["openrouter"].models["vendor/smart-model"];
        assert_eq!(orm.pricing.as_ref().unwrap().cache_write_1h, Some(6.0));
        assert_eq!(
            orm.pricing.as_ref().unwrap().long_prompt,
            Some(LongPromptPatch {
                above_input_tokens: 99_999,
                input: 6.0,
                output: 30.0,
                cache_read: Some(0.6),
                cache_write: None,
                cache_write_1h: None,
            })
        );
        assert_eq!(orm.context_window, Some(200_000));
        assert_eq!(orm.max_output_tokens, Some(16_384));
        assert_eq!(orm.pricing.as_ref().unwrap().input, Some(3.0));
        assert_eq!(orm.pricing.as_ref().unwrap().output, Some(15.0));
        assert_eq!(orm.pricing.as_ref().unwrap().cache_read, Some(0.3));
        assert_eq!(orm.capabilities.as_ref().unwrap().reasoning, Some(true));

        let oai_doc = parse_remote_catalog(
            r#"{"object":"list","data":[{"id":"llama3.3:70b","max_model_len":65536}]}"#,
            RemoteCatalogFormat::OpenAiModels,
            Some("vllm"),
        )
        .unwrap();
        assert_eq!(
            oai_doc.providers["vllm"].models["llama3.3:70b"].context_window,
            Some(65_536)
        );
    }

    #[test]
    fn merging_a_model_list_keeps_an_existing_providers_api() {
        let cat = ModelCatalog::with_builtin_defaults();
        let doc = parse_remote_catalog(
            r#"{"object":"list","data":[{"id":"gpt-5.5"}]}"#,
            RemoteCatalogFormat::OpenAiModels,
            Some("openai"),
        )
        .unwrap();
        cat.merge_document(&doc);
        assert_eq!(
            cat.provider("openai").unwrap().api,
            ProviderApi::OpenAiResponses
        );

        let doc = parse_remote_catalog(
            r#"{"data":[{"id":"claude-sonnet-4-5","context_length":200000}]}"#,
            RemoteCatalogFormat::OpenRouter,
            Some("anthropic"),
        )
        .unwrap();
        cat.merge_document(&doc);
        assert_eq!(
            cat.provider("anthropic").unwrap().api,
            ProviderApi::AnthropicMessages
        );

        let doc = parse_remote_catalog(
            r#"{"data":[{"id":"local-llama"}]}"#,
            RemoteCatalogFormat::OpenAiModels,
            Some("brand-new"),
        )
        .unwrap();
        cat.merge_document(&doc);
        assert_eq!(
            cat.provider("brand-new").unwrap().api,
            ProviderApi::OpenAiChat
        );
    }

    #[tokio::test]
    async fn remote_refresh_uses_etag_cache_and_falls_back_silently_when_offline() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            let (mut s1, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 2048];
            let _ = s1.read(&mut buf).await;
            let body = r#"{"data":[{"id":"local-llama-9b","max_model_len":32768}]}"#;
            let resp1 = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nETag: \"v1\"\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            s1.write_all(resp1.as_bytes()).await.unwrap();
            let _ = s1.shutdown().await;

            let (mut s2, _) = listener.accept().await.unwrap();
            let n = s2.read(&mut buf).await.unwrap_or(0);
            let req2 = String::from_utf8_lossy(&buf[..n]).to_ascii_lowercase();
            assert!(
                req2.contains("if-none-match: \"v1\""),
                "expected conditional ETag header, got: {req2}"
            );
            let resp2 = "HTTP/1.1 304 Not Modified\r\nConnection: close\r\n\r\n";
            s2.write_all(resp2.as_bytes()).await.unwrap();
            let _ = s2.shutdown().await;
        });

        let cache_dir = std::env::temp_dir().join(format!(
            "borril-catalog-test-{}",
            uuid::Uuid::new_v4().simple()
        ));
        let cache_file = cache_dir.join("vllm_models.json");
        let client = reqwest::Client::new();
        let cat = ModelCatalog::with_builtin_defaults();

        let src = RemoteCatalogSource::new(
            format!("http://{addr}/v1/models"),
            RemoteCatalogFormat::OpenAiModels,
        )
        .with_provider_id("vllm")
        .with_cache_path(&cache_file, Duration::from_secs(0));

        let out1 = cat.refresh_remote(&src, &client).await;
        assert!(out1.updated);
        assert!(out1.warnings.is_empty());
        let m = cat.resolve_model(Some("vllm"), "local-llama-9b");
        assert!(m.known);
        assert_eq!(m.context_window, 32_768);

        let out2 = cat.refresh_remote(&src, &client).await;
        assert!(out2.not_modified);
        assert!(out2.from_cache);
        assert!(out2.warnings.is_empty());

        server.await.unwrap();

        let cat_offline = ModelCatalog::with_builtin_defaults();
        let out3 = cat_offline.refresh_remote(&src, &client).await;
        assert!(!out3.warnings.is_empty());
        assert!(out3.from_cache);
        let m_cached = cat_offline.resolve_model(Some("vllm"), "local-llama-9b");
        assert!(m_cached.known);

        let _ = std::fs::remove_dir_all(&cache_dir);
    }

    #[test]
    fn keyless_local_openai_responses_proxy_builds_without_api_key() {
        let cat = ModelCatalog::empty();
        cat.merge_json_str(
            r#"{
                "providers": {
                    "local-proxy": {
                        "api": "openai_responses",
                        "base_url": "http://127.0.0.1:18080/v1",
                        "api_key_env": [],
                        "options": {
                            "stateful_continuation": false,
                            "strict_tools": true
                        },
                        "models": {
                            "gpt-6.2-sol": {
                                "context_window": 400000,
                                "max_output_tokens": 128000,
                                "capabilities": {
                                    "reasoning": true,
                                    "tools": true
                                }
                            }
                        }
                    }
                }
            }"#,
        )
        .unwrap();

        let info = cat.provider("local-proxy").unwrap();
        let provider = build_provider(&info, &cat, |_| None).unwrap();
        assert_eq!(provider.id(), "local-proxy");
        let resolved = cat.resolve_model(Some("local-proxy"), "gpt-6.2-sol");
        assert!(resolved.known);
        assert_eq!(resolved.context_window, 400_000);
        assert!(resolved.capabilities.reasoning);
    }

    #[test]
    fn snake_case_local_slot_keeps_a_local_model_off_hosted_entries() {
        for spelling in ["LocalSlot", "local_slot"] {
            let cat = ModelCatalog::with_builtin_defaults();
            cat.merge_json_str(&format!(
                r#"{{"providers": {{"mylocal": {{
                    "api": "openai_chat",
                    "base_url": "http://127.0.0.1:9/v1",
                    "options": {{"cache_mode": "{spelling}"}}
                }}}}}}"#
            ))
            .unwrap();
            assert!(
                cat.resolve_model(Some("openai"), "gpt-5.2")
                    .pricing
                    .is_some()
            );
            let resolved = cat.resolve_model(Some("mylocal"), "gpt-5.2");
            assert!(resolved.pricing.is_none(), "{spelling}");
            assert!(
                resolved.capabilities.reasoning_efforts.is_empty(),
                "{spelling}"
            );
        }
    }
}
