use borril_kernel::ModelRef;
use borril_kernel::state::ContextUsage;
use borril_runtime::{InstanceInspection, MetricsSummary};

/// Formats a token count compactly: `950`, `12.3k`, `1.2M`.
pub fn tokens(n: u64) -> String {
    if n < 1_000 {
        n.to_string()
    } else if n < 1_000_000 {
        format!("{:.1}k", n as f64 / 1_000.0)
    } else {
        format!("{:.1}M", n as f64 / 1_000_000.0)
    }
}

/// Formats a duration in seconds: `45s`, `4m05s`, `2h10m`.
pub fn duration(secs: u64) -> String {
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3_600 {
        format!("{}m{:02}s", secs / 60, secs % 60)
    } else {
        format!("{}h{:02}m", secs / 3_600, (secs % 3_600) / 60)
    }
}

/// Formats a cost in US dollars with enough digits for small amounts.
pub fn dollars(usd: f64) -> String {
    if usd >= 1.0 {
        format!("${usd:.2}")
    } else {
        format!("${usd:.4}")
    }
}

fn until(deadline_ms: Option<u64>, now_ms: u64) -> Option<String> {
    let deadline = deadline_ms?;
    Some(if deadline <= now_ms {
        "due".to_string()
    } else {
        duration((deadline - now_ms).div_ceil(1_000))
    })
}

fn usage(summary: &MetricsSummary) -> String {
    format!(
        "in {} out {} · cache r {} w {} hit {:.0}%",
        tokens(summary.tokens_in),
        tokens(summary.tokens_out),
        tokens(summary.tokens_cached),
        tokens(summary.tokens_cache_write),
        summary.cache_hit_rate * 100.0
    )
}

/// The parts of a session's inspection the status line shows.
#[derive(Clone, Debug, Default)]
pub struct Status {
    /// The model and reasoning effort the next turn runs on.
    pub model: Option<ModelRef>,
    /// Whether the model or effort was switched away from the agent's own.
    pub model_switched: bool,
    /// Context size and compaction threshold.
    pub context: Option<ContextUsage>,
    /// When the idle session will be compacted.
    pub idle_compaction_due_at_ms: Option<u64>,
    /// When the provider's prompt cache expires.
    pub prompt_cache_expires_at_ms: Option<u64>,
    /// Usage of the last turn.
    pub last_turn: Option<MetricsSummary>,
    /// Usage of the whole session.
    pub session: MetricsSummary,
    /// Whether the session is in plan mode.
    pub plan: bool,
}

impl From<&InstanceInspection> for Status {
    fn from(info: &InstanceInspection) -> Self {
        Self {
            model: info.model.clone(),
            model_switched: info.model_override.is_some(),
            context: info.context,
            idle_compaction_due_at_ms: info.idle_compaction_due_at_ms,
            prompt_cache_expires_at_ms: info.prompt_cache_expires_at_ms,
            last_turn: info.last_turn_usage.clone(),
            session: info.usage_summary.clone(),
            plan: info.permission_mode == Some(borril_kernel::PermissionMode::Plan),
        }
    }
}

/// Names a model as `provider/model`, followed by its reasoning effort when it has one.
pub fn model_name(model: &ModelRef) -> String {
    let name = format!("{}/{}", model.provider, model.model);
    match model.reasoning_effort.map(effort_name) {
        Some(effort) => format!("{name} {effort}"),
        None => name,
    }
}

/// Names a reasoning effort as the wire spells it: `low`, `high`, `adaptive`.
pub fn effort_name(effort: borril_kernel::ReasoningEffort) -> String {
    match serde_json::to_value(effort) {
        Ok(serde_json::Value::String(name)) => name,
        _ => String::new(),
    }
}

