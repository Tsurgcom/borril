use borril_kernel::TurnOutcome;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashSet;

pub(crate) const OUTCOME_KIND_COMPLETED: &str = "completed";
pub(crate) const OUTCOME_KIND_BUDGET_EXHAUSTED: &str = "budget_exhausted";
pub(crate) const OUTCOME_KIND_SUSPENDED: &str = "suspended";
pub(crate) const OUTCOME_KIND_GATE_FAILED: &str = "gate_failed";
pub(crate) const OUTCOME_KIND_FAILED: &str = "failed";

pub const VALID_OUTCOME_KINDS: &[&str] = &[
    OUTCOME_KIND_COMPLETED,
    OUTCOME_KIND_BUDGET_EXHAUSTED,
    OUTCOME_KIND_SUSPENDED,
    OUTCOME_KIND_GATE_FAILED,
    OUTCOME_KIND_FAILED,
];

pub(crate) fn outcome_kind(outcome: &TurnOutcome) -> &'static str {
    match outcome {
        TurnOutcome::Completed { .. } => OUTCOME_KIND_COMPLETED,
        TurnOutcome::BudgetExhausted { .. } => OUTCOME_KIND_BUDGET_EXHAUSTED,
        TurnOutcome::Suspended { .. } => OUTCOME_KIND_SUSPENDED,
        TurnOutcome::GateFailed { .. } => OUTCOME_KIND_GATE_FAILED,
        TurnOutcome::Failed { .. } => OUTCOME_KIND_FAILED,
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct EvalExpects {
    pub outcome_kind: Option<String>,
    pub failure_code: Option<String>,
    pub response_contains: Vec<String>,
    pub response_not_contains: Vec<String>,
    pub tools_used: Vec<String>,
    pub tools_not_used: Vec<String>,
    pub min_tool_calls: Option<usize>,
    pub max_tool_calls: Option<usize>,
    pub exact_tool_calls: Option<usize>,
    pub tool_args_contain: Vec<(String, String)>,
    pub min_compactions: Option<usize>,
    pub used_fallback: Option<bool>,
    pub suspended_interaction_kind: Option<String>,
    pub expect_stream_reset: Option<bool>,
    pub expect_recalled_in_history: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EvalCaseSpec {
    pub id: String,
    pub description: String,
    #[serde(default)]
    pub tags: Vec<String>,
    pub expects: EvalExpects,
}

impl EvalExpects {
    pub fn from_json_str(raw: &str) -> Result<Self, String> {
        let expects: Self =
            serde_json::from_str(raw).map_err(|e| format!("failed to parse EvalExpects: {e}"))?;
        expects.validate()?;
        Ok(expects)
    }

    pub fn from_json_value(value: Value) -> Result<Self, String> {
        let expects: Self = serde_json::from_value(value)
            .map_err(|e| format!("failed to parse EvalExpects: {e}"))?;
        expects.validate()?;
        Ok(expects)
    }

    pub fn has_any_assertion(&self) -> bool {
        self.outcome_kind.is_some()
            || self.failure_code.is_some()
            || !self.response_contains.is_empty()
            || !self.response_not_contains.is_empty()
            || !self.tools_used.is_empty()
            || !self.tools_not_used.is_empty()
            || self.min_tool_calls.is_some()
            || self.max_tool_calls.is_some()
            || self.exact_tool_calls.is_some()
            || !self.tool_args_contain.is_empty()
            || self.min_compactions.is_some()
            || self.used_fallback.is_some()
            || self.suspended_interaction_kind.is_some()
            || self.expect_stream_reset.is_some()
            || self.expect_recalled_in_history.is_some()
    }

    pub fn validate(&self) -> Result<(), String> {
        if !self.has_any_assertion() {
            return Err(
                "EvalExpects must declare at least one assertion (empty expects rejected)".into(),
            );
        }

        if let Some(kind) = &self.outcome_kind
            && !VALID_OUTCOME_KINDS.contains(&kind.as_str())
        {
            return Err(format!(
                "invalid outcome_kind '{kind}'; expected one of {VALID_OUTCOME_KINDS:?}"
            ));
        }

        if let Some(code) = &self.failure_code {
            if code.trim().is_empty() {
                return Err("failure_code must not be empty".into());
            }
            if let Some(kind) = &self.outcome_kind
                && kind != "failed"
            {
                return Err(format!(
                    "contradictory expectations: failure_code='{code}' requires outcome_kind='failed', got '{kind}'"
                ));
            }
        }

        if let Some(kind) = &self.suspended_interaction_kind {
            if kind.trim().is_empty() {
                return Err("suspended_interaction_kind must not be empty".into());
            }
            if let Some(outcome) = &self.outcome_kind
                && outcome != "suspended"
            {
                return Err(format!(
                    "contradictory expectations: suspended_interaction_kind='{kind}' requires outcome_kind='suspended', got '{outcome}'"
                ));
            }
        }

        if let Some(needle) = &self.expect_recalled_in_history
            && needle.trim().is_empty()
        {
            return Err("expect_recalled_in_history needle must not be empty".into());
        }

        for needle in &self.response_contains {
            if needle.trim().is_empty() {
                return Err("response_contains must not contain empty needles".into());
            }
        }
        for needle in &self.response_not_contains {
            if needle.trim().is_empty() {
                return Err("response_not_contains must not contain empty needles".into());
            }
            if self.response_contains.contains(needle) {
                return Err(format!(
                    "contradictory expectations: '{needle}' appears in both response_contains and response_not_contains"
                ));
            }
        }

        let mut used_set = HashSet::new();
        for tool in &self.tools_used {
            if tool.trim().is_empty() {
                return Err("tools_used must not contain empty tool names".into());
            }
            used_set.insert(tool.as_str());
        }
        for tool in &self.tools_not_used {
            if tool.trim().is_empty() {
                return Err("tools_not_used must not contain empty tool names".into());
            }
            if used_set.contains(tool.as_str()) {
                return Err(format!(
                    "contradictory expectations: tool '{tool}' appears in both tools_used and tools_not_used"
                ));
            }
        }

        for (tool, needle) in &self.tool_args_contain {
            if tool.trim().is_empty() {
                return Err("tool_args_contain tool_name must not be empty".into());
            }
            if needle.trim().is_empty() {
                return Err(format!(
                    "tool_args_contain needle for tool '{tool}' must not be empty"
                ));
            }
            if self.tools_not_used.iter().any(|t| t == tool) {
                return Err(format!(
                    "contradictory expectations: tool '{tool}' is in both tool_args_contain and tools_not_used"
                ));
            }
        }

        if let (Some(min), Some(max)) = (self.min_tool_calls, self.max_tool_calls)
            && min > max
        {
            return Err(format!(
                "contradictory tool call bounds: min_tool_calls ({min}) > max_tool_calls ({max})"
            ));
        }

        if let Some(exact) = self.exact_tool_calls {
            if let Some(min) = self.min_tool_calls
                && exact < min
            {
                return Err(format!(
                    "contradictory tool call bounds: exact_tool_calls ({exact}) < min_tool_calls ({min})"
                ));
            }
            if let Some(max) = self.max_tool_calls
                && exact > max
            {
                return Err(format!(
                    "contradictory tool call bounds: exact_tool_calls ({exact}) > max_tool_calls ({max})"
                ));
            }
        }

        let mut required_tools: HashSet<&str> = used_set;
        for (tool, _) in &self.tool_args_contain {
            required_tools.insert(tool.as_str());
        }
        let min_required_distinct = required_tools.len();
        if let Some(exact) = self.exact_tool_calls
            && exact < min_required_distinct
        {
            return Err(format!(
                "contradictory tool call bounds: exact_tool_calls ({exact}) < required distinct tools ({min_required_distinct})"
            ));
        }
        if let Some(max) = self.max_tool_calls
            && max < min_required_distinct
        {
            return Err(format!(
                "contradictory tool call bounds: max_tool_calls ({max}) < required distinct tools ({min_required_distinct})"
            ));
        }

        if let Some(0) = self.min_compactions {
            return Err("min_compactions must be >= 1 when specified".into());
        }

        Ok(())
    }
}
