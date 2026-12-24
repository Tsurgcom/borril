use crate::types::{TemplateSpec, ToolSpec};
use serde_json::{Map, Value};
use std::borrow::Cow;

pub const CALL_TOOL_NAME: &str = "call_tool";
pub const SEARCH_TOOLS_NAME: &str = "search_tools";
/// Name of the built-in tool that reads a stored tool result back.
pub const READ_ARTIFACT_TOOL: &str = "read_artifact";

#[derive(Clone, Debug, PartialEq)]
pub struct ResolvedToolCall<'a> {
    pub name: &'a str,
    pub args: Cow<'a, Value>,
    pub spec: Option<&'a ToolSpec>,
}

impl ResolvedToolCall<'_> {
    pub fn into_owned(self) -> (String, Value) {
        (self.name.to_string(), self.args.into_owned())
    }
}

impl TemplateSpec {
    /// Whether the agent can read back a tool result that compaction took out of its context.
    pub fn reads_artifacts(&self) -> bool {
        self.tool(READ_ARTIFACT_TOOL).is_some()
    }

    pub fn has_tool_bridge(&self) -> bool {
        self.tools.iter().any(|t| t.deferred)
    }

    pub fn is_bridge_call(&self, tool_name: &str) -> bool {
        tool_name == CALL_TOOL_NAME && self.has_tool_bridge()
    }

    pub fn resolve_tool_call<'a>(
        &'a self,
        tool_name: &'a str,
        args: &'a Value,
    ) -> Result<ResolvedToolCall<'a>, String> {
        if !self.is_bridge_call(tool_name) {
            return Ok(ResolvedToolCall {
                name: tool_name,
                args: Cow::Borrowed(args),
                spec: self.tool(tool_name),
            });
        }

        let Some(target) = args.get("name").and_then(Value::as_str).map(str::trim) else {
            return Err(format!(
                "{CALL_TOOL_NAME} needs 'name', the deferred tool to run, and 'arguments', an object with that tool's parameters. Use {SEARCH_TOOLS_NAME} to find deferred tools."
            ));
        };
        let Some(spec) = self.tools.iter().find(|t| t.name == target) else {
            let deferred = self
                .tools
                .iter()
                .filter(|t| t.deferred)
                .map(|t| t.name.as_str());
            let hint = closest_name(target, deferred)
                .map(|n| format!(" Did you mean '{n}'?"))
                .unwrap_or_default();
            return Err(format!(
                "Tool '{target}' does not exist.{hint} Use {SEARCH_TOOLS_NAME} to find deferred tools and their parameters."
            ));
        };
        if !spec.deferred {
            return Err(format!(
                "Tool '{target}' is not deferred. Call '{target}' directly instead of through {CALL_TOOL_NAME}."
            ));
        }

        let inner = match args.get("arguments") {
            None | Some(Value::Null) => Cow::Owned(Value::Object(Map::new())),
            Some(v @ Value::Object(_)) => Cow::Borrowed(v),
            Some(Value::String(s)) => match serde_json::from_str::<Value>(s) {
                Ok(v @ Value::Object(_)) => Cow::Owned(v),
                _ => return Err(bad_arguments(target)),
            },
            Some(_) => return Err(bad_arguments(target)),
        };

        Ok(ResolvedToolCall {
            name: spec.name.as_str(),
            args: inner,
            spec: Some(spec),
        })
    }
}

fn bad_arguments(target: &str) -> String {
    format!(
        "{CALL_TOOL_NAME} 'arguments' must be a JSON object holding the parameters of '{target}'."
    )
}

pub fn closest_name<'a>(
    target: &str,
    candidates: impl IntoIterator<Item = &'a str>,
) -> Option<&'a str> {
    let needle = target.to_ascii_lowercase();
    let max_distance = (needle.chars().count() / 3).max(2);
    candidates
        .into_iter()
        .filter(|c| !c.is_empty() && *c != target)
        .map(|c| (edit_distance(&needle, &c.to_ascii_lowercase()), c))
        .filter(|(d, _)| *d <= max_distance)
        .min_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(b.1)))
        .map(|(_, c)| c)
}

