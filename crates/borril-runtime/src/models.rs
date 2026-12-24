use crate::actor::ActorCommand;
use crate::runtime::{BorrilRuntime, RuntimeError, RuntimeInner};
use borril_kernel::state::ContextUsage;
use borril_kernel::{
    Dialog, DialogOption, DialogQuestion, InstanceId, ModelRef, ReasoningEffort, TemplateSpec,
};
use borril_providers::{ModelProvider, PricingRegistry};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::sync::{Arc, Mutex as StdMutex};
use tokio::sync::oneshot;

/// A model a session may be switched to, as its agent definition allows.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AllowedModel {
    /// Provider of the model.
    pub provider: String,
    /// Model name at the provider.
    pub model: String,
    /// The reasoning effort a switch to this model uses when it names none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_effort: Option<ReasoningEffort>,
    /// The reasoning efforts the model catalog lists for the model. Empty when the catalog does
    /// not say, in which case any effort is accepted.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reasoning_efforts: Vec<ReasoningEffort>,
    /// Whether a price is known for the model, from the catalog or registered in code.
    pub priced: bool,
}

/// Which model and reasoning effort a session runs on, and which it may switch to.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelStatus {
    /// The model and effort the session's next turn runs on.
    pub current: ModelRef,
    /// The model and effort of the agent definition.
    pub definition: ModelRef,
    /// Whether the host or the user switched the session away from its definition.
    pub overridden: bool,
    /// The models the session may switch to, the definition's own first.
    pub allowed: Vec<AllowedModel>,
}

/// What a model or reasoning-effort switch did.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelSwitch {
    /// The model and effort the session ran on before the switch.
    pub previous: ModelRef,
    /// The model and effort the session's next turn runs on.
    pub current: ModelRef,
    /// Whether the session now runs on something other than its definition's model and effort.
    pub overridden: bool,
    /// The context measured against the new model's window and compaction threshold.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<ContextUsage>,
    /// Whether the history is above the new model's compaction threshold, so the next turn
    /// compacts before its first model call.
    pub compacts_before_next_turn: bool,
    /// About how many prompt tokens the next turn sends without a prompt-cache hit, because
    /// the new model has no cache for this conversation yet. 0 when only the effort changed.
    /// `None` when the session is not loaded to measure it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cold_prefix_tokens: Option<u32>,
    /// What writing those tokens to the new model's cache costs, in micro-dollars, when the
    /// model has a price.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cold_prefix_cost_microdollars: Option<u64>,
}

/// A command that waits for a person to confirm it, with the dialog that asks them.
///
/// Nothing was done. Show the dialog, then repeat the same command with a [`Confirmation`]
/// naming the dialog and the option the person chose. A confirmation is stateless: no
/// question is stored, and a confirmation for a different dialog is asked again.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfirmationRequired {
    /// What to ask. Its single question has the option that goes ahead and one that cancels.
    pub dialog: Dialog,
    /// The option of the dialog's question that lets the command go ahead.
    pub confirm_option: String,
}

/// A person's answer to a [`ConfirmationRequired`] dialog, passed when the command is
/// repeated.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Confirmation {
    /// The id of the dialog that was shown.
    pub dialog_id: String,
    /// The option the person chose.
    pub option: String,
}

impl Confirmation {
    /// Confirms `required` with the option that goes ahead.
    pub fn accept(required: &ConfirmationRequired) -> Self {
        Self {
            dialog_id: required.dialog.id.clone(),
            option: required.confirm_option.clone(),
        }
    }
}

/// The option of a model switch confirmation that goes ahead.
pub const SWITCH_OPTION: &str = "switch";
/// The option of a model switch confirmation that keeps the current model.
pub const KEEP_OPTION: &str = "keep";

/// The context size at which a model switch asks first, and the confirmation it was given.
#[derive(Clone, Debug)]
pub struct SwitchGuard {
    pub(crate) threshold: u64,
    pub(crate) confirm: Option<Confirmation>,
}

fn fnv1a(text: &str) -> u64 {
    text.bytes().fold(0xcbf2_9ce4_8422_2325, |h, b| {
        (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3)
    })
}

