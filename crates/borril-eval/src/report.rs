use crate::grader::GradeCheck;
use crate::runner::RunRecord;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CaseReport {
    pub case_id: String,
    #[serde(default)]
    pub description: String,
    pub passed: bool,
    pub checks: Vec<GradeCheck>,
    #[serde(default)]
    pub duration_ms: u64,
    pub record: RunRecord,
}

impl CaseReport {
    pub fn from_checks(
        case_id: impl Into<String>,
        description: impl Into<String>,
        checks: Vec<GradeCheck>,
        duration_ms: u64,
        record: RunRecord,
    ) -> Self {
        let passed = !checks.is_empty() && checks.iter().all(|c| c.passed);
        Self {
            case_id: case_id.into(),
            description: description.into(),
            passed,
            checks,
            duration_ms,
            record,
        }
    }

    pub fn failed_checks(&self) -> Vec<&GradeCheck> {
        self.checks.iter().filter(|c| !c.passed).collect()
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CaseTrialSummary {
    pub case_id: String,
    pub trials: usize,
    pub passes: usize,
    pub pass_rate: f64,
    pub pass_pow_k: f64,
    pub all_trials_passed: bool,
}

fn combinatorial_pass_pow_k(passes: usize, trials: usize, k: usize) -> f64 {
    if k == 0 || trials < k || passes < k {
        return 0.0;
    }
    let mut prob = 1.0_f64;
    for i in 0..k {
        prob *= (passes - i) as f64 / (trials - i) as f64;
    }
    prob
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct SuiteReport {
    #[serde(default)]
    pub suite_name: String,
    #[serde(default)]
    pub cases: Vec<CaseReport>,
}

impl SuiteReport {
    pub fn new(suite_name: impl Into<String>) -> Self {
        Self {
            suite_name: suite_name.into(),
            cases: Vec::new(),
        }
    }

    pub fn push(&mut self, report: CaseReport) {
        self.cases.push(report);
    }

    pub fn total_count(&self) -> usize {
        self.cases.len()
    }

    pub fn passed_count(&self) -> usize {
        self.cases.iter().filter(|c| c.passed).count()
    }

    pub fn failed_count(&self) -> usize {
        self.cases.iter().filter(|c| !c.passed).count()
    }

    pub fn pass_rate(&self) -> f64 {
        if self.cases.is_empty() {
            0.0
        } else {
            self.passed_count() as f64 / self.cases.len() as f64
        }
    }

    pub fn all_passed(&self) -> bool {
        !self.cases.is_empty() && self.failed_count() == 0
    }

    pub fn exit_code(&self) -> i32 {
        if self.all_passed() { 0 } else { 1 }
    }

    pub fn trial_summaries(&self) -> Vec<CaseTrialSummary> {
        let mut order: Vec<String> = Vec::new();
        let mut counts: std::collections::HashMap<&str, (usize, usize)> =
            std::collections::HashMap::new();
        for c in &self.cases {
            let entry = counts.entry(c.case_id.as_str()).or_insert_with(|| {
                order.push(c.case_id.clone());
                (0, 0)
            });
            entry.0 += 1;
            if c.passed {
                entry.1 += 1;
            }
        }
        order
            .into_iter()
            .map(|case_id| {
                let (trials, passes) = counts[case_id.as_str()];
                let pass_rate = if trials == 0 {
                    0.0
                } else {
                    passes as f64 / trials as f64
                };
                let pass_pow_k = combinatorial_pass_pow_k(passes, trials, trials);
                CaseTrialSummary {
                    case_id,
                    trials,
                    passes,
                    pass_rate,
                    pass_pow_k,
                    all_trials_passed: trials > 0 && passes == trials,
                }
            })
            .collect()
    }

    pub fn max_trials_per_case(&self) -> usize {
        self.trial_summaries()
            .into_iter()
            .map(|s| s.trials)
            .max()
            .unwrap_or(0)
    }

    pub fn pass_pow_k(&self, k: usize) -> Option<f64> {
        if k == 0 {
            return None;
        }
        let eligible: Vec<f64> = self
            .trial_summaries()
            .into_iter()
            .filter(|s| s.trials >= k)
            .map(|s| combinatorial_pass_pow_k(s.passes, s.trials, k))
            .collect();
        if eligible.is_empty() {
            None
        } else {
            Some(eligible.iter().sum::<f64>() / eligible.len() as f64)
        }
    }

    pub fn to_markdown_table(&self) -> String {
        let mut out = String::new();
        let title = if self.suite_name.is_empty() {
            "Borril Eval Suite"
        } else {
            self.suite_name.as_str()
        };
        out.push_str(&format!(
            "### {title} — {}/{} passed ({:.1}%)\n",
            self.passed_count(),
            self.total_count(),
            self.pass_rate() * 100.0
        ));
        let max_k = self.max_trials_per_case();
        if max_k > 1
            && let Some(pk) = self.pass_pow_k(max_k)
        {
            out.push_str(&format!(
                "Reliability: `pass^{max_k}` = {:.1}%\n",
                pk * 100.0
            ));
        }
        out.push('\n');
        out.push_str("| Case | Status | Outcome | Tools | Checks | Duration | Detail |\n");
        out.push_str("| :--- | :---: | :--- | :---: | :---: | ---: | :--- |\n");

        for c in &self.cases {
            let status = if c.passed { "PASS" } else { "FAIL" };
            let passed_checks = c.checks.iter().filter(|ck| ck.passed).count();
            let detail = if c.passed {
                c.description.replace('|', "\\|")
            } else {
                c.failed_checks()
                    .into_iter()
                    .map(|ck| format!("{}: {}", ck.name, ck.detail))
                    .collect::<Vec<_>>()
                    .join("; ")
                    .replace('|', "\\|")
            };
            out.push_str(&format!(
                "| `{}` | {} | `{}` | {} | {}/{} | {}ms | {} |\n",
                c.case_id,
                status,
                c.record.outcome_kind,
                c.record.recorded_tools.len(),
                passed_checks,
                c.checks.len(),
                c.duration_ms,
                detail
            ));
        }

        out
    }

    pub fn to_json(&self) -> Value {
        let trials = self.trial_summaries();
        let max_k = trials.iter().map(|s| s.trials).max().unwrap_or(0);
        let pass_pow_k = if max_k > 0 {
            self.pass_pow_k(max_k)
        } else {
            None
        };
        json!({
            "suite_name": self.suite_name,
            "total": self.total_count(),
            "passed": self.passed_count(),
            "failed": self.failed_count(),
            "pass_rate": self.pass_rate(),
            "max_trials_per_case": max_k,
            "pass_pow_k": pass_pow_k,
            "trial_summaries": trials,
            "exit_code": self.exit_code(),
            "cases": self.cases.iter().map(|c| {
                json!({
                    "case_id": c.case_id,
                    "description": c.description,
                    "passed": c.passed,
                    "duration_ms": c.duration_ms,
                    "outcome_kind": c.record.outcome_kind,
                    "failure_code": c.record.failure_code,
                    "tool_calls": c.record.recorded_tools.len(),
                    "compactions": c.record.compactions,
                    "stream_resets": c.record.stream_resets,
                    "used_fallback": c.record.used_fallback,
                    "suspended_interaction_kind": c.record.suspended_interaction_kind,
                    "wire_violations": c.record.wire_violations,
                    "prefix_violations": c.record.prefix_violations,
                    "checks": c.checks,
                })
            }).collect::<Vec<_>>()
        })
    }
}
