use crate::mcp::{McpServerConfig, McpToolPolicy};
use crate::profile::{
    LimitKind, LimitName, LimitOverrides, Profile, fraction_to_permille, usd_to_micro,
};
use borril_kernel::{Limit, PermissionRule};
use borril_providers::{CatalogDocument, ModelCatalog};
use serde_json::{Map, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;
use thiserror::Error;

/// The environment variable naming the config file.
pub const CONFIG_ENV: &str = "BORRIL_CONFIG";

/// The environment variable naming the profile.
pub const PROFILE_ENV: &str = "BORRIL_PROFILE";

const TOP_LEVEL_KEYS: [&str; 12] = [
    "profile",
    "permissions",
    "mcp",
    "models_file",
    "models_files",
    "catalog",
    "development",
    "production",
    "daemon",
    "agent",
    "credentials",
    "ui",
];

/// A config file that could not be used. Startup stops on it rather than running without it.
#[derive(Debug, Error)]
pub enum ConfigError {
    /// The file could not be read.
    #[error("config file {path}: {detail}")]
    Read {
        /// The file.
        path: PathBuf,
        /// Why it could not be read.
        detail: String,
    },
    /// The file is not valid TOML or JSON, or a setting in it is wrong.
    #[error("config file {path}: {detail}")]
    Invalid {
        /// The file.
        path: PathBuf,
        /// What is wrong, naming the key.
        detail: String,
    },
    /// `BORRIL_PROFILE` names no profile.
    #[error("{PROFILE_ENV}: {0}")]
    Profile(String),
}

/// The settings of a Borril config file: the profile, model catalog, limits of both profiles
/// and daemon settings.
///
/// The file is TOML, or JSON when its name ends in `.json`. Any key it doesn't know, a wrong
/// type or an out-of-range limit is an error, because a typo that was ignored would silently
/// remove a cap. `crates/borrild/borril.example.toml` lists every setting.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ConfigFile {
    /// Where the file was read from.
    pub path: PathBuf,
    /// The profile the file selects, if any.
    pub profile: Option<Profile>,
    /// Catalog files layered over the built-in catalog, relative to the config file.
    pub models_files: Vec<PathBuf>,
    /// Providers and models layered over those files.
    pub catalog: Option<CatalogDocument>,
    /// Limits for the `development` profile.
    pub development: LimitOverrides,
    /// Limits for the `production` profile.
    pub production: LimitOverrides,
    /// Permission rules from the top-level `[permissions]` table, for both profiles. They are
    /// tried before the profile's own rules.
    pub permissions: Vec<PermissionRule>,
    /// Permission rules for the `development` profile, in the order they are tried.
    pub development_permissions: Vec<PermissionRule>,
    /// Permission rules for the `production` profile, in the order they are tried.
    pub production_permissions: Vec<PermissionRule>,
    /// The `[daemon]` table, which `borrild` reads and checks itself.
    pub daemon: Map<String, Value>,
    /// The `[agent]` table, which the `borril agent` coding agent reads and checks itself.
    pub agent: Map<String, Value>,
    /// The `[credentials]` table, which the `borril` CLI reads and checks itself.
    pub credentials: Map<String, Value>,
    /// The `[ui]` table, which the `borril` CLI reads and checks itself.
    pub ui: Map<String, Value>,
    /// MCP servers from the `[mcp.NAME]` tables, for both profiles.
    pub mcp: Vec<ConfigMcpServer>,
    /// MCP servers from `[development.mcp.NAME]`, which replace a shared one of the same name.
    pub development_mcp: Vec<ConfigMcpServer>,
    /// MCP servers from `[production.mcp.NAME]`, which replace a shared one of the same name.
    pub production_mcp: Vec<ConfigMcpServer>,
}

