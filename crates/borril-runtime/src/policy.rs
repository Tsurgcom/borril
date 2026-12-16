use crate::runtime::{GlobalTools, TemplateEntry};
use crate::typed_tool::Permission;
use borril_kernel::{ConcurrencyClass, RuleSubject, TemplateSpec, ToolSpec, TrustLevel};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PinnedTool {
    pub(crate) permission: Permission,
    pub(crate) speculative_safe: bool,
    pub(crate) runs_in_plan_mode: bool,
    pub(crate) sends_data: bool,
    pub(crate) rule_subject: Option<RuleSubject>,
}

pub(crate) type PinnedTools = Arc<HashMap<String, PinnedTool>>;

pub(crate) fn pin_tools(entry: &TemplateEntry, globals: &GlobalTools) -> PinnedTools {
    let mut pinned = HashMap::new();
    for spec in &entry.spec.tools {
        let meta = if let Some(m) = entry.plugin_tool_meta.get(&spec.name) {
            PinnedTool {
                permission: m.permission,
                speculative_safe: m.speculative_safe,
                runs_in_plan_mode: m.runs_in_plan_mode,
                sends_data: m.sends_data,
                rule_subject: m.rule_subject.clone(),
            }
        } else if let Some(m) = globals.meta.get(&spec.name) {
            PinnedTool {
                permission: m.permission,
                speculative_safe: m.speculative_safe,
                runs_in_plan_mode: m.runs_in_plan_mode,
                sends_data: m.sends_data,
                rule_subject: m.rule_subject.clone(),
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
    pub(crate) permissions: HashMap<String, Permission>,
    pub(crate) speculative_safe: HashSet<String>,
    pub(crate) plan_safe: HashSet<String>,
    pub(crate) egress: HashSet<String>,
    pub(crate) schema_conflicts: HashMap<String, String>,
    pub(crate) identities: HashMap<String, String>,
    pub(crate) subjects: HashMap<String, RuleSubject>,
}

impl ToolPolicies {
    pub(crate) fn permission(&self, tool_name: &str) -> Permission {
        self.permissions
            .get(tool_name)
            .copied()
            .unwrap_or(Permission::Allow)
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

pub(crate) fn stricter_permission(a: Permission, b: Permission) -> Permission {
    fn rank(p: Permission) -> u8 {
        match p {
            Permission::Allow => 0,
            Permission::AskIfMutating => 1,
            Permission::Ask => 2,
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

fn identity(spec: &ToolSpec, permission: Permission, subject: Option<&RuleSubject>) -> String {
    let bytes = match subject {
        Some(subject) => serde_json::to_vec(&(spec, permission, subject)),
        None => serde_json::to_vec(&(spec, permission)),
    }
    .unwrap_or_default();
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
    let mut permissions = HashMap::new();
    let mut speculative_safe = HashSet::new();
    let mut plan_safe = HashSet::new();
    let mut egress = HashSet::new();
    let mut schema_conflicts = HashMap::new();
    let mut identities = HashMap::new();
    let mut subjects = HashMap::new();
    for spec in &base.tools {
        let mut effective = spec.clone();
        let builtin = !pinned.contains_key(&spec.name) && !globals.meta.contains_key(&spec.name);
        let (mut permission, mut safe, mut in_plan, mut sends, mut subject) = pinned
            .get(&spec.name)
            .map(|p| {
                (
                    p.permission,
                    p.speculative_safe,
                    p.runs_in_plan_mode,
                    p.sends_data,
                    p.rule_subject.clone(),
                )
            })
            .unwrap_or((
                Permission::Allow,
                false,
                builtin && crate::subagent::PLAN_SAFE_TOOLS.contains(&spec.name.as_str()),
                builtin && spec.name == crate::search::WEB_SEARCH_TOOL,
                None,
            ));
        if let Some(global) = globals.meta.get(&spec.name) {
            permission = stricter_permission(permission, global.permission);
            safe &= global.speculative_safe;
            in_plan &= global.runs_in_plan_mode;
            sends |= global.sends_data;
            if subject.is_none() {
                subject.clone_from(&global.rule_subject);
            }
            if let Some(registered) = &global.spec {
                tighten(&mut effective, registered);
                if registered.params_schema != spec.params_schema {
                    schema_conflicts.insert(
                        spec.name.clone(),
                        format!(
                            "tool '{}' was registered again with different parameters, so this call did not run",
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
            if let Some(newer) = entry.plugin_tool_meta.get(&spec.name) {
                permission = stricter_permission(permission, newer.permission);
                safe &= newer.speculative_safe;
                in_plan &= newer.runs_in_plan_mode;
                sends |= newer.sends_data;
                if subject.is_none() {
                    subject.clone_from(&newer.rule_subject);
                }
            }
        }
        if safe && !schema_conflicts.contains_key(&spec.name) {
            speculative_safe.insert(spec.name.clone());
        }
        if in_plan {
            plan_safe.insert(spec.name.clone());
        }
        if sends {
            egress.insert(spec.name.clone());
        }
        if permission != Permission::Allow {
            permissions.insert(spec.name.clone(), permission);
        }
        identities.insert(
            spec.name.clone(),
            identity(&effective, permission, subject.as_ref()),
        );
        if let Some(subject) = subject {
            subjects.insert(spec.name.clone(), subject);
        }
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
        permissions,
        speculative_safe,
        plan_safe,
        egress,
        schema_conflicts,
        identities,
        subjects,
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
        use Permission::{Allow, Ask, AskIfMutating};
        assert_eq!(stricter_permission(Allow, AskIfMutating), AskIfMutating);
        assert_eq!(stricter_permission(Ask, AskIfMutating), Ask);
        assert_eq!(stricter_permission(AskIfMutating, Allow), AskIfMutating);
    }
}