fn group_thousands(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

impl SwitchGuard {
    pub(crate) fn check(
        &self,
        previous: &ModelRef,
        target: &ModelRef,
        tokens: u32,
        pricing: &PricingRegistry,
    ) -> Result<(), RuntimeError> {
        if tokens == 0 || u64::from(tokens) < self.threshold {
            return Ok(());
        }
        let from = format!("{}/{}", previous.provider, previous.model);
        let to = format!("{}/{}", target.provider, target.model);
        let id = format!("model_switch_{:016x}", fnv1a(&format!("{from}\n{to}")));
        if let Some(confirm) = &self.confirm
            && confirm.dialog_id == id
        {
            return match confirm.option.as_str() {
                SWITCH_OPTION => Ok(()),
                KEEP_OPTION => Err(RuntimeError::Validation(format!(
                    "the switch to {to} was cancelled; the conversation stays on {from}"
                ))),
                other => Err(RuntimeError::Validation(format!(
                    "'{other}' is not an option of the switch confirmation; choose '{SWITCH_OPTION}' or '{KEEP_OPTION}'"
                ))),
            };
        }
        let cost = cold_prefix_cost(pricing, target, tokens)
            .map(|c| format!(", which costs about {}", crate::profile::format_usd(c)))
            .unwrap_or_default();
        let body = format!(
            "This conversation holds about {} tokens of context. {to} has no prompt cache for it \
             yet, so the next turn sends all of them uncached{cost}. Switching back to {from} \
             while its cache is warm costs nothing extra.\n\nYou are asked because the context \
             is at or above `switch_confirm_context_tokens` ({}).",
            group_thousands(u64::from(tokens)),
            group_thousands(self.threshold),
        );
        Err(RuntimeError::ConfirmationRequired(Box::new(
            ConfirmationRequired {
                dialog: Dialog {
                    id: id.clone(),
                    title: truncate_title(&format!("Switch to {to}?")),
                    body,
                    questions: vec![DialogQuestion {
                        id: "confirm".into(),
                        text: truncate_title(&format!("Re-send the context to {to}?")),
                        options: vec![
                            DialogOption {
                                id: SWITCH_OPTION.into(),
                                label: "Switch".into(),
                                description: Some(format!("Move to {to} from the next turn.")),
                            },
                            DialogOption {
                                id: KEEP_OPTION.into(),
                                label: "Keep the current model".into(),
                                description: Some(format!("Stay on {from}.")),
                            },
                        ],
                        multi_select: false,
                        allow_free_text: false,
                        recommended: None,
                    }],
                },
                confirm_option: SWITCH_OPTION.into(),
            },
        )))
    }
}

fn truncate_title(text: &str) -> String {
    if text.chars().count() <= borril_kernel::dialog::MAX_DIALOG_TITLE_CHARS {
        return text.to_string();
    }
    let mut out: String = text
        .chars()
        .take(borril_kernel::dialog::MAX_DIALOG_TITLE_CHARS - 1)
        .collect();
    out.push('…');
    out
}

pub(crate) type SwitchModelReply =
    Arc<StdMutex<Option<oneshot::Sender<Result<ModelSwitch, RuntimeError>>>>>;

pub(crate) fn same_model(a: &ModelRef, b: &ModelRef) -> bool {
    a.provider == b.provider && a.model == b.model
}

fn choices(spec: &TemplateSpec) -> impl Iterator<Item = &ModelRef> {
    let policy = &spec.model_policy;
    std::iter::once(&policy.primary)
        .chain(policy.fallback.as_ref())
        .chain(policy.switchable.iter())
}

pub(crate) fn allowed_models(spec: &TemplateSpec) -> Vec<ModelRef> {
    let mut seen = HashSet::new();
    choices(spec)
        .filter(|m| seen.insert((m.provider.as_str(), m.model.as_str())))
        .cloned()
        .collect()
}

pub(crate) fn is_allowed(spec: &TemplateSpec, choice: &ModelRef) -> bool {
    choices(spec).any(|m| same_model(m, choice))
}

/// Splits what follows `/model` into the model and the reasoning effort. A name in `allowed`
/// may hold spaces. Returns `None` when there are more words than the two.
pub(crate) fn model_and_effort<'a>(
    text: &'a str,
    allowed: &[AllowedModel],
) -> Option<(Option<&'a str>, Option<&'a str>)> {
    let text = text.trim();
    let known = |name: &str| {
        name.split_once('/').is_some_and(|(provider, model)| {
            allowed
                .iter()
                .any(|m| m.provider == provider && m.model == model)
        })
    };
    if known(text) {
        return Some((Some(text), None));
    }
    if let Some((name, effort)) = text.rsplit_once(char::is_whitespace)
        && known(name.trim_end())
    {
        return Some((Some(name.trim_end()), Some(effort)));
    }
    let mut words = text.split_whitespace();
    let split = (words.next(), words.next());
    words.next().is_none().then_some(split)
}

