use crate::actor::ActorCommand;
use crate::runtime::{BorrilRuntime, RuntimeError, RuntimeInner};
use crate::store::{
    DueSchedule, ProactiveEventRecord, Schedule, ScheduleCreator, ScheduleKind, StoreError,
    TRACE_PROACTIVE_CHECK, TraceRecord,
};
use crate::stream::{FenceScrubber, collect_provider_stream};
use crate::time::now_epoch_ms;
use crate::time::zone_offset_at;
use borril_kernel::{
    ClockTime, Envelope, HostEvent, InstanceId, PendingInteraction, ProactiveSettings,
    ProjectedRequest, ReasoningEffort, SenderRef, StopReason, TemplateSpec, TokenUsage,
    TurnOutcome, ZoneOffset,
};
use borril_providers::{
    CacheRetention, ModelProvider, PricingRegistry, ProviderRequestOverrides, SessionConfig,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex as StdMutex};
use tokio::sync::{broadcast, oneshot};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

const PROACTIVE_TURN_PREFIX: &str = "turn_proactive_";
pub(crate) const PROACTIVE_SCHEDULE_PREFIX: &str = "proactive:";
const PROACTIVE_CHECK_PREFIX: &str = "proactive_check_";
const RECOVERY_PAGE_SIZE: usize = 256;
const MAX_PROACTIVE_MESSAGE_CHARS: usize = 4_000;
/// Longest event context, in characters, that a host may pass to a proactive check.
pub const MAX_PROACTIVE_CONTEXT_CHARS: usize = 4_000;
const MS_PER_DAY: i64 = 86_400_000;
/// Most output tokens a proactive check may use for its decision.
pub const PROACTIVE_CHECK_MAX_OUTPUT_TOKENS: u32 = 512;

/// Returns whether a turn was started by a proactive wake.
///
/// Proactive turns carry a recognisable turn ID, so the marker survives restarts and event
/// replay.
///
/// # Examples
///
/// ```
/// use borril_runtime::is_proactive_turn;
///
/// assert!(is_proactive_turn("turn_proactive_0c4f"));
/// assert!(!is_proactive_turn("turn_0c4f"));
/// ```
pub fn is_proactive_turn(turn_id: &str) -> bool {
    turn_id.starts_with(PROACTIVE_TURN_PREFIX)
}

pub(crate) fn proactive_schedule_id(instance_id: &InstanceId) -> String {
    format!("{PROACTIVE_SCHEDULE_PREFIX}{}", instance_id.canonical())
}

pub(crate) fn is_proactive_schedule(schedule_id: &str) -> bool {
    schedule_id.starts_with(PROACTIVE_SCHEDULE_PREFIX)
}

/// Why a proactive check ended before asking the model.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProactiveSkip {
    /// The template has no proactive settings, or isn't registered.
    Disabled,
    /// The instance's local time is outside the active hours.
    OutsideActiveHours,
    /// The instance already acted `max_per_day` times on its local day.
    DailyLimit,
    /// A turn is running or about to start, or another check is running.
    Busy,
    /// The instance is suspended, waiting for the host.
    Suspended,
    /// The configured notebook heartbeat document is absent or empty, so no model call ran.
    EmptyHeartbeat,
}

/// How a proactive check ended.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum ProactiveOutcome {
    /// The check ended without a model request.
    Skipped {
        /// Why the check was skipped.
        reason: ProactiveSkip,
    },
    /// The model decided not to act. Nothing was added to the history.
    Declined {
        /// Tokens the side request used.
        usage: TokenUsage,
        /// `false` when the decision could not be parsed and was counted as not acting.
        well_formed: bool,
    },
    /// The model decided to act, and a turn was queued.
    Acted {
        /// The queued turn's ID, recognised by [`is_proactive_turn`].
        turn_id: String,
        /// What the model said it would do.
        message: String,
        /// Tokens the side request used.
        usage: TokenUsage,
    },
    /// The check failed, for example because the provider returned an error.
    Failed {
        /// What went wrong.
        error: String,
        /// The failure's ID in the instance's stored events, or `None` when it could not be
        /// stored, for example because the instance no longer exists.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        check_id: Option<String>,
    },
}

/// Something a host may want to know about proactive wakes, from
/// [`BorrilRuntime::subscribe_proactive`].
#[derive(Clone, Debug, PartialEq)]
pub enum ProactiveEvent {
    /// A check finished. Checks that skip or decline leave no trace anywhere else.
    Checked {
        /// The instance that was checked.
        instance_id: InstanceId,
        /// How the check ended.
        outcome: ProactiveOutcome,
    },
    /// A proactive turn started.
    TurnStarted {
        /// The instance running the turn.
        instance_id: InstanceId,
        /// The turn's ID.
        turn_id: String,
    },
    /// A proactive turn stopped to wait for the host, for example for a tool approval.
    TurnSuspended {
        /// The instance running the turn.
        instance_id: InstanceId,
        /// The turn's ID.
        turn_id: String,
        /// What the turn is waiting for.
        interaction: PendingInteraction,
    },
    /// A proactive turn finished.
    TurnFinished {
        /// The instance that ran the turn.
        instance_id: InstanceId,
        /// The turn's ID.
        turn_id: String,
        /// How the turn ended, with its answer when it completed.
        outcome: TurnOutcome,
    },
}

