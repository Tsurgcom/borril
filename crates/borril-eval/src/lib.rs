pub mod case;
pub mod grader;
pub mod report;
pub mod runner;
pub mod wire;

pub use case::{EvalCaseSpec, EvalExpects, VALID_OUTCOME_KINDS};
pub use grader::{
    GradeCheck, JudgeGrader, JudgeRubric, JudgeVerdict, assert_fails_on_empty_run,
    evaluate_expects, evaluate_with_optional_judge, grade_record,
};
pub use report::{CaseReport, CaseTrialSummary, SuiteReport};
pub use runner::{
    DynamicTurnFn, RecordedToolCall, RecordingProvider, RecordingTool, RecordingToolFn,
    RecordingToolLog, RunRecord, ScriptedTurn, TurnCapture, build_run_record, collect_turn_events,
    collect_until_suspended, extract_tools_from_frame,
};
pub use wire::{
    RenderedRequest, render_for_prefix_check, validate_prefix_after_rewind,
    validate_prefix_stability, validate_wire_prefix, validate_wire_request,
};
