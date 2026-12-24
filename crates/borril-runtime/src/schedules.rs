use crate::context::ActorContext;
use crate::proactive::{PROACTIVE_SCHEDULE_PREFIX, is_proactive_schedule};
use crate::runtime::{BorrilRuntime, RuntimeError, RuntimeInner};
use crate::store::{BorrilStore, DueSchedule, Schedule, ScheduleCreator, ScheduleKind, StoreError};
use crate::time::now_epoch_ms;
use crate::tools::ToolHandler;
use async_trait::async_trait;
use borril_kernel::{
    ConcurrencyClass, Envelope, FailureCode, InstanceId, SenderRef, ToolExecutionOutcome, ToolSpec,
    TrustLevel, TurnOutcome,
};
use futures::stream::{self, StreamExt};
use serde_json::{Value, json};
use std::sync::Weak;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use uuid::Uuid;

pub use crate::builtins::{CANCEL_SCHEDULE_TOOL, LIST_SCHEDULES_TOOL, SCHEDULE_WAKEUP_TOOL};

/// Latest time a schedule may fire, 9999-12-31T23:59:59.999Z in milliseconds since the epoch.
pub const MAX_SCHEDULE_TIME_MS: u64 = 253_402_300_799_999;
/// Shortest interval a host may give a repeating schedule.
pub const MIN_SCHEDULE_INTERVAL: Duration = Duration::from_secs(1);
/// Default cap on the schedules an agent may hold active at once.
pub const DEFAULT_MAX_AGENT_SCHEDULES: usize = 32;
/// Default minimum delay of a wake-up an agent schedules for itself.
pub const DEFAULT_MIN_AGENT_SCHEDULE_DELAY: Duration = Duration::from_secs(60);

/// How many times a one-off schedule whose turn failed is fired again.
pub const ONE_OFF_SCHEDULE_RETRIES: u64 = 3;
/// Delay before the first retry of a failed one-off schedule. Each later retry waits twice as long.
pub const ONE_OFF_SCHEDULE_RETRY_DELAY: Duration = Duration::from_secs(60);

const CAPPED_FIRING_MIN_DELAY: Duration = Duration::from_secs(60);
const CAPPED_FIRING_MAX_DELAY: Duration = Duration::from_secs(60 * 60);
const MAX_AGENT_MESSAGE_CHARS: usize = 4_000;
const SCHEDULED_TURN_PREFIX: &str = "turn_sched_";
const SCHEDULED_KEY_PREFIX: &str = "sched:";

/// Returns whether a turn was started by a schedule, including wake-ups the agent set itself.
///
/// # Examples
///
/// ```
/// use borril_runtime::is_scheduled_turn;
///
/// assert!(is_scheduled_turn("turn_sched_sch_0c4f_1"));
/// assert!(!is_scheduled_turn("turn_0c4f"));
/// ```
pub fn is_scheduled_turn(turn_id: &str) -> bool {
    turn_id.starts_with(SCHEDULED_TURN_PREFIX)
}

/// Returns whether the runtime uses this kind of idempotency key for its own messages.
///
/// The firings of a schedule and the messages of a proactive check carry such keys. A message
/// sent under one would take the place of that firing, so refuse them from callers you don't
/// trust.
///
/// # Examples
///
/// ```
/// use borril_runtime::is_reserved_idempotency_key;
///
/// assert!(is_reserved_idempotency_key("sched:sch_0c4f:1"));
/// assert!(!is_reserved_idempotency_key("order-7"));
/// ```
pub fn is_reserved_idempotency_key(key: &str) -> bool {
    key.starts_with(SCHEDULED_KEY_PREFIX) || key.starts_with(PROACTIVE_SCHEDULE_PREFIX)
}

const SWEEP_PAGE_SIZE: usize = 64;
pub(crate) const MAX_CONCURRENT_WAKES: usize = 4;

