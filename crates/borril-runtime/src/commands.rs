use crate::actor::fresh_turn_tree_budget;
use crate::context::ActorContext;
use crate::plugin::LoadedPlugin;
use crate::runtime::{BorrilRuntime, DispatchHandle, RuntimeError};
use crate::tools::ToolHandler;
use crate::typed_tool::{Tool, TypedToolAdapter, tool_spec_of};
use borril_kernel::step::render_loaded_skill;
use borril_kernel::{InputPreamble, InstanceId, TemplateSpec, ToolExecutionOutcome};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

/// What a slash command does when the user invokes it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CommandKind {
    /// Handled by the user interface alone, such as `/exit`. Listed so menus can show it.
    Ui,
    /// An action the runtime performs on the session, such as `/compact`.
    Session,
    /// Adds instructions ahead of the rest of the line, then sends it.
    Prompt,
    /// Loads a skill for the rest of the session, then sends the rest of the line.
    Skill,
    /// Runs a host function with typed arguments, like a tool the user calls.
    Handler,
}

/// Where a slash command comes from. Later sources override earlier ones by name.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CommandSource {
    /// One of the template's skills.
    Skill,
    /// Built into Borril.
    Builtin,
    /// Registered by a plugin.
    Plugin,
    /// Registered by the host for this agent.
    Host,
}

/// A slash command as a menu lists it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CommandInfo {
    /// The name typed after `/`.
    pub name: String,
    /// One line for the menu.
    pub description: String,
    /// What invoking it does.
    pub kind: CommandKind,
    /// Who registered it.
    pub source: CommandSource,
    /// The plugin that registered it, when `source` is `Plugin`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plugin: Option<String>,
    /// JSON Schema of the arguments, an object schema.
    pub args_schema: Value,
    /// Short placeholder shown after the name in menus, such as `[instructions]`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub arg_hint: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SessionAction {
    Clear,
    Compact,
    New,
    Fork,
    Model,
    Effort,
    Export,
    Delete,
    Undo,
    Redo,
}

#[derive(Clone)]
pub(crate) enum CommandAction {
    Ui,
    Session(SessionAction),
    Prompt(String),
    Template(String),
    Skill(String),
    Handler(Arc<dyn ToolHandler>),
    HostTool(String),
}

/// A slash command the host or a plugin registers.
///
/// # Examples
///
/// ```
/// use borril_runtime::{AgentDef, Command};
///
/// let agent = AgentDef::new("assistant")
///     .model("anthropic/claude-sonnet-5-5")
///     .command(Command::prompt("review", "Review the code I paste", "Review this code for bugs."))
///     .disable_command("fork");
/// # let _ = agent;
/// ```
#[derive(Clone)]
pub struct Command {
    pub(crate) info: CommandInfo,
    pub(crate) action: CommandAction,
}

impl std::fmt::Debug for Command {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Command").field("info", &self.info).finish()
    }
}

fn empty_schema() -> Value {
    json!({ "type": "object", "properties": {} })
}

fn text_schema(property: &str, description: &str) -> Value {
    json!({
        "type": "object",
        "properties": { property: { "type": "string", "description": description } },
    })
}

impl Command {
    fn new(name: &str, description: &str, kind: CommandKind, action: CommandAction) -> Self {
        Self {
            info: CommandInfo {
                name: name.to_string(),
                description: description.to_string(),
                kind,
                source: CommandSource::Host,
                plugin: None,
                args_schema: empty_schema(),
                arg_hint: None,
            },
            action,
        }
    }

    /// Lists a command that only the user interface handles, so menus can show it.
    pub fn ui(name: impl Into<String>, description: impl Into<String>) -> Self {
        Self::new(
            &name.into(),
            &description.into(),
            CommandKind::Ui,
            CommandAction::Ui,
        )
    }

    /// Adds `instructions` ahead of the rest of the line, then sends the line as a message.
    pub fn prompt(
        name: impl Into<String>,
        description: impl Into<String>,
        instructions: impl Into<String>,
    ) -> Self {
        let mut command = Self::new(
            &name.into(),
            &description.into(),
            CommandKind::Prompt,
            CommandAction::Prompt(instructions.into()),
        );
        command.info.args_schema = text_schema("text", "The message to send.");
        command.info.arg_hint = Some("[message]".into());
        command
    }