pub(crate) fn with_model(spec: &Arc<TemplateSpec>, choice: Option<&ModelRef>) -> Arc<TemplateSpec> {
    match choice {
        Some(choice) if *choice != spec.model_policy.primary => {
            let mut template = (**spec).clone();
            template.model_policy.primary = choice.clone();
            Arc::new(template)
        }
        _ => spec.clone(),
    }
}

pub(crate) fn effort_name(effort: ReasoningEffort) -> String {
    match serde_json::to_value(effort) {
        Ok(serde_json::Value::String(name)) => name,
        _ => String::new(),
    }
}

pub(crate) fn parse_effort(raw: &str) -> Option<ReasoningEffort> {
    serde_json::from_value(serde_json::Value::String(raw.trim().to_ascii_lowercase())).ok()
}

pub(crate) fn describe(model: &ModelRef) -> String {
    match model.reasoning_effort {
        Some(effort) => format!(
            "{}/{} ({} effort)",
            model.provider,
            model.model,
            effort_name(effort)
        ),
        None => format!("{}/{}", model.provider, model.model),
    }
}

pub(crate) fn cold_prefix_cost(
    pricing: &PricingRegistry,
    model: &ModelRef,
    tokens: u32,
) -> Option<u64> {
    let price = pricing
        .lookup(&model.provider, &model.model)?
        .for_prompt(u64::from(tokens));
    let per_token = price.input_per_mtok_usd.max(price.cache_write_per_mtok_usd);
    Some((f64::from(tokens) * per_token).round() as u64)
}

impl RuntimeInner {
    pub(crate) async fn instance_model(
        &self,
        spec: &Arc<TemplateSpec>,
        stored: Option<&ModelRef>,
        definition_provider: Arc<dyn ModelProvider>,
        instance_id: &InstanceId,
    ) -> (Arc<TemplateSpec>, Arc<dyn ModelProvider>) {
        let Some(choice) = stored else {
            return (spec.clone(), definition_provider);
        };
        if !is_allowed(spec, choice) {
            tracing::warn!(
                instance_id = %instance_id.canonical(),
                model = %describe(choice),
                "the session's chosen model is no longer allowed by its agent; using the agent's model"
            );
            return (spec.clone(), definition_provider);
        }
        if choice.provider == definition_provider.id() {
            return (with_model(spec, Some(choice)), definition_provider);
        }
        match self.get_provider(&choice.provider).await {
            Some(provider) => (with_model(spec, Some(choice)), provider),
            None => {
                tracing::warn!(
                    instance_id = %instance_id.canonical(),
                    model = %describe(choice),
                    "the provider of the session's chosen model is not registered; using the agent's model"
                );
                (spec.clone(), definition_provider)
            }
        }
    }
}

pub(crate) fn checked_switch_context(
    template: &TemplateSpec,
    provider: &dyn ModelProvider,
    model: &ModelRef,
    tokens: u32,
) -> Result<(borril_kernel::state::ContextUsage, bool), RuntimeError> {
    let window = provider.capabilities(&model.model).max_context_tokens;
    let budget = &template.budget_policy;
    let context = borril_kernel::state::ContextUsage {
        tokens,
        compaction_threshold: budget.effective_compaction_threshold(Some(window)),
        context_window: budget.effective_context_window(Some(window)),
    };
    if !budget.compaction_enabled && tokens > context.context_window {
        return Err(RuntimeError::Validation(format!(
            "the conversation holds about {tokens} tokens, more than the {} tokens {}/{} takes, and agent '{}' does not compact; pick a model with a larger context window",
            context.context_window, model.provider, model.model, template.id
        )));
    }
    let compacts = budget.compaction_enabled && tokens > context.compaction_threshold;
    Ok((context, compacts))
}

