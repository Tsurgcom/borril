use serde::{Deserialize, Serialize};
use std::fmt;
use std::str::FromStr;
use std::time::Duration;

/// The shortest interval allowed between proactive wakes.
pub const MIN_PROACTIVE_INTERVAL: Duration = Duration::from_secs(3600);

/// The default number of proactive wakes allowed per day.
pub const DEFAULT_PROACTIVE_MAX_PER_DAY: u32 = 4;

/// Time management settings for an agent template.
///
/// Groups the scheduling tools, the time stamps on inbound messages, the default time zone for
/// new instances, the wall-clock budget per turn and proactive wakes.
///
/// # Examples
///
/// ```
/// use borril_kernel::TimeSettings;
/// use std::time::Duration;
///
/// let time = TimeSettings {
///     scheduling: true,
///     timezone: Some("Europe/Berlin".into()),
///     turn_budget: Some(Duration::from_secs(600)),
///     ..TimeSettings::default()
/// };
/// assert!(time.timestamps);
/// assert!(time.validate().is_ok());
/// ```
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TimeSettings {
    /// Gives the model the `schedule_wakeup`, `list_schedules` and `cancel_schedule` tools.
    pub scheduling: bool,
    /// Shows local time, changes of date or zone, and idle time since the last reply. On by default.
    pub timestamps: bool,
    /// The IANA time zone new instances use, such as `Europe/Berlin`. `None` means UTC.
    pub timezone: Option<String>,
    /// The wall-clock time a turn may run before it must answer. `None` means no limit.
    pub turn_budget: Option<Duration>,
    /// Proactive wakes. `None` turns them off.
    pub proactive: Option<ProactiveSettings>,
}

impl Default for TimeSettings {
    fn default() -> Self {
        Self {
            scheduling: false,
            timestamps: true,
            timezone: None,
            turn_budget: None,
            proactive: None,
        }
    }
}

impl TimeSettings {
    /// Checks the settings that can be checked without a time zone database.
    ///
    /// # Errors
    ///
    /// Returns a message naming the field when the turn budget is under one second, the time
    /// zone name is empty, or the proactive settings are invalid.
    pub fn validate(&self) -> Result<(), String> {
        if let Some(budget) = self.turn_budget
            && budget < Duration::from_secs(1)
        {
            return Err("time.turn_budget must be at least 1 second".into());
        }
        if let Some(zone) = &self.timezone
            && zone.trim().is_empty()
        {
            return Err("time.timezone must not be empty".into());
        }
        if let Some(proactive) = &self.proactive {
            proactive.validate()?;
        }
        Ok(())
    }
}

/// Settings for proactive wakes: a standing instruction checked on an interval or when the host
/// asks.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProactiveSettings {
    /// How often the instruction is checked. At least one hour. `None` checks only when the host
    /// asks.
    #[serde(default)]
    pub every: Option<Duration>,
    /// What the agent checks for on each wake.
    pub instructions: String,
    /// The local hours, in the instance's time zone, when wakes may happen. `None` means any time.
    #[serde(default)]
    pub active_hours: Option<ActiveHours>,
    /// The most wakes that may start a turn per local day.
    #[serde(default = "default_max_per_day")]
    pub max_per_day: u32,
    /// Optional notebook document path (such as `"heartbeat.md"` or `"%/heartbeat.md"`) that
    /// gates proactive wakes. When set and no event context is supplied, a proactive check skips
    /// without hydrating the actor or calling the model whenever this document is absent or
    /// whitespace-only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub heartbeat_doc: Option<String>,
}

fn default_max_per_day() -> u32 {
    DEFAULT_PROACTIVE_MAX_PER_DAY
}

impl ProactiveSettings {
    /// Returns default standing instructions for a notebook-backed heartbeat check on `path`.
    pub fn default_heartbeat_instructions(path: &str) -> String {
        let display = path.trim().strip_prefix("%/").unwrap_or(path.trim());
        format!(
            "Check your notebook heartbeat document `%/{display}` for any item that needs \
             action right now. If nothing needs action, decline quietly."
        )
    }

