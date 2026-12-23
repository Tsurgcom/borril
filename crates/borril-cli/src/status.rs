//! The status bar and the `/status` report, and how counts, times and costs are written.

use crate::graphemes;
use crate::sanitize::{clean_line, truncate_width};
use crate::screen::{Line, Span};
use crate::theme::{Hue, Style};
use borril_kernel::state::ContextUsage;
use borril_kernel::{ModelRef, PermissionMode};
use borril_providers::ModelPricing;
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
    let magnitude = usd.abs();
    if magnitude >= 1.0 {
        format!("${usd:.2}")
    } else if magnitude == 0.0 || magnitude >= 0.0001 {
        format!("${usd:.4}")
    } else if (magnitude * 1_000_000.0).round() >= 1.0 {
        format!("${usd:.6}")
    } else {
        format!("${usd:.2e}")
    }
}

/// Formats a price in US dollars per million tokens.
pub fn per_million(usd: f64) -> String {
    let digits = format!("{usd:.6}");
    format!("${}", digits.trim_end_matches('0').trim_end_matches('.'))
}

/// What a list of models says of a price per million tokens; a `starting` price is one that
/// rises for long prompts.
pub fn price_label(price: &ModelPricing, starting: bool) -> String {
    if price.input_per_mtok_usd == 0.0 && price.output_per_mtok_usd == 0.0 {
        return "free".into();
    }
    format!(
        "{}{} in, {} out",
        if starting { "from " } else { "" },
        per_million(price.input_per_mtok_usd),
        per_million(price.output_per_mtok_usd)
    )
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
    /// Usage since the last `/clear`.
    pub session: MetricsSummary,
    /// What the agent cost over all its chats, in US dollars.
    pub all_chats_usd: f64,
    /// The conversation's permission mode.
    pub mode: Option<PermissionMode>,
    /// Whether the session is in plan mode.
    pub plan: bool,
    /// Whether edits inside the project run without asking in `ask` mode, so the mode
    /// shows as `accept-edits`.
    pub accept_edits: bool,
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
            session: info.chat_usage.clone(),
            all_chats_usd: info.usage_summary.total_cost_usd,
            mode: info.permission_mode,
            plan: info.permission_mode == Some(borril_kernel::PermissionMode::Plan),
            accept_edits: false,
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
    /// What the conversation cost since the last `/clear`, in US dollars.
    pub total_usd: f64,
    /// Whether this terminal owns the agent or is attached to it.
    pub reach: Reach,
    /// Whether the conversation may not be written to.
    pub read_only: bool,
    /// Subagents running in the background.
    pub subagents: usize,
}

/// Names a permission mode as the command line writes it: `ask`, `auto`, `allow-all` or
/// `plan`.
pub fn mode_name(mode: PermissionMode) -> &'static str {
    match mode {
        PermissionMode::Ask => "ask",
        PermissionMode::Auto => "auto",
        PermissionMode::AllowAll => "allow-all",
        PermissionMode::Plan => "plan",
    }
}

const KEEP_PINNED: u8 = 7;
const KEEP_MODEL: u8 = 6;
const KEEP_CONTEXT: u8 = 5;
const KEEP_SUBAGENTS: u8 = 4;
const KEEP_TOTAL: u8 = 3;
const KEEP_TURN: u8 = 2;
const TIMER_WINDOW_MS: u64 = 15 * 60 * 1_000;

fn context_warned(tokens: u32, compaction_threshold: u32) -> bool {
    let tokens = u64::from(tokens);
    let threshold = u64::from(compaction_threshold.max(1));
    tokens >= threshold || tokens * 100 >= threshold * 80
}

fn timer_text(deadline_ms: Option<u64>, now_ms: u64) -> Option<String> {
    let deadline = deadline_ms?;
    if deadline > now_ms && deadline - now_ms > TIMER_WINDOW_MS {
        return None;
    }
    until(Some(deadline), now_ms)
}

fn report_line(label: &str, value: impl Into<String>, value_style: Style) -> Line {
    Line::styled(vec![
        Span::new(format!("{label:<10}"), Style::hue(Hue::Muted).dim()),
        Span::new(value, value_style),
    ])
}

