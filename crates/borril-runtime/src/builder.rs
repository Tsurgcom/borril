use crate::agent_def::AgentDef;
use crate::config_file::ConfigFile;
use crate::hooks::HookHandler;
use crate::plugin::Plugin;
use crate::profile::{EffectiveLimits, LimitName, LimitOverrides, LimitSource, Profile};
use crate::runtime::{BorrilRuntime, RuntimeConfig, RuntimeError};
use crate::store::sqlite::SqliteStore;
use crate::store::{BorrilStore, SqliteOptions, SqliteSynchronous};
use crate::telemetry::TelemetryExporter;
use crate::tools::{OutputHygiene, ToolHandler, VerifierGateHandler};
use crate::typed_tool::{Tool, ToolRegistrationMeta};
use borril_kernel::{Limit, TemplateSpec};
use borril_providers::{
    ModelCatalog, ModelPricing, ModelProvider, PricingRegistry, ProviderApi,
    build_provider_from_env,
};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

type DeferredToolReg =
    Box<dyn FnOnce(BorrilRuntime) -> Pin<Box<dyn std::future::Future<Output = ()> + Send>> + Send>;

enum StoreSource {
    InMemory,
    SqliteFile(PathBuf),
    Custom(Arc<dyn BorrilStore>),
}

pub struct RuntimeBuilder {
    store_source: StoreSource,
    sqlite_options: SqliteOptions,
    hygiene: OutputHygiene,
    telemetry: TelemetryExporter,
    config: RuntimeConfig,
    catalog: Option<ModelCatalog>,
    models_files: Vec<PathBuf>,
    load_providers_from_catalog: bool,
    providers: Vec<Arc<dyn ModelProvider>>,
    typed_tools: Vec<DeferredToolReg>,
    raw_tools: Vec<(String, Arc<dyn ToolHandler>)>,
    gates: Vec<(String, Arc<dyn VerifierGateHandler>)>,
    agents: Vec<AgentDef>,
    templates: Vec<TemplateSpec>,
    hooks: Option<Arc<dyn HookHandler>>,
    plugins: Vec<Arc<dyn Plugin>>,
    profile: Option<Profile>,
    config_file: Option<ConfigFile>,
    limit_overrides: LimitOverrides,
    pricing: Vec<(String, ModelPricing)>,
    maintenance: bool,
}

impl Default for RuntimeBuilder {
    fn default() -> Self {
        Self::new()
    }
}

impl RuntimeBuilder {
    pub fn new() -> Self {
        Self {
            store_source: StoreSource::InMemory,
            sqlite_options: SqliteOptions::default(),
            hygiene: OutputHygiene::from_env(),
            telemetry: TelemetryExporter::disabled(),
            config: RuntimeConfig::default(),
            catalog: None,
            models_files: Vec::new(),
            load_providers_from_catalog: false,
            providers: Vec::new(),
            typed_tools: Vec::new(),
            raw_tools: Vec::new(),
            gates: Vec::new(),
            agents: Vec::new(),
            templates: Vec::new(),
            hooks: None,
            plugins: Vec::new(),
            profile: None,
            config_file: None,
            limit_overrides: LimitOverrides::default(),
            pricing: Vec::new(),
            maintenance: true,
        }
    }

    pub fn store(mut self, store: Arc<dyn BorrilStore>) -> Self {
        self.store_source = StoreSource::Custom(store);
        self
    }

    pub fn sqlite_file(mut self, path: impl AsRef<Path>) -> Self {
        self.store_source = StoreSource::SqliteFile(path.as_ref().to_path_buf());
        self
    }

    pub fn sqlite_synchronous(mut self, synchronous: SqliteSynchronous) -> Self {
        self.sqlite_options.synchronous = synchronous;
        self
    }

    /// Sets how credentials are masked and large results spilled. Defaults to
    /// [`OutputHygiene::from_env`], which masks the credentials in the process environment.
    pub fn hygiene(mut self, hygiene: OutputHygiene) -> Self {
        self.hygiene = hygiene;
        self
    }

    pub fn telemetry(mut self, telemetry: TelemetryExporter) -> Self {
        self.telemetry = telemetry;
        self
    }

    pub fn catalog(mut self, catalog: ModelCatalog) -> Self {
        self.catalog = Some(catalog);
        self
    }