    /// Creates proactive settings checked every `every`, with no active hours and the default
    /// daily cap.
    pub fn new(every: Duration, instructions: impl Into<String>) -> Self {
        Self {
            every: Some(every),
            ..Self::on_demand(instructions)
        }
    }

    /// Creates proactive settings that are checked only when the host asks, for example when
    /// an event arrives.
    pub fn on_demand(instructions: impl Into<String>) -> Self {
        Self {
            every: None,
            instructions: instructions.into(),
            active_hours: None,
            max_per_day: DEFAULT_PROACTIVE_MAX_PER_DAY,
            heartbeat_doc: None,
        }
    }

    /// Creates proactive settings backed by a notebook heartbeat document at `path`, checked
    /// every `every`. Checks skip at zero cost when the document is absent or whitespace-only.
    pub fn from_notebook(every: Duration, path: impl Into<String>) -> Self {
        let path = path.into();
        let instructions = Self::default_heartbeat_instructions(&path);
        Self::new(every, instructions).heartbeat_doc(path)
    }

    /// Creates on-demand proactive settings backed by a notebook heartbeat document at `path`.
    /// Checks skip at zero cost when the document is absent or whitespace-only and no event
    /// context is provided.
    pub fn from_notebook_on_demand(path: impl Into<String>) -> Self {
        let path = path.into();
        let instructions = Self::default_heartbeat_instructions(&path);
        Self::on_demand(instructions).heartbeat_doc(path)
    }

    /// Gates proactive checks on the notebook document at `path`: when the document is absent or
    /// whitespace-only (and no event context is given), the check skips with zero model calls.
    pub fn heartbeat_doc(mut self, path: impl Into<String>) -> Self {
        self.heartbeat_doc = Some(path.into());
        self
    }

    /// Restricts wakes to the local hours between `start` and `end`.
    pub fn active_hours(mut self, hours: ActiveHours) -> Self {
        self.active_hours = Some(hours);
        self
    }

    /// Sets the most wakes that may start a turn per local day.
    pub fn max_per_day(mut self, max_per_day: u32) -> Self {
        self.max_per_day = max_per_day;
        self
    }

    /// Checks the interval, instructions, daily cap and active hours.
    ///
    /// # Errors
    ///
    /// Returns a message naming the field that is out of bounds.
    pub fn validate(&self) -> Result<(), String> {
        if self
            .every
            .is_some_and(|every| every < MIN_PROACTIVE_INTERVAL)
        {
            return Err("time.proactive.every must be at least 1 hour".into());
        }
        if self.instructions.trim().is_empty() {
            return Err("time.proactive.instructions must not be empty".into());
        }
        if self.max_per_day == 0 {
            return Err("time.proactive.max_per_day must be at least 1".into());
        }
        if let Some(doc) = &self.heartbeat_doc
            && doc.trim().is_empty()
        {
            return Err("time.proactive.heartbeat_doc must not be empty".into());
        }
        if let Some(hours) = &self.active_hours
            && hours.start == hours.end
        {
            return Err(
                "time.proactive.active_hours must not start and end at the same time".into(),
            );
        }
        Ok(())
    }
}

/// A window of local time of day. An `end` before `start` wraps past midnight.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActiveHours {
    /// The first minute of the window.
    pub start: ClockTime,
    /// The minute the window closes, excluded.
    pub end: ClockTime,
}

impl ActiveHours {
    /// Parses a window from two `HH:MM` times.
    ///
    /// # Errors
    ///
    /// Returns a message when either time is not a valid `HH:MM`.
    ///
    /// # Examples
    ///
    /// ```
    /// use borril_kernel::{ActiveHours, ClockTime};
    ///
    /// let hours = ActiveHours::parse("08:00", "21:00").unwrap();
    /// assert!(hours.contains(ClockTime::new(12, 30).unwrap()));
    /// assert!(!hours.contains(ClockTime::new(22, 0).unwrap()));
    /// ```
    pub fn parse(start: &str, end: &str) -> Result<Self, String> {
        Ok(Self {
            start: start.parse()?,
            end: end.parse()?,
        })
    }

