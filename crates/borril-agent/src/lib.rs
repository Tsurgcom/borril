//! The borril agent: a coding agent that works in a project on the user's own machine.
//!
//! This crate holds only the agent's definition: its prompt, the plugins and tools it uses,
//! its default permission rules and the settings it reads from the `[agent]` table of
//! `borril.toml` and from flags. A host, such as the `borril agent` command, opens the
//! database, registers the plugins and the definition, and draws the interface.
//!
//! # Examples
//!
//! ```
//! use borril_agent::{AgentConfig, definition};
//!
//! let config = AgentConfig::default();
//! let agent = definition(&config, "anthropic/claude-sonnet-5-5", &[]);
//! assert_eq!(agent.id(), borril_agent::AGENT_ID);
//! ```

pub mod commands;
pub mod extensions;
pub mod hooks;

use borril_kernel::BudgetPolicy;
use borril_plugins::{Checkpoints, CodingPlugin, OsSandbox};
use borril_runtime::builtins::READ_ARTIFACT_TOOL;
use borril_runtime::search::WEB_SEARCH_TOOL;
use borril_runtime::{
    ASK_USER_TOOL, AgentDef, NotebookConfig, PROPOSE_PLAN_TOOL, PermissionMode, PermissionRule,
    ReasoningEffort, RuleAction,
};
use serde_json::{Map, Value};
use std::path::{Path, PathBuf};
use std::str::FromStr;

/// The template id of the agent. Each project has its own database, so one id is enough.
pub const AGENT_ID: &str = "agent";

/// The model the agent runs on when neither a flag, `BORRIL_MODEL` nor `borril.toml` names
/// one.
pub const DEFAULT_MODEL: &str = "anthropic/claude-sonnet-5-5";

/// One line saying whom the agent serves and what for.
pub const PURPOSE: &str = include_str!("../prompts/purpose.md");

/// The agent's own instructions, after Borril's base rules and the purpose.
pub const INSTRUCTIONS: &str = include_str!("../prompts/coding.md");

/// Files whose contents are secret by default. Read and search show the `.env` files among
/// them with each credential masked as `***` and refuse the rest, and values read from them
/// are masked in every later result and checked for in every call that sends data off the
/// machine.
pub const SECRET_PATHS: &[&str] = &[
    "**/.env*",
    "**/*.pem",
    "**/*.key",
    "~/.ssh/**",
    "~/.aws/**",
    "~/.gnupg/**",
    "~/.netrc",
    "~/.pgpass",
    "~/.docker/config.json",
    "~/.config/gh/hosts.yml",
];

/// Whether `path`, an absolute path with links resolved, is one of the [`SECRET_PATHS`],
/// with `~` standing for `home`.
pub fn is_secret_path(path: &Path, home: Option<&Path>) -> bool {
    let defaults: Vec<String> = SECRET_PATHS.iter().map(|p| (*p).to_string()).collect();
    is_secret_path_against(path, home, &defaults)
}

fn expand_home(raw: &str, home: Option<&Path>) -> Option<PathBuf> {
    match raw.strip_prefix("~/") {
        Some(rest) => home.map(|home| home.join(rest.trim_start_matches('/'))),
        None => Some(PathBuf::from(raw)),
    }
}

/// Whether `path`, an absolute path with links resolved, matches any of `patterns`, with
/// `~` standing for `home`, which is resolved through links first when it exists.
pub fn is_secret_path_against(path: &Path, home: Option<&Path>, patterns: &[String]) -> bool {
    let home = home.map(|home| std::fs::canonicalize(home).unwrap_or_else(|_| home.to_path_buf()));
    let text = path.to_string_lossy();
    patterns.iter().any(|pattern| {
        let pattern = match expand_home(pattern, home.as_deref()) {
            Some(path) => path.to_string_lossy().into_owned(),
            None => return false,
        };
        let folder = pattern.strip_suffix("/**").is_some_and(|folder| {
            borril_kernel::glob_match(folder, &text, true)
                || text
                    .strip_prefix(folder)
                    .is_some_and(|rest| rest.starts_with('/'))
        });
        folder || borril_kernel::glob_match(&pattern, &text, true)
    })
}