/// Renders the status line from a session's inspection, as of `now_ms`.
///
/// Shows the model, marked when it was switched, the context as a share of the compaction threshold, the time until idle
/// compaction and until the prompt cache expires, the last turn's tokens and cache use,
/// and the cost of the last turn and of the whole session.
pub fn status_line(info: &Status, now_ms: u64) -> String {
    let mut parts = Vec::new();
    if info.plan {
        parts.push("plan".to_string());
    }
    if let Some(model) = &info.model {
        let switched = if info.model_switched {
            " (switched)"
        } else {
            ""
        };
        parts.push(format!("{}{switched}", model_name(model)));
    }
    if let Some(context) = &info.context {
        let threshold = context.compaction_threshold.max(1);
        parts.push(format!(
            "ctx {}% of {}",
            u64::from(context.tokens) * 100 / u64::from(threshold),
            tokens(u64::from(threshold))
        ));
    }
    if let Some(t) = until(info.idle_compaction_due_at_ms, now_ms) {
        parts.push(format!("idle compact {t}"));
    }
    match until(info.prompt_cache_expires_at_ms, now_ms) {
        Some(t) if t == "due" => parts.push("cache cold".to_string()),
        Some(t) => parts.push(format!("cache {t}")),
        None => {}
    }
    if let Some(last) = &info.last_turn {
        parts.push(usage(last));
        parts.push(format!("turn {}", dollars(last.total_cost_usd)));
    }
    parts.push(format!("session {}", dollars(info.session.total_cost_usd)));
    parts.join(" · ")
}

/// Running figures of the current turn for the busy line, fed from `Usage` events.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Meter {
    /// What the turn's model calls cost so far, in US dollars.
    pub turn_cost_usd: f64,
    /// Context size after the latest model call.
    pub context: Option<ContextUsage>,
}

impl Meter {
    /// Starts counting a new turn's cost, keeping the last known context size.
    pub fn start_turn(&mut self) {
        self.turn_cost_usd = 0.0;
    }

    /// Adds one model call's cost and takes its context size, when it reports one.
    pub fn record(&mut self, cost_usd: f64, context: Option<ContextUsage>) {
        self.turn_cost_usd += cost_usd;
        if context.is_some() {
            self.context = context;
        }
    }

    /// Renders the figures as `$0.0123 · ctx 12% of 200.0k`, against the context window.
    pub fn summary(&self) -> String {
        let mut parts = vec![dollars(self.turn_cost_usd)];
        if let Some(context) = &self.context {
            let window = context.context_window.max(1);
            parts.push(format!(
                "ctx {}% of {}",
                u64::from(context.tokens) * 100 / u64::from(window),
                tokens(u64::from(window))
            ));
        }
        parts.join(" · ")
    }
}

/// A tool call shown in the live region while its arguments stream and while it runs.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LiveTool {
    /// The call.
    pub call_id: String,
    /// The tool's name.
    pub name: String,
    /// The arguments' JSON text streamed so far, empty once the call has started.
    pub args: String,
    /// The latest progress message the running tool sent.
    pub progress: Option<String>,
}

impl LiveTool {
    const MAX_ARGS_CHARS: usize = 400;

    /// Appends a streamed piece of the arguments, keeping only the tail.
    pub fn push_args(&mut self, delta: &str) {
        self.args.push_str(delta);
        let chars = self.args.chars().count();
        if chars > Self::MAX_ARGS_CHARS {
            self.args = self
                .args
                .chars()
                .skip(chars - Self::MAX_ARGS_CHARS)
                .collect();
        }
    }