    /// Returns whether a local time of day falls inside the window.
    pub fn contains(&self, time: ClockTime) -> bool {
        let (s, e, t) = (
            self.start.minute_of_day(),
            self.end.minute_of_day(),
            time.minute_of_day(),
        );
        if s <= e {
            s <= t && t < e
        } else {
            t >= s || t < e
        }
    }

    /// Returns the minutes from a local time of day until the window next opens, from 1 to
    /// 1440; a time at the start counts the next day's opening.
    ///
    /// # Examples
    ///
    /// ```
    /// use borril_kernel::{ActiveHours, ClockTime};
    ///
    /// let hours = ActiveHours::parse("08:00", "21:00").unwrap();
    /// assert_eq!(hours.minutes_until_start(ClockTime::new(22, 30).unwrap()), 570);
    /// assert_eq!(hours.minutes_until_start(ClockTime::new(7, 0).unwrap()), 60);
    /// ```
    pub fn minutes_until_start(&self, time: ClockTime) -> u16 {
        const MINUTES_PER_DAY: u16 = 24 * 60;
        let (s, t) = (self.start.minute_of_day(), time.minute_of_day());
        if s > t {
            s - t
        } else {
            MINUTES_PER_DAY - t + s
        }
    }
}

/// A local time of day with minute precision, written `HH:MM`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ClockTime {
    hour: u8,
    minute: u8,
}

impl ClockTime {
    /// Creates a time of day, or `None` when the hour or minute is out of range.
    pub fn new(hour: u8, minute: u8) -> Option<Self> {
        (hour < 24 && minute < 60).then_some(Self { hour, minute })
    }

    /// The hour, from 0 to 23.
    pub fn hour(self) -> u8 {
        self.hour
    }

    /// The minute, from 0 to 59.
    pub fn minute(self) -> u8 {
        self.minute
    }

    /// Minutes since midnight.
    pub fn minute_of_day(self) -> u16 {
        u16::from(self.hour) * 60 + u16::from(self.minute)
    }
}

impl fmt::Display for ClockTime {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:02}:{:02}", self.hour, self.minute)
    }
}

impl FromStr for ClockTime {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let invalid = || format!("invalid time of day '{s}': expected HH:MM");
        let (h, m) = s.split_once(':').ok_or_else(invalid)?;
        if h.len() != 2 || m.len() != 2 {
            return Err(invalid());
        }
        let hour: u8 = h.parse().map_err(|_| invalid())?;
        let minute: u8 = m.parse().map_err(|_| invalid())?;
        Self::new(hour, minute).ok_or_else(invalid)
    }
}

impl Serialize for ClockTime {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for ClockTime {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        raw.parse().map_err(serde::de::Error::custom)
    }
}

/// A time zone name with its UTC offset at one instant, resolved by the runtime.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ZoneOffset {
    /// The IANA zone name, such as `Europe/Berlin`, or `UTC`.
    pub name: String,
    /// The offset from UTC in minutes, east positive.
    pub utc_offset_minutes: i32,
}

impl ZoneOffset {
    /// UTC with a zero offset.
    pub fn utc() -> Self {
        Self {
            name: "UTC".into(),
            utc_offset_minutes: 0,
        }
    }
}

const WEEKDAYS: [&str; 7] = ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"];

fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let year = yoe + era * 400 + i64::from(month <= 2);
    (year, month, day)
}

const WEEKDAY_NAMES: [&str; 7] = [
    "Monday",
    "Tuesday",
    "Wednesday",
    "Thursday",
    "Friday",
    "Saturday",
    "Sunday",
];

/// What the runtime knows when a context epoch begins, for the session context frozen into it.
///
/// The kernel renders the date from `now_ms` and `zone` when the agent gets no stamps, and adds
/// the `environment` lines, such as a plugin's snapshot of the project, as they are.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EpochFacts {
    /// When the epoch begins, in milliseconds since the Unix epoch.
    pub now_ms: u64,
    /// The instance's time zone at `now_ms`.
    pub zone: ZoneOffset,
    /// Lines that describe the environment at `now_ms`.
    #[serde(default)]
    pub environment: Vec<String>,
}

