use crate::hooks::{ComposedHooks, HookHandler};
use crate::runtime::{BorrilRuntime, RuntimeError};
use crate::skills::{FileSkillCatalog, SkillResources, skill_resources_from_text};
use crate::tools::ToolHandler;
use crate::typed_tool::{Permission, Tool, tool_spec_of};
use borril_kernel::{InstanceId, SkillSummary, ToolSpec};
use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;

/// A named bundle of tools, skills, hooks and instructions that agents enable by name.
///
/// Register a plugin once with [`RuntimeBuilder::plugin`](crate::RuntimeBuilder::plugin) or
/// [`BorrilRuntime::register_plugin`], then enable it per agent with
/// [`AgentDef::plugin`](crate::AgentDef::plugin). The runtime calls [`Plugin::register`] once
/// and shares what it collects with every instance whose template enables the plugin, so a
/// plugin costs the same memory for one agent as for a million.
///
/// A plugin holds no per-instance state. A tool that needs some derives it on each call from
/// [`ToolCx::instance_id`](crate::ToolCx), for example a directory named after the instance.
///
/// # Examples
///
/// ```
/// use borril_runtime::prelude::*;
///
/// /// Roll a die.
/// #[derive(serde::Deserialize, JsonSchema)]
/// struct RollArgs {
///     /// Number of sides.
///     sides: u32,
/// }
///
/// async fn roll(args: RollArgs, _cx: ToolCx) -> Result<u32, ToolError> {
///     Ok(args.sides.max(1))
/// }
///
/// struct Dice;
///
/// impl Plugin for Dice {
///     fn name(&self) -> &str {
///         "dice"
///     }
///
///     fn register(&self, plugin: &mut PluginRegistrar) {
///         plugin
///             .tool(tool_fn("roll", roll))
///             .instructions("Roll a die whenever the user asks for a random number.");
///     }
/// }
///
/// # #[tokio::main]
/// # async fn main() -> Result<(), Box<dyn std::error::Error>> {
/// # let provider = std::sync::Arc::new(borril_providers::ScriptedProvider::new("mock", vec![]));
/// let rt = BorrilRuntime::builder()
/// #   .provider(provider)
///     .plugin(Dice)
///     .agent(AgentDef::new("game").model("mock/demo-1").plugin("dice"))
///     .build()
///     .await?;
/// assert_eq!(rt.list_plugins().await[0].tools, ["roll"]);
/// # Ok(())
/// # }
/// ```
pub trait Plugin: Send + Sync + 'static {
    /// Returns the name agents enable the plugin by.
    ///
    /// Names are lowercase ASCII letters, digits, `-` and `_`, at most 64 characters.
    fn name(&self) -> &str;

    /// Returns a one-line description for listings.
    fn description(&self) -> &str {
        ""
    }

    /// Adds the plugin's tools, skills, hooks and instructions.
    ///
    /// Called once, when the plugin is registered. Errors from registrar methods that
    /// validate their input are reported when the runtime loads the plugin.
    fn register(&self, plugin: &mut PluginRegistrar);

    /// Removes what the plugin keeps outside the store for an instance whose data is deleted.
    ///
    /// [`BorrilRuntime::delete_instance`] calls it on every registered plugin for the instance
    /// and for each subagent instance below it, after they have stopped and before their
    /// stored data is removed. A retried deletion calls it again, so it must succeed when
    /// there is nothing left to remove. It runs on a blocking thread and may do file system
    /// work. Does nothing by default.
    ///
    /// # Errors
    ///
    /// Returns an error when the data can't be removed. The deletion then fails with
    /// [`RuntimeError::PluginCleanup`] and keeps the stored data, with the instance marked as
    /// being deleted, and the runtime retries it once the deletion's lease expires.
    fn on_instance_deleted(
        &self,
        instance: &InstanceId,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let _ = instance;
        Ok(())
    }
}

type TypedFactory = Box<dyn FnOnce(&BorrilRuntime) -> Arc<dyn ToolHandler> + Send>;

enum PendingHandler {
    Ready(Arc<dyn ToolHandler>),
    Typed(TypedFactory),
}

struct PendingTool {
    spec: ToolSpec,
    attributes: crate::typed_tool::ToolAttributes,
    handler: PendingHandler,
}

