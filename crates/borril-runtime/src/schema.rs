use serde_json::Value;

pub fn validate_json_schema(schema: &Value, instance: &Value) -> Result<(), Vec<String>> {
    if instance.get("_truncated_raw").is_some() {
        return Err(vec![
            "malformed or truncated JSON arguments; please re-send valid JSON matching the schema"
                .into(),
        ]);
    }

    let mut errors = Vec::new();
    validate_node(schema, schema, instance, "", 0, &mut errors);
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors)
    }
}

const MAX_ECHOED_ARGS_BYTES: usize = 1024;

/// Formats schema validation errors into the tool error the model sees.
///
/// The message lists each failing path and echoes the arguments the model sent,
/// truncated to about 1 KB, so the model can correct the call.
///
/// # Examples
///
/// ```
/// use borril_runtime::format_validation_error;
/// use serde_json::json;
///
/// let msg = format_validation_error(
///     "read_file",
///     &["missing required property 'path'".into()],
///     &json!({"file": "a.rs"}),
/// );
/// assert!(msg.starts_with("invalid arguments for tool 'read_file': missing required property 'path'"));
/// assert!(msg.ends_with("Received arguments: {\"file\":\"a.rs\"}"));
/// ```
pub fn format_validation_error(tool_name: &str, errors: &[String], received: &Value) -> String {
    let echoed = match received.get("_truncated_raw") {
        Some(Value::String(raw)) => raw.clone(),
        _ => received.to_string(),
    };
    format!(
        "invalid arguments for tool '{tool_name}': {}\nReceived arguments: {}",
        errors.join("; "),
        truncate_echo(&echoed, MAX_ECHOED_ARGS_BYTES)
    )
}

fn truncate_echo(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_string();
    }
    let mut cut = max_bytes;
    while !text.is_char_boundary(cut) {
        cut -= 1;
    }
    format!("{}... ({} more bytes)", &text[..cut], text.len() - cut)
}

fn resolve_ref<'a>(root: &'a Value, ref_str: &str) -> Option<&'a Value> {
    let pointer = ref_str.strip_prefix('#')?;
    if pointer.is_empty() {
        return Some(root);
    }
    root.pointer(pointer)
}

