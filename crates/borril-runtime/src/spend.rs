use crate::profile::{LimitName, LimitSource, format_usd};
use crate::runtime::{BorrilRuntime, RuntimeError, RuntimeInner};
use crate::store::SpendBucket;
use borril_kernel::{InstanceId, Limit};
use serde::{Deserialize, Serialize};

/// The window the daily spend cap counts: a rolling 24 hours.
pub const DAILY_WINDOW_MS: u64 = 24 * 60 * 60 * 1000;

const BUCKET_MS: u64 = 60_000;

/// One user's model spend over the last 24 hours, against their daily cap.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DailySpend {
    /// The user: an instance key, counted across all agents and their subagents.
    pub key: String,
    /// Spent in the last 24 hours, in micro-dollars.
    pub spent_microdollars: u64,
    /// The cap that applies to the user.
    pub cap_microdollars: Limit<u64>,
    /// Where the cap came from: the host's override for the user, or the runtime's limits.
    pub cap_source: LimitSource,
    /// When the cap is reached, how long until enough spend leaves the window for new turns
    /// to start.
    pub resets_in_ms: Option<u64>,
}

impl DailySpend {
    /// Returns whether new turns are refused for the user.
    pub fn limit_reached(&self) -> bool {
        self.cap_microdollars
            .value()
            .is_some_and(|cap| self.spent_microdollars >= cap)
    }
}

/// Renders a duration such as `3h 12m`, `12m` or `40s`.
pub fn format_duration_ms(ms: u64) -> String {
    let secs = ms.div_ceil(1000);
    let (h, m, s) = (secs / 3600, (secs % 3600) / 60, secs % 60);
    match (h, m) {
        (0, 0) => format!("{s}s"),
        (0, m) => format!("{m}m"),
        (h, 0) => format!("{h}h"),
        (h, m) => format!("{h}h {m}m"),
    }
}

pub(crate) fn limit_error(spend: &DailySpend) -> RuntimeError {
    RuntimeError::DailySpendLimitReached {
        key: spend.key.clone(),
        spent_microdollars: spend.spent_microdollars,
        cap_microdollars: spend.cap_microdollars.value().unwrap_or(0),
        resets_in_ms: spend.resets_in_ms.unwrap_or(0),
    }
}

pub(crate) fn daily_limit_message(
    key: &str,
    spent_microdollars: u64,
    cap_microdollars: u64,
    resets_in_ms: u64,
) -> String {
    format!(
        "daily limit reached for user '{key}': spent {} of {} in the last 24 hours, resets in {}",
        format_usd(spent_microdollars),
        format_usd(cap_microdollars),
        format_duration_ms(resets_in_ms)
    )
}

fn resets_in(buckets: &[SpendBucket], spent: u64, cap: u64, now_ms: u64) -> u64 {
    let mut remaining = spent;
    for bucket in buckets {
        remaining = remaining.saturating_sub(bucket.cost_microdollars);
        if remaining < cap {
            return (bucket.start_ms + BUCKET_MS + DAILY_WINDOW_MS).saturating_sub(now_ms);
        }
    }
    0
}

impl RuntimeInner {
    pub(crate) async fn daily_spend(
        &self,
        key: &str,
        now_ms: u64,
    ) -> Result<DailySpend, RuntimeError> {
        let (cap, cap_source) = match self.store.daily_spend_cap(key).await? {
            Some(cap) => (cap, LimitSource::Host),
            None => self.config_snapshot().limits.entry(LimitName::DailySpend),
        };
        let buckets = self
            .store
            .spend_since(key, now_ms.saturating_sub(DAILY_WINDOW_MS))
            .await?;
        let spent: u64 = buckets.iter().map(|b| b.cost_microdollars).sum();
        let resets_in_ms = cap
            .value()
            .filter(|c| spent >= *c)
            .map(|c| resets_in(&buckets, spent, c, now_ms));
        Ok(DailySpend {
            key: key.to_string(),
            spent_microdollars: spent,
            cap_microdollars: cap,
            cap_source,
            resets_in_ms,
        })
    }