/// An MCP server as a config file describes it, before `${VAR}` references are read from
/// the environment.
///
/// ```toml
/// [mcp.github]
/// url = "https://api.githubcopilot.com/mcp/"
/// headers = { Authorization = "Bearer ${GITHUB_TOKEN}" }
/// tools = { search_issues = "read", create_issue = "ask" }
///
/// [mcp.files]
/// command = "mcp-files"
/// args = ["--root", "/srv/data"]
/// env = { LOG_LEVEL = "warn" }
/// tools = { read_file = "read" }
/// trusted = true
/// required = false
/// ```
///
/// A server has either `command` or `url`. `tools` names the server's tools agents get:
/// `"read"` for one that only reads and runs without approval, `"ask"` for one that changes
/// something and asks. Output is untrusted unless `trusted` is true. A `required` server
/// (the default) that can't be reached stops startup; one with `required = false` is skipped
/// with a warning and its plugin has no tools.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConfigMcpServer {
    /// The server's name: its tools are `mcp__NAME__TOOL` and its plugin `mcp-NAME`.
    pub name: String,
    /// The program of a stdio server.
    pub command: Option<String>,
    /// The arguments of a stdio server.
    pub args: Vec<String>,
    /// The environment of a stdio server, which gets nothing else from the host's.
    pub env: BTreeMap<String, String>,
    /// The working directory of a stdio server.
    pub cwd: Option<PathBuf>,
    /// The endpoint of an HTTP server.
    pub url: Option<String>,
    /// Headers for every request to an HTTP server.
    pub headers: BTreeMap<String, String>,
    /// The allowed tools and whether each only reads.
    pub tools: BTreeMap<String, McpToolPolicy>,
    /// Whether the server's output is trusted.
    pub trusted: bool,
    /// Whether startup stops when the server can't be reached.
    pub required: bool,
    /// Seconds one request may take.
    pub timeout_secs: Option<u64>,
}

impl ConfigMcpServer {
    /// Builds the client configuration, reading each `${VAR}` in `env`, `headers`, `args` and
    /// `url` from the environment.
    ///
    /// # Errors
    ///
    /// Returns what is wrong: a variable that is not set, or an unclosed `${`.
    pub fn to_config(&self) -> Result<McpServerConfig, String> {
        let expand = |text: &str| expand_env(text).map_err(|e| format!("mcp.{}: {e}", self.name));
        let mut config = match (&self.command, &self.url) {
            (Some(command), None) => {
                let mut config = McpServerConfig::stdio(&self.name, command);
                for arg in &self.args {
                    config = config.arg(expand(arg)?);
                }
                for (key, value) in &self.env {
                    config = config.env(key, expand(value)?);
                }
                if let Some(cwd) = &self.cwd {
                    config = config.current_dir(cwd);
                }
                config
            }
            (None, Some(url)) => {
                let mut config = McpServerConfig::http(&self.name, expand(url)?);
                for (key, value) in &self.headers {
                    config = config.header(key, expand(value)?);
                }
                config
            }
            _ => return Err(format!("mcp.{} needs either command or url", self.name)),
        };
        for (tool, policy) in &self.tools {
            config = config.allow_tool(tool, policy.clone());
        }
        if let Some(secs) = self.timeout_secs {
            config = config.request_timeout(Duration::from_secs(secs));
        }
        Ok(config.trusted(self.trusted))
    }
}

fn expand_env(text: &str) -> Result<String, String> {
    let mut out = String::new();
    let mut rest = text;
    while let Some(start) = rest.find("${") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        let end = after
            .find('}')
            .ok_or_else(|| format!("unclosed '${{' in {text:?}"))?;
        let name = &after[..end];
        let value =
            std::env::var(name).map_err(|_| format!("environment variable {name} is not set"))?;
        out.push_str(&value);
        rest = &after[end + 1..];
    }
    out.push_str(rest);
    Ok(out)
}

impl ConfigFile {
    /// Reads and checks a config file.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigError`] when the file can't be read, doesn't parse, or holds an unknown
    /// key or a bad value.
    pub fn load(path: impl AsRef<Path>) -> Result<Self, ConfigError> {
        let path = path.as_ref().to_path_buf();
        let raw = std::fs::read_to_string(&path).map_err(|e| ConfigError::Read {
            path: path.clone(),
            detail: e.to_string(),
        })?;
        Self::parse(&path, &raw)
    }

