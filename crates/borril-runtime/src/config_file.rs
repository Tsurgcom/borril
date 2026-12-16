use crate::profile::{
    LimitKind, LimitName, LimitOverrides, Profile, fraction_to_permille, usd_to_micro,
};
use borril_kernel::{Limit, PermissionRule};
use borril_providers::{CatalogDocument, ModelCatalog};
use serde_json::{Map, Value};
use std::path::{Path, PathBuf};
use thiserror::Error;

/// The environment variable naming the config file.
pub const CONFIG_ENV: &str = "BORRIL_CONFIG";

/// The environment variable naming the profile.
pub const PROFILE_ENV: &str = "BORRIL_PROFILE";

const TOP_LEVEL_KEYS: [&str; 7] = [
    "profile",
    "models_file",
    "models_files",
    "catalog",
    "development",
    "production",
    "daemon",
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
/// remove a cap. `examples/borril.toml` lists every setting.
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
    /// Permission rules for the `development` profile, in the order they are tried.
    pub development_permissions: Vec<PermissionRule>,
    /// Permission rules for the `production` profile, in the order they are tried.
    pub production_permissions: Vec<PermissionRule>,
    /// The `[daemon]` table, which `borrild` reads and checks itself.
    pub daemon: Map<String, Value>,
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
                    (out.development, out.development_permissions) =
                        parse_section(key, val).map_err(invalid)?;
                }
                "production" => {
                    (out.production, out.production_permissions) =
                        parse_section(key, val).map_err(invalid)?;
                }
                "daemon" => {
                    out.daemon = val
                        .as_object()
                        .cloned()
                        .ok_or_else(|| invalid("daemon must be a table".into()))?;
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

    /// Returns the permission rules the file sets for `profile`, in the order they are tried.
    pub fn permission_rules(&self, profile: Profile) -> &[PermissionRule] {
        match profile {
            Profile::Development => &self.development_permissions,
            Profile::Production => &self.production_permissions,
        }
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

fn parse_section(
    section: &str,
    val: &Value,
) -> Result<(LimitOverrides, Vec<PermissionRule>), String> {
    let table = val
        .as_object()
        .ok_or_else(|| format!("[{section}] must be a table"))?;
    let mut out = LimitOverrides::default();
    let mut rules = Vec::new();
    for (key, val) in table {
        if key == "permissions" {
            rules = parse_permissions(section, val)?;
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
                "unknown key '{section}.{key}'; expected 'limits' or 'permissions'"
            ));
        }
    }
    Ok((out, rules))
}

fn parse_permissions(section: &str, val: &Value) -> Result<Vec<PermissionRule>, String> {
    let table = val
        .as_object()
        .ok_or_else(|| format!("[{section}.permissions] must be a table"))?;
    let mut rules = Vec::new();
    for (key, val) in table {
        if key != "rules" {
            return Err(format!(
                "unknown key '{section}.permissions.{key}'; expected 'rules'"
            ));
        }
        let items = val.as_array().ok_or_else(|| {
            format!(
                "{section}.permissions.rules must be a list of rules such as \"bash(git status*)\""
            )
        })?;
        for item in items {
            let text = item
                .as_str()
                .ok_or_else(|| format!("{section}.permissions.rules must be a list of strings"))?;
            rules.push(
                text.parse()
                    .map_err(|e| format!("{section}.permissions.rules: {e}"))?,
            );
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
    unknown_keys(val, &back, "catalog", &mut unknown);
    match unknown.first() {
        Some(key) => Err(format!("unknown key '{key}'")),
        None => Ok(doc),
    }
}

fn unknown_keys(given: &Value, known: &Value, prefix: &str, out: &mut Vec<String>) {
    match (given, known) {
        (Value::Object(g), Value::Object(k)) => {
            for (key, gv) in g {
                let path = format!("{prefix}.{key}");
                match k.get(key) {
                    Some(kv) => unknown_keys(gv, kv, &path, out),
                    None => out.push(path),
                }
            }
        }
        (Value::Array(g), Value::Array(k)) => {
            for (i, (gv, kv)) in g.iter().zip(k).enumerate() {
                unknown_keys(gv, kv, &format!("{prefix}[{i}]"), out);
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