    /// Sends `template` as the message, with the rest of the line filled in.
    ///
    /// `$ARGUMENTS` becomes the whole rest of the line and `$1`, `$2` and so on its words by
    /// position, where a word in double quotes may hold spaces. A missing word becomes
    /// empty. When the template names neither, a non-empty rest of the line is added after
    /// it as `ARGUMENTS: ...`. The command is listed as a prompt command and may follow
    /// other prompt and skill commands, but takes the rest of the line itself.
    ///
    /// # Examples
    ///
    /// ```
    /// use borril_runtime::{AgentDef, Command};
    ///
    /// let agent = AgentDef::new("assistant")
    ///     .model("anthropic/claude-sonnet-5-5")
    ///     .command(Command::template("git:commit", "Commit the work", "Commit with message $1."));
    /// # let _ = agent;
    /// ```
    pub fn template(
        name: impl Into<String>,
        description: impl Into<String>,
        template: impl Into<String>,
    ) -> Self {
        let mut command = Self::new(
            &name.into(),
            &description.into(),
            CommandKind::Prompt,
            CommandAction::Template(template.into()),
        );
        command.info.args_schema = text_schema("text", "The arguments.");
        command.info.arg_hint = Some("[arguments]".into());
        command
    }

    /// Loads the template's skill `skill_id` under another name, then sends the rest of the line.
    pub fn skill(
        name: impl Into<String>,
        description: impl Into<String>,
        skill_id: impl Into<String>,
    ) -> Self {
        let mut command = Self::new(
            &name.into(),
            &description.into(),
            CommandKind::Skill,
            CommandAction::Skill(skill_id.into()),
        );
        command.info.args_schema = text_schema("text", "The message to send.");
        command.info.arg_hint = Some("[message]".into());
        command
    }

    /// Runs a typed tool when the user invokes the command; the model never sees it.
    ///
    /// The command is named after the tool and takes the tool's arguments. Its result is
    /// returned to the caller and is not added to the conversation.
    pub fn handler<T: Tool>(tool: T) -> Self {
        let spec = tool_spec_of(&tool);
        let mut command = Self::new(
            &spec.name,
            &spec.description,
            CommandKind::Handler,
            CommandAction::Handler(Arc::new(TypedToolAdapter::new(tool))),
        );
        command.info.args_schema = spec.params_schema;
        command
    }

    /// Runs the registered tool `tool_name` when the user invokes the command.
    ///
    /// Used by hosts that register tools over the wire. The tool does not need to be enabled
    /// on the template, so the model cannot call it.
    pub fn host_tool(
        name: impl Into<String>,
        description: impl Into<String>,
        tool_name: impl Into<String>,
        args_schema: Value,
    ) -> Self {
        let mut command = Self::new(
            &name.into(),
            &description.into(),
            CommandKind::Handler,
            CommandAction::HostTool(tool_name.into()),
        );
        command.info.args_schema = args_schema;
        command
    }

    /// Sets the placeholder menus show after the name.
    #[must_use]
    pub fn arg_hint(mut self, hint: impl Into<String>) -> Self {
        self.info.arg_hint = Some(hint.into());
        self
    }

    /// Describes the command as menus list it.
    pub fn info(&self) -> &CommandInfo {
        &self.info
    }
}

/// The commands a host adds to one agent, and the names it disables.
#[derive(Clone, Debug, Default)]
pub struct CommandSet {
    pub(crate) commands: Vec<Command>,
    pub(crate) disabled: Vec<String>,
}

impl CommandSet {
    /// Adds a command, replacing any built-in, skill or plugin command of the same name.
    pub fn add(&mut self, command: Command) -> &mut Self {
        self.commands.retain(|c| c.info.name != command.info.name);
        self.commands.push(command);
        self
    }

    /// Removes the command `name`, whichever source registered it.
    pub fn disable(&mut self, name: impl Into<String>) -> &mut Self {
        self.disabled.push(name.into());
        self
    }
}

