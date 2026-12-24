use crate::limit::Limit;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;

#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct InstanceId {
    pub template_id: String,
    pub key: String,
}

/// Checks that `name` can name an agent or template: non-empty and without `:`.
///
/// An instance id is `{agent}:{key}` split at the first colon, so a colon in the agent
/// name would make another agent's key ambiguous. Keys may contain colons.
///
/// # Errors
///
/// Returns a message naming the problem when `name` is empty or contains `:`.
pub fn validate_agent_name(name: &str) -> Result<(), String> {
    if name.is_empty() {
        return Err("invalid agent name: must not be empty".into());
    }
    if name.contains(':') {
        return Err(format!(
            "invalid agent name '{name}': must not contain ':', which separates an agent from a key"
        ));
    }
    Ok(())
}

impl InstanceId {
    /// Builds an instance id from untrusted input, refusing an agent name that
    /// [`validate_agent_name`] rejects or an empty key.
    ///
    /// # Errors
    ///
    /// Returns the validator's message, or one for an empty key.
    pub fn try_new(template_id: impl Into<String>, key: impl Into<String>) -> Result<Self, String> {
        let id = Self::new(template_id, key);
        id.validate()?;
        Ok(id)
    }

    /// Checks the agent name with [`validate_agent_name`] and that the key is non-empty.
    ///
    /// # Errors
    ///
    /// Returns a message naming the problem.
    pub fn validate(&self) -> Result<(), String> {
        validate_agent_name(&self.template_id)?;
        if self.key.is_empty() {
            return Err(format!(
                "invalid instance id for agent '{}': the key must not be empty",
                self.template_id
            ));
        }
        Ok(())
    }

    pub fn new(template_id: impl Into<String>, key: impl Into<String>) -> Self {
        Self {
            template_id: template_id.into(),
            key: key.into(),
        }
    }

