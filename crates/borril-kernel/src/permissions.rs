use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PermissionMode {
    AcceptAll,
    #[default]
    Auto,
    Ask,
}

impl PermissionMode {
    fn strictness(self) -> u8 {
        match self {
            Self::AcceptAll => 0,
            Self::Auto => 1,
            Self::Ask => 2,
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
pub enum ApprovalPolicy {
    #[default]
    Never,
    OnRequest,
    Always,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PermissionSettings {
    pub mode: PermissionMode,
    pub approvals: BTreeMap<String, ApprovalPolicy>,
    pub session_grants: BTreeSet<String>,
    pub judge_available: bool,
}

impl PermissionSettings {
    pub fn effective_mode(&self) -> PermissionMode {
        match self.mode {
            PermissionMode::Auto if !self.judge_available => PermissionMode::Ask,
            mode => mode,
        }
    }

    pub fn approval(&self, tool_name: &str) -> ApprovalPolicy {
        self.approvals.get(tool_name).copied().unwrap_or_default()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Permission {
    Run,
    RunApproved,
    Judge,
    Ask,
}

pub fn decide(
    settings: &PermissionSettings,
    tool_name: &str,
    mutating: bool,
    tainted: bool,
    approved: bool,
) -> Permission {
    if approved {
        return Permission::RunApproved;
    }
    let policy = settings.approval(tool_name);
    let needs_approval = match policy {
        ApprovalPolicy::Never => mutating && tainted,
        ApprovalPolicy::OnRequest => mutating,
        ApprovalPolicy::Always => true,
    };
    if !needs_approval {
        return Permission::Run;
    }
    if settings.session_grants.contains(tool_name) {
        return Permission::RunApproved;
    }
    match settings.effective_mode() {
        PermissionMode::AcceptAll => Permission::RunApproved,
        _ if policy == ApprovalPolicy::Always => Permission::Ask,
        PermissionMode::Auto => Permission::Judge,
        PermissionMode::Ask => Permission::Ask,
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
}