pub(crate) fn valid_command_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name.bytes().all(|b| {
            b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_' | b'.' | b':')
        })
        && name.as_bytes()[0].is_ascii_alphanumeric()
}

/// Returns the names of Borril's built-in slash commands, which every agent has unless its
/// host disables them.
pub fn builtin_command_names() -> Vec<String> {
    builtins().into_iter().map(|c| c.info.name).collect()
}

fn words(text: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut word = String::new();
    let mut quoted = false;
    let mut started = false;
    for c in text.chars() {
        match c {
            '"' => {
                quoted = !quoted;
                started = true;
            }
            c if c.is_whitespace() && !quoted => {
                if started {
                    words.push(std::mem::take(&mut word));
                    started = false;
                }
            }
            c => {
                word.push(c);
                started = true;
            }
        }
    }
    if started {
        words.push(word);
    }
    words
}

pub(crate) fn expand_template(template: &str, rest: &str) -> String {
    let rest = rest.trim();
    let words = words(rest);
    let mut out = String::with_capacity(template.len() + rest.len());
    let mut used = false;
    let mut tail = template;
    while let Some(at) = tail.find('$') {
        out.push_str(&tail[..at]);
        let after = &tail[at + 1..];
        if let Some(next) = after.strip_prefix("ARGUMENTS") {
            out.push_str(rest);
            used = true;
            tail = next;
        } else if after
            .chars()
            .next()
            .is_some_and(|c| ('1'..='9').contains(&c))
        {
            let len: usize = after
                .chars()
                .take_while(char::is_ascii_digit)
                .map(char::len_utf8)
                .sum();
            let index = after[..len]
                .parse::<usize>()
                .ok()
                .and_then(|n| n.checked_sub(1));
            out.push_str(index.and_then(|i| words.get(i)).map_or("", String::as_str));
            used = true;
            tail = &after[len..];
        } else {
            out.push('$');
            tail = after;
        }
    }
    out.push_str(tail);
    if !used && !rest.is_empty() {
        out.push_str("\n\nARGUMENTS: ");
        out.push_str(rest);
    }
    out
}

fn builtin(name: &str, description: &str, kind: CommandKind, action: CommandAction) -> Command {
    let mut command = Command::new(name, description, kind, action);
    command.info.source = CommandSource::Builtin;
    command
}

fn builtins() -> Vec<Command> {
    use CommandKind::{Session, Ui};
    let mut compact = builtin(
        "compact",
        "Summarize older history now",
        Session,
        CommandAction::Session(SessionAction::Compact),
    );
    compact.info.args_schema = text_schema("instructions", "What the summary should keep.");
    compact.info.arg_hint = Some("[instructions]".into());
    let mut delete = builtin(
        "delete",
        "Delete this conversation",
        Session,
        CommandAction::Session(SessionAction::Delete),
    );
    delete.info.args_schema = json!({
        "type": "object",
        "properties": { "confirm": { "type": "boolean", "description": "Must be true." } },
        "required": ["confirm"],
    });
    let mut undo = builtin(
        "undo",
        "Take back the last turns; tool side effects stay done",
        Session,
        CommandAction::Session(SessionAction::Undo),
    );
    undo.info.args_schema = json!({
        "type": "object",
        "properties": {
            "turns": { "type": "integer", "minimum": 1, "description": "How many turns, 1 by default." }
        },
    });
    undo.info.arg_hint = Some("[n]".into());
    let mut model = builtin(
        "model",
        "Show or switch the model this conversation uses",
        Session,
        CommandAction::Session(SessionAction::Model),
    );
    model.info.args_schema = text_schema(
        "model",
        "A model the agent allows, as provider/model or its name, optionally followed by a reasoning effort; default goes back to the agent's own model.",
    );
    model.info.args_schema["properties"]["confirm"] = json!({
        "type": "object",
        "description": "The answer to the confirmation a switch of a large conversation asks for: the dialog's id and the option chosen.",
        "properties": {
            "dialog_id": { "type": "string" },
            "option": { "type": "string" },
        },
        "required": ["dialog_id", "option"],
    });
    model.info.arg_hint = Some("[model [effort]]".into());
    let mut effort = builtin(
        "effort",
        "Switch the reasoning effort of the current model",
        Session,
        CommandAction::Session(SessionAction::Effort),
    );
    effort.info.args_schema = text_schema(
        "effort",
        "The reasoning effort: none, low, medium, high, max or adaptive.",
    );
    effort.info.arg_hint = Some("<effort>".into());
    vec![
        builtin(
            "clear",
            "Start afresh: the agent forgets this chat and keeps its memory",
            Session,
            CommandAction::Session(SessionAction::Clear),
        ),
        compact,
        undo,
        builtin(
            "redo",
            "Bring back what the last /undo took back",
            Session,
            CommandAction::Session(SessionAction::Redo),
        ),
        builtin(
            "new",
            "Start a new conversation",
            Session,
            CommandAction::Session(SessionAction::New),
        ),
        builtin(
            "fork",
            "Copy this conversation into a new one",
            Session,
            CommandAction::Session(SessionAction::Fork),
        ),
        model,
        effort,
        builtin(
            "export",
            "Export everything stored for this conversation",
            Session,
            CommandAction::Session(SessionAction::Export),
        ),
        delete,
        builtin("help", "List the commands", Ui, CommandAction::Ui),
        builtin("exit", "Leave", Ui, CommandAction::Ui),
        builtin(
            "status",
            "Show context, cache and cost",
            Ui,
            CommandAction::Ui,
        ),
        builtin("reasoning", "Show or hide reasoning", Ui, CommandAction::Ui),
        builtin("sessions", "List conversations", Ui, CommandAction::Ui),
        builtin(
            "resume",
            "Switch to another conversation",
            Ui,
            CommandAction::Ui,
        ),
    ]
}