    /// Reads the file `BORRIL_CONFIG` names, or returns `None` when it names none.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigError`] as [`ConfigFile::load`] does.
    pub fn from_env() -> Result<Option<Self>, ConfigError> {
        match std::env::var(CONFIG_ENV) {
            Ok(p) if !p.trim().is_empty() => Self::load(p.trim()).map(Some),
            _ => Ok(None),
        }
    }

    /// Parses a config file's text; `path` decides the format and resolves relative paths.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigError::Invalid`] naming the first problem found.
    pub fn parse(path: &Path, raw: &str) -> Result<Self, ConfigError> {
        let invalid = |detail: String| ConfigError::Invalid {
            path: path.to_path_buf(),
            detail,
        };
        let value: Value = if path.extension().is_some_and(|e| e == "json") {
            serde_json::from_str(raw).map_err(|e| invalid(format!("not valid JSON: {e}")))?
        } else {
            toml::from_str(raw).map_err(|e| invalid(format!("not valid TOML: {e}")))?
        };
        let Value::Object(top) = value else {
            return Err(invalid("the file must be a table of settings".into()));
        };
        let base = path.parent().map(Path::to_path_buf).unwrap_or_default();
        let mut out = Self {
            path: path.to_path_buf(),
            ..Self::default()
        };
        for (key, val) in &top {
            match key.as_str() {
                "profile" => {
                    let s = val
                        .as_str()
                        .ok_or_else(|| invalid("profile must be a string".into()))?;
                    out.profile = Some(s.parse().map_err(|e: String| invalid(e))?);
                }
                "models_file" => {
                    let s = val
                        .as_str()
                        .ok_or_else(|| invalid("models_file must be a path".into()))?;
                    out.models_files.push(base.join(s));
                }
                "models_files" => {
                    let items = val
                        .as_array()
                        .ok_or_else(|| invalid("models_files must be a list of paths".into()))?;
                    for item in items {
                        let s = item.as_str().ok_or_else(|| {
                            invalid("models_files must be a list of paths".into())
                        })?;
                        out.models_files.push(base.join(s));
                    }
                }
                "catalog" => out.catalog = Some(parse_catalog(val).map_err(invalid)?),
                "development" => {
                    (
                        out.development,
                        out.development_permissions,
                        out.development_mcp,
                    ) = parse_section(key, val).map_err(invalid)?;
                }
                "production" => {
                    (
                        out.production,
                        out.production_permissions,
                        out.production_mcp,
                    ) = parse_section(key, val).map_err(invalid)?;
                }
                "permissions" => out.permissions = parse_permissions(None, val).map_err(invalid)?,
                "mcp" => out.mcp = parse_mcp("mcp", val).map_err(invalid)?,
                "daemon" => {
                    out.daemon = val
                        .as_object()
                        .cloned()
                        .ok_or_else(|| invalid("daemon must be a table".into()))?;
                }
                "agent" => {
                    out.agent = val
                        .as_object()
                        .cloned()
                        .ok_or_else(|| invalid("agent must be a table".into()))?;
                }
                "credentials" => {
                    out.credentials = val
                        .as_object()
                        .cloned()
                        .ok_or_else(|| invalid("credentials must be a table".into()))?;
                }
                "ui" => {
                    out.ui = val
                        .as_object()
                        .cloned()
                        .ok_or_else(|| invalid("ui must be a table".into()))?;
                }
                other => {
                    return Err(invalid(format!(
                        "unknown key '{other}'; expected one of {}",
                        TOP_LEVEL_KEYS.join(", ")
                    )));
                }
            }
        }
        Ok(out)
    }

    /// Returns the limits the file sets for `profile`.
    pub fn limits(&self, profile: Profile) -> &LimitOverrides {
        match profile {
            Profile::Development => &self.development,
            Profile::Production => &self.production,
        }
    }

    /// Returns the permission rules the file sets for `profile`, in the order they are tried:
    /// the top-level `[permissions]` rules, then the profile's own.
    pub fn permission_rules(&self, profile: Profile) -> Vec<PermissionRule> {
        let own = match profile {
            Profile::Development => &self.development_permissions,
            Profile::Production => &self.production_permissions,
        };
        self.permissions.iter().chain(own).cloned().collect()
    }