impl ProactiveEvent {
    /// Returns the instance the event belongs to.
    pub fn instance_id(&self) -> &InstanceId {
        match self {
            Self::Checked { instance_id, .. }
            | Self::TurnStarted { instance_id, .. }
            | Self::TurnSuspended { instance_id, .. }
            | Self::TurnFinished { instance_id, .. } => instance_id,
        }
    }
}

/// A live feed of [`ProactiveEvent`]s for every instance in the runtime.
pub struct ProactiveSubscription {
    rx: broadcast::Receiver<ProactiveEvent>,
    missed: u64,
}

impl ProactiveSubscription {
    /// Waits for the next event. Returns `None` once the runtime is dropped.
    ///
    /// A subscriber that falls behind skips the oldest events; [`missed_events`](Self::missed_events)
    /// counts them.
    pub async fn recv(&mut self) -> Option<ProactiveEvent> {
        loop {
            match self.rx.recv().await {
                Ok(event) => return Some(event),
                Err(broadcast::error::RecvError::Lagged(n)) => {
                    self.missed = self.missed.saturating_add(n);
                }
                Err(broadcast::error::RecvError::Closed) => return None,
            }
        }
    }

    /// Returns how many events this subscriber skipped because it fell behind.
    pub fn missed_events(&self) -> u64 {
        self.missed
    }
}

pub(crate) fn proactive_channel() -> broadcast::Sender<ProactiveEvent> {
    broadcast::channel(256).0
}

#[doc(hidden)]
pub type ProactiveReply = Arc<StdMutex<Option<oneshot::Sender<ProactivePrep>>>>;

#[doc(hidden)]
pub type FailureReply = Arc<StdMutex<Option<oneshot::Sender<bool>>>>;

#[doc(hidden)]
pub enum ProactivePrep {
    Busy,
    Suspended,
    Ready(Box<ProactiveRequest>),
}

#[doc(hidden)]
pub struct ProactiveRequest {
    pub(crate) request: ProjectedRequest,
    pub(crate) provider: Arc<dyn ModelProvider>,
    pub(crate) model: String,
    pub(crate) pricing: Arc<PricingRegistry>,
    pub(crate) prompt_cache_key: String,
    pub(crate) cache_retention: CacheRetention,
    pub(crate) reasoning_effort: Option<ReasoningEffort>,
    pub(crate) cancel: CancellationToken,
}