/// The slash commands of one template registration.
#[derive(Clone, Debug, Default)]
pub(crate) struct CommandRegistry {
    by_name: BTreeMap<String, Command>,
}

impl CommandRegistry {
    pub(crate) fn build(
        template: &TemplateSpec,
        plugins: &[Arc<LoadedPlugin>],
        host: &CommandSet,
    ) -> Result<Self, RuntimeError> {
        let mut by_name: BTreeMap<String, Command> = BTreeMap::new();
        for skill in &template.available_skills {
            if !valid_command_name(&skill.id) {
                continue;
            }
            let mut command = Command::new(
                &skill.id,
                &skill.summary,
                CommandKind::Skill,
                CommandAction::Skill(skill.id.clone()),
            );
            command.info.source = CommandSource::Skill;
            command.info.args_schema = text_schema("text", "The message to send.");
            command.info.arg_hint = Some("[message]".into());
            by_name.insert(skill.id.clone(), command);
        }
        for command in builtins() {
            by_name.insert(command.info.name.clone(), command);
        }
        let mut plugin_owner: BTreeMap<String, String> = BTreeMap::new();
        for plugin in plugins {
            for command in &plugin.commands {
                let name = &command.info.name;
                if let Some(other) = plugin_owner.get(name) {
                    return Err(RuntimeError::Validation(format!(
                        "template '{}' enables plugins '{other}' and '{}', which both provide command '/{name}'",
                        template.id, plugin.info.name
                    )));
                }
                plugin_owner.insert(name.clone(), plugin.info.name.clone());
                let mut command = command.clone();
                command.info.source = CommandSource::Plugin;
                command.info.plugin = Some(plugin.info.name.clone());
                by_name.insert(name.clone(), command);
            }
        }
        for command in &host.commands {
            if !valid_command_name(&command.info.name) {
                return Err(RuntimeError::Validation(format!(
                    "template '{}': invalid command name '{}'",
                    template.id, command.info.name
                )));
            }
            if let CommandAction::Skill(id) = &command.action
                && !template.available_skills.iter().any(|s| &s.id == id)
            {
                return Err(RuntimeError::Validation(format!(
                    "template '{}': command '/{}' loads unknown skill '{id}'",
                    template.id, command.info.name
                )));
            }
            let mut command = command.clone();
            command.info.source = CommandSource::Host;
            by_name.insert(command.info.name.clone(), command);
        }
        for name in &host.disabled {
            by_name.remove(name);
        }
        Ok(Self { by_name })
    }

