use crate::rules::{
    PermissionRule, RuleScope, RuleSubject, RuleVerdict, ScopedRule, evaluate_rules,
    outside_root_asks, restricts,
};
use crate::shell::{ShellClass, ShellPolicy, check_shell};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::borrow::Cow;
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

/// What a restart does with a call of a tool that was interrupted before its result was stored.
///
/// A crash or a restart can stop a turn after a call started and before its result was
/// stored, so nobody knows whether the call took effect. Only the tool's author can say
/// whether running it again is safe, so a tool that declares nothing stays
/// [`Manual`](Self::Manual) whatever else it declares, read-only included.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Recovery {
    /// The turn ends with `RecoveryRequired`, so the host or a person decides. The default.
    #[default]
    Manual,
    /// The call runs again with the same call ID, after the usual permission checks. Declare it
    /// only for a tool whose repeated calls have no further effect, such as one that dedupes on
    /// the call ID; MCP calls this `idempotentHint`.
    Rerun,
    /// The model gets an error result saying the call was interrupted and may have taken
    /// effect, and the turn goes on. For unattended runs where the model can check the outcome
    /// itself.
    Report,
}

impl Recovery {
    /// Returns the stricter of two declarations: `Manual` over `Report` over `Rerun`.
    pub fn stricter(self, other: Self) -> Self {
        fn rank(r: Recovery) -> u8 {
            match r {
                Recovery::Rerun => 0,
                Recovery::Report => 1,
                Recovery::Manual => 2,
            }
        }
        if rank(other) > rank(self) {
            other
        } else {
            self
        }
    }

    pub fn is_manual(&self) -> bool {
        *self == Self::Manual
    }
}

/// When a tool's calls need approval before they run.
///
/// Who approves depends on the permission mode: the judge in `auto`, a person in `ask`, and
/// nobody in `allow_all`. What the conversation read earlier never changes it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Permission {
    /// Every call runs without review.
    #[serde(alias = "never")]
    Allow,
    /// A mutating call is reviewed and a read-only call runs. The default.
    #[default]
    #[serde(alias = "on_request")]
    AskIfMutating,
    /// An existing approval or matching session grant runs the call. Otherwise every call
    /// asks a person, in every mode but `allow_all`.
    #[serde(alias = "always")]
    Ask,
}

/// A notebook document that a tool saves its result to, named in one of its arguments, and the
/// tool whose permission rules bind that path.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedDocument {
    /// The argument holding the path. A call without it saves nothing.
    pub arg: String,
    /// The tool that writes notebook documents, whose rules on its `path` apply.
    pub write_tool: String,
}

impl SavedDocument {
    /// Returns the path a call saves to, as `%/research/auth.md` however the call spelled it,
    /// or `None` when it saves nothing.
    pub fn path(&self, args: &Value) -> Option<String> {
        let raw = args.get(&self.arg)?.as_str()?.trim();
        let relative = raw
            .strip_prefix("%/")
            .or_else(|| raw.strip_prefix('/'))
            .unwrap_or(raw);
        let parts: Vec<&str> = relative
            .split('/')
            .filter(|part| !part.is_empty() && *part != ".")
            .collect();
        (!raw.is_empty()).then(|| format!("%/{}", parts.join("/")))
    }

    /// Returns the path a call saves to and what `rules` say about writing it, or `None` when
    /// the call saves nothing. `subject` is what the write tool's patterns match.
    pub fn rule_verdict(
        &self,
        rules: &[ScopedRule],
        args: &Value,
        subject: Option<&RuleSubject>,
        home: Option<&str>,
    ) -> Option<(String, RuleVerdict)> {
        let path = self.path(args)?;
        let write = serde_json::json!({ "path": path });
        let verdict = evaluate_rules(rules, &self.write_tool, &write, subject, home);
        Some((path, verdict))
    }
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
    /// What a restart does with an interrupted call of each tool that declares more than
    /// [`Recovery::Manual`].
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub recovery: BTreeMap<String, Recovery>,
    /// The tools that can save their result to a notebook document.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub saves: BTreeMap<String, SavedDocument>,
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

