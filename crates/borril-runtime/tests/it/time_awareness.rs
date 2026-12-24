use borril_kernel::{
    CoreProfile, Envelope, FrameEntry, FrameEntryKind, HostEvent, InstanceId, ProjectedBlock,
    ProjectedRequest, ProjectedRole, SenderRef, StopReason, SuspendedSnapshot, TokenUsage,
    TurnOutcome,
};
use borril_providers::{ProviderEvent, ScriptedProvider};
use borril_runtime::prelude::*;
use borril_runtime::store::QueuedMailboxItem;
use borril_runtime::{
    ArtifactRecord, ArtifactSummary, BorrilStore, DueIdleCompaction, DueSchedule,
    DurableEventRecord, EnqueueResult, HydratedInstance, InstanceInspection, InstanceListQuery,
    MetricsQuery, MetricsSummary, ProactiveSettings, Schedule, StoreError, TraceQuery, TraceRecord,
    VaultEntry,
};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
}

fn answer(text: &str) -> Vec<ProviderEvent> {
    vec![
        ProviderEvent::TextDelta(text.into()),
        ProviderEvent::Completed {
            stop_reason: StopReason::EndTurn,
            usage: TokenUsage::default(),
        },
    ]
}

fn call(call_id: &str, name: &str) -> Vec<ProviderEvent> {
    vec![
        ProviderEvent::ToolCallReady {
            index: 0,
            call_id: call_id.into(),
            name: name.into(),
            args: json!({}),
        },
        ProviderEvent::Completed {
            stop_reason: StopReason::ToolUse,
            usage: TokenUsage::default(),
        },
    ]
}

fn user_texts(request: &ProjectedRequest) -> Vec<String> {
    request
        .layer3_messages
        .iter()
        .filter(|m| m.role == ProjectedRole::User)
        .filter_map(|m| match m.blocks.first() {
            Some(ProjectedBlock::Text { text }) => Some(text.clone()),
            _ => None,
        })
        .collect()
}

fn tool_results(request: &ProjectedRequest) -> Vec<Value> {
    request
        .layer3_messages
        .iter()
        .flat_map(|m| &m.blocks)
        .filter_map(|b| match b {
            ProjectedBlock::ToolResult { content, .. } => Some(content.clone()),
            _ => None,
        })
        .collect()
}

fn notices(request: &ProjectedRequest) -> Vec<String> {
    request
        .layer3_messages
        .iter()
        .flat_map(|m| &m.blocks)
        .filter_map(|b| match b {
            ProjectedBlock::Fragment(fragment) => Some(fragment.text.clone()),
            _ => None,
        })
        .collect()
}

fn assert_extends(earlier: &ProjectedRequest, later: &ProjectedRequest) {
    assert!(later.layer3_messages.len() > earlier.layer3_messages.len());
    assert_eq!(
        earlier.layer3_messages,
        later.layer3_messages[..earlier.layer3_messages.len()].to_vec()
    );
}

async fn runtime(
    store: Arc<dyn BorrilStore>,
    provider: Arc<ScriptedProvider>,
    agent: AgentDef,
) -> BorrilRuntime {
    BorrilRuntime::builder()
        .store(store)
        .provider(provider)
        .agent(agent)
        .build()
        .await
        .unwrap()
}

fn berlin_agent() -> AgentDef {
    AgentDef::new("assistant")
        .model("scripted/model")
        .idle_evict(Duration::from_millis(50))
        .time(TimeSettings {
            timezone: Some("Europe/Berlin".into()),
            ..TimeSettings::default()
        })
}

async fn wait_for_finished(rt: &BorrilRuntime, id: &InstanceId, count: usize) {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let finished = rt
                .events_since(id, 0, 1_000)
                .await
                .unwrap()
                .into_iter()
                .filter(|r| matches!(r.event, HostEvent::TurnFinished { .. }))
                .count();
            if finished >= count {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("expected {count} finished turns"));
}