/// The user's home folder, from `HOME`.
pub fn home_dir() -> Option<PathBuf> {
    borril_runtime::paths::home_dir(|name| std::env::var(name).ok())
}

/// The file tools that reveal what a file holds, which the secret rules cover.
pub const SECRET_TOOLS: &[&str] = &[
    "read",
    "view_image",
    "grep",
    "edit",
    "edit_lines",
    "multi_edit",
    "multi_edit_lines",
];

/// The file tools that change files, which `accept-edits` allows inside the project.
pub const EDIT_TOOLS: &[&str] = &[
    "write",
    "edit",
    "edit_lines",
    "multi_edit",
    "multi_edit_lines",
];

/// How much the agent may do without asking.
///
/// Each mode maps onto one of Borril's permission modes, plus rules for `accept-edits`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Mode {
    /// Reading and searching inside the project run; edits, commands and writes outside the
    /// project ask. Borril's `ask` mode.
    #[default]
    Ask,
    /// As `ask`, but writes and edits inside the project run without asking.
    AcceptEdits,
    /// A judge model decides the calls `ask` would put to a person. Borril's `auto` mode.
    Auto,
    /// Everything runs without asking except what a rule asks for, a fetch of a private
    /// address and a call that sends a secret. Borril's `allow_all` mode.
    AllowAll,
    /// The agent reads and proposes a plan, and changes nothing. Borril's `plan` mode.
    Plan,
}

impl Mode {
    /// Returns the Borril permission mode this mode runs in.
    pub fn permission_mode(self) -> PermissionMode {
        match self {
            Self::Ask | Self::AcceptEdits => PermissionMode::Ask,
            Self::Auto => PermissionMode::Auto,
            Self::AllowAll => PermissionMode::AllowAll,
            Self::Plan => PermissionMode::Plan,
        }
    }

    /// Returns the name the mode is written as: `ask`, `accept-edits`, `auto`, `allow-all`
    /// or `plan`.
    pub fn name(self) -> &'static str {
        match self {
            Self::Ask => "ask",
            Self::AcceptEdits => "accept-edits",
            Self::Auto => "auto",
            Self::AllowAll => "allow-all",
            Self::Plan => "plan",
        }
    }
}

impl FromStr for Mode {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        match text.trim() {
            "ask" => Ok(Self::Ask),
            "accept-edits" => Ok(Self::AcceptEdits),
            "auto" => Ok(Self::Auto),
            "allow-all" => Ok(Self::AllowAll),
            "plan" => Ok(Self::Plan),
            other => Err(format!(
                "unknown mode {other:?}; expected ask, accept-edits, auto, allow-all or plan"
            )),
        }
    }
}

/// What the secret rules do with a read of a secret file.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SecretReads {
    /// Show `.env` files, whose lines name each value, with every credential masked as `***`,
    /// and refuse the other secret files, such as keys, which have nothing to show once
    /// masked. A `bash` command that prints a secret file still needs a person's approval.
    #[default]
    Mask,
    /// Refuse it.
    Deny,
    /// Ask a person first.
    Ask,
}

/// Returns whether `pattern` names files of `NAME=value` lines, such as `**/.env*`, which
/// [`SecretReads::Mask`] shows masked rather than refusing.
pub fn maskable(pattern: &str) -> bool {
    pattern
        .rsplit('/')
        .next()
        .is_some_and(|name| name.starts_with(".env"))
}