/// Renders the local date, weekday, UTC offset and zone at `timestamp_ms`, without the time.
///
/// # Examples
///
/// ```
/// use borril_kernel::{ZoneOffset, render_epoch_date};
///
/// let zone = ZoneOffset { name: "Europe/Berlin".into(), utc_offset_minutes: 60 };
/// assert_eq!(
///     render_epoch_date(1_797_235_500_000, &zone),
///     "2026-12-14, a Monday, in the time zone Europe/Berlin (UTC+01:00)",
/// );
/// ```
pub fn render_epoch_date(timestamp_ms: u64, zone: &ZoneOffset) -> String {
    let local_secs = (timestamp_ms / 1000) as i64 + i64::from(zone.utc_offset_minutes) * 60;
    let days = local_secs.div_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    let weekday = WEEKDAY_NAMES[(days + 3).rem_euclid(7) as usize];
    let offset = zone.utc_offset_minutes;
    let sign = if offset < 0 { '-' } else { '+' };
    format!(
        "{year:04}-{month:02}-{day:02}, a {weekday}, in the time zone {} (UTC{sign}{:02}:{:02})",
        zone.name,
        offset.unsigned_abs() / 60,
        offset.unsigned_abs() % 60,
    )
}

/// Renders the stamp that prefixes a message which starts a turn.
///
/// The stamp gives the local date, weekday, time, UTC offset and zone at `timestamp_ms`, plus the
/// time since the last reply (`idle_since_ms`) when that is at least one minute.
///
/// # Examples
///
/// ```
/// use borril_kernel::{ZoneOffset, render_message_stamp};
///
/// let zone = ZoneOffset { name: "Europe/Berlin".into(), utc_offset_minutes: 60 };
/// let now = 1_797_235_500_000;
/// let earlier = now - (3 * 60 + 12) * 60_000;
/// assert_eq!(
///     render_message_stamp(now, &zone, Some(earlier)),
///     "[2026-12-14 Mon 09:05 +01:00 Europe/Berlin · idle 3h 12m]",
/// );
/// ```
pub fn render_message_stamp(
    timestamp_ms: u64,
    zone: &ZoneOffset,
    idle_since_ms: Option<u64>,
) -> String {
    message_stamp(timestamp_ms, zone, idle_since_ms, None)
}

pub(crate) fn message_stamp(
    timestamp_ms: u64,
    zone: &ZoneOffset,
    idle_since_ms: Option<u64>,
    previous: Option<(u64, &ZoneOffset)>,
) -> String {
    let local = |ms: u64, z: &ZoneOffset| (ms / 1000) as i64 + i64::from(z.utc_offset_minutes) * 60;
    let seconds = local(timestamp_ms, zone);
    let days = seconds.div_euclid(86_400);
    let minutes = seconds.rem_euclid(86_400) / 60;
    let changed = previous.is_some_and(|(_, z)| z != zone);
    let mut stamp = String::from("[");
    if previous.is_none_or(|(ms, z)| local(ms, z).div_euclid(86_400) != days) {
        let (year, month, day) = civil_from_days(days);
        let weekday = WEEKDAYS[(days + 3).rem_euclid(7) as usize];
        stamp.push_str(&format!("{year:04}-{month:02}-{day:02} {weekday} "));
    }
    stamp.push_str(&format!("{:02}:{:02}", minutes / 60, minutes % 60));
    if previous.is_none() || changed {
        let offset = zone.utc_offset_minutes;
        let sign = if offset < 0 { '-' } else { '+' };
        stamp.push_str(&format!(
            " {sign}{:02}:{:02} {}",
            offset.unsigned_abs() / 60,
            offset.unsigned_abs() % 60,
            zone.name
        ));
        if changed {
            stamp.push_str(" · time zone or offset changed; no action needed");
        }
    }
    if let Some(elapsed) = idle_since_ms
        .and_then(|prev| timestamp_ms.checked_sub(prev))
        .and_then(format_elapsed)
    {
        stamp.push_str(" · idle ");
        stamp.push_str(&elapsed);
    }
    stamp.push(']');
    stamp
}