    pub(crate) fn list(&self) -> Vec<CommandInfo> {
        self.by_name.values().map(|c| c.info.clone()).collect()
    }

    pub(crate) fn get(&self, name: &str) -> Option<&Command> {
        self.by_name.get(name)
    }
}

/// What a line the user typed turns into.
#[derive(Clone, Debug, PartialEq)]
pub enum ParsedInput {
    /// A message for the agent, with what its prompt and skill commands add ahead of it.
    Message {
        /// The text to send.
        text: String,
        /// Instructions and skills placed in the history just before the message.
        preamble: Vec<InputPreamble>,
    },
    /// A session, handler or interface command to invoke on its own.
    Command {
        /// The command's name.
        name: String,
        /// Its arguments.
        args: Value,
    },
}

fn leading_command(text: &str) -> Option<(&str, &str)> {
    let rest = text.strip_prefix('/')?;
    let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
    let name = &rest[..end];
    valid_command_name(name).then(|| (name, rest[end..].trim_start()))
}

fn args_from_text(command: &Command, rest: &str) -> Result<Value, RuntimeError> {
    let rest = rest.trim();
    if rest.is_empty() {
        return Ok(json!({}));
    }
    if rest.starts_with('{')
        && let Ok(value @ Value::Object(_)) = serde_json::from_str::<Value>(rest)
    {
        return Ok(value);
    }
    let properties = command
        .info
        .args_schema
        .get("properties")
        .and_then(Value::as_object);
    let string_props: Vec<&String> = properties
        .map(|p| {
            p.iter()
                .filter(|(_, v)| v.get("type").and_then(Value::as_str) == Some("string"))
                .map(|(k, _)| k)
                .collect()
        })
        .unwrap_or_default();
    let single_integer = properties.and_then(|p| {
        let mut iter = p.iter();
        match (iter.next(), iter.next()) {
            (Some((name, schema)), None)
                if schema.get("type").and_then(Value::as_str) == Some("integer") =>
            {
                Some(name)
            }
            _ => None,
        }
    });
    if let Some(name) = single_integer {
        return rest
            .parse::<i64>()
            .map(|n| json!({ name.clone(): n }))
            .map_err(|_| {
                RuntimeError::Validation(format!(
                    "/{} takes a whole number, got {rest:?}",
                    command.info.name
                ))
            });
    }
    let plain_props = properties.map_or(0, |p| {
        p.values()
            .filter(|v| v.get("type").and_then(Value::as_str) != Some("object"))
            .count()
    });
    match (plain_props, string_props.as_slice()) {
        (1, [only]) => Ok(json!({ (*only).clone(): rest })),
        _ => Err(RuntimeError::Validation(format!(
            "/{} takes JSON arguments matching its schema",
            command.info.name
        ))),
    }
}

fn effort_arg(raw: &str) -> Result<borril_kernel::ReasoningEffort, RuntimeError> {
    crate::models::parse_effort(raw).ok_or_else(|| {
        RuntimeError::Validation(format!(
            "unknown reasoning effort '{raw}'; use none, low, medium, high, max or adaptive"
        ))
    })
}

fn skill_preamble(template: &TemplateSpec, skill_id: &str) -> Option<InputPreamble> {
    let skill = template
        .available_skills
        .iter()
        .find(|s| s.id == skill_id)?;
    let body = skill.body_md.as_deref().unwrap_or(&skill.summary);
    Some(InputPreamble {
        text: render_loaded_skill(skill_id, body),
        loaded_skill: Some(skill_id.to_string()),
    })
}