/// Lays out the session status as labeled lines for the `/status` report.
///
/// Groups the model, effort and switch state, permission mode, context use as a share of
/// both the model's window and the compaction threshold, idle-compaction and prompt-cache
/// countdowns that are due or within fifteen minutes, last-turn usage and cost, and session
/// cost. A context approaching or past its compaction threshold is highlighted.
pub fn status_report(info: &Status, now_ms: u64) -> Vec<crate::screen::Line> {
    let mut lines = Vec::new();
    let model = match &info.model {
        Some(model) => {
            let switched = if info.model_switched {
                " (switched)"
            } else {
                ""
            };
            clean_line(&format!("{}{switched}", model_name(model)))
        }
        None => "default".to_string(),
    };
    lines.push(report_line("Model", model, Style::default()));
    let mode = if info.plan {
        Some(PermissionMode::Plan)
    } else {
        info.mode
    };
    let (mode_label, mode_style) = match mode {
        Some(PermissionMode::Plan) => ("plan mode", Style::hue(Hue::Warn).bold()),
        Some(PermissionMode::AllowAll) => ("allow-all", Style::hue(Hue::Warn).bold()),
        Some(PermissionMode::Auto) => ("auto", Style::hue(Hue::Accent)),
        Some(PermissionMode::Ask) if info.accept_edits => ("accept-edits", Style::default()),
        Some(PermissionMode::Ask) => ("ask", Style::default()),
        None => ("default", Style::hue(Hue::Muted)),
    };
    lines.push(report_line("Mode", mode_label, mode_style));
    if let Some(context) = &info.context {
        let window = context.context_window.max(1);
        let threshold = context.compaction_threshold.max(1);
        let window_pct = u64::from(context.tokens) * 100 / u64::from(window);
        let threshold_pct = u64::from(context.tokens) * 100 / u64::from(threshold);
        let style = if context_warned(context.tokens, context.compaction_threshold) {
            Style::hue(Hue::Warn).bold()
        } else {
            Style::default()
        };
        lines.push(report_line(
            "Context",
            format!(
                "ctx {window_pct}% of {} window · {threshold_pct}% of {} compaction threshold",
                tokens(u64::from(window)),
                tokens(u64::from(threshold))
            ),
            style,
        ));
    }
    let mut timers = Vec::new();
    if let Some(timer) = timer_text(info.idle_compaction_due_at_ms, now_ms) {
        timers.push(if timer == "due" {
            "idle compact due".to_string()
        } else {
            format!("idle compact {timer}")
        });
    }
    if let Some(timer) = timer_text(info.prompt_cache_expires_at_ms, now_ms) {
        timers.push(if timer == "due" {
            "cache cold".to_string()
        } else {
            format!("cache {timer}")
        });
    }
    if !timers.is_empty() {
        lines.push(report_line("Timers", timers.join(" · "), Style::default()));
    }
    if let Some(last) = &info.last_turn {
        lines.push(report_line(
            "Last turn",
            format!("{} · turn {}", usage(last), dollars(last.total_cost_usd)),
            Style::default(),
        ));
    }
    lines.push(report_line(
        "Session",
        if info.all_chats_usd > info.session.total_cost_usd {
            format!(
                "{} · {} with earlier chats",
                dollars(info.session.total_cost_usd),
                dollars(info.all_chats_usd)
            )
        } else {
            format!("{} total", dollars(info.session.total_cost_usd))
        },
        Style::default(),
    ));
    lines
}

/// The badge of a permission mode other than plain `ask`: plan mode and allow-all are
/// highlighted. `accept_edits` says whether asking leaves file edits out.
pub fn mode_badge(mode: Option<PermissionMode>, accept_edits: bool) -> Option<Span> {
    let warn = Style::hue(Hue::Warn).bold();
    let accent = Style::hue(Hue::Accent);
    let (text, style) = match mode? {
        PermissionMode::Plan => ("plan mode", warn),
        PermissionMode::AllowAll => ("allow-all", warn),
        PermissionMode::Auto => ("auto", accent),
        PermissionMode::Ask if accept_edits => ("accept-edits", accent),
        PermissionMode::Ask => return None,
    };
    Some(Span::new(text, style))
}

