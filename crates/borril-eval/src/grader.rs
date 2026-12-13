use crate::case::EvalExpects;
use crate::runner::RunRecord;
use async_trait::async_trait;
use borril_kernel::{FragmentKind, ProjectedBlock};
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GradeCheck {
    pub name: String,
    pub passed: bool,
    pub detail: String,
}

pub fn evaluate_expects(expects: &EvalExpects, record: &RunRecord) -> Vec<GradeCheck> {
    let mut checks = Vec::new();

    if let Some(expected_kind) = &expects.outcome_kind {
        let passed = record.outcome_kind == *expected_kind;
        checks.push(GradeCheck {
            name: "outcome_kind".into(),
            passed,
            detail: format!(
                "expected outcome_kind='{}', observed='{}'",
                expected_kind, record.outcome_kind
            ),
        });
    }

    if let Some(expected_code) = &expects.failure_code {
        let passed = record.failure_code.as_deref() == Some(expected_code.as_str());
        checks.push(GradeCheck {
            name: "failure_code".into(),
            passed,
            detail: format!(
                "expected failure_code='{}', observed={:?}",
                expected_code, record.failure_code
            ),
        });
    }

    for needle in &expects.response_contains {
        let passed = record.response_text.contains(needle.as_str());
        checks.push(GradeCheck {
            name: format!("response_contains:{needle}"),
            passed,
            detail: if passed {
                format!("response contains '{needle}'")
            } else {
                format!(
                    "response missing '{needle}' (observed: '{}')",
                    truncate_preview(&record.response_text, 160)
                )
            },
        });
    }

    for needle in &expects.response_not_contains {
        let passed = !record.response_text.contains(needle.as_str());
        checks.push(GradeCheck {
            name: format!("response_not_contains:{needle}"),
            passed,
            detail: if passed {
                format!("response does not contain '{needle}'")
            } else {
                format!(
                    "response unexpectedly contains '{needle}' (observed: '{}')",
                    truncate_preview(&record.response_text, 160)
                )
            },
        });
    }

    let tool_names: Vec<&str> = record
        .recorded_tools
        .iter()
        .map(|t| t.name.as_str())
        .collect();

    for tool in &expects.tools_used {
        let passed = tool_names.contains(&tool.as_str());
        checks.push(GradeCheck {
            name: format!("tools_used:{tool}"),
            passed,
            detail: format!("expected tool '{tool}' in observed tools {tool_names:?}"),
        });
    }

    for tool in &expects.tools_not_used {
        let passed = !tool_names.contains(&tool.as_str());
        checks.push(GradeCheck {
            name: format!("tools_not_used:{tool}"),
            passed,
            detail: format!("expected tool '{tool}' NOT in observed tools {tool_names:?}"),
        });
    }

    let call_count = record.recorded_tools.len();
    if let Some(min) = expects.min_tool_calls {
        let passed = call_count >= min;
        checks.push(GradeCheck {
            name: "min_tool_calls".into(),
            passed,
            detail: format!("expected >= {min} tool calls, observed {call_count}"),
        });
    }
    if let Some(max) = expects.max_tool_calls {
        let passed = call_count <= max;
        checks.push(GradeCheck {
            name: "max_tool_calls".into(),
            passed,
            detail: format!("expected <= {max} tool calls, observed {call_count}"),
        });
    }
    if let Some(exact) = expects.exact_tool_calls {
        let passed = call_count == exact;
        checks.push(GradeCheck {
            name: "exact_tool_calls".into(),
            passed,
            detail: format!("expected == {exact} tool calls, observed {call_count}"),
        });
    }

    for (tool, needle) in &expects.tool_args_contain {
        let matching_args: Vec<String> = record
            .recorded_tools
            .iter()
            .filter(|t| t.name == *tool)
            .map(|t| t.args.to_string())
            .collect();
        let passed = matching_args.iter().any(|s| s.contains(needle.as_str()));
        checks.push(GradeCheck {
            name: format!("tool_args_contain:{tool}:{needle}"),
            passed,
            detail: if passed {
                format!("tool '{tool}' called with args containing '{needle}'")
            } else {
                format!(
                    "no call to '{tool}' had args containing '{needle}' (observed calls: {matching_args:?})"
                )
            },
        });
    }

    if let Some(min_compactions) = expects.min_compactions {
        let passed = record.compactions >= min_compactions;
        checks.push(GradeCheck {
            name: "min_compactions".into(),
            passed,
            detail: format!(
                "expected >= {min_compactions} compactions, observed {}",
                record.compactions
            ),
        });
    }

    if let Some(expected_fallback) = expects.used_fallback {
        let passed = record.used_fallback == expected_fallback;
        checks.push(GradeCheck {
            name: "used_fallback".into(),
            passed,
            detail: format!(
                "expected used_fallback={expected_fallback}, observed={}",
                record.used_fallback
            ),
        });
    }

    if let Some(expected_kind) = &expects.suspended_interaction_kind {
        let passed = record.suspended_interaction_kind.as_deref() == Some(expected_kind.as_str());
        checks.push(GradeCheck {
            name: "suspended_interaction_kind".into(),
            passed,
            detail: format!(
                "expected suspended_interaction_kind='{}', observed={:?}",
                expected_kind, record.suspended_interaction_kind
            ),
        });
    }

    if let Some(expect_reset) = expects.expect_stream_reset {
        let saw_reset = record.stream_resets > 0;
        let passed = saw_reset == expect_reset;
        checks.push(GradeCheck {
            name: "expect_stream_reset".into(),
            passed,
            detail: format!(
                "expected stream_reset={expect_reset}, observed stream_resets={}",
                record.stream_resets
            ),
        });
    }

    if let Some(needle) = &expects.expect_recalled_outside_frame {
        let recalled_in_projected = record.last_projected_requests.iter().any(|req| {
            let in_recalled_vec = req
                .recalled_context
                .iter()
                .any(|f| f.kind == FragmentKind::VaultRecall && f.text.contains(needle.as_str()));
            let in_layer3_fragment = req.layer3_messages.iter().any(|m| {
                m.blocks.iter().any(|b| match b {
                    ProjectedBlock::Fragment(f) => {
                        f.kind == FragmentKind::VaultRecall && f.text.contains(needle.as_str())
                    }
                    _ => false,
                })
            });
            in_recalled_vec || in_layer3_fragment
        });
        let absent_from_frame = !record.frame_entries_json.contains(needle.as_str());
        let passed = recalled_in_projected && absent_from_frame;
        checks.push(GradeCheck {
            name: format!("expect_recalled_outside_frame:{needle}"),
            passed,
            detail: format!(
                "recalled_in_projected={recalled_in_projected}, absent_from_frame={absent_from_frame} for needle '{needle}'"
            ),
        });
    }

    if !record.last_projected_requests.is_empty()
        || !record.wire_violations.is_empty()
        || !record.prefix_violations.is_empty()
    {
        checks.push(GradeCheck {
            name: "wire_request_validity".into(),
            passed: record.wire_violations.is_empty(),
            detail: if record.wire_violations.is_empty() {
                format!(
                    "all {} projected request(s) passed wire validation",
                    record.last_projected_requests.len()
                )
            } else {
                record.wire_violations.join("; ")
            },
        });
        checks.push(GradeCheck {
            name: "prefix_stability".into(),
            passed: record.prefix_violations.is_empty(),
            detail: if record.prefix_violations.is_empty() {
                "append-only prefix stability preserved across requests".into()
            } else {
                record.prefix_violations.join("; ")
            },
        });
    }

    checks
}