/// Collects what a [`Plugin`] contributes when it is registered.
#[derive(Default)]
pub struct PluginRegistrar {
    tools: Vec<PendingTool>,
    skills: Vec<SkillSummary>,
    pinned_skills: Vec<SkillSummary>,
    skill_resources: SkillResources,
    instructions: Vec<String>,
    project_instructions: Vec<crate::ProjectInstructions>,
    environment: Vec<String>,
    session_context: Vec<crate::prompts::SessionContextSource>,
    judge_guidance: Vec<String>,
    secret_sources: Vec<crate::prompts::SecretSource>,
    hooks: Vec<Arc<dyn HookHandler>>,
    checkpoints: Option<Arc<dyn crate::FileCheckpoints>>,
    file_root: Option<Arc<dyn crate::FileRoot>>,
    commands: Vec<crate::Command>,
    errors: Vec<String>,
}

impl PluginRegistrar {
    /// Reports a validation error that makes the runtime reject this plugin on registration.
    pub fn error(&mut self, message: impl Into<String>) {
        self.errors.push(message.into());
    }

    /// Adds a typed tool, such as one built with [`tool_fn`](crate::tool_fn).
    pub fn tool<T: Tool>(&mut self, tool: T) -> &mut Self {
        let spec = tool_spec_of(&tool);
        let attributes = crate::typed_tool::ToolAttributes::of_tool(&tool);
        self.tools.push(PendingTool {
            spec,
            attributes,
            handler: PendingHandler::Typed(Box::new(move |rt: &BorrilRuntime| {
                rt.typed_tool_handler(tool)
            })),
        });
        self
    }

    /// Adds a tool from its spec and an untyped handler that receives the JSON arguments.
    ///
    /// Use this when the schema is only known at run time, for example a tool exported by a
    /// WebAssembly module. The runtime validates arguments against `spec.params_schema`
    /// before the handler runs.
    pub fn raw_tool(&mut self, spec: ToolSpec, handler: Arc<dyn ToolHandler>) -> &mut Self {
        self.raw_tool_with_permission(spec, handler, Permission::default())
    }

    /// Adds an untyped tool whose calls need approval according to `permission`.
    pub fn raw_tool_with_permission(
        &mut self,
        spec: ToolSpec,
        handler: Arc<dyn ToolHandler>,
        permission: Permission,
    ) -> &mut Self {
        self.raw_tool_with_settings(spec, handler, permission, borril_kernel::Recovery::Manual)
    }

    /// Adds an untyped tool whose calls need approval according to `permission`, and whose
    /// calls a restart interrupted are handled as `recovery` says.
    pub fn raw_tool_with_settings(
        &mut self,
        spec: ToolSpec,
        handler: Arc<dyn ToolHandler>,
        permission: Permission,
        recovery: borril_kernel::Recovery,
    ) -> &mut Self {
        self.tools.push(PendingTool {
            spec,
            attributes: crate::typed_tool::ToolAttributes {
                permission,
                recovery,
                ..Default::default()
            },
            handler: PendingHandler::Ready(handler),
        });
        self
    }

    /// Adds a skill the model loads on demand with `load_skill`.
    ///
    /// A loaded skill's instructions are stored in the conversation as a tool result, so a
    /// later version of the plugin never changes what a conversation already loaded.
    pub fn skill(&mut self, skill: SkillSummary) -> &mut Self {
        self.skills.push(skill);
        self
    }

    /// Adds a skill whose instructions are always in the prompt.
    ///
    /// Pinned instructions are part of the static prefix of every request. A later version of
    /// the plugin reaches an existing conversation only when its instance loads again after
    /// hibernating under a template registered after that version, and then replaces the
    /// prefix once without rewriting any earlier entry.
    pub fn pinned_skill(&mut self, skill: SkillSummary) -> &mut Self {
        self.pinned_skills.push(skill);
        self
    }

    /// Attaches text files to a skill, readable with `read_skill_resource`.
    ///
    /// Keys are skill-relative paths such as `references/api.md`. The limits match file
    /// skills: at most 64 files of 64 KiB each.
    pub fn skill_resources<I, P, C>(&mut self, skill_id: &str, files: I) -> &mut Self
    where
        I: IntoIterator<Item = (P, C)>,
        P: Into<String>,
        C: Into<String>,
    {
        match skill_resources_from_text(
            skill_id,
            files.into_iter().map(|(p, c)| (p.into(), c.into())),
        ) {
            Ok(resources) if resources.is_empty() => {}
            Ok(resources) => {
                self.skill_resources.insert(skill_id.to_owned(), resources);
            }
            Err(err) => self.errors.push(err.to_string()),
        }
        self
    }