    pub(crate) async fn check_daily_spend(
        &self,
        instance_id: &InstanceId,
        now_ms: u64,
    ) -> Result<(), RuntimeError> {
        let configured = self.config_snapshot().limits.get(LimitName::DailySpend);
        if configured.value().is_none()
            && self
                .store
                .daily_spend_cap(&instance_id.key)
                .await?
                .is_none()
        {
            return Ok(());
        }
        let spend = self.daily_spend(&instance_id.key, now_ms).await?;
        if spend.limit_reached() {
            return Err(limit_error(&spend));
        }
        Ok(())
    }

    /// Returns whether a paid call nobody asked for, such as an idle summary, may run now.
    pub(crate) async fn may_spend_unasked(&self, instance_id: &InstanceId, call: &str) -> bool {
        match self
            .check_daily_spend(instance_id, crate::time::now_epoch_ms())
            .await
        {
            Ok(()) => true,
            Err(RuntimeError::DailySpendLimitReached { .. }) => {
                tracing::debug!(instance_id = %instance_id.canonical(), call, "skipped at the daily limit");
                false
            }
            Err(error) => {
                tracing::warn!(instance_id = %instance_id.canonical(), call, %error, "skipped: the daily spend could not be read");
                false
            }
        }
    }
}

impl BorrilRuntime {
    /// Returns what the user `key` spent in the last 24 hours, across all agents and their
    /// subagents, and the daily cap that applies to them.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError::Store`] when the store cannot be read.
    pub async fn daily_spend(&self, key: &str) -> Result<DailySpend, RuntimeError> {
        self.inner()
            .daily_spend(key, crate::time::now_epoch_ms())
            .await
    }

    /// Overrides the daily spend cap for one user, such as for a paid tier, or removes the
    /// override with `None` so the runtime's limit applies again.
    ///
    /// The override is stored and survives restarts. `Limit::Unlimited` lifts the cap for the
    /// user. A turn already running finishes under its own per-turn cap.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError::Validation`] for an empty key or [`Limit::Unset`], and
    /// [`RuntimeError::Store`] when the store cannot be written.
    ///
    /// # Examples
    ///
    /// ```
    /// # use borril_runtime::{BorrilRuntime, Limit};
    /// # #[tokio::main(flavor = "current_thread")]
    /// # async fn main() -> Result<(), Box<dyn std::error::Error>> {
    /// let rt = BorrilRuntime::builder().build().await?;
    /// rt.set_daily_spend_cap("user-42", Some(Limit::At(20_000_000))).await?;
    /// assert_eq!(rt.daily_spend("user-42").await?.cap_microdollars, Limit::At(20_000_000));
    /// # Ok(())
    /// # }
    /// ```
    pub async fn set_daily_spend_cap(
        &self,
        key: &str,
        cap: Option<Limit<u64>>,
    ) -> Result<(), RuntimeError> {
        if key.is_empty() {
            return Err(RuntimeError::Validation(
                "a user key must not be empty".into(),
            ));
        }
        if cap == Some(Limit::Unset) {
            return Err(RuntimeError::Validation(
                "a daily spend cap must be a value or unlimited; pass None to remove it".into(),
            ));
        }
        Ok(self
            .inner()
            .store
            .set_daily_spend_cap(key, cap, crate::time::now_epoch_ms())
            .await?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_reset_time_is_when_enough_spend_leaves_the_window() {
        let now = 10 * DAILY_WINDOW_MS;
        let start = now - DAILY_WINDOW_MS + 60_000;
        let buckets = [
            SpendBucket {
                start_ms: start,
                cost_microdollars: 3_000_000,
            },
            SpendBucket {
                start_ms: start + 3 * 3_600_000,
                cost_microdollars: 3_000_000,
            },
        ];
        assert_eq!(resets_in(&buckets, 6_000_000, 5_000_000, now), 120_000);
        assert_eq!(
            resets_in(&buckets, 6_000_000, 2_000_000, now),
            3 * 3_600_000 + 120_000
        );
        assert_eq!(format_duration_ms(3 * 3_600_000 + 120_000), "3h 2m");
        assert_eq!(
            daily_limit_message("u", 6_000_000, 5_000_000, 3 * 3_600_000),
            "daily limit reached for user 'u': spent $6 of $5 in the last 24 hours, resets in 3h"
        );
    }
}
