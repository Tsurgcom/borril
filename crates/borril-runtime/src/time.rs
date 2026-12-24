use crate::runtime::{BorrilRuntime, RuntimeError};
use borril_kernel::{InstanceId, ZoneOffset};
use jiff::Timestamp;
use jiff::tz::TimeZone;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

/// Returns the current wall-clock time as milliseconds since the Unix epoch.
pub fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// The clock that prompt-cache lifetimes and pauses are measured with: the wall clock, moved
/// forward by tests.
#[derive(Clone, Debug, Default)]
pub(crate) struct CacheClock(Arc<AtomicU64>);

impl CacheClock {
    pub(crate) fn now_ms(&self) -> u64 {
        now_epoch_ms().saturating_add(self.0.load(Ordering::Relaxed))
    }

    pub(crate) fn advance(&self, ms: u64) {
        self.0.fetch_add(ms, Ordering::Relaxed);
    }
}

/// Returns the UTC date of a time in milliseconds since the Unix epoch, as `YYYY-MM-DD`.
pub fn utc_date(epoch_ms: u64) -> String {
    let millis = i64::try_from(epoch_ms).unwrap_or(i64::MAX);
    let time = Timestamp::from_millisecond(millis).unwrap_or(Timestamp::MAX);
    TimeZone::UTC.to_datetime(time).date().to_string()
}

fn lookup(name: &str) -> Result<TimeZone, RuntimeError> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return Err(RuntimeError::Validation("time zone name is empty".into()));
    }
    if trimmed.eq_ignore_ascii_case("UTC") {
        return Ok(TimeZone::UTC);
    }
    jiff::tz::db().get(trimmed).map_err(|_| {
        RuntimeError::Validation(format!(
            "unknown time zone '{trimmed}': expected an IANA name such as 'Europe/Berlin' or 'UTC'"
        ))
    })
}

/// Checks an IANA time zone name and returns its canonical spelling.
///
/// Names are matched without regard to case, so `europe/berlin` returns `Europe/Berlin`. The
/// system time zone database is used when present, with a bundled copy as the fallback.
///
/// # Errors
///
/// Returns [`RuntimeError::Validation`] when the name is empty or names no known zone.
///
/// # Examples
///
/// ```
/// use borril_runtime::canonical_timezone;
///
/// assert_eq!(canonical_timezone("europe/berlin").unwrap(), "Europe/Berlin");
/// assert_eq!(canonical_timezone("utc").unwrap(), "UTC");
/// assert!(canonical_timezone("Mars/Olympus_Mons").is_err());
/// ```
pub fn canonical_timezone(name: &str) -> Result<String, RuntimeError> {
    let zone = lookup(name)?;
    Ok(zone
        .iana_name()
        .map(str::to_string)
        .unwrap_or_else(|| name.trim().to_string()))
}

pub(crate) fn zone_offset_at(name: Option<&str>, timestamp_ms: u64) -> ZoneOffset {
    let Some(name) = name else {
        return ZoneOffset::utc();
    };
    let zone = match lookup(name) {
        Ok(zone) => zone,
        Err(err) => {
            tracing::warn!(zone = name, error = %err, "falling back to UTC for message stamps");
            return ZoneOffset::utc();
        }
    };
    let millis = i64::try_from(timestamp_ms).unwrap_or(i64::MAX);
    let offset = Timestamp::from_millisecond(millis)
        .map(|ts| zone.to_offset(ts).seconds() / 60)
        .unwrap_or(0);
    ZoneOffset {
        name: zone
            .iana_name()
            .map(str::to_string)
            .unwrap_or_else(|| name.to_string()),
        utc_offset_minutes: offset,
    }
}

impl BorrilRuntime {
    /// Sets the time zone that stamps the instance's future messages, or clears it with `None`.
    ///
    /// The instance then uses its template's zone, or UTC. Stamps already in the history keep
    /// the zone they were written with. The instance does not need to exist yet, so a host can
    /// set the zone before the first message. Returns the canonical zone name.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError::UnknownTemplate`] if the instance's template is not registered,
    /// [`RuntimeError::Validation`] if the zone is unknown, and [`RuntimeError::Store`] if the
    /// store rejects the write.
    pub async fn set_timezone(
        &self,
        instance_id: &InstanceId,
        timezone: Option<&str>,
    ) -> Result<Option<String>, RuntimeError> {
        self.ensure_timezone_template(instance_id).await?;
        let canonical = timezone.map(canonical_timezone).transpose()?;
        self.store_instance_timezone(instance_id, canonical.as_deref())
            .await?;
        Ok(canonical)
    }

    pub(crate) async fn set_session_timezone(
        &self,
        instance_id: &InstanceId,
        timezone: &str,
    ) -> Result<String, RuntimeError> {
        self.ensure_timezone_template(instance_id).await?;
        let canonical = canonical_timezone(timezone)?;
        self.store_instance_timezone(instance_id, Some(&canonical))
            .await?;
        Ok(canonical)
    }

    async fn ensure_timezone_template(&self, instance_id: &InstanceId) -> Result<(), RuntimeError> {
        if self
            .default_port_for_template(&instance_id.template_id)
            .await
            .is_none()
        {
            return Err(RuntimeError::UnknownTemplate(
                instance_id.template_id.clone(),
            ));
        }
        Ok(())
    }

    /// Returns the time zone the instance's next message will be stamped in.
    ///
    /// That is the zone set with [`BorrilRuntime::set_timezone`], else the template's
    /// [`TimeSettings::timezone`](borril_kernel::TimeSettings::timezone), else `UTC`.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError::UnknownTemplate`] if the instance's template is not registered
    /// and [`RuntimeError::Store`] if the store cannot be read.
    pub async fn timezone(&self, instance_id: &InstanceId) -> Result<String, RuntimeError> {
        let template_zone = self
            .template_time_settings(&instance_id.template_id)
            .await
            .ok_or_else(|| RuntimeError::UnknownTemplate(instance_id.template_id.clone()))?
            .timezone;
        let stored = self.store().instance_timezone(instance_id).await?;
        Ok(stored
            .or(template_zone)
            .unwrap_or_else(|| "UTC".to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn offsets_follow_daylight_saving_time() {
        let winter = zone_offset_at(Some("Europe/Berlin"), 1_797_235_500_000);
        assert_eq!(winter.name, "Europe/Berlin");
        assert_eq!(winter.utc_offset_minutes, 60);
        let summer = zone_offset_at(Some("Europe/Berlin"), 1_782_018_000_000);
        assert_eq!(summer.utc_offset_minutes, 120);
        let ny = zone_offset_at(Some("America/New_York"), 1_782_018_000_000);
        assert_eq!(ny.utc_offset_minutes, -240);
        let kathmandu = zone_offset_at(Some("Asia/Kathmandu"), 1_797_235_500_000);
        assert_eq!(kathmandu.utc_offset_minutes, 345);
    }

    #[test]
    fn missing_or_unknown_zones_use_utc() {
        assert_eq!(zone_offset_at(None, 0), ZoneOffset::utc());
        assert_eq!(zone_offset_at(Some("Nowhere/Land"), 0), ZoneOffset::utc());
        assert_eq!(zone_offset_at(Some("UTC"), 0), ZoneOffset::utc());
    }

    #[test]
    fn names_are_validated_and_canonicalized() {
        assert_eq!(
            canonical_timezone(" america/new_york ").unwrap(),
            "America/New_York"
        );
        let err = canonical_timezone("Berlin").unwrap_err().to_string();
        assert!(err.contains("unknown time zone 'Berlin'"), "{err}");
        assert!(canonical_timezone("").is_err());
    }
}