    pub fn models_file(mut self, path: impl AsRef<Path>) -> Self {
        self.models_files.push(path.as_ref().to_path_buf());
        self
    }

    pub fn providers_from_catalog(mut self) -> Self {
        self.load_providers_from_catalog = true;
        self
    }

    pub fn provider(mut self, provider: Arc<dyn ModelProvider>) -> Self {
        self.providers.push(provider);
        self
    }

    pub fn tool<T: Tool>(mut self, tool: T) -> Self {
        self.typed_tools.push(Box::new(move |rt: BorrilRuntime| {
            Box::pin(async move {
                let _ = rt.register_typed_tool(tool).await;
            })
        }));
        self
    }

    pub fn raw_tool(mut self, name: impl Into<String>, handler: Arc<dyn ToolHandler>) -> Self {
        self.raw_tools.push((name.into(), handler));
        self
    }

    /// Registers a plugin that agents enable with [`AgentDef::plugin`].
    ///
    /// The plugin is loaded once when the runtime is built and shared by every agent that
    /// enables it. [`build`](Self::build) fails when one of its tools has the name of a tool
    /// registered on the builder or attached to an agent, or of another plugin's tool.
    pub fn plugin(mut self, plugin: impl Plugin) -> Self {
        self.plugins.push(Arc::new(plugin));
        self
    }

    pub fn agent(mut self, agent: AgentDef) -> Self {
        self.agents.push(agent);
        self
    }

    pub fn template(mut self, template: TemplateSpec) -> Self {
        self.templates.push(template);
        self
    }

    pub fn hooks(mut self, hooks: Arc<dyn HookHandler>) -> Self {
        self.hooks = Some(hooks);
        self
    }

    pub fn gate(
        mut self,
        template_or_port_key: impl Into<String>,
        handler: Arc<dyn VerifierGateHandler>,
    ) -> Self {
        self.gates.push((template_or_port_key.into(), handler));
        self
    }

    pub fn lease_duration(mut self, lease: Duration) -> Self {
        self.config.lease_ms = (lease.as_millis() as u64).max(1_000);
        self
    }

    /// Prices models matching `model_pattern` before any agent is registered, so the
    /// production profile accepts a spend cap on them.
    ///
    /// See [`BorrilRuntime::register_pricing`].
    pub fn pricing(mut self, model_pattern: impl Into<String>, pricing: ModelPricing) -> Self {
        self.pricing.push((model_pattern.into(), pricing));
        self
    }

    /// Lets sessions use the `allow_all` permission mode under the production profile, which
    /// otherwise refuses it.
    ///
    /// See [`BorrilRuntime::set_allow_all_confirmed`].
    pub fn confirm_allow_all(mut self, confirmed: bool) -> Self {
        self.config.allow_all_confirmed = confirmed;
        self
    }

    /// Turns off the runtime's own background work, which is on by default.
    ///
    /// With `false`, [`build`](Self::build) recovers nothing and starts no recovery,
    /// idle-compaction or schedule sweeps, so no turn runs unless the caller starts one. Use
    /// it for a short-lived runtime that only reads or deletes data, such as a command-line
    /// deletion, where waking other agents' work would be a side effect.
    pub fn maintenance(mut self, enabled: bool) -> Self {
        self.maintenance = enabled;
        self
    }

    /// Declares that the runtime is the only process using its store.
    ///
    /// See [`BorrilRuntime::set_exclusive_store`].
    pub fn exclusive_store(mut self, exclusive: bool) -> Self {
        self.config.exclusive_store = exclusive;
        self
    }

    pub fn tool_timeout(mut self, timeout: Duration) -> Self {
        self.config.tool_timeout = timeout;
        self
    }

    /// Sets the longest a tool that declares its own timeout may run. Defaults to 30 minutes.
    ///
    /// A tool without its own timeout runs for at most [`tool_timeout`](Self::tool_timeout).
    /// A tool that declares one, such as a shell whose commands may run for minutes, runs
    /// for its declared time, capped at this. Starting or resuming a subagent may take all of
    /// it. A longer `tool_timeout` raises this limit to match.
    pub fn max_tool_timeout(mut self, timeout: Duration) -> Self {
        self.config.max_tool_timeout = timeout;
        self
    }