/// Renders the status bar in at most `width` columns, dropping less important parts to fit.
///
/// Shows the model and effort, non-default permission modes with plan mode and allow-all
/// highlighted, context use as a share of the model's window, nonzero turn and session cost,
/// the read-only and attached-reach badges, and running subagents. Parts are dropped in
/// priority order, and the last remaining part is truncated with an ellipsis when needed.
pub fn bar(info: &Bar, width: usize) -> Line {
    if width == 0 {
        return Line::styled(Vec::new());
    }
    let muted = Style::hue(Hue::Muted).dim();
    let mut parts: Vec<(u8, Span)> = Vec::new();
    if let Some(model) = &info.model {
        let mut name = model.model.clone();
        if let Some(effort) = model.reasoning_effort.map(effort_name) {
            name = format!("{name} {effort}");
        }
        parts.push((KEEP_MODEL, Span::new(clean_line(&name), Style::default())));
    }
    if let Some(badge) = mode_badge(info.mode, false) {
        parts.push((KEEP_PINNED, badge));
    }
    if let Some(context) = &info.context {
        let window = context.context_window.max(1);
        let pct = u64::from(context.tokens) * 100 / u64::from(window);
        let style = if context_warned(context.tokens, context.compaction_threshold) {
            Style::hue(Hue::Warn).bold()
        } else {
            muted
        };
        parts.push((KEEP_CONTEXT, Span::new(format!("ctx {pct}%"), style)));
    }
    if let Some(turn) = info.turn_usd
        && turn > 0.0
    {
        parts.push((
            KEEP_TURN,
            Span::new(format!("{} turn", dollars(turn)), muted),
        ));
    }
    if info.total_usd > 0.0 {
        parts.push((
            KEEP_TOTAL,
            Span::new(format!("{} total", dollars(info.total_usd)), muted),
        ));
    }
    if info.read_only {
        parts.push((
            KEEP_PINNED,
            Span::new("read-only", Style::hue(Hue::Warn).bold()),
        ));
    }
    if info.reach == Reach::Attached {
        parts.push((
            KEEP_PINNED,
            Span::new("⇄ attached", Style::hue(Hue::Accent)),
        ));
    }
    if info.subagents > 0 {
        let n = info.subagents;
        let text = format!("{n} subagent{}", if n == 1 { "" } else { "s" });
        parts.push((KEEP_SUBAGENTS, Span::new(text, Style::hue(Hue::Accent))));
    }
    let fits = |parts: &[(u8, Span)]| {
        let text: usize = parts
            .iter()
            .map(|(_, part)| graphemes::width(&part.text))
            .sum();
        text + parts.len().saturating_sub(1) * 3 <= width
    };
    while !fits(&parts) && parts.len() > 1 {
        let worst = parts
            .iter()
            .enumerate()
            .min_by_key(|(i, (rank, _))| (*rank, std::cmp::Reverse(*i)))
            .map(|(i, _)| i)
            .unwrap_or(0);
        parts.remove(worst);
    }
    if let [(_, only)] = &mut parts[..]
        && graphemes::width(&only.text) > width
    {
        only.text = truncate_width(&only.text, width);
    }
    let mut spans = Vec::with_capacity(parts.len() * 2);
    for (_, span) in parts {
        if !spans.is_empty() {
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
    fn a_price_is_rounded_and_only_zero_is_free() {
        let price = |input, output| ModelPricing {
            input_per_mtok_usd: input,
            output_per_mtok_usd: output,
            ..ModelPricing::FREE
        };
        for (price, starting, label) in [
            (price(3.0, 15.0), false, "$3 in, $15 out"),
            (price(3.0, 15.0), true, "from $3 in, $15 out"),
            (price(0.15 + 1e-12, 100.0), false, "$0.15 in, $100 out"),
            (price(0.02, 0.0), false, "$0.02 in, $0 out"),
            (ModelPricing::FREE, false, "free"),
        ] {
            assert_eq!(price_label(&price, starting), label);
        }
    }
    use unicode_width::UnicodeWidthStr;

    #[test]
    fn meter_sums_turn_cost_and_keeps_context() {
        let mut meter = Meter::default();
        let context = ContextUsage {
            tokens: 50_000,
            compaction_threshold: 150_000,
            context_window: 200_000,
        };
        meter.record(0.01, Some(context));
        meter.record(0.0025, None);
        assert!((meter.turn_cost_usd - 0.0125).abs() < 1e-9);
        assert_eq!(meter.context, Some(context));
        meter.start_turn();
        assert_eq!(meter.turn_cost_usd, 0.0);
        assert_eq!(meter.context, Some(context));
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
        assert_eq!(dollars(0.0000123), "$0.000012");
        assert_eq!(dollars(0.000000001), "$1.00e-9");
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
            "claude-opus-5-5 high · ctx 12% · $0.0123 turn · $0.2500 total · 2 subagents"
        );
        assert_eq!(
            bar(&info, 60).text,
            "claude-opus-5-5 high · ctx 12% · $0.2500 total · 2 subagents"
        );
        assert!(!bar(&info, 200).text.contains("ask"));
        assert!(!bar(&info, 200).text.contains("owner"));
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
        assert!(plan.style.bold);
        assert!(!bar(&info, 200).text.contains("session $"));
    }

    #[test]
    fn the_bar_never_exceeds_its_width_or_panics() {
        let info = Bar {
            model: Some(ModelRef {
                provider: "anthropic".into(),
                model: "claude-opus-5-5".into(),
                reasoning_effort: Some(borril_kernel::ReasoningEffort::High),
            }),
            mode: Some(PermissionMode::AllowAll),
            context: Some(ContextUsage {
                tokens: 160_000,
                compaction_threshold: 150_000,
                context_window: 200_000,
            }),
            turn_usd: Some(0.0123),
            total_usd: 1.25,
            reach: Reach::Attached,
            read_only: true,
            subagents: 2,
        };
        for width in [0, 1, 8, 12, 24, 40, 60, 200] {
            let line = bar(&info, width);
            assert!(
                UnicodeWidthStr::width(line.text.as_str()) <= width,
                "width {width}: {:?}",
                line.text
            );
            if width == 0 {
                assert!(line.text.is_empty());
            }
        }
    }

    #[test]
    fn pinned_badges_survive_narrow_widths_before_optional_parts_drop() {
        let info = Bar {
            model: Some(ModelRef {
                provider: "anthropic".into(),
                model: "claude-opus-5-5".into(),
                reasoning_effort: Some(borril_kernel::ReasoningEffort::High),
            }),
            mode: Some(PermissionMode::Plan),
            context: Some(ContextUsage {
                tokens: 24_000,
                compaction_threshold: 150_000,
                context_window: 200_000,
            }),
            turn_usd: Some(0.0123),
            total_usd: 0.25,
            reach: Reach::Attached,
            read_only: true,
            subagents: 2,
        };
        let line = bar(&info, 40);
        assert!(line.text.contains("plan mode"), "{}", line.text);
        assert!(line.text.contains("read-only"), "{}", line.text);
        assert!(line.text.contains("⇄ attached"), "{}", line.text);
        assert!(!line.text.contains("claude-opus"), "{}", line.text);
        assert!(!line.text.contains("ctx "), "{}", line.text);
        assert!(!line.text.contains("subagent"), "{}", line.text);
        assert!(!line.text.contains('$'), "{}", line.text);
        assert!(UnicodeWidthStr::width(line.text.as_str()) <= 40);
    }

    #[test]
    fn allow_all_and_auto_survive_with_costs_and_subagents_at_eighty_columns() {
        let mut info = Bar {
            model: Some(ModelRef {
                provider: "anthropic".into(),
                model: "claude-opus-5-5".into(),
                reasoning_effort: Some(borril_kernel::ReasoningEffort::High),
            }),
            mode: Some(PermissionMode::AllowAll),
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
        let line = bar(&info, 80);
        assert_eq!(
            line.text,
            "claude-opus-5-5 high · allow-all · ctx 12% · $0.2500 total · 2 subagents"
        );
        assert!(
            line.spans
                .iter()
                .any(|s| s.text == "allow-all" && s.style.hue == Hue::Warn && s.style.bold)
        );
        assert!(UnicodeWidthStr::width(line.text.as_str()) <= 80);

        info.mode = Some(PermissionMode::Auto);
        let line = bar(&info, 80);
        assert_eq!(
            line.text,
            "claude-opus-5-5 high · auto · ctx 12% · $0.2500 total · 2 subagents"
        );
        assert!(
            line.spans
                .iter()
                .any(|s| s.text == "auto" && s.style.hue == Hue::Accent)
        );
        assert!(UnicodeWidthStr::width(line.text.as_str()) <= 80);

        info.mode = Some(PermissionMode::AllowAll);
        assert_eq!(bar(&info, 40).text, "claude-opus-5-5 high · allow-all");
    }

    #[test]
    fn the_bar_truncates_a_long_or_wide_model_with_an_ellipsis() {
        let info = Bar {
            model: Some(ModelRef {
                provider: "provider".into(),
                model: "日本語モデル-とても長い名前".into(),
                reasoning_effort: None,
            }),
            ..Bar::default()
        };
        let line = bar(&info, 8);
        assert!(line.text.contains('…'), "{}", line.text);
        assert_ne!(line.text, "日本語モデル-とても長い名前");
        assert!(UnicodeWidthStr::width(line.text.as_str()) <= 8);
        let one = bar(&info, 1);
        assert_eq!(one.text, "…");
        assert_eq!(UnicodeWidthStr::width(one.text.as_str()), 1);
    }

    #[test]
    fn non_default_modes_are_visible_and_styled() {
        let auto = bar(
            &Bar {
                mode: Some(PermissionMode::Auto),
                ..Bar::default()
            },
            40,
        );
        assert_eq!(auto.text, "auto");
        assert_eq!(auto.spans[0].style.hue, Hue::Accent);
        let allow = bar(
            &Bar {
                mode: Some(PermissionMode::AllowAll),
                ..Bar::default()
            },
            40,
        );
        assert_eq!(allow.text, "allow-all");
        assert_eq!(allow.spans[0].style.hue, Hue::Warn);
        assert!(allow.spans[0].style.bold);
        let plan = bar(
            &Bar {
                mode: Some(PermissionMode::Plan),
                ..Bar::default()
            },
            40,
        );
        assert_eq!(plan.text, "plan mode");
        assert_eq!(plan.spans[0].style.hue, Hue::Warn);
        assert!(plan.spans[0].style.bold);
        let ask = bar(
            &Bar {
                mode: Some(PermissionMode::Ask),
                ..Bar::default()
            },
            40,
        );
        assert!(ask.text.is_empty());
    }

    #[test]
    fn the_bar_hides_zero_costs_and_pluralizes_subagents() {
        let clean = bar(
            &Bar {
                model: Some(ModelRef {
                    provider: "provider".into(),
                    model: "model".into(),
                    reasoning_effort: None,
                }),
                turn_usd: Some(0.0),
                total_usd: 0.0,
                ..Bar::default()
            },
            200,
        );
        assert_eq!(clean.text, "model");
        let negative = bar(
            &Bar {
                model: Some(ModelRef {
                    provider: "provider".into(),
                    model: "model".into(),
                    reasoning_effort: None,
                }),
                turn_usd: Some(-0.01),
                total_usd: -1.0,
                ..Bar::default()
            },
            200,
        );
        assert_eq!(negative.text, "model");
        let one = bar(
            &Bar {
                subagents: 1,
                ..Bar::default()
            },
            40,
        );
        assert_eq!(one.text, "1 subagent");
        assert_eq!(one.spans[0].style.hue, Hue::Accent);
        let two = bar(
            &Bar {
                subagents: 2,
                ..Bar::default()
            },
            40,
        );
        assert_eq!(two.text, "2 subagents");
    }

    #[test]
    fn the_bar_warns_when_context_reaches_the_threshold_neighborhood() {
        let warn = bar(
            &Bar {
                context: Some(ContextUsage {
                    tokens: 80_000,
                    compaction_threshold: 100_000,
                    context_window: 200_000,
                }),
                ..Bar::default()
            },
            40,
        );
        assert_eq!(warn.text, "ctx 40%");
        assert_eq!(warn.spans[0].style.hue, Hue::Warn);
        let normal = bar(
            &Bar {
                context: Some(ContextUsage {
                    tokens: 79_000,
                    compaction_threshold: 100_000,
                    context_window: 200_000,
                }),
                ..Bar::default()
            },
            40,
        );
        assert_eq!(normal.text, "ctx 39%");
        assert_eq!(normal.spans[0].style.hue, Hue::Muted);
    }

    #[test]
    fn status_report_groups_fields_and_warns_on_high_context() {
        let info = Status {
            model: Some(ModelRef {
                provider: "anthropic".into(),
                model: "claude-opus-5-5".into(),
                reasoning_effort: Some(borril_kernel::ReasoningEffort::High),
            }),
            model_switched: true,
            context: Some(ContextUsage {
                tokens: 100_000,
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
            all_chats_usd: 0.25,
            mode: Some(PermissionMode::Plan),
            plan: true,
            accept_edits: false,
        };
        let report = status_report(&info, 10_000);
        let joined = report
            .iter()
            .map(|line| line.text.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(joined.contains("Model"), "{joined}");
        assert!(joined.contains("anthropic/claude-opus-5-5 high (switched)"));
        assert!(joined.contains("Mode"));
        assert!(joined.contains("plan mode"));
        assert!(joined.contains("Context"));
        assert!(joined.contains("50%") && joined.contains("200.0k"));
        assert!(joined.contains("83%") && joined.contains("120.0k"));
        assert!(joined.contains("compaction threshold"));
        assert!(joined.contains("idle compact 4m10s"));
        assert!(joined.contains("cache 5m00s"));
        assert!(joined.contains("in 20.0k out 300"));
        assert!(joined.contains("cache r 18.0k w 1.0k hit 90%"));
        assert!(joined.contains("turn $0.0123"));
        assert!(joined.contains("$0.2500 total"));
        let context = report
            .iter()
            .find(|line| line.text.starts_with("Context"))
            .unwrap();
        assert!(context.spans.iter().any(|span| span.style.hue == Hue::Warn));
        for line in &report {
            assert!(
                UnicodeWidthStr::width(line.text.as_str()) <= 80,
                "{}",
                line.text
            );
        }
    }

    #[test]
    fn status_report_cleans_model_names_and_controls() {
        let info = Status {
            model: Some(ModelRef {
                provider: "prov\u{1b}[2Jider".into(),
                model: "mod\u{7}el".into(),
                reasoning_effort: None,
            }),
            model_switched: true,
            ..Status::default()
        };
        let report = status_report(&info, 0);
        let line = report
            .iter()
            .find(|line| line.text.starts_with("Model"))
            .unwrap();
        assert_eq!(line.text, "Model     provider/model (switched)");
        assert!(
            !line
                .text
                .chars()
                .any(|c| c.is_control() || matches!(c, '\u{202a}'..='\u{202e}'))
        );
    }

    #[test]
    fn status_report_names_every_permission_mode() {
        for (mode, label) in [
            (PermissionMode::Ask, "ask"),
            (PermissionMode::Auto, "auto"),
            (PermissionMode::AllowAll, "allow-all"),
            (PermissionMode::Plan, "plan mode"),
        ] {
            let status = Status {
                mode: Some(mode),
                plan: mode == PermissionMode::Plan,
                ..Status::default()
            };
            let report = status_report(&status, 0);
            let joined = report
                .iter()
                .map(|line| line.text.as_str())
                .collect::<Vec<_>>()
                .join("\n");
            assert!(joined.contains(label), "{mode:?}: {joined}");
        }
    }

    #[test]
    fn status_report_shows_only_near_timers_and_marks_due_ones() {
        let far = Status {
            idle_compaction_due_at_ms: Some(10_000 + 16 * 60 * 1_000),
            prompt_cache_expires_at_ms: Some(10_000 + 20 * 60 * 1_000),
            ..Status::default()
        };
        let joined = status_report(&far, 10_000)
            .iter()
            .map(|line| line.text.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(!joined.contains("idle compact"), "{joined}");
        assert!(!joined.contains("cache"), "{joined}");
        let due = Status {
            idle_compaction_due_at_ms: Some(5),
            prompt_cache_expires_at_ms: Some(5),
            ..Status::default()
        };
        let joined = status_report(&due, 10_000)
            .iter()
            .map(|line| line.text.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(joined.contains("idle compact due"), "{joined}");
        assert!(joined.contains("cache cold"), "{joined}");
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
            all_chats_usd: 0.25,
            mode: Some(PermissionMode::Ask),
            plan: false,
            accept_edits: false,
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
