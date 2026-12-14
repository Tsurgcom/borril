use crate::runtime::{GlobalTools, TemplateEntry};
use crate::typed_tool::ApprovalPolicy;
use borril_kernel::{ConcurrencyClass, TemplateSpec, ToolSpec, TrustLevel};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PinnedTool {
    pub(crate) approval: ApprovalPolicy,
    pub(crate) speculative_safe: bool,
}

pub(crate) type PinnedTools = Arc<HashMap<String, PinnedTool>>;

pub(crate) fn pin_tools(entry: &TemplateEntry, globals: &GlobalTools) -> PinnedTools {
    let mut pinned = HashMap::new();
    for spec in &entry.spec.tools {
        let meta =
            if let Some(&(approval, speculative_safe)) = entry.plugin_tool_meta.get(&spec.name) {
                PinnedTool {
                    approval,
                    speculative_safe,
                }
            } else if let Some(m) = globals.meta.get(&spec.name) {
                PinnedTool {
                    approval: m.approval,
                    speculative_safe: m.speculative_safe,
                }
            } else {
                continue;
            };
        pinned.insert(spec.name.clone(), meta);
    }
    Arc::new(pinned)
}

pub(crate) struct ToolPolicies {
    pub(crate) template: Arc<TemplateSpec>,
    pub(crate) approvals: HashMap<String, ApprovalPolicy>,
    pub(crate) speculative_safe: HashSet<String>,
    pub(crate) schema_conflicts: HashMap<String, String>,
    pub(crate) identities: HashMap<String, String>,
}

impl ToolPolicies {
    pub(crate) fn approval(&self, tool_name: &str) -> ApprovalPolicy {
        self.approvals
            .get(tool_name)
            .copied()
            .unwrap_or(ApprovalPolicy::Never)
    }

    pub(crate) fn concurrency(&self, tool_name: &str) -> Option<&ConcurrencyClass> {
        self.template.tool(tool_name).map(|t| &t.concurrency)
    }

    pub(crate) fn granted(&self, grants: &HashMap<String, String>) -> HashSet<String> {
        grants
            .iter()
            .filter(|(name, identity)| self.identities.get(*name) == Some(*identity))
            .map(|(name, _)| name.clone())
            .collect()
    }
}

pub(crate) fn stricter_approval(a: ApprovalPolicy, b: ApprovalPolicy) -> ApprovalPolicy {
    fn rank(p: ApprovalPolicy) -> u8 {
        match p {
            ApprovalPolicy::Never => 0,
            ApprovalPolicy::OnRequest => 1,
            ApprovalPolicy::Always => 2,
        }
    }
    if rank(b) > rank(a) { b } else { a }
}

pub(crate) fn stricter_trust(a: TrustLevel, b: TrustLevel) -> TrustLevel {
    if a == TrustLevel::UntrustedExternal || b == TrustLevel::UntrustedExternal {
        TrustLevel::UntrustedExternal
    } else {
        TrustLevel::Trusted
    }
}

pub(crate) fn stricter_concurrency(a: &ConcurrencyClass, b: &ConcurrencyClass) -> ConcurrencyClass {
    use ConcurrencyClass::{Exclusive, ReadOnlyParallel, ResourceKeyed};
    match (a, b) {
        (Exclusive, _) | (_, Exclusive) => Exclusive,
        (ResourceKeyed(x), ResourceKeyed(y)) if x == y => ResourceKeyed(x.clone()),
        (ResourceKeyed(_), ResourceKeyed(_)) => Exclusive,
        (ResourceKeyed(k), ReadOnlyParallel) | (ReadOnlyParallel, ResourceKeyed(k)) => {
            ResourceKeyed(k.clone())
        }
        (ReadOnlyParallel, ReadOnlyParallel) => ReadOnlyParallel,
    }
}

fn tighten(spec: &mut ToolSpec, other: &ToolSpec) {
    spec.trust = stricter_trust(spec.trust, other.trust);
    spec.concurrency = stricter_concurrency(&spec.concurrency, &other.concurrency);
}