impl BorrilRuntime {
    fn allowed_model(&self, model: &ModelRef) -> AllowedModel {
        let info = self
            .catalog()
            .resolve_model(Some(&model.provider), &model.model);
        let reasoning_efforts = if info.known {
            info.capabilities
                .reasoning_efforts
                .iter()
                .filter_map(|raw| parse_effort(raw))
                .collect()
        } else {
            Vec::new()
        };
        AllowedModel {
            provider: model.provider.clone(),
            model: model.model.clone(),
            default_effort: model.reasoning_effort,
            reasoning_efforts,
            priced: self
                .pricing()
                .lookup(&model.provider, &model.model)
                .is_some(),
        }
    }

    fn check_effort(
        &self,
        model: &ModelRef,
        effort: Option<ReasoningEffort>,
    ) -> Result<(), RuntimeError> {
        let Some(effort) = effort else {
            return Ok(());
        };
        let info = self
            .catalog()
            .resolve_model(Some(&model.provider), &model.model);
        if !info.known {
            return Ok(());
        }
        let caps = &info.capabilities;
        let listed = &caps.reasoning_efforts;
        let name = effort_name(effort);
        let always_accepted = match effort {
            ReasoningEffort::None => true,
            ReasoningEffort::Adaptive => caps.adaptive_thinking,
            _ => false,
        };
        if !listed.is_empty() && caps.reasoning && !always_accepted {
            if listed.iter().any(|l| l.eq_ignore_ascii_case(&name)) {
                return Ok(());
            }
            return Err(RuntimeError::Validation(format!(
                "{}/{} does not support {name} reasoning effort; it supports {}",
                model.provider,
                model.model,
                listed.join(", ")
            )));
        }
        if caps.reasoning || caps.adaptive_thinking || effort == ReasoningEffort::None {
            return Ok(());
        }
        Err(RuntimeError::Validation(format!(
            "{}/{} does not reason, so it takes no reasoning effort",
            model.provider, model.model
        )))
    }

    async fn definition_spec(
        &self,
        instance_id: &InstanceId,
    ) -> Result<Arc<TemplateSpec>, RuntimeError> {
        Ok(self
            .inner()
            .template_entry(&instance_id.template_id)
            .await?
            .spec
            .clone())
    }

    async fn current_model(
        &self,
        instance_id: &InstanceId,
        spec: &TemplateSpec,
    ) -> Result<ModelRef, RuntimeError> {
        let stored = self
            .store()
            .inspect_instance(instance_id)
            .await?
            .and_then(|info| info.model_override)
            .filter(|choice| is_allowed(spec, choice));
        Ok(stored.unwrap_or_else(|| spec.model_policy.primary.clone()))
    }

    /// Returns the model and reasoning effort a session's next turn runs on, whether the host
    /// or the user switched it, and the models its agent allows.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError::UnknownTemplate`] if the session's template is not registered,
    /// and [`RuntimeError::Store`] if the store cannot be read.
    pub async fn model_status(
        &self,
        instance_id: &InstanceId,
    ) -> Result<ModelStatus, RuntimeError> {
        let spec = self.definition_spec(instance_id).await?;
        let current = self.current_model(instance_id, &spec).await?;
        let definition = spec.model_policy.primary.clone();
        Ok(ModelStatus {
            overridden: current != definition,
            allowed: allowed_models(&spec)
                .iter()
                .map(|m| self.allowed_model(m))
                .collect(),
            current,
            definition,
        })
    }