/// When a one-off schedule fires: at an absolute time, or after a delay from now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScheduleAt {
    /// Milliseconds since the Unix epoch.
    EpochMs(u64),
    /// A delay measured from the moment the schedule is created.
    After(Duration),
}

impl ScheduleAt {
    /// Resolves the firing time in milliseconds since the Unix epoch, relative to `now_ms`.
    pub fn resolve(self, now_ms: u64) -> u64 {
        match self {
            Self::EpochMs(at) => at,
            Self::After(delay) => now_ms.saturating_add(duration_ms(delay)),
        }
    }
}

impl From<Duration> for ScheduleAt {
    fn from(delay: Duration) -> Self {
        Self::After(delay)
    }
}

impl From<SystemTime> for ScheduleAt {
    fn from(at: SystemTime) -> Self {
        Self::EpochMs(
            at.duration_since(UNIX_EPOCH)
                .map(duration_ms)
                .unwrap_or_default(),
        )
    }
}

/// A schedule for the host to create with [`BorrilRuntime::create_schedule`].
#[derive(Clone, Debug, PartialEq)]
pub struct NewSchedule {
    /// First firing, in milliseconds since the Unix epoch.
    pub first_fire_at_ms: u64,
    /// Repeat interval, or `None` for a one-off schedule.
    pub interval: Option<Duration>,
    /// Port that receives the message. Defaults to the template's first port.
    pub port_id: Option<String>,
    /// Message payload, as passed to a dispatch.
    pub payload: Value,
}