pub(crate) fn parse_input(
    registry: &CommandRegistry,
    template: &TemplateSpec,
    text: &str,
) -> Result<ParsedInput, RuntimeError> {
    let Some((name, rest)) = leading_command(text.trim_start()) else {
        return Ok(ParsedInput::Message {
            text: text.to_string(),
            preamble: Vec::new(),
        });
    };
    let command = registry
        .get(name)
        .ok_or_else(|| RuntimeError::Validation(format!("unknown command '/{name}'")))?;
    match command.info.kind {
        CommandKind::Prompt | CommandKind::Skill => {}
        _ => {
            return Ok(ParsedInput::Command {
                name: name.to_string(),
                args: args_from_text(command, rest)?,
            });
        }
    }
    let mut preamble = Vec::new();
    let mut remaining = text.trim_start();
    while let Some((name, rest)) = leading_command(remaining) {
        let Some(command) = registry.get(name) else {
            break;
        };
        match &command.action {
            CommandAction::Template(template) => {
                return Ok(ParsedInput::Message {
                    text: expand_template(template, rest),
                    preamble,
                });
            }
            CommandAction::Prompt(instructions) => preamble.push(InputPreamble {
                text: instructions.clone(),
                loaded_skill: None,
            }),
            CommandAction::Skill(id) => {
                let entry = skill_preamble(template, id).ok_or_else(|| {
                    RuntimeError::Validation(format!("skill '{id}' is not available"))
                })?;
                if !preamble
                    .iter()
                    .any(|p: &InputPreamble| p.loaded_skill == entry.loaded_skill)
                {
                    preamble.push(entry);
                }
            }
            _ => {
                return Err(RuntimeError::Validation(format!(
                    "/{name} must stand alone; only prompt and skill commands can be combined"
                )));
            }
        }
        remaining = rest;
    }
    let message = if remaining.trim().is_empty() {
        text.trim().to_string()
    } else {
        remaining.to_string()
    };
    Ok(ParsedInput::Message {
        text: message,
        preamble,
    })
}

/// The result of invoking a command.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CommandOutcome {
    /// The command's name.
    pub name: String,
    /// The command's kind. A `ui` command is only reported back for the interface to handle.
    pub kind: CommandKind,
    /// What the command returned: a compaction report, an export, a handler's output, and so on.
    pub result: Value,
    /// The key of the session the user should continue in, after `/new` or `/fork`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub switch_to: Option<String>,
    /// `true` when a handler reported an error.
    #[serde(default)]
    pub is_error: bool,
}

/// What [`BorrilRuntime::submit`] did with a line the user typed.
pub enum Submitted {
    /// The line became a message; the turn's events follow.
    Turn(Box<DispatchHandle>),
    /// The line invoked a command and no turn started.
    Command(CommandOutcome),
}

fn fresh_key(key: &str) -> String {
    let base = match key.rsplit_once('-') {
        Some((base, suffix))
            if suffix.len() == 8 && suffix.bytes().all(|b| b.is_ascii_hexdigit()) =>
        {
            base
        }
        _ => key,
    };
    let suffix = Uuid::new_v4().simple().to_string();
    format!("{base}-{}", &suffix[..8])
}

impl BorrilRuntime {
    /// Lists every slash command available to sessions of a template.
    ///
    /// Built-ins, the template's skills, its plugins' commands and the host's commands,
    /// minus the ones the host disabled.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError::UnknownTemplate`] when the template is not registered.
    pub async fn commands(&self, template_id: &str) -> Result<Vec<CommandInfo>, RuntimeError> {
        Ok(self
            .inner()
            .template_entry(template_id)
            .await?
            .commands
            .list())
    }

    /// Parses a line the user typed into a message or a command, without running anything.
    ///
    /// A line that does not start with `/name` is a message. Prompt and skill commands at
    /// the start of the line combine; any other command must stand alone.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError::Validation`] for an unknown command, a session or handler
    /// command combined with others, or arguments that do not fit the command.
    pub async fn parse_input(
        &self,
        template_id: &str,
        text: &str,
    ) -> Result<ParsedInput, RuntimeError> {
        let entry = self.inner().template_entry(template_id).await?;
        parse_input(&entry.commands, &entry.spec, text)
    }