fn validate_node(
    root: &Value,
    schema: &Value,
    instance: &Value,
    path: &str,
    depth: usize,
    errors: &mut Vec<String>,
) {
    if depth > 32 {
        return;
    }

    match schema {
        Value::Bool(true) => return,
        Value::Bool(false) => {
            errors.push(format_path(path, "value is disallowed by schema"));
            return;
        }
        Value::Object(_) => {}
        _ => return,
    }

    let Some(obj) = schema.as_object() else {
        return;
    };

    if let Some(ref_str) = obj.get("$ref").and_then(|v| v.as_str())
        && let Some(target) = resolve_ref(root, ref_str)
    {
        validate_node(root, target, instance, path, depth + 1, errors);
    }

    if let Some(expected_const) = obj.get("const")
        && instance != expected_const
    {
        errors.push(format_path(
            path,
            &format!("expected constant value {expected_const}"),
        ));
    }

    if let Some(enum_vals) = obj.get("enum").and_then(|v| v.as_array())
        && !enum_vals.iter().any(|v| v == instance)
    {
        let choices: Vec<String> = enum_vals.iter().take(12).map(|v| v.to_string()).collect();
        errors.push(format_path(
            path,
            &format!("must be one of [{}]", choices.join(", ")),
        ));
    }

    if let Some(type_val) = obj.get("type") {
        let matches = match type_val {
            Value::String(t) => value_matches_type(instance, t),
            Value::Array(types) => types
                .iter()
                .filter_map(|v| v.as_str())
                .any(|t| value_matches_type(instance, t)),
            _ => true,
        };
        if !matches {
            errors.push(format_path(
                path,
                &format!(
                    "expected type {}, got {}",
                    format_expected_type(type_val),
                    value_type_name(instance)
                ),
            ));
            return;
        }
    }

    if let Some(all_of) = obj.get("allOf").and_then(|v| v.as_array()) {
        for sub in all_of {
            validate_node(root, sub, instance, path, depth + 1, errors);
        }
    }

    if let Some(any_of) = obj.get("anyOf").and_then(|v| v.as_array())
        && !any_of.is_empty()
    {
        let mut matched = false;
        let mut non_null_branch_errors: Vec<Vec<String>> = Vec::new();
        for sub in any_of {
            let is_null_branch = sub.as_object().is_some_and(|m| {
                m.len() == 1 && m.get("type").and_then(|t| t.as_str()) == Some("null")
            });
            let mut sub_errors = Vec::new();
            validate_node(root, sub, instance, path, depth + 1, &mut sub_errors);
            if sub_errors.is_empty() {
                matched = true;
                break;
            }
            if !is_null_branch {
                non_null_branch_errors.push(sub_errors);
            }
        }
        if !matched {
            if !instance.is_null() && non_null_branch_errors.len() == 1 {
                errors.extend(non_null_branch_errors.remove(0));
            } else {
                errors.push(format_path(
                    path,
                    "did not match any allowed schema variant (anyOf)",
                ));
            }
        }
    }

    if let Some(one_of) = obj.get("oneOf").and_then(|v| v.as_array())
        && !one_of.is_empty()
    {
        let mut match_count = 0usize;
        for sub in one_of {
            let mut sub_errors = Vec::new();
            validate_node(root, sub, instance, path, depth + 1, &mut sub_errors);
            if sub_errors.is_empty() {
                match_count += 1;
            }
        }
        if match_count != 1 {
            errors.push(format_path(
                path,
                &format!(
                    "expected to match exactly 1 schema variant (oneOf), matched {match_count}"
                ),
            ));
        }
    }

    if let Some(s) = instance.as_str() {
        let len = s.chars().count();
        if let Some(min_len) = obj.get("minLength").and_then(|v| v.as_u64())
            && (len as u64) < min_len
        {
            errors.push(format_path(
                path,
                &format!("string length {len} is less than minLength {min_len}"),
            ));
        }
        if let Some(max_len) = obj.get("maxLength").and_then(|v| v.as_u64())
            && (len as u64) > max_len
        {
            errors.push(format_path(
                path,
                &format!("string length {len} exceeds maxLength {max_len}"),
            ));
        }
    }

    if let Some(n) = instance.as_f64() {
        if let Some(min) = obj.get("minimum").and_then(|v| v.as_f64())
            && n < min
        {
            errors.push(format_path(
                path,
                &format!("value {n} is less than minimum {min}"),
            ));
        }
        if let Some(max) = obj.get("maximum").and_then(|v| v.as_f64())
            && n > max
        {
            errors.push(format_path(
                path,
                &format!("value {n} exceeds maximum {max}"),
            ));
        }
        if let Some(emin) = obj.get("exclusiveMinimum").and_then(|v| v.as_f64())
            && n <= emin
        {
            errors.push(format_path(
                path,
                &format!("value {n} must be strictly greater than {emin}"),
            ));
        }
        if let Some(emax) = obj.get("exclusiveMaximum").and_then(|v| v.as_f64())
            && n >= emax
        {
            errors.push(format_path(
                path,
                &format!("value {n} must be strictly less than {emax}"),
            ));
        }
    }

    if let Some(arr) = instance.as_array() {
        if let Some(min_items) = obj.get("minItems").and_then(|v| v.as_u64())
            && (arr.len() as u64) < min_items
        {
            errors.push(format_path(
                path,
                &format!(
                    "array length {} is less than minItems {min_items}",
                    arr.len()
                ),
            ));
        }
        if let Some(max_items) = obj.get("maxItems").and_then(|v| v.as_u64())
            && (arr.len() as u64) > max_items
        {
            errors.push(format_path(
                path,
                &format!("array length {} exceeds maxItems {max_items}", arr.len()),
            ));
        }
        if let Some(item_schema) = obj.get("items") {
            for (i, item) in arr.iter().enumerate() {
                let child_path = if path.is_empty() {
                    format!("[{i}]")
                } else {
                    format!("{path}[{i}]")
                };
                validate_node(root, item_schema, item, &child_path, depth + 1, errors);
            }
        }
    }

    if let Some(map) = instance.as_object() {
        if let Some(required) = obj.get("required").and_then(|v| v.as_array()) {
            for req in required.iter().filter_map(|v| v.as_str()) {
                if !map.contains_key(req) {
                    let field_path = join_path(path, req);
                    errors.push(format!("missing required field '{field_path}'"));
                }
            }
        }

        let properties = obj.get("properties").and_then(|v| v.as_object());
        let additional = obj.get("additionalProperties");

        for (k, v) in map {
            let child_path = join_path(path, k);
            if let Some(prop_schema) = properties.and_then(|p| p.get(k)) {
                validate_node(root, prop_schema, v, &child_path, depth + 1, errors);
            } else if let Some(add_schema) = additional {
                match add_schema {
                    Value::Bool(false) => {
                        errors.push(format!("unexpected additional field '{child_path}'"));
                    }
                    Value::Bool(true) => {}
                    other => {
                        validate_node(root, other, v, &child_path, depth + 1, errors);
                    }
                }
            }
        }
    }
}