fn duration_ms(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

fn new_schedule_id() -> String {
    format!("sch_{}", Uuid::new_v4().simple())
}

fn turn_id_for_dispatch(dispatch_id: &str) -> String {
    format!("turn_{}", dispatch_id.replace(':', "_"))
}

pub(crate) struct ScheduleRetry {
    schedule_id: String,
    dispatch_id: String,
    next_fire_at_ms: u64,
}

impl ScheduleRetry {
    pub(crate) async fn apply(self, store: &dyn BorrilStore) {
        match store
            .rearm_failed_schedule(
                &self.schedule_id,
                &self.dispatch_id,
                self.next_fire_at_ms,
                ONE_OFF_SCHEDULE_RETRIES + 1,
            )
            .await
        {
            Ok(true) => tracing::info!(
                schedule_id = %self.schedule_id,
                retry_at_ms = self.next_fire_at_ms,
                "scheduled turn failed; firing it again later"
            ),
            Ok(false) => {}
            Err(error) => {
                tracing::warn!(%error, schedule_id = %self.schedule_id, "failed scheduled turn not re-armed");
            }
        }
    }
}

pub(crate) fn retry_for_failed_turn(
    turn_id: &str,
    outcome: &TurnOutcome,
    now_ms: u64,
) -> Option<ScheduleRetry> {
    let TurnOutcome::Failed { code, .. } = outcome else {
        return None;
    };
    if matches!(
        code,
        FailureCode::Cancelled
            | FailureCode::UnknownPort
            | FailureCode::GuardrailHalted
            | FailureCode::ContentFiltered
            | FailureCode::PoisonMessage
            | FailureCode::RecoveryRequired
    ) {
        return None;
    }
    let (schedule_id, fire_count) = turn_id
        .strip_prefix(SCHEDULED_TURN_PREFIX)?
        .rsplit_once('_')?;
    let fire_count: u64 = fire_count.parse().ok()?;
    if schedule_id.is_empty() || fire_count == 0 || fire_count > ONE_OFF_SCHEDULE_RETRIES {
        return None;
    }
    let delay =
        duration_ms(ONE_OFF_SCHEDULE_RETRY_DELAY).saturating_mul(1 << (fire_count - 1).min(16));
    Some(ScheduleRetry {
        schedule_id: schedule_id.to_string(),
        dispatch_id: format!("{SCHEDULED_KEY_PREFIX}{schedule_id}:{fire_count}"),
        next_fire_at_ms: now_ms.saturating_add(delay),
    })
}

impl BorrilRuntime {
    /// Creates a durable schedule that delivers `schedule.payload` to the instance's mailbox.
    ///
    /// The schedule survives restarts and wakes the instance from hibernation when it fires.
    /// A firing that arrives while a turn is running queues like any other dispatch. Without a
    /// port, it goes to the first port of the template the instance runs under: its loaded
    /// registration while it is loaded, the newest otherwise.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError::UnknownTemplate`] if the instance's template is not registered,
    /// [`RuntimeError::Validation`] if a repeat interval is shorter than
    /// [`MIN_SCHEDULE_INTERVAL`] or a time passes [`MAX_SCHEDULE_TIME_MS`], and [`RuntimeError::Store`] if the store rejects the write.
    pub async fn create_schedule(
        &self,
        instance_id: &InstanceId,
        schedule: NewSchedule,
    ) -> Result<Schedule, RuntimeError> {
        if schedule.first_fire_at_ms > MAX_SCHEDULE_TIME_MS
            || schedule
                .interval
                .is_some_and(|interval| duration_ms(interval) > MAX_SCHEDULE_TIME_MS)
        {
            return Err(RuntimeError::Validation(format!(
                "schedule times must not pass {}",
                format_rfc3339(MAX_SCHEDULE_TIME_MS)
            )));
        }
        if let Some(interval) = schedule.interval
            && interval < MIN_SCHEDULE_INTERVAL
        {
            return Err(RuntimeError::Validation(format!(
                "schedule interval must be at least {}ms",
                MIN_SCHEDULE_INTERVAL.as_millis()
            )));
        }
        let default_port = self
            .inner()
            .default_port_for_instance(instance_id)
            .await
            .ok_or_else(|| RuntimeError::UnknownTemplate(instance_id.template_id.clone()))?;
        let record = Schedule {
            schedule_id: new_schedule_id(),
            instance_id: instance_id.canonical(),
            kind: if schedule.interval.is_some() {
                ScheduleKind::Every
            } else {
                ScheduleKind::Once
            },
            next_fire_at_ms: Some(schedule.first_fire_at_ms),
            interval_ms: schedule.interval.map(duration_ms),
            port_id: schedule.port_id.unwrap_or(default_port),
            message: self.inner().hygiene.mask_value(schedule.payload),
            created_by: ScheduleCreator::Host,
            fire_count: 0,
            last_dispatch_id: None,
            cancelled_at_ms: None,
            created_at_ms: now_epoch_ms(),
        };
        self.inner()
            .admitted(instance_id, || async {
                Ok(self.store().create_schedule(&record, None, None).await?)
            })
            .await?;
        Ok(record)
    }

    /// Lists the instance's active schedules, soonest first.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError::Store`] if the store cannot be read.
    pub async fn schedules(&self, instance_id: &InstanceId) -> Result<Vec<Schedule>, RuntimeError> {
        let mut schedules = self.store().list_schedules(instance_id).await?;
        schedules.retain(|s| !is_proactive_schedule(&s.schedule_id));
        Ok(schedules)
    }

    /// Cancels one of the instance's schedules so it never fires again.
    ///
    /// Returns `false` if no active schedule with that ID belongs to the instance.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError::Store`] if the store rejects the write.
    pub async fn cancel_schedule(
        &self,
        instance_id: &InstanceId,
        schedule_id: &str,
    ) -> Result<bool, RuntimeError> {
        Ok(self
            .store()
            .cancel_schedule(instance_id, schedule_id, None, now_epoch_ms())
            .await?)
    }

    #[doc(hidden)]
    pub async fn sweep_schedules_at(&self, now_ms: u64) -> usize {
        let inner = self.inner();
        if inner.is_shutting_down() {
            return 0;
        }
        let due = match inner
            .store
            .take_due_schedules(now_ms, SWEEP_PAGE_SIZE)
            .await
        {
            Ok(due) => due,
            Err(error) => {
                tracing::warn!(%error, "schedule sweep failed");
                return 0;
            }
        };
        stream::iter(due)
            .map(|firing| async move {
                if is_proactive_schedule(&firing.schedule_id) {
                    inner.deliver_proactive_firing(firing, now_ms).await;
                    false
                } else {
                    deliver_firing(inner, firing).await
                }
            })
            .buffer_unordered(MAX_CONCURRENT_WAKES)
            .filter(|delivered| std::future::ready(*delivered))
            .count()
            .await
    }
}

async fn deliver_firing(inner: &std::sync::Arc<RuntimeInner>, firing: DueSchedule) -> bool {
    let envelope = inner.hygiene.mask_envelope(Envelope {
        turn_id: turn_id_for_dispatch(&firing.dispatch_id),
        port_id: firing.port_id.clone(),
        sender: SenderRef::Host,
        payload: firing.message.clone(),
        attachments: Vec::new(),
        host_truth: None,
        timestamp_ms: now_epoch_ms(),
        preamble: Vec::new(),
        provenance: borril_kernel::Provenance {
            wake: true,
            ..Default::default()
        },
    });
    let now_ms = now_epoch_ms();
    if let Err(error) = inner.check_daily_spend(&firing.instance_id, now_ms).await {
        if let RuntimeError::DailySpendLimitReached { resets_in_ms, .. } = &error {
            tracing::warn!(%error, schedule_id = %firing.schedule_id, "schedule firing held back by the daily spend cap");
            defer_capped_firing(inner, &firing, now_ms, *resets_in_ms).await;
        } else {
            tracing::warn!(%error, schedule_id = %firing.schedule_id, "schedule firing not delivered");
        }
        return false;
    }
    let enqueued = inner
        .admitted(&firing.instance_id, || async {
            if inner
                .store
                .get_schedule(&firing.schedule_id)
                .await?
                .is_none()
            {
                return Err(RuntimeError::NotFound(firing.instance_id.canonical()));
            }
            Ok(inner
                .store
                .enqueue_mailbox(&firing.instance_id, &envelope, Some(&firing.dispatch_id))
                .await?)
        })
        .await;
    match enqueued {
        Ok(_) => {}
        Err(RuntimeError::Deleting(_) | RuntimeError::NotFound(_)) => {
            tracing::debug!(schedule_id = %firing.schedule_id, "schedule firing dropped for a deleted instance");
            return false;
        }
        Err(RuntimeError::Store(StoreError::IdempotencyConflict { .. })) => {
            tracing::warn!(
                schedule_id = %firing.schedule_id,
                dispatch_id = %firing.dispatch_id,
                "schedule firing collided with a different message under its dispatch id"
            );
        }
        Err(error) => {
            tracing::warn!(%error, schedule_id = %firing.schedule_id, "schedule firing not delivered");
            return false;
        }
    }
    if let Err(error) = inner
        .store
        .ack_schedule_dispatch(&firing.schedule_id, &firing.dispatch_id)
        .await
    {
        tracing::warn!(%error, schedule_id = %firing.schedule_id, "schedule firing not acknowledged");
    }
    let _ = inner.wake_instance(&firing.instance_id).await;
    true
}

async fn defer_capped_firing(
    inner: &std::sync::Arc<RuntimeInner>,
    firing: &DueSchedule,
    now_ms: u64,
    resets_in_ms: u64,
) {
    let retry_at_ms = now_ms.saturating_add(resets_in_ms.clamp(
        duration_ms(CAPPED_FIRING_MIN_DELAY),
        duration_ms(CAPPED_FIRING_MAX_DELAY),
    ));
    match inner
        .store
        .defer_schedule_firing(&firing.schedule_id, &firing.dispatch_id, retry_at_ms)
        .await
    {
        Ok(true) => {
            tracing::info!(schedule_id = %firing.schedule_id, retry_at_ms, "one-off schedule firing deferred until the daily spend cap allows it");
            return;
        }
        Ok(false) => {}
        Err(error) => {
            tracing::warn!(%error, schedule_id = %firing.schedule_id, "capped firing not deferred");
            return;
        }
    }
    if let Err(error) = inner
        .store
        .ack_schedule_dispatch(&firing.schedule_id, &firing.dispatch_id)
        .await
    {
        tracing::warn!(%error, schedule_id = %firing.schedule_id, "skipped firing not acknowledged");
    }
}

/// Returns the tool specs of the built-in scheduling tools an agent gets with `TimeSettings::scheduling` set.
pub fn scheduling_tool_specs() -> Vec<ToolSpec> {
    vec![
        ToolSpec {
            name: SCHEDULE_WAKEUP_TOOL.into(),
            description: "Schedule a message to yourself that starts a new turn later, even if \
                the conversation is idle. Use it to follow up, check back on a long-running job, \
                or continue a task after a pause. Give either `delay_seconds` or `at`. The message \
                should say what to do when you wake up."
                .into(),
            params_schema: json!({
                "type": "object",
                "properties": {
                    "message": {
                        "type": "string",
                        "description": "What to do when the wake-up fires, written to your future self."
                    },
                    "delay_seconds": {
                        "type": "integer",
                        "minimum": 1,
                        "description": "Seconds from now until the wake-up fires."
                    },
                    "at": {
                        "type": "string",
                        "description": "RFC 3339 time at which the wake-up fires, such as 2026-05-01T09:30:00Z."
                    }
                },
                "required": ["message"]
            }),
            concurrency: ConcurrencyClass::Exclusive,
            trust: TrustLevel::Trusted,
            deferred: false,
        },
        ToolSpec {
            name: LIST_SCHEDULES_TOOL.into(),
            description: "List your active schedules: wake-ups you set and schedules the \
                application set for you."
                .into(),
            params_schema: json!({ "type": "object", "properties": {} }),
            concurrency: ConcurrencyClass::ReadOnlyParallel,
            trust: TrustLevel::Trusted,
            deferred: false,
        },
        ToolSpec {
            name: CANCEL_SCHEDULE_TOOL.into(),
            description: "Cancel a wake-up you scheduled, by the `schedule_id` that \
                `schedule_wakeup` or `list_schedules` returned."
                .into(),
            params_schema: json!({
                "type": "object",
                "properties": {
                    "schedule_id": {
                        "type": "string",
                        "description": "ID of the schedule to cancel."
                    }
                },
                "required": ["schedule_id"]
            }),
            concurrency: ConcurrencyClass::Exclusive,
            trust: TrustLevel::Trusted,
            deferred: false,
        },
    ]
}

#[derive(Clone, Copy)]
enum SchedulingOp {
    Wakeup,
    List,
    Cancel,
}

pub(crate) struct SchedulingToolHandler {
    runtime: Weak<RuntimeInner>,
    op: SchedulingOp,
}

impl SchedulingToolHandler {
    pub(crate) fn all(runtime: Weak<RuntimeInner>) -> Vec<(&'static str, Self)> {
        vec![
            (
                SCHEDULE_WAKEUP_TOOL,
                Self {
                    runtime: runtime.clone(),
                    op: SchedulingOp::Wakeup,
                },
            ),
            (
                LIST_SCHEDULES_TOOL,
                Self {
                    runtime: runtime.clone(),
                    op: SchedulingOp::List,
                },
            ),
            (
                CANCEL_SCHEDULE_TOOL,
                Self {
                    runtime,
                    op: SchedulingOp::Cancel,
                },
            ),
        ]
    }
}

fn tool_ok(content: Value) -> ToolExecutionOutcome {
    let raw_byte_len = content.to_string().len();
    ToolExecutionOutcome::Ok {
        details: None,
        content,
        raw_byte_len,
        profile_patch: None,
        trust: TrustLevel::Trusted,
        attachments: Vec::new(),
    }
}

fn tool_err(message: impl Into<String>) -> ToolExecutionOutcome {
    ToolExecutionOutcome::Error {
        message: message.into(),
    }
}

#[async_trait]
impl ToolHandler for SchedulingToolHandler {
    async fn execute(
        &self,
        ctx: &ActorContext,
        args: Value,
        _approved: bool,
    ) -> ToolExecutionOutcome {
        let Some(inner) = self.runtime.upgrade() else {
            return tool_err("the runtime is shutting down");
        };
        if ctx.depth > 0 {
            return tool_err("only the top-level agent can use schedules");
        }
        let now_ms = now_epoch_ms();
        match self.op {
            SchedulingOp::Wakeup => schedule_wakeup(&inner, ctx, &args, now_ms).await,
            SchedulingOp::List => match inner.store.list_schedules(&ctx.instance_id).await {
                Ok(schedules) => tool_ok(json!({
                    "now": format_rfc3339(now_ms),
                    "schedules": schedules
                        .iter()
                        .filter(|s| !is_proactive_schedule(&s.schedule_id))
                        .map(|s| describe_schedule(s, now_ms))
                        .collect::<Vec<_>>(),
                })),
                Err(error) => tool_err(format!("could not list schedules: {error}")),
            },
            SchedulingOp::Cancel => cancel_own_schedule(&inner, ctx, &args, now_ms).await,
        }
    }
}

async fn schedule_wakeup(
    inner: &RuntimeInner,
    ctx: &ActorContext,
    args: &Value,
    now_ms: u64,
) -> ToolExecutionOutcome {
    let message = args
        .get("message")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or_default();
    if message.is_empty() {
        return tool_err("`message` is required");
    }
    let message = inner.hygiene.mask_str(message);
    if message.chars().count() > MAX_AGENT_MESSAGE_CHARS {
        return tool_err(format!(
            "`message` must be at most {MAX_AGENT_MESSAGE_CHARS} characters"
        ));
    }
    let delay = args.get("delay_seconds").filter(|v| !v.is_null());
    let at = args.get("at").filter(|v| !v.is_null());
    let fire_at_ms = match (delay, at) {
        (Some(_), Some(_)) => return tool_err("give either `delay_seconds` or `at`, not both"),
        (None, None) => return tool_err("give `delay_seconds` or `at`"),
        (Some(delay), None) => match delay.as_f64() {
            Some(seconds) if seconds.is_finite() && seconds >= 0.0 => {
                now_ms.saturating_add((seconds * 1000.0).min(u64::MAX as f64) as u64)
            }
            _ => return tool_err("`delay_seconds` must be a non-negative number"),
        },
        (None, Some(at)) => match at.as_str().and_then(parse_rfc3339_ms) {
            Some(at_ms) => at_ms,
            None => {
                return tool_err(
                    "`at` must be an RFC 3339 time with an offset, such as 2026-05-01T09:30:00Z",
                );
            }
        },
    };
    if fire_at_ms > MAX_SCHEDULE_TIME_MS {
        return tool_err(format!(
            "a wake-up must not be later than {}",
            format_rfc3339(MAX_SCHEDULE_TIME_MS)
        ));
    }
    let config = inner.config_snapshot();
    let min_delay_ms = duration_ms(config.min_agent_schedule_delay);
    if fire_at_ms < now_ms.saturating_add(min_delay_ms) {
        return tool_err(format!(
            "a wake-up must be at least {} seconds in the future (now is {})",
            config.min_agent_schedule_delay.as_secs(),
            format_rfc3339(now_ms)
        ));
    }
    let Some(port_id) = inner.default_port_for_instance(&ctx.instance_id).await else {
        return tool_err("this agent's template is not registered");
    };
    let schedule_id = new_schedule_id();
    let record = Schedule {
        schedule_id: schedule_id.clone(),
        instance_id: ctx.instance_id.canonical(),
        kind: ScheduleKind::Once,
        next_fire_at_ms: Some(fire_at_ms),
        interval_ms: None,
        port_id,
        message: json!({
            "message": format!("Scheduled wake-up {schedule_id} that you set: {message}")
        }),
        created_by: ScheduleCreator::Agent,
        fire_count: 0,
        last_dispatch_id: None,
        cancelled_at_ms: None,
        created_at_ms: now_ms,
    };
    match inner
        .store
        .create_schedule(&record, Some(ctx.fence), Some(config.max_agent_schedules))
        .await
    {
        Ok(()) => tool_ok(json!({
            "schedule_id": schedule_id,
            "fires_at": format_rfc3339(fire_at_ms),
            "fires_in_seconds": fire_at_ms.saturating_sub(now_ms) / 1000,
        })),
        Err(StoreError::ScheduleLimit { limit, .. }) => tool_err(format!(
            "you already have {limit} active wake-ups; cancel one with `{CANCEL_SCHEDULE_TOOL}` first"
        )),
        Err(error) => tool_err(format!("could not schedule the wake-up: {error}")),
    }
}

async fn cancel_own_schedule(
    inner: &RuntimeInner,
    ctx: &ActorContext,
    args: &Value,
    now_ms: u64,
) -> ToolExecutionOutcome {
    let Some(schedule_id) = args
        .get("schedule_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|id| !id.is_empty())
    else {
        return tool_err("`schedule_id` is required");
    };
    let schedules = match inner.store.list_schedules(&ctx.instance_id).await {
        Ok(schedules) => schedules,
        Err(error) => return tool_err(format!("could not read schedules: {error}")),
    };
    match schedules.iter().find(|s| s.schedule_id == schedule_id) {
        None => return tool_err(format!("no active schedule '{schedule_id}'")),
        Some(s) if s.created_by != ScheduleCreator::Agent => {
            return tool_err(format!(
                "schedule '{schedule_id}' was set by the application and only it can cancel it"
            ));
        }
        Some(_) => {}
    }
    match inner
        .store
        .cancel_schedule(&ctx.instance_id, schedule_id, Some(ctx.fence), now_ms)
        .await
    {
        Ok(true) => tool_ok(json!({ "schedule_id": schedule_id, "cancelled": true })),
        Ok(false) => tool_err(format!("no active schedule '{schedule_id}'")),
        Err(error) => tool_err(format!("could not cancel the schedule: {error}")),
    }
}

fn describe_schedule(schedule: &Schedule, now_ms: u64) -> Value {
    let message = match &schedule.message {
        Value::Object(map) if map.len() == 1 => map
            .values()
            .next()
            .and_then(Value::as_str)
            .map(|s| Value::String(s.to_string()))
            .unwrap_or_else(|| schedule.message.clone()),
        other => other.clone(),
    };
    let mut out = json!({
        "schedule_id": schedule.schedule_id,
        "kind": schedule.kind.as_str(),
        "created_by": schedule.created_by.as_str(),
        "message": message,
    });
    if let Some(next) = schedule.next_fire_at_ms {
        out["fires_at"] = json!(format_rfc3339(next));
        out["fires_in_seconds"] = json!(next.saturating_sub(now_ms) / 1000);
    }
    if let Some(interval) = schedule.interval_ms {
        out["every_seconds"] = json!(interval / 1000);
    }
    out
}

fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let m = i64::from(month);
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + i64::from(day) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let year = yoe + era * 400 + i64::from(month <= 2);
    (year, month, day)
}

fn days_in_month(year: i64, month: u32) -> u32 {
    match month {
        2 if (year % 4 == 0 && year % 100 != 0) || year % 400 == 0 => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

/// Formats milliseconds since the Unix epoch as an RFC 3339 UTC time with second precision.
pub fn format_rfc3339(epoch_ms: u64) -> String {
    let secs = (epoch_ms / 1000) as i64;
    let (year, month, day) = civil_from_days(secs.div_euclid(86_400));
    let rem = secs.rem_euclid(86_400);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        rem / 3600,
        (rem % 3600) / 60,
        rem % 60
    )
}

/// Parses an RFC 3339 time with a `Z` or numeric offset into milliseconds since the Unix epoch.
///
/// Returns `None` for malformed input or a time before the epoch.
pub fn parse_rfc3339_ms(input: &str) -> Option<u64> {
    let s = input.trim();
    let bytes = s.as_bytes();
    if bytes.len() < 20 || !s.is_ascii() {
        return None;
    }
    let num = |range: std::ops::Range<usize>| -> Option<u32> {
        let part = s.get(range)?;
        part.bytes()
            .all(|b| b.is_ascii_digit())
            .then(|| part.parse().ok())?
    };
    if bytes[4] != b'-' || bytes[7] != b'-' || !matches!(bytes[10], b'T' | b't' | b' ') {
        return None;
    }
    if bytes[13] != b':' || bytes[16] != b':' {
        return None;
    }
    let year = i64::from(num(0..4)?);
    let month = num(5..7)?;
    let day = num(8..10)?;
    let hour = num(11..13)?;
    let minute = num(14..16)?;
    let second = num(17..19)?;
    if !(1..=12).contains(&month)
        || day == 0
        || day > days_in_month(year, month)
        || hour > 23
        || minute > 59
        || second > 60
    {
        return None;
    }
    let mut idx = 19;
    let mut millis = 0u64;
    if bytes.get(idx) == Some(&b'.') {
        idx += 1;
        let start = idx;
        while idx < bytes.len() && bytes[idx].is_ascii_digit() {
            idx += 1;
        }
        if idx == start {
            return None;
        }
        let frac = &s[start..idx.min(start + 3)];
        millis = frac.parse::<u64>().ok()? * 10u64.pow(3 - frac.len() as u32);
    }
    let offset_secs: i64 = match &s[idx..] {
        "Z" | "z" => 0,
        tz if tz.len() == 6
            && matches!(tz.as_bytes()[0], b'+' | b'-')
            && tz.as_bytes()[3] == b':' =>
        {
            let hours = i64::from(num(idx + 1..idx + 3)?);
            let minutes = i64::from(num(idx + 4..idx + 6)?);
            if hours > 23 || minutes > 59 {
                return None;
            }
            let sign = if tz.as_bytes()[0] == b'-' { -1 } else { 1 };
            sign * (hours * 3600 + minutes * 60)
        }
        _ => return None,
    };
    let days = days_from_civil(year, month, day);
    let secs =
        days * 86_400 + i64::from(hour) * 3600 + i64::from(minute) * 60 + i64::from(second.min(59))
            - offset_secs;
    u64::try_from(secs).ok().map(|secs| secs * 1000 + millis)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rfc3339_round_trips_and_honours_offsets() {
        let ms = parse_rfc3339_ms("2026-05-01T09:30:00Z").unwrap();
        assert_eq!(format_rfc3339(ms), "2026-05-01T09:30:00Z");
        assert_eq!(
            parse_rfc3339_ms("2026-05-01T11:30:00.250+02:00").unwrap(),
            ms + 250
        );
        assert_eq!(parse_rfc3339_ms("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(format_rfc3339(951_782_400_000), "2000-02-29T00:00:00Z");
        for bad in [
            "2026-05-01",
            "2026-02-30T00:00:00Z",
            "2026-05-01T09:30:00",
            "2026-05-01T25:00:00Z",
            "1969-12-31T23:59:59Z",
            "2026-05-01T09:30:00+0200",
        ] {
            assert_eq!(parse_rfc3339_ms(bad), None, "{bad}");
        }
    }
}