    /// Returns the MCP servers for `profile`: the shared `[mcp]` servers, with those the
    /// profile's own `mcp` table names replaced, then the profile's others, by name.
    pub fn mcp_servers(&self, profile: Profile) -> Vec<ConfigMcpServer> {
        let own = match profile {
            Profile::Development => &self.development_mcp,
            Profile::Production => &self.production_mcp,
        };
        let mut servers: BTreeMap<String, ConfigMcpServer> = self
            .mcp
            .iter()
            .map(|server| (server.name.clone(), server.clone()))
            .collect();
        for server in own {
            servers.insert(server.name.clone(), server.clone());
        }
        servers.into_values().collect()
    }

    /// Layers the file's catalog files and catalog over `catalog`.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigError::Invalid`] when a catalog file can't be loaded.
    pub fn apply_catalog(&self, catalog: &ModelCatalog) -> Result<(), ConfigError> {
        for file in &self.models_files {
            catalog.merge_file(file).map_err(|e| ConfigError::Invalid {
                path: self.path.clone(),
                detail: format!("models file {}: {e}", file.display()),
            })?;
        }
        if let Some(doc) = &self.catalog {
            catalog.merge_document(doc);
        }
        Ok(())
    }
}

/// Picks the active profile: a flag, else `BORRIL_PROFILE`, else the config file, else
/// development. Returns the profile and where it came from.
///
/// # Errors
///
/// Returns [`ConfigError::Profile`] when `BORRIL_PROFILE` names no profile.
pub fn resolve_profile(
    flag: Option<Profile>,
    file: Option<&ConfigFile>,
) -> Result<(Profile, &'static str), ConfigError> {
    if let Some(p) = flag {
        return Ok((p, "flag"));
    }
    if let Ok(raw) = std::env::var(PROFILE_ENV)
        && !raw.trim().is_empty()
    {
        return Ok((raw.parse().map_err(ConfigError::Profile)?, PROFILE_ENV));
    }
    if let Some(p) = file.and_then(|f| f.profile) {
        return Ok((p, "config file"));
    }
    Ok((Profile::Development, "default"))
}

type Section = (LimitOverrides, Vec<PermissionRule>, Vec<ConfigMcpServer>);

fn parse_section(section: &str, val: &Value) -> Result<Section, String> {
    let table = val
        .as_object()
        .ok_or_else(|| format!("[{section}] must be a table"))?;
    let mut out = LimitOverrides::default();
    let mut rules = Vec::new();
    let mut mcp = Vec::new();
    for (key, val) in table {
        if key == "permissions" {
            rules = parse_permissions(Some(section), val)?;
            continue;
        }
        if key == "mcp" {
            mcp = parse_mcp(&format!("{section}.mcp"), val)?;
            continue;
        }
        if key == "limits" {
            let limits = val
                .as_object()
                .ok_or_else(|| format!("[{section}.limits] must be a table"))?;
            for (lkey, lval) in limits {
                let name = LimitName::from_key(lkey).ok_or_else(|| {
                    format!(
                        "unknown key '{section}.limits.{lkey}'; expected one of {}",
                        LimitName::ALL.map(LimitName::key).join(", ")
                    )
                })?;
                let limit =
                    parse_limit(name, lval).map_err(|e| format!("{section}.limits.{lkey}: {e}"))?;
                out.set(name, limit)
                    .map_err(|e| format!("{section}.limits: {e}"))?;
            }
        } else {
            return Err(format!(
                "unknown key '{section}.{key}'; expected 'limits', 'permissions' or 'mcp'"
            ));
        }
    }
    Ok((out, rules, mcp))
}

