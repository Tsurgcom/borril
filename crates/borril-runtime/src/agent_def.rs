use crate::prompts::{BasePrompt, EnvironmentPrompt, ProjectInstructions, PromptSettings};
use crate::runtime::{BorrilRuntime, RuntimeError};
use crate::skills::{FileSkillCatalog, FileSkillError, SkillResources};
use crate::typed_tool::{Tool, ToolRegistrationMeta, tool_spec_of};
use borril_kernel::{
    BudgetPolicy, CoreProfileSchema, Limit, ModelPolicy, ModelRef, PortSpec, ReasoningEffort,
    SkillSummary, StreamMode, TemplateSpec, TimeSettings, ToolSpec,
};
use futures::future::BoxFuture;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

pub const DEFAULT_PORT_ID: &str = "ask";

/// Parses `provider/model` into a [`ModelRef`], using `default_provider` when no provider is
/// given.
///
/// # Errors
///
/// Returns [`RuntimeError::Validation`] when the provider or model is missing or empty.
pub fn parse_model_reference(
    spec: &str,
    default_provider: Option<&str>,
    effort: Option<ReasoningEffort>,
) -> Result<ModelRef, RuntimeError> {
    if let Some((provider, model)) = spec.split_once('/') {
        let provider = provider.trim();
        let model = model.trim();
        if provider.is_empty() || model.is_empty() {
            return Err(RuntimeError::Validation(format!(
                "invalid model '{spec}': both provider and model must be non-empty"
            )));
        }
        return Ok(ModelRef {
            provider: provider.to_string(),
            model: model.to_string(),
            reasoning_effort: effort,
        });
    }
    let Some(provider) = default_provider else {
        return Err(RuntimeError::Validation(format!(
            "invalid model '{spec}': expected 'provider/model' (e.g. 'anthropic/claude-sonnet-5')"
        )));
    };
    let provider = provider.trim();
    let model = spec.trim();
    if provider.is_empty() || model.is_empty() {
        return Err(RuntimeError::Validation(format!(
            "invalid model '{spec}': both provider and model must be non-empty"
        )));
    }
    Ok(ModelRef {
        provider: provider.to_string(),
        model: model.to_string(),
        reasoning_effort: effort,
    })
}

type ToolRegistration = Arc<dyn Fn(BorrilRuntime) -> BoxFuture<'static, ()> + Send + Sync>;

#[derive(Clone)]
pub(crate) struct AttachedTool {
    pub(crate) meta: ToolRegistrationMeta,
    pub(crate) register: ToolRegistration,
}

impl AttachedTool {
    pub(crate) fn name(&self) -> &str {
        self.meta
            .spec
            .as_ref()
            .map_or("", |spec| spec.name.as_str())
    }
}

impl std::fmt::Debug for AttachedTool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AttachedTool")
            .field("name", &self.name())
            .finish_non_exhaustive()
    }
}

#[doc = include_str!("../agent-definition.md")]
#[derive(Clone, Debug)]
pub struct AgentDef {
    id: String,
    version: String,
    instructions: String,
    primary_model: Option<String>,
    primary_provider: Option<String>,
    primary_reasoning: Option<ReasoningEffort>,
    utility_model: Option<String>,
    fallback_model: Option<String>,
    switchable_models: Vec<String>,
    switchable_to_every_model: bool,
    tool_names: Vec<String>,
    explicit_tool_specs: Vec<ToolSpec>,
    attached_tools: Vec<AttachedTool>,
    pinned_skills: Vec<SkillSummary>,
    available_skills: Vec<SkillSummary>,
    file_skill_resources: SkillResources,
    allowed_subagents: Vec<String>,
    max_subagent_depth: Limit<u8>,
    manage_subagents: bool,
    ports: Vec<PortSpec>,
    core_profile_schema: CoreProfileSchema,
    budget_policy: BudgetPolicy,
    auto_recall_vault: bool,
    auto_recall_limit: usize,
    background_review: bool,
    time: TimeSettings,
    plugins: Vec<String>,
    commands: crate::CommandSet,
    prompt: PromptSettings,
    notebook: Option<crate::NotebookConfig>,
}