    /// Runs a command for a session, by name, with JSON arguments.
    ///
    /// Session commands act on the session; handler commands call the host's function.
    /// Prompt and skill commands send `args.text` as a message, so invoke them with
    /// [`submit`](Self::submit) instead. A `ui` command does nothing and is reported back.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError::Validation`] for an unknown command, a prompt or skill
    /// command, or a `/delete` without `confirm: true`, and the errors of the session
    /// action it runs.
    pub async fn invoke_command(
        &self,
        instance_id: &InstanceId,
        name: &str,
        args: Value,
    ) -> Result<CommandOutcome, RuntimeError> {
        let entry = self
            .inner()
            .template_entry(&instance_id.template_id)
            .await?;
        let command = entry
            .commands
            .get(name)
            .cloned()
            .ok_or_else(|| RuntimeError::Validation(format!("unknown command '/{name}'")))?;
        let mut outcome = CommandOutcome {
            name: name.to_string(),
            kind: command.info.kind,
            result: Value::Null,
            switch_to: None,
            is_error: false,
        };
        let handler = match command.action {
            CommandAction::Ui => return Ok(outcome),
            CommandAction::Prompt(_) | CommandAction::Template(_) | CommandAction::Skill(_) => {
                return Err(RuntimeError::Validation(format!(
                    "/{name} sends a message; submit it as a line instead"
                )));
            }
            CommandAction::Session(action) => {
                self.run_session_action(instance_id, action, &args, &mut outcome)
                    .await?;
                return Ok(outcome);
            }
            CommandAction::Handler(handler) => handler,
            CommandAction::HostTool(tool) => self
                .inner()
                .tools
                .read()
                .await
                .handlers
                .get(&tool)
                .cloned()
                .ok_or_else(|| {
                    RuntimeError::Validation(format!(
                        "/{name} calls tool '{tool}', which is not registered"
                    ))
                })?,
        };
        let turn_id = format!("command_{}", Uuid::new_v4().simple());
        let ctx = ActorContext::new(
            instance_id.clone(),
            instance_id.clone(),
            0,
            turn_id.clone(),
            turn_id,
            0,
            entry.generation,
            None,
            fresh_turn_tree_budget(&entry.spec),
            CancellationToken::new(),
            false,
            false,
        );
        match handler.execute(&ctx, args, true).await {
            ToolExecutionOutcome::Ok { content, .. } => outcome.result = content,
            ToolExecutionOutcome::Error { message } => {
                outcome.result = Value::String(message);
                outcome.is_error = true;
            }
            other => {
                outcome.result = Value::String(format!("/{name} cannot suspend: {other:?}"));
                outcome.is_error = true;
            }
        }
        Ok(outcome)
    }