/// The agent's settings: the `[agent]` table of `borril.toml`, then flags.
#[derive(Clone, Debug, PartialEq)]
pub struct AgentConfig {
    /// The model as `provider/model`, if one is chosen.
    pub model: Option<String>,
    /// The reasoning effort, if one is chosen.
    pub effort: Option<ReasoningEffort>,
    /// How much runs without asking.
    pub mode: Mode,
    /// Files whose contents are secret.
    pub secret_paths: Vec<String>,
    /// Whether reading a secret file shows it masked, is refused or asks.
    pub secret_reads: SecretReads,
    /// Whether `bash` runs in bubblewrap, with only the project and
    /// [`writable_paths`](Self::writable_paths) writable.
    pub sandbox: bool,
    /// Whether sandboxed commands may use the network.
    pub sandbox_network: bool,
    /// More paths sandboxed commands may write, such as a build cache.
    pub writable_paths: Vec<PathBuf>,
    /// The user's own hooks, which run without asking because the user wrote them.
    pub hooks: Vec<hooks::HookDef>,
    /// The session notebook (`%/...`), on unless `agent.notebook = false` or `--no-notebook`
    /// turns it off.
    pub notebook: Option<NotebookConfig>,
}

impl Default for AgentConfig {
    fn default() -> Self {
        Self {
            model: None,
            effort: None,
            mode: Mode::Ask,
            secret_paths: SECRET_PATHS.iter().map(|p| (*p).to_string()).collect(),
            secret_reads: SecretReads::Mask,
            sandbox: true,
            sandbox_network: true,
            writable_paths: Vec::new(),
            hooks: Vec::new(),
            notebook: Some(NotebookConfig::default()),
        }
    }
}

const KEYS: &[&str] = &[
    "model",
    "effort",
    "mode",
    "secret_paths",
    "secret_reads",
    "sandbox",
    "sandbox_network",
    "writable_paths",
    "hooks",
    "notebook",
];

const NOTEBOOK_KEYS: &[&str] = &[
    "enabled",
    "max_files",
    "max_file_bytes",
    "max_total_bytes",
    "max_pinned_bytes",
    "route_uploads_over_bytes",
    "expand_macros",
    "send_file",
];

fn parse_usize(key: &str, value: &Value, positive: bool) -> Result<usize, String> {
    let raw = value
        .as_u64()
        .ok_or_else(|| format!("agent.notebook.{key} must be a non-negative integer"))?;
    let n =
        usize::try_from(raw).map_err(|_| format!("agent.notebook.{key} is too large: {raw}"))?;
    if positive && n == 0 {
        return Err(format!("agent.notebook.{key} must be at least 1"));
    }
    Ok(n)
}

fn parse_notebook(value: &Value) -> Result<Option<NotebookConfig>, String> {
    match value {
        Value::Bool(false) => Ok(None),
        Value::Bool(true) => Ok(Some(NotebookConfig::default())),
        Value::Object(table) => {
            let mut enabled = true;
            let mut cfg = NotebookConfig::default();
            for (key, val) in table {
                match key.as_str() {
                    "enabled" => {
                        enabled = val.as_bool().ok_or_else(|| {
                            "agent.notebook.enabled must be true or false".to_string()
                        })?;
                    }
                    "max_files" => cfg.max_files = parse_usize(key, val, true)?,
                    "max_file_bytes" => cfg.max_file_bytes = parse_usize(key, val, true)?,
                    "max_total_bytes" => cfg.max_total_bytes = parse_usize(key, val, true)?,
                    "max_pinned_bytes" => cfg.max_pinned_bytes = parse_usize(key, val, false)?,
                    "route_uploads_over_bytes" => {
                        cfg.route_uploads_over_bytes = match val {
                            Value::Null | Value::Bool(false) => None,
                            other => Some(parse_usize(key, other, false)?),
                        };
                    }
                    "expand_macros" => {
                        cfg.expand_macros = val.as_bool().ok_or_else(|| {
                            "agent.notebook.expand_macros must be true or false".to_string()
                        })?;
                    }
                    "send_file" => {
                        cfg.send_file = val.as_bool().ok_or_else(|| {
                            "agent.notebook.send_file must be true or false".to_string()
                        })?;
                    }
                    other => {
                        return Err(format!(
                            "unknown key 'agent.notebook.{other}'; expected one of {}",
                            NOTEBOOK_KEYS.join(", ")
                        ));
                    }
                }
            }
            Ok(enabled.then_some(cfg))
        }
        _ => Err("agent.notebook must be true, false or a table".into()),
    }
}

