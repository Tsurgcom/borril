use crate::rules::{
    PermissionRule, RuleScope, RuleSubject, RuleVerdict, ScopedRule, evaluate_rules,
    outside_root_asks,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PermissionMode {
    AllowAll,
    #[default]
    Auto,
    Ask,
    Plan,
}

impl PermissionMode {
    fn strictness(self) -> u8 {
        match self {
            Self::AllowAll => 0,
            Self::Auto => 1,
            Self::Ask => 2,
            Self::Plan => 3,
        }
    }

    pub fn stricter(self, other: Self) -> Self {
        if other.strictness() > self.strictness() {
            other
        } else {
            self
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Permission {
    #[default]
    #[serde(alias = "never")]
    Allow,
    #[serde(alias = "on_request")]
    AskIfMutating,
    #[serde(alias = "always")]
    Ask,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PermissionSettings {
    pub mode: PermissionMode,
    pub tools: BTreeMap<String, Permission>,
    pub session_grants: BTreeSet<String>,
    pub judge_available: bool,
    pub review_calls: bool,
    #[serde(default)]
    pub rules: Vec<ScopedRule>,
    #[serde(default)]
    pub subjects: BTreeMap<String, RuleSubject>,
    #[serde(default)]
    pub home: Option<String>,
    #[serde(default)]
    pub plan_safe: BTreeSet<String>,
    #[serde(default)]
    pub egress: BTreeSet<String>,
    /// Values the conversation read from secret files, each with where it was read. Kept
    /// in memory only, never stored.
    #[serde(skip)]
    pub secrets: BTreeMap<String, String>,
}

impl PermissionSettings {
    pub fn effective_mode(&self) -> PermissionMode {
        match self.mode {
            PermissionMode::Auto if !self.judge_available => PermissionMode::Ask,
            mode => mode,
        }
    }

    pub fn tool(&self, tool_name: &str) -> Permission {
        self.tools.get(tool_name).copied().unwrap_or_default()
    }

    pub fn rule_verdict(&self, tool_name: &str, args: &Value) -> RuleVerdict {
        evaluate_rules(
            &self.rules,
            tool_name,
            args,
            self.subjects.get(tool_name),
            self.home.as_deref(),
        )
    }

    fn developer_allows(&self, tool_name: &str, args: &Value) -> bool {
        let developer: Vec<ScopedRule> = self
            .rules
            .iter()
            .filter(|r| r.scope == RuleScope::Developer)
            .cloned()
            .collect();
        evaluate_rules(
            &developer,
            tool_name,
            args,
            self.subjects.get(tool_name),
            self.home.as_deref(),
        ) == RuleVerdict::Allow
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Decision {
    Run,
    RunApproved,
    Judge,
    Ask,
    AskSecret(String),
    Deny(PermissionRule),
    PlanRefused,
}

/// Shortest secret value a call is checked for; shorter ones match too much ordinary text.
pub const MIN_SECRET_CHARS: usize = 8;

fn percent_encoded(value: &str, lower: bool) -> String {
    let mut out = String::with_capacity(value.len() * 3);
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || b"-._~".contains(&byte) {
            out.push(byte as char);
        } else if lower {
            out.push_str(&format!("%{byte:02x}"));
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

fn strings<'a>(value: &'a Value, out: &mut Vec<&'a str>) {
    match value {
        Value::String(text) => out.push(text),
        Value::Array(items) => items.iter().for_each(|item| strings(item, out)),
        Value::Object(map) => map.values().for_each(|item| strings(item, out)),
        _ => {}
    }
}

/// Returns where a secret value that `args` carries was read, if any: the value itself,
/// or percent-encoded with upper- or lower-case hex digits, anywhere in a string argument.
pub fn carried_secret<'a>(secrets: &'a BTreeMap<String, String>, args: &Value) -> Option<&'a str> {
    if secrets.is_empty() {
        return None;
    }
    let mut texts = Vec::new();
    strings(args, &mut texts);
    secrets
        .iter()
        .filter(|(value, _)| value.chars().count() >= MIN_SECRET_CHARS)
        .find(|(value, _)| {
            let forms = [
                value.to_string(),
                percent_encoded(value, false),
                percent_encoded(value, true),
            ];
            texts
                .iter()
                .any(|text| forms.iter().any(|form| text.contains(form.as_str())))
        })
        .map(|(_, source)| source.as_str())
}

/// The error result of a call plan mode refuses because it could change something.
pub const PLAN_MODE_REFUSAL: &str = "Not run: plan mode is on, and this call could change files or other state. Describe the change in your plan instead.";

impl Decision {
    pub fn denial_message(rule: &PermissionRule) -> String {
        format!("Not run: the permission rule {rule} denies this call.")
    }
}

pub fn decide(
    settings: &PermissionSettings,
    tool_name: &str,
    args: &Value,
    mutating: bool,
    tainted: bool,
    approved: bool,
) -> Decision {
    let verdict = settings.rule_verdict(tool_name, args);
    if let RuleVerdict::Deny(rule) = verdict {
        return Decision::Deny(rule);
    }
    if !approved
        && settings.egress.contains(tool_name)
        && let Some(source) = carried_secret(&settings.secrets, args)
    {
        return Decision::AskSecret(source.to_string());
    }
    if settings.effective_mode() == PermissionMode::Plan && mutating {
        if !settings.plan_safe.contains(tool_name) {
            return Decision::PlanRefused;
        }
        return match verdict {
            RuleVerdict::Ask if !approved => Decision::Ask,
            _ => Decision::Run,
        };
    }
    if approved {
        return Decision::RunApproved;
    }
    match verdict {
        RuleVerdict::Allow if !tainted || settings.developer_allows(tool_name, args) => {
            return Decision::RunApproved;
        }
        RuleVerdict::Ask => return Decision::Ask,
        RuleVerdict::Allow | RuleVerdict::None | RuleVerdict::Deny(_) => {}
    }
    if outside_root_asks(
        settings.subjects.get(tool_name),
        args,
        settings.home.as_deref(),
    ) {
        return match settings.effective_mode() {
            PermissionMode::AllowAll => Decision::RunApproved,
            _ => Decision::Ask,
        };
    }
    let policy = settings.tool(tool_name);
    let needs_approval = match policy {
        Permission::Allow => mutating && tainted,
        Permission::AskIfMutating => mutating,
        Permission::Ask => true,
    };
    if !needs_approval {
        return Decision::Run;
    }
    if settings.session_grants.contains(tool_name) {
        return Decision::RunApproved;
    }
    match settings.effective_mode() {
        PermissionMode::AllowAll => Decision::RunApproved,
        _ if policy == Permission::Ask => Decision::Ask,
        PermissionMode::Auto => Decision::Judge,
        PermissionMode::Ask | PermissionMode::Plan => Decision::Ask,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JudgeVerdict {
    Approve,
    Deny,
    Escalate,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct JudgeDecision {
    pub verdict: JudgeVerdict,
    pub reason: String,
    pub host_attached: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct JudgeRequest {
    pub interaction_id: String,
    pub turn_id: String,
    pub call_id: String,
    pub tool_name: String,
    pub tool_description: String,
    pub args: Value,
    pub mutating: bool,
    pub tainted: bool,
    pub taint_sources: Vec<String>,
    pub user_requests: Vec<String>,
    #[serde(default)]
    pub attended: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InputOrigin {
    #[default]
    Host,
    Wake,
    Instance,
}

impl InputOrigin {
    pub fn is_host(&self) -> bool {
        *self == Self::Host
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Provenance {
    pub wake: bool,
    pub tainted: bool,
    /// The client that sent the message, such as an attached terminal, when it named itself.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub by: Option<String>,
}