fn parse_mcp(section: &str, val: &Value) -> Result<Vec<ConfigMcpServer>, String> {
    let table = val
        .as_object()
        .ok_or_else(|| format!("[{section}] must be a table of servers"))?;
    let mut servers = Vec::new();
    for (name, val) in table {
        let at = format!("{section}.{name}");
        let entry = val
            .as_object()
            .ok_or_else(|| format!("[{at}] must be a table"))?;
        let text = |key: &str| -> Result<Option<String>, String> {
            match entry.get(key) {
                None => Ok(None),
                Some(Value::String(s)) => Ok(Some(s.clone())),
                Some(_) => Err(format!("{at}.{key} must be a string")),
            }
        };
        let strings = |key: &str| -> Result<BTreeMap<String, String>, String> {
            match entry.get(key) {
                None => Ok(BTreeMap::new()),
                Some(Value::Object(map)) => map
                    .iter()
                    .map(|(k, v)| {
                        v.as_str()
                            .map(|v| (k.clone(), v.to_string()))
                            .ok_or_else(|| format!("{at}.{key}.{k} must be a string"))
                    })
                    .collect(),
                Some(_) => Err(format!("{at}.{key} must be a table of strings")),
            }
        };
        let flag = |key: &str, default: bool| -> Result<bool, String> {
            match entry.get(key) {
                None => Ok(default),
                Some(Value::Bool(b)) => Ok(*b),
                Some(_) => Err(format!("{at}.{key} must be true or false")),
            }
        };
        for key in entry.keys() {
            if !MCP_KEYS.contains(&key.as_str()) {
                return Err(format!(
                    "unknown key '{at}.{key}'; expected one of {}",
                    MCP_KEYS.join(", ")
                ));
            }
        }
        let args = match entry.get("args") {
            None => Vec::new(),
            Some(Value::Array(items)) => items
                .iter()
                .map(|v| {
                    v.as_str()
                        .map(String::from)
                        .ok_or_else(|| format!("{at}.args must be a list of strings"))
                })
                .collect::<Result<_, _>>()?,
            Some(_) => return Err(format!("{at}.args must be a list of strings")),
        };
        let mut tools = BTreeMap::new();
        for (tool, kind) in strings("tools")? {
            let policy = match kind.as_str() {
                "read" => McpToolPolicy::read_only(),
                "ask" => McpToolPolicy::default(),
                other => {
                    return Err(format!(
                        "{at}.tools.{tool} is '{other}'; expected \"read\" or \"ask\""
                    ));
                }
            };
            tools.insert(tool, policy);
        }
        let timeout_secs = match entry.get("timeout_secs") {
            None => None,
            Some(v) => Some(
                v.as_u64()
                    .filter(|n| *n > 0)
                    .ok_or_else(|| format!("{at}.timeout_secs must be a positive integer"))?,
            ),
        };
        let server = ConfigMcpServer {
            name: name.clone(),
            command: text("command")?,
            args,
            env: strings("env")?,
            cwd: text("cwd")?.map(PathBuf::from),
            url: text("url")?,
            headers: strings("headers")?,
            tools,
            trusted: flag("trusted", false)?,
            required: flag("required", true)?,
            timeout_secs,
        };
        if server.command.is_some() == server.url.is_some() {
            return Err(format!("[{at}] needs either command or url"));
        }
        if server.command.is_some() && !server.headers.is_empty() {
            return Err(format!("{at}.headers only applies to a url server"));
        }
        if server.url.is_some()
            && (!server.args.is_empty() || !server.env.is_empty() || server.cwd.is_some())
        {
            return Err(format!(
                "{at}: args, env and cwd only apply to a command server"
            ));
        }
        servers.push(server);
    }
    Ok(servers)
}

const MCP_KEYS: [&str; 10] = [
    "command",
    "args",
    "env",
    "cwd",
    "url",
    "headers",
    "tools",
    "trusted",
    "required",
    "timeout_secs",
];

fn parse_permissions(section: Option<&str>, val: &Value) -> Result<Vec<PermissionRule>, String> {
    let name = section.map_or_else(|| "permissions".to_string(), |s| format!("{s}.permissions"));
    let spelling = "rules = [\"bash(git status*)\"] under [permissions], or under \
                    [development.permissions] or [production.permissions] for one profile";
    let table = val
        .as_object()
        .ok_or_else(|| format!("[{name}] must be a table, such as {spelling}"))?;
    let mut rules = Vec::new();
    for (key, val) in table {
        if key != "rules" {
            return Err(format!(
                "unknown key '{name}.{key}'; [{name}] takes only 'rules', such as {spelling}"
            ));
        }
        let items = val.as_array().ok_or_else(|| {
            format!("{name}.rules must be a list of rules such as \"bash(git status*)\"")
        })?;
        for item in items {
            let text = item
                .as_str()
                .ok_or_else(|| format!("{name}.rules must be a list of strings"))?;
            rules.push(text.parse().map_err(|e| format!("{name}.rules: {e}"))?);
        }
    }
    Ok(rules)
}