pub fn grade_record(
    case_id: &str,
    description: &str,
    expects: &EvalExpects,
    record: RunRecord,
    duration_ms: u64,
) -> crate::report::CaseReport {
    let mut checks = Vec::new();
    if let Err(err) = assert_fails_on_empty_run(case_id, expects) {
        checks.push(GradeCheck {
            name: "empty_run_guard".into(),
            passed: false,
            detail: err,
        });
    }
    checks.extend(evaluate_expects(expects, &record));
    crate::report::CaseReport::from_checks(case_id, description, checks, duration_ms, record)
}

pub fn assert_fails_on_empty_run(case_id: &str, expects: &EvalExpects) -> Result<(), String> {
    expects
        .validate()
        .map_err(|e| format!("case '{case_id}' failed admission validation: {e}"))?;

    let empty = RunRecord::empty();
    let checks = evaluate_expects(expects, &empty);
    if checks.is_empty() {
        return Err(format!(
            "case '{case_id}' produced zero grade checks on empty run"
        ));
    }
    if checks.iter().all(|c| c.passed) {
        return Err(format!(
            "case '{case_id}' VIOLATED Empty-Run Failure Guard: all {} checks passed against RunRecord::empty()!",
            checks.len()
        ));
    }
    Ok(())
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct JudgeRubric {
    pub case_id: String,
    pub criteria: String,
    #[serde(default)]
    pub reference_answer: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct JudgeVerdict {
    pub passed: bool,
    pub score: f64,
    pub rationale: String,
}

#[async_trait]
pub trait JudgeGrader: Send + Sync {
    async fn grade(&self, rubric: &JudgeRubric, record: &RunRecord)
    -> Result<JudgeVerdict, String>;
}

pub async fn evaluate_with_optional_judge(
    expects: &EvalExpects,
    record: &RunRecord,
    judge: Option<(&dyn JudgeGrader, &JudgeRubric)>,
) -> Vec<GradeCheck> {
    let mut checks = evaluate_expects(expects, record);
    if let Some((grader, rubric)) = judge {
        match grader.grade(rubric, record).await {
            Ok(verdict) => checks.push(GradeCheck {
                name: format!("judge:{}", rubric.case_id),
                passed: verdict.passed,
                detail: format!("score={:.2} — {}", verdict.score, verdict.rationale),
            }),
            Err(err) => checks.push(GradeCheck {
                name: format!("judge:{}", rubric.case_id),
                passed: false,
                detail: format!("judge error: {err}"),
            }),
        }
    }
    checks
}

fn truncate_preview(text: &str, max_chars: usize) -> String {
    let mut chars = text.chars();
    let taken: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{taken}...")
    } else {
        taken
    }
}
