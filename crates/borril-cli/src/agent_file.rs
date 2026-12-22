use borril_runtime::AgentDef;
use borril_runtime::skills::FileSkillCatalog;
use serde_json::Value;
use std::path::Path;

/// Reads an agent from a JSON file, for running it without Python or Node.js.
///
/// The file holds `name`, `model` and optionally `purpose`, `instructions`, `skills` (directories
/// of skill folders, relative to the file), `plugins` (built-in plugin names such as
/// `sandbox`), `switchable_models` (the `provider/model` names a session may be switched to)
/// and `max_steps`.
///
/// # Errors
///
/// Returns a message if the file cannot be read, is not such an object, or a skill
/// directory cannot be loaded.
pub fn load(path: &Path) -> Result<AgentDef, String> {
    let text = std::fs::read_to_string(path)
        .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    parse(&text, path.parent().unwrap_or(Path::new(".")))
        .map_err(|e| format!("{}: {e}", path.display()))
}

const KEYS: &[&str] = &[
    "name",
    "model",
    "purpose",
    "instructions",
    "skills",
    "plugins",
    "switchable_models",
    "max_steps",
];

fn string_field<'a>(value: &'a Value, key: &str) -> Result<Option<&'a str>, String> {
    match value.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) => Ok(Some(value)),
        Some(_) => Err(format!("'{key}' must be a string")),
    }
}

fn strings(value: &Value, key: &str) -> Result<Vec<String>, String> {
    match value.get(key) {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Array(items)) => items
            .iter()
            .map(|v| {
                v.as_str()
                    .map(str::to_string)
                    .ok_or(format!("'{key}' must list strings"))
            })
            .collect(),
        Some(_) => Err(format!("'{key}' must be a list")),
    }
}