fn format_elapsed(elapsed_ms: u64) -> Option<String> {
    const UNITS: [(u64, &str); 6] = [
        (365 * 1440, "y"),
        (30 * 1440, "mo"),
        (7 * 1440, "w"),
        (1440, "d"),
        (60, "h"),
        (1, "m"),
    ];
    let minutes = elapsed_ms / 60_000;
    let index = UNITS.iter().position(|(size, _)| minutes >= *size)?;
    let (size, label) = UNITS[index];
    let mut text = format!("{}{label}", minutes / size);
    if let Some(&(next, unit)) = UNITS.get(index + 1) {
        let remainder = minutes % size / next;
        if remainder > 0 {
            text.push_str(&format!(" {remainder}{unit}"));
        }
    }
    Some(text)
}

fn join_units(major: u64, major_unit: char, minor: u64, minor_unit: char) -> String {
    if minor == 0 {
        format!("{major}{major_unit}")
    } else {
        format!("{major}{major_unit} {minor}{minor_unit}")
    }
}

fn format_span(ms: u64) -> String {
    let secs = ms / 1000;
    let (hours, mins, s) = (secs / 3600, (secs / 60) % 60, secs % 60);
    if hours > 0 {
        join_units(hours, 'h', mins, 'm')
    } else if mins > 0 {
        join_units(mins, 'm', s, 's')
    } else {
        format!("{s}s")
    }
}