    /// Switches a session to another model its agent allows, from its next turn.
    ///
    /// `model` is `provider/model`, or a model name when only one allowed model has it.
    /// Without `effort`, the session uses the effort the agent gives that model, if any. A turn
    /// that is running finishes on the model it started with, and the switch waits for it. The
    /// choice is stored with the session and survives restarts. The new model has no prompt
    /// cache for the conversation yet, so its first turn reads the whole prompt uncached; the
    /// result estimates that cost. A history above the new model's compaction threshold is
    /// compacted before the next turn's first model call.
    ///
    /// Only the host or the user switches models: no tool the model can call does.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError::Validation`] when the agent does not allow the model, the model
    /// does not support the effort, a port of the agent sets its own effort and `effort` is
    /// given, the session is suspended on an interaction, or the history does not fit the new
    /// model while the agent's compaction is off. Returns [`RuntimeError::ConfirmationRequired`]
    /// when the switch moves to another model and the conversation's context is at or above the
    /// `switch_confirm_context_tokens` limit, so the next turn would re-send it uncached; repeat
    /// with [`switch_model_confirmed`](Self::switch_model_confirmed). Returns
    /// [`RuntimeError::UnknownTemplate`] and
    /// [`RuntimeError::UnknownProvider`] for unregistered templates and providers,
    /// [`RuntimeError::ProviderNotSetUp`] for a provider without its API key, and
    /// [`RuntimeError::Store`] if the store rejects the write.
    ///
    /// # Examples
    ///
    /// ```
    /// use borril_providers::ScriptedProvider;
    /// use borril_kernel::InstanceId;
    /// use borril_runtime::{AgentDef, BorrilRuntime};
    /// use std::sync::Arc;
    ///
    /// # tokio::runtime::Runtime::new().unwrap().block_on(async {
    /// let rt = BorrilRuntime::builder()
    ///     .provider(Arc::new(ScriptedProvider::new("scripted", vec![])))
    ///     .agent(
    ///         AgentDef::new("assistant")
    ///             .model("scripted/small")
    ///             .switchable_models(["scripted/large"]),
    ///     )
    ///     .build()
    ///     .await
    ///     .unwrap();
    /// let id = InstanceId::new("assistant", "alice");
    /// let switch = rt.switch_model(&id, "large", None).await.unwrap();
    /// assert_eq!(switch.current.model, "large");
    /// assert!(switch.overridden);
    /// # rt.shutdown().await;
    /// # });
    /// ```
    pub async fn switch_model(
        &self,
        instance_id: &InstanceId,
        model: &str,
        effort: Option<ReasoningEffort>,
    ) -> Result<ModelSwitch, RuntimeError> {
        self.switch_model_with(instance_id, model, effort, None)
            .await
    }

    /// Switches models as [`switch_model`](Self::switch_model) does, after a person confirmed
    /// the [`ConfirmationRequired`] dialog an earlier attempt returned.
    ///
    /// A confirmation for another dialog, such as one shown for a different model, is not
    /// counted and the switch asks again.
    ///
    /// # Errors
    ///
    /// The errors of [`switch_model`](Self::switch_model), and [`RuntimeError::Validation`]
    /// when the person chose to keep the current model.
    ///
    /// # Examples
    ///
    /// ```
    /// use borril_providers::ScriptedProvider;
    /// use borril_kernel::{InstanceId, Limit};
    /// use borril_runtime::{AgentDef, BorrilRuntime, Confirmation, LimitName, RuntimeError};
    /// use std::sync::Arc;
    ///
    /// # tokio::runtime::Runtime::new().unwrap().block_on(async {
    /// let rt = BorrilRuntime::builder()
    ///     .provider(Arc::new(ScriptedProvider::new("scripted", vec![
    ///         ScriptedProvider::text("Hello."),
    ///     ])))
    ///     .limit(LimitName::SwitchConfirmContextTokens, Limit::At(1))
    ///     .unwrap()
    ///     .agent(
    ///         AgentDef::new("assistant")
    ///             .model("scripted/small")
    ///             .switchable_models(["scripted/large"]),
    ///     )
    ///     .build()
    ///     .await
    ///     .unwrap();
    /// let id = InstanceId::new("assistant", "alice");
    /// rt.session("assistant", "alice").run("Hi").await.unwrap();
    /// let Err(RuntimeError::ConfirmationRequired(required)) =
    ///     rt.switch_model(&id, "large", None).await
    /// else {
    ///     panic!("a switch above the threshold asks first");
    /// };
    /// assert!(required.dialog.body.contains("uncached"));
    /// let confirm = Confirmation::accept(&required);
    /// let switch = rt.switch_model_confirmed(&id, "large", None, &confirm).await.unwrap();
    /// assert_eq!(switch.current.model, "large");
    /// # rt.shutdown().await;
    /// # });
    /// ```
    pub async fn switch_model_confirmed(
        &self,
        instance_id: &InstanceId,
        model: &str,
        effort: Option<ReasoningEffort>,
        confirm: &Confirmation,
    ) -> Result<ModelSwitch, RuntimeError> {
        self.switch_model_with(instance_id, model, effort, Some(confirm.clone()))
            .await
    }