/// Parses an agent definition, resolving skill directories against `base`.
///
/// # Errors
///
/// Returns a message naming the field that is missing or invalid.
pub fn parse(text: &str, base: &Path) -> Result<AgentDef, String> {
    let value: Value = serde_json::from_str(text).map_err(|e| format!("invalid JSON: {e}"))?;
    let object = value
        .as_object()
        .ok_or("agent definition must be a JSON object")?;
    if let Some(key) = object.keys().find(|k| !KEYS.contains(&k.as_str())) {
        return Err(format!(
            "unknown key '{key}'; expected one of {}",
            KEYS.join(", ")
        ));
    }
    let name = string_field(&value, "name")?.ok_or("missing 'name'")?;
    borril_kernel::validate_agent_name(name)?;
    let model = string_field(&value, "model")?.ok_or("missing 'model' (as provider/model)")?;
    if !model.contains('/') {
        return Err(format!("'model' must be provider/model, got '{model}'"));
    }
    let mut agent = AgentDef::new(name).model(model);
    if let Some(purpose) = string_field(&value, "purpose")? {
        agent = agent.purpose(purpose);
    }
    if let Some(instructions) = string_field(&value, "instructions")? {
        agent = agent.instructions(instructions);
    }
    match value.get("max_steps") {
        None | Some(Value::Null) => {}
        Some(Value::Number(number)) => {
            let steps = number
                .as_u64()
                .ok_or_else(|| format!("'max_steps' must be a positive integer, got {number}"))?;
            let max = u64::from(u32::MAX - 1);
            if !(1..=max).contains(&steps) {
                return Err(format!(
                    "'max_steps' must be between 1 and {max}, got {steps}"
                ));
            }
            agent = agent.max_steps(steps as u32);
        }
        Some(_) => return Err("'max_steps' must be an integer".into()),
    }
    let switchable = strings(&value, "switchable_models")?;
    if let Some(bad) = switchable.iter().find(|m| !m.contains('/')) {
        return Err(format!(
            "'switchable_models' must list provider/model names, got '{bad}'"
        ));
    }
    agent = agent.switchable_models(switchable);
    for plugin in strings(&value, "plugins")? {
        agent = agent.plugin(plugin);
    }
    for dir in strings(&value, "skills")? {
        let catalog = FileSkillCatalog::discover(base.join(&dir))
            .map_err(|e| format!("skills in {dir}: {e}"))?;
        agent = agent
            .file_skills(&catalog)
            .map_err(|e| format!("skills in {dir}: {e}"))?;
    }
    Ok(agent)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_an_agent_and_reports_missing_fields() {
        let agent = parse(
            r#"{"name": "helper", "model": "anthropic/claude-sonnet-5-5", "instructions": "Be brief.", "plugins": ["sandbox"]}"#,
            Path::new("."),
        )
        .unwrap();
        assert_eq!(agent.id(), "helper");
        assert_eq!(
            parse(r#"{"model": "a/b"}"#, Path::new(".")).unwrap_err(),
            "missing 'name'"
        );
        assert!(parse(r#"{"name": "x", "model": "plain"}"#, Path::new(".")).is_err());
        assert!(
            parse(r#"{"name": "x:y", "model": "a/b"}"#, Path::new("."))
                .unwrap_err()
                .contains("must not contain ':'")
        );
        assert!(
            parse(
                r#"{"name": "x", "model": "a/b", "plugins": "sandbox"}"#,
                Path::new(".")
            )
            .is_err()
        );
    }

    #[test]
    fn rejects_overflowing_max_steps_unknown_keys_and_wrong_types() {
        for (text, key) in [
            (
                r#"{"name": "x", "model": "a/b", "max_steps": 4294967297}"#,
                "max_steps",
            ),
            (
                r#"{"name": "x", "model": "a/b", "max_steps": 4294967295}"#,
                "max_steps",
            ),
            (
                r#"{"name": "x", "model": "a/b", "max_steps": 0}"#,
                "max_steps",
            ),
            (
                r#"{"name": "x", "model": "a/b", "max_steps": "20"}"#,
                "max_steps",
            ),
            (
                r#"{"name": "x", "model": "a/b", "max_steps": -1}"#,
                "max_steps",
            ),
            (
                r#"{"name": "x", "model": "a/b", "unknown": true}"#,
                "unknown",
            ),
            (r#"{"name": 7, "model": "a/b"}"#, "name"),
            (r#"{"name": "x", "model": ["a/b"]}"#, "model"),
            (r#"{"name": "x", "model": "a/b", "purpose": 42}"#, "purpose"),
            (
                r#"{"name": "x", "model": "a/b", "instructions": false}"#,
                "instructions",
            ),
        ] {
            let error = parse(text, Path::new(".")).unwrap_err();
            assert!(error.contains(key), "{text}: {error}");
        }
        assert_eq!(
            parse("[]", Path::new(".")).unwrap_err(),
            "agent definition must be a JSON object"
        );
        for steps in [1_u64, 4294967294] {
            assert!(
                parse(
                    &format!(r#"{{"name": "x", "model": "a/b", "max_steps": {steps}}}"#),
                    Path::new(".")
                )
                .is_ok()
            );
        }
    }

    #[test]
    fn lists_the_models_a_session_may_switch_to() {
        let agent = parse(
            r#"{"name": "helper", "model": "anthropic/claude-sonnet-5-5",
                "switchable_models": ["anthropic/claude-opus-5-5", "openai/gpt-6-luna"]}"#,
            Path::new("."),
        )
        .unwrap();
        let spec = agent
            .into_template_spec(&std::collections::HashMap::new(), None)
            .unwrap();
        let names: Vec<String> = spec
            .model_policy
            .switchable
            .iter()
            .map(|m| format!("{}/{}", m.provider, m.model))
            .collect();
        assert_eq!(names, ["anthropic/claude-opus-5-5", "openai/gpt-6-luna"]);
        assert!(
            parse(
                r#"{"name": "x", "model": "a/b", "switchable_models": ["bare"]}"#,
                Path::new(".")
            )
            .unwrap_err()
            .contains("provider/model")
        );
    }
}