async fn wait_for_hibernation(rt: &BorrilRuntime, id: &InstanceId) {
    tokio::time::timeout(Duration::from_secs(5), async {
        while rt.is_resident(id).await {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the instance should hibernate");
}

#[tokio::test]
async fn stamps_persist_unchanged_across_timezone_changes_hibernation_and_restart() {
    let dir = std::env::temp_dir().join(format!("borril-time-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let db = dir.join("borril.db");
    let id = InstanceId::new("assistant", "u1");

    let requests_before_restart = {
        let store = Arc::new(SqliteStore::open_file(&db).unwrap());
        store
            .enqueue_mailbox(
                &id,
                &Envelope {
                    turn_id: "turn_first".into(),
                    port_id: "ask".into(),
                    sender: SenderRef::Host,
                    payload: json!({ "message": "first" }),
                    attachments: Vec::new(),
                    host_truth: None,
                    timestamp_ms: now_ms() - (3 * 60 + 12) * 60_000 - 5_000,
                    preamble: Vec::new(),
                    provenance: Default::default(),
                },
                None,
            )
            .await
            .unwrap();
        let provider = Arc::new(ScriptedProvider::new(
            "scripted",
            vec![answer("one"), answer("two"), answer("three")],
        ));
        let rt = runtime(store, provider.clone(), berlin_agent()).await;
        rt.wake_queued_instances().await.unwrap();
        wait_for_finished(&rt, &id, 1).await;
        wait_for_hibernation(&rt, &id).await;

        let session = rt.session("assistant", "u1");
        assert_eq!(session.timezone().await.unwrap(), "Europe/Berlin");
        assert_eq!(
            session.set_timezone("asia/tokyo").await.unwrap(),
            "Asia/Tokyo"
        );
        assert!(matches!(
            session.set_timezone("Tokyo").await,
            Err(RuntimeError::Validation(_))
        ));
        session.run("second").await.unwrap();
        wait_for_hibernation(&rt, &id).await;
        session.run("third").await.unwrap();
        rt.shutdown().await;
        provider.seen_requests()
    };

    assert_eq!(requests_before_restart.len(), 3);
    let first = user_texts(&requests_before_restart[0]);
    assert_eq!(first.len(), 1);
    assert!(first[0].starts_with("[20"), "{}", first[0]);
    assert!(first[0].ends_with(" Europe/Berlin]\nfirst"), "{}", first[0]);

    let second = user_texts(&requests_before_restart[1]);
    assert_eq!(second[0], first[0]);
    assert!(
        second[1].ends_with(
            " +09:00 Asia/Tokyo · time zone or offset changed; no action needed]\nsecond"
        ),
        "{}",
        second[1]
    );
    assert_extends(&requests_before_restart[0], &requests_before_restart[1]);

    let third = user_texts(&requests_before_restart[2]);
    assert_eq!(third[..2], second[..]);
    assert!(
        third[2].ends_with("]\nthird") && !third[2].contains("Tokyo"),
        "{}",
        third[2]
    );
    assert_extends(&requests_before_restart[1], &requests_before_restart[2]);

    let store = Arc::new(SqliteStore::open_file(&db).unwrap());
    let provider = Arc::new(ScriptedProvider::new("scripted", vec![answer("four")]));
    let rt = runtime(store, provider.clone(), berlin_agent()).await;
    let session = rt.session("assistant", "u1");
    assert_eq!(session.timezone().await.unwrap(), "Asia/Tokyo");
    session.run("fourth").await.unwrap();
    let after_restart = provider.seen_requests();
    let fourth = user_texts(&after_restart[0]);
    assert_eq!(fourth[..3], third[..]);
    assert!(
        fourth[3].ends_with("]\nfourth") && !fourth[3].contains("Tokyo"),
        "{}",
        fourth[3]
    );
    assert_extends(&requests_before_restart[2], &after_restart[0]);

    let payloads: Vec<Value> = rt
        .list_frame_entries(&id, 0, 100)
        .await
        .unwrap()
        .into_iter()
        .filter_map(|e| match e.kind {
            FrameEntryKind::UserInput { payload, .. } => Some(payload),
            _ => None,
        })
        .collect();
    assert_eq!(payloads[0], json!({ "message": "first" }));
    rt.shutdown().await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn timestamps_can_be_turned_off_and_sessions_take_a_zone_before_the_first_message() {
    let store = Arc::new(SqliteStore::open_in_memory().unwrap());
    let provider = Arc::new(ScriptedProvider::new(
        "scripted",
        vec![answer("plain"), answer("stamped")],
    ));
    let rt = BorrilRuntime::builder()
        .store(store)
        .provider(provider.clone())
        .agent(
            AgentDef::new("plain")
                .model("scripted/model")
                .time(TimeSettings {
                    timestamps: false,
                    ..TimeSettings::default()
                }),
        )
        .agent(AgentDef::new("stamped").model("scripted/model"))
        .build()
        .await
        .unwrap();
    rt.session("plain", "u1").run("hello").await.unwrap();
    let stamped = rt.session("stamped", "u1");
    assert_eq!(stamped.timezone().await.unwrap(), "UTC");
    stamped.set_timezone("America/New_York").await.unwrap();
    stamped.run("hello").await.unwrap();
    let requests = provider.seen_requests();
    assert_eq!(user_texts(&requests[0]), vec!["hello".to_string()]);
    let text = &user_texts(&requests[1])[0];
    assert!(text.ends_with(" America/New_York]\nhello"), "{text}");
}

#[tokio::test]
async fn agents_reject_unknown_zones_and_out_of_bounds_settings() {
    let build = |time: TimeSettings| async move {
        BorrilRuntime::builder()
            .provider(Arc::new(ScriptedProvider::new("scripted", vec![])))
            .agent(AgentDef::new("a").model("scripted/model").time(time))
            .build()
            .await
    };
    let err = build(TimeSettings {
        timezone: Some("Berlin".into()),
        ..TimeSettings::default()
    })
    .await
    .err()
    .unwrap();
    assert!(
        err.to_string().contains("unknown time zone 'Berlin'"),
        "{err}"
    );
    let err = build(TimeSettings {
        proactive: Some(ProactiveSettings::new(Duration::from_secs(60), "check")),
        ..TimeSettings::default()
    })
    .await
    .err()
    .unwrap();
    assert!(err.to_string().contains("at least 1 hour"), "{err}");
    assert!(
        build(TimeSettings {
            timezone: Some("europe/paris".into()),
            proactive: Some(
                ProactiveSettings::new(Duration::from_secs(7200), "check")
                    .active_hours(ActiveHours::parse("08:00", "21:00").unwrap())
            ),
            ..TimeSettings::default()
        })
        .await
        .is_ok()
    );
}

/// Takes no arguments.
#[derive(serde::Deserialize, JsonSchema)]
struct WaitArgs {}

async fn quick(_args: WaitArgs, _cx: ToolCx) -> Result<String, ToolError> {
    Ok("done".into())
}

fn budget_agent(budget: Duration) -> AgentDef {
    AgentDef::new("worker")
        .model("scripted/model")
        .with_tool(tool_fn("quick", quick))
        .time(TimeSettings {
            timestamps: false,
            turn_budget: Some(budget),
            ..TimeSettings::default()
        })
}

#[tokio::test]
async fn tool_results_carry_the_turn_budget() {
    let provider = Arc::new(ScriptedProvider::new(
        "scripted",
        vec![call("c1", "quick"), answer("finished")],
    ));
    let rt = BorrilRuntime::builder()
        .provider(provider.clone())
        .agent(budget_agent(Duration::from_secs(600)))
        .build()
        .await
        .unwrap();
    let result = rt.session("worker", "u1").run("go").await.unwrap();
    assert_eq!(result.text, "finished");
    let requests = provider.seen_requests();
    let results = tool_results(&requests[1]);
    assert_eq!(results.len(), 1);
    let text = results[0].as_str().unwrap();
    assert!(text.starts_with("done\n\n[time: "), "{text}");
    assert!(
        text.ends_with(" left]") && text.contains(" used, "),
        "{text}"
    );
    assert!(notices(&requests[1]).is_empty());
}

#[tokio::test]
async fn a_tool_still_running_when_the_budget_expires_is_stopped() {
    let cancelled = Arc::new(AtomicBool::new(false));
    let seen = cancelled.clone();
    let stuck = tool_fn("stuck", move |_args: WaitArgs, cx: ToolCx| {
        let seen = seen.clone();
        async move {
            tokio::select! {
                () = cx.cancel.cancelled() => {
                    seen.store(true, Ordering::SeqCst);
                    Ok::<_, ToolError>("cancelled".to_string())
                }
                () = tokio::time::sleep(Duration::from_secs(30)) => Ok("finished".to_string()),
            }
        }
    });
    let provider = Arc::new(ScriptedProvider::new(
        "scripted",
        vec![
            call("c1", "stuck"),
            vec![
                ProviderEvent::TextDelta("Partial answer.".into()),
                ProviderEvent::ToolCallReady {
                    index: 0,
                    call_id: "c2".into(),
                    name: "quick".into(),
                    args: json!({}),
                },
                ProviderEvent::Completed {
                    stop_reason: StopReason::ToolUse,
                    usage: TokenUsage::default(),
                },
            ],
        ],
    ));
    let rt = BorrilRuntime::builder()
        .provider(provider.clone())
        .agent(budget_agent(Duration::from_secs(1)).with_tool(stuck))
        .build()
        .await
        .unwrap();
    let started = Instant::now();
    let result = rt.session("worker", "u1").run("go").await.unwrap();
    assert!(started.elapsed() < Duration::from_secs(10));
    assert!(
        matches!(result.outcome, TurnOutcome::Completed { .. }),
        "{:?}",
        result.outcome
    );
    assert_eq!(result.text, "Partial answer.");
    assert!(cancelled.load(Ordering::SeqCst));
    let requests = provider.seen_requests();
    assert_eq!(requests.len(), 2);
    let results = tool_results(&requests[1]);
    assert_eq!(results.len(), 1);
    let text = results[0].as_str().unwrap();
    assert!(
        text.starts_with("Stopped: this turn used up its time budget while the tool was running."),
        "{text}"
    );
    assert!(text.ends_with(" used, 0s left]"), "{text}");
    assert!(
        notices(&requests[1])
            .iter()
            .any(|n| n.contains("used up its time budget")),
        "{:?}",
        notices(&requests[1])
    );
    rt.shutdown().await;
}

#[tokio::test]
async fn raw_templates_get_validated_and_canonical_zones() {
    let rt = BorrilRuntime::builder()
        .provider(Arc::new(ScriptedProvider::new("scripted", vec![])))
        .build()
        .await
        .unwrap();
    let spec = |id: &str, zone: &str| {
        let mut spec = AgentDef::new(id)
            .model("scripted/model")
            .into_template_spec(&std::collections::HashMap::new(), None)
            .unwrap();
        spec.time.timezone = Some(zone.into());
        spec
    };
    let err = rt
        .register_template(spec("raw", "Berlin"))
        .await
        .err()
        .unwrap();
    assert!(matches!(err, RuntimeError::Validation(_)), "{err}");
    assert!(
        err.to_string()
            .contains("template 'raw': unknown time zone 'Berlin'"),
        "{err}"
    );
    rt.register_template(spec("raw", "europe/berlin"))
        .await
        .unwrap();
    assert_eq!(
        rt.session("raw", "u1").timezone().await.unwrap(),
        "Europe/Berlin"
    );
}

struct CountingStore {
    inner: Arc<SqliteStore>,
    timezone_reads: AtomicUsize,
    claims: AtomicUsize,
}

#[async_trait]
impl BorrilStore for CountingStore {
    async fn claim_and_hydrate(
        &self,
        instance_id: &InstanceId,
        owner_boot_id: &str,
        lease_ms: u64,
        now_ms: u64,
    ) -> Result<HydratedInstance, StoreError> {
        self.claims.fetch_add(1, Ordering::SeqCst);
        self.inner
            .claim_and_hydrate(instance_id, owner_boot_id, lease_ms, now_ms)
            .await
    }
    async fn renew_lease_fenced(
        &self,
        instance_id: &InstanceId,
        expected_fence: u64,
        new_lease_expires_at_ms: u64,
        now_ms: u64,
    ) -> Result<(), StoreError> {
        self.inner
            .renew_lease_fenced(instance_id, expected_fence, new_lease_expires_at_ms, now_ms)
            .await
    }
    async fn enqueue_mailbox(
        &self,
        instance_id: &InstanceId,
        envelope: &Envelope,
        idempotency_key: Option<&str>,
    ) -> Result<EnqueueResult, StoreError> {
        self.inner
            .enqueue_mailbox(instance_id, envelope, idempotency_key)
            .await
    }
    async fn pop_mailbox_fenced(
        &self,
        instance_id: &InstanceId,
        expected_fence: u64,
    ) -> Result<Option<QueuedMailboxItem>, StoreError> {
        self.inner
            .pop_mailbox_fenced(instance_id, expected_fence)
            .await
    }
    async fn set_mailbox_status_fenced(
        &self,
        instance_id: &InstanceId,
        expected_fence: u64,
        row_id: i64,
        status: &str,
    ) -> Result<(), StoreError> {
        self.inner
            .set_mailbox_status_fenced(instance_id, expected_fence, row_id, status)
            .await
    }
    async fn append_frame_fenced(
        &self,
        instance_id: &InstanceId,
        expected_fence: u64,
        entries: &[FrameEntry],
        events: &[HostEvent],
        host_truth_baseline: Option<&Value>,
        lease_ms: u64,
        now_ms: u64,
    ) -> Result<(), StoreError> {
        self.inner
            .append_frame_fenced(
                instance_id,
                expected_fence,
                entries,
                events,
                host_truth_baseline,
                lease_ms,
                now_ms,
            )
            .await
    }
    async fn persist_suspension_fenced(
        &self,
        instance_id: &InstanceId,
        expected_fence: u64,
        snapshot: &SuspendedSnapshot,
        events: &[HostEvent],
        now_ms: u64,
    ) -> Result<(), StoreError> {
        self.inner
            .persist_suspension_fenced(instance_id, expected_fence, snapshot, events, now_ms)
            .await
    }
    async fn clear_suspension_fenced(
        &self,
        instance_id: &InstanceId,
        expected_fence: u64,
        events: &[HostEvent],
        now_ms: u64,
    ) -> Result<(), StoreError> {
        self.inner
            .clear_suspension_fenced(instance_id, expected_fence, events, now_ms)
            .await
    }
    async fn append_durable_event_fenced(
        &self,
        instance_id: &InstanceId,
        expected_fence: u64,
        event: &HostEvent,
        now_ms: u64,
    ) -> Result<u64, StoreError> {
        self.inner
            .append_durable_event_fenced(instance_id, expected_fence, event, now_ms)
            .await
    }
    async fn commit_turn_fenced(
        &self,
        instance_id: &InstanceId,
        expected_fence: u64,
        turn_id: &str,
        outcome: &TurnOutcome,
        cost: &borril_kernel::TurnCost,
        core_profile: &CoreProfile,
        core_profile_baseline: Option<&CoreProfile>,
        lease_ms: u64,
        now_ms: u64,
    ) -> Result<(), StoreError> {
        self.inner
            .commit_turn_fenced(
                instance_id,
                expected_fence,
                turn_id,
                outcome,
                cost,
                core_profile,
                core_profile_baseline,
                lease_ms,
                now_ms,
            )
            .await
    }
    async fn advance_checkpoint_fenced(
        &self,
        instance_id: &InstanceId,
        expected_fence: u64,
        new_checkpoint_seq: u64,
        summary: &str,
        core_profile_baseline: &CoreProfile,
        host_truth_baseline: &Value,
        thinking_floor_seq: u64,
        now_ms: u64,
    ) -> Result<(), StoreError> {
        self.inner
            .advance_checkpoint_fenced(
                instance_id,
                expected_fence,
                new_checkpoint_seq,
                summary,
                core_profile_baseline,
                host_truth_baseline,
                thinking_floor_seq,
                now_ms,
            )
            .await
    }
    async fn release_lease_fenced(
        &self,
        instance_id: &InstanceId,
        expected_fence: u64,
        target_lifecycle: &str,
        now_ms: u64,
    ) -> Result<(), StoreError> {
        self.inner
            .release_lease_fenced(instance_id, expected_fence, target_lifecycle, now_ms)
            .await
    }
    async fn events_since(
        &self,
        instance_id: &InstanceId,
        after_seq: u64,
        limit: usize,
    ) -> Result<Vec<DurableEventRecord>, StoreError> {
        self.inner.events_since(instance_id, after_seq, limit).await
    }
    async fn interaction_answer(
        &self,
        instance_id: &InstanceId,
        interaction_id: &str,
    ) -> Result<Option<DurableEventRecord>, StoreError> {
        self.inner
            .interaction_answer(instance_id, interaction_id)
            .await
    }
    async fn reap_orphaned_leases(
        &self,
        current_boot_id: &str,
        now_ms: u64,
        exclusive: bool,
        limit: usize,
    ) -> Result<Vec<String>, StoreError> {
        self.inner
            .reap_orphaned_leases(current_boot_id, now_ms, exclusive, limit)
            .await
    }
    async fn list_own_leases_page(
        &self,
        boot_id: &str,
        now_ms: u64,
        limit: usize,
        after_instance: Option<&InstanceId>,
    ) -> Result<Vec<(InstanceId, u64)>, StoreError> {
        self.inner
            .list_own_leases_page(boot_id, now_ms, limit, after_instance)
            .await
    }
    async fn checkpoint_wal(&self) -> Result<(), StoreError> {
        self.inner.checkpoint_wal().await
    }
    async fn vault_insert(&self, entry: &VaultEntry) -> Result<(), StoreError> {
        self.inner.vault_insert(entry).await
    }
    async fn vault_recall(
        &self,
        namespace: &str,
        query: &str,
        limit: usize,
    ) -> Result<Vec<VaultEntry>, StoreError> {
        self.inner.vault_recall(namespace, query, limit).await
    }
    async fn vault_record_citation(&self, entry_id: &str, now_ms: u64) -> Result<(), StoreError> {
        self.inner.vault_record_citation(entry_id, now_ms).await
    }
    async fn store_artifact(&self, artifact: &ArtifactRecord) -> Result<(), StoreError> {
        self.inner.store_artifact(artifact).await
    }
    async fn load_artifact(&self, artifact_id: &str) -> Result<Option<ArtifactRecord>, StoreError> {
        self.inner.load_artifact(artifact_id).await
    }
    async fn list_artifacts(
        &self,
        instance_id: &InstanceId,
        turn_id: Option<&str>,
        limit: usize,
    ) -> Result<Vec<ArtifactSummary>, StoreError> {
        self.inner.list_artifacts(instance_id, turn_id, limit).await
    }
    async fn append_trace(&self, trace: &TraceRecord) -> Result<(), StoreError> {
        self.inner.append_trace(trace).await
    }
    async fn query_traces(&self, query: &TraceQuery) -> Result<Vec<TraceRecord>, StoreError> {
        self.inner.query_traces(query).await
    }
    async fn metrics_summary(&self, query: &MetricsQuery) -> Result<MetricsSummary, StoreError> {
        self.inner.metrics_summary(query).await
    }
    async fn inspect_instance(
        &self,
        instance_id: &InstanceId,
    ) -> Result<Option<InstanceInspection>, StoreError> {
        self.inner.inspect_instance(instance_id).await
    }
    async fn list_instances(
        &self,
        query: &InstanceListQuery,
    ) -> Result<Vec<InstanceInspection>, StoreError> {
        self.inner.list_instances(query).await
    }
    async fn list_frame_entries(
        &self,
        instance_id: &InstanceId,
        after_seq: u64,
        limit: usize,
    ) -> Result<Vec<FrameEntry>, StoreError> {
        self.inner
            .list_frame_entries(instance_id, after_seq, limit)
            .await
    }
    async fn pending_mailbox_count(&self, instance_id: &InstanceId) -> Result<u64, StoreError> {
        self.inner.pending_mailbox_count(instance_id).await
    }

    async fn remove_queued_turn(
        &self,
        instance_id: &InstanceId,
        turn_id: &str,
    ) -> Result<bool, StoreError> {
        self.inner.remove_queued_turn(instance_id, turn_id).await
    }
    #[allow(clippy::too_many_arguments)]
    async fn apply_head_move_fenced(
        &self,
        instance_id: &InstanceId,
        expected_fence: u64,
        entries: &[FrameEntry],
        event: &borril_kernel::HostEvent,
        last_message_at_ms: Option<u64>,
        dispatch: Option<&borril_kernel::Envelope>,
        lease_ms: u64,
        now_ms: u64,
    ) -> Result<(), StoreError> {
        self.inner
            .apply_head_move_fenced(
                instance_id,
                expected_fence,
                entries,
                event,
                last_message_at_ms,
                dispatch,
                lease_ms,
                now_ms,
            )
            .await
    }
    async fn fork_instance(
        &self,
        source: &InstanceId,
        target: &InstanceId,
        allow_idle_active: bool,
        now_ms: u64,
    ) -> Result<(), StoreError> {
        self.inner
            .fork_instance(source, target, allow_idle_active, now_ms)
            .await
    }
    async fn release_lease_on_crash_fenced(
        &self,
        instance_id: &InstanceId,
        expected_fence: u64,
        now_ms: u64,
        counts_attempt: bool,
    ) -> Result<(), StoreError> {
        self.inner
            .release_lease_on_crash_fenced(instance_id, expected_fence, now_ms, counts_attempt)
            .await
    }
    async fn list_recovery_queue_page(
        &self,
        limit: usize,
        after_instance: Option<&InstanceId>,
    ) -> Result<Vec<InstanceId>, StoreError> {
        self.inner
            .list_recovery_queue_page(limit, after_instance)
            .await
    }
    async fn cancel_suspended_instance(
        &self,
        instance_id: &InstanceId,
        detail: &str,
        now_ms: u64,
    ) -> Result<bool, StoreError> {
        self.inner
            .cancel_suspended_instance(instance_id, detail, now_ms)
            .await
    }
    async fn insert_pending_steer_fenced(
        &self,
        instance_id: &InstanceId,
        expected_fence: u64,
        turn_id: &str,
        steer: &borril_kernel::SteerMessage,
    ) -> Result<u64, borril_runtime::store::StoreError> {
        self.inner
            .insert_pending_steer_fenced(instance_id, expected_fence, turn_id, steer)
            .await
    }
    async fn load_pending_steers(
        &self,
        instance_id: &InstanceId,
    ) -> Result<Vec<(String, borril_kernel::SteerMessage)>, borril_runtime::store::StoreError> {
        self.inner.load_pending_steers(instance_id).await
    }

    async fn put_tool_receipt_fenced(
        &self,
        instance_id: &InstanceId,
        expected_fence: u64,
        receipt: &borril_kernel::ToolReceipt,
    ) -> Result<(), borril_runtime::store::StoreError> {
        self.inner
            .put_tool_receipt_fenced(instance_id, expected_fence, receipt)
            .await
    }

    async fn insert_client_token(
        &self,
        token: &borril_runtime::StoredClientToken,
    ) -> Result<bool, borril_runtime::store::StoreError> {
        self.inner.insert_client_token(token).await
    }

    async fn client_token(
        &self,
        token_id: &str,
    ) -> Result<Option<borril_runtime::StoredClientToken>, borril_runtime::store::StoreError> {
        self.inner.client_token(token_id).await
    }

    async fn live_client_tokens(
        &self,
        token_ids: &[String],
        now_ms: u64,
    ) -> Result<Vec<String>, borril_runtime::store::StoreError> {
        self.inner.live_client_tokens(token_ids, now_ms).await
    }

    async fn list_client_tokens(
        &self,
        instance_id: &InstanceId,
        now_ms: u64,
    ) -> Result<Vec<borril_runtime::ClientGrant>, borril_runtime::store::StoreError> {
        self.inner.list_client_tokens(instance_id, now_ms).await
    }

    async fn revoke_client_tokens(
        &self,
        instance_id: &InstanceId,
        token_id: Option<&str>,
        now_ms: u64,
    ) -> Result<u64, borril_runtime::store::StoreError> {
        self.inner
            .revoke_client_tokens(instance_id, token_id, now_ms)
            .await
    }

    async fn load_tool_receipts(
        &self,
        instance_id: &InstanceId,
    ) -> Result<Vec<(borril_kernel::ToolReceipt, bool)>, borril_runtime::store::StoreError> {
        self.inner.load_tool_receipts(instance_id).await
    }
    async fn set_instance_model(
        &self,
        instance_id: &InstanceId,
        expected_fence: Option<u64>,
        model: Option<&borril_kernel::ModelRef>,
        now_ms: u64,
    ) -> Result<(), StoreError> {
        self.inner
            .set_instance_model(instance_id, expected_fence, model, now_ms)
            .await
    }

    async fn set_instance_permission_mode(
        &self,
        instance_id: &InstanceId,
        mode: Option<borril_kernel::PermissionMode>,
        now_ms: u64,
    ) -> Result<(), StoreError> {
        self.inner
            .set_instance_permission_mode(instance_id, mode, now_ms)
            .await
    }
    async fn persist_judge_wait_fenced(
        &self,
        instance_id: &InstanceId,
        expected_fence: u64,
        snapshot: &borril_kernel::SuspendedSnapshot,
        now_ms: u64,
    ) -> Result<(), StoreError> {
        self.inner
            .persist_judge_wait_fenced(instance_id, expected_fence, snapshot, now_ms)
            .await
    }
    async fn gc(&self, policy: &RetentionPolicy) -> Result<GcStats, StoreError> {
        self.inner.gc(policy).await
    }
    async fn arm_idle_compaction_fenced(
        &self,
        instance_id: &InstanceId,
        expected_fence: u64,
        due_at_ms: u64,
        cache_expires_at_ms: u64,
        port_id: &str,
        use_fallback: bool,
        now_ms: u64,
    ) -> Result<(), StoreError> {
        self.inner
            .arm_idle_compaction_fenced(
                instance_id,
                expected_fence,
                due_at_ms,
                cache_expires_at_ms,
                port_id,
                use_fallback,
                now_ms,
            )
            .await
    }
    async fn clear_idle_compaction(&self, instance_id: &InstanceId) -> Result<(), StoreError> {
        self.inner.clear_idle_compaction(instance_id).await
    }
    async fn take_due_idle_compactions(
        &self,
        now_ms: u64,
        limit: usize,
    ) -> Result<Vec<DueIdleCompaction>, StoreError> {
        self.inner.take_due_idle_compactions(now_ms, limit).await
    }
    async fn create_schedule(
        &self,
        schedule: &Schedule,
        expected_fence: Option<u64>,
        max_active: Option<usize>,
    ) -> Result<(), StoreError> {
        self.inner
            .create_schedule(schedule, expected_fence, max_active)
            .await
    }
    async fn list_schedules(&self, instance_id: &InstanceId) -> Result<Vec<Schedule>, StoreError> {
        self.inner.list_schedules(instance_id).await
    }
    async fn cancel_schedule(
        &self,
        instance_id: &InstanceId,
        schedule_id: &str,
        expected_fence: Option<u64>,
        now_ms: u64,
    ) -> Result<bool, StoreError> {
        self.inner
            .cancel_schedule(instance_id, schedule_id, expected_fence, now_ms)
            .await
    }
    async fn take_due_schedules(
        &self,
        now_ms: u64,
        limit: usize,
    ) -> Result<Vec<DueSchedule>, StoreError> {
        self.inner.take_due_schedules(now_ms, limit).await
    }
    async fn ack_schedule_dispatch(
        &self,
        schedule_id: &str,
        dispatch_id: &str,
    ) -> Result<(), StoreError> {
        self.inner
            .ack_schedule_dispatch(schedule_id, dispatch_id)
            .await
    }
    async fn set_instance_timezone(
        &self,
        instance_id: &InstanceId,
        timezone: Option<&str>,
        now_ms: u64,
    ) -> Result<(), StoreError> {
        self.inner
            .set_instance_timezone(instance_id, timezone, now_ms)
            .await
    }
    async fn instance_timezone(
        &self,
        instance_id: &InstanceId,
    ) -> Result<Option<String>, StoreError> {
        self.timezone_reads.fetch_add(1, Ordering::SeqCst);
        self.inner.instance_timezone(instance_id).await
    }
    async fn durable_event_cursor(&self) -> Result<u64, borril_runtime::store::StoreError> {
        self.inner.durable_event_cursor().await
    }
    async fn event_log_id(&self) -> Result<String, borril_runtime::store::StoreError> {
        self.inner.event_log_id().await
    }
    async fn renew_event_log_id(&self) -> Result<String, borril_runtime::store::StoreError> {
        self.inner.renew_event_log_id().await
    }
    async fn proactive_events_after(
        &self,
        template_id: Option<&str>,
        after_cursor: u64,
        limit: usize,
    ) -> Result<Vec<borril_runtime::store::ProactiveEventRecord>, borril_runtime::store::StoreError>
    {
        self.inner
            .proactive_events_after(template_id, after_cursor, limit)
            .await
    }
    async fn arm_schedule(
        &self,
        schedule: &borril_runtime::store::Schedule,
    ) -> Result<(), borril_runtime::store::StoreError> {
        self.inner.arm_schedule(schedule).await
    }
    async fn get_schedule(
        &self,
        schedule_id: &str,
    ) -> Result<Option<borril_runtime::store::Schedule>, borril_runtime::store::StoreError> {
        self.inner.get_schedule(schedule_id).await
    }
    async fn record_schedule_use(
        &self,
        schedule_id: &str,
        period: i64,
        limit: u32,
    ) -> Result<bool, borril_runtime::store::StoreError> {
        self.inner
            .record_schedule_use(schedule_id, period, limit)
            .await
    }
    async fn delete_instance(
        &self,
        instance_id: &InstanceId,
        owner_boot_id: &str,
        now_ms: u64,
    ) -> Result<borril_runtime::store::InstanceDeletion, borril_runtime::store::StoreError> {
        self.inner
            .delete_instance(instance_id, owner_boot_id, now_ms)
            .await
    }
    async fn export_instance(
        &self,
        instance_id: &InstanceId,
        now_ms: u64,
    ) -> Result<Option<borril_runtime::store::InstanceExport>, borril_runtime::store::StoreError>
    {
        self.inner.export_instance(instance_id, now_ms).await
    }
    async fn has_idempotency_key(
        &self,
        instance_id: &InstanceId,
        idempotency_key: &str,
    ) -> Result<bool, borril_runtime::store::StoreError> {
        self.inner
            .has_idempotency_key(instance_id, idempotency_key)
            .await
    }
    async fn spend_since(
        &self,
        key: &str,
        since_ms: u64,
    ) -> Result<Vec<borril_runtime::store::SpendBucket>, borril_runtime::store::StoreError> {
        self.inner.spend_since(key, since_ms).await
    }
    async fn daily_spend_cap(
        &self,
        key: &str,
    ) -> Result<Option<borril_kernel::Limit<u64>>, borril_runtime::store::StoreError> {
        self.inner.daily_spend_cap(key).await
    }
    async fn set_daily_spend_cap(
        &self,
        key: &str,
        cap: Option<borril_kernel::Limit<u64>>,
        now_ms: u64,
    ) -> Result<(), borril_runtime::store::StoreError> {
        self.inner.set_daily_spend_cap(key, cap, now_ms).await
    }
    async fn forget_spend(&self, key: &str) -> Result<(), StoreError> {
        self.inner.forget_spend(key).await
    }
    async fn instances_with_template(
        &self,
        template_id: &str,
    ) -> Result<Vec<InstanceId>, StoreError> {
        self.inner.instances_with_template(template_id).await
    }

    async fn instances_with_key(
        &self,
        key: &str,
    ) -> Result<Vec<InstanceId>, borril_runtime::store::StoreError> {
        self.inner.instances_with_key(key).await
    }
    async fn subagent_tree(
        &self,
        instance_id: &InstanceId,
    ) -> Result<Vec<InstanceId>, borril_runtime::store::StoreError> {
        self.inner.subagent_tree(instance_id).await
    }
    async fn begin_deletion(
        &self,
        instance_id: &InstanceId,
        owner_boot_id: &str,
        lease_ms: u64,
        now_ms: u64,
        take_over: bool,
    ) -> Result<Vec<InstanceId>, borril_runtime::store::StoreError> {
        self.inner
            .begin_deletion(instance_id, owner_boot_id, lease_ms, now_ms, take_over)
            .await
    }
    async fn pending_deletions(
        &self,
        owner_boot_id: &str,
        now_ms: u64,
        take_over: bool,
    ) -> Result<Vec<InstanceId>, borril_runtime::store::StoreError> {
        self.inner
            .pending_deletions(owner_boot_id, now_ms, take_over)
            .await
    }
    async fn store_turn_artifact(
        &self,
        artifact: &borril_runtime::store::ArtifactRecord,
    ) -> Result<bool, borril_runtime::store::StoreError> {
        self.inner.store_turn_artifact(artifact).await
    }
    async fn append_turn_trace(
        &self,
        trace: &borril_runtime::store::TraceRecord,
    ) -> Result<bool, borril_runtime::store::StoreError> {
        self.inner.append_turn_trace(trace).await
    }
    async fn append_instance_trace(
        &self,
        trace: &borril_runtime::store::TraceRecord,
    ) -> Result<bool, borril_runtime::store::StoreError> {
        self.inner.append_instance_trace(trace).await
    }
    async fn vault_insert_for_turn(
        &self,
        instance_id: &InstanceId,
        entry: &borril_runtime::store::VaultEntry,
    ) -> Result<bool, borril_runtime::store::StoreError> {
        self.inner.vault_insert_for_turn(instance_id, entry).await
    }
    async fn instance_exists(
        &self,
        instance_id: &InstanceId,
    ) -> Result<bool, borril_runtime::store::StoreError> {
        self.inner.instance_exists(instance_id).await
    }
    async fn rearm_failed_schedule(
        &self,
        schedule_id: &str,
        dispatch_id: &str,
        next_fire_at_ms: u64,
        max_fire_count: u64,
    ) -> Result<bool, borril_runtime::store::StoreError> {
        self.inner
            .rearm_failed_schedule(schedule_id, dispatch_id, next_fire_at_ms, max_fire_count)
            .await
    }
    async fn defer_schedule_firing(
        &self,
        schedule_id: &str,
        dispatch_id: &str,
        next_fire_at_ms: u64,
    ) -> Result<bool, StoreError> {
        self.inner
            .defer_schedule_firing(schedule_id, dispatch_id, next_fire_at_ms)
            .await
    }
    async fn bring_schedule_forward(
        &self,
        schedule_id: &str,
        next_fire_at_ms: u64,
    ) -> Result<bool, StoreError> {
        self.inner
            .bring_schedule_forward(schedule_id, next_fire_at_ms)
            .await
    }
    async fn create_subagent(
        &self,
        record: &borril_runtime::store::SubagentRecord,
        seed: &borril_runtime::store::SubagentSeed,
    ) -> Result<(borril_runtime::store::SubagentRecord, bool), borril_runtime::store::StoreError>
    {
        self.inner.create_subagent(record, seed).await
    }
    async fn subagent(
        &self,
        subagent_id: &str,
    ) -> Result<Option<borril_runtime::store::SubagentRecord>, borril_runtime::store::StoreError>
    {
        self.inner.subagent(subagent_id).await
    }
    async fn list_subagents(
        &self,
        parent_id: &InstanceId,
    ) -> Result<Vec<borril_runtime::store::SubagentRecord>, borril_runtime::store::StoreError> {
        self.inner.list_subagents(parent_id).await
    }
    async fn begin_subagent_run(
        &self,
        subagent_id: &str,
        now_ms: u64,
    ) -> Result<u32, borril_runtime::store::StoreError> {
        self.inner.begin_subagent_run(subagent_id, now_ms).await
    }
    async fn discard_subagent(
        &self,
        subagent_id: &str,
        now_ms: u64,
    ) -> Result<Vec<String>, borril_runtime::store::StoreError> {
        self.inner.discard_subagent(subagent_id, now_ms).await
    }
    async fn notebook_get(
        &self,
        instance_id: &InstanceId,
        path: &str,
    ) -> Result<Option<borril_runtime::store::NotebookDoc>, borril_runtime::store::StoreError> {
        self.inner.notebook_get(instance_id, path).await
    }
    async fn notebook_put(
        &self,
        doc: &borril_runtime::store::NotebookDoc,
    ) -> Result<(), borril_runtime::store::StoreError> {
        self.inner.notebook_put(doc).await
    }
    async fn notebook_put_if_rev(
        &self,
        doc: &borril_runtime::store::NotebookDoc,
        expected_rev: Option<&str>,
    ) -> Result<bool, borril_runtime::store::StoreError> {
        self.inner.notebook_put_if_rev(doc, expected_rev).await
    }
    async fn notebook_delete_if_rev(
        &self,
        instance_id: &InstanceId,
        path: &str,
        expected_rev: &str,
    ) -> Result<bool, StoreError> {
        self.inner
            .notebook_delete_if_rev(instance_id, path, expected_rev)
            .await
    }
    async fn notebook_delete(
        &self,
        instance_id: &InstanceId,
        path: &str,
    ) -> Result<bool, borril_runtime::store::StoreError> {
        self.inner.notebook_delete(instance_id, path).await
    }
    async fn notebook_list(
        &self,
        instance_id: &InstanceId,
        prefix: Option<&str>,
    ) -> Result<Vec<borril_runtime::store::NotebookEntry>, borril_runtime::store::StoreError> {
        self.inner.notebook_list(instance_id, prefix).await
    }
    async fn notebook_pinned(
        &self,
        instance_id: &InstanceId,
    ) -> Result<Vec<borril_runtime::store::NotebookDoc>, borril_runtime::store::StoreError> {
        self.inner.notebook_pinned(instance_id).await
    }
    async fn notebook_usage(
        &self,
        instance_id: &InstanceId,
    ) -> Result<borril_runtime::store::NotebookUsage, borril_runtime::store::StoreError> {
        self.inner.notebook_usage(instance_id).await
    }
}

#[tokio::test]
async fn turns_read_the_zone_from_memory_and_see_changes_while_resident() {
    let store = Arc::new(CountingStore {
        inner: Arc::new(SqliteStore::open_in_memory().unwrap()),
        timezone_reads: AtomicUsize::new(0),
        claims: AtomicUsize::new(0),
    });
    let provider = Arc::new(ScriptedProvider::new(
        "scripted",
        vec![
            answer("one"),
            answer("two"),
            answer("three"),
            answer("four"),
        ],
    ));
    let agent = AgentDef::new("assistant")
        .model("scripted/model")
        .idle_evict(Duration::from_secs(60))
        .time(TimeSettings {
            timezone: Some("Europe/Berlin".into()),
            ..TimeSettings::default()
        });
    let rt = runtime(store.clone(), provider.clone(), agent).await;
    let id = InstanceId::new("assistant", "u1");
    let session = rt.session("assistant", "u1");

    session.set_timezone("Asia/Tokyo").await.unwrap();
    session.run("one").await.unwrap();
    assert!(rt.is_resident(&id).await);
    session.run("two").await.unwrap();
    session.set_timezone("America/New_York").await.unwrap();
    session.run("three").await.unwrap();
    rt.set_timezone(&id, None).await.unwrap();
    session.run("four").await.unwrap();
    assert!(rt.is_resident(&id).await);

    assert_eq!(store.claims.load(Ordering::SeqCst), 1);
    assert_eq!(store.timezone_reads.load(Ordering::SeqCst), 0);
    let requests = provider.seen_requests();
    let texts = user_texts(&requests[3]);
    assert_eq!(texts.len(), 4);
    for (text, suffix) in texts.iter().zip([
        " Asia/Tokyo]\none",
        "]\ntwo",
        " America/New_York · time zone or offset changed; no action needed]\nthree",
        " Europe/Berlin · time zone or offset changed; no action needed]\nfour",
    ]) {
        assert!(text.ends_with(suffix), "{text}");
    }
    rt.shutdown().await;
}

#[tokio::test]
async fn a_redelivered_turn_continues_its_time_budget() {
    let dir = std::env::temp_dir().join(format!("borril-redeliver-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let db = dir.join("borril.db");
    let id = InstanceId::new("worker", "u1");
    let store = Arc::new(SqliteStore::open_file(&db).unwrap());
    store
        .enqueue_mailbox(
            &id,
            &Envelope {
                turn_id: "turn_crashed".into(),
                port_id: DEFAULT_PORT_ID.into(),
                sender: SenderRef::Host,
                payload: json!({ "message": "go" }),
                attachments: Vec::new(),
                host_truth: None,
                timestamp_ms: now_ms(),
                preamble: Vec::new(),
                provenance: Default::default(),
            },
            None,
        )
        .await
        .unwrap();
    let crashed = store
        .claim_and_hydrate(&id, "crashed-boot", 1, now_ms())
        .await
        .unwrap();
    let claimed = store
        .pop_mailbox_fenced(&id, crashed.fence)
        .await
        .unwrap()
        .unwrap();
    rusqlite::Connection::open(&db)
        .unwrap()
        .execute(
            "UPDATE mailbox SET turn_started_at_ms = turn_started_at_ms - 120000 WHERE id = ?1",
            [claimed.row_id],
        )
        .unwrap();
    tokio::time::sleep(Duration::from_millis(5)).await;

    let provider = Arc::new(ScriptedProvider::new(
        "scripted",
        vec![answer("Out of time.")],
    ));
    let rt = runtime(
        store,
        provider.clone(),
        budget_agent(Duration::from_secs(60)),
    )
    .await;
    rt.reap_orphans_on_boot().await.unwrap();
    rt.wake_queued_instances().await.unwrap();
    wait_for_finished(&rt, &id, 1).await;

    let requests = provider.seen_requests();
    assert_eq!(requests.len(), 1);
    assert!(
        notices(&requests[0])
            .iter()
            .any(|n| n.contains("used up its time budget")),
        "{:?}",
        notices(&requests[0])
    );
    let outcome = rt
        .events_since(&id, 0, 100)
        .await
        .unwrap()
        .into_iter()
        .find_map(|r| match r.event {
            HostEvent::TurnFinished {
                turn_id, outcome, ..
            } if turn_id == "turn_crashed" => Some(outcome),
            _ => None,
        })
        .unwrap();
    assert!(
        matches!(outcome, TurnOutcome::Completed { .. }),
        "{outcome:?}"
    );
    rt.shutdown().await;
    let _ = std::fs::remove_dir_all(&dir);
}