fn value_matches_type(val: &Value, expected: &str) -> bool {
    match expected {
        "null" => val.is_null(),
        "boolean" => val.is_boolean(),
        "string" => val.is_string(),
        "array" => val.is_array(),
        "object" => val.is_object(),
        "number" => val.is_number(),
        "integer" => {
            if val.is_i64() || val.is_u64() {
                true
            } else if let Some(f) = val.as_f64() {
                f.is_finite() && f.fract() == 0.0
            } else {
                false
            }
        }
        _ => true,
    }
}

fn value_type_name(val: &Value) -> &'static str {
    match val {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(n) if n.is_i64() || n.is_u64() => "integer",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

fn format_expected_type(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Array(arr) => arr
            .iter()
            .filter_map(|x| x.as_str())
            .collect::<Vec<_>>()
            .join(" | "),
        other => other.to_string(),
    }
}

fn join_path(base: &str, key: &str) -> String {
    if base.is_empty() {
        key.to_string()
    } else {
        format!("{base}.{key}")
    }
}

fn format_path(path: &str, msg: &str) -> String {
    if path.is_empty() {
        msg.to_string()
    } else {
        format!("field '{path}': {msg}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use schemars::JsonSchema;
    use serde::Deserialize;
    use serde_json::json;

    #[derive(Deserialize, JsonSchema)]
    #[allow(dead_code)]
    struct Inner {
        count: u32,
    }

    #[derive(Deserialize, JsonSchema)]
    #[allow(dead_code)]
    struct SampleArgs {
        path: String,
        #[serde(default)]
        nested: Option<Inner>,
    }

    #[test]
    fn validates_schemars_refs_and_required_fields() {
        let schema = serde_json::to_value(schemars::schema_for!(SampleArgs)).unwrap();

        assert!(validate_json_schema(&schema, &json!({ "path": "foo.rs" })).is_ok());
        assert!(
            validate_json_schema(
                &schema,
                &json!({ "path": "foo.rs", "nested": { "count": 3 } })
            )
            .is_ok()
        );

        let missing = validate_json_schema(&schema, &json!({})).unwrap_err();
        assert!(missing.iter().any(|e| e.contains("path")));

        let bad_nested = validate_json_schema(
            &schema,
            &json!({ "path": "a", "nested": { "count": "nope" } }),
        )
        .unwrap_err();
        assert!(bad_nested.iter().any(|e| e.contains("nested.count")));
    }

    #[test]
    fn validation_error_echoes_received_arguments_truncated() {
        let msg = format_validation_error(
            "t",
            &["a: expected string".into(), "b: missing".into()],
            &json!({"a": 1}),
        );
        assert_eq!(
            msg,
            "invalid arguments for tool 't': a: expected string; b: missing\nReceived arguments: {\"a\":1}"
        );

        let big = json!({"body": "é".repeat(2_000)});
        let msg = format_validation_error("t", &["x".into()], &big);
        let echoed = msg.split("Received arguments: ").nth(1).unwrap();
        assert!(echoed.len() < 1_100, "{}", echoed.len());
        assert!(echoed.ends_with("more bytes)"));

        let raw =
            format_validation_error("t", &["x".into()], &json!({"_truncated_raw": "{\"a\":"}));
        assert!(raw.ends_with("Received arguments: {\"a\":"));
    }

    #[test]
    fn rejects_truncated_raw_arguments() {
        let schema = json!({ "type": "object" });
        let err =
            validate_json_schema(&schema, &json!({ "_truncated_raw": "{\"a\":" })).unwrap_err();
        assert!(err[0].contains("truncated"));
    }
}