/// Renders the note appended to tool results while a turn has a time budget.
///
/// # Examples
///
/// ```
/// use borril_kernel::render_budget_note;
///
/// assert_eq!(render_budget_note(250_000, 600_000), "[time: 4m 10s used, 5m 50s left]");
/// ```
pub fn render_budget_note(used_ms: u64, budget_ms: u64) -> String {
    format!(
        "[time: {} used, {} left]",
        format_span(used_ms),
        format_span(budget_ms.saturating_sub(used_ms - used_ms % 1000))
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const DEC_14_2026_0805_UTC: u64 = 1_797_235_500_000;

    fn zone(name: &str, offset: i32) -> ZoneOffset {
        ZoneOffset {
            name: name.into(),
            utc_offset_minutes: offset,
        }
    }

    #[test]
    fn first_message_has_no_elapsed_part() {
        assert_eq!(
            render_message_stamp(DEC_14_2026_0805_UTC, &ZoneOffset::utc(), None),
            "[2026-12-14 Mon 08:05 +00:00 UTC]"
        );
    }

    #[test]
    fn elapsed_under_a_minute_is_omitted() {
        let now = DEC_14_2026_0805_UTC;
        assert_eq!(
            render_message_stamp(now, &ZoneOffset::utc(), Some(now - 59_999)),
            "[2026-12-14 Mon 08:05 +00:00 UTC]"
        );
        assert_eq!(
            render_message_stamp(now, &ZoneOffset::utc(), Some(now + 5_000)),
            "[2026-12-14 Mon 08:05 +00:00 UTC]"
        );
    }

    #[test]
    fn elapsed_formats_by_magnitude() {
        let now = DEC_14_2026_0805_UTC;
        let cases = [
            (60_000, "1m"),
            (59 * 60_000, "59m"),
            (3_600_000, "1h"),
            ((3 * 60 + 12) * 60_000, "3h 12m"),
            (86_400_000, "1d"),
            ((2 * 24 + 5) * 3_600_000 + 7 * 60_000, "2d 5h"),
            (7 * 86_400_000, "1w"),
            (9 * 86_400_000 + 3_600_000, "1w 2d"),
            (38 * 86_400_000, "1mo 1w"),
            (400 * 86_400_000, "1y 1mo"),
        ];
        for (elapsed, text) in cases {
            assert_eq!(
                render_message_stamp(now, &ZoneOffset::utc(), Some(now - elapsed)),
                format!("[2026-12-14 Mon 08:05 +00:00 UTC · idle {text}]")
            );
        }
    }

    #[test]
    fn offsets_shift_the_local_date_and_weekday() {
        let now = DEC_14_2026_0805_UTC;
        assert_eq!(
            render_message_stamp(now, &zone("Europe/Berlin", 60), None),
            "[2026-12-14 Mon 09:05 +01:00 Europe/Berlin]"
        );
        assert_eq!(
            render_message_stamp(now, &zone("America/St_Johns", -210), None),
            "[2026-12-14 Mon 04:35 -03:30 America/St_Johns]"
        );
        assert_eq!(
            render_message_stamp(now, &zone("Pacific/Honolulu", -600), None),
            "[2026-12-13 Sun 22:05 -10:00 Pacific/Honolulu]"
        );
        assert_eq!(
            render_message_stamp(now + 16 * 3_600_000, &zone("Asia/Kathmandu", 345), None),
            "[2026-12-15 Tue 05:50 +05:45 Asia/Kathmandu]"
        );
    }

    #[test]
    fn dst_offsets_come_from_the_caller() {
        let summer = 1_782_018_000_000;
        assert_eq!(
            render_message_stamp(summer, &zone("Europe/Berlin", 120), None),
            "[2026-06-21 Sun 07:00 +02:00 Europe/Berlin]"
        );
        assert_eq!(
            render_message_stamp(summer, &zone("America/New_York", -240), None),
            "[2026-06-21 Sun 01:00 -04:00 America/New_York]"
        );
    }

    #[test]
    fn dates_before_the_epoch_and_leap_days() {
        assert_eq!(
            render_message_stamp(0, &zone("America/New_York", -300), None),
            "[1969-12-31 Wed 19:00 -05:00 America/New_York]"
        );
        assert_eq!(
            render_message_stamp(1_709_164_800_000, &ZoneOffset::utc(), None),
            "[2024-02-29 Thu 00:00 +00:00 UTC]"
        );
    }

    #[test]
    fn budget_notes_count_whole_seconds() {
        assert_eq!(render_budget_note(0, 600_000), "[time: 0s used, 10m left]");
        assert_eq!(
            render_budget_note(1_999, 60_000),
            "[time: 1s used, 59s left]"
        );
        assert_eq!(
            render_budget_note(700_000, 600_000),
            "[time: 11m 40s used, 0s left]"
        );
        assert_eq!(
            render_budget_note(3_660_000, 7_200_000),
            "[time: 1h 1m used, 59m left]"
        );
    }

    #[test]
    fn clock_times_parse_strictly() {
        assert_eq!("08:00".parse::<ClockTime>().unwrap().to_string(), "08:00");
        for bad in ["8:00", "24:00", "12:60", "1200", "aa:bb", ""] {
            assert!(bad.parse::<ClockTime>().is_err(), "{bad}");
        }
    }

    #[test]
    fn active_hours_wrap_past_midnight() {
        let night = ActiveHours::parse("22:00", "06:00").unwrap();
        assert!(night.contains("23:30".parse().unwrap()));
        assert!(night.contains("05:59".parse().unwrap()));
        assert!(!night.contains("06:00".parse().unwrap()));
        assert!(!night.contains("12:00".parse().unwrap()));
        assert_eq!(night.minutes_until_start("12:00".parse().unwrap()), 600);
        assert_eq!(night.minutes_until_start("23:30".parse().unwrap()), 1350);
        assert_eq!(night.minutes_until_start("22:00".parse().unwrap()), 1440);
    }

    #[test]
    fn settings_validate_bounds() {
        assert!(TimeSettings::default().validate().is_ok());
        let short = ProactiveSettings::new(Duration::from_secs(1800), "check in");
        assert!(
            TimeSettings {
                proactive: Some(short),
                ..TimeSettings::default()
            }
            .validate()
            .unwrap_err()
            .contains("1 hour")
        );
        assert!(ProactiveSettings::on_demand("check in").validate().is_ok());
        assert!(ProactiveSettings::on_demand(" ").validate().is_err());
        let empty = ProactiveSettings::new(Duration::from_secs(7200), " ");
        assert!(empty.validate().is_err());
        assert!(
            ProactiveSettings::new(Duration::from_secs(7200), "x")
                .max_per_day(0)
                .validate()
                .is_err()
        );
        assert!(
            TimeSettings {
                turn_budget: Some(Duration::from_millis(10)),
                ..TimeSettings::default()
            }
            .validate()
            .is_err()
        );
    }
}
