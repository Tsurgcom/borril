use crate::sanitize::clean_line;
use crate::screen::{Line, Span};
use crate::theme::{Hue, Style};
use borril_kernel::state::ContextUsage;
use borril_kernel::{ModelRef, PermissionMode};
use borril_runtime::{InstanceInspection, MetricsSummary};
use unicode_width::UnicodeWidthStr;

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

/// Formats milliseconds briefly: `7ms`, `3.4s`, `4m05s`.
pub fn duration_ms(ms: u64) -> String {
    if ms < 1_000 {
        format!("{ms}ms")
    } else if ms < 60_000 {
        format!("{:.1}s", ms as f64 / 1_000.0)
    } else {
        duration(ms / 1_000)
    }
}

/// Formats a byte count: `15 B`, `1.2 KiB`, `3.0 MiB`.
pub fn size(bytes: u64) -> String {
    if bytes < 1_024 {
        format!("{bytes} B")
    } else if bytes < 1_024 * 1_024 {
        format!("{:.1} KiB", bytes as f64 / 1_024.0)
    } else {
        format!("{:.1} MiB", bytes as f64 / (1_024.0 * 1_024.0))
    }
}

/// How this terminal reaches the agent, as the status bar shows it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Reach {
    /// This process runs the agent.
    #[default]
    Owner,
    /// Another process runs it and this terminal is attached.
    Attached,
}

/// What the status bar below the input shows.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Bar {
    /// The model and reasoning effort the next turn runs on.
    pub model: Option<ModelRef>,
    /// The conversation's permission mode.
    pub mode: Option<PermissionMode>,
    /// The context size after the latest model call.
    pub context: Option<ContextUsage>,
    /// What the running or last turn cost, in US dollars.
    pub turn_usd: Option<f64>,
    /// What the whole conversation cost, in US dollars.
    pub total_usd: f64,
    /// Whether this terminal owns the agent or is attached to it.
    pub reach: Reach,
    /// Whether the conversation may not be written to.
    pub read_only: bool,
    /// Subagents running in the background.
    pub subagents: usize,
}

/// Names a permission mode as the wire spells it: `ask`, `plan`, `allow_all`.
pub fn mode_name(mode: PermissionMode) -> String {
    match serde_json::to_value(mode) {
        Ok(serde_json::Value::String(name)) => name.replace('_', " "),
        _ => String::new(),
    }
}

/// Renders the status bar, dropping the least important parts until it fits in `width`
/// columns.
///
/// Shows the model and effort, the permission mode with plan mode highlighted, context use
/// as a share of the model's window, the turn's and the conversation's cost, whether the
/// terminal owns the agent or is attached to it, and running subagents.
pub fn bar(info: &Bar, width: usize) -> Line {
    let muted = Style::hue(Hue::Muted).dim();
    let mut parts: Vec<(u8, Span)> = Vec::new();
    if let Some(model) = &info.model {
        let mut name = model.model.clone();
        if let Some(effort) = model.reasoning_effort.map(effort_name) {
            name = format!("{name} {effort}");
        }
        parts.push((0, Span::new(clean_line(&name), muted)));
    }
    match info.mode {
        Some(PermissionMode::Plan) => {
            parts.push((0, Span::new("plan mode", Style::hue(Hue::Warn).bold())))
        }
        Some(mode) => parts.push((3, Span::new(mode_name(mode), muted))),
        None => {}
    }
    if let Some(context) = &info.context {
        let window = context.context_window.max(1);
        let pct = u64::from(context.tokens) * 100 / u64::from(window);
        let style = if u64::from(context.tokens) >= u64::from(context.compaction_threshold) {
            Style::hue(Hue::Warn)
        } else {
            muted
        };
        parts.push((1, Span::new(format!("ctx {pct}%"), style)));
    }
    if let Some(turn) = info.turn_usd {
        parts.push((2, Span::new(format!("{} turn", dollars(turn)), muted)));
    }
    parts.push((
        1,
        Span::new(format!("{} total", dollars(info.total_usd)), muted),
    ));
    if info.read_only {
        parts.push((0, Span::new("read-only", Style::hue(Hue::Warn))));
    }
    match info.reach {
        Reach::Attached => parts.push((0, Span::new("⇄ attached", Style::hue(Hue::Accent)))),
        Reach::Owner => parts.push((4, Span::new("owner", muted))),
    }
    if info.subagents > 0 {
        let n = info.subagents;
        let text = format!("{n} subagent{}", if n == 1 { "" } else { "s" });
        parts.push((1, Span::new(text, Style::hue(Hue::Accent))));
    }
    let fits = |parts: &[(u8, Span)]| {
        let text: usize = parts.iter().map(|(_, s)| s.text.width()).sum();
        text + parts.len().saturating_sub(1) * 3 <= width
    };
    while !fits(&parts) && parts.len() > 1 {
        let worst = parts
            .iter()
            .enumerate()
            .max_by_key(|(i, (rank, _))| (*rank, *i))
            .map(|(i, _)| i)
            .unwrap_or(0);
        parts.remove(worst);
    }
    let mut spans = Vec::new();
    for (i, (_, span)) in parts.into_iter().enumerate() {
        if i > 0 {
            spans.push(Span::new(" · ", muted));
        }
        spans.push(span);
    }
    Line::styled(spans)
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
    fn formats_numbers_compactly() {
        assert_eq!(tokens(950), "950");
        assert_eq!(tokens(12_345), "12.3k");
        assert_eq!(tokens(1_250_000), "1.2M");
        assert_eq!(duration(45), "45s");
        assert_eq!(duration(245), "4m05s");
        assert_eq!(duration(7_800), "2h10m");
        assert_eq!(dollars(0.01234), "$0.0123");
        assert_eq!(dollars(3.5), "$3.50");
        assert_eq!(duration_ms(7), "7ms");
        assert_eq!(duration_ms(3_400), "3.4s");
        assert_eq!(duration_ms(245_000), "4m05s");
        assert_eq!(size(15), "15 B");
        assert_eq!(size(1_300), "1.3 KiB");
    }

    #[test]
    fn the_bar_shows_model_mode_context_cost_and_reach_and_drops_parts_to_fit() {
        let mut info = Bar {
            model: Some(ModelRef {
                provider: "anthropic".into(),
                model: "claude-opus-5-5".into(),
                reasoning_effort: Some(borril_kernel::ReasoningEffort::High),
            }),
            mode: Some(PermissionMode::Ask),
            context: Some(ContextUsage {
                tokens: 24_000,
                compaction_threshold: 150_000,
                context_window: 200_000,
            }),
            turn_usd: Some(0.0123),
            total_usd: 0.25,
            reach: Reach::Owner,
            read_only: false,
            subagents: 2,
        };
        assert_eq!(
            bar(&info, 200).text,
            "claude-opus-5-5 high · ask · ctx 12% · $0.0123 turn · $0.2500 total · owner · \
             2 subagents"
        );
        assert_eq!(
            bar(&info, 60).text,
            "claude-opus-5-5 high · ctx 12% · $0.2500 total · 2 subagents"
        );
        info.mode = Some(PermissionMode::Plan);
        info.reach = Reach::Attached;
        let line = bar(&info, 60);
        assert!(
            line.text.contains("plan mode") && line.text.contains("⇄ attached"),
            "{}",
            line.text
        );
        let plan = line.spans.iter().find(|s| s.text == "plan mode").unwrap();
        assert_eq!(plan.style.hue, Hue::Warn);
        assert!(!bar(&info, 200).text.contains("session $"));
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