    async fn switch_model_with(
        &self,
        instance_id: &InstanceId,
        model: &str,
        effort: Option<ReasoningEffort>,
        confirm: Option<Confirmation>,
    ) -> Result<ModelSwitch, RuntimeError> {
        let spec = self.definition_spec(instance_id).await?;
        let allowed = allowed_models(&spec);
        let wanted = model.trim();
        let matches: Vec<&ModelRef> = allowed
            .iter()
            .filter(|m| format!("{}/{}", m.provider, m.model) == wanted)
            .collect();
        let matches = if matches.is_empty() {
            allowed.iter().filter(|m| m.model == wanted).collect()
        } else {
            matches
        };
        let names = || {
            allowed
                .iter()
                .map(|m| format!("{}/{}", m.provider, m.model))
                .collect::<Vec<_>>()
                .join(", ")
        };
        let target = match matches.as_slice() {
            [one] => (*one).clone(),
            [] => {
                return Err(RuntimeError::Validation(format!(
                    "agent '{}' does not allow model '{wanted}'; it allows {}. List more in the agent's switchable models (switchable_models) to allow them",
                    spec.id,
                    names()
                )));
            }
            _ => {
                return Err(RuntimeError::Validation(format!(
                    "model '{wanted}' is ambiguous for agent '{}'; name it as provider/model: {}",
                    spec.id,
                    names()
                )));
            }
        };
        if effort.is_some() {
            self.refuse_port_effort(&spec)?;
        }
        let choice = ModelRef {
            reasoning_effort: effort.or(target.reasoning_effort),
            ..target
        };
        let guard = self.switch_guard(confirm);
        self.apply_model_choice(instance_id, &spec, choice, guard)
            .await
    }

    /// Changes the reasoning effort of a session's current model, from its next turn.
    ///
    /// The effort must be one the model catalog lists for the model. Like
    /// [`switch_model`](Self::switch_model), the choice waits for a running turn, is stored
    /// with the session, and is never made by the model.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError::Validation`] when the model does not support the effort, a port
    /// of the agent sets its own effort, or the session is suspended on an interaction, and the
    /// errors of [`switch_model`](Self::switch_model).
    pub async fn set_reasoning_effort(
        &self,
        instance_id: &InstanceId,
        effort: ReasoningEffort,
    ) -> Result<ModelSwitch, RuntimeError> {
        let spec = self.definition_spec(instance_id).await?;
        self.refuse_port_effort(&spec)?;
        let current = self.current_model(instance_id, &spec).await?;
        let choice = ModelRef {
            reasoning_effort: Some(effort),
            ..current
        };
        self.apply_model_choice(instance_id, &spec, choice, None)
            .await
    }

    /// Puts a session back on its agent definition's model and reasoning effort, from its next
    /// turn.
    ///
    /// # Errors
    ///
    /// The errors of [`switch_model`](Self::switch_model).
    pub async fn reset_model(&self, instance_id: &InstanceId) -> Result<ModelSwitch, RuntimeError> {
        self.reset_model_with(instance_id, None).await
    }

    /// Puts a session back on its definition's model as [`reset_model`](Self::reset_model)
    /// does, after a person confirmed the [`ConfirmationRequired`] dialog an earlier attempt
    /// returned.
    ///
    /// # Errors
    ///
    /// The errors of [`switch_model_confirmed`](Self::switch_model_confirmed).
    pub async fn reset_model_confirmed(
        &self,
        instance_id: &InstanceId,
        confirm: &Confirmation,
    ) -> Result<ModelSwitch, RuntimeError> {
        self.reset_model_with(instance_id, Some(confirm.clone()))
            .await
    }

    async fn reset_model_with(
        &self,
        instance_id: &InstanceId,
        confirm: Option<Confirmation>,
    ) -> Result<ModelSwitch, RuntimeError> {
        let spec = self.definition_spec(instance_id).await?;
        let choice = spec.model_policy.primary.clone();
        let guard = self.switch_guard(confirm);
        self.apply_model_choice(instance_id, &spec, choice, guard)
            .await
    }