pub fn edit_distance(a: &str, b: &str) -> usize {
    let b_chars: Vec<char> = b.chars().collect();
    let mut prev: Vec<usize> = (0..=b_chars.len()).collect();
    let mut curr = vec![0; b_chars.len() + 1];
    for (i, ca) in a.chars().enumerate() {
        curr[0] = i + 1;
        for (j, cb) in b_chars.iter().enumerate() {
            let cost = usize::from(ca != *cb);
            curr[j + 1] = (prev[j + 1] + 1).min(curr[j] + 1).min(prev[j] + cost);
        }
        std::mem::swap(&mut prev, &mut curr);
    }
    prev[b_chars.len()]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{
        BudgetPolicy, ConcurrencyClass, CoreProfileSchema, ModelPolicy, ModelRef, TrustLevel,
    };
    use serde_json::json;

    fn spec(name: &str, deferred: bool) -> ToolSpec {
        ToolSpec {
            name: name.into(),
            description: format!("{name} tool"),
            params_schema: json!({"type": "object"}),
            concurrency: ConcurrencyClass::Exclusive,
            trust: TrustLevel::UntrustedExternal,
            deferred,
        }
    }

    fn template(tools: Vec<ToolSpec>) -> TemplateSpec {
        TemplateSpec {
            id: "t".into(),
            version: "1".into(),
            persona: String::new(),
            prompt: Default::default(),
            model_policy: ModelPolicy {
                primary: ModelRef {
                    provider: "p".into(),
                    model: "m".into(),
                    reasoning_effort: None,
                },
                utility: None,
                fallback: None,
                switchable: Vec::new(),
            },
            pinned_skills: Vec::new(),
            available_skills: Vec::new(),
            tools,
            allowed_subagents: Vec::new(),
            max_subagent_depth: crate::Limit::At(1),
            ports: Vec::new(),
            core_profile_schema: CoreProfileSchema::default(),
            budget_policy: BudgetPolicy::default(),
            auto_recall_vault: false,
            auto_recall_limit: 0,
            background_review: false,
            time: crate::time::TimeSettings::default(),
        }
    }

    #[test]
    fn direct_calls_resolve_to_their_own_spec() {
        let t = template(vec![spec("read_file", false), spec("send_email", true)]);
        let args = json!({"path": "a"});
        let r = t.resolve_tool_call("read_file", &args).unwrap();
        assert_eq!(r.name, "read_file");
        assert_eq!(r.args.as_ref(), &args);
        assert_eq!(r.spec.map(|s| s.name.as_str()), Some("read_file"));
    }

    #[test]
    fn bridge_call_unwraps_to_the_deferred_tool() {
        let t = template(vec![spec("read_file", false), spec("send_email", true)]);
        let args = json!({"name": "send_email", "arguments": {"to": "a@b"}});
        let r = t.resolve_tool_call(CALL_TOOL_NAME, &args).unwrap();
        assert_eq!(r.name, "send_email");
        assert_eq!(r.args.as_ref(), &json!({"to": "a@b"}));
        assert!(r.spec.unwrap().deferred);
    }

    #[test]
    fn bridge_call_accepts_stringified_or_missing_arguments() {
        let t = template(vec![spec("send_email", true)]);
        let stringified = json!({"name": "send_email", "arguments": "{\"to\":\"x\"}"});
        assert_eq!(
            t.resolve_tool_call(CALL_TOOL_NAME, &stringified)
                .unwrap()
                .args
                .as_ref(),
            &json!({"to": "x"})
        );
        let missing = json!({"name": "send_email"});
        assert_eq!(
            t.resolve_tool_call(CALL_TOOL_NAME, &missing)
                .unwrap()
                .args
                .as_ref(),
            &json!({})
        );
    }

    #[test]
    fn bridge_call_rejects_bad_targets_with_actionable_errors() {
        let t = template(vec![spec("read_file", false), spec("send_email", true)]);
        let unknown = t
            .resolve_tool_call(CALL_TOOL_NAME, &json!({"name": "send_emial"}))
            .unwrap_err();
        assert!(
            unknown.contains("Tool 'send_emial' does not exist."),
            "{unknown}"
        );
        assert!(unknown.contains("Did you mean 'send_email'?"), "{unknown}");
        let direct = t
            .resolve_tool_call(CALL_TOOL_NAME, &json!({"name": "read_file"}))
            .unwrap_err();
        assert!(direct.contains("not deferred"), "{direct}");
        let missing = t.resolve_tool_call(CALL_TOOL_NAME, &json!({})).unwrap_err();
        assert!(missing.contains("needs 'name'"), "{missing}");
        let bad = t
            .resolve_tool_call(
                CALL_TOOL_NAME,
                &json!({"name": "send_email", "arguments": [1]}),
            )
            .unwrap_err();
        assert!(bad.contains("must be a JSON object"), "{bad}");
    }

    #[test]
    fn call_tool_is_an_ordinary_tool_without_deferred_tools() {
        let t = template(vec![spec(CALL_TOOL_NAME, false)]);
        let args = json!({"name": "x"});
        let r = t.resolve_tool_call(CALL_TOOL_NAME, &args).unwrap();
        assert_eq!(r.name, CALL_TOOL_NAME);
        assert_eq!(r.args.as_ref(), &args);
    }

    #[test]
    fn closest_name_suggests_only_near_matches() {
        let names = ["read_file", "write_file", "search_web"];
        assert_eq!(closest_name("read_flie", names), Some("read_file"));
        assert_eq!(closest_name("Read_File", names), Some("read_file"));
        assert_eq!(closest_name("deploy_cluster", names), None);
        assert_eq!(edit_distance("kitten", "sitting"), 3);
    }
}