    async fn run_session_action(
        &self,
        instance_id: &InstanceId,
        action: SessionAction,
        args: &Value,
        outcome: &mut CommandOutcome,
    ) -> Result<(), RuntimeError> {
        match action {
            SessionAction::Clear => {
                let cleared = self.clear(instance_id).await?;
                outcome.result = json!({ "cleared": cleared });
            }
            SessionAction::Compact => {
                let instructions = args
                    .get("instructions")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                let report = self.compact(instance_id, instructions).await?;
                outcome.result = serde_json::to_value(report).unwrap_or_default();
            }
            SessionAction::New => {
                outcome.switch_to = Some(fresh_key(&instance_id.key));
            }
            SessionAction::Fork => {
                let key = fresh_key(&instance_id.key);
                self.fork(
                    instance_id,
                    &InstanceId::new(&instance_id.template_id, &key),
                )
                .await?;
                outcome.switch_to = Some(key);
            }
            SessionAction::Model => {
                let text = args.get("model").and_then(Value::as_str).unwrap_or("");
                let allowed = if text.trim().contains(char::is_whitespace) {
                    self.model_status(instance_id).await?.allowed
                } else {
                    Vec::new()
                };
                let given = args.get("effort").and_then(Value::as_str);
                let (name, effort) = crate::models::model_and_effort(text, &allowed)
                    .filter(|(_, effort)| given.is_none() || effort.is_none())
                    .ok_or_else(|| {
                        RuntimeError::Validation(
                            "/model takes a model and an optional reasoning effort".into(),
                        )
                    })?;
                let effort = given.or(effort);
                let confirm: Option<crate::Confirmation> = match args.get("confirm") {
                    None | Some(Value::Null) => None,
                    Some(v) => Some(serde_json::from_value(v.clone()).map_err(|e| {
                        RuntimeError::Validation(format!("/model's confirm is malformed: {e}"))
                    })?),
                };
                outcome.result = match (name, confirm) {
                    (None, _) => serde_json::to_value(self.model_status(instance_id).await?),
                    (Some("default"), None) if effort.is_none() => {
                        serde_json::to_value(self.reset_model(instance_id).await?)
                    }
                    (Some("default"), Some(confirm)) if effort.is_none() => serde_json::to_value(
                        self.reset_model_confirmed(instance_id, &confirm).await?,
                    ),
                    (Some(name), confirm) => {
                        let effort = effort.map(effort_arg).transpose()?;
                        let switch = match confirm {
                            Some(confirm) => {
                                self.switch_model_confirmed(instance_id, name, effort, &confirm)
                                    .await?
                            }
                            None => self.switch_model(instance_id, name, effort).await?,
                        };
                        serde_json::to_value(switch)
                    }
                }
                .unwrap_or_default();
            }
            SessionAction::Effort => {
                let effort = args
                    .get("effort")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|e| !e.is_empty())
                    .ok_or_else(|| {
                        RuntimeError::Validation(
                            "/effort takes a reasoning effort: none, low, medium, high, max or adaptive"
                                .into(),
                        )
                    })?;
                let switch = self
                    .set_reasoning_effort(instance_id, effort_arg(effort)?)
                    .await?;
                outcome.result = serde_json::to_value(switch).unwrap_or_default();
            }
            SessionAction::Export => {
                let export = self.export_instance(instance_id).await?;
                outcome.result = serde_json::to_value(export).unwrap_or_default();
            }
            SessionAction::Delete => {
                if args.get("confirm").and_then(Value::as_bool) != Some(true) {
                    return Err(RuntimeError::Validation(
                        "/delete erases the conversation; invoke it with confirm: true".into(),
                    ));
                }
                let deletion = self.delete_instance(instance_id).await?;
                outcome.result = serde_json::to_value(deletion).unwrap_or_default();
                outcome.switch_to = Some(fresh_key(&instance_id.key));
            }
            SessionAction::Undo => {
                let turns = match args.get("turns") {
                    None | Some(Value::Null) => 1,
                    Some(v) => v
                        .as_u64()
                        .and_then(|n| u32::try_from(n).ok())
                        .filter(|n| *n > 0)
                        .ok_or_else(|| {
                            RuntimeError::Validation(
                                "/undo takes a positive number of turns".into(),
                            )
                        })?,
                };
                let report = self.undo(instance_id, turns).await?;
                outcome.result = serde_json::to_value(report).unwrap_or_default();
            }
            SessionAction::Redo => {
                let report = self.redo(instance_id).await?;
                outcome.result = serde_json::to_value(report).unwrap_or_default();
            }
        }
        Ok(())
    }

    /// Handles a line the user typed: runs it as a command, or sends it as a message.
    ///
    /// Only call this with text a person typed into the host's interface. Slash commands
    /// are never recognised in anything else: model output, tool results, recalled memory,
    /// subagent replies, bus messages and scheduled or proactive wakes reach the model as
    /// plain text.
    ///
    /// # Errors
    ///
    /// The errors of [`parse_input`](Self::parse_input), [`invoke_command`](Self::invoke_command)
    /// and [`dispatch_full`](Self::dispatch_full).
    pub async fn submit(
        &self,
        instance_id: &InstanceId,
        port_id: impl Into<String>,
        text: &str,
    ) -> Result<Submitted, RuntimeError> {
        match self.parse_input(&instance_id.template_id, text).await? {
            ParsedInput::Command { name, args } => Ok(Submitted::Command(
                self.invoke_command(instance_id, &name, args).await?,
            )),
            ParsedInput::Message { text, preamble } => Ok(Submitted::Turn(Box::new(
                self.dispatch_with_preamble(
                    instance_id,
                    port_id.into(),
                    json!({ "message": text }),
                    Vec::new(),
                    None,
                    None,
                    preamble,
                    crate::events::Origin::default(),
                )
                .await?,
            ))),
        }
    }
}