    fn switch_guard(&self, confirm: Option<Confirmation>) -> Option<SwitchGuard> {
        let limit = self
            .inner()
            .config_snapshot()
            .limits
            .get(crate::profile::LimitName::SwitchConfirmContextTokens);
        limit
            .value()
            .map(|threshold| SwitchGuard { threshold, confirm })
    }

    fn refuse_port_effort(&self, spec: &TemplateSpec) -> Result<(), RuntimeError> {
        match spec.ports.iter().find(|p| p.reasoning_effort.is_some()) {
            Some(port) => Err(RuntimeError::Validation(format!(
                "agent '{}' sets the reasoning effort of its port '{}' itself, so it cannot be switched",
                spec.id, port.id
            ))),
            None => Ok(()),
        }
    }

    /// The context a subagent holds: measured while it is loaded, otherwise the average
    /// prompt of its last turn's model calls, or of all its calls.
    async fn subagent_context_tokens(&self, instance_id: &InstanceId) -> Result<u32, RuntimeError> {
        let Some(info) = self.inspect(instance_id).await? else {
            return Ok(0);
        };
        if let Some(context) = info.context {
            return Ok(context.tokens);
        }
        Ok(info
            .last_turn_usage
            .filter(|u| u.total_calls > 0)
            .or(Some(info.usage_summary))
            .filter(|u| u.total_calls > 0)
            .map_or(0, |u| {
                u32::try_from(u.tokens_in / u.total_calls).unwrap_or(u32::MAX)
            }))
    }

    async fn apply_model_choice(
        &self,
        instance_id: &InstanceId,
        spec: &Arc<TemplateSpec>,
        choice: ModelRef,
        guard: Option<SwitchGuard>,
    ) -> Result<ModelSwitch, RuntimeError> {
        if choice != spec.model_policy.primary {
            self.check_effort(&choice, choice.reasoning_effort)?;
        }
        let provider = self
            .inner()
            .get_provider(&choice.provider)
            .await
            .ok_or_else(|| self.inner().missing_provider(&choice.provider))?;
        let stored = (choice != spec.model_policy.primary).then_some(choice.clone());
        if let Some(record) = self.store().subagent(&instance_id.key).await?
            && record.template_id == instance_id.template_id
        {
            let _lock = self.inner().acquire_instance_lock(instance_id).await;
            self.inner().reject_if_deleting(instance_id)?;
            let previous = self.current_model(instance_id, spec).await?;
            let tokens = self.subagent_context_tokens(instance_id).await?;
            if let Some(guard) = &guard
                && !same_model(&previous, &choice)
            {
                guard.check(&previous, &choice, tokens, &self.inner().pricing)?;
            }
            let (context, compacts) =
                checked_switch_context(spec, provider.as_ref(), &choice, tokens)?;
            self.store()
                .set_instance_model(
                    instance_id,
                    None,
                    stored.as_ref(),
                    crate::time::now_epoch_ms(),
                )
                .await?;
            let model_changed = !same_model(&previous, &choice);
            let cold_prefix_tokens = if model_changed { tokens } else { 0 };
            return Ok(ModelSwitch {
                cold_prefix_tokens: Some(cold_prefix_tokens),
                cold_prefix_cost_microdollars: cold_prefix_cost(
                    &self.inner().pricing,
                    &choice,
                    cold_prefix_tokens,
                ),
                overridden: stored.is_some(),
                context: Some(context),
                compacts_before_next_turn: compacts,
                previous,
                current: choice,
            });
        }
        let (tx, rx) = oneshot::channel();
        let reply: SwitchModelReply = Arc::new(StdMutex::new(Some(tx)));
        self.inner()
            .send_command_with_retry(instance_id, move |residency| ActorCommand::SwitchModel {
                choice: stored.clone(),
                provider: provider.clone(),
                guard: guard.clone(),
                reply: reply.clone(),
                _residency_guard: residency,
            })
            .await?;
        match rx.await {
            Ok(result) => result,
            Err(_) => Err(RuntimeError::Validation(format!(
                "instance '{}' was unloaded before its model was switched",
                instance_id.canonical()
            ))),
        }
    }
}