fn identity(spec: &ToolSpec, approval: ApprovalPolicy) -> String {
    let bytes = serde_json::to_vec(&(spec, approval)).unwrap_or_default();
    Sha256::digest(&bytes)
        .iter()
        .take(16)
        .map(|b| format!("{b:02x}"))
        .collect()
}

pub(crate) fn tool_policies(
    base: &Arc<TemplateSpec>,
    pinned: &HashMap<String, PinnedTool>,
    globals: &GlobalTools,
    current: Option<&TemplateEntry>,
) -> ToolPolicies {
    let mut tools = Vec::with_capacity(base.tools.len());
    let mut changed = false;
    let mut approvals = HashMap::new();
    let mut speculative_safe = HashSet::new();
    let mut schema_conflicts = HashMap::new();
    let mut identities = HashMap::new();
    for spec in &base.tools {
        let mut effective = spec.clone();
        let (mut approval, mut safe) = pinned
            .get(&spec.name)
            .map(|p| (p.approval, p.speculative_safe))
            .unwrap_or((ApprovalPolicy::Never, false));
        if let Some(global) = globals.meta.get(&spec.name) {
            approval = stricter_approval(approval, global.approval);
            safe &= global.speculative_safe;
            if let Some(registered) = &global.spec {
                tighten(&mut effective, registered);
                if registered.params_schema != spec.params_schema {
                    schema_conflicts.insert(
                        spec.name.clone(),
                        format!(
                            "tool '{}' was registered again with different parameters since this conversation started, so the call was not run; it will be available again with its new parameters after the agent reloads",
                            spec.name
                        ),
                    );
                }
            }
        }
        if let Some(entry) = current
            && let Some(newer) = entry.spec.tool(&spec.name)
        {
            tighten(&mut effective, newer);
            if let Some(&(newer_approval, newer_safe)) = entry.plugin_tool_meta.get(&spec.name) {
                approval = stricter_approval(approval, newer_approval);
                safe &= newer_safe;
            }
        }
        if safe && !schema_conflicts.contains_key(&spec.name) {
            speculative_safe.insert(spec.name.clone());
        }
        if approval != ApprovalPolicy::Never {
            approvals.insert(spec.name.clone(), approval);
        }
        identities.insert(spec.name.clone(), identity(&effective, approval));
        changed |= effective != *spec;
        tools.push(effective);
    }
    let template = if changed {
        let mut tightened = (**base).clone();
        tightened.tools = tools;
        Arc::new(tightened)
    } else {
        base.clone()
    };
    ToolPolicies {
        template,
        approvals,
        speculative_safe,
        schema_conflicts,
        identities,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ConcurrencyClass::{Exclusive, ReadOnlyParallel, ResourceKeyed};

    #[test]
    fn the_stricter_setting_wins_in_either_order() {
        let cases = [
            (ReadOnlyParallel, ReadOnlyParallel, ReadOnlyParallel),
            (
                ReadOnlyParallel,
                ResourceKeyed("a".into()),
                ResourceKeyed("a".into()),
            ),
            (
                ResourceKeyed("a".into()),
                ResourceKeyed("a".into()),
                ResourceKeyed("a".into()),
            ),
            (
                ResourceKeyed("a".into()),
                ResourceKeyed("b".into()),
                Exclusive,
            ),
            (ReadOnlyParallel, Exclusive, Exclusive),
            (ResourceKeyed("a".into()), Exclusive, Exclusive),
        ];
        for (a, b, want) in cases {
            assert_eq!(stricter_concurrency(&a, &b), want);
            assert_eq!(stricter_concurrency(&b, &a), want);
        }
        assert_eq!(
            stricter_trust(TrustLevel::Trusted, TrustLevel::UntrustedExternal),
            TrustLevel::UntrustedExternal
        );
        assert_eq!(
            stricter_trust(TrustLevel::UntrustedExternal, TrustLevel::Trusted),
            TrustLevel::UntrustedExternal
        );
        use ApprovalPolicy::{Always, Never, OnRequest};
        assert_eq!(stricter_approval(Never, OnRequest), OnRequest);
        assert_eq!(stricter_approval(Always, OnRequest), Always);
        assert_eq!(stricter_approval(OnRequest, Never), OnRequest);
    }
}