    /// Adds every skill in a catalog of `SKILL.md` directories, with its resources.
    pub fn file_skills(&mut self, catalog: &FileSkillCatalog) -> &mut Self {
        for name in catalog.names() {
            if let Some(summary) = catalog.summary(name) {
                self.skills.push(summary.clone());
            }
            if let Some(resources) = catalog.resources(name).filter(|r| !r.is_empty()) {
                self.skill_resources
                    .insert(name.to_owned(), resources.clone());
            }
        }
        self
    }

    /// Adds instructions to the system prompt of every agent that enables the plugin.
    ///
    /// They appear in a `<plugin>` block ranked below the base rules and the agent's own
    /// instructions.
    pub fn instructions(&mut self, text: impl Into<String>) -> &mut Self {
        let text = text.into();
        if !text.trim().is_empty() {
            self.instructions.push(text.trim().to_owned());
        }
        self
    }

    /// Adds project or app instructions, such as the contents of an `AGENTS.md` file, to every
    /// agent that enables the plugin.
    ///
    /// They appear in the agent's system prompt under `source`, ranked below the base rules and
    /// the agent's own instructions. Text that is empty or only whitespace is ignored.
    pub fn project_instructions(
        &mut self,
        source: impl Into<String>,
        text: impl Into<String>,
    ) -> &mut Self {
        let text = text.into();
        if !text.trim().is_empty() {
            self.project_instructions
                .push(crate::ProjectInstructions::new(source, text));
        }
        self
    }

    /// Adds lines to the `<environment>` block of every agent that enables the plugin, such as
    /// the working directory and the platform.
    ///
    /// They are fixed when the plugin is registered, so they belong to the cached prefix: give
    /// only what stays the same for the life of the process. Text that is empty or only
    /// whitespace is ignored.
    pub fn environment(&mut self, text: impl Into<String>) -> &mut Self {
        let text = text.into();
        if !text.trim().is_empty() {
            self.environment.push(text.trim().to_owned());
        }
        self
    }

    /// Adds a source of session context: lines about an environment that changes during a
    /// session, such as the state of a project's repository.
    ///
    /// Borril calls `source` when a context epoch begins, at the first turn and after each
    /// compaction, and freezes its lines with the epoch, so they stay in the cached prefix until
    /// the next compaction. Say in the lines that they are a snapshot. `source` runs on a
    /// blocking thread and should return within a second or two; one that takes longer than
    /// five seconds is left out of the epoch.
    pub fn session_context(
        &mut self,
        source: impl Fn() -> Vec<String> + Send + Sync + 'static,
    ) -> &mut Self {
        self.session_context.push(Arc::new(source));
        self
    }

    /// Adds guidance for the judge that decides this plugin's calls in
    /// [`PermissionMode::Auto`](borril_kernel::PermissionMode::Auto), such as which routine
    /// calls serve what users of these tools ask for.
    ///
    /// The judge reads it after Borril's own rules for judging, as the developer's word, for
    /// every agent that enables the plugin, and it never sees text a model, a tool or a web
    /// page wrote there. Write it for the calls the judge would otherwise escalate only because
    /// the user did not name them, and keep the real risks in view. Text that is empty or
    /// only whitespace is ignored.
    pub fn judge_guidance(&mut self, text: impl Into<String>) -> &mut Self {
        let text = text.into();
        if !text.trim().is_empty() {
            self.judge_guidance.push(text.trim().to_owned());
        }
        self
    }

    /// Adds a source of the secret values a conversation has read, which the runtime asks
    /// when it loads the conversation: after a restart, a wake from hibernation or a takeover
    /// by another process.
    ///
    /// `source` gets the name and arguments of every tool call in the conversation's stored
    /// history that ran without an error, oldest first, and returns the secret values those calls read, each with where
    /// it was read, as a tool records them with [`ToolCx::secrets`](crate::ToolCx). The
    /// values join the session's secret set in memory only, so a later call that would send
    /// one off the machine asks a person again. `source` runs on a blocking thread and may
    /// read files.
    pub fn secret_source(
        &mut self,
        source: impl Fn(&[(String, serde_json::Value)]) -> Vec<(String, String)> + Send + Sync + 'static,
    ) -> &mut Self {
        self.secret_sources.push(Arc::new(source));
        self
    }