    pub fn recovery(&self, tool_name: &str) -> Recovery {
        self.recovery.get(tool_name).copied().unwrap_or_default()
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

    fn saved_verdict(&self, tool_name: &str, args: &Value) -> Option<(String, RuleVerdict)> {
        let saved = self.saves.get(tool_name)?;
        saved.rule_verdict(
            &self.rules,
            args,
            self.subjects.get(&saved.write_tool),
            self.home.as_deref(),
        )
    }

    /// Classifies a call of a shell tool whose rule subject carries a [`ShellPolicy`], or
    /// returns `None` for any other call.
    pub fn shell_class(&self, tool_name: &str, args: &Value) -> Option<(ShellClass, ShellPolicy)> {
        let (class, _, policy) = self.shell_check(tool_name, args)?;
        Some((class, policy.clone()))
    }

    fn shell_check(
        &self,
        tool_name: &str,
        args: &Value,
    ) -> Option<(ShellClass, bool, &ShellPolicy)> {
        let Some(RuleSubject::Command {
            arg,
            shell: Some(policy),
        }) = self.subjects.get(tool_name)
        else {
            return None;
        };
        let command = args.get(arg).and_then(Value::as_str).unwrap_or("");
        let (class, complete) = check_shell(command, policy, self.home.as_deref());
        Some((class, complete, policy))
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
    /// A rule on writing the notebook asks about the document the call saves to.
    AskSave(String),
    Deny(PermissionRule),
    /// A rule on writing the notebook denies the document the call saves to.
    DenySave {
        path: String,
        rule: PermissionRule,
    },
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

const BASE64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

fn base64_unpadded(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let n = chunk
            .iter()
            .enumerate()
            .fold(0u32, |n, (i, b)| n | u32::from(*b) << (16 - 8 * i));
        for i in 0..=chunk.len() {
            out.push(BASE64[(n >> (18 - 6 * i) & 63) as usize] as char);
        }
    }
    out
}

fn encoded_forms(value: &str) -> Vec<String> {
    let mut forms = vec![
        value.to_string(),
        percent_encoded(value, false),
        percent_encoded(value, true),
    ];
    let bytes = value.as_bytes();
    let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    forms.push(hex.to_ascii_uppercase());
    forms.push(hex);
    for offset in 0..3usize {
        let mut shifted = vec![0u8; offset];
        shifted.extend_from_slice(bytes);
        let encoded = base64_unpadded(&shifted);
        let start = (offset * 8).div_ceil(6);
        let end = (shifted.len() * 8) / 6;
        if end > start {
            let core = &encoded[start..end];
            forms.push(core.to_string());
            forms.push(core.replace('+', "-").replace('/', "_"));
        }
    }
    forms.sort();
    forms.dedup();
    forms
}

fn strings<'a>(value: &'a Value, out: &mut Vec<Cow<'a, str>>) {
    match value {
        Value::String(text) => out.push(Cow::Borrowed(text)),
        Value::Number(number) => {
            out.push(Cow::Owned(number.to_string()));
            if number.is_f64()
                && let Some(float) = number.as_f64()
            {
                out.push(Cow::Owned(format!("{float}")));
            }
        }
        Value::Array(items) => items.iter().for_each(|item| strings(item, out)),
        Value::Object(map) => map.iter().for_each(|(key, item)| {
            out.push(Cow::Borrowed(key));
            strings(item, out);
        }),
        _ => {}
    }
}

/// Returns where a secret value that `args` carries was read, if any: the value itself,
/// percent-encoded with upper- or lower-case hex digits, as hex in either case, or in
/// standard or URL-safe base64 at any byte alignment, with or without padding, anywhere in
/// a string argument, an object key or the decimal text of a number, written out in full
/// without an exponent.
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
            let forms = encoded_forms(value);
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

    /// Returns the error result of a call that a rule on writing the notebook denies because of
    /// the document it saves to.
    pub fn save_denial_message(path: &str, rule: &PermissionRule) -> String {
        format!(
            "Not run: the permission rule {rule} denies saving to {path}. Save to another path, or don't save the result."
        )
    }
}

pub fn decide(
    settings: &PermissionSettings,
    tool_name: &str,
    args: &Value,
    mutating: bool,
    approved: bool,
) -> Decision {
    let verdict = settings.rule_verdict(tool_name, args);
    if let RuleVerdict::Deny(rule) = verdict {
        return Decision::Deny(rule);
    }
    let save_asks = match settings.saved_verdict(tool_name, args) {
        Some((path, RuleVerdict::Deny(rule))) => return Decision::DenySave { path, rule },
        Some((path, RuleVerdict::Ask)) => Some(path),
        _ => None,
    };
    let shell = settings.shell_check(tool_name, args);
    let mut read_asks = false;
    if let Some((class, complete, policy)) = &shell
        && let Some(read_tool) = &policy.read_tool
    {
        read_asks = !complete && restricts(&settings.rules, read_tool);
        for path in &class.reads {
            match evaluate_rules(
                &settings.rules,
                read_tool,
                &serde_json::json!({ "path": path }),
                settings.subjects.get(read_tool),
                settings.home.as_deref(),
            ) {
                RuleVerdict::Deny(rule) => return Decision::Deny(rule),
                RuleVerdict::Ask => read_asks = true,
                RuleVerdict::Allow | RuleVerdict::None => {}
            }
        }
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
            _ if read_asks && !approved => Decision::Ask,
            RuleVerdict::Ask if !approved => Decision::Ask,
            RuleVerdict::None
                if !approved
                    && settings.tool(tool_name) == Permission::Ask
                    && !settings.session_grants.contains(tool_name) =>
            {
                Decision::Ask
            }
            _ => Decision::Run,
        };
    }
    if approved {
        return Decision::RunApproved;
    }
    if let Some(path) = save_asks {
        return Decision::AskSave(path);
    }
    if read_asks {
        return Decision::Ask;
    }
    let floored = shell
        .as_ref()
        .is_some_and(|(class, ..)| class.floor.is_some());
    if floored
        && settings.effective_mode() != PermissionMode::AllowAll
        && !settings.developer_allows(tool_name, args)
    {
        return Decision::Ask;
    }
    match verdict {
        RuleVerdict::Allow => return Decision::RunApproved,
        RuleVerdict::Ask => return Decision::Ask,
        RuleVerdict::None | RuleVerdict::Deny(_) => {}
    }
    let policy = settings.tool(tool_name);
    if policy != Permission::Ask && shell.as_ref().is_some_and(|(class, ..)| class.safe) {
        return Decision::Run;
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
    let needs_approval = match policy {
        Permission::Allow => false,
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
    pub user_requests: Vec<String>,
    /// What the parent agent asked this subagent to do, written by that agent, not the user.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub parent_requests: Vec<String>,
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
    Parent,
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
    /// Whether the parent agent that runs this instance as a subagent sent the message, as a
    /// brief or a resume.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub delegated: bool,
    /// Whether the host started the root turn a delegated message serves, so a person can be
    /// asked to approve the subagent's calls.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub attended: bool,
    /// The client that sent the message, such as an attached terminal, when it named itself.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub by: Option<String>,
    /// The end user the sending connection acted for, as the request asserted it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub principal: Option<String>,
    /// Whether a client connection sent it, rather than the host.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub client: bool,
}