fn parse_limit(name: LimitName, val: &Value) -> Result<Limit<u64>, String> {
    match (name.kind(), val) {
        (_, Value::String(s)) if s == "unlimited" && name.allows_unlimited() => {
            Ok(Limit::Unlimited)
        }
        (LimitKind::Switch, Value::Bool(b)) => Ok(Limit::At(u64::from(*b))),
        (LimitKind::Switch, _) => Err("must be true or false".into()),
        (LimitKind::Fraction, Value::Number(n)) => {
            let share = n
                .as_f64()
                .ok_or_else(|| "must be a fraction from 0 to 1".to_string())?;
            Ok(Limit::At(fraction_to_permille(share)?))
        }
        (LimitKind::Fraction, _) => Err("must be a fraction from 0 to 1, such as 0.8".into()),
        (LimitKind::Money, Value::Number(n)) => {
            let dollars = n
                .as_f64()
                .ok_or_else(|| "must be a number of dollars".to_string())?;
            Ok(Limit::At(usd_to_micro(dollars)?))
        }
        (LimitKind::Money, _) if name.allows_unlimited() => {
            Err("must be a number of dollars or \"unlimited\"".into())
        }
        (LimitKind::Money, _) => Err("must be a number of dollars".into()),
        (LimitKind::Count, Value::Number(n)) => n.as_u64().map(Limit::At).ok_or_else(|| {
            if name.allows_unlimited() {
                "must be a whole number or \"unlimited\"".to_string()
            } else {
                "must be a whole number".to_string()
            }
        }),
        (LimitKind::Count, _) if name.allows_unlimited() => {
            Err("must be a whole number or \"unlimited\"".into())
        }
        (LimitKind::Count, _) => Err("must be a whole number".into()),
    }
}

fn parse_catalog(val: &Value) -> Result<CatalogDocument, String> {
    let doc: CatalogDocument =
        serde_json::from_value(val.clone()).map_err(|e| format!("catalog: {e}"))?;
    let back = serde_json::to_value(&doc).map_err(|e| format!("catalog: {e}"))?;
    let mut unknown = Vec::new();
    unknown_keys(val, &back, "catalog", "", &mut unknown);
    for candidate in unknown {
        let mut without = val.clone();
        if let Some(Value::Object(parent)) = without.pointer_mut(&candidate.parent) {
            parent.remove(&candidate.key);
        }
        let ignored = serde_json::from_value::<CatalogDocument>(without)
            .ok()
            .and_then(|d| serde_json::to_value(&d).ok())
            .is_some_and(|v| v == back);
        if ignored {
            return Err(format!("unknown key '{}'", candidate.path));
        }
    }
    Ok(doc)
}

struct UnknownKey {
    path: String,
    parent: String,
    key: String,
}