pub(crate) fn proactive_event_for_host_event(
    instance_id: &InstanceId,
    event: &HostEvent,
) -> Option<ProactiveEvent> {
    let instance_id = instance_id.clone();
    match event {
        HostEvent::TurnStarted { turn_id, .. } if is_proactive_turn(turn_id) => {
            Some(ProactiveEvent::TurnStarted {
                instance_id,
                turn_id: turn_id.clone(),
            })
        }
        HostEvent::TurnSuspended {
            turn_id,
            interaction,
        } if is_proactive_turn(turn_id) => Some(ProactiveEvent::TurnSuspended {
            instance_id,
            turn_id: turn_id.clone(),
            interaction: interaction.clone(),
        }),
        HostEvent::TurnFinished {
            turn_id, outcome, ..
        } if is_proactive_turn(turn_id) => Some(ProactiveEvent::TurnFinished {
            instance_id,
            turn_id: turn_id.clone(),
            outcome: outcome.clone(),
        }),
        _ => None,
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Decision {
    Act(String),
    Hold,
    Malformed,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawDecision {
    act: bool,
    #[serde(default)]
    message: Option<String>,
}

fn parse_decision(raw: &str) -> Decision {
    let trimmed = raw.trim();
    let body = match trimmed.strip_prefix("```") {
        Some(fenced) => {
            let Some(inner) = fenced.strip_suffix("```") else {
                return Decision::Malformed;
            };
            let inner = inner.strip_prefix("json").unwrap_or(inner);
            if !inner.starts_with('\n') {
                return Decision::Malformed;
            }
            inner.trim()
        }
        None => trimmed,
    };
    let Ok(parsed) = serde_json::from_str::<RawDecision>(body) else {
        return Decision::Malformed;
    };
    match (parsed.act, parsed.message) {
        (false, None) => Decision::Hold,
        (false, Some(_)) => Decision::Malformed,
        (true, Some(message)) => {
            let message = message.trim();
            if message.is_empty() || message.chars().count() > MAX_PROACTIVE_MESSAGE_CHARS {
                Decision::Malformed
            } else {
                Decision::Act(message.to_string())
            }
        }
        (true, None) => Decision::Malformed,
    }
}

fn local_day_and_time(now_ms: u64, zone: &ZoneOffset) -> (i64, ClockTime) {
    let local_ms =
        i64::try_from(now_ms).unwrap_or(i64::MAX) + i64::from(zone.utc_offset_minutes) * 60_000;
    let day = local_ms.div_euclid(MS_PER_DAY);
    let minute = local_ms.rem_euclid(MS_PER_DAY) / 60_000;
    let time = ClockTime::new((minute / 60) as u8, (minute % 60) as u8)
        .unwrap_or_else(|| ClockTime::new(0, 0).expect("midnight is a valid time"));
    (day, time)
}

fn uses_today(schedule: &Schedule, day: i64) -> u64 {
    match (
        schedule.message.get("period").and_then(Value::as_i64),
        schedule.message.get("uses").and_then(Value::as_u64),
    ) {
        (Some(period), Some(uses)) if period == day => uses,
        _ => 0,
    }
}

pub(crate) fn check_instruction(instructions: &str, stamp: &str, context: Option<&str>) -> String {
    let event = context
        .map(|context| format!("Event reported by the application:\n{context}\n\n"))
        .unwrap_or_default();
    let subject = if context.is_some() {
        "this event or these instructions"
    } else {
        "these instructions"
    };
    format!(
        "{stamp} Proactive check. This is a private check, not a message from the user, and \
         nothing you write here is shown to anyone.\n\nStanding instructions:\n{}\n\n{event}\
         Decide whether anything in {subject} needs doing right now. Act only when \
         doing it now clearly helps the user; when in doubt, don't act. Do not call tools. \
         Reply with JSON only, either {{\"act\": false}} or {{\"act\": true, \"message\": \
         \"<what to do now, written to yourself>\"}}.",
        instructions.trim()
    )
}

fn acting_payload(message: &str, context: Option<&str>) -> Value {
    let event = context
        .map(|context| format!("\n\nEvent reported by the application:\n{context}"))
        .unwrap_or_default();
    json!({
        "message": format!(
            "Proactive wake-up. You decided to act on your standing instructions: {message}{event}"
        )
    })
}

fn check_context(context: String) -> Result<Option<String>, RuntimeError> {
    let context = context.trim();
    if context.chars().count() > MAX_PROACTIVE_CONTEXT_CHARS {
        return Err(RuntimeError::Validation(format!(
            "proactive check context must be at most {MAX_PROACTIVE_CONTEXT_CHARS} characters"
        )));
    }
    Ok((!context.is_empty()).then(|| context.to_string()))
}

pub(crate) fn proactive_schedule_record(
    instance_id: &InstanceId,
    settings: &ProactiveSettings,
    port_id: String,
    now_ms: u64,
) -> Schedule {
    let interval_ms = settings
        .every
        .map(|every| u64::try_from(every.as_millis()).unwrap_or(u64::MAX));
    Schedule {
        schedule_id: proactive_schedule_id(instance_id),
        instance_id: instance_id.canonical(),
        kind: ScheduleKind::Every,
        next_fire_at_ms: interval_ms.map(|interval_ms| now_ms.saturating_add(interval_ms)),
        interval_ms,
        port_id,
        message: json!({ "proactive": true }),
        created_by: ScheduleCreator::Host,
        fire_count: 0,
        last_dispatch_id: None,
        cancelled_at_ms: None,
        created_at_ms: now_ms,
    }
}

pub(crate) struct HostCheck {
    context: Option<String>,
    force: bool,
}

pub(crate) struct ProactiveInFlight {
    inner: Arc<RuntimeInner>,
    schedule_id: String,
}

impl Drop for ProactiveInFlight {
    fn drop(&mut self) {
        self.inner
            .proactive_in_flight
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.schedule_id);
    }
}

impl RuntimeInner {
    pub(crate) async fn publish_recovered_proactive_turns(
        &self,
        after_cursor: u64,
        reaped: &[String],
    ) {
        let mut cursor = after_cursor;
        loop {
            let page = match self
                .store
                .proactive_events_after(None, cursor, RECOVERY_PAGE_SIZE)
                .await
            {
                Ok(page) => page,
                Err(error) => {
                    tracing::warn!(%error, "recovered proactive turns not reported");
                    return;
                }
            };
            let full = page.len() == RECOVERY_PAGE_SIZE;
            for entry in page {
                cursor = entry.cursor;
                if !reaped.contains(&entry.record.instance_id) {
                    continue;
                }
                let Some((template_id, key)) = entry.record.instance_id.split_once(':') else {
                    continue;
                };
                if let HostEvent::TurnFinished {
                    turn_id, outcome, ..
                } = entry.record.event
                {
                    self.publish_proactive(ProactiveEvent::TurnFinished {
                        instance_id: InstanceId::new(template_id, key),
                        turn_id,
                        outcome,
                    });
                }
            }
            if !full {
                return;
            }
        }
    }

    async fn record_check_failure(
        self: &Arc<Self>,
        instance_id: &InstanceId,
        error: &str,
    ) -> Option<String> {
        let (reply_tx, reply_rx) = oneshot::channel();
        let reply: FailureReply = Arc::new(StdMutex::new(Some(reply_tx)));
        let check_id = format!("{PROACTIVE_CHECK_PREFIX}{}", Uuid::new_v4().simple());
        let sent = self
            .send_command_to_existing(instance_id, |guard| ActorCommand::RecordProactiveFailure {
                check_id: check_id.clone(),
                error: error.to_string(),
                reply: reply.clone(),
                _residency_guard: guard,
            })
            .await;
        drop(reply);
        let recorded = sent.is_ok() && matches!(reply_rx.await, Ok(true));
        if !recorded {
            tracing::warn!(instance_id = %instance_id.canonical(), %error, "proactive check failure not recorded");
        }
        recorded.then_some(check_id)
    }

    pub(crate) async fn arm_proactive(&self, instance_id: &InstanceId, template: &TemplateSpec) {
        let Some(settings) = template.time.proactive.as_ref() else {
            return;
        };
        let Some(port) = template.ports.first() else {
            return;
        };
        let record =
            proactive_schedule_record(instance_id, settings, port.id.clone(), now_epoch_ms());
        if let Err(error) = self.store.arm_schedule(&record).await {
            tracing::warn!(%error, instance_id = %instance_id.canonical(), "could not arm proactive wakes");
        }
    }

    pub(crate) fn publish_proactive(&self, event: ProactiveEvent) {
        let _ = self.proactive_events.send(event);
    }

    pub(crate) fn try_begin_proactive(
        self: &Arc<Self>,
        schedule_id: &str,
    ) -> Option<ProactiveInFlight> {
        self.proactive_in_flight
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(schedule_id.to_string())
            .then(|| ProactiveInFlight {
                inner: self.clone(),
                schedule_id: schedule_id.to_string(),
            })
    }

    pub(crate) async fn deliver_proactive_firing(
        self: &Arc<Self>,
        firing: DueSchedule,
        now_ms: u64,
    ) {
        let Some(in_flight) = self.try_begin_proactive(&firing.schedule_id) else {
            return;
        };
        if self.is_deleting(&firing.instance_id)
            || matches!(self.store.get_schedule(&firing.schedule_id).await, Ok(None))
        {
            return;
        }
        let inner = self.clone();
        self.spawn_background_task(async move {
            let dispatch_id = format!(
                "{PROACTIVE_SCHEDULE_PREFIX}{}:{}",
                firing.instance_id.canonical(),
                firing.fire_count
            );
            let outcome = inner
                .run_proactive_check(&firing.instance_id, now_ms, dispatch_id, None)
                .await;
            if let Err(error) = inner
                .store
                .ack_schedule_dispatch(&firing.schedule_id, &firing.dispatch_id)
                .await
            {
                tracing::warn!(%error, schedule_id = %firing.schedule_id, "proactive firing not acknowledged");
            }
            drop(in_flight);
            inner.publish_proactive(ProactiveEvent::Checked {
                instance_id: firing.instance_id,
                outcome,
            });
        });
    }

    pub(crate) async fn run_proactive_check(
        self: &Arc<Self>,
        instance_id: &InstanceId,
        now_ms: u64,
        dispatch_id: String,
        host_check: Option<HostCheck>,
    ) -> ProactiveOutcome {
        let outcome = self
            .proactive_check_inner(instance_id, now_ms, dispatch_id, host_check)
            .await;
        match outcome {
            ProactiveOutcome::Failed { error, .. } => {
                tracing::warn!(instance_id = %instance_id.canonical(), %error, "proactive check failed");
                let check_id = self.record_check_failure(instance_id, &error).await;
                ProactiveOutcome::Failed { error, check_id }
            }
            other => {
                tracing::debug!(instance_id = %instance_id.canonical(), outcome = ?other, "proactive check finished");
                other
            }
        }
    }

    async fn proactive_check_inner(
        self: &Arc<Self>,
        instance_id: &InstanceId,
        now_ms: u64,
        dispatch_id: String,
        host_check: Option<HostCheck>,
    ) -> ProactiveOutcome {
        let skipped = |reason| ProactiveOutcome::Skipped { reason };
        let from_schedule = host_check.is_none();
        let force = host_check.as_ref().is_some_and(|check| check.force);
        let context = host_check.and_then(|check| check.context);
        let Some(template) = self.template_spec(&instance_id.template_id).await else {
            return skipped(ProactiveSkip::Disabled);
        };
        let schedule_id = proactive_schedule_id(instance_id);
        let Some(settings) = template.time.proactive.clone() else {
            if from_schedule {
                let _ = self
                    .store
                    .cancel_schedule(instance_id, &schedule_id, None, now_ms)
                    .await;
            }
            return skipped(ProactiveSkip::Disabled);
        };
        if from_schedule && settings.every.is_none() {
            return skipped(ProactiveSkip::Disabled);
        }
        let zone_name = match self.store.instance_timezone(instance_id).await {
            Ok(stored) => stored.or_else(|| template.time.timezone.clone()),
            Err(error) => {
                return ProactiveOutcome::Failed {
                    error: format!("could not read the instance time zone: {error}"),
                    check_id: None,
                };
            }
        };
        let zone = zone_offset_at(zone_name.as_deref(), now_ms);
        let (day, local_time) = local_day_and_time(now_ms, &zone);
        if !force
            && let Some(hours) = settings.active_hours
            && !hours.contains(local_time)
        {
            if from_schedule {
                let opens_at_ms = now_ms - now_ms % 60_000
                    + u64::from(hours.minutes_until_start(local_time)) * 60_000;
                if let Err(error) = self
                    .store
                    .bring_schedule_forward(&schedule_id, opens_at_ms)
                    .await
                {
                    tracing::warn!(%error, instance_id = %instance_id.canonical(), "proactive wake not moved to the active hours");
                }
            }
            return skipped(ProactiveSkip::OutsideActiveHours);
        }
        if let Err(error) = self.check_daily_spend(instance_id, now_ms).await {
            return ProactiveOutcome::Failed {
                error: error.to_string(),
                check_id: None,
            };
        }
        let schedule = match self.store.get_schedule(&schedule_id).await {
            Ok(Some(schedule)) => schedule,
            Ok(None) if from_schedule => return skipped(ProactiveSkip::Disabled),
            Ok(None) => {
                self.arm_proactive(instance_id, &template).await;
                match self.store.get_schedule(&schedule_id).await {
                    Ok(Some(schedule)) => schedule,
                    Ok(None) => {
                        return ProactiveOutcome::Failed {
                            error: "the store does not keep proactive schedules".into(),
                            check_id: None,
                        };
                    }
                    Err(error) => {
                        return ProactiveOutcome::Failed {
                            error: error.to_string(),
                            check_id: None,
                        };
                    }
                }
            }
            Err(error) => {
                return ProactiveOutcome::Failed {
                    error: error.to_string(),
                    check_id: None,
                };
            }
        };
        if !force && uses_today(&schedule, day) >= u64::from(settings.max_per_day) {
            return skipped(ProactiveSkip::DailyLimit);
        }

        let mut instructions = settings.instructions.clone();
        if let Some(raw_doc) = settings.heartbeat_doc.as_deref() {
            let norm = match crate::notebook::normalize_path(raw_doc) {
                Ok(path) => path,
                Err(error) => {
                    return ProactiveOutcome::Failed {
                        error: format!("invalid proactive heartbeat_doc {raw_doc:?}: {error}"),
                        check_id: None,
                    };
                }
            };
            let doc = match self.store.notebook_get(instance_id, &norm).await {
                Ok(doc) => doc,
                Err(error) => {
                    return ProactiveOutcome::Failed {
                        error: format!("could not read notebook heartbeat document: {error}"),
                        check_id: None,
                    };
                }
            };
            let trimmed = doc.as_ref().map(|d| d.content.trim()).unwrap_or("");
            if trimmed.is_empty() {
                if context.is_none() {
                    return skipped(ProactiveSkip::EmptyHeartbeat);
                }
            } else {
                let masked = borril_kernel::mask_text(trimmed);
                let excerpt = if masked.len() > borril_kernel::MAX_NOTEBOOK_DIFF_BYTES {
                    let cut = masked.floor_char_boundary(borril_kernel::MAX_NOTEBOOK_DIFF_BYTES);
                    format!("{}\n… [truncated]", &masked[..cut])
                } else {
                    masked
                };
                instructions = format!(
                    "{}\n\nCurrent notebook heartbeat `%/{norm}`:\n{excerpt}",
                    instructions.trim()
                );
            }
        }

        let (reply_tx, reply_rx) = oneshot::channel();
        let reply: ProactiveReply = Arc::new(StdMutex::new(Some(reply_tx)));
        let port_id = schedule.port_id.clone();
        let make_check = |guard| ActorCommand::ProactiveCheck {
            instructions: instructions.clone(),
            context: context.clone(),
            zone: zone.clone(),
            port_id: port_id.clone(),
            now_ms,
            reply: reply.clone(),
            _residency_guard: guard,
        };
        let sent = if from_schedule {
            self.send_command_to_existing(instance_id, make_check).await
        } else {
            self.send_command_with_retry(instance_id, make_check).await
        };
        drop(reply);
        if let Err(error) = sent {
            return ProactiveOutcome::Failed {
                error: error.to_string(),
                check_id: None,
            };
        }
        let prep = match reply_rx.await {
            Ok(prep) => prep,
            Err(_) => {
                return ProactiveOutcome::Failed {
                    error: "the instance stopped before the check started".into(),
                    check_id: None,
                };
            }
        };
        let request = match prep {
            ProactivePrep::Busy => return skipped(ProactiveSkip::Busy),
            ProactivePrep::Suspended => return skipped(ProactiveSkip::Suspended),
            ProactivePrep::Ready(request) => request,
        };
        let cancel = request.cancel.clone();
        let _done = cancel.clone().drop_guard();
        let provider_id = request.provider.id().to_string();
        let model = request.model.clone();
        let pricing = request.pricing.clone();
        let started = std::time::Instant::now();
        let CheckReply {
            usage,
            called_tools,
            result,
        } = stream_decision(*request).await;
        let complete = matches!(result, Ok(Some(_)));
        if complete || usage != TokenUsage::default() {
            let cost = pricing.calculate(&provider_id, &model, &usage);
            let check_turn_id = format!("proactive_check_{now_ms}");
            let trace = TraceRecord {
                latency_ms: started.elapsed().as_millis() as u64,
                payload: json!({
                    "cost_usd": cost.total_usd,
                    "cache_savings_usd": cost.cache_savings_usd,
                    "pricing_known": cost.pricing_known,
                    "called_tools": called_tools,
                    "failed": !complete,
                }),
                ..TraceRecord::new(
                    instance_id.canonical(),
                    check_turn_id.clone(),
                    check_turn_id,
                    TRACE_PROACTIVE_CHECK,
                    now_epoch_ms(),
                )
                .with_model_usage(
                    provider_id,
                    model,
                    &usage,
                    cost.cost_microdollars,
                )
            };
            if let Err(error) = self.store.append_instance_trace(&trace).await {
                tracing::warn!(%error, instance_id = %instance_id.canonical(), "proactive check trace not recorded");
            }
        }
        let text = match result {
            Ok(Some(text)) => text,
            Ok(None) => return skipped(ProactiveSkip::Busy),
            Err(error) => {
                return ProactiveOutcome::Failed {
                    error,
                    check_id: None,
                };
            }
        };
        let decision = if called_tools {
            Decision::Malformed
        } else {
            parse_decision(&text)
        };
        let message = match decision {
            Decision::Act(message) => message,
            Decision::Hold => {
                return ProactiveOutcome::Declined {
                    usage,
                    well_formed: true,
                };
            }
            Decision::Malformed => {
                return ProactiveOutcome::Declined {
                    usage,
                    well_formed: false,
                };
            }
        };
        if cancel.is_cancelled() {
            return skipped(ProactiveSkip::Busy);
        }
        let envelope = Envelope {
            turn_id: format!("{PROACTIVE_TURN_PREFIX}{}", Uuid::new_v4().simple()),
            port_id,
            sender: SenderRef::Host,
            payload: acting_payload(&message, context.as_deref()),
            attachments: Vec::new(),
            host_truth: None,
            timestamp_ms: now_epoch_ms(),
            preamble: Vec::new(),
            provenance: borril_kernel::Provenance {
                wake: true,
                ..Default::default()
            },
        };
        let turn_id = match self
            .enqueue_admitted(instance_id, envelope, Some(&dispatch_id), None)
            .await
        {
            Ok(enqueued) => {
                if !enqueued.deduplicated
                    && let Err(error) = self
                        .store
                        .record_schedule_use(&schedule_id, day, u32::MAX)
                        .await
                {
                    tracing::warn!(%error, %schedule_id, "proactive act not counted");
                }
                enqueued.turn_id
            }
            Err(RuntimeError::Store(StoreError::IdempotencyConflict { .. })) => {
                return skipped(ProactiveSkip::Busy);
            }
            Err(error) => {
                return ProactiveOutcome::Failed {
                    error: error.to_string(),
                    check_id: None,
                };
            }
        };
        if let Err(error) = self.wake_instance(instance_id).await {
            tracing::warn!(%error, instance_id = %instance_id.canonical(), "proactive turn queued but the instance did not wake");
        }
        ProactiveOutcome::Acted {
            turn_id,
            message,
            usage,
        }
    }
}

/// What a proactive check's model call used and answered. The answer is `None` when the check
/// was cancelled.
struct CheckReply {
    usage: TokenUsage,
    called_tools: bool,
    result: Result<Option<String>, String>,
}

impl CheckReply {
    fn not_started(error: String) -> Self {
        Self {
            usage: TokenUsage::default(),
            called_tools: false,
            result: Err(error),
        }
    }
}

async fn stream_decision(request: ProactiveRequest) -> CheckReply {
    let ProactiveRequest {
        request,
        provider,
        model,
        prompt_cache_key,
        cache_retention,
        reasoning_effort,
        cancel,
        ..
    } = request;
    let opened = provider
        .open_session(SessionConfig {
            model,
            prompt_cache_key: Some(prompt_cache_key),
            cache_retention,
        })
        .await;
    let mut session = match opened {
        Ok(session) => session,
        Err(e) => return CheckReply::not_started(format!("could not open a model session: {e}")),
    };
    let overrides = ProviderRequestOverrides {
        reasoning_effort,
        max_output_tokens: Some(PROACTIVE_CHECK_MAX_OUTPUT_TOKENS),
        ..ProviderRequestOverrides::default()
    };
    let started = session
        .stream_with_overrides(request, overrides, cancel.clone())
        .await;
    let mut stream = match started {
        Ok(stream) => stream,
        Err(e) => return CheckReply::not_started(format!("the model request failed: {e}")),
    };
    let mut scrubber = FenceScrubber::with_reasoning_tags();
    let collected = collect_provider_stream(&mut stream, &mut scrubber, &cancel).await;
    let result = if collected.cancelled {
        Ok(None)
    } else if let Some(error) = collected.error {
        Err(format!("the model request failed: {error}"))
    } else if collected.stop_reason == Some(StopReason::Length) {
        Err(format!(
            "the decision was cut off at {PROACTIVE_CHECK_MAX_OUTPUT_TOKENS} output tokens"
        ))
    } else {
        Ok(Some(collected.text))
    };
    CheckReply {
        usage: collected.usage,
        called_tools: collected.tool_call_ready,
        result,
    }
}

impl BorrilRuntime {
    /// Subscribes to proactive wakes across every instance: each check's outcome, and the start,
    /// suspension and end of each turn a wake started.
    ///
    /// Proactive turns also reach per-instance subscribers like any other turn;
    /// [`is_proactive_turn`] tells them apart there.
    pub fn subscribe_proactive(&self) -> ProactiveSubscription {
        ProactiveSubscription {
            rx: self.inner().proactive_events.subscribe(),
            missed: 0,
        }
    }

    /// Lists the stored events of wakes after `after_cursor`, oldest first: the suspension and
    /// end of proactive turns and of turns started by schedules, and failed proactive checks.
    ///
    /// These are the replies of turns the host did not start.
    /// [`is_proactive_turn`] and [`is_scheduled_turn`](crate::is_scheduled_turn) tell them
    /// apart.
    ///
    /// Unlike [`subscribe_proactive`](Self::subscribe_proactive), this reads the store, so it
    /// also returns events from before a restart, including proactive turns that recovery ended.
    /// Pass the last [`ProactiveEventRecord::cursor`] seen to read on from there, and
    /// [`proactive_boot_cursor`](Self::proactive_boot_cursor) to read only what happened since
    /// this runtime booted. `template_id` limits the list to one template's instances.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError::Store`] when the store cannot be read.
    ///
    /// # Examples
    ///
    /// ```
    /// # use borril_runtime::{BorrilRuntime, OutputHygiene, SqliteStore};
    /// # use std::sync::Arc;
    /// # #[tokio::main(flavor = "current_thread")]
    /// # async fn main() -> Result<(), Box<dyn std::error::Error>> {
    /// let runtime = BorrilRuntime::new(
    ///     Arc::new(SqliteStore::open_in_memory()?),
    ///     OutputHygiene::default(),
    /// );
    /// let mut cursor = runtime.proactive_boot_cursor().await?;
    /// for entry in runtime.proactive_events_after(Some("assistant"), cursor, 100).await? {
    ///     println!("{}: {:?}", entry.record.instance_id, entry.record.event);
    ///     cursor = entry.cursor;
    /// }
    /// # let _ = cursor;
    /// # Ok(())
    /// # }
    /// ```
    pub async fn proactive_events_after(
        &self,
        template_id: Option<&str>,
        after_cursor: u64,
        limit: usize,
    ) -> Result<Vec<ProactiveEventRecord>, RuntimeError> {
        Ok(self
            .inner()
            .store
            .proactive_events_after(template_id, after_cursor, limit)
            .await?)
    }

    /// Returns the event cursor from when this runtime booted: proactive events after it
    /// happened in this runtime's lifetime, or were written by recovery as it booted.
    ///
    /// The cursor is taken by [`reap_orphans_on_boot`](Self::reap_orphans_on_boot), or on the
    /// first call here if that has not run.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError::Store`] when the store cannot be read.
    pub async fn proactive_boot_cursor(&self) -> Result<u64, RuntimeError> {
        let inner = self.inner();
        if let Some(cursor) = *inner
            .boot_event_cursor
            .lock()
            .unwrap_or_else(|e| e.into_inner())
        {
            return Ok(cursor);
        }
        let head = inner.store.durable_event_cursor().await?;
        Ok(*inner
            .boot_event_cursor
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get_or_insert(head))
    }

    /// Returns the cursor of the newest stored event of any kind, or 0 when there are none.
    ///
    /// Every proactive event stored so far has a cursor at or below it.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError::Store`] when the store cannot be read.
    pub async fn event_log_head(&self) -> Result<u64, RuntimeError> {
        Ok(self.inner().store.durable_event_cursor().await?)
    }

    /// Returns the identity of the event log that cursors point into.
    ///
    /// A cursor kept from a log with another identity, for example from before the store was
    /// replaced, says nothing about this log: start again from
    /// [`proactive_boot_cursor`](Self::proactive_boot_cursor).
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError::Store`] when the store cannot be read.
    pub async fn event_log_id(&self) -> Result<String, RuntimeError> {
        Ok(self.inner().store.event_log_id().await?)
    }

    /// Gives the event log a new identity and returns it, so that cursors handed out earlier
    /// are recognised as stale.
    ///
    /// Use it when a cursor is ahead of [`event_log_head`](Self::event_log_head), which means
    /// the store was rolled back, for example restored from a backup.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError::Store`] when the store cannot be written.
    pub async fn renew_event_log_id(&self) -> Result<String, RuntimeError> {
        Ok(self.inner().store.renew_event_log_id().await?)
    }

    /// Runs a proactive check for one instance now, outside its schedule.
    ///
    /// The check follows the same rules as a scheduled one: it respects active hours and the
    /// daily cap, skips while a turn is running or the instance is suspended, and starts a turn
    /// only if the model decides to act.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError::UnknownTemplate`] if the instance's template isn't registered.
    /// A failed model request is reported as [`ProactiveOutcome::Failed`], not as an error.
    ///
    /// # Examples
    ///
    /// ```
    /// # use borril_kernel::{ProactiveSettings, StopReason, TimeSettings, TokenUsage};
    /// # use borril_providers::{ProviderEvent, ScriptedProvider};
    /// # use borril_runtime::{AgentDef, BorrilRuntime, ProactiveEvent, ProactiveOutcome};
    /// # use std::sync::Arc;
    /// # use std::time::Duration;
    /// # #[tokio::main(flavor = "current_thread")]
    /// # async fn main() -> Result<(), Box<dyn std::error::Error>> {
    /// let decision = r#"{"act": true, "message": "Remind them about the report."}"#;
    /// let reply = |text: &str| {
    ///     vec![
    ///         ProviderEvent::TextDelta(text.into()),
    ///         ProviderEvent::Completed { stop_reason: StopReason::EndTurn, usage: TokenUsage::default() },
    ///     ]
    /// };
    /// let provider = ScriptedProvider::new("scripted", vec![reply(decision), reply("Your report is due.")]);
    /// let runtime = BorrilRuntime::builder()
    ///     .provider(Arc::new(provider))
    ///     .agent(AgentDef::new("assistant").model("scripted/model").time(TimeSettings {
    ///         proactive: Some(ProactiveSettings::new(
    ///             Duration::from_secs(2 * 3600),
    ///             "Remind the user about unfinished reports.",
    ///         )),
    ///         ..TimeSettings::default()
    ///     }))
    ///     .build()
    ///     .await?;
    /// let mut proactive = runtime.subscribe_proactive();
    /// let session = runtime.session("assistant", "user-42");
    /// let outcome = session.check_proactive().await?;
    /// assert!(matches!(outcome, ProactiveOutcome::Acted { .. }));
    /// loop {
    ///     if let Some(ProactiveEvent::TurnFinished { outcome, .. }) = proactive.recv().await {
    ///         println!("send to the user: {outcome:?}");
    ///         break;
    ///     }
    /// }
    /// # Ok(())
    /// # }
    /// ```
    pub async fn check_proactive(
        &self,
        instance_id: &InstanceId,
    ) -> Result<ProactiveOutcome, RuntimeError> {
        self.check_proactive_at(instance_id, now_epoch_ms()).await
    }

    /// Runs a proactive check for one instance now, with an event the host just observed.
    ///
    /// The model sees `context` next to the standing instructions, and a turn started by the
    /// check gets it too. An empty `context` checks the instructions alone. With `force` the
    /// check ignores active hours and the daily cap; it still skips a busy or suspended
    /// instance.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError::Validation`] if `context` is longer than
    /// [`MAX_PROACTIVE_CONTEXT_CHARS`], and [`RuntimeError::UnknownTemplate`] if the instance's
    /// template isn't registered.
    ///
    /// # Examples
    ///
    /// ```
    /// # use borril_kernel::{ProactiveSettings, StopReason, TimeSettings, TokenUsage};
    /// # use borril_providers::{ProviderEvent, ScriptedProvider};
    /// # use borril_runtime::{AgentDef, BorrilRuntime, ProactiveOutcome};
    /// # use std::sync::Arc;
    /// # #[tokio::main(flavor = "current_thread")]
    /// # async fn main() -> Result<(), Box<dyn std::error::Error>> {
    /// let provider = ScriptedProvider::new("scripted", vec![vec![
    ///     ProviderEvent::TextDelta(r#"{"act": false}"#.into()),
    ///     ProviderEvent::Completed { stop_reason: StopReason::EndTurn, usage: TokenUsage::default() },
    /// ]]);
    /// let runtime = BorrilRuntime::builder()
    ///     .provider(Arc::new(provider))
    ///     .agent(AgentDef::new("assistant").model("scripted/model").time(TimeSettings {
    ///         proactive: Some(ProactiveSettings::on_demand("Tell the user about delayed flights.")),
    ///         ..TimeSettings::default()
    ///     }))
    ///     .build()
    ///     .await?;
    /// let session = runtime.session("assistant", "user-42");
    /// let outcome = session
    ///     .check_proactive_with("Flight LH 454 is delayed by 40 minutes.", false)
    ///     .await?;
    /// assert!(matches!(outcome, ProactiveOutcome::Declined { .. }));
    /// # Ok(())
    /// # }
    /// ```
    pub async fn check_proactive_with(
        &self,
        instance_id: &InstanceId,
        context: impl Into<String>,
        force: bool,
    ) -> Result<ProactiveOutcome, RuntimeError> {
        self.check_proactive_with_at(instance_id, now_epoch_ms(), context, force)
            .await
    }

    #[doc(hidden)]
    pub async fn check_proactive_at(
        &self,
        instance_id: &InstanceId,
        now_ms: u64,
    ) -> Result<ProactiveOutcome, RuntimeError> {
        self.check_proactive_with_at(instance_id, now_ms, String::new(), false)
            .await
    }

    #[doc(hidden)]
    pub async fn check_proactive_with_at(
        &self,
        instance_id: &InstanceId,
        now_ms: u64,
        context: impl Into<String>,
        force: bool,
    ) -> Result<ProactiveOutcome, RuntimeError> {
        let context = check_context(context.into())?;
        let inner = self.inner();
        if inner
            .template_spec(&instance_id.template_id)
            .await
            .is_none()
        {
            return Err(RuntimeError::UnknownTemplate(
                instance_id.template_id.clone(),
            ));
        }
        let schedule_id = proactive_schedule_id(instance_id);
        let Some(in_flight) = inner.try_begin_proactive(&schedule_id) else {
            return Ok(ProactiveOutcome::Skipped {
                reason: ProactiveSkip::Busy,
            });
        };
        let dispatch_id = format!(
            "{PROACTIVE_SCHEDULE_PREFIX}{}:host_{}",
            instance_id.canonical(),
            Uuid::new_v4().simple()
        );
        let outcome = inner
            .run_proactive_check(
                instance_id,
                now_ms,
                dispatch_id,
                Some(HostCheck { context, force }),
            )
            .await;
        drop(in_flight);
        inner.publish_proactive(ProactiveEvent::Checked {
            instance_id: instance_id.clone(),
            outcome: outcome.clone(),
        });
        Ok(outcome)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decisions_parse_strictly() {
        assert_eq!(parse_decision(r#"{"act": false}"#), Decision::Hold);
        assert_eq!(
            parse_decision(" {\"act\": true, \"message\": \" Remind them \"} "),
            Decision::Act("Remind them".into())
        );
        assert_eq!(
            parse_decision("```json\n{\"act\": true, \"message\": \"go\"}\n```"),
            Decision::Act("go".into())
        );
        for bad in [
            "",
            "yes",
            "Sure! {\"act\": true, \"message\": \"go\"}",
            "{\"act\": true}",
            "{\"act\": true, \"message\": \"  \"}",
            "{\"act\": \"true\", \"message\": \"go\"}",
            "{\"act\": false, \"message\": \"go\"}",
            "{\"act\": true, \"message\": \"go\", \"why\": \"x\"}",
            "{\"act\": true, \"message\": \"go\"} and more",
            "```{\"act\": false}```",
            "[{\"act\": false}]",
        ] {
            assert_eq!(parse_decision(bad), Decision::Malformed, "{bad}");
        }
        let long = format!(
            "{{\"act\": true, \"message\": \"{}\"}}",
            "x".repeat(MAX_PROACTIVE_MESSAGE_CHARS + 1)
        );
        assert_eq!(parse_decision(&long), Decision::Malformed);
    }

    #[test]
    fn local_days_and_times_follow_the_zone() {
        let dec_14_2026_0805_utc = 1_797_235_500_000;
        let berlin = zone_offset_at(Some("Europe/Berlin"), dec_14_2026_0805_utc);
        let (_, time) = local_day_and_time(dec_14_2026_0805_utc, &berlin);
        assert_eq!(time.to_string(), "09:05");
        let honolulu = zone_offset_at(Some("Pacific/Honolulu"), dec_14_2026_0805_utc);
        let (utc_day, _) = local_day_and_time(dec_14_2026_0805_utc, &ZoneOffset::utc());
        let (local_day, time) = local_day_and_time(dec_14_2026_0805_utc, &honolulu);
        assert_eq!((local_day, time.to_string()), (utc_day - 1, "22:05".into()));
    }
}