    /// Adds hooks that run only for instances whose template enables the plugin.
    pub fn hooks(&mut self, hooks: Arc<dyn HookHandler>) -> &mut Self {
        self.hooks.push(hooks);
        self
    }

    /// Provides file checkpoints for agents that enable the plugin, which the host lists and
    /// restores through [`BorrilRuntime::list_checkpoints`] and
    /// [`BorrilRuntime::restore_files`]. A template can enable only one plugin that does.
    pub fn file_checkpoints(&mut self, checkpoints: Arc<dyn crate::FileCheckpoints>) -> &mut Self {
        self.checkpoints = Some(checkpoints);
        self
    }

    /// Declares the file root this plugin manages (such as a project directory or sandbox
    /// workspace) so agents that also enable `notebook` can route `%/` paths and transfer files
    /// across roots with `copy` and `move`. A template can enable only one plugin that does.
    pub fn file_root(&mut self, root: Arc<dyn crate::FileRoot>) -> &mut Self {
        self.file_root = Some(root);
        self
    }

    /// Adds a slash command to every agent that enables the plugin.
    ///
    /// It overrides a built-in of the same name, and the host can override or disable it.
    pub fn command(&mut self, command: crate::Command) -> &mut Self {
        self.commands.push(command);
        self
    }
}

/// What a registered plugin provides, as reported by [`BorrilRuntime::list_plugins`].
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct PluginInfo {
    /// Name agents enable the plugin by.
    pub name: String,
    /// One-line description.
    pub description: String,
    /// Names of the plugin's tools.
    pub tools: Vec<String>,
    /// IDs of the plugin's skills, pinned ones included.
    pub skills: Vec<String>,
    /// Instructions added to the system prompt of each enabling agent.
    pub instructions: String,
    /// Whether the plugin installs hooks.
    pub hooks: bool,
}

pub(crate) struct LoadedTool {
    pub(crate) spec: ToolSpec,
    pub(crate) attributes: crate::typed_tool::ToolAttributes,
    pub(crate) handler: Arc<dyn ToolHandler>,
}

pub(crate) struct LoadedPlugin {
    pub(crate) info: PluginInfo,
    pub(crate) tools: Vec<LoadedTool>,
    pub(crate) skills: Vec<SkillSummary>,
    pub(crate) pinned_skills: Vec<SkillSummary>,
    pub(crate) skill_resources: SkillResources,
    pub(crate) hooks: Option<Arc<dyn HookHandler>>,
    pub(crate) checkpoints: Option<Arc<dyn crate::FileCheckpoints>>,
    pub(crate) file_root: Option<Arc<dyn crate::FileRoot>>,
    pub(crate) commands: Vec<crate::Command>,
    pub(crate) project_instructions: Vec<crate::ProjectInstructions>,
    pub(crate) environment: Vec<String>,
    pub(crate) session_context: Vec<crate::prompts::SessionContextSource>,
    pub(crate) judge_guidance: Vec<String>,
    pub(crate) secret_sources: Vec<crate::prompts::SecretSource>,
    pub(crate) plugin: Arc<dyn Plugin>,
}

pub(crate) fn valid_plugin_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
}