    pub fn canonical(&self) -> String {
        format!("{}:{}", self.template_id, self.key)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum SenderRef {
    Host,
    Instance(InstanceId),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ConcurrencyClass {
    ReadOnlyParallel,
    Exclusive,
    ResourceKeyed(String),
}

impl ConcurrencyClass {
    pub fn is_speculatively_pipelineable(&self) -> bool {
        matches!(self, Self::ReadOnlyParallel)
    }

    pub fn is_mutating(&self) -> bool {
        !matches!(self, Self::ReadOnlyParallel)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum TrustLevel {
    Trusted,
    UntrustedExternal,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum StreamMode {
    LiveText,
    BufferedGated,
    LiveWithRollback,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum StopReason {
    EndTurn,
    ToolUse,
    Length,
    ContentFilter,
    Aborted,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TokenUsage {
    pub input_tokens: u32,
    pub cached_read_tokens: u32,
    pub cache_write_tokens: u32,
    /// The part of `cache_write_tokens` that the provider keeps for an hour.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub cache_write_1h_tokens: u32,
    pub output_tokens: u32,
    pub reasoning_tokens: u32,
}

fn is_zero(tokens: &u32) -> bool {
    *tokens == 0
}

impl TokenUsage {
    pub fn accumulate(&mut self, other: &TokenUsage) {
        self.input_tokens = self.input_tokens.saturating_add(other.input_tokens);
        self.cached_read_tokens = self
            .cached_read_tokens
            .saturating_add(other.cached_read_tokens);
        self.cache_write_tokens = self
            .cache_write_tokens
            .saturating_add(other.cache_write_tokens);
        self.cache_write_1h_tokens = self
            .cache_write_1h_tokens
            .saturating_add(other.cache_write_1h_tokens);
        self.output_tokens = self.output_tokens.saturating_add(other.output_tokens);
        self.reasoning_tokens = self.reasoning_tokens.saturating_add(other.reasoning_tokens);
    }

    pub fn uncached_input_tokens(&self) -> u32 {
        self.input_tokens.saturating_sub(
            self.cached_read_tokens
                .saturating_add(self.cache_write_tokens),
        )
    }

    pub fn cache_hit_rate(&self) -> f64 {
        if self.input_tokens == 0 {
            0.0
        } else {
            (self.cached_read_tokens as f64 / self.input_tokens as f64).clamp(0.0, 1.0)
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReasoningEffort {
    None,
    Low,
    Medium,
    High,
    Max,
    Adaptive,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ContentPart {
    Text {
        text: String,
    },
    Image {
        media_type: String,
        data_or_url: String,
    },
    Document {
        media_type: String,
        data_or_url: String,
        #[serde(default)]
        filename: Option<String>,
    },
    Audio {
        media_type: String,
        data_or_url: String,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReasoningBlock {
    pub provider_kind: String,
    #[serde(default)]
    pub id: Option<String>,
    #[serde(default)]
    pub text: Option<String>,
    #[serde(default)]
    pub signature: Option<String>,
    #[serde(default)]
    pub encrypted_content: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelRef {
    pub provider: String,
    pub model: String,
    #[serde(default)]
    pub reasoning_effort: Option<ReasoningEffort>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelPolicy {
    pub primary: ModelRef,
    pub utility: Option<ModelRef>,
    pub fallback: Option<ModelRef>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub switchable: Vec<ModelRef>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FragmentRole {
    System,
    Developer,
    User,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FragmentKind {
    TurnAborted,
    GateFeedback,
    HostTruthDiff,
    NotebookDiff,
    ProfileUpdate,
    VaultRecall,
    CompactionSummary,
    Custom(String),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextFragment {
    pub kind: FragmentKind,
    pub role: FragmentRole,
    pub text: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CompactionReason {
    Threshold,
    Overflow,
    Background,
    Idle,
    Manual,
}

fn default_compact_reserve() -> u32 {
    16_384
}

/// The context size at which an agent compacts by default, however large its window is.
pub const DEFAULT_COMPACT_AT_TOKENS: u32 = 128_000;

fn default_compact_keep_recent() -> u32 {
    20_000
}

fn default_true() -> bool {
    true
}

fn default_compact_ahead_percent() -> u8 {
    10
}

fn default_idle_compaction_min_tokens() -> Option<u32> {
    Some(100_000)
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BudgetPolicy {
    /// Model calls one turn may make before it wraps up. The agent may then make
    /// `wrap_up_steps` more, the last of them without tools.
    #[serde(default)]
    pub max_steps_per_turn: Limit<u32>,
    /// Spend allowed for one turn, in micro-dollars, counting the whole subagent tree, the
    /// permission judge and compaction. Once reached, subagents stop and the root agent wraps
    /// up within `wrap_up_allowance_microdollars`.
    #[serde(default)]
    pub max_turn_spend_microdollars: Limit<u64>,
    /// The share of the spend cap and of the step limit, in thousandths, at which the agent is
    /// told to start finishing.
    #[serde(default)]
    pub wrap_up_warning_permille: Limit<u32>,
    /// Spend the root agent may add after the cap to finish, in micro-dollars. The cap plus this
    /// is a ceiling no model call is ever reserved past. 0 stops strictly at the cap.
    #[serde(default)]
    pub wrap_up_allowance_microdollars: Limit<u64>,
    /// Model calls an agent may make after its step limit to finish. 0 stops strictly at the
    /// limit.
    #[serde(default)]
    pub wrap_up_steps: Limit<u32>,
    /// Whether the wrap-up notices state the cap, the spend so far and what remains. Unset or
    /// false keeps amounts out of them.
    #[serde(default)]
    pub wrap_up_notice_amounts: Option<bool>,
    /// Model calls allowed across one turn's whole subagent tree.
    #[serde(default)]
    pub max_turn_model_calls: Limit<u32>,
    pub max_model_retries: u8,
    /// The most context an agent uses, even on a model with a larger window.
    pub max_context_tokens: u32,
    /// The context size at which the agent compacts, when that comes before the end of the
    /// window. `None` compacts only when the window, less `compact_reserve_tokens`, is full.
    #[serde(default)]
    pub compact_at_tokens: Option<u32>,
    #[serde(default = "default_compact_reserve")]
    pub compact_reserve_tokens: u32,
    #[serde(default = "default_compact_keep_recent")]
    pub compact_keep_recent_tokens: u32,
    #[serde(default = "default_true")]
    pub compaction_enabled: bool,
    pub idle_evict_ms: u64,
    #[serde(default)]
    pub usable_context_percent: Option<u8>,
    /// How far below the compaction threshold a finished turn starts summarizing in the
    /// background while the prompt cache is still warm, as a percentage of `compact_at_tokens` or
    /// of the context window if that is smaller. 0 turns background compaction off.
    #[serde(default = "default_compact_ahead_percent")]
    pub compact_ahead_percent: u8,
    /// The smallest context, in estimated tokens, that an idle agent summarizes shortly before
    /// the provider's prompt cache expires, so a user who returns later pays for a cold rewrite of
    /// the summary instead of the whole history. `None` turns idle compaction off.
    #[serde(default = "default_idle_compaction_min_tokens")]
    pub idle_compaction_min_tokens: Option<u32>,
}

impl BudgetPolicy {
    pub fn validate(&self) -> Result<(), String> {
        if self.max_steps_per_turn == Limit::At(0) {
            return Err("budget_policy.max_steps_per_turn must be >= 1".into());
        }
        if let Limit::At(p) = self.wrap_up_warning_permille
            && p > 1_000
        {
            return Err("budget_policy.wrap_up_warning_permille must be within 0..=1000".into());
        }
        if self.max_turn_model_calls == Limit::At(0) {
            return Err("budget_policy.max_turn_model_calls must be >= 1".into());
        }
        if self.max_context_tokens == 0 {
            return Err("budget_policy.max_context_tokens must be >= 1".into());
        }
        if self.compact_reserve_tokens >= self.max_context_tokens {
            return Err(format!(
                "budget_policy.compact_reserve_tokens ({}) must be < max_context_tokens ({})",
                self.compact_reserve_tokens, self.max_context_tokens
            ));
        }
        let threshold = self.max_context_tokens - self.compact_reserve_tokens;
        if self.compaction_enabled && self.compact_keep_recent_tokens >= threshold {
            return Err(format!(
                "budget_policy.compact_keep_recent_tokens ({}) must be < max_context_tokens - compact_reserve_tokens ({threshold}); otherwise compaction can never cut",
                self.compact_keep_recent_tokens
            ));
        }
        if self.compaction_enabled
            && let Some(at) = self.compact_at_tokens
            && at <= self.compact_keep_recent_tokens
        {
            return Err(format!(
                "budget_policy.compact_at_tokens ({at}) must be > compact_keep_recent_tokens ({}); otherwise compaction can never cut",
                self.compact_keep_recent_tokens
            ));
        }
        if let Some(pct) = self.usable_context_percent
            && !(1..=100).contains(&pct)
        {
            return Err(format!(
                "budget_policy.usable_context_percent ({pct}) must be within 1..=100"
            ));
        }
        if self.compact_ahead_percent > 50 {
            return Err(format!(
                "budget_policy.compact_ahead_percent ({}) must be within 0..=50",
                self.compact_ahead_percent
            ));
        }
        Ok(())
    }

    pub fn effective_context_window(&self, model_context_window: Option<u32>) -> u32 {
        match model_context_window.filter(|w| *w > 0) {
            Some(model_win) => self.max_context_tokens.min(model_win),
            None => self.max_context_tokens,
        }
    }

    pub fn effective_compaction_threshold(&self, model_context_window: Option<u32>) -> u32 {
        let window = self.effective_context_window(model_context_window);
        let hard = window
            .saturating_sub(self.compact_reserve_tokens)
            .min(self.compact_at_tokens.unwrap_or(u32::MAX));
        match self.usable_context_percent {
            Some(pct) => {
                let clamped = u64::from(pct.clamp(1, 100));
                let soft = ((u64::from(window) * clamped) / 100) as u32;
                hard.min(soft)
            }
            None => hard,
        }
    }

    /// The recent history a compaction keeps word for word on a model with this window:
    /// `compact_keep_recent_tokens`, or half of the compaction threshold when that is less and
    /// the model's window makes the agent compact earlier than the policy asks for.
    pub fn keep_recent_tokens(&self, model_context_window: Option<u32>) -> u32 {
        let threshold = self.effective_compaction_threshold(model_context_window);
        if threshold < self.effective_compaction_threshold(None) {
            self.compact_keep_recent_tokens.min(threshold / 2)
        } else {
            self.compact_keep_recent_tokens
        }
    }

    pub fn background_compaction_threshold(
        &self,
        model_context_window: Option<u32>,
    ) -> Option<u32> {
        if !self.compaction_enabled || self.compact_ahead_percent == 0 {
            return None;
        }
        let filled = self
            .effective_context_window(model_context_window)
            .min(self.compact_at_tokens.unwrap_or(u32::MAX));
        let ahead =
            (u64::from(filled) * u64::from(self.compact_ahead_percent.min(50)) / 100) as u32;
        Some(
            self.effective_compaction_threshold(model_context_window)
                .saturating_sub(ahead),
        )
    }
}

impl Default for BudgetPolicy {
    fn default() -> Self {
        Self {
            max_steps_per_turn: Limit::Unset,
            max_turn_spend_microdollars: Limit::Unset,
            wrap_up_warning_permille: Limit::Unset,
            wrap_up_allowance_microdollars: Limit::Unset,
            wrap_up_steps: Limit::Unset,
            wrap_up_notice_amounts: None,
            max_turn_model_calls: Limit::Unset,
            max_model_retries: 3,
            max_context_tokens: 400_000,
            compact_at_tokens: Some(DEFAULT_COMPACT_AT_TOKENS),
            compact_reserve_tokens: default_compact_reserve(),
            compact_keep_recent_tokens: default_compact_keep_recent(),
            compaction_enabled: default_true(),
            idle_evict_ms: 30_000,
            usable_context_percent: None,
            compact_ahead_percent: default_compact_ahead_percent(),
            idle_compaction_min_tokens: default_idle_compaction_min_tokens(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolSpec {
    pub name: String,
    pub description: String,
    pub params_schema: Value,
    pub concurrency: ConcurrencyClass,
    pub trust: TrustLevel,
    pub deferred: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillSummary {
    pub id: String,
    pub summary: String,
    pub body_md: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PortSpec {
    pub id: String,
    pub output_schema: Option<Value>,
    pub stream_mode: StreamMode,
    pub has_verifier_gate: bool,
    pub max_gate_retries: u8,
    #[serde(default)]
    pub reasoning_effort: Option<ReasoningEffort>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CoreProfileSlotSpec {
    pub name: String,
    pub max_entries: usize,
    pub max_entry_chars: usize,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CoreProfileSchema {
    pub max_total_chars: usize,
    pub slots: Vec<CoreProfileSlotSpec>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CoreProfile {
    #[serde(default)]
    pub slots: BTreeMap<String, BTreeMap<String, String>>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ProfilePatch {
    Upsert {
        slot: String,
        key: String,
        value: String,
    },
    Retire {
        slot: String,
        key: String,
    },
}

impl CoreProfile {
    pub fn apply_patch(
        &mut self,
        schema: &CoreProfileSchema,
        patch: &ProfilePatch,
    ) -> Result<(), String> {
        match patch {
            ProfilePatch::Upsert { slot, key, value } => {
                let slot_spec = schema
                    .slots
                    .iter()
                    .find(|s| s.name == *slot)
                    .ok_or_else(|| format!("unknown CoreProfile slot '{slot}'"))?;
                if value.chars().count() > slot_spec.max_entry_chars {
                    return Err(format!(
                        "entry for '{slot}.{key}' exceeds max_entry_chars ({})",
                        slot_spec.max_entry_chars
                    ));
                }
                let current_total = self.total_chars();
                let map = self.slots.entry(slot.clone()).or_default();
                let is_new = !map.contains_key(key);
                if is_new && map.len() >= slot_spec.max_entries {
                    return Err(format!(
                        "slot '{slot}' is full (max_entries = {}); retire an entry first",
                        slot_spec.max_entries
                    ));
                }
                let prev_len = map.get(key).map(|v| v.chars().count()).unwrap_or(0);
                let new_total = current_total - prev_len + value.chars().count();
                if schema.max_total_chars > 0 && new_total > schema.max_total_chars {
                    return Err(format!(
                        "CoreProfile total chars ({new_total}) exceeds max_total_chars ({})",
                        schema.max_total_chars
                    ));
                }
                map.insert(key.clone(), value.clone());
                Ok(())
            }
            ProfilePatch::Retire { slot, key } => {
                if let Some(map) = self.slots.get_mut(slot) {
                    map.remove(key);
                }
                Ok(())
            }
        }
    }

    pub fn total_chars(&self) -> usize {
        self.slots
            .values()
            .flat_map(|m| m.values())
            .map(|v| v.chars().count())
            .sum()
    }
}

fn default_auto_recall_limit() -> usize {
    5
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum SpawnMode {
    CleanRoom { brief: Value },
    WarmFork { brief: Value },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TemplateSpec {
    pub id: String,
    pub version: String,
    pub persona: String,
    pub model_policy: ModelPolicy,
    pub pinned_skills: Vec<SkillSummary>,
    pub available_skills: Vec<SkillSummary>,
    pub tools: Vec<ToolSpec>,
    #[serde(default)]
    pub allowed_subagents: Vec<String>,
    #[serde(default)]
    pub max_subagent_depth: Limit<u8>,
    pub ports: Vec<PortSpec>,
    pub core_profile_schema: CoreProfileSchema,
    pub budget_policy: BudgetPolicy,
    #[serde(default)]
    pub auto_recall_vault: bool,
    #[serde(default = "default_auto_recall_limit")]
    pub auto_recall_limit: usize,
    #[serde(default)]
    pub background_review: bool,
    #[serde(default)]
    pub time: crate::time::TimeSettings,
    #[serde(default, skip_serializing_if = "PromptLayers::is_empty")]
    pub prompt: PromptLayers,
}

/// The built-in parts of an agent's system prompt, resolved to text when the template is
/// registered. Empty parts are left out, so a default value renders the persona alone.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PromptLayers {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub base: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub purpose: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub app_instructions: Vec<InstructionBlock>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub environment: String,
}

impl PromptLayers {
    pub fn is_empty(&self) -> bool {
        self.base.is_empty()
            && self.purpose.is_none()
            && self.app_instructions.is_empty()
            && self.environment.is_empty()
    }

    pub fn byte_len(&self) -> usize {
        self.base.len()
            + self.purpose.as_ref().map_or(0, String::len)
            + self
                .app_instructions
                .iter()
                .map(|b| b.source.len() + b.text.len() + 48)
                .sum::<usize>()
            + self.environment.len()
    }
}

/// Instructions from a plugin or from a project file, ranked below the base rules and the role.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstructionBlock {
    pub kind: InstructionSource,
    pub source: String,
    pub text: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InstructionSource {
    Plugin,
    Project,
}

impl TemplateSpec {
    pub fn port(&self, port_id: &str) -> Option<&PortSpec> {
        self.ports.iter().find(|p| p.id == port_id)
    }

    pub fn tool(&self, tool_name: &str) -> Option<&ToolSpec> {
        self.tools.iter().find(|t| t.name == tool_name)
    }

    pub fn allows_subagent(&self, template_id: &str) -> bool {
        self.allowed_subagents.iter().any(|id| id == template_id)
    }

    pub fn validate(&self) -> Result<(), String> {
        self.budget_policy.validate()?;
        self.time.validate()?;
        if self.ports.is_empty() {
            return Err(format!("template '{}' declares no ports", self.id));
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Envelope {
    pub turn_id: String,
    pub port_id: String,
    pub sender: SenderRef,
    pub payload: Value,
    #[serde(default)]
    pub attachments: Vec<ContentPart>,
    pub host_truth: Option<Value>,
    pub timestamp_ms: u64,
    /// Instructions and skills a user's command adds ahead of this message.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub preamble: Vec<InputPreamble>,
    /// Where the message came from: a wake, and who sent it.
    #[serde(default)]
    pub provenance: crate::permissions::Provenance,
}

/// Text a command places in the history just before the user's message.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct InputPreamble {
    /// The text the model reads.
    pub text: String,
    /// The skill this text loads, which then stays loaded for the rest of the session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub loaded_skill: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SteerMessage {
    pub content: String,
    pub timestamp_ms: u64,
    /// Store sequence of the persisted steer, or 0 when it was never persisted.
    #[serde(default)]
    pub seq: u64,
    /// Who sent the steer, as shown to a reader; recorded in the history entry's
    /// [`EntryMetadata::sender`](crate::EntryMetadata::sender).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sender: Option<String>,
}

/// What a tool recorded about a call's effect while the call still ran.
///
/// It says that the effect happened, so a call that ends without its result is answered with
/// it instead of being treated as unknown.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolReceipt {
    /// The turn the call belongs to.
    pub turn_id: String,
    /// The call.
    pub call_id: String,
    /// What the model reads about the effect, with secrets already masked.
    pub content: Value,
    /// Whether the tool's output is trusted.
    pub trust: TrustLevel,
    /// When it was recorded, in milliseconds since the Unix epoch.
    pub created_at_ms: u64,
}

impl ToolReceipt {
    /// Returns the result the model gets for a call that left `content` as its receipt and
    /// then ended without a result.
    pub fn result_content(content: Value) -> Value {
        serde_json::json!({ "receipt": content, "note": RECEIPT_NOTE })
    }
}

/// What the model reads beside the receipt of a call that ended without its result.
pub const RECEIPT_NOTE: &str = "The call was interrupted before it returned, but it had recorded this receipt: what the receipt says did happen, so don't do it again.";

/// What the model reads after the reason a call ended without its result, when the tool had
/// been called: a host that went away, a timeout, a stop or a cancellation.
pub const MAY_HAVE_RUN: &str =
    "The call may already have run, so check what it did before calling it again.";

/// A notice the host adds to an instance's history for the model to read as a system notice.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostNotice {
    /// The notice text.
    pub text: String,
    /// When the notice arrived, in milliseconds since the Unix epoch.
    pub timestamp_ms: u64,
}

/// The longest notice text, in bytes, a host can add. Longer text is cut at a character
/// boundary.
pub const MAX_HOST_NOTICE_BYTES: usize = 2048;

impl HostNotice {
    /// Creates a notice, cutting text longer than [`MAX_HOST_NOTICE_BYTES`].
    pub fn new(text: impl Into<String>, timestamp_ms: u64) -> Self {
        let mut text = text.into();
        if text.len() > MAX_HOST_NOTICE_BYTES {
            let mut cut = MAX_HOST_NOTICE_BYTES;
            while !text.is_char_boundary(cut) {
                cut -= 1;
            }
            text.truncate(cut);
        }
        Self { text, timestamp_ms }
    }
}

/// Maximum UTF-8 byte length of one host-side pinned notebook diff injected into conversation
/// history. Larger diffs are truncated on a line boundary with a note to read the document.
pub const MAX_NOTEBOOK_DIFF_BYTES: usize = 8 * 1024;

/// A host-side change to a pinned notebook document injected append-only into Layer 3 without
/// mutating the epoch's frozen Layer 2 baseline.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NotebookDiff {
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rev: Option<String>,
    pub diff: String,
    pub timestamp_ms: u64,
}

impl NotebookDiff {
    pub fn new(
        path: impl Into<String>,
        rev: Option<String>,
        diff: impl Into<String>,
        timestamp_ms: u64,
    ) -> Self {
        let path = path.into();
        let mut diff = diff.into();
        if diff.len() > MAX_NOTEBOOK_DIFF_BYTES {
            let note = "\n… [diff truncated; use `read` for full content]";
            let budget = MAX_NOTEBOOK_DIFF_BYTES.saturating_sub(note.len());
            let mut cut = budget;
            while cut > 0 && !diff.is_char_boundary(cut) {
                cut -= 1;
            }
            if let Some(nl) = diff[..cut].rfind('\n')
                && nl > 0
            {
                cut = nl;
            }
            diff.truncate(cut);
            diff.push_str(note);
        }
        Self {
            path,
            rev,
            diff,
            timestamp_ms,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum OnSteerPolicy {
    Cancel,
    Keep,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingInteraction {
    pub interaction_id: String,
    pub kind: String,
    pub prompt: String,
    pub payload: Value,
    pub on_steer: OnSteerPolicy,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum DenialSource {
    User,
    Policy,
    Judge,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ResumeDecision {
    Approve,
    Edit {
        new_args: Value,
    },
    Reject {
        source: DenialSource,
        reason: String,
    },
    /// Answers a question the model asked with `ask_user`. The answers become the call's
    /// result; they never approve a call or change a mode.
    Answer {
        answers: Vec<crate::dialog::DialogAnswer>,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum CancelScope {
    Turn,
    Tree,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum CancelReason {
    UserStop { scope: CancelScope },
    DaemonHandoff,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum FailureCode {
    UnknownPort,
    BudgetExhausted,
    TruncatedToolCalls,
    GuardrailHalted,
    ModelFatal,
    ContentFiltered,
    Cancelled,
    PoisonMessage,
    RecoveryRequired,
    TruncatedOutput,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum TurnOutcome {
    Completed {
        output: Value,
        usage: TokenUsage,
    },
    Suspended {
        interaction: PendingInteraction,
        usage: TokenUsage,
    },
    GateFailed {
        last_draft: Value,
        diagnostics: String,
        usage: TokenUsage,
    },
    Failed {
        code: FailureCode,
        detail: String,
        usage: TokenUsage,
    },
    /// The turn reached the ceiling of its spend cap plus wrap-up allowance, or its last
    /// allowed step or its time limit, before it could answer. `output` is Borril's short
    /// closing message naming the limit, which the history keeps; a host may word its own
    /// instead.
    BudgetExhausted {
        output: Value,
        usage: TokenUsage,
    },
}