    pub fn hook_timeout(mut self, timeout: Duration) -> Self {
        self.config.hook_timeout = timeout;
        self
    }

    pub fn hitl_timeout(mut self, timeout: Duration) -> Self {
        self.config.hitl_proxy_timeout = timeout;
        self
    }

    pub fn max_subagent_fanout(mut self, cap: usize) -> Self {
        self.limit_overrides
            .set(
                LimitName::ConcurrentSubagents,
                crate::profile::concurrent_subagents_limit(cap),
            )
            .expect("a clamped concurrent subagent limit is always valid");
        self
    }

    /// Selects the profile whose defaults and startup checks the runtime uses.
    ///
    /// Without it the config file's profile applies, else `development`. The builder does not
    /// read `BORRIL_PROFILE`; read it with [`resolve_profile`](crate::resolve_profile) if the
    /// host wants the environment to choose.
    pub fn profile(mut self, profile: Profile) -> Self {
        self.profile = Some(profile);
        self
    }

    /// Applies a config file: its profile when none was chosen, its catalog, its limits for
    /// the active profile, below the builder's own limits, and its permission rules for the
    /// active profile.
    pub fn config_file(mut self, file: ConfigFile) -> Self {
        self.config_file = Some(file);
        self
    }

    /// Sets one limit for every agent that leaves it unset, above the config file.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError::Validation`] when the value is out of range for the limit.
    ///
    /// # Examples
    ///
    /// ```
    /// # use borril_runtime::{BorrilRuntime, Limit, LimitName, Profile};
    /// let builder = BorrilRuntime::builder()
    ///     .profile(Profile::Production)
    ///     .limit(LimitName::StepsPerTurn, Limit::At(80))?;
    /// # let _ = builder;
    /// # Ok::<(), borril_runtime::runtime::RuntimeError>(())
    /// ```
    pub fn limit(mut self, name: LimitName, limit: Limit<u64>) -> Result<Self, RuntimeError> {
        self.limit_overrides
            .set(name, limit)
            .map_err(RuntimeError::Validation)?;
        Ok(self)
    }

    pub fn speculative_execution(mut self, enabled: bool) -> Self {
        self.config.speculative_execution = enabled;
        self
    }

    pub fn scrub_tags(mut self, tags: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.config.scrub_tags = tags.into_iter().map(Into::into).collect();
        self
    }

    /// Sets how often the runtime looks for idle agents whose prompt cache is about to expire.
    pub fn idle_compaction_sweep_interval(mut self, interval: Duration) -> Self {
        self.config.idle_compaction_sweep_interval = interval;
        self
    }

    /// Sets how often the runtime looks for schedules that are due.
    pub fn schedule_sweep_interval(mut self, interval: Duration) -> Self {
        self.config.schedule_sweep_interval = interval;
        self
    }

    /// Bounds the wake-ups an agent may set itself: at most `max_active` at once, each at least
    /// `min_delay` away.
    pub fn agent_schedule_limits(mut self, max_active: usize, min_delay: Duration) -> Self {
        self.config.max_agent_schedules = max_active;
        self.config.min_agent_schedule_delay = min_delay;
        self
    }

    pub fn max_tool_error_bytes(mut self, bytes: usize) -> Self {
        self.config.max_tool_error_bytes = bytes.max(256);
        self
    }