pub(crate) fn load_plugin(
    rt: &BorrilRuntime,
    plugin: Arc<dyn Plugin>,
) -> Result<LoadedPlugin, RuntimeError> {
    let name = plugin.name().to_owned();
    if !valid_plugin_name(&name) {
        return Err(RuntimeError::Validation(format!(
            "plugin name '{name}' must be 1-64 lowercase letters, digits, '-' or '_'"
        )));
    }
    let mut registrar = PluginRegistrar::default();
    plugin.register(&mut registrar);
    if let Some(err) = registrar.errors.first() {
        return Err(RuntimeError::Validation(format!("plugin '{name}': {err}")));
    }
    let mut tool_names = HashSet::new();
    for tool in &registrar.tools {
        if tool.spec.name.is_empty() || !tool_names.insert(tool.spec.name.clone()) {
            return Err(RuntimeError::Validation(format!(
                "plugin '{name}' declares tool '{}' more than once or without a name",
                tool.spec.name
            )));
        }
        if crate::runtime::RESERVED_TOOL_NAMES.contains(&tool.spec.name.as_str()) {
            return Err(RuntimeError::Validation(format!(
                "plugin '{name}' tool '{}' conflicts with a built-in tool",
                tool.spec.name
            )));
        }
        crate::typed_tool::check_object_parameters(&tool.spec)
            .map_err(|err| RuntimeError::Validation(format!("plugin '{name}': {err}")))?;
    }
    let mut skill_ids = HashSet::new();
    for skill in registrar.skills.iter().chain(&registrar.pinned_skills) {
        if !skill_ids.insert(skill.id.as_str()) {
            return Err(RuntimeError::Validation(format!(
                "plugin '{name}' declares skill '{}' more than once",
                skill.id
            )));
        }
    }
    if let Some(id) = registrar
        .skill_resources
        .keys()
        .find(|id| !skill_ids.contains(id.as_str()))
    {
        return Err(RuntimeError::Validation(format!(
            "plugin '{name}' has resources for skill '{id}', which it does not declare"
        )));
    }
    let mut skills = registrar.skills;
    let mut pinned_skills = registrar.pinned_skills;
    for skill in skills.iter_mut().chain(pinned_skills.iter_mut()) {
        if registrar.skill_resources.contains_key(&skill.id) {
            crate::skills::add_resource_hint(skill);
        }
    }
    let tools: Vec<LoadedTool> = registrar
        .tools
        .into_iter()
        .map(|tool| LoadedTool {
            handler: match tool.handler {
                PendingHandler::Ready(handler) => handler,
                PendingHandler::Typed(factory) => factory(rt),
            },
            spec: tool.spec,
            attributes: tool.attributes,
        })
        .collect();
    let hooks: Option<Arc<dyn HookHandler>> = match registrar.hooks.len() {
        0 => None,
        1 => registrar.hooks.pop(),
        _ => Some(Arc::new(ComposedHooks::new(registrar.hooks))),
    };
    let info = PluginInfo {
        name,
        description: plugin.description().to_owned(),
        tools: tools.iter().map(|t| t.spec.name.clone()).collect(),
        skills: skills
            .iter()
            .chain(&pinned_skills)
            .map(|s| s.id.clone())
            .collect(),
        instructions: registrar.instructions.join("\n\n"),
        hooks: hooks.is_some(),
    };
    let mut command_names = std::collections::BTreeSet::new();
    for command in &registrar.commands {
        if !crate::commands::valid_command_name(&command.info.name) {
            return Err(RuntimeError::Validation(format!(
                "plugin '{}' has an invalid command name '{}'",
                info.name, command.info.name
            )));
        }
        if !command_names.insert(command.info.name.clone()) {
            return Err(RuntimeError::Validation(format!(
                "plugin '{}' declares command '/{}' twice",
                info.name, command.info.name
            )));
        }
    }
    Ok(LoadedPlugin {
        info,
        tools,
        skills,
        pinned_skills,
        skill_resources: registrar.skill_resources,
        hooks,
        checkpoints: registrar.checkpoints,
        file_root: registrar.file_root,
        commands: registrar.commands,
        project_instructions: registrar.project_instructions,
        environment: registrar.environment,
        session_context: registrar.session_context,
        judge_guidance: registrar.judge_guidance,
        secret_sources: registrar.secret_sources,
        plugin,
    })
}

pub(crate) type PluginToolMeta = crate::typed_tool::ToolAttributes;

pub(crate) struct PluginExpansion {
    pub(crate) handlers: BTreeMap<String, Arc<dyn ToolHandler>>,
    pub(crate) meta: BTreeMap<String, PluginToolMeta>,
    pub(crate) hooks: Option<Arc<dyn HookHandler>>,
    pub(crate) checkpoints: Option<Arc<dyn crate::FileCheckpoints>>,
    pub(crate) file_root: Option<Arc<dyn crate::FileRoot>>,
    pub(crate) session_context: Vec<crate::prompts::SessionContextSource>,
    pub(crate) judge_guidance: Vec<String>,
    pub(crate) secret_sources: Vec<crate::prompts::SecretSource>,
}