impl AgentDef {
    pub fn new(id: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            version: "1".into(),
            instructions: String::new(),
            primary_model: None,
            primary_provider: None,
            primary_reasoning: None,
            utility_model: None,
            fallback_model: None,
            switchable_models: Vec::new(),
            switchable_to_every_model: false,
            tool_names: Vec::new(),
            explicit_tool_specs: Vec::new(),
            attached_tools: Vec::new(),
            pinned_skills: Vec::new(),
            available_skills: Vec::new(),
            file_skill_resources: SkillResources::new(),
            allowed_subagents: Vec::new(),
            max_subagent_depth: Limit::Unset,
            manage_subagents: false,
            ports: Vec::new(),
            core_profile_schema: CoreProfileSchema::default(),
            budget_policy: BudgetPolicy::default(),
            auto_recall_vault: false,
            auto_recall_limit: 5,
            background_review: false,
            time: TimeSettings::default(),
            plugins: Vec::new(),
            commands: crate::CommandSet::default(),
            prompt: PromptSettings::default(),
            notebook: None,
        }
    }

    /// Enables the store-backed session notebook with custom limits.
    pub fn notebook(mut self, config: crate::NotebookConfig) -> Self {
        self.notebook = Some(config);
        self
    }

    /// Enables the store-backed session notebook with [`NotebookConfig::default`](crate::NotebookConfig::default).
    pub fn with_notebook(self) -> Self {
        self.notebook(crate::NotebookConfig::default())
    }

    pub(crate) fn take_notebook(&mut self) -> Option<crate::NotebookConfig> {
        self.notebook.take()
    }

    /// Adds a slash command, overriding any built-in, skill or plugin command of that name.
    pub fn command(mut self, command: crate::Command) -> Self {
        self.commands.add(command);
        self
    }

    /// Removes the slash command `name`, whatever registered it.
    pub fn disable_command(mut self, name: impl Into<String>) -> Self {
        self.commands.disable(name);
        self
    }

    pub(crate) fn take_commands(&mut self) -> crate::CommandSet {
        std::mem::take(&mut self.commands)
    }

    pub fn personal(id: impl Into<String>) -> Self {
        Self::new(id)
            .instructions(include_str!("../prompts/personal.md"))
            .auto_recall_vault(true)
            .switchable_to_every_model()
    }

    pub fn work(id: impl Into<String>) -> Self {
        Self::new(id).instructions(include_str!("../prompts/work.md"))
    }

    pub fn id(&self) -> &str {
        &self.id
    }

    pub fn version(mut self, version: impl Into<String>) -> Self {
        self.version = version.into();
        self
    }

    pub fn model(mut self, model: impl Into<String>) -> Self {
        let raw = model.into();
        if let Some((prov, mdl)) = raw.split_once('/') {
            self.primary_provider = Some(prov.to_string());
            self.primary_model = Some(mdl.to_string());
        } else {
            self.primary_model = Some(raw);
        }
        self
    }

    pub fn provider_model(mut self, provider: impl Into<String>, model: impl Into<String>) -> Self {
        self.primary_provider = Some(provider.into());
        self.primary_model = Some(model.into());
        self
    }

    pub fn reasoning_effort(mut self, effort: ReasoningEffort) -> Self {
        self.primary_reasoning = Some(effort);
        self
    }

    /// Sets the model that summarizes a transcript when the prompt cache has expired or the
    /// context overflowed.
    ///
    /// Without one, the runtime uses the cheap model the catalog names for the primary model's
    /// provider, such as `claude-haiku-5-5` on `anthropic`. Pass the primary model to summarize on
    /// it instead.
    pub fn utility_model(mut self, model: impl Into<String>) -> Self {
        self.utility_model = Some(model.into());
        self
    }

    pub fn fallback_model(mut self, model: impl Into<String>) -> Self {
        self.fallback_model = Some(model.into());
        self
    }

    /// Lets the host or the user switch a conversation of this agent to these models, as
    /// `provider/model` or a model of the primary model's provider.
    ///
    /// The primary model and the fallback model are always allowed, so an agent without this
    /// setting can only go back to its own model. A switch applies from the conversation's next
    /// turn, persists across restarts, and is never made by the model. In production every model
    /// listed here needs credentials, a catalog entry and a price.
    ///
    /// # Examples
    ///
    /// ```
    /// use borril_runtime::AgentDef;
    ///
    /// let agent = AgentDef::new("assistant")
    ///     .model("anthropic/claude-sonnet-5-5")
    ///     .switchable_models(["anthropic/claude-opus-5-5", "anthropic/claude-haiku-5-5"]);
    /// # let _ = agent;
    /// ```
    pub fn switchable_models<I, S>(mut self, models: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.switchable_models
            .extend(models.into_iter().map(Into::into));
        self
    }

    /// Lets the host or the user switch this agent to any priced catalog model whose provider
    /// is registered when the agent is.
    ///
    /// Meant for an agent that belongs to its user, such as [`AgentDef::personal`], which
    /// sets it. A provider registered later adds its models when the agent is registered
    /// again.
    ///
    /// # Examples
    ///
    /// ```
    /// use borril_runtime::AgentDef;
    ///
    /// let agent = AgentDef::new("mine")
    ///     .model("anthropic/claude-sonnet-5-5")
    ///     .switchable_to_every_model();
    /// # let _ = agent;
    /// ```
    pub fn switchable_to_every_model(mut self) -> Self {
        self.switchable_to_every_model = true;
        self
    }

    pub(crate) fn take_switchable_to_every_model(&mut self) -> bool {
        std::mem::take(&mut self.switchable_to_every_model)
    }

    pub(crate) fn add_switchable_models(&mut self, models: Vec<String>) {
        self.switchable_models.extend(models);
    }

    pub fn instructions(mut self, instructions: impl Into<String>) -> Self {
        self.instructions = instructions.into();
        self
    }

    pub fn system(self, system_prompt: impl Into<String>) -> Self {
        self.instructions(system_prompt)
    }

    /// Says in one line who the agent serves and what for, such as `Coach Sam towards a
    /// half marathon in April`.
    ///
    /// It appears right after the base rules, ahead of the instructions, so the model reads
    /// every request through it.
    ///
    /// # Examples
    ///
    /// ```
    /// use borril_runtime::AgentDef;
    ///
    /// let coach = AgentDef::new("coach")
    ///     .purpose("Help the user train for and finish their first half marathon.")
    ///     .instructions("Plan weekly runs and adjust them to how the user feels.");
    /// # let _ = coach;
    /// ```
    pub fn purpose(mut self, purpose: impl Into<String>) -> Self {
        self.prompt.purpose = Some(purpose.into());
        self
    }

    /// Chooses the harness rules at the start of the system prompt: Borril's default text,
    /// the minimal version, none, or your own.
    ///
    /// # Examples
    ///
    /// ```
    /// use borril_runtime::{AgentDef, BasePrompt};
    ///
    /// let bare = AgentDef::new("bare").base_prompt(BasePrompt::None);
    /// let own = AgentDef::new("own").base_prompt(BasePrompt::Custom("You are terse.".into()));
    /// # let _ = (bare, own);
    /// ```
    pub fn base_prompt(mut self, base: BasePrompt) -> Self {
        self.prompt.base_prompt = base;
        self
    }

    /// Adds project or app instructions, such as the contents of an `AGENTS.md` file.
    ///
    /// They appear under `source` near the end of the system prompt, ranked below the base
    /// rules and the agent's instructions. Plugins add theirs with
    /// [`PluginRegistrar::project_instructions`](crate::PluginRegistrar::project_instructions).
    pub fn project_instructions(
        mut self,
        source: impl Into<String>,
        text: impl Into<String>,
    ) -> Self {
        self.prompt
            .project_instructions
            .push(ProjectInstructions::new(source, text));
        self
    }

    /// Chooses the `<environment>` block at the end of the system prompt.
    pub fn environment(mut self, environment: EnvironmentPrompt) -> Self {
        self.prompt.environment = environment;
        self
    }

    /// Names where the agent is used, such as `a chat app` or `a terminal`, in the default
    /// environment block.
    pub fn surface(mut self, surface: impl Into<String>) -> Self {
        self.prompt.surface = Some(surface.into());
        self
    }

    /// Replaces every built-in prompt choice at once.
    pub fn prompt_settings(mut self, settings: PromptSettings) -> Self {
        self.prompt = settings;
        self
    }

    pub fn tools<I, S>(mut self, names: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.tool_names.extend(names.into_iter().map(Into::into));
        self
    }

    pub fn tool(mut self, name: impl Into<String>) -> Self {
        self.tool_names.push(name.into());
        self
    }

    /// Registers a tool and enables it for this agent in one step.
    ///
    /// [`RuntimeBuilder::build`](crate::RuntimeBuilder::build) registers the tool with the
    /// runtime, so it needs no separate [`RuntimeBuilder::tool`](crate::RuntimeBuilder::tool)
    /// call. Several agents may attach clones of one tool. The build fails when a tool of the
    /// same name is already registered or attached with a different schema, description,
    /// effect, trust, approval or speculative setting; otherwise the first registration runs
    /// every call to that name.
    ///
    /// # Examples
    ///
    /// ```
    /// use borril_runtime::prelude::*;
    ///
    /// /// Read the current time in a time zone.
    /// #[derive(serde::Deserialize, JsonSchema)]
    /// struct ClockArgs {
    ///     /// IANA time zone, e.g. "Europe/Paris".
    ///     zone: String,
    /// }
    ///
    /// async fn clock(args: ClockArgs, _cx: ToolCx) -> Result<String, ToolError> {
    ///     Ok(format!("12:00 in {}", args.zone))
    /// }
    ///
    /// let agent = AgentDef::new("assistant")
    ///     .model("anthropic/claude-sonnet-5-5")
    ///     .with_tool(tool_fn("clock", clock));
    /// ```
    pub fn with_tool<T: Tool>(mut self, tool: T) -> Self {
        let spec = tool_spec_of(&tool);
        let attributes = crate::typed_tool::ToolAttributes::of_tool(&tool);
        let meta = ToolRegistrationMeta {
            spec: Some(spec.clone()),
            permission: attributes.permission,
            speculative_safe: attributes.speculative_safe,
            runs_in_plan_mode: attributes.runs_in_plan_mode,
            sends_data: attributes.sends_data,
            rule_subject: attributes.rule_subject,
            recovery: attributes.recovery,
        };
        let tool = Arc::new(tool);
        let register: ToolRegistration = Arc::new(move |rt: BorrilRuntime| {
            let tool = tool.clone();
            Box::pin(async move {
                rt.register_typed_tool(tool).await;
            })
        });
        self.explicit_tool_specs.retain(|t| t.name != spec.name);
        self.attached_tools.retain(|t| t.name() != spec.name);
        self.explicit_tool_specs.push(spec);
        self.attached_tools.push(AttachedTool { meta, register });
        self
    }

    pub(crate) fn take_attached_tools(&mut self) -> Vec<AttachedTool> {
        std::mem::take(&mut self.attached_tools)
    }

    pub fn tool_spec(mut self, spec: ToolSpec) -> Self {
        self.explicit_tool_specs.push(spec);
        self
    }

    /// Enables a plugin registered with [`RuntimeBuilder::plugin`](crate::RuntimeBuilder::plugin).
    ///
    /// The plugin's tools and skills join the agent's own, and its instructions join the
    /// system prompt in a `<plugin>` block ranked below the agent's own instructions, in the
    /// order plugins are enabled. The build fails when no
    /// plugin has this name, or when a plugin tool or skill clashes with one of the agent's.
    ///
    /// # Examples
    ///
    /// ```
    /// use borril_runtime::prelude::*;
    ///
    /// let agent = AgentDef::new("coder")
    ///     .model("anthropic/claude-sonnet-5-5")
    ///     .plugin("sandbox");
    /// ```
    pub fn plugin(mut self, name: impl Into<String>) -> Self {
        let name = name.into();
        if !self.plugins.contains(&name) {
            self.plugins.push(name);
        }
        self
    }

    pub(crate) fn take_plugins(&mut self) -> Vec<String> {
        std::mem::take(&mut self.plugins)
    }

    pub fn pinned_skill(mut self, skill: SkillSummary) -> Self {
        self.pinned_skills.push(skill);
        self
    }

    pub fn available_skill(mut self, skill: SkillSummary) -> Self {
        self.available_skills.push(skill);
        self
    }

    pub fn file_skill(
        self,
        catalog: &FileSkillCatalog,
        name: &str,
    ) -> Result<Self, FileSkillError> {
        self.add_file_skill(catalog, name, false)
    }

    pub fn pinned_file_skill(
        self,
        catalog: &FileSkillCatalog,
        name: &str,
    ) -> Result<Self, FileSkillError> {
        self.add_file_skill(catalog, name, true)
    }

    pub fn file_skills(mut self, catalog: &FileSkillCatalog) -> Result<Self, FileSkillError> {
        for name in catalog.names() {
            self = self.file_skill(catalog, name)?;
        }
        Ok(self)
    }

    fn add_file_skill(
        mut self,
        catalog: &FileSkillCatalog,
        name: &str,
        pinned: bool,
    ) -> Result<Self, FileSkillError> {
        if self
            .pinned_skills
            .iter()
            .chain(&self.available_skills)
            .any(|skill| skill.id == name)
        {
            return Err(FileSkillError::Duplicate(name.to_owned()));
        }
        let summary = catalog
            .summary(name)
            .ok_or_else(|| FileSkillError::Missing(name.to_owned()))?;
        if let Some(resources) = catalog
            .resources(name)
            .filter(|resources| !resources.is_empty())
        {
            self.file_skill_resources
                .insert(name.to_owned(), resources.clone());
        }
        if pinned {
            self.pinned_skills.push(summary.clone());
        } else {
            self.available_skills.push(summary.clone());
        }
        Ok(self)
    }

    pub(crate) fn take_file_skill_resources(&mut self) -> SkillResources {
        std::mem::take(&mut self.file_skill_resources)
    }

    pub fn subagents<I, S>(mut self, names: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.allowed_subagents
            .extend(names.into_iter().map(Into::into));
        self
    }

    /// Caps how deep this agent's subagents may nest. Unset, the active profile decides.
    pub fn max_subagent_depth(mut self, depth: impl Into<Limit<u8>>) -> Self {
        self.max_subagent_depth = depth.into();
        self
    }

    /// Gives the agent tools to list, resume and discard the subagents it spawned.
    ///
    /// Adds `list_subagents`, `resume_subagent` and `discard_subagent` next to
    /// `spawn_subagent`. The agent sees and changes only its own subagents, and it can resume
    /// only those whose template [`AgentDef::subagents`] still allows. Building the template
    /// fails if the agent allows no subagents.
    ///
    /// # Examples
    ///
    /// ```
    /// use borril_runtime::AgentDef;
    /// use std::collections::HashMap;
    ///
    /// let spec = AgentDef::new("lead")
    ///     .model("anthropic/claude-sonnet-5-5")
    ///     .subagents(["researcher"])
    ///     .manage_subagents(true)
    ///     .into_template_spec(&HashMap::new(), None)
    ///     .unwrap();
    /// assert!(spec.tools.iter().any(|t| t.name == "resume_subagent"));
    /// ```
    pub fn manage_subagents(mut self, enabled: bool) -> Self {
        self.manage_subagents = enabled;
        self
    }

    /// Caps the model calls in one turn, or lifts the cap with [`Limit::Unlimited`].
    ///
    /// Unset, the active profile decides: `development` has no cap and `production` allows 50.
    /// The last allowed call is told to answer.
    ///
    /// # Examples
    ///
    /// ```
    /// use borril_runtime::{AgentDef, Limit};
    ///
    /// let capped = AgentDef::new("a").max_steps(12);
    /// let open = AgentDef::new("b").max_steps(Limit::Unlimited);
    /// # let _ = (capped, open);
    /// ```
    pub fn max_steps(mut self, max_steps_per_turn: impl Into<Limit<u32>>) -> Self {
        self.budget_policy.max_steps_per_turn = match max_steps_per_turn.into() {
            Limit::At(n) => Limit::At(n.max(1)),
            other => other,
        };
        self
    }

    /// Caps what one turn may spend, in micro-dollars, across its whole subagent tree, the
    /// permission judge and compaction. Unset, the active profile decides.
    ///
    /// Once the cap is reached the turn wraps up within its allowance, set by
    /// [`AgentDef::wrap_up_allowance_microdollars`], and never passes the cap plus the allowance.
    pub fn max_turn_spend_microdollars(mut self, cap: impl Into<Limit<u64>>) -> Self {
        self.budget_policy.max_turn_spend_microdollars = cap.into();
        self
    }

    /// Caps the model calls of one turn's whole subagent tree. Unset, the active profile
    /// decides; `development` derives it as two per step.
    pub fn max_turn_model_calls(mut self, cap: impl Into<Limit<u32>>) -> Self {
        self.budget_policy.max_turn_model_calls = match cap.into() {
            Limit::At(n) => Limit::At(n.max(1)),
            other => other,
        };
        self
    }

    /// Sets the share of the step and spend limits, from 0 to 1, at which every agent in the
    /// turn is told the turn is getting close to its limit. Unset, the active profile decides.
    pub fn wrap_up_warning_at(mut self, share: f64) -> Self {
        let share = if share.is_finite() {
            share.clamp(0.0, 1.0)
        } else {
            1.0
        };
        self.budget_policy.wrap_up_warning_permille = Limit::At((share * 1_000.0).round() as u32);
        self
    }

    /// Sets the extra spend, in micro-dollars, the root agent may use to wrap up once the turn
    /// reaches its spend cap. Zero stops the turn strictly at the cap. Unset, the active
    /// profile decides.
    ///
    /// # Examples
    ///
    /// ```
    /// use borril_runtime::AgentDef;
    ///
    /// let agent = AgentDef::new("a")
    ///     .max_turn_spend_microdollars(2_000_000)
    ///     .wrap_up_allowance_microdollars(250_000);
    /// # let _ = agent;
    /// ```
    pub fn wrap_up_allowance_microdollars(mut self, allowance: u64) -> Self {
        self.budget_policy.wrap_up_allowance_microdollars = Limit::At(allowance);
        self
    }

    /// Sets how many extra model calls the agent may use to wrap up once the turn reaches its
    /// step limit; the last of them runs without tools. Unset, the active profile decides.
    pub fn wrap_up_steps(mut self, steps: u32) -> Self {
        self.budget_policy.wrap_up_steps = Limit::At(steps);
        self
    }

    /// Sets whether the limit notices tell the model the dollar amounts: the cap, the spend so
    /// far and what remains. Unset, the active profile decides, and both profiles leave them
    /// out.
    pub fn wrap_up_notice_amounts(mut self, include: bool) -> Self {
        self.budget_policy.wrap_up_notice_amounts = Some(include);
        self
    }

    /// Sets the most context the agent uses, even on a model with a larger window: 400,000 tokens
    /// by default. [`compact_at_tokens`](Self::compact_at_tokens) decides when it compacts.
    pub fn max_context_tokens(mut self, tokens: u32) -> Self {
        self.budget_policy.max_context_tokens = tokens;
        self
    }

    /// Sets the context size at which the agent compacts: 128,000 tokens by default, or earlier
    /// on a model with a smaller window. `None` waits until the window is almost full.
    pub fn compact_at_tokens(mut self, tokens: impl Into<Option<u32>>) -> Self {
        self.budget_policy.compact_at_tokens = tokens.into();
        self
    }

    pub fn idle_evict(mut self, duration: Duration) -> Self {
        self.budget_policy.idle_evict_ms = duration.as_millis() as u64;
        self
    }

    pub fn budget_policy(mut self, policy: BudgetPolicy) -> Self {
        self.budget_policy = policy;
        self
    }

    pub fn port(mut self, port: PortSpec) -> Self {
        self.ports.push(port);
        self
    }

    pub fn core_profile_schema(mut self, schema: CoreProfileSchema) -> Self {
        self.core_profile_schema = schema;
        self
    }

    pub fn auto_recall_vault(mut self, enabled: bool) -> Self {
        self.auto_recall_vault = enabled;
        self
    }

    pub fn auto_recall_limit(mut self, limit: usize) -> Self {
        self.auto_recall_limit = limit.max(1);
        self
    }

    /// Reviews each finished turn in the background and saves the durable facts it finds to
    /// the session's memory.
    ///
    /// In `allow_all` every fact is saved. In `auto` the judge checks each fact against the
    /// user's requests and only approved facts are saved. In `ask` and `plan`, and in `auto`
    /// without a judge model, nothing is saved, because no one is there to review the write.
    pub fn background_review(mut self, enabled: bool) -> Self {
        self.background_review = enabled;
        self
    }

    /// Sets how the agent keeps time: scheduling tools, message stamps, its default time zone,
    /// a wall-clock budget per turn and proactive wakes.
    ///
    /// With [`TimeSettings::scheduling`] the agent gets the `schedule_wakeup`, `list_schedules`
    /// and `cancel_schedule` tools, bounded by
    /// [`RuntimeConfig::max_agent_schedules`](crate::RuntimeConfig::max_agent_schedules) and
    /// [`RuntimeConfig::min_agent_schedule_delay`](crate::RuntimeConfig::min_agent_schedule_delay).
    /// Scheduling and cancelling change state, so the permission mode reviews them like any
    /// mutating call.
    ///
    /// Message stamps are on by default. Each message that starts a turn is prefixed once, when
    /// it is committed, with its local date and time in the instance's zone and the time since
    /// the previous message. [`Session::set_timezone`](crate::Session::set_timezone) overrides
    /// [`TimeSettings::timezone`] for one instance.
    ///
    /// With [`TimeSettings::turn_budget`] each tool result gets a note with the time used and
    /// left, and a turn that runs out answers with what it has, like one that reaches its step
    /// limit.
    ///
    /// The build fails when the time zone is unknown or a setting is out of bounds.
    ///
    /// # Examples
    ///
    /// ```
    /// use borril_runtime::prelude::*;
    /// use std::time::Duration;
    ///
    /// let agent = AgentDef::new("assistant")
    ///     .model("anthropic/claude-sonnet-5-5")
    ///     .time(TimeSettings {
    ///         scheduling: true,
    ///         timezone: Some("Europe/Berlin".into()),
    ///         turn_budget: Some(Duration::from_secs(600)),
    ///         ..TimeSettings::default()
    ///     });
    /// ```
    pub fn time(mut self, time: TimeSettings) -> Self {
        self.time = time;
        self
    }

    pub fn into_template_spec(
        self,
        registered_specs: &HashMap<String, ToolSpec>,
        default_provider: Option<&str>,
    ) -> Result<TemplateSpec, RuntimeError> {
        let mut skill_ids = HashSet::new();
        for skill in self.pinned_skills.iter().chain(&self.available_skills) {
            if !skill_ids.insert(skill.id.as_str()) {
                return Err(RuntimeError::Validation(format!(
                    "agent '{}' configures skill '{}' more than once",
                    self.id, skill.id
                )));
            }
        }
        let primary_provider = self
            .primary_provider
            .or_else(|| default_provider.map(str::to_string))
            .ok_or_else(|| {
                RuntimeError::Validation(format!(
                    "agent '{}' has no provider (use .model(\"provider/model\") or register a single provider)",
                    self.id
                ))
            })?;
        let primary_model = self.primary_model.ok_or_else(|| {
            RuntimeError::Validation(format!("agent '{}' requires .model(...)", self.id))
        })?;
        let primary = parse_model_reference(
            &format!("{primary_provider}/{primary_model}"),
            None,
            self.primary_reasoning,
        )?;

        let parse_opt_model = |raw: Option<String>| -> Result<Option<ModelRef>, RuntimeError> {
            raw.map(|r| parse_model_reference(&r, Some(&primary.provider), None))
                .transpose()
        };

        let mut tools = self.explicit_tool_specs;
        for name in self.tool_names {
            if tools.iter().any(|t| t.name == name) {
                continue;
            }
            if let Some(spec) = registered_specs.get(&name) {
                tools.push(spec.clone());
            } else if let Some(spec) = crate::builtins::tool_spec(&name) {
                tools.push(spec);
            } else {
                return Err(RuntimeError::Validation(format!(
                    "agent '{}' references unknown tool '{name}' (register it with .tool(...) or pass .tool_spec(...))",
                    self.id
                )));
            }
        }
        for tool in &tools {
            crate::typed_tool::check_object_parameters(tool)
                .map_err(|err| RuntimeError::Validation(format!("agent '{}': {err}", self.id)))?;
        }

        let mut time = self.time;
        if let Some(zone) = time.timezone.as_deref() {
            time.timezone = Some(crate::time::canonical_timezone(zone).map_err(
                |err| match err {
                    RuntimeError::Validation(message) => {
                        RuntimeError::Validation(format!("agent '{}': {message}", self.id))
                    }
                    other => other,
                },
            )?);
        }
        time.validate()
            .map_err(|err| RuntimeError::Validation(format!("agent '{}': {err}", self.id)))?;

        if self.manage_subagents {
            if self.allowed_subagents.is_empty() {
                return Err(RuntimeError::Validation(format!(
                    "agent '{}' manages subagents but allows none; add them with .subagents(...)",
                    self.id
                )));
            }
            for spec in crate::subagent::subagent_tool_specs() {
                if !tools.iter().any(|t| t.name == spec.name) {
                    tools.push(spec);
                }
            }
        }

        if time.scheduling {
            for spec in crate::schedules::scheduling_tool_specs() {
                if !tools.iter().any(|t| t.name == spec.name) {
                    tools.push(spec);
                }
            }
        }

        let ports = if self.ports.is_empty() {
            vec![PortSpec {
                id: DEFAULT_PORT_ID.into(),
                output_schema: None,
                stream_mode: StreamMode::LiveText,
                has_verifier_gate: false,
                max_gate_retries: 0,
                reasoning_effort: None,
            }]
        } else {
            self.ports
        };

        let utility = parse_opt_model(self.utility_model)?;
        let fallback = parse_opt_model(self.fallback_model)?;
        let mut switchable: Vec<ModelRef> = Vec::new();
        let mut seen = std::collections::HashSet::new();
        for raw in self.switchable_models {
            if let Some(model) = parse_opt_model(Some(raw))?
                && seen.insert((
                    model.provider.clone(),
                    model.model.clone(),
                    model.reasoning_effort.map(crate::models::effort_name),
                ))
            {
                switchable.push(model);
            }
        }

        Ok(TemplateSpec {
            id: self.id,
            version: self.version,
            persona: self.instructions,
            model_policy: ModelPolicy {
                primary,
                utility,
                fallback,
                switchable,
            },
            pinned_skills: self.pinned_skills,
            available_skills: self.available_skills,
            tools,
            allowed_subagents: self.allowed_subagents,
            max_subagent_depth: self.max_subagent_depth,
            ports,
            core_profile_schema: self.core_profile_schema,
            budget_policy: self.budget_policy,
            auto_recall_vault: self.auto_recall_vault,
            auto_recall_limit: self.auto_recall_limit,
            background_review: self.background_review,
            prompt: self.prompt.resolve(&time),
            time,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn primary(agent: AgentDef, default_provider: Option<&str>) -> Result<ModelRef, String> {
        match agent.into_template_spec(&HashMap::new(), default_provider) {
            Ok(spec) => Ok(spec.model_policy.primary),
            Err(RuntimeError::Validation(message)) => Err(message),
            Err(other) => Err(format!("unexpected error: {other}")),
        }
    }

    #[test]
    fn primary_model_is_checked_and_trimmed_like_the_other_models() {
        for model in ["anthropic/", "anthropic/ ", "/claude-sonnet-5-5", " /m"] {
            let err = primary(AgentDef::new("a").model(model), None).unwrap_err();
            assert_eq!(
                err,
                format!("invalid model '{model}': both provider and model must be non-empty")
            );
        }
        assert!(primary(AgentDef::new("a").provider_model("anthropic", ""), None).is_err());
        assert!(primary(AgentDef::new("a").model(" "), Some("anthropic")).is_err());

        let trimmed = primary(
            AgentDef::new("a").model(" anthropic/claude-sonnet-5-5 "),
            None,
        )
        .unwrap();
        assert_eq!(trimmed.provider, "anthropic");
        assert_eq!(trimmed.model, "claude-sonnet-5-5");

        let defaulted = primary(AgentDef::new("a").model("m1"), Some("local")).unwrap();
        assert_eq!(
            (defaulted.provider.as_str(), defaulted.model.as_str()),
            ("local", "m1")
        );
        let nested = primary(AgentDef::new("a").model("openrouter/x/y"), None).unwrap();
        assert_eq!(
            (nested.provider.as_str(), nested.model.as_str()),
            ("openrouter", "x/y")
        );
    }
}