    pub async fn build(self) -> Result<BorrilRuntime, RuntimeError> {
        let maintenance = self.maintenance;
        let profile = self
            .profile
            .or_else(|| self.config_file.as_ref().and_then(|f| f.profile))
            .unwrap_or_default();
        if profile == Profile::Production && matches!(self.store_source, StoreSource::InMemory) {
            return Err(RuntimeError::Validation(
                "production profile: the runtime needs a durable store; pass sqlite_file(PATH) or store(...) with a file or Postgres database".into(),
            ));
        }
        let store: Arc<dyn BorrilStore> = match self.store_source {
            StoreSource::InMemory => Arc::new(SqliteStore::open_in_memory()?),
            StoreSource::SqliteFile(path) => {
                let mut options = self.sqlite_options;
                if profile == Profile::Production {
                    options.upgrade = crate::store::UpgradePolicy::Explicit;
                }
                Arc::new(SqliteStore::open_file_with_options(path, options)?)
            }
            StoreSource::Custom(s) => s,
        };

        let catalog = self
            .catalog
            .unwrap_or_else(ModelCatalog::with_builtin_defaults);
        let mut config = self.config;
        config.limits = EffectiveLimits::for_profile(profile);
        if let Some(file) = &self.config_file {
            file.apply_catalog(&catalog)
                .map_err(|e| RuntimeError::Validation(e.to_string()))?;
            config
                .limits
                .apply(file.limits(profile), LimitSource::ConfigFile);
        }
        config
            .limits
            .apply(&self.limit_overrides, LimitSource::Flag);
        for path in &self.models_files {
            catalog.merge_file(path).map_err(|e| {
                RuntimeError::Validation(format!(
                    "failed to load models file '{}': {e}",
                    path.display()
                ))
            })?;
        }
        let pricing = PricingRegistry::from_catalog(catalog.clone());

        let rt =
            BorrilRuntime::construct(store, self.hygiene, self.telemetry, pricing, config, false);
        if let Some(file) = &self.config_file {
            rt.set_developer_permission_rules(file.permission_rules(profile));
        }
        for (pattern, price) in self.pricing {
            rt.register_pricing(pattern, price);
        }

        let mut registered_provider_ids: Vec<String> = Vec::new();
        if self.load_providers_from_catalog {
            for info in catalog.providers() {
                let has_key = info
                    .api_key_env
                    .iter()
                    .any(|k| std::env::var(k).ok().is_some_and(|v| !v.trim().is_empty()));
                let has_url = info
                    .base_url_env
                    .iter()
                    .any(|k| std::env::var(k).ok().is_some_and(|v| !v.trim().is_empty()));
                let requires_api_key = matches!(
                    info.api,
                    ProviderApi::AnthropicMessages | ProviderApi::OpenAiResponses
                ) || (!info.api_key_env.is_empty()
                    && info.base_url_env.is_empty());
                let should_register = if requires_api_key {
                    has_key
                } else {
                    has_key || has_url
                };
                if should_register && let Ok(p) = build_provider_from_env(&info, &catalog) {
                    registered_provider_ids.push(p.id().to_string());
                    rt.register_provider(p).await;
                } else if !should_register {
                    let missing = if requires_api_key {
                        &info.api_key_env
                    } else {
                        &info.base_url_env
                    };
                    if !missing.is_empty() {
                        rt.explain_missing_provider(
                            &info.id,
                            format!("set {}", missing.join(" or ")),
                        );
                    }
                }
            }
        }

        for provider in self.providers {
            let pid = provider.id().to_string();
            if !registered_provider_ids.contains(&pid) {
                registered_provider_ids.push(pid);
            }
            rt.register_provider(provider).await;
        }

        let default_provider = if registered_provider_ids.len() == 1 {
            Some(registered_provider_ids[0].clone())
        } else {
            None
        };

        if let Some(hooks) = self.hooks {
            rt.register_hooks(hooks).await;
        }

        for (name, handler) in self.raw_tools {
            rt.register_tool(name, handler).await;
        }

        for reg_fn in self.typed_tools {
            reg_fn(rt.clone()).await;
        }

        let mut agents = self.agents;
        register_attached_tools(&rt, &mut agents).await?;

        register_plugins(&rt, self.plugins).await?;
        if let Some(file) = &self.config_file {
            rt.connect_mcp_servers(&file.mcp_servers(profile)).await?;
        }

        for (key, gate) in self.gates {
            rt.register_gate(key, gate).await;
        }

        let specs = rt.registered_tool_specs().await;
        for mut agent in agents {
            open_every_model(&rt, &mut agent).await;
            let skill_resources = agent.take_file_skill_resources();
            let plugins = agent.take_plugins();
            let commands = agent.take_commands();
            let notebook = agent.take_notebook();
            let tpl = agent.into_template_spec(&specs, default_provider.as_deref())?;
            rt.register_template_full(tpl, &plugins, skill_resources, commands, notebook)
                .await?;
        }

        for tpl in self.templates {
            rt.register_template(tpl).await?;
        }

        if maintenance {
            let _ = rt.reap_and_wake().await?;
            rt.start_recovery_maintenance();
        }

        Ok(rt)
    }
}