pub(crate) fn expand_plugins(
    template: &mut borril_kernel::TemplateSpec,
    skill_resources: &mut SkillResources,
    plugins: &[Arc<LoadedPlugin>],
) -> Result<PluginExpansion, RuntimeError> {
    let mut expansion = PluginExpansion {
        handlers: BTreeMap::new(),
        meta: BTreeMap::new(),
        hooks: None,
        checkpoints: None,
        file_root: None,
        session_context: Vec::new(),
        judge_guidance: Vec::new(),
        secret_sources: Vec::new(),
    };
    let mut hooks = Vec::new();
    let mut checkpoints_owner: Option<&str> = None;
    let mut file_root_owner: Option<&str> = None;
    let mut owners: BTreeMap<String, String> = BTreeMap::new();
    for plugin in plugins {
        let pname = &plugin.info.name;
        for tool in &plugin.tools {
            let tname = &tool.spec.name;
            if let Some(other) = owners.get(tname) {
                return Err(RuntimeError::Validation(format!(
                    "template '{}' enables plugins '{other}' and '{pname}', which both provide tool '{tname}'",
                    template.id
                )));
            }
            if crate::runtime::RESERVED_TOOL_NAMES.contains(&tname.as_str()) {
                return Err(RuntimeError::Validation(format!(
                    "plugin '{pname}' tool '{tname}' conflicts with a built-in tool"
                )));
            }
            match template.tools.iter().find(|t| &t.name == tname) {
                Some(existing) if *existing == tool.spec => {}
                Some(_) => {
                    return Err(RuntimeError::Validation(format!(
                        "template '{}' has its own tool '{tname}', which clashes with plugin '{pname}'",
                        template.id
                    )));
                }
                None => template.tools.push(tool.spec.clone()),
            }
            owners.insert(tname.clone(), pname.clone());
            expansion
                .handlers
                .insert(tname.clone(), tool.handler.clone());
            expansion
                .meta
                .insert(tname.clone(), tool.attributes.clone());
        }
        for (skill, pinned) in plugin
            .skills
            .iter()
            .map(|s| (s, false))
            .chain(plugin.pinned_skills.iter().map(|s| (s, true)))
        {
            let existing = template
                .pinned_skills
                .iter()
                .chain(&template.available_skills)
                .find(|s| s.id == skill.id);
            match existing {
                Some(existing) if existing == skill => continue,
                Some(_) => {
                    return Err(RuntimeError::Validation(format!(
                        "template '{}' has a skill '{}' that clashes with plugin '{pname}'",
                        template.id, skill.id
                    )));
                }
                None if pinned => template.pinned_skills.push(skill.clone()),
                None => template.available_skills.push(skill.clone()),
            }
        }
        for (skill_id, resources) in &plugin.skill_resources {
            skill_resources.insert(skill_id.clone(), resources.clone());
        }
        crate::prompts::add_plugin_instructions(
            &mut template.prompt,
            pname,
            &plugin.info.instructions,
        );
        for block in &plugin.project_instructions {
            crate::prompts::add_project_instructions(
                &mut template.prompt,
                &block.source,
                &block.text,
            );
        }
        for line in &plugin.environment {
            crate::prompts::add_plugin_environment(&mut template.prompt, line);
        }
        expansion
            .session_context
            .extend(plugin.session_context.iter().cloned());
        expansion
            .judge_guidance
            .extend(plugin.judge_guidance.iter().cloned());
        expansion
            .secret_sources
            .extend(plugin.secret_sources.iter().cloned());
        if let Some(h) = &plugin.hooks {
            hooks.push(h.clone());
        }
        if let Some(c) = &plugin.checkpoints {
            if let Some(other) = checkpoints_owner {
                return Err(RuntimeError::Validation(format!(
                    "template '{}' enables plugins '{other}' and '{pname}', which both provide file checkpoints",
                    template.id
                )));
            }
            checkpoints_owner = Some(pname);
            expansion.checkpoints = Some(c.clone());
        }
        if let Some(root) = &plugin.file_root {
            if let Some(other) = file_root_owner {
                return Err(RuntimeError::Validation(format!(
                    "template '{}' enables plugins '{other}' and '{pname}', which both provide a file root",
                    template.id
                )));
            }
            file_root_owner = Some(pname);
            expansion.file_root = Some(root.clone());
        }
    }
    expansion.hooks = match hooks.len() {
        0 => None,
        1 => hooks.pop(),
        _ => Some(Arc::new(ComposedHooks::new(hooks))),
    };
    Ok(expansion)
}