fn text<'a>(key: &str, value: &'a Value) -> Result<&'a str, String> {
    value
        .as_str()
        .ok_or_else(|| format!("agent.{key} must be a string"))
}

fn list(key: &str, value: &Value) -> Result<Vec<String>, String> {
    value
        .as_array()
        .and_then(|items| {
            items
                .iter()
                .map(|v| v.as_str().map(str::to_string))
                .collect()
        })
        .ok_or_else(|| format!("agent.{key} must be a list of strings"))
}

/// Parses a reasoning effort: `none`, `low`, `medium`, `high`, `max` or `adaptive`.
///
/// # Errors
///
/// Returns a message naming the accepted values.
pub fn parse_effort(raw: &str) -> Result<ReasoningEffort, String> {
    serde_json::from_value(Value::String(raw.trim().to_ascii_lowercase())).map_err(|_| {
        format!("unknown effort {raw:?}; expected none, low, medium, high, max or adaptive")
    })
}

impl AgentConfig {
    /// Reads the `[agent]` table of `borril.toml` over the defaults.
    ///
    /// # Errors
    ///
    /// Returns what is wrong: an unknown key, a wrong type or an unknown value. A typo is
    /// an error rather than ignored, because an ignored `mode` or `secret_paths` would
    /// silently change what runs without asking.
    pub fn from_table(table: &Map<String, Value>) -> Result<Self, String> {
        let mut config = Self::default();
        for (key, value) in table {
            match key.as_str() {
                "model" => config.model = Some(text(key, value)?.to_string()),
                "effort" => config.effort = Some(parse_effort(text(key, value)?)?),
                "mode" => config.mode = text(key, value)?.parse()?,
                "secret_paths" => config.secret_paths = list(key, value)?,
                "secret_reads" => {
                    config.secret_reads = match text(key, value)? {
                        "mask" => SecretReads::Mask,
                        "deny" => SecretReads::Deny,
                        "ask" => SecretReads::Ask,
                        other => {
                            return Err(format!(
                                "agent.secret_reads must be \"mask\", \"deny\" or \"ask\", \
                                 got {other:?}"
                            ));
                        }
                    }
                }
                "sandbox" | "sandbox_network" => {
                    let on = value
                        .as_bool()
                        .ok_or_else(|| format!("agent.{key} must be true or false"))?;
                    if key == "sandbox" {
                        config.sandbox = on;
                    } else {
                        config.sandbox_network = on;
                    }
                }
                "writable_paths" => {
                    let home = home_dir();
                    let mut paths = Vec::new();
                    for raw in list(key, value)? {
                        if !(raw.starts_with('/') || raw.starts_with("~/")) {
                            return Err(format!(
                                "agent.writable_paths must hold absolute paths or paths that \
                                 start with ~/, got {raw:?}"
                            ));
                        }
                        paths.extend(expand_home(&raw, home.as_deref()));
                    }
                    config.writable_paths = paths;
                }
                "hooks" => config.hooks = hooks::parse_hooks(value)?,
                "notebook" => config.notebook = parse_notebook(value)?,
                other => {
                    return Err(format!(
                        "unknown key 'agent.{other}'; expected one of {}",
                        KEYS.join(", ")
                    ));
                }
            }
        }
        Ok(config)
    }
}