fn unknown_keys(
    given: &Value,
    known: &Value,
    prefix: &str,
    pointer: &str,
    out: &mut Vec<UnknownKey>,
) {
    match (given, known) {
        (Value::Object(g), Value::Object(k)) => {
            for (key, gv) in g {
                let path = format!("{prefix}.{key}");
                match k.get(key) {
                    Some(kv) => {
                        let child =
                            format!("{pointer}/{}", key.replace('~', "~0").replace('/', "~1"));
                        unknown_keys(gv, kv, &path, &child, out);
                    }
                    None => out.push(UnknownKey {
                        path,
                        parent: pointer.to_string(),
                        key: key.clone(),
                    }),
                }
            }
        }
        (Value::Array(g), Value::Array(k)) => {
            for (i, (gv, kv)) in g.iter().zip(k).enumerate() {
                unknown_keys(
                    gv,
                    kv,
                    &format!("{prefix}[{i}]"),
                    &format!("{pointer}/{i}"),
                    out,
                );
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(raw: &str) -> Result<ConfigFile, ConfigError> {
        ConfigFile::parse(Path::new("/etc/borril/borril.toml"), raw)
    }

    #[test]
    fn config_file_reads_mcp_servers_per_profile() {
        let cfg = parse(
            r#"
[mcp.docs]
url = "https://mcp.example.com/mcp"
headers = { Authorization = "Bearer ${BORRIL_TEST_MCP_PATH_VAR}" }
tools = { search = "read", publish = "ask" }

[mcp.files]
command = "mcp-files"
args = ["--root", "/srv"]
tools = { read_file = "read" }
trusted = true

[production.mcp.docs]
url = "https://internal.example.com/mcp"
required = false
"#,
        )
        .unwrap();
        let dev = cfg.mcp_servers(Profile::Development);
        assert_eq!(dev.len(), 2);
        let docs = dev.iter().find(|s| s.name == "docs").unwrap();
        assert_eq!(docs.tools["search"], McpToolPolicy::read_only());
        assert_eq!(docs.tools["publish"], McpToolPolicy::default());
        assert!(docs.required && !docs.trusted);
        assert!(
            docs.to_config()
                .unwrap_err()
                .contains("BORRIL_TEST_MCP_PATH_VAR")
        );
        let files = dev
            .iter()
            .find(|s| s.name == "files")
            .unwrap()
            .to_config()
            .unwrap();
        assert!(files.trusted);
        let prod = cfg.mcp_servers(Profile::Production);
        let docs = prod.iter().find(|s| s.name == "docs").unwrap();
        assert!(!docs.required);
        assert_eq!(
            docs.url.as_deref(),
            Some("https://internal.example.com/mcp")
        );

        for bad in [
            "[mcp.x]\ntools = {}\n",
            "[mcp.x]\ncommand = \"a\"\nurl = \"http://b\"\n",
            "[mcp.x]\nurl = \"http://b\"\ntools = { t = \"write\" }\n",
            "[mcp.x]\nurl = \"http://b\"\nargs = [\"a\"]\n",
            "[mcp.x]\nurl = \"http://b\"\ntrust = true\n",
        ] {
            assert!(parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn config_file_catalog_accepts_the_long_pricing_names() {
        let cfg = parse(
            r#"
[catalog.providers.local]
api = "openai_chat"
base_url = "http://127.0.0.1:9/v1"

[catalog.providers.local.models.m1]
pricing = { input_per_mtok_usd = 1.0, output_per_mtok_usd = 2.0, cached_read_per_mtok_usd = 0.1, cache_write_per_mtok_usd = 1.25, reasoning_per_mtok_usd = 3.0 }

[catalog.providers.local.models.m2]
pricing = { input = 4.0, output = 5.0 }
"#,
        )
        .unwrap();
        let catalog = serde_json::to_value(cfg.catalog.unwrap()).unwrap();
        let models = &catalog["providers"]["local"]["models"];
        assert_eq!(models["m1"]["pricing"]["input"], 1.0);
        assert_eq!(models["m1"]["pricing"]["output"], 2.0);
        assert_eq!(models["m1"]["pricing"]["cache_read"], 0.1);
        assert_eq!(models["m1"]["pricing"]["cache_write"], 1.25);
        assert_eq!(models["m1"]["pricing"]["reasoning"], 3.0);
        assert_eq!(models["m2"]["pricing"]["input"], 4.0);
    }

    #[test]
    fn config_file_reads_profiles_limits_and_catalog() {
        let cfg = parse(
            r#"
profile = "production"
models_files = ["models.json"]

[catalog.providers.local]
api = "openai_chat"
base_url = "http://localhost:8080/v1"

[development.limits]
max_steps_per_turn = "unlimited"

[production.limits]
max_steps_per_turn = 40
max_turn_spend_usd = 2.5
daily_spend_per_user_usd = 10

[development.permissions]
rules = ["bash(git push*)=ask", "bash(git *)", "read(~/.ssh/**)=deny"]

[daemon]
log_format = "json"

[agent]
mode = "accept-edits"
"#,
        )
        .unwrap();
        assert_eq!(cfg.profile, Some(Profile::Production));
        assert_eq!(
            cfg.models_files,
            vec![PathBuf::from("/etc/borril/models.json")]
        );
        assert_eq!(
            cfg.production.get(LimitName::TurnSpend),
            Limit::At(2_500_000)
        );
        assert_eq!(
            cfg.production.get(LimitName::DailySpend),
            Limit::At(10_000_000)
        );
        assert_eq!(
            cfg.development.get(LimitName::StepsPerTurn),
            Limit::Unlimited
        );
        assert!(
            cfg.catalog
                .as_ref()
                .unwrap()
                .providers
                .contains_key("local")
        );
        let rules: Vec<String> = cfg
            .permission_rules(Profile::Development)
            .iter()
            .map(ToString::to_string)
            .collect();
        assert_eq!(
            rules,
            [
                "bash(git push*)=ask",
                "bash(git *)=allow",
                "read(~/.ssh/**)=deny"
            ]
        );
        assert!(cfg.permission_rules(Profile::Production).is_empty());
        for bad in [
            "[development.permissions]\nrules = [\"bash(\"]",
            "[development.permissions]\nallow = []",
            "[production.permissions]\nrules = \"bash\"",
        ] {
            assert!(parse(bad).is_err(), "{bad}");
        }
        assert_eq!(cfg.daemon["log_format"], "json");
        assert_eq!(cfg.agent["mode"], "accept-edits");
        assert!(parse("agent = 1").is_err());
    }

    #[test]
    fn top_level_permission_rules_apply_to_every_profile_before_the_profiles_own() {
        let cfg = parse(
            r#"
[permissions]
rules = ["bash(rm *)=deny", "bash(git status*)"]

[production.permissions]
rules = ["bash(cargo test*)"]
"#,
        )
        .unwrap();
        let texts = |profile| {
            cfg.permission_rules(profile)
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
        };
        assert_eq!(
            texts(Profile::Development),
            ["bash(rm *)=deny", "bash(git status*)=allow"]
        );
        assert_eq!(
            texts(Profile::Production),
            [
                "bash(rm *)=deny",
                "bash(git status*)=allow",
                "bash(cargo test*)=allow"
            ]
        );
        let err = parse("[permissions]\nallow = []").unwrap_err().to_string();
        assert!(err.contains("'permissions.allow'"), "{err}");
        assert!(err.contains("[development.permissions]"), "{err}");
        let err = parse("[permissions]\nrules = \"bash\"")
            .unwrap_err()
            .to_string();
        assert!(err.contains("permissions.rules must be a list"), "{err}");
    }

    #[test]
    fn config_file_reads_the_ui_table_and_refuses_a_non_table() {
        let cfg = parse("[ui]\ntheme = \"nord\"\n").unwrap();
        assert_eq!(cfg.ui["theme"], "nord");
        assert!(parse("ui = 1").is_err());
        assert!(
            parse("[ui]\ntheme = 1")
                .unwrap()
                .ui
                .get("theme")
                .is_some_and(Value::is_number)
        );
    }

    #[test]
    fn config_file_refuses_unknown_keys_and_bad_values() {
        for (raw, needle) in [
            (
                "[production.limits]\nmax_step_per_turn = 5",
                "production.limits.max_step_per_turn",
            ),
            (
                "[production.limits]\nmax_steps_per_turn = 0",
                "max_steps_per_turn must be",
            ),
            (
                "[production.limits]\nmax_turn_spend_usd = \"lots\"",
                "dollars",
            ),
            ("profle = \"production\"", "unknown key 'profle'"),
            ("profile = \"prod\"", "unknown profile 'prod'"),
            (
                "[catalog.providers.x]\nbase_ulr = \"http://x\"",
                "catalog.providers.x.base_ulr",
            ),
            (
                "[catalog.providers.x.models.m1]\npricing = { inptu_per_mtok_usd = 1.0 }",
                "catalog.providers.x.models.m1.pricing.inptu_per_mtok_usd",
            ),
            (
                "[production]\nmax_steps_per_turn = 5",
                "production.max_steps_per_turn",
            ),
            ("this is = not toml =", "not valid TOML"),
        ] {
            let err = parse(raw).unwrap_err().to_string();
            assert!(err.contains(needle), "{raw:?}: {err}");
        }
    }
}
