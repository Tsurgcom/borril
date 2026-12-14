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
}

impl From<&InstanceInspection> for Status {
    fn from(info: &InstanceInspection) -> Self {
        Self {
            context: info.context,
            idle_compaction_due_at_ms: info.idle_compaction_due_at_ms,
            prompt_cache_expires_at_ms: info.prompt_cache_expires_at_ms,
            last_turn: info.last_turn_usage.clone(),
            session: info.usage_summary.clone(),
        }
    }
}

/// Renders the status line from a session's inspection, as of `now_ms`.
///
/// Shows the context as a share of the compaction threshold, the time until idle
/// compaction and until the prompt cache expires, the last turn's tokens and cache use,
/// and the cost of the last turn and of the whole session.
pub fn status_line(info: &Status, now_ms: u64) -> String {
    let mut parts = Vec::new();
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

#[cfg(test)]
mod tests {
    use super::*;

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
    }
}