/// Returns the project a directory belongs to: the top of the git work tree that holds
/// `cwd`, found as the nearest directory with a `.git` entry, else `cwd` itself, with
/// links resolved.
///
/// The project root keys the agent's database, so each project has its own conversation,
/// and bounds the file tools: reads outside it ask and writes outside it always ask.
///
/// # Errors
///
/// Returns an error when `cwd` can't be resolved.
pub fn project_root(cwd: &Path) -> std::io::Result<PathBuf> {
    let start = std::fs::canonicalize(cwd)?;
    Ok(start
        .ancestors()
        .find(|dir| dir.join(".git").exists())
        .unwrap_or(&start)
        .to_path_buf())
}

/// Returns the agent's definition on `model`, enabling `extra_plugins` as well, such as the
/// `mcp-NAME` plugins of the MCP servers in `borril.toml`.
pub fn definition(config: &AgentConfig, model: &str, extra_plugins: &[String]) -> AgentDef {
    let mut agent = AgentDef::new(AGENT_ID)
        .model(model)
        .purpose(PURPOSE.trim())
        .instructions(INSTRUCTIONS.trim())
        .surface("a terminal on the user's computer")
        .plugin("coding")
        .plugin("web")
        .tools([
            ASK_USER_TOOL,
            PROPOSE_PLAN_TOOL,
            READ_ARTIFACT_TOOL,
            WEB_SEARCH_TOOL,
        ])
        .budget_policy(BudgetPolicy {
            max_context_tokens: 200_000,
            compact_at_tokens: None,
            compact_reserve_tokens: 24_000,
            compact_keep_recent_tokens: 28_000,
            ..BudgetPolicy::default()
        })
        .switchable_to_every_model();
    if let Some(effort) = config.effort {
        agent = agent.reasoning_effort(effort);
    }
    if let Some(notebook) = &config.notebook {
        agent = agent.notebook(notebook.clone());
    }
    for plugin in extra_plugins {
        agent = agent.plugin(plugin.clone());
    }
    agent
}

/// Returns the agent's default rules for `config`: what `accept-edits` allows, then the
/// secret rules.
pub fn default_rules(config: &AgentConfig) -> Vec<PermissionRule> {
    let mut rules = Vec::new();
    if config.mode == Mode::AcceptEdits {
        for tool in EDIT_TOOLS {
            rules.push(PermissionRule::with_pattern(*tool, "**", RuleAction::Allow));
        }
    }
    for pattern in &config.secret_paths {
        let action = match config.secret_reads {
            SecretReads::Mask if maskable(pattern) => continue,
            SecretReads::Mask | SecretReads::Deny => RuleAction::Deny,
            SecretReads::Ask => RuleAction::Ask,
        };
        for tool in SECRET_TOOLS {
            rules.push(PermissionRule::with_pattern(*tool, pattern.clone(), action));
        }
    }
    rules
}

/// Returns the developer rules the runtime applies: the user's own from `borril.toml`
/// first, so they decide before the defaults, then [`default_rules`].
///
/// A deny rule wins wherever it is, so a secret is opened up through
/// [`AgentConfig::secret_paths`] or [`AgentConfig::secret_reads`], not by an allow rule.
pub fn developer_rules(user: &[PermissionRule], config: &AgentConfig) -> Vec<PermissionRule> {
    let mut rules = user.to_vec();
    rules.extend(default_rules(config));
    rules
}

/// Returns the bubblewrap sandbox `bash` runs in, or `None` when the config turns it off.
pub fn os_sandbox(config: &AgentConfig) -> Option<OsSandbox> {
    config.sandbox.then(|| {
        config.writable_paths.iter().fold(
            OsSandbox::new().network(config.sandbox_network),
            |sandbox, path| sandbox.writable_path(path),
        )
    })
}