impl BorrilRuntime {
    /// Registers an agent on a running runtime, with the tools it carries.
    ///
    /// Use this when the runtime was built before the agent was known, such as by a command
    /// line that reads the agent from a file. Registering an agent under an id that exists
    /// replaces it for sessions loaded afterwards.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError::Validation`] if the agent names no model or provider, a tool it
    /// carries conflicts with a registered one, or a plugin it enables is unknown,
    /// [`RuntimeError::ProviderNotSetUp`] if its model's provider lacks its API key, and
    /// [`RuntimeError::UnknownProvider`] if its model names any other provider that is not
    /// registered.
    ///
    /// # Examples
    ///
    /// ```
    /// # use borril_providers::ScriptedProvider;
    /// # use borril_runtime::{AgentDef, BorrilRuntime};
    /// # use std::sync::Arc;
    /// # #[tokio::main(flavor = "current_thread")]
    /// # async fn main() -> Result<(), Box<dyn std::error::Error>> {
    /// let rt = BorrilRuntime::builder()
    ///     .provider(Arc::new(ScriptedProvider::new("scripted", vec![])))
    ///     .build()
    ///     .await?;
    /// rt.register_agent(AgentDef::new("helper").model("scripted/model")).await?;
    /// assert!(rt.template_generation("helper").await.is_some());
    /// # Ok(())
    /// # }
    /// ```
    pub async fn register_agent(&self, agent: AgentDef) -> Result<(), RuntimeError> {
        let mut agents = [agent];
        register_attached_tools(self, &mut agents).await?;
        let [mut agent] = agents;
        open_every_model(self, &mut agent).await;
        let providers = self.list_providers().await;
        let default_provider = (providers.len() == 1).then(|| providers[0].id.clone());
        let specs = self.registered_tool_specs().await;
        let skill_resources = agent.take_file_skill_resources();
        let plugins = agent.take_plugins();
        let commands = agent.take_commands();
        let notebook = agent.take_notebook();
        let tpl = agent.into_template_spec(&specs, default_provider.as_deref())?;
        self.register_template_full(tpl, &plugins, skill_resources, commands, notebook)
            .await
    }
}

async fn open_every_model(rt: &BorrilRuntime, agent: &mut AgentDef) {
    if !agent.take_switchable_to_every_model() {
        return;
    }
    let providers: Vec<String> = rt
        .list_providers()
        .await
        .into_iter()
        .map(|p| p.id)
        .collect();
    let mut models: Vec<String> = rt
        .catalog()
        .all_models()
        .into_iter()
        .filter(|m| !m.deprecated && m.pricing.is_some() && providers.contains(&m.provider))
        .map(|m| format!("{}/{}", m.provider, m.id))
        .collect();
    models.sort();
    agent.add_switchable_models(models);
}

async fn register_attached_tools(
    rt: &BorrilRuntime,
    agents: &mut [AgentDef],
) -> Result<(), RuntimeError> {
    let mut known: HashMap<String, ToolRegistrationMeta> = rt.registered_tool_meta().await;
    for agent in agents.iter_mut() {
        for tool in agent.take_attached_tools() {
            let name = tool.name().to_string();
            if let Some(existing) = known.get(&name) {
                if !same_registration(existing, &tool.meta) {
                    return Err(RuntimeError::Validation(format!(
                        "agent '{}' attaches a tool named '{name}' that differs from one already registered",
                        agent.id(),
                    )));
                }
                continue;
            }
            (tool.register)(rt.clone()).await;
            known.insert(name, tool.meta);
        }
    }
    Ok(())
}

async fn register_plugins(
    rt: &BorrilRuntime,
    plugins: Vec<Arc<dyn Plugin>>,
) -> Result<(), RuntimeError> {
    let host_tools = rt.global_tool_names().await;
    for plugin in plugins {
        let info = rt.register_shared_plugin(plugin).await?;
        for tool in &info.tools {
            if host_tools.contains(tool) {
                return Err(RuntimeError::Validation(format!(
                    "plugin '{}' provides tool '{tool}', which is already registered as a host tool",
                    info.name
                )));
            }
        }
    }
    Ok(())
}

fn same_registration(a: &ToolRegistrationMeta, b: &ToolRegistrationMeta) -> bool {
    a.spec == b.spec && a.attributes() == b.attributes()
}