    /// Renders the line, at most `width` characters, from already sanitized text.
    pub fn line(&self, width: usize) -> String {
        let body = match &self.progress {
            Some(progress) => format!("⏺ {} · {progress}", self.name),
            None if self.args.is_empty() => format!("⏺ {} …", self.name),
            None => format!("⏺ {} ‹{}", self.name, self.args),
        };
        let chars = body.chars().count();
        if chars <= width {
            return body;
        }
        match &self.progress {
            Some(_) => {
                let mut out: String = body.chars().take(width.saturating_sub(1)).collect();
                out.push('…');
                out
            }
            None => {
                let head = format!("⏺ {} ‹…", self.name);
                let keep = width.saturating_sub(head.chars().count());
                let tail: String = self
                    .args
                    .chars()
                    .skip(self.args.chars().count().saturating_sub(keep))
                    .collect();
                format!("{head}{tail}")
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn meter_sums_turn_cost_and_keeps_context() {
        let mut meter = Meter::default();
        assert_eq!(meter.summary(), "$0.0000");
        let context = ContextUsage {
            tokens: 50_000,
            compaction_threshold: 150_000,
            context_window: 200_000,
        };
        meter.record(0.01, Some(context));
        meter.record(0.0025, None);
        assert_eq!(meter.summary(), "$0.0125 · ctx 25% of 200.0k");
        meter.start_turn();
        assert_eq!(meter.summary(), "$0.0000 · ctx 25% of 200.0k");
    }

    #[test]
    fn live_tool_shows_the_tail_of_streaming_args_then_progress() {
        let mut tool = LiveTool {
            call_id: "c1".into(),
            name: "write_file".into(),
            ..LiveTool::default()
        };
        assert_eq!(tool.line(80), "⏺ write_file …");
        tool.push_args("{\"path\":\"a.rs\",");
        tool.push_args("\"text\":\"fn main() {}\"}");
        assert_eq!(
            tool.line(80),
            "⏺ write_file ‹{\"path\":\"a.rs\",\"text\":\"fn main() {}\"}"
        );
        assert_eq!(tool.line(24), "⏺ write_file ‹…in() {}\"}");
        tool.push_args(&"x".repeat(1_000));
        assert_eq!(tool.args.chars().count(), 400);
        tool.args.clear();
        tool.progress = Some("compiling 3/10".into());
        assert_eq!(tool.line(80), "⏺ write_file · compiling 3/10");
        assert_eq!(tool.line(16), "⏺ write_file · …");
    }

    #[test]
    fn formats_numbers_compactly() {
        assert_eq!(tokens(950), "950");
        assert_eq!(tokens(12_345), "12.3k");
        assert_eq!(tokens(1_250_000), "1.2M");
        assert_eq!(duration(45), "45s");
        assert_eq!(duration(245), "4m05s");
        assert_eq!(duration(7_800), "2h10m");
        assert_eq!(dollars(0.01234), "$0.0123");
        assert_eq!(dollars(3.5), "$3.50");
    }

    #[test]
    fn renders_context_deadlines_usage_and_cost() {
        let info = Status {
            model: None,
            model_switched: false,
            context: Some(ContextUsage {
                tokens: 30_000,
                compaction_threshold: 120_000,
                context_window: 200_000,
            }),
            idle_compaction_due_at_ms: Some(10_000 + 250_000),
            prompt_cache_expires_at_ms: Some(10_000 + 299_500),
            last_turn: Some(MetricsSummary {
                tokens_in: 20_000,
                tokens_cached: 18_000,
                tokens_cache_write: 1_000,
                tokens_out: 300,
                cache_hit_rate: 0.9,
                total_cost_usd: 0.0123,
                ..MetricsSummary::default()
            }),
            session: MetricsSummary {
                total_cost_usd: 0.25,
                ..MetricsSummary::default()
            },
            plan: false,
        };
        assert_eq!(
            status_line(&info, 10_000),
            "ctx 25% of 120.0k · idle compact 4m10s · cache 5m00s · in 20.0k out 300 · \
             cache r 18.0k w 1.0k hit 90% · turn $0.0123 · session $0.2500"
        );
        let cold = Status {
            prompt_cache_expires_at_ms: Some(5),
            ..Status::default()
        };
        assert_eq!(status_line(&cold, 10), "cache cold · session $0.0000");
        let plan = Status {
            plan: true,
            ..Status::default()
        };
        assert_eq!(status_line(&plan, 10), "plan · session $0.0000");
        let switched = Status {
            model: Some(ModelRef {
                provider: "anthropic".into(),
                model: "claude-opus-5-5".into(),
                reasoning_effort: Some(borril_kernel::ReasoningEffort::High),
            }),
            model_switched: true,
            ..Status::default()
        };
        assert_eq!(
            status_line(&switched, 10),
            "anthropic/claude-opus-5-5 high (switched) · session $0.0000"
        );
    }
}