/// Returns the project tools for `root`: reads outside the project ask, the project's
/// `.borril` folder, whose hooks run as the user, is kept from the agent, secret files are
/// marked, `bash` runs in the sandbox the config asks for, and file checkpoints are kept in
/// `checkpoints` when given.
pub fn coding_plugin(
    root: &Path,
    config: &AgentConfig,
    checkpoints: Option<Checkpoints>,
) -> CodingPlugin {
    let mut plugin = CodingPlugin::new(root)
        .ask_outside_root(true)
        .guard_path(extensions::PROJECT_DIR);
    for pattern in &config.secret_paths {
        plugin = plugin.secret_path(pattern.clone());
    }
    if let Some(sandbox) = os_sandbox(config) {
        plugin = plugin.os_sandbox(sandbox);
    }
    if let Some(checkpoints) = checkpoints {
        plugin = plugin.checkpoints(checkpoints);
    }
    plugin
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn table(value: Value) -> Map<String, Value> {
        value.as_object().unwrap().clone()
    }

    #[test]
    fn the_table_sets_model_effort_mode_and_secrets() {
        let config = AgentConfig::from_table(&table(json!({
            "model": "openai/gpt-5",
            "effort": "high",
            "mode": "accept-edits",
            "secret_paths": ["secrets/**"],
            "secret_reads": "ask",
            "sandbox": false,
        })))
        .unwrap();
        assert_eq!(config.model.as_deref(), Some("openai/gpt-5"));
        assert_eq!(config.effort, Some(ReasoningEffort::High));
        assert_eq!(config.mode, Mode::AcceptEdits);
        assert_eq!(config.secret_paths, ["secrets/**"]);
        assert_eq!(config.secret_reads, SecretReads::Ask);
        assert!(!config.sandbox && os_sandbox(&config).is_none());
        for bad in [
            json!({ "mood": "ask" }),
            json!({ "mode": "yolo" }),
            json!({ "effort": "extreme" }),
            json!({ "sandbox": "yes" }),
            json!({ "secret_reads": "allow" }),
            json!({ "secret_paths": "x" }),
        ] {
            assert!(
                AgentConfig::from_table(&table(bad.clone())).is_err(),
                "{bad}"
            );
        }
    }

    #[test]
    fn writable_paths_expand_home_like_secret_paths() {
        let home = home_dir();
        let expanded: Vec<PathBuf> = home
            .iter()
            .map(|home| home.join(".cache/pip"))
            .chain([PathBuf::from("/opt/cache")])
            .collect();
        let config = AgentConfig::from_table(&table(json!({
            "writable_paths": ["~/.cache/pip", "/opt/cache"],
        })))
        .unwrap();
        assert_eq!(config.writable_paths, expanded);
        for relative in ["relative/cache", "~other/cache", "./cache"] {
            let error = AgentConfig::from_table(&table(json!({
                "writable_paths": [relative],
            })))
            .unwrap_err();
            assert!(error.contains("agent.writable_paths"), "{error}");
        }
        assert_eq!(expand_home("~/.cache/pip", None), None);
        assert_eq!(
            expand_home("~/.cache/pip", Some(Path::new("/home/u"))),
            Some(PathBuf::from("/home/u/.cache/pip"))
        );
        assert_eq!(
            expand_home("~//cache", Some(Path::new("/home/u"))),
            Some(PathBuf::from("/home/u/cache"))
        );
        assert_eq!(
            expand_home("~other/cache", Some(Path::new("/home/u"))),
            Some(PathBuf::from("~other/cache"))
        );
    }

    #[test]
    fn modes_map_onto_borril_modes() {
        for (name, mode, borril) in [
            ("ask", Mode::Ask, PermissionMode::Ask),
            ("accept-edits", Mode::AcceptEdits, PermissionMode::Ask),
            ("auto", Mode::Auto, PermissionMode::Auto),
            ("allow-all", Mode::AllowAll, PermissionMode::AllowAll),
            ("plan", Mode::Plan, PermissionMode::Plan),
        ] {
            assert_eq!(name.parse::<Mode>().unwrap(), mode);
            assert_eq!(mode.name(), name);
            assert_eq!(mode.permission_mode(), borril);
        }
    }

    #[test]
    fn user_rules_come_before_the_defaults() {
        let user = vec![PermissionRule::parse("bash(cargo test*)").unwrap()];
        let config = AgentConfig {
            mode: Mode::AcceptEdits,
            ..AgentConfig::default()
        };
        let rules: Vec<String> = developer_rules(&user, &config)
            .iter()
            .map(ToString::to_string)
            .collect();
        assert_eq!(rules[0], "bash(cargo test*)=allow");
        assert_eq!(rules[1], "write(**)=allow");
        assert!(!rules.iter().any(|r| r.contains(".env")), "{rules:?}");
        assert!(rules.contains(&"read(**/*.pem)=deny".to_string()));
        assert!(rules.contains(&"grep(~/.ssh/**)=deny".to_string()));
        let denying = AgentConfig {
            secret_reads: SecretReads::Deny,
            ..AgentConfig::default()
        };
        let rules: Vec<String> = default_rules(&denying)
            .iter()
            .map(ToString::to_string)
            .collect();
        assert!(rules.contains(&"read(**/.env*)=deny".to_string()));
        let plain: Vec<String> = default_rules(&AgentConfig::default())
            .iter()
            .map(ToString::to_string)
            .collect();
        assert!(!plain.iter().any(|r| r.starts_with("write")));
    }

    #[test]
    fn the_project_root_is_the_git_top_level_else_the_directory() {
        let base = std::env::temp_dir().join(format!("borril_agent_root_{}", std::process::id()));
        let repo = base.join("repo");
        let deep = repo.join("src").join("deep");
        let loose = base.join("loose");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        std::fs::create_dir_all(&deep).unwrap();
        std::fs::create_dir_all(&loose).unwrap();
        let repo = std::fs::canonicalize(&repo).unwrap();
        assert_eq!(project_root(&deep).unwrap(), repo);
        assert_eq!(project_root(&repo).unwrap(), repo);
        assert_eq!(
            project_root(&loose).unwrap(),
            std::fs::canonicalize(&loose).unwrap()
        );
        std::fs::write(deep.join(".git"), "gitdir: elsewhere").unwrap();
        assert_eq!(
            project_root(&deep).unwrap(),
            std::fs::canonicalize(&deep).unwrap()
        );
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn notebook_boolean_and_table_configure_agent_notebook() {
        let unset = AgentConfig::from_table(&table(json!({}))).unwrap();
        assert_eq!(unset.notebook, Some(NotebookConfig::default()));

        let off = AgentConfig::from_table(&table(json!({ "notebook": false }))).unwrap();
        assert!(off.notebook.is_none());

        let on = AgentConfig::from_table(&table(json!({ "notebook": true }))).unwrap();
        assert_eq!(on.notebook, Some(NotebookConfig::default()));

        let custom = AgentConfig::from_table(&table(json!({
            "notebook": {
                "max_files": 25,
                "max_file_bytes": 65536,
                "max_total_bytes": 524288,
                "max_pinned_bytes": 4096,
                "route_uploads_over_bytes": false,
                "expand_macros": false,
                "send_file": false,
            }
        })))
        .unwrap();
        let nb = custom.notebook.as_ref().expect("notebook configured");
        assert_eq!(nb.max_files, 25);
        assert_eq!(nb.max_file_bytes, 65536);
        assert_eq!(nb.max_total_bytes, 524288);
        assert_eq!(nb.max_pinned_bytes, 4096);
        assert_eq!(nb.route_uploads_over_bytes, None);
        assert!(!nb.expand_macros);
        assert!(!nb.send_file);

        let disabled_table = AgentConfig::from_table(&table(json!({
            "notebook": { "enabled": false }
        })))
        .unwrap();
        assert!(disabled_table.notebook.is_none());

        for bad in [
            json!({ "notebook": "yes" }),
            json!({ "notebook": { "unknown_key": 1 } }),
            json!({ "notebook": { "max_files": 0 } }),
            json!({ "notebook": { "send_file": "true" } }),
        ] {
            assert!(
                AgentConfig::from_table(&table(bad.clone())).is_err(),
                "{bad}"
            );
        }
    }
}
