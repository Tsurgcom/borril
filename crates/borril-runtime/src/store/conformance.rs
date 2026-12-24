//! Behaviour every [`BorrilStore`] backend must have, checked against a live backend.
//!
//! A backend crate implements [`ConformanceBackend`] and calls [`run_conformance`] from a
//! test. Every check starts from an empty store, so checks never see each other's rows.

use std::collections::BTreeSet;
use std::panic::AssertUnwindSafe;

use async_trait::async_trait;
use borril_kernel::{
    CoreProfile, EntryMetadata, Envelope, FailureCode, FrameEntry, FrameEntryKind, FrameLog,
    HeadMoveReport, HostEvent, InstanceId, JUDGE_INTERACTION_KIND, OnSteerPolicy,
    PendingInteraction, PendingToolCall, PermissionMode, ResumePoint, SenderRef, SteerMessage,
    SuspendedSnapshot, TokenUsage, ToolCallResult, ToolCallSlot, ToolReceipt, TrustLevel,
    TurnOutcome,
};
use futures::FutureExt;
use serde_json::json;

use super::*;
use crate::client_token::{ClientDetail, ClientPermission};

/// Creates and reopens stores of one backend for [`run_conformance`].
#[async_trait]
pub trait ConformanceBackend: Send + Sync {
    /// The store the backend opens.
    type Store: BorrilStore + 'static;
    /// Where a store keeps its data, such as a file path or a database schema.
    type Location: Send + Sync;

    /// Opens a new, empty store and returns it with its location.
    async fn create(&self) -> (Self::Store, Self::Location);

    /// Closes `store` and opens the store at `location` again, as a restarted process would.
    ///
    /// A backend that keeps nothing once its store is closed, such as an in-memory database,
    /// returns `store` unchanged.
    async fn reopen(&self, store: Self::Store, location: &Self::Location) -> Self::Store;
}

macro_rules! checks {
    ($backend:expr, $($check:ident),* $(,)?) => {{
        let mut failed = Vec::new();
        $(
            let (store, location) = $backend.create().await;
            if AssertUnwindSafe($check($backend, store, &location))
                .catch_unwind()
                .await
                .is_err()
            {
                failed.push(stringify!($check));
            }
        )*
        failed
    }};
}

/// Runs every conformance check against `backend`, each on a new store.
///
/// # Panics
///
/// Panics after running all checks when any of them failed, naming the failed checks. Each
/// failure also prints its own assertion message.
pub async fn run_conformance<B: ConformanceBackend>(backend: &B) {
    let failed = checks!(
        backend,
        a_decided_tool_call_is_durable_before_it_runs,
        a_live_lease_excludes_others_and_a_stale_fence_cannot_write,
        mailbox_dedupes_by_idempotency_key_across_restarts,
        mailbox_poison_pill_dead_letters_after_max_attempts,
        a_clean_stop_never_counts_toward_poison_but_a_crash_does,
        an_interrupted_turn_resumes_unless_an_undeclared_call_is_open,
        a_receipt_settles_its_call_until_a_turn_end_commits,
        a_receipt_never_settles_a_later_call_with_the_same_id,
        a_turn_end_keeps_the_receipts_nobody_has_read,
        own_leases_are_listed_once_they_expire_or_hold_up_a_message,
        approval_snapshot_survives_interruption_until_cleared,
        recovery_lists_unclaimed_work_and_suspensions_can_be_cancelled,
        a_schedule_fires_exactly_once_across_a_crash_between_record_and_dispatch,
        schedule_writes_by_the_agent_are_fenced_and_bounded,
        schedules_rearm_and_count_uses_per_period,
        a_deleted_instance_leaves_nothing_behind,
        a_notebook_alone_is_enough_to_find_mark_and_delete_an_instance,
        client_tokens_work_until_they_expire_or_are_revoked,
        a_client_token_alone_is_enough_to_find_and_delete_an_instance,
        notebook_writes_are_refused_while_and_after_their_instance_is_deleted,
        a_subagent_is_not_recorded_once_its_parent_is_deleted,
        instances_are_listed_per_template_with_subagents_of_other_templates,
        turn_writes_land_only_while_their_turn_exists_and_is_not_being_deleted,
        deletion_waits_out_a_live_foreign_lease_and_takes_over_an_expired_one,
        an_exclusive_owner_takes_over_leases_of_dead_boots_at_once,
        orphaned_leases_are_released_a_page_at_a_time,
        a_fork_copies_history_and_leaves_the_source_alone,
        events_since_pages_in_order_per_instance,
        a_recreated_instance_continues_above_its_erased_event_seqs,
        an_interaction_answer_is_found_however_old_it_is,
        proactive_events_list_by_template_in_cursor_order_and_cursors_survive_gc,
        the_event_log_keeps_its_identity_until_replaced_or_renewed,
        advance_checkpoint_fenced_persists_summary_and_enforces_fence,
        idle_compaction_is_due_once_at_its_deadline,
        vault_recall_stays_in_its_namespace,
        a_vault_id_is_replaced_only_in_its_own_namespace,
        a_nul_in_a_recall_query_separates_words,
        subagents_are_recorded_once,
        instance_time_zones_are_stored_and_cleared,
        permission_modes_are_stored_and_cleared,
        model_choices_are_fenced_stored_and_cleared,
        a_judge_wait_keeps_the_lease_and_survives_a_crash,
        artifacts_and_traces_are_listed_per_instance,
        the_last_model_call_is_the_last_one_that_used_the_conversations_cache,
        retention_keeps_artifacts_the_live_context_points_to,
        head_moves_are_atomic_fenced_hidden_and_survive_a_restart,
        pending_steers_are_fenced_survive_a_restart_and_clear_with_their_entry,
        spend_counts_a_users_roots_and_subagents_and_caps_survive_a_restart,
        notebook_documents_persist_list_pin_and_erase_with_instance,
    );
    assert!(failed.is_empty(), "store conformance failed: {failed:?}");
}

async fn restart<B: ConformanceBackend>(
    backend: &B,
    store: B::Store,
    location: &B::Location,
) -> B::Store {
    backend.reopen(store, location).await
}

fn sample_envelope(turn_id: &str, ts: u64) -> Envelope {
    Envelope {
        turn_id: turn_id.to_string(),
        port_id: "chat".to_string(),
        sender: SenderRef::Host,
        payload: json!({"text": "hello"}),
        attachments: Vec::new(),
        host_truth: None,
        timestamp_ms: ts,
        preamble: Vec::new(),
        provenance: Default::default(),
    }
}

fn user_entry(seq: u64, turn_id: &str) -> FrameEntry {
    FrameEntry {
        seq,
        turn_id: turn_id.into(),
        kind: FrameEntryKind::UserInput {
            port_id: "chat".into(),
            payload: json!("hi"),
            attachments: Vec::new(),
        },
        metadata: EntryMetadata::default(),
    }
}

fn tool_call_entry(seq: u64, turn_id: &str, call_id: &str) -> FrameEntry {
    FrameEntry {
        seq,
        turn_id: turn_id.into(),
        kind: FrameEntryKind::AssistantToolCalls {
            text: None,
            calls: vec![PendingToolCall::new(call_id, "fixture_write", json!({}))],
            reasoning_blocks: Vec::new(),
        },
        metadata: EntryMetadata::default(),
    }
}

fn tool_result_entry(seq: u64, turn_id: &str, call_id: &str) -> FrameEntry {
    FrameEntry {
        seq,
        turn_id: turn_id.into(),
        kind: FrameEntryKind::ToolResult(ToolCallResult::error(
            &PendingToolCall::new(call_id, "fixture_write", json!({})),
            json!("written"),
            None,
        )),
        metadata: EntryMetadata::default(),
    }
}

fn completed(text: &str) -> TurnOutcome {
    TurnOutcome::Completed {
        output: json!({ "text": text }),
        usage: TokenUsage::default(),
    }
}

fn finished_turn(event: &HostEvent) -> Option<&str> {
    match event {
        HostEvent::TurnFinished { turn_id, .. } => Some(turn_id),
        _ => None,
    }
}

async fn run_turn<S: BorrilStore + ?Sized>(
    store: &S,
    id: &InstanceId,
    fence: u64,
    seq: u64,
    turn_id: &str,
    now_ms: u64,
) {
    store
        .enqueue_mailbox(id, &sample_envelope(turn_id, now_ms), Some(turn_id))
        .await
        .unwrap();
    store.pop_mailbox_fenced(id, fence).await.unwrap().unwrap();
    store
        .append_frame_fenced(
            id,
            fence,
            &[user_entry(seq, turn_id)],
            &[],
            None,
            60_000,
            now_ms,
        )
        .await
        .unwrap();
    store
        .commit_turn_fenced(
            id,
            fence,
            turn_id,
            &completed(turn_id),
            &borril_kernel::TurnCost::default(),
            &CoreProfile::default(),
            None,
            60_000,
            now_ms,
        )
        .await
        .unwrap();
}

fn approval(turn_id: &str, call_id: &str) -> (SuspendedSnapshot, PendingInteraction) {
    let call = PendingToolCall::new(call_id, "fixture_write", json!({}));
    let interaction = PendingInteraction {
        interaction_id: format!("approve-{call_id}"),
        kind: "tool_approval".into(),
        prompt: "Allow fixture write?".into(),
        payload: json!({}),
        on_steer: OnSteerPolicy::Keep,
    };
    let snapshot = SuspendedSnapshot {
        turn_id: turn_id.into(),
        port_id: "chat".into(),
        interaction: interaction.clone(),
        resume_point: ResumePoint::ToolBatch {
            batch_id: 1,
            interaction_id: interaction.interaction_id.clone(),
            call_id: call_id.into(),
        },
        batch_slots: vec![ToolCallSlot::AwaitingResume {
            call,
            interaction: interaction.clone(),
        }],
        step_index: 1,
        usage: TokenUsage::default(),
        sender: SenderRef::Host,
        guardrails: Default::default(),
        using_fallback: false,
        pending_profile_patches: Vec::new(),
        pending_advisories: Vec::new(),
        gate_retries: 0,
        truncation_retries: 0,
        compactions_this_turn: 0,
        overflow_pruned_this_turn: false,
        overflow_compacted_this_turn: false,
        compaction_stalled: false,
        stream_gen: 0,
        pending_steers: Vec::new(),
        time_used_ms: 0,
        tree_spent_microdollars: 0,
        cost: None,
        judge: None,
    };
    (snapshot, interaction)
}

async fn suspend<S: BorrilStore + ?Sized>(
    store: &S,
    id: &InstanceId,
    turn_id: &str,
    now_ms: u64,
) -> PendingInteraction {
    store
        .enqueue_mailbox(id, &sample_envelope(turn_id, now_ms), None)
        .await
        .unwrap();
    let claimed = store
        .claim_and_hydrate(id, "boot-1", 30_000, now_ms)
        .await
        .unwrap();
    store
        .pop_mailbox_fenced(id, claimed.fence)
        .await
        .unwrap()
        .unwrap();
    store
        .append_frame_fenced(
            id,
            claimed.fence,
            &[tool_call_entry(1, turn_id, "request-1")],
            &[],
            None,
            30_000,
            now_ms + 1,
        )
        .await
        .unwrap();
    let (snapshot, interaction) = approval(turn_id, "request-1");
    store
        .persist_suspension_fenced(id, claimed.fence, &snapshot, &[], now_ms + 2)
        .await
        .unwrap();
    interaction
}

fn schedule(id: &InstanceId, n: &str, kind: ScheduleKind, at_ms: u64) -> Schedule {
    Schedule {
        schedule_id: format!("sch_{n}"),
        instance_id: id.canonical(),
        kind,
        next_fire_at_ms: Some(at_ms),
        interval_ms: (kind == ScheduleKind::Every).then_some(1_000),
        port_id: "ask".into(),
        message: json!({ "message": "wake" }),
        created_by: ScheduleCreator::Host,
        fire_count: 0,
        last_dispatch_id: None,
        cancelled_at_ms: None,
        created_at_ms: 1,
    }
}

async fn dispatch<S: BorrilStore + ?Sized>(store: &S, due: &DueSchedule) -> EnqueueResult {
    let envelope = Envelope {
        turn_id: format!("turn_{}", due.dispatch_id.replace(':', "_")),
        port_id: due.port_id.clone(),
        sender: SenderRef::Host,
        payload: due.message.clone(),
        attachments: Vec::new(),
        host_truth: None,
        timestamp_ms: 0,
        preamble: Vec::new(),
        provenance: Default::default(),
    };
    store
        .enqueue_mailbox(&due.instance_id, &envelope, Some(&due.dispatch_id))
        .await
        .unwrap()
}

fn receipt(turn_id: &str, call_id: &str, content: serde_json::Value) -> ToolReceipt {
    ToolReceipt {
        turn_id: turn_id.into(),
        call_id: call_id.into(),
        content,
        trust: TrustLevel::UntrustedExternal,
        created_at_ms: 1_000,
    }
}

const FAR_FUTURE_MS: u64 = 4_000_000_000_000;

fn client_token(
    token_id: &str,
    instance_id: &InstanceId,
    created_at_ms: u64,
    expires_at_ms: u64,
) -> StoredClientToken {
    StoredClientToken {
        secret_sha256: format!("digest-of-{token_id}"),
        grant: ClientGrant {
            token_id: token_id.into(),
            instance_id: instance_id.clone(),
            principal: format!("user {}", instance_id.key),
            allow: [ClientPermission::Read, ClientPermission::Approve].into(),
            show: [ClientDetail::Tools].into(),
            host_truth: Some(json!({ "plan": "pro" })),
            created_at_ms,
            expires_at_ms,
        },
    }
}

async fn assert_nothing_stored<S: BorrilStore + ?Sized>(store: &S, ids: &[InstanceId]) {
    for id in ids {
        let name = id.canonical();
        assert!(
            store.list_client_tokens(id, 0).await.unwrap().is_empty(),
            "{name}"
        );
        assert!(
            store.load_tool_receipts(id).await.unwrap().is_empty(),
            "{name}"
        );
        assert!(!store.instance_exists(id).await.unwrap(), "{name}");
        assert!(
            store.inspect_instance(id).await.unwrap().is_none(),
            "{name}"
        );
        assert!(
            store.load_pending_steers(id).await.unwrap().is_empty(),
            "{name}"
        );
        assert!(
            store
                .query_traces(&TraceQuery {
                    instance_id: Some(name.clone()),
                    ..TraceQuery::default()
                })
                .await
                .unwrap()
                .is_empty(),
            "{name}"
        );
        assert!(
            store.export_instance(id, 1).await.unwrap().is_none(),
            "{name}"
        );
        assert!(
            store.instances_with_key(&id.key).await.unwrap().is_empty(),
            "{name}"
        );
        assert!(
            store.events_since(id, 0, 100).await.unwrap().is_empty(),
            "{name}"
        );
        assert!(
            store
                .list_frame_entries(id, 0, 100)
                .await
                .unwrap()
                .is_empty(),
            "{name}"
        );
        assert!(store.list_schedules(id).await.unwrap().is_empty(), "{name}");
        assert!(store.list_subagents(id).await.unwrap().is_empty(), "{name}");
        assert!(
            store
                .list_artifacts(id, None, 100)
                .await
                .unwrap()
                .is_empty(),
            "{name}"
        );
        assert!(store.subagent(&id.key).await.unwrap().is_none(), "{name}");
        assert!(
            store
                .vault_recall(&format!("vault:{name}"), "tea", 10)
                .await
                .unwrap()
                .is_empty(),
            "{name}"
        );
    }
}

async fn a_decided_tool_call_is_durable_before_it_runs<B: ConformanceBackend>(
    backend: &B,
    store: B::Store,
    location: &B::Location,
) {
    let id = InstanceId::new("assistant", "interrupted-tool");
    let turn_id = "turn-with-tool-intent";
    store
        .enqueue_mailbox(&id, &sample_envelope(turn_id, 1_000), Some("request-1"))
        .await
        .unwrap();
    let hydrated = store
        .claim_and_hydrate(&id, "first-boot", 30_000, 1_000)
        .await
        .unwrap();
    store
        .pop_mailbox_fenced(&id, hydrated.fence)
        .await
        .unwrap()
        .unwrap();
    store
        .append_frame_fenced(
            &id,
            hydrated.fence,
            &[tool_call_entry(1, turn_id, "call-1")],
            &[],
            None,
            30_000,
            2_000,
        )
        .await
        .unwrap();

    let store = restart(backend, store, location).await;
    let entries = store.list_frame_entries(&id, 0, 10).await.unwrap();
    assert!(
        matches!(&entries[..], [FrameEntry { kind: FrameEntryKind::AssistantToolCalls { calls, .. }, .. }] if calls[0].call_id == "call-1"),
        "the decided call is stored before the run: {entries:?}"
    );
    assert_eq!(
        store
            .reap_orphaned_leases("second-boot", 33_000, false, 100)
            .await
            .unwrap(),
        [id.canonical()]
    );
    assert!(
        store
            .reap_orphaned_leases("second-boot", 34_000, false, 100)
            .await
            .unwrap()
            .is_empty()
    );
    let inspection = store.inspect_instance(&id).await.unwrap().unwrap();
    assert_eq!(inspection.mailbox_queued, 0);
    assert_eq!(inspection.mailbox_claimed, 0);
    assert_eq!(inspection.mailbox_dead_letter, 1);
    let events = store.events_since(&id, 0, 10).await.unwrap();
    assert_eq!(events.len(), 1);
    assert!(matches!(&events[0].event, HostEvent::TurnFinished {
        turn_id: ended,
        outcome: TurnOutcome::Failed { code: FailureCode::RecoveryRequired, .. }, .. } if ended == turn_id));
    let rehydrated = store
        .claim_and_hydrate(&id, "second-boot", 30_000, 35_000)
        .await
        .unwrap();
    assert!(rehydrated.fence > hydrated.fence);
    assert!(rehydrated.frame_entries.iter().any(|entry| matches!(
        &entry.kind,
        FrameEntryKind::AssistantToolCalls { calls, .. } if calls[0].call_id == "call-1"
    )));
}

async fn a_live_lease_excludes_others_and_a_stale_fence_cannot_write<B: ConformanceBackend>(
    backend: &B,
    store: B::Store,
    location: &B::Location,
) {
    let id = InstanceId::new("assistant", "leased");
    let first = store
        .claim_and_hydrate(&id, "boot-a", 1_000, 0)
        .await
        .unwrap();
    assert!(matches!(
        store.claim_and_hydrate(&id, "boot-b", 1_000, 500).await,
        Err(StoreError::AlreadyLeased { .. })
    ));
    store
        .renew_lease_fenced(&id, first.fence, 2_000, 900)
        .await
        .unwrap();
    assert!(matches!(
        store.claim_and_hydrate(&id, "boot-b", 1_000, 1_500).await,
        Err(StoreError::AlreadyLeased { .. })
    ));

    let store = restart(backend, store, location).await;
    let second = store
        .claim_and_hydrate(&id, "boot-b", 1_000, 2_001)
        .await
        .unwrap();
    assert!(second.fence > first.fence);

    let stale = first.fence;
    let queued = store
        .enqueue_mailbox(&id, &sample_envelope("q1", 2_002), Some("q1"))
        .await
        .unwrap();
    let lost = |result: Result<(), StoreError>, what: &str| {
        assert!(
            matches!(result, Err(StoreError::FenceLost { .. })),
            "{what} with a stale fence: {result:?}"
        );
    };
    lost(
        store.renew_lease_fenced(&id, stale, 9_000, 2_002).await,
        "renew",
    );
    lost(
        store
            .append_frame_fenced(&id, stale, &[user_entry(1, "t1")], &[], None, 1_000, 2_002)
            .await,
        "append",
    );
    lost(
        store
            .commit_turn_fenced(
                &id,
                stale,
                "t1",
                &completed("late"),
                &borril_kernel::TurnCost::default(),
                &CoreProfile::default(),
                None,
                1_000,
                2_002,
            )
            .await,
        "commit",
    );
    lost(
        store
            .advance_checkpoint_fenced(
                &id,
                stale,
                1,
                "s",
                &CoreProfile::default(),
                &json!({}),
                0,
                2_002,
            )
            .await,
        "checkpoint",
    );
    lost(
        store
            .release_lease_fenced(&id, stale, "hibernated", 2_002)
            .await,
        "release",
    );
    lost(
        store
            .persist_suspension_fenced(&id, stale, &approval("t1", "c1").0, &[], 2_002)
            .await,
        "suspend",
    );
    lost(
        store.clear_suspension_fenced(&id, stale, &[], 2_002).await,
        "clear suspension",
    );
    lost(
        store
            .set_mailbox_status_fenced(&id, stale, queued.row_id, "done")
            .await,
        "mailbox status",
    );
    assert!(matches!(
        store.pop_mailbox_fenced(&id, stale).await,
        Err(StoreError::FenceLost { .. })
    ));
    assert!(
        store
            .list_frame_entries(&id, 0, 10)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(store.events_since(&id, 0, 10).await.unwrap().is_empty());
    assert_eq!(
        store
            .inspect_instance(&id)
            .await
            .unwrap()
            .unwrap()
            .mailbox_queued,
        1
    );

    let popped = store
        .pop_mailbox_fenced(&id, second.fence)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(popped.row_id, queued.row_id);
    store
        .set_mailbox_status_fenced(&id, second.fence, popped.row_id, "done")
        .await
        .unwrap();
    run_turn(&store, &id, second.fence, 1, "t1", 2_005).await;
    store
        .release_lease_fenced(&id, second.fence, "hibernated", 2_006)
        .await
        .unwrap();
    let third = store
        .claim_and_hydrate(&id, "boot-c", 1_000, 2_007)
        .await
        .unwrap();
    assert!(third.fence > second.fence);
    assert_eq!(third.frame_entries.len(), 1);
}

async fn mailbox_dedupes_by_idempotency_key_across_restarts<B: ConformanceBackend>(
    backend: &B,
    store: B::Store,
    location: &B::Location,
) {
    let id = InstanceId::new("assistant", "dedupe");
    assert!(!store.has_idempotency_key(&id, "k1").await.unwrap());
    let first = store
        .enqueue_mailbox(&id, &sample_envelope("t1", 1), Some("k1"))
        .await
        .unwrap();
    assert!(!first.deduplicated);
    let mut retry = sample_envelope("t1-retry", 2);
    let repeated = store
        .enqueue_mailbox(&id, &retry, Some("k1"))
        .await
        .unwrap();
    assert!(repeated.deduplicated);
    assert_eq!(repeated.row_id, first.row_id);
    assert_eq!(repeated.turn_id, "t1");

    let store = restart(backend, store, location).await;
    assert!(store.has_idempotency_key(&id, "k1").await.unwrap());
    assert!(
        !store
            .has_idempotency_key(&InstanceId::new("assistant", "dedupe-other"), "k1")
            .await
            .unwrap()
    );
    assert!(
        store
            .enqueue_mailbox(&id, &retry, Some("k1"))
            .await
            .unwrap()
            .deduplicated
    );
    retry.payload = json!({"text": "something else"});
    assert!(matches!(
        store.enqueue_mailbox(&id, &retry, Some("k1")).await,
        Err(StoreError::IdempotencyConflict { ref turn_id, ref idempotency_key, .. })
            if turn_id == "t1" && idempotency_key == "k1"
    ));
    assert!(!store.remove_queued_turn(&id, "t-missing").await.unwrap());
    let queued = store
        .enqueue_mailbox(&id, &sample_envelope("t-queued", 4), None)
        .await
        .unwrap();
    assert_eq!(queued.turn_id, "t-queued");
    assert!(store.remove_queued_turn(&id, "t-queued").await.unwrap());
    assert!(!store.remove_queued_turn(&id, "t-queued").await.unwrap());
    let other = InstanceId::new("assistant", "dedupe-other");
    assert!(
        !store
            .enqueue_mailbox(&other, &sample_envelope("t1", 3), Some("k1"))
            .await
            .unwrap()
            .deduplicated
    );
    let second = store
        .enqueue_mailbox(&id, &sample_envelope("t2", 4), Some("k2"))
        .await
        .unwrap();
    assert!(!second.deduplicated);
    assert_eq!(second.queued_position, first.queued_position + 1);

    let lease = store
        .claim_and_hydrate(&id, "boot", 60_000, 10)
        .await
        .unwrap();
    let popped = store
        .pop_mailbox_fenced(&id, lease.fence)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(popped.envelope.turn_id, "t1");
    let popped = store
        .pop_mailbox_fenced(&id, lease.fence)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(popped.envelope.turn_id, "t2");
    assert!(
        store
            .pop_mailbox_fenced(&id, lease.fence)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        store
            .enqueue_mailbox(&id, &sample_envelope("t1", 5), Some("k1"))
            .await
            .unwrap()
            .deduplicated
    );
}

async fn recovery_lists_unclaimed_work_and_suspensions_can_be_cancelled<B: ConformanceBackend>(
    backend: &B,
    store: B::Store,
    location: &B::Location,
) {
    let kept = InstanceId::new("assistant", "suspended-kept");
    let cancelled = InstanceId::new("assistant", "suspended-cancelled");
    let interaction = suspend(&store, &kept, "turn-kept", 1_000).await;
    suspend(&store, &cancelled, "turn-cancelled", 1_000).await;

    let waiting = InstanceId::new("assistant", "waiting");
    let idle = InstanceId::new("assistant", "idle");
    let busy = InstanceId::new("assistant", "busy");
    let idle_lease = store
        .claim_and_hydrate(&idle, "boot-1", 30_000, 1_000)
        .await
        .unwrap();
    store
        .release_lease_fenced(&idle, idle_lease.fence, "hibernated", 1_001)
        .await
        .unwrap();
    store
        .claim_and_hydrate(&busy, "boot-1", 60_000, 1_000)
        .await
        .unwrap();
    for instance in [&waiting, &idle, &busy] {
        store
            .enqueue_mailbox(instance, &sample_envelope("queued", 1_002), None)
            .await
            .unwrap();
    }

    let store = restart(backend, store, location).await;
    assert_eq!(
        store.list_recovery_queue_page(10, None).await.unwrap(),
        [idle.clone(), waiting.clone()],
        "queued work of instances nobody runs, in instance order"
    );
    assert_eq!(
        store.list_recovery_queue_page(1, None).await.unwrap(),
        std::slice::from_ref(&idle)
    );
    assert_eq!(
        store
            .list_recovery_queue_page(10, Some(&idle))
            .await
            .unwrap(),
        [waiting]
    );

    let hydrated = store
        .claim_and_hydrate(&kept, "boot-2", 30_000, 40_000)
        .await
        .unwrap();
    assert_eq!(
        hydrated.suspended.as_ref().map(|s| &s.interaction),
        Some(&interaction)
    );
    store
        .release_lease_fenced(&kept, hydrated.fence, "suspended", 40_001)
        .await
        .unwrap();

    assert!(
        store
            .cancel_suspended_instance(&cancelled, "operator cancelled", 40_002)
            .await
            .unwrap()
    );
    assert!(
        !store
            .cancel_suspended_instance(&cancelled, "operator cancelled", 40_003)
            .await
            .unwrap()
    );
    let after = store.inspect_instance(&cancelled).await.unwrap().unwrap();
    assert_ne!(after.lifecycle, "suspended");
    assert!(after.suspended_interaction.is_none());
    let events = store.events_since(&cancelled, 0, 10).await.unwrap();
    assert!(
        events
            .iter()
            .any(|e| finished_turn(&e.event) == Some("turn-cancelled")),
        "{events:?}"
    );
}

async fn a_schedule_fires_exactly_once_across_a_crash_between_record_and_dispatch<
    B: ConformanceBackend,
>(
    backend: &B,
    store: B::Store,
    location: &B::Location,
) {
    let id = InstanceId::new("assistant", "scheduled");
    store
        .claim_and_hydrate(&id, "boot", 1_000, 1)
        .await
        .unwrap();
    store
        .create_schedule(&schedule(&id, "once", ScheduleKind::Once, 100), None, None)
        .await
        .unwrap();
    store
        .create_schedule(
            &schedule(&id, "every", ScheduleKind::Every, 100),
            None,
            None,
        )
        .await
        .unwrap();
    assert!(store.take_due_schedules(99, 10).await.unwrap().is_empty());

    let recorded = store.take_due_schedules(100, 10).await.unwrap();
    assert_eq!(recorded.len(), 2);
    let ids: BTreeSet<_> = recorded.iter().map(|d| d.dispatch_id.clone()).collect();
    assert_eq!(
        ids,
        BTreeSet::from([
            "sched:sch_every:1".to_string(),
            "sched:sch_once:1".to_string()
        ])
    );
    let once = recorded
        .iter()
        .find(|d| d.schedule_id == "sch_once")
        .unwrap();
    assert!(!dispatch(&store, once).await.deduplicated);

    let store = restart(backend, store, location).await;
    let again = store.take_due_schedules(150, 10).await.unwrap();
    let again_ids: BTreeSet<_> = again.iter().map(|d| d.dispatch_id.clone()).collect();
    assert_eq!(
        again_ids, ids,
        "unacknowledged firings are handed out again"
    );
    for due in &again {
        let enqueued = dispatch(&store, due).await;
        assert_eq!(enqueued.deduplicated, due.schedule_id == "sch_once");
        store
            .ack_schedule_dispatch(&due.schedule_id, &due.dispatch_id)
            .await
            .unwrap();
    }
    assert!(store.take_due_schedules(150, 10).await.unwrap().is_empty());
    let inspection = store.inspect_instance(&id).await.unwrap().unwrap();
    assert_eq!(inspection.mailbox_queued, 2);

    let once = store.get_schedule("sch_once").await.unwrap().unwrap();
    assert!(!once.is_active());
    assert_eq!(once.fire_count, 1);
    assert_eq!(once.last_dispatch_id.as_deref(), Some("sched:sch_once:1"));
    let every = store.get_schedule("sch_every").await.unwrap().unwrap();
    assert!(every.is_active());
    assert!(every.next_fire_at_ms.unwrap() > 150);

    let lease = store
        .claim_and_hydrate(&id, "boot", 1_000, 2_000)
        .await
        .unwrap();
    while let Some(item) = store.pop_mailbox_fenced(&id, lease.fence).await.unwrap() {
        store
            .set_mailbox_status_fenced(&id, lease.fence, item.row_id, "done")
            .await
            .unwrap();
    }
    let next = store.take_due_schedules(2_000, 10).await.unwrap();
    assert_eq!(next.len(), 1);
    assert_eq!(next[0].dispatch_id, "sched:sch_every:2");
    assert_eq!(next[0].fire_count, 2);

    assert!(
        store
            .cancel_schedule(&id, "sch_every", None, 2_001)
            .await
            .unwrap()
    );
    store
        .ack_schedule_dispatch("sch_every", "sched:sch_every:2")
        .await
        .unwrap();
    assert!(store.list_schedules(&id).await.unwrap().is_empty());
    let cancelled = store.get_schedule("sch_every").await.unwrap().unwrap();
    assert_eq!(cancelled.cancelled_at_ms, Some(2_001));
    assert!(
        store
            .take_due_schedules(100_000, 10)
            .await
            .unwrap()
            .iter()
            .all(|d| d.schedule_id != "sch_once")
    );
}

async fn schedules_rearm_and_count_uses_per_period<B: ConformanceBackend>(
    _backend: &B,
    store: B::Store,
    _location: &B::Location,
) {
    let id = InstanceId::new("assistant", "rearm");
    store
        .claim_and_hydrate(&id, "boot", 1_000, 1)
        .await
        .unwrap();
    store
        .create_schedule(&schedule(&id, "retry", ScheduleKind::Once, 10), None, None)
        .await
        .unwrap();
    let due = store.take_due_schedules(10, 10).await.unwrap();
    assert_eq!(due.len(), 1);
    store
        .ack_schedule_dispatch("sch_retry", &due[0].dispatch_id)
        .await
        .unwrap();
    assert!(
        !store
            .rearm_failed_schedule("sch_retry", "sched:sch_retry:9", 50, 3)
            .await
            .unwrap()
    );
    assert!(
        store
            .rearm_failed_schedule("sch_retry", &due[0].dispatch_id, 50, 3)
            .await
            .unwrap()
    );
    assert_eq!(
        store
            .get_schedule("sch_retry")
            .await
            .unwrap()
            .unwrap()
            .next_fire_at_ms,
        Some(50)
    );
    let retried = store.take_due_schedules(50, 10).await.unwrap();
    assert_eq!(retried[0].dispatch_id, "sched:sch_retry:2");
    store
        .ack_schedule_dispatch("sch_retry", "sched:sch_retry:2")
        .await
        .unwrap();
    assert!(
        !store
            .rearm_failed_schedule("sch_retry", "sched:sch_retry:2", 90, 2)
            .await
            .unwrap()
    );

    store
        .create_schedule(
            &schedule(&id, "capped", ScheduleKind::Once, 100),
            None,
            None,
        )
        .await
        .unwrap();
    let held = store.take_due_schedules(100, 10).await.unwrap();
    assert_eq!(held[0].dispatch_id, "sched:sch_capped:1");
    assert!(
        !store
            .defer_schedule_firing("sch_capped", "sched:sch_capped:2", 300)
            .await
            .unwrap()
    );
    assert!(
        store
            .defer_schedule_firing("sch_capped", "sched:sch_capped:1", 300)
            .await
            .unwrap()
    );
    let deferred = store.get_schedule("sch_capped").await.unwrap().unwrap();
    assert_eq!(
        (deferred.next_fire_at_ms, deferred.fire_count),
        (Some(300), 0),
        "a deferred firing is put back uncounted"
    );
    assert!(store.take_due_schedules(299, 10).await.unwrap().is_empty());
    let again = store.take_due_schedules(300, 10).await.unwrap();
    assert_eq!(again[0].dispatch_id, "sched:sch_capped:1");
    dispatch(&store, &again[0]).await;
    assert!(
        !store
            .defer_schedule_firing("sch_capped", "sched:sch_capped:1", 400)
            .await
            .unwrap(),
        "a firing already in the mailbox is not deferred"
    );
    store
        .ack_schedule_dispatch("sch_capped", "sched:sch_capped:1")
        .await
        .unwrap();

    let mut armed = schedule(&id, "proactive", ScheduleKind::Every, 500);
    armed.message = json!({});
    store.arm_schedule(&armed).await.unwrap();
    armed.next_fire_at_ms = Some(700);
    store.arm_schedule(&armed).await.unwrap();
    assert_eq!(
        store
            .get_schedule("sch_proactive")
            .await
            .unwrap()
            .unwrap()
            .next_fire_at_ms,
        Some(500),
        "arming an armed schedule keeps its next firing"
    );
    assert!(
        store
            .cancel_schedule(&id, "sch_proactive", None, 600)
            .await
            .unwrap()
    );
    armed.next_fire_at_ms = Some(700);
    store.arm_schedule(&armed).await.unwrap();
    assert_eq!(
        store
            .get_schedule("sch_proactive")
            .await
            .unwrap()
            .unwrap()
            .next_fire_at_ms,
        Some(700)
    );
    assert!(
        !store
            .bring_schedule_forward("sch_proactive", 800)
            .await
            .unwrap()
    );
    assert!(
        store
            .bring_schedule_forward("sch_proactive", 650)
            .await
            .unwrap()
    );
    assert_eq!(
        store
            .get_schedule("sch_proactive")
            .await
            .unwrap()
            .unwrap()
            .next_fire_at_ms,
        Some(650)
    );
    assert!(
        !store.bring_schedule_forward("sch_retry", 10).await.unwrap(),
        "a schedule that will not fire again is not brought forward"
    );
    assert!(store.get_schedule("sch_missing").await.unwrap().is_none());
    assert!(
        store
            .record_schedule_use("sch_proactive", 1, 2)
            .await
            .unwrap()
    );
    assert!(
        store
            .record_schedule_use("sch_proactive", 1, 2)
            .await
            .unwrap()
    );
    assert!(
        !store
            .record_schedule_use("sch_proactive", 1, 2)
            .await
            .unwrap()
    );
    assert!(
        store
            .record_schedule_use("sch_proactive", 2, 2)
            .await
            .unwrap()
    );
    assert!(
        !store
            .record_schedule_use("sch_missing", 1, 2)
            .await
            .unwrap()
    );
}

async fn instances_are_listed_per_template_with_subagents_of_other_templates<
    B: ConformanceBackend,
>(
    _backend: &B,
    store: B::Store,
    _location: &B::Location,
) {
    let ada = InstanceId::new("assistant", "ada");
    let bob = InstanceId::new("assistant", "bob:work");
    let other = InstanceId::new("assistant_x", "ada");
    for instance in [&ada, &bob, &other] {
        store
            .claim_and_hydrate(instance, "boot", 60_000, 1)
            .await
            .unwrap();
    }
    let queued = InstanceId::new("assistant", "queued");
    store
        .enqueue_mailbox(&queued, &sample_envelope("q1", 2), None)
        .await
        .unwrap();
    for (subagent_id, template_id) in [("sub_helper", "helper"), ("sub_self", "assistant")] {
        let mut record = subagent_record(subagent_id, &ada);
        record.template_id = template_id.into();
        store
            .create_subagent(&record, &SubagentSeed::default())
            .await
            .unwrap();
    }
    for refused in [
        InstanceId::new("assistant:pro", "x"),
        InstanceId::new("", "x"),
    ] {
        assert!(
            store
                .enqueue_mailbox(&refused, &sample_envelope("q2", 3), None)
                .await
                .is_err()
        );
        assert!(
            store
                .claim_and_hydrate(&refused, "boot", 60_000, 1)
                .await
                .is_err()
        );
    }
    assert_eq!(
        store.instances_with_template("assistant").await.unwrap(),
        vec![ada.clone(), bob.clone(), queued.clone()]
    );
    assert_eq!(
        store.instances_with_template("helper").await.unwrap(),
        vec![InstanceId::new("helper", "sub_helper")]
    );
    assert!(
        store
            .instances_with_template("assist")
            .await
            .unwrap()
            .is_empty()
    );
    for (scope, expected) in [
        (
            KeyScope::KeyPrefix("ad".into()),
            vec![
                "assistant:ada",
                "assistant:sub_self",
                "assistant_x:ada",
                "helper:sub_helper",
            ],
        ),
        (KeyScope::KeyPrefix("sub".into()), vec![]),
        (
            KeyScope::Keys(vec!["bob:work".into()]),
            vec!["assistant:bob:work"],
        ),
        (KeyScope::Keys(vec!["sub_helper".into()]), vec![]),
    ] {
        let listed: BTreeSet<String> = store
            .list_instances(&InstanceListQuery {
                limit: 10,
                scope: Some(scope.clone()),
                ..Default::default()
            })
            .await
            .unwrap()
            .into_iter()
            .map(|i| i.instance_id)
            .collect();
        let expected: BTreeSet<String> = expected.into_iter().map(String::from).collect();
        assert_eq!(listed, expected, "{scope:?}");
    }

    let store: std::sync::Arc<dyn BorrilStore> = std::sync::Arc::new(store);
    let rt = crate::BorrilRuntime::builder()
        .store(store.clone())
        .exclusive_store(true)
        .maintenance(false)
        .build()
        .await
        .unwrap();
    let deleted = rt.delete_agent("assistant").await.unwrap();
    let ids: Vec<&str> = deleted.iter().map(|d| d.instance_id.as_str()).collect();
    assert_eq!(
        ids,
        ["assistant:ada", "assistant:bob:work", "assistant:queued"]
    );
    assert!(store.inspect_instance(&other).await.unwrap().is_some());
    rt.shutdown().await;
}

fn notebook_doc(instance: &InstanceId, path: &str) -> NotebookDoc {
    NotebookDoc {
        instance_id: instance.canonical(),
        path: path.into(),
        content: format!("{path} of {}", instance.key),
        byte_len: (path.len() + 4 + instance.key.len()) as u64,
        rev: "0a1b2c3d".into(),
        pinned: path == "a.md",
        last_writer: NotebookWriter::User,
        created_at_ms: 5,
        updated_at_ms: 6,
    }
}

async fn a_notebook_alone_is_enough_to_find_mark_and_delete_an_instance<B: ConformanceBackend>(
    _backend: &B,
    store: B::Store,
    _location: &B::Location,
) {
    let id = InstanceId::new("assistant", "writer");
    store
        .notebook_put(&notebook_doc(&id, "a.md"))
        .await
        .unwrap();
    let export = store.export_instance(&id, 7).await.unwrap().unwrap();
    assert!(export.state.is_none());
    assert_eq!(export.notebook, [notebook_doc(&id, "a.md")]);
    assert_eq!(
        store.instances_with_key("writer").await.unwrap(),
        std::slice::from_ref(&id)
    );
    assert_eq!(
        store.instances_with_template("assistant").await.unwrap(),
        std::slice::from_ref(&id)
    );
    store
        .begin_deletion(&id, "boot", 60_000, 8, false)
        .await
        .unwrap();
    assert_eq!(
        store.pending_deletions("next-boot", 9, true).await.unwrap(),
        std::slice::from_ref(&id)
    );
    let deletion = store.delete_instance(&id, "boot", 10).await.unwrap();
    assert!(deletion.existed);
    assert_eq!(deletion.notebook_documents, 1);
    assert_nothing_stored(&store, &[id]).await;
}

async fn client_tokens_work_until_they_expire_or_are_revoked<B: ConformanceBackend>(
    backend: &B,
    store: B::Store,
    location: &B::Location,
) {
    let ada = InstanceId::new("assistant", "ada");
    let bob = InstanceId::new("assistant", "bob");
    let first = client_token("a1", &ada, 100, FAR_FUTURE_MS);
    let mut second = client_token("a2", &ada, 200, 1_000);
    second.grant.host_truth = None;
    second.grant.show.clear();
    let bobs = client_token("b1", &bob, 100, FAR_FUTURE_MS);
    for token in [&second, &first, &bobs] {
        assert!(store.insert_client_token(token).await.unwrap());
    }
    assert!(
        store.insert_client_token(&first).await.is_err(),
        "a token never replaces another"
    );
    assert!(!store.instance_exists(&ada).await.unwrap());

    let store = restart(backend, store, location).await;
    for token in [&first, &second, &bobs] {
        assert_eq!(
            store.client_token(&token.grant.token_id).await.unwrap(),
            Some(token.clone())
        );
    }
    assert_eq!(store.client_token("a%").await.unwrap(), None);
    assert_eq!(
        store.list_client_tokens(&ada, 999).await.unwrap(),
        [first.grant.clone(), second.grant.clone()]
    );
    assert_eq!(
        store.list_client_tokens(&ada, 1_000).await.unwrap(),
        std::slice::from_ref(&first.grant),
        "a token has expired at its expiry"
    );
    let ids: Vec<String> = ["a1", "a2", "b1", "none"].map(String::from).into();
    let live = async |now_ms| -> BTreeSet<String> {
        store
            .live_client_tokens(&ids, now_ms)
            .await
            .unwrap()
            .into_iter()
            .collect()
    };
    assert_eq!(live(999).await, ["a1", "a2", "b1"].map(String::from).into());
    assert_eq!(live(1_000).await, ["a1", "b1"].map(String::from).into());
    assert!(store.live_client_tokens(&[], 1).await.unwrap().is_empty());

    assert_eq!(
        store
            .revoke_client_tokens(&bob, Some("a1"), 300)
            .await
            .unwrap(),
        0,
        "a session can't revoke another's token"
    );
    assert_eq!(
        store
            .revoke_client_tokens(&ada, Some("a1"), 300)
            .await
            .unwrap(),
        1
    );
    assert_eq!(store.client_token("a1").await.unwrap(), None);
    assert!(
        store
            .insert_client_token(&client_token("a3", &ada, 300, 2_000))
            .await
            .unwrap()
    );
    assert_eq!(
        store.revoke_client_tokens(&ada, None, 1_500).await.unwrap(),
        1,
        "an expired token doesn't count as revoked"
    );
    assert_eq!(live(300).await, ["a2", "b1"].map(String::from).into());

    assert!(
        store
            .insert_client_token(&client_token("a4", &ada, 5_000, 6_000))
            .await
            .unwrap()
    );
    assert_eq!(
        store.client_token("a2").await.unwrap(),
        None,
        "a new token clears out expired ones"
    );
    assert!(
        store
            .insert_client_token(&client_token("b2", &bob, 5_000, 6_000))
            .await
            .unwrap()
    );
    let only_bob = RetentionPolicy {
        instance_id: Some(bob.canonical()),
        ..RetentionPolicy::default()
    };
    assert_eq!(store.gc(&only_bob).await.unwrap().client_tokens_deleted, 1);
    assert!(store.client_token("a4").await.unwrap().is_some());
    let everyone = RetentionPolicy::default();
    assert_eq!(store.gc(&everyone).await.unwrap().client_tokens_deleted, 1);
    assert_eq!(store.client_token("b1").await.unwrap(), Some(bobs));
}

async fn a_client_token_alone_is_enough_to_find_and_delete_an_instance<B: ConformanceBackend>(
    backend: &B,
    store: B::Store,
    location: &B::Location,
) {
    let id = InstanceId::new("assistant", "visitor");
    let neighbour = InstanceId::new("assistant", "visitor:2");
    let token = client_token("t1", &id, 1, FAR_FUTURE_MS);
    let kept = client_token("t2", &neighbour, 1, FAR_FUTURE_MS);
    for token in [&token, &kept] {
        assert!(store.insert_client_token(token).await.unwrap());
    }
    let export = store.export_instance(&id, 7).await.unwrap().unwrap();
    assert!(export.state.is_none());
    assert_eq!(export.client_tokens, std::slice::from_ref(&token.grant));
    let exported = serde_json::to_string(&export).unwrap();
    assert!(exported.contains("t1") && !exported.contains(&token.secret_sha256));
    assert_eq!(
        store.instances_with_key("visitor").await.unwrap(),
        std::slice::from_ref(&id)
    );
    assert_eq!(
        store.instances_with_template("assistant").await.unwrap(),
        [id.clone(), neighbour.clone()]
    );
    store
        .begin_deletion(&id, "boot", 60_000, 8, false)
        .await
        .unwrap();
    assert_eq!(
        store.client_token("t1").await.unwrap(),
        None,
        "a token stops working when its session starts to be deleted"
    );
    let store = restart(backend, store, location).await;
    assert_eq!(
        store.pending_deletions("next-boot", 9, true).await.unwrap(),
        std::slice::from_ref(&id)
    );
    let late = client_token("t3", &id, 9, FAR_FUTURE_MS);
    assert!(
        !store.insert_client_token(&late).await.unwrap(),
        "no token is stored for a session being deleted"
    );
    let deletion = store.delete_instance(&id, "boot", 10).await.unwrap();
    assert!(deletion.existed);
    assert_nothing_stored(&store, std::slice::from_ref(&id)).await;
    assert_eq!(store.client_token("t2").await.unwrap(), Some(kept));
    assert!(store.insert_client_token(&late).await.unwrap());
    let unmarked = store.delete_instance(&id, "boot", 11).await.unwrap();
    assert!(unmarked.existed);
    assert_nothing_stored(&store, &[id]).await;
}

async fn a_deleted_instance_leaves_nothing_behind<B: ConformanceBackend>(
    backend: &B,
    store: B::Store,
    location: &B::Location,
) {
    let id = InstanceId::new("assistant", "erased");
    let neighbour = InstanceId::new("assistant", "kept");
    for instance in [&id, &neighbour] {
        let lease = store
            .claim_and_hydrate(instance, "boot", 60_000, 1)
            .await
            .unwrap();
        run_turn(&store, instance, lease.fence, 1, "t1", 2).await;
        store
            .vault_insert(&turn_memory(instance, &format!("v_{}", instance.key), "t1"))
            .await
            .unwrap();
        store
            .store_artifact(&turn_artifact(
                instance,
                &format!("a_{}", instance.key),
                "t1",
            ))
            .await
            .unwrap();
        store
            .append_trace(&turn_trace(instance, "t1"))
            .await
            .unwrap();
        store
            .create_schedule(
                &schedule(instance, &instance.key, ScheduleKind::Once, 900),
                None,
                None,
            )
            .await
            .unwrap();
        store
            .set_instance_timezone(instance, Some("Europe/Berlin"), 3)
            .await
            .unwrap();
        store
            .insert_pending_steer_fenced(instance, lease.fence, "t1", &steer("unread"))
            .await
            .unwrap();
        store
            .put_tool_receipt_fenced(
                instance,
                lease.fence,
                &receipt("t2", "c1", json!({ "for": instance.key })),
            )
            .await
            .unwrap();
        let token = client_token(&instance.key, instance, 4, FAR_FUTURE_MS);
        assert!(store.insert_client_token(&token).await.unwrap());
        store
            .release_lease_fenced(instance, lease.fence, "hibernated", 4)
            .await
            .unwrap();
    }
    let (record, _) = store
        .create_subagent(
            &subagent_record("sub_erased", &id),
            &SubagentSeed {
                frame_entries: vec![user_entry(1, "t1")],
                ..SubagentSeed::default()
            },
        )
        .await
        .unwrap();
    let child = record.instance_id();
    store
        .enqueue_mailbox(&child, &sample_envelope("sub-t1", 5), None)
        .await
        .unwrap();
    let chosen = ModelRef {
        provider: "mock".into(),
        model: "m2".into(),
        reasoning_effort: None,
    };
    store
        .set_instance_model(&id, None, Some(&chosen), 5)
        .await
        .unwrap();
    store
        .set_instance_permission_mode(&id, Some(PermissionMode::Plan), 5)
        .await
        .unwrap();
    for (instance, path) in [(&id, "b.md"), (&id, "a.md"), (&child, "c.md")] {
        store
            .notebook_put(&notebook_doc(instance, path))
            .await
            .unwrap();
    }
    let export = store.export_instance(&id, 6).await.unwrap().unwrap();
    assert_eq!(
        export.notebook,
        [notebook_doc(&id, "a.md"), notebook_doc(&id, "b.md")]
    );
    assert_eq!(
        export.subagents[0].export.notebook,
        [notebook_doc(&child, "c.md")]
    );
    let steers: Vec<_> = export
        .pending_steers
        .iter()
        .map(|s| s.content.as_str())
        .collect();
    assert_eq!(steers, ["unread"]);
    assert_eq!(
        export.tool_receipts,
        [receipt("t2", "c1", json!({ "for": "erased" }))]
    );
    assert_eq!(
        export.client_tokens,
        [client_token("erased", &id, 4, FAR_FUTURE_MS).grant]
    );
    let state = export.state.as_ref().unwrap();
    assert_eq!(state.permission_mode, Some(PermissionMode::Plan));
    assert_eq!(state.model_override, Some(chosen));
    assert_eq!(export.history.len(), 1);
    assert_eq!(export.vault.len(), 1);
    assert_eq!(export.artifacts.len(), 1);
    assert_eq!(export.schedules.len(), 1);
    assert_eq!(export.subagents.len(), 1);
    assert_eq!(export.subagents[0].export.messages.len(), 1);
    assert_eq!(
        store.instances_with_key("erased").await.unwrap(),
        std::slice::from_ref(&id)
    );

    let subagents = store
        .begin_deletion(&id, "boot", 60_000, 10, false)
        .await
        .unwrap();
    assert_eq!(subagents, std::slice::from_ref(&child));
    assert!(
        store
            .claim_and_hydrate(&id, "boot", 60_000, 11)
            .await
            .is_err()
    );
    assert!(
        store
            .fork_instance(&id, &InstanceId::new("assistant", "copy"), true, 11)
            .await
            .is_err()
    );

    let store = restart(backend, store, location).await;
    assert!(
        store
            .claim_and_hydrate(&child, "boot", 60_000, 12)
            .await
            .is_err()
    );
    let deletion = store.delete_instance(&id, "boot", 13).await.unwrap();
    assert!(deletion.existed);
    assert_eq!(deletion.history_entries, 2);
    assert_eq!(deletion.vault_entries, 1);
    assert_eq!(deletion.artifacts, 1);
    assert_eq!(deletion.notebook_documents, 3);
    assert_eq!(deletion.schedules, 1);
    assert_eq!(deletion.subagents, [child.canonical()]);
    assert_nothing_stored(&store, &[id.clone(), child]).await;
    assert!(
        store
            .take_due_schedules(1_000, 10)
            .await
            .unwrap()
            .iter()
            .all(|d| d.instance_id == neighbour)
    );
    let again = store.delete_instance(&id, "boot", 14).await.unwrap();
    assert!(!again.existed);

    let kept = store
        .export_instance(&neighbour, 15)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(kept.history.len(), 1);
    assert_eq!(kept.vault.len(), 1);
    assert_eq!(kept.artifacts.len(), 1);
    assert_eq!(kept.client_tokens.len(), 1);
    assert_eq!(
        store.events_since(&neighbour, 0, 10).await.unwrap().len(),
        1
    );
    assert!(
        store
            .claim_and_hydrate(&id, "boot", 60_000, 16)
            .await
            .is_ok()
    );
}

async fn notebook_writes_are_refused_while_and_after_their_instance_is_deleted<
    B: ConformanceBackend,
>(
    _backend: &B,
    store: B::Store,
    _location: &B::Location,
) {
    let id = InstanceId::new("assistant", "leaving");
    let by_host = |path: &str| notebook_doc(&id, path);
    let by_model = |path: &str| NotebookDoc {
        last_writer: NotebookWriter::Model,
        ..notebook_doc(&id, path)
    };
    store
        .claim_and_hydrate(&id, "boot", 60_000, 1)
        .await
        .unwrap();
    store.notebook_put(&by_model("a.md")).await.unwrap();
    assert!(
        store
            .notebook_put_if_rev(&by_host("b.md"), Some(""))
            .await
            .unwrap()
    );
    store
        .begin_deletion(&id, "boot", 60_000, 2, false)
        .await
        .unwrap();
    for doc in [by_host("a.md"), by_model("late.md")] {
        for rev in [None, Some(""), Some(doc.rev.as_str())] {
            assert!(
                matches!(
                    store.notebook_put_if_rev(&doc, rev).await,
                    Err(StoreError::InstanceNotFound { .. })
                ),
                "{} at {rev:?}",
                doc.path
            );
        }
        assert!(matches!(
            store.notebook_put(&doc).await,
            Err(StoreError::InstanceNotFound { .. })
        ));
    }
    assert_eq!(store.notebook_list(&id, None).await.unwrap().len(), 2);
    store.delete_instance(&id, "boot", 3).await.unwrap();
    assert!(matches!(
        store.notebook_put(&by_model("late.md")).await,
        Err(StoreError::InstanceNotFound { .. })
    ));
    assert!(store.notebook_list(&id, None).await.unwrap().is_empty());
    store.notebook_put(&by_host("new.md")).await.unwrap();
    assert_eq!(store.notebook_list(&id, None).await.unwrap().len(), 1);
}

async fn a_fork_copies_history_and_leaves_the_source_alone<B: ConformanceBackend>(
    _backend: &B,
    store: B::Store,
    _location: &B::Location,
) {
    let source = InstanceId::new("assistant", "source");
    let target = InstanceId::new("assistant", "fork");
    let lease = store
        .claim_and_hydrate(&source, "boot", 60_000, 1)
        .await
        .unwrap();
    run_turn(&store, &source, lease.fence, 1, "t1", 2).await;
    run_turn(&store, &source, lease.fence, 2, "t2", 3).await;
    assert!(matches!(
        store.fork_instance(&source, &target, false, 4).await,
        Err(StoreError::AlreadyLeased { .. })
    ));
    store
        .fork_instance(&source, &target, true, 4)
        .await
        .unwrap();
    assert!(
        matches!(
            store.fork_instance(&source, &target, true, 5).await,
            Err(StoreError::InstanceExists { .. })
        ),
        "a fork never overwrites an existing instance"
    );
    assert!(matches!(
        store
            .fork_instance(
                &InstanceId::new("assistant", "missing"),
                &InstanceId::new("assistant", "x"),
                true,
                5
            )
            .await,
        Err(StoreError::InstanceNotFound { .. })
    ));

    let forked = store
        .claim_and_hydrate(&target, "boot", 60_000, 6)
        .await
        .unwrap();
    let turns: Vec<_> = forked
        .frame_entries
        .iter()
        .map(|e| e.turn_id.as_str())
        .collect();
    assert_eq!(turns, ["t1", "t2"]);
    run_turn(&store, &target, forked.fence, 3, "t3", 7).await;
    assert!(
        store
            .events_since(&target, 0, 10)
            .await
            .unwrap()
            .iter()
            .all(|e| finished_turn(&e.event) == Some("t3"))
    );
    assert_eq!(
        store
            .list_frame_entries(&source, 0, 10)
            .await
            .unwrap()
            .len(),
        2
    );
    assert_eq!(
        store
            .list_frame_entries(&target, 0, 10)
            .await
            .unwrap()
            .len(),
        3
    );
    assert_eq!(store.events_since(&source, 0, 10).await.unwrap().len(), 2);
}

async fn a_recreated_instance_continues_above_its_erased_event_seqs<B: ConformanceBackend>(
    backend: &B,
    store: B::Store,
    location: &B::Location,
) {
    let id = InstanceId::new("assistant", "reborn");
    let fresh = store
        .claim_and_hydrate(&id, "boot", 60_000, 1)
        .await
        .unwrap();
    let first = store.inspect_instance(&id).await.unwrap().unwrap();
    assert_eq!((first.first_event_seq, first.oldest_event_seq), (1, 1));
    for n in 1..=2u64 {
        run_turn(&store, &id, fresh.fence, n, &format!("t{n}"), 10 * n).await;
    }
    let before = store.inspect_instance(&id).await.unwrap().unwrap();
    assert_eq!(before.oldest_event_seq, 1);
    assert!(before.latest_event_seq >= 2);
    store
        .release_lease_fenced(&id, fresh.fence, "hibernated", 30)
        .await
        .unwrap();
    store
        .begin_deletion(&id, "boot", 60_000, 31, false)
        .await
        .unwrap();
    store.delete_instance(&id, "boot", 32).await.unwrap();

    let store = restart(backend, store, location).await;
    let again = store
        .claim_and_hydrate(&id, "boot", 60_000, 33)
        .await
        .unwrap();
    let reborn = store.inspect_instance(&id).await.unwrap().unwrap();
    assert!(reborn.first_event_seq > before.latest_event_seq + 1);
    assert_eq!(reborn.latest_event_seq, reborn.first_event_seq - 1);
    assert_eq!(reborn.oldest_event_seq, reborn.first_event_seq);
    run_turn(&store, &id, again.fence, 1, "t3", 40).await;
    let events = store.events_since(&id, 0, 10).await.unwrap();
    assert_eq!(events[0].event_seq, reborn.first_event_seq);
    let after = store.inspect_instance(&id).await.unwrap().unwrap();
    assert_eq!(after.oldest_event_seq, reborn.first_event_seq);
    assert_eq!(after.first_event_seq, reborn.first_event_seq);

    let other = InstanceId::new("assistant", "timezone-first");
    store
        .set_instance_timezone(&other, Some("Europe/Berlin"), 41)
        .await
        .unwrap();
    let created = store.inspect_instance(&other).await.unwrap().unwrap();
    assert!(created.first_event_seq > events.last().unwrap().event_seq);
    store.set_instance_timezone(&other, None, 42).await.unwrap();
    let unchanged = store.inspect_instance(&other).await.unwrap().unwrap();
    assert_eq!(unchanged.first_event_seq, created.first_event_seq);
}

async fn an_interaction_answer_is_found_however_old_it_is<B: ConformanceBackend>(
    backend: &B,
    store: B::Store,
    location: &B::Location,
) {
    let id = InstanceId::new("assistant", "answered-long-ago");
    let turn_id = "answered-turn";
    store
        .enqueue_mailbox(&id, &sample_envelope(turn_id, 1_000), None)
        .await
        .unwrap();
    let claimed = store
        .claim_and_hydrate(&id, "boot", 60_000, 1_000)
        .await
        .unwrap();
    store
        .pop_mailbox_fenced(&id, claimed.fence)
        .await
        .unwrap()
        .unwrap();
    store
        .append_frame_fenced(
            &id,
            claimed.fence,
            &[tool_call_entry(1, turn_id, "request-1")],
            &[],
            None,
            60_000,
            1_001,
        )
        .await
        .unwrap();
    let (snapshot, interaction) = approval(turn_id, "request-1");
    store
        .persist_suspension_fenced(&id, claimed.fence, &snapshot, &[], 1_002)
        .await
        .unwrap();
    let answered = HostEvent::InteractionAnswered {
        turn_id: turn_id.into(),
        interaction_id: interaction.interaction_id.clone(),
        approved: false,
        decision: borril_kernel::ResumeDecision::Reject {
            source: borril_kernel::DenialSource::User,
            reason: "no".into(),
        },
        by: Some("tester".into()),
        principal: Some("ada".into()),
        idempotency_key: Some("k1".into()),
    };
    let claimed = store
        .claim_and_hydrate(&id, "boot", 60_000, 1_003)
        .await
        .unwrap();
    store
        .clear_suspension_fenced(&id, claimed.fence, std::slice::from_ref(&answered), 1_003)
        .await
        .unwrap();
    store
        .commit_turn_fenced(
            &id,
            claimed.fence,
            turn_id,
            &completed(turn_id),
            &borril_kernel::TurnCost::default(),
            &CoreProfile::default(),
            None,
            60_000,
            1_004,
        )
        .await
        .unwrap();
    for n in 2..=6u64 {
        run_turn(
            &store,
            &id,
            claimed.fence,
            n,
            &format!("later-{n}"),
            1_000 + n * 10,
        )
        .await;
    }
    let other = InstanceId::new("assistant", "answered-elsewhere");
    let store = restart(backend, store, location).await;

    let found = store
        .interaction_answer(&id, &interaction.interaction_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(found.event, answered);
    assert_eq!(found.turn_id, turn_id);
    assert!(
        store
            .interaction_answer(&id, "approve-missing")
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        store
            .interaction_answer(&other, &interaction.interaction_id)
            .await
            .unwrap()
            .is_none()
    );
}

async fn events_since_pages_in_order_per_instance<B: ConformanceBackend>(
    backend: &B,
    store: B::Store,
    location: &B::Location,
) {
    let id = InstanceId::new("assistant", "events");
    let other = InstanceId::new("assistant", "events-other");
    assert_eq!(store.durable_event_cursor().await.unwrap(), 0);
    let lease = store
        .claim_and_hydrate(&id, "boot", 60_000, 1)
        .await
        .unwrap();
    let other_lease = store
        .claim_and_hydrate(&other, "boot", 60_000, 1)
        .await
        .unwrap();
    let mut cursor = 0;
    for n in 1..=4u64 {
        run_turn(&store, &id, lease.fence, n, &format!("t{n}"), 10 * n).await;
        let now = store.durable_event_cursor().await.unwrap();
        assert!(now > cursor);
        cursor = now;
    }
    run_turn(&store, &other, other_lease.fence, 1, "o1", 50).await;

    let store = restart(backend, store, location).await;
    let all = store.events_since(&id, 0, 100).await.unwrap();
    let turns: Vec<_> = all.iter().filter_map(|e| finished_turn(&e.event)).collect();
    assert_eq!(turns, ["t1", "t2", "t3", "t4"]);
    assert!(all.windows(2).all(|w| w[0].event_seq < w[1].event_seq));
    assert!(all.iter().all(|e| e.instance_id == id.canonical()));

    let page = store.events_since(&id, 0, 2).await.unwrap();
    assert_eq!(page.len(), 2);
    let rest = store
        .events_since(&id, page[1].event_seq, 100)
        .await
        .unwrap();
    assert_eq!(rest.len(), all.len() - 2);
    assert_eq!(rest[0].event_seq, all[2].event_seq);
    assert!(
        store
            .events_since(&id, all.last().unwrap().event_seq, 100)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(store.durable_event_cursor().await.unwrap() > cursor);
}

async fn idle_compaction_is_due_once_at_its_deadline<B: ConformanceBackend>(
    backend: &B,
    store: B::Store,
    location: &B::Location,
) {
    let id = InstanceId::new("assistant", "idle");
    let lease = store
        .claim_and_hydrate(&id, "boot", 60_000, 1)
        .await
        .unwrap();
    store
        .arm_idle_compaction_fenced(&id, lease.fence + 1, 500, 900, "chat", false, 2)
        .await
        .ok();
    assert!(
        store
            .take_due_idle_compactions(10_000, 10)
            .await
            .unwrap()
            .is_empty()
    );
    store
        .arm_idle_compaction_fenced(&id, lease.fence, 1_000, 2_000, "chat", true, 3)
        .await
        .unwrap();

    let store = restart(backend, store, location).await;
    assert!(
        store
            .take_due_idle_compactions(999, 10)
            .await
            .unwrap()
            .is_empty()
    );
    let due = store.take_due_idle_compactions(1_000, 10).await.unwrap();
    assert_eq!(
        due,
        [DueIdleCompaction {
            instance_id: id.clone(),
            cache_expires_at_ms: 2_000,
            port_id: "chat".into(),
            use_fallback: true,
        }]
    );
    assert!(
        store
            .take_due_idle_compactions(5_000, 10)
            .await
            .unwrap()
            .is_empty()
    );

    store
        .arm_idle_compaction_fenced(&id, lease.fence, 3_000, 4_000, "chat", false, 4)
        .await
        .unwrap();
    store.clear_idle_compaction(&id).await.unwrap();
    assert!(
        store
            .take_due_idle_compactions(10_000, 10)
            .await
            .unwrap()
            .is_empty()
    );
}

async fn vault_recall_stays_in_its_namespace<B: ConformanceBackend>(
    _backend: &B,
    store: B::Store,
    _location: &B::Location,
) {
    let alice = InstanceId::new("assistant", "alice");
    let bob = InstanceId::new("assistant", "bob");
    for (instance, n) in [(&alice, "1"), (&alice, "2"), (&bob, "3")] {
        store
            .vault_insert(&turn_memory(instance, &format!("v{n}"), "t1"))
            .await
            .unwrap();
    }
    let namespace = format!("vault:{}", alice.canonical());
    let recalled = store.vault_recall(&namespace, "tea", 10).await.unwrap();
    let ids: BTreeSet<_> = recalled.iter().map(|e| e.id.as_str()).collect();
    assert_eq!(ids, BTreeSet::from(["v1", "v2"]));
    assert!(recalled.iter().all(|e| e.namespace == namespace));
    assert_eq!(
        store
            .vault_recall(&namespace, "tea", 1)
            .await
            .unwrap()
            .len(),
        1
    );
    assert!(
        store
            .vault_recall(&namespace, "coffee", 10)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(
        store
            .vault_recall("vault:assistant:nobody", "tea", 10)
            .await
            .unwrap()
            .is_empty()
    );
    let bobs = store
        .vault_recall(&format!("vault:{}", bob.canonical()), "tea", 10)
        .await
        .unwrap();
    assert_eq!(bobs.len(), 1);
    assert_eq!(bobs[0].id, "v3");

    store.vault_record_citation("v1", 77).await.unwrap();
    let cited = store
        .vault_recall(&namespace, "tea", 10)
        .await
        .unwrap()
        .into_iter()
        .find(|e| e.id == "v1")
        .unwrap();
    assert_eq!(cited.citation_count, 1);
    assert_eq!(cited.last_cited_at_ms, Some(77));
}

async fn a_vault_id_is_replaced_only_in_its_own_namespace<B: ConformanceBackend>(
    _backend: &B,
    store: B::Store,
    _location: &B::Location,
) {
    let alice = InstanceId::new("assistant", "alice");
    let bob = InstanceId::new("assistant", "bob");
    store
        .enqueue_mailbox(&bob, &sample_envelope("t1", 1), None)
        .await
        .unwrap();
    store
        .claim_and_hydrate(&bob, "boot", 60_000, 1)
        .await
        .unwrap();
    let first = turn_memory(&alice, "pref-1", "t1");
    store.vault_insert(&first).await.unwrap();

    let taken = turn_memory(&bob, "pref-1", "t1");
    assert!(matches!(
        store.vault_insert(&taken).await,
        Err(StoreError::InvalidId(_))
    ));
    assert!(matches!(
        store.vault_insert_for_turn(&bob, &taken).await,
        Err(StoreError::InvalidId(_))
    ));
    let recall = async |instance: &InstanceId, query: &str| {
        store
            .vault_recall(&format!("vault:{}", instance.canonical()), query, 10)
            .await
            .unwrap()
            .into_iter()
            .map(|entry| entry.content)
            .collect::<Vec<_>>()
    };
    assert_eq!(recall(&alice, "tea").await, ["likes tea"]);
    assert!(recall(&bob, "tea").await.is_empty());

    let updated = VaultEntry {
        content: "likes coffee".into(),
        ..first
    };
    store.vault_insert(&updated).await.unwrap();
    assert_eq!(recall(&alice, "coffee").await, ["likes coffee"]);
    assert!(recall(&alice, "tea").await.is_empty());

    store.delete_instance(&alice, "boot", 2).await.unwrap();
    let carol = InstanceId::new("assistant", "carol");
    for id in ["pref-1", "pref-2"] {
        store
            .vault_insert(&VaultEntry {
                content: "gardening tips".into(),
                ..turn_memory(&carol, id, "t1")
            })
            .await
            .unwrap();
    }
    assert_eq!(recall(&carol, "gardening").await.len(), 2);
    assert!(recall(&carol, "tea").await.is_empty());
}

async fn a_nul_in_a_recall_query_separates_words<B: ConformanceBackend>(
    _backend: &B,
    store: B::Store,
    _location: &B::Location,
) {
    let alice = InstanceId::new("assistant", "alice");
    store
        .vault_insert(&turn_memory(&alice, "v1", "t1"))
        .await
        .unwrap();
    let namespace = format!("vault:{}", alice.canonical());
    for (query, found) in [
        ("likes\0tea", 1),
        ("tea \0", 1),
        ("tea\0coffee", 0),
        ("\0", 0),
    ] {
        assert_eq!(
            store
                .vault_recall(&namespace, query, 10)
                .await
                .unwrap()
                .len(),
            found,
            "{query:?}"
        );
    }
}

async fn subagents_are_recorded_once<B: ConformanceBackend>(
    backend: &B,
    store: B::Store,
    location: &B::Location,
) {
    let parent = InstanceId::new("boss", "dana");
    let lease = store
        .claim_and_hydrate(&parent, "boot", 60_000, 1)
        .await
        .unwrap();
    store
        .release_lease_fenced(&parent, lease.fence, "hibernated", 1)
        .await
        .unwrap();
    let seed = SubagentSeed {
        frame_entries: vec![user_entry(1, "t1"), user_entry(2, "t1")],
        checkpoint_seq: 0,
        compaction_summary: Some("summary".into()),
        ..SubagentSeed::default()
    };
    let record = subagent_record("sub_a", &parent);
    let (created, fresh) = store.create_subagent(&record, &seed).await.unwrap();
    assert!(fresh);
    assert_eq!(created.subagent_id, "sub_a");
    let mut changed = record.clone();
    changed.task = json!("something else");
    let (existing, fresh) = store
        .create_subagent(&changed, &SubagentSeed::default())
        .await
        .unwrap();
    assert!(!fresh);
    assert_eq!(existing.task, record.task);

    let (nested, _) = store
        .create_subagent(
            &SubagentRecord {
                depth: 2,
                parent_id: created.instance_id().canonical(),
                ..subagent_record("sub_b", &parent)
            },
            &SubagentSeed::default(),
        )
        .await
        .unwrap();
    assert_eq!(
        store.subagent_tree(&parent).await.unwrap(),
        [created.instance_id(), nested.instance_id()]
    );

    let store = restart(backend, store, location).await;
    let listed = store.list_subagents(&parent).await.unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].subagent_id, "sub_a");
    let child = store
        .claim_and_hydrate(&created.instance_id(), "boot", 60_000, 2)
        .await
        .unwrap();
    assert_eq!(child.frame_entries.len(), 2);
    assert_eq!(child.compaction_summary.as_deref(), Some("summary"));
    assert_eq!(store.begin_subagent_run("sub_a", 3).await.unwrap(), 1);
    assert_eq!(store.begin_subagent_run("sub_a", 4).await.unwrap(), 2);
    assert_eq!(store.subagent("sub_a").await.unwrap().unwrap().runs, 2);

    store
        .release_lease_fenced(&created.instance_id(), child.fence, "hibernated", 9)
        .await
        .unwrap();
    let discarded: BTreeSet<_> = store
        .discard_subagent("sub_a", 10)
        .await
        .unwrap()
        .into_iter()
        .collect();
    assert_eq!(
        discarded,
        BTreeSet::from(["sub_a".to_string(), "sub_b".to_string()])
    );
    assert_nothing_stored(&store, &[created.instance_id(), nested.instance_id()]).await;
    assert!(store.list_subagents(&parent).await.unwrap().is_empty());
}

fn steer(content: &str) -> SteerMessage {
    SteerMessage {
        content: content.into(),
        timestamp_ms: 5,
        seq: 0,
        sender: None,
    }
}

fn steer_entry(seq: u64, turn_id: &str, steer_seq: u64) -> FrameEntry {
    FrameEntry {
        seq,
        turn_id: turn_id.into(),
        kind: FrameEntryKind::SystemNotice {
            text: "steer".into(),
        },
        metadata: EntryMetadata {
            is_steer: true,
            steer_seq: Some(steer_seq),
            ..EntryMetadata::default()
        },
    }
}

async fn pending_steers_are_fenced_survive_a_restart_and_clear_with_their_entry<
    B: ConformanceBackend,
>(
    backend: &B,
    store: B::Store,
    location: &B::Location,
) {
    let id = InstanceId::new("assistant", "steered");
    let other = InstanceId::new("assistant", "quiet");
    let lease = store
        .claim_and_hydrate(&id, "boot", 60_000, 1)
        .await
        .unwrap();
    store
        .claim_and_hydrate(&other, "boot", 60_000, 1)
        .await
        .unwrap();
    let first = store
        .insert_pending_steer_fenced(&id, lease.fence, "t1", &steer("use metres"))
        .await
        .unwrap();
    let second = store
        .insert_pending_steer_fenced(&id, lease.fence, "t1", &steer("and be brief"))
        .await
        .unwrap();
    assert!(first > 0 && second > first, "{first} then {second}");
    assert!(
        store
            .insert_pending_steer_fenced(&id, lease.fence + 1, "t1", &steer("stale"))
            .await
            .is_err()
    );

    let store = restart(backend, store, location).await;
    let pending = store.load_pending_steers(&id).await.unwrap();
    assert_eq!(
        pending,
        vec![
            (
                "t1".to_string(),
                SteerMessage {
                    seq: first,
                    ..steer("use metres")
                }
            ),
            (
                "t1".to_string(),
                SteerMessage {
                    seq: second,
                    ..steer("and be brief")
                }
            ),
        ]
    );
    assert!(store.load_pending_steers(&other).await.unwrap().is_empty());

    store
        .append_frame_fenced(
            &id,
            lease.fence,
            &[user_entry(1, "t1"), steer_entry(2, "t1", first)],
            &[],
            None,
            60_000,
            6,
        )
        .await
        .unwrap();
    let pending = store.load_pending_steers(&id).await.unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].1.seq, second);
}

async fn instance_time_zones_are_stored_and_cleared<B: ConformanceBackend>(
    backend: &B,
    store: B::Store,
    location: &B::Location,
) {
    let id = InstanceId::new("assistant", "zoned");
    let lease = store
        .claim_and_hydrate(&id, "boot", 60_000, 1)
        .await
        .unwrap();
    assert!(lease.timezone.is_none());
    store
        .set_instance_timezone(&id, Some("Asia/Tokyo"), 2)
        .await
        .unwrap();
    store
        .release_lease_fenced(&id, lease.fence, "hibernated", 2)
        .await
        .unwrap();
    let store = restart(backend, store, location).await;
    assert_eq!(
        store.instance_timezone(&id).await.unwrap().as_deref(),
        Some("Asia/Tokyo")
    );
    assert_eq!(
        store
            .claim_and_hydrate(&id, "boot", 60_000, 3)
            .await
            .unwrap()
            .timezone
            .as_deref(),
        Some("Asia/Tokyo")
    );
    store.set_instance_timezone(&id, None, 4).await.unwrap();
    assert!(store.instance_timezone(&id).await.unwrap().is_none());
    assert!(
        store
            .instance_timezone(&InstanceId::new("assistant", "nobody"))
            .await
            .unwrap()
            .is_none()
    );
}

async fn permission_modes_are_stored_and_cleared<B: ConformanceBackend>(
    backend: &B,
    store: B::Store,
    location: &B::Location,
) {
    let id = InstanceId::new("assistant", "moded");
    store
        .set_instance_permission_mode(&id, Some(PermissionMode::Ask), 1)
        .await
        .unwrap();
    let lease = store
        .claim_and_hydrate(&id, "boot", 60_000, 2)
        .await
        .unwrap();
    assert_eq!(lease.permission_mode, Some(PermissionMode::Ask));
    store
        .set_instance_permission_mode(&id, Some(PermissionMode::AllowAll), 3)
        .await
        .unwrap();
    store
        .release_lease_fenced(&id, lease.fence, "hibernated", 4)
        .await
        .unwrap();
    let store = restart(backend, store, location).await;
    let inspected = store.inspect_instance(&id).await.unwrap().unwrap();
    assert_eq!(inspected.permission_mode, Some(PermissionMode::AllowAll));
    store
        .set_instance_permission_mode(&id, Some(PermissionMode::Plan), 5)
        .await
        .unwrap();
    let store = restart(backend, store, location).await;
    let inspected = store.inspect_instance(&id).await.unwrap().unwrap();
    assert_eq!(inspected.permission_mode, Some(PermissionMode::Plan));
    store
        .set_instance_permission_mode(&id, None, 5)
        .await
        .unwrap();
    let lease = store
        .claim_and_hydrate(&id, "boot", 60_000, 6)
        .await
        .unwrap();
    assert_eq!(lease.permission_mode, None);
}

async fn model_choices_are_fenced_stored_and_cleared<B: ConformanceBackend>(
    backend: &B,
    store: B::Store,
    location: &B::Location,
) {
    let id = InstanceId::new("assistant", "switched");
    let small = borril_kernel::ModelRef {
        provider: "mock".into(),
        model: "small".into(),
        reasoning_effort: Some(borril_kernel::ReasoningEffort::High),
    };
    store
        .set_instance_model(&id, None, Some(&small), 1)
        .await
        .unwrap();
    let lease = store
        .claim_and_hydrate(&id, "boot", 60_000, 2)
        .await
        .unwrap();
    assert_eq!(lease.model_override.as_ref(), Some(&small));
    let stale = store
        .set_instance_model(&id, Some(lease.fence + 1), None, 3)
        .await
        .unwrap_err();
    assert!(matches!(stale, StoreError::FenceLost { .. }), "{stale:?}");
    let large = borril_kernel::ModelRef {
        model: "large".into(),
        reasoning_effort: None,
        ..small.clone()
    };
    store
        .set_instance_model(&id, Some(lease.fence), Some(&large), 4)
        .await
        .unwrap();
    store
        .release_lease_fenced(&id, lease.fence, "hibernated", 5)
        .await
        .unwrap();
    let store = restart(backend, store, location).await;
    let inspected = store.inspect_instance(&id).await.unwrap().unwrap();
    assert_eq!(inspected.model_override.as_ref(), Some(&large));
    store.set_instance_model(&id, None, None, 6).await.unwrap();
    let lease = store
        .claim_and_hydrate(&id, "boot", 60_000, 7)
        .await
        .unwrap();
    assert_eq!(lease.model_override, None);
}

async fn a_judge_wait_keeps_the_lease_and_survives_a_crash<B: ConformanceBackend>(
    backend: &B,
    store: B::Store,
    location: &B::Location,
) {
    let id = InstanceId::new("assistant", "judged");
    let lease = store
        .claim_and_hydrate(&id, "boot", 60_000, 1)
        .await
        .unwrap();
    store
        .append_frame_fenced(
            &id,
            lease.fence,
            &[tool_call_entry(1, "t1", "request-1")],
            &[],
            None,
            60_000,
            2,
        )
        .await
        .unwrap();
    let (mut snapshot, mut interaction) = approval("t1", "request-1");
    interaction.kind = JUDGE_INTERACTION_KIND.into();
    snapshot.interaction = interaction.clone();
    assert!(matches!(
        store
            .persist_judge_wait_fenced(&id, lease.fence + 1, &snapshot, 3)
            .await,
        Err(StoreError::FenceLost { .. })
    ));
    store
        .persist_judge_wait_fenced(&id, lease.fence, &snapshot, 3)
        .await
        .unwrap();
    let inspected = store.inspect_instance(&id).await.unwrap().unwrap();
    assert_eq!(inspected.awaiting_judge, Some(interaction.clone()));
    assert_eq!(inspected.suspended_interaction, None);
    assert_eq!(inspected.lifecycle, "active");
    let working = store
        .list_instances(&InstanceListQuery {
            lifecycle: Some("active".into()),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(working.len(), 1);
    assert!(
        store
            .claim_and_hydrate(&id, "other", 60_000, 4)
            .await
            .is_err(),
        "a judge wait keeps the lease"
    );
    store
        .renew_lease_fenced(&id, lease.fence, 60_005, 5)
        .await
        .unwrap();
    let store = restart(backend, store, location).await;
    let recovered = store
        .claim_and_hydrate(&id, "boot-2", 60_000, 120_000)
        .await
        .unwrap();
    assert_eq!(
        recovered.suspended.map(|s| s.interaction),
        Some(interaction)
    );
    store
        .clear_suspension_fenced(&id, recovered.fence, &[], 120_001)
        .await
        .unwrap();
    assert!(
        store
            .inspect_instance(&id)
            .await
            .unwrap()
            .unwrap()
            .awaiting_judge
            .is_none()
    );
}

async fn the_last_model_call_is_the_last_one_that_used_the_conversations_cache<
    B: ConformanceBackend,
>(
    _backend: &B,
    store: B::Store,
    _location: &B::Location,
) {
    let id = InstanceId::new("assistant", "calls");
    let first = store
        .claim_and_hydrate(&id, "boot", 60_000, 1)
        .await
        .unwrap();
    assert_eq!(first.last_model_call, None);
    let call = |event_type: &str, model: &str, ended_at_ms, tokens_cached| TraceRecord {
        event_type: event_type.into(),
        provider: Some("scripted".into()),
        model: Some(model.into()),
        tokens_in: 100,
        tokens_cached,
        latency_ms: 400,
        created_at_ms: ended_at_ms,
        ..turn_trace(&id, "t1")
    };
    let last = async || {
        let info = store.inspect_instance(&id).await.unwrap().unwrap();
        let call = info.last_model_call.unwrap();
        assert_eq!(info.last_model_call_at_ms, Some(call.started_at_ms));
        (call.provider, call.model, call.started_at_ms)
    };
    let answer = call(super::TRACE_MODEL_CALL, "big", 1_000, 0);
    store.append_trace(&answer).await.unwrap();
    let expected = ("scripted".to_string(), "big".to_string(), 600);
    assert_eq!(last().await, expected);

    for other in [
        call(super::TRACE_JUDGE_CALL, "small", 2_000, 50),
        call(super::TRACE_COMPACTION_CALL, "small", 3_000, 50),
        call(super::TRACE_PROACTIVE_CHECK, "big", 4_000, 0),
    ] {
        store.append_trace(&other).await.unwrap();
        assert_eq!(last().await, expected, "{}", other.event_type);
    }
    let check = call(super::TRACE_PROACTIVE_CHECK, "big", 5_000, 90);
    store.append_trace(&check).await.unwrap();
    assert_eq!(last().await, ("scripted".into(), "big".into(), 4_600));

    store
        .release_lease_fenced(&id, first.fence, "hibernated", 6_000)
        .await
        .unwrap();
    let again = store
        .claim_and_hydrate(&id, "boot-2", 60_000, 7_000)
        .await
        .unwrap();
    assert_eq!(again.last_model_call.unwrap().started_at_ms, 4_600);
}

async fn artifacts_and_traces_are_listed_per_instance<B: ConformanceBackend>(
    _backend: &B,
    store: B::Store,
    _location: &B::Location,
) {
    let id = InstanceId::new("assistant", "artifacts");
    let other = InstanceId::new("assistant", "artifacts-other");
    store
        .claim_and_hydrate(&id, "boot", 60_000, 1)
        .await
        .unwrap();
    store
        .store_artifact(&turn_artifact(&id, "a1", "t1"))
        .await
        .unwrap();
    store
        .store_artifact(&turn_artifact(&id, "a2", "t2"))
        .await
        .unwrap();
    store
        .store_artifact(&turn_artifact(&other, "a3", "t1"))
        .await
        .unwrap();
    assert_eq!(
        store.load_artifact("a1").await.unwrap(),
        Some(turn_artifact(&id, "a1", "t1"))
    );
    assert!(
        !store.load_artifact("a2").await.unwrap().unwrap().trusted,
        "an artifact remembers an untrusted source"
    );
    assert!(store.load_artifact("missing").await.unwrap().is_none());
    assert!(
        store
            .store_artifact(&turn_artifact(&other, "a1", "t9"))
            .await
            .is_err(),
        "an artifact id never moves to another instance"
    );
    assert_eq!(
        store.load_artifact("a1").await.unwrap(),
        Some(turn_artifact(&id, "a1", "t1"))
    );
    store
        .store_artifact(&turn_artifact(&id, "a1", "t1"))
        .await
        .unwrap();
    assert_eq!(store.list_artifacts(&id, None, 10).await.unwrap().len(), 2);
    let in_turn = store.list_artifacts(&id, Some("t2"), 10).await.unwrap();
    assert_eq!(in_turn.len(), 1);
    assert_eq!(in_turn[0].artifact_id, "a2");

    store.append_trace(&turn_trace(&id, "t1")).await.unwrap();
    store.append_trace(&turn_trace(&other, "t1")).await.unwrap();
    let traces = store
        .query_traces(&TraceQuery {
            instance_id: Some(id.canonical()),
            ..TraceQuery::default()
        })
        .await
        .unwrap();
    assert_eq!(traces.len(), 1);
    assert_eq!(traces[0].instance_id, id.canonical());

    let metered = TraceRecord {
        tokens_in: 100,
        tokens_out: 40,
        cost_microdollars: 7,
        ..turn_trace(&id, "t2")
    };
    store.append_trace(&metered).await.unwrap();
    let summary = store
        .metrics_summary(&MetricsQuery {
            instance_id: Some(id.canonical()),
            ..MetricsQuery::default()
        })
        .await
        .unwrap();
    assert_eq!(summary.total_calls, 2);
    assert_eq!(summary.tokens_in, 100);
    assert_eq!(summary.tokens_out, 40);
    assert_eq!(summary.cost_microdollars, 7);
    let by_turn = store
        .metrics_summary(&MetricsQuery {
            instance_id: Some(id.canonical()),
            root_turn_id: Some("t2".into()),
            ..MetricsQuery::default()
        })
        .await
        .unwrap();
    assert_eq!(by_turn.total_calls, 1);

    for (event_type, cost) in [
        (super::TRACE_COMPACTION_CALL, 5),
        (super::TRACE_REVIEW_CALL, 6),
    ] {
        let paid = TraceRecord {
            event_type: event_type.into(),
            tokens_in: 10,
            cost_microdollars: cost,
            ..turn_trace(&id, "t3")
        };
        store.append_trace(&paid).await.unwrap();
    }
    let background = store
        .metrics_summary(&MetricsQuery {
            instance_id: Some(id.canonical()),
            root_turn_id: Some("t3".into()),
            ..MetricsQuery::default()
        })
        .await
        .unwrap();
    assert_eq!(
        (
            background.total_calls,
            background.tokens_in,
            background.cost_microdollars
        ),
        (2, 20, 11),
        "compaction and review calls count like every other paid call"
    );

    let proactive = TraceRecord {
        event_type: super::TRACE_PROACTIVE_CHECK.into(),
        ..turn_trace(&id, "")
    };
    assert!(store.append_instance_trace(&proactive).await.unwrap());
    assert!(
        !store
            .append_instance_trace(&turn_trace(&InstanceId::new("assistant", "nobody"), ""))
            .await
            .unwrap()
    );

    store
        .claim_and_hydrate(&other, "boot", 60_000, 1)
        .await
        .unwrap();
    store
        .claim_and_hydrate(&InstanceId::new("helper", "h1"), "boot", 60_000, 1)
        .await
        .unwrap();
    let listed: BTreeSet<_> = store
        .list_instances(&InstanceListQuery {
            template_id: Some("assistant".into()),
            lifecycle: None,
            limit: 10,
            offset: 0,
            ..Default::default()
        })
        .await
        .unwrap()
        .into_iter()
        .map(|i| i.instance_id)
        .collect();
    assert_eq!(listed, BTreeSet::from([id.canonical(), other.canonical()]));
    let page = store
        .list_instances(&InstanceListQuery {
            template_id: None,
            lifecycle: Some("active".into()),
            limit: 2,
            offset: 2,
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(page.len(), 1);

    store
        .begin_deletion(&id, "boot", 60_000, 2, true)
        .await
        .unwrap();
    assert!(!store.append_instance_trace(&proactive).await.unwrap());
    store.checkpoint_wal().await.unwrap();
}

async fn spend_counts_a_users_roots_and_subagents_and_caps_survive_a_restart<
    B: ConformanceBackend,
>(
    backend: &B,
    store: B::Store,
    location: &B::Location,
) {
    let root = InstanceId::new("assistant", "spender");
    let other_agent = InstanceId::new("coach", "spender");
    let stranger = InstanceId::new("assistant", "someone-else");
    for id in [&root, &other_agent, &stranger] {
        store
            .claim_and_hydrate(id, "boot", 60_000, 1)
            .await
            .unwrap();
    }
    store
        .create_subagent(
            &subagent_record("sub_spend", &root),
            &SubagentSeed {
                frame_entries: vec![user_entry(1, "t1")],
                ..SubagentSeed::default()
            },
        )
        .await
        .unwrap();
    let child = InstanceId::new("helper", "sub_spend");
    let priced = |id: &InstanceId, at: u64, cost: i64| TraceRecord {
        cost_microdollars: cost,
        created_at_ms: at,
        ..turn_trace(id, "t1")
    };
    for trace in [
        priced(&root, 100_000, 5),
        priced(&root, 130_000, 7),
        priced(&child, 140_000, 11),
        priced(&other_agent, 200_000, 13),
        priced(&stranger, 200_000, 1_000),
        priced(&root, 50_000, 999),
    ] {
        store.append_trace(&trace).await.unwrap();
    }
    let buckets = store.spend_since("spender", 60_000).await.unwrap();
    assert_eq!(
        buckets,
        vec![
            SpendBucket {
                start_ms: 60_000,
                cost_microdollars: 5
            },
            SpendBucket {
                start_ms: 120_000,
                cost_microdollars: 18
            },
            SpendBucket {
                start_ms: 180_000,
                cost_microdollars: 13
            },
        ],
        "a user's spend counts every agent and subagent, inside the window only"
    );
    assert_eq!(
        store
            .discard_subagent("sub_spend", 10_000_000)
            .await
            .unwrap(),
        vec!["sub_spend".to_string()]
    );
    assert!(
        store
            .delete_instance(&root, "boot", 10_000_000)
            .await
            .unwrap()
            .existed
    );
    store
        .gc(&RetentionPolicy::all_created_before(10_000_000))
        .await
        .unwrap();
    assert_eq!(
        store.spend_since("spender", 60_000).await.unwrap(),
        buckets,
        "discarding a subagent, deleting a session or pruning traces keeps the user's spend"
    );
    store.forget_spend("spender").await.unwrap();
    assert!(store.spend_since("spender", 0).await.unwrap().is_empty());
    assert_eq!(
        store.spend_since("someone-else", 0).await.unwrap(),
        vec![SpendBucket {
            start_ms: 180_000,
            cost_microdollars: 1_000
        }],
        "forgetting one user's spend leaves the others"
    );

    assert_eq!(store.daily_spend_cap("spender").await.unwrap(), None);
    store
        .set_daily_spend_cap("spender", Some(Limit::At(20_000_000)), 1)
        .await
        .unwrap();
    store
        .set_daily_spend_cap("vip", Some(Limit::Unlimited), 1)
        .await
        .unwrap();
    let store = restart(backend, store, location).await;
    assert_eq!(
        store.daily_spend_cap("spender").await.unwrap(),
        Some(Limit::At(20_000_000))
    );
    assert_eq!(
        store.daily_spend_cap("vip").await.unwrap(),
        Some(Limit::Unlimited)
    );
    store.set_daily_spend_cap("vip", None, 2).await.unwrap();
    assert_eq!(store.daily_spend_cap("vip").await.unwrap(), None);
}

fn subagent_record(subagent_id: &str, parent: &InstanceId) -> SubagentRecord {
    SubagentRecord {
        subagent_id: subagent_id.into(),
        template_id: "helper".into(),
        parent_id: parent.canonical(),
        root_id: parent.canonical(),
        parent_turn_id: "t1".into(),
        parent_call_id: Some("c1".into()),
        depth: 1,
        port_id: "ask".into(),
        task: json!("dig"),
        warm_fork: false,
        allowed_tools: None,
        max_steps: 4,
        max_depth: 3,
        prompt_cache_key: format!("helper:{subagent_id}"),
        seed_seq: 2,
        status: SubagentStatus::Stopped,
        outcome: None,
        runs: 0,
        created_at_ms: 10,
        updated_at_ms: 10,
    }
}

async fn schedule_writes_by_the_agent_are_fenced_and_bounded<B: ConformanceBackend>(
    _backend: &B,
    store: B::Store,
    _location: &B::Location,
) {
    let id = InstanceId::new("assistant", "u1");
    let lease = store
        .claim_and_hydrate(&id, "boot", 60_000, 1)
        .await
        .unwrap();
    let schedule = |n: u32| Schedule {
        schedule_id: format!("sch_{n}"),
        instance_id: id.canonical(),
        kind: ScheduleKind::Once,
        next_fire_at_ms: Some(10_000),
        interval_ms: None,
        port_id: "ask".into(),
        message: serde_json::json!({ "message": "wake" }),
        created_by: ScheduleCreator::Agent,
        fire_count: 0,
        last_dispatch_id: None,
        cancelled_at_ms: None,
        created_at_ms: 1,
    };
    assert!(matches!(
        store
            .create_schedule(&schedule(0), Some(lease.fence + 1), Some(2))
            .await,
        Err(StoreError::FenceLost { .. })
    ));
    store
        .create_schedule(&schedule(1), Some(lease.fence), Some(2))
        .await
        .unwrap();
    store
        .create_schedule(&schedule(2), Some(lease.fence), Some(2))
        .await
        .unwrap();
    assert!(matches!(
        store
            .create_schedule(&schedule(3), Some(lease.fence), Some(2))
            .await,
        Err(StoreError::ScheduleLimit { limit: 2, .. })
    ));
    assert!(matches!(
        store
            .cancel_schedule(&id, "sch_1", Some(lease.fence + 1), 5)
            .await,
        Err(StoreError::FenceLost { .. })
    ));
    assert!(
        store
            .cancel_schedule(&id, "sch_1", Some(lease.fence), 5)
            .await
            .unwrap()
    );
    store
        .create_schedule(&schedule(3), Some(lease.fence), Some(2))
        .await
        .unwrap();
    let taken = store.take_due_schedules(10_000, 10).await.unwrap();
    assert_eq!(taken.len(), 2);
    assert!(
        !store
            .cancel_schedule(&id, "sch_1", Some(lease.fence), 6)
            .await
            .unwrap()
    );
    assert!(store.cancel_schedule(&id, "sch_2", None, 6).await.unwrap());
    assert_eq!(store.take_due_schedules(20_000, 10).await.unwrap().len(), 1);
    store
        .ack_schedule_dispatch("sch_3", "sched:sch_3:1")
        .await
        .unwrap();
    assert!(
        store
            .take_due_schedules(20_000, 10)
            .await
            .unwrap()
            .is_empty()
    );
}

async fn approval_snapshot_survives_interruption_until_cleared<B: ConformanceBackend>(
    _backend: &B,
    store: B::Store,
    _location: &B::Location,
) {
    let id = InstanceId::new("assistant", "interrupted-approval");
    let turn_id = "approval-turn";
    store
        .enqueue_mailbox(&id, &sample_envelope(turn_id, 1_000), None)
        .await
        .unwrap();
    let claimed = store
        .claim_and_hydrate(&id, "boot-1", 30_000, 1_000)
        .await
        .unwrap();
    store
        .pop_mailbox_fenced(&id, claimed.fence)
        .await
        .unwrap()
        .unwrap();
    store
        .append_frame_fenced(
            &id,
            claimed.fence,
            &[tool_call_entry(1, turn_id, "request-1")],
            &[],
            None,
            30_000,
            1_001,
        )
        .await
        .unwrap();
    let (snapshot, interaction) = approval(turn_id, "request-1");
    store
        .persist_suspension_fenced(&id, claimed.fence, &snapshot, &[], 1_002)
        .await
        .unwrap();
    let before_approval = store
        .claim_and_hydrate(&id, "boot-1", 30_000, 1_003)
        .await
        .unwrap();
    let claimed_again = store.inspect_instance(&id).await.unwrap().unwrap();
    assert_eq!(claimed_again.lifecycle, "suspended");
    assert_eq!(
        claimed_again.suspended_interaction,
        Some(interaction.clone())
    );
    for (lifecycle, listed) in [("suspended", vec![id.canonical()]), ("active", vec![])] {
        let rows = store
            .list_instances(&InstanceListQuery {
                lifecycle: Some(lifecycle.into()),
                ..Default::default()
            })
            .await
            .unwrap();
        assert!(rows.iter().all(|row| row.lifecycle == lifecycle));
        let ids: Vec<_> = rows.into_iter().map(|row| row.instance_id).collect();
        assert_eq!(
            ids, listed,
            "a claimed session that waits for an answer is listed as suspended"
        );
    }
    store
        .release_lease_on_crash_fenced(&id, before_approval.fence, 1_004, true)
        .await
        .unwrap();
    let still_pending = store.inspect_instance(&id).await.unwrap().unwrap();
    assert_eq!(still_pending.lifecycle, "suspended");
    assert_eq!(still_pending.suspended_interaction, Some(interaction));
    assert_eq!(still_pending.mailbox_claimed, 1);
    assert!(store.events_since(&id, 0, 10).await.unwrap().is_empty());

    let after_approval = store
        .claim_and_hydrate(&id, "boot-1", 30_000, 1_005)
        .await
        .unwrap();
    store
        .clear_suspension_fenced(&id, after_approval.fence, &[], 1_006)
        .await
        .unwrap();
    for (boot, exclusive) in [("boot-2", false), ("boot-1", true)] {
        assert!(
            store
                .reap_orphaned_leases(boot, 1_007, exclusive, 100)
                .await
                .unwrap()
                .is_empty(),
            "a live lease stays unless another boot left it in an exclusive store"
        );
    }
    assert_eq!(
        store
            .reap_orphaned_leases("boot-2", 1_007, true, 100)
            .await
            .unwrap(),
        [id.canonical()]
    );
    let completed = store.inspect_instance(&id).await.unwrap().unwrap();
    assert_eq!(completed.lifecycle, "hibernated");
    assert!(completed.suspended_interaction.is_none());
    assert_eq!(completed.mailbox_dead_letter, 1);
    let events = store.events_since(&id, 0, 10).await.unwrap();
    assert_eq!(events.len(), 1);
    assert!(matches!(&events[0].event, HostEvent::TurnFinished {
        turn_id: ended,
        outcome: TurnOutcome::Failed { code: FailureCode::RecoveryRequired, .. }, .. } if ended == turn_id));
}

async fn a_clean_stop_never_counts_toward_poison_but_a_crash_does<B: ConformanceBackend>(
    _backend: &B,
    store: B::Store,
    _location: &B::Location,
) {
    let id = InstanceId::new("assistant", "handoff-test");
    store
        .enqueue_mailbox(&id, &sample_envelope("turn-handoff", 1_000), None)
        .await
        .expect("enqueue");
    let max = DEFAULT_MAILBOX_MAX_ATTEMPTS;
    let mut now = 10_000;
    let mut stop = |counts_attempt: bool| {
        now += 1_000;
        let store = &store;
        let id = &id;
        async move {
            let hydrated = store
                .claim_and_hydrate(id, &format!("boot-{now}"), 30_000, now)
                .await
                .expect("claim");
            let popped = store
                .pop_mailbox_fenced(id, hydrated.fence)
                .await
                .expect("pop")
                .expect("item present");
            store
                .release_lease_on_crash_fenced(id, hydrated.fence, now + 1, counts_attempt)
                .await
                .expect("release");
            popped.attempts
        }
    };
    for _ in 0..=max {
        assert_eq!(stop(false).await, 0, "a clean stop never counts");
    }
    for crash in 0..max {
        assert_eq!(stop(true).await, crash);
    }
    let insp = store
        .inspect_instance(&id)
        .await
        .expect("inspect")
        .expect("exists");
    assert_eq!(insp.mailbox_queued, 0);
    assert_eq!(insp.mailbox_dead_letter, 1);
    let events = store.events_since(&id, 0, 10).await.expect("events");
    assert!(matches!(
        &events[..],
        [rec] if matches!(
            &rec.event,
            HostEvent::TurnFinished {
                outcome: TurnOutcome::Failed { code: FailureCode::PoisonMessage, .. },
                ..
            }
        )
    ));
}

async fn crash_turn<S: BorrilStore + ?Sized>(
    store: &S,
    id: &InstanceId,
    now: u64,
    entries: &[FrameEntry],
) -> Option<u32> {
    let hydrated = store
        .claim_and_hydrate(id, &format!("boot-{now}"), 30_000, now)
        .await
        .expect("claim");
    let popped = store
        .pop_mailbox_fenced(id, hydrated.fence)
        .await
        .expect("pop")?;
    if !entries.is_empty() {
        store
            .append_frame_fenced(id, hydrated.fence, entries, &[], None, 30_000, now)
            .await
            .expect("append");
    }
    store
        .release_lease_on_crash_fenced(id, hydrated.fence, now + 1, true)
        .await
        .expect("crash");
    Some(popped.attempts)
}

async fn finished_outcomes<S: BorrilStore + ?Sized>(
    store: &S,
    id: &InstanceId,
) -> Vec<FailureCode> {
    store
        .events_since(id, 0, 10)
        .await
        .expect("events")
        .into_iter()
        .filter_map(|rec| match rec.event {
            HostEvent::TurnFinished {
                outcome: TurnOutcome::Failed { code, .. },
                ..
            } => Some(code),
            _ => None,
        })
        .collect()
}

async fn a_receipt_settles_its_call_until_a_turn_end_commits<B: ConformanceBackend>(
    backend: &B,
    store: B::Store,
    location: &B::Location,
) {
    let id = InstanceId::new("assistant", "receipts");
    store
        .enqueue_mailbox(&id, &sample_envelope("t", 1_000), None)
        .await
        .unwrap();
    let first = store
        .claim_and_hydrate(&id, "boot-1", 30_000, 1_000)
        .await
        .unwrap();
    store
        .pop_mailbox_fenced(&id, first.fence)
        .await
        .unwrap()
        .unwrap();
    store
        .append_frame_fenced(
            &id,
            first.fence,
            &[tool_call_entry(1, "t", "c1")],
            &[],
            None,
            30_000,
            1_001,
        )
        .await
        .unwrap();
    let kept = receipt("t", "c1", json!({ "n": 2 }));
    for content in [json!({ "n": 1 }), json!({ "n": 2 })] {
        store
            .put_tool_receipt_fenced(&id, first.fence, &receipt("t", "c1", content))
            .await
            .unwrap();
    }
    assert_eq!(
        store.load_tool_receipts(&id).await.unwrap(),
        [(kept.clone(), false)],
        "a later receipt replaces the earlier one"
    );
    store
        .release_lease_on_crash_fenced(&id, first.fence, 1_002, true)
        .await
        .unwrap();
    assert!(
        finished_outcomes(&store, &id).await.is_empty(),
        "a call with a receipt doesn't end the turn"
    );

    let store = restart(backend, store, location).await;
    let second = store
        .claim_and_hydrate(&id, "boot-2", 30_000, 40_000)
        .await
        .unwrap();
    assert!(
        matches!(
            store
                .put_tool_receipt_fenced(&id, first.fence, &receipt("t", "c1", json!("late")))
                .await,
            Err(StoreError::FenceLost { .. })
        ),
        "a stale fence can't write a receipt"
    );
    store
        .pop_mailbox_fenced(&id, second.fence)
        .await
        .unwrap()
        .expect("the turn is delivered again");
    store
        .append_frame_fenced(
            &id,
            second.fence,
            &[tool_call_entry(2, "t", "c2")],
            &[],
            None,
            30_000,
            40_001,
        )
        .await
        .unwrap();
    store
        .release_lease_on_crash_fenced(&id, second.fence, 40_002, true)
        .await
        .unwrap();
    assert_eq!(
        finished_outcomes(&store, &id).await,
        [FailureCode::RecoveryRequired],
        "a call without a receipt still ends the turn"
    );
    assert_eq!(
        store.load_tool_receipts(&id).await.unwrap(),
        [(kept, true)],
        "the receipt waits for the session to load again"
    );

    let third = store
        .claim_and_hydrate(&id, "boot-3", 30_000, 80_000)
        .await
        .unwrap();
    assert_eq!(
        third.receipts,
        store.load_tool_receipts(&id).await.unwrap(),
        "the load brings the receipts along"
    );
    run_turn(&store, &id, third.fence, 3, "t-next", 80_001).await;
    assert!(store.load_tool_receipts(&id).await.unwrap().is_empty());
}

async fn a_receipt_never_settles_a_later_call_with_the_same_id<B: ConformanceBackend>(
    _backend: &B,
    store: B::Store,
    _location: &B::Location,
) {
    let id = InstanceId::new("assistant", "same-id");
    store
        .enqueue_mailbox(&id, &sample_envelope("t", 1_000), None)
        .await
        .unwrap();
    let lease = store
        .claim_and_hydrate(&id, "boot-1", 30_000, 1_000)
        .await
        .unwrap();
    store
        .pop_mailbox_fenced(&id, lease.fence)
        .await
        .unwrap()
        .unwrap();
    let append = async |entries: &[FrameEntry]| {
        store
            .append_frame_fenced(&id, lease.fence, entries, &[], None, 30_000, 1_001)
            .await
            .unwrap();
    };
    append(&[tool_call_entry(1, "t", "c1")]).await;
    store
        .put_tool_receipt_fenced(&id, lease.fence, &receipt("t", "c1", json!("sent")))
        .await
        .unwrap();
    append(&[
        tool_result_entry(2, "t", "c1"),
        tool_call_entry(3, "t", "c1"),
    ])
    .await;
    assert!(store.load_tool_receipts(&id).await.unwrap().is_empty());
    store
        .release_lease_on_crash_fenced(&id, lease.fence, 1_002, true)
        .await
        .unwrap();
    assert_eq!(
        finished_outcomes(&store, &id).await,
        [FailureCode::RecoveryRequired]
    );
}

async fn a_turn_end_keeps_the_receipts_nobody_has_read<B: ConformanceBackend>(
    _backend: &B,
    store: B::Store,
    _location: &B::Location,
) {
    let id = InstanceId::new("assistant", "unread");
    let lease = store
        .claim_and_hydrate(&id, "boot-1", 60_000, 1_000)
        .await
        .unwrap();
    store
        .enqueue_mailbox(&id, &sample_envelope("t", 1_000), None)
        .await
        .unwrap();
    store
        .pop_mailbox_fenced(&id, lease.fence)
        .await
        .unwrap()
        .unwrap();
    let append = async |entries: &[FrameEntry]| {
        store
            .append_frame_fenced(&id, lease.fence, entries, &[], None, 60_000, 1_001)
            .await
            .unwrap();
    };
    let put = async |turn: &str, call: &str| {
        store
            .put_tool_receipt_fenced(&id, lease.fence, &receipt(turn, call, json!("sent")))
            .await
            .unwrap();
    };
    append(&[
        tool_call_entry(1, "t", "read"),
        tool_call_entry(2, "t", "again"),
        tool_result_entry(3, "t", "read"),
        tool_result_entry(4, "t", "again"),
        tool_call_entry(5, "t", "again"),
        tool_call_entry(6, "t", "unread"),
    ])
    .await;
    for (turn, call) in [
        ("t", "read"),
        ("t", "again"),
        ("t", "unread"),
        ("t", "never-asked-for"),
        ("t-before", "unread"),
    ] {
        put(turn, call).await;
    }
    let failed = TurnOutcome::Failed {
        code: FailureCode::ModelFatal,
        detail: "the printer is on fire".into(),
        usage: TokenUsage::default(),
    };
    store
        .commit_turn_fenced(
            &id,
            lease.fence,
            "t",
            &failed,
            &borril_kernel::TurnCost::default(),
            &CoreProfile::default(),
            None,
            60_000,
            1_002,
        )
        .await
        .unwrap();
    assert_eq!(
        store.load_tool_receipts(&id).await.unwrap(),
        [
            (receipt("t", "again", json!("sent")), true),
            (receipt("t", "unread", json!("sent")), true),
        ],
        "the calls without a result keep their receipts"
    );
    append(&[
        tool_result_entry(7, "t", "again"),
        tool_result_entry(8, "t", "unread"),
    ])
    .await;
    assert!(store.load_tool_receipts(&id).await.unwrap().is_empty());
}

async fn own_leases_are_listed_once_they_expire_or_hold_up_a_message<B: ConformanceBackend>(
    _backend: &B,
    store: B::Store,
    _location: &B::Location,
) {
    let of = |key: &str| InstanceId::new("assistant", key);
    let mut fences = Vec::new();
    for (key, boot, lease_ms) in [
        ("a-expired", "mine", 100),
        ("b-waiting", "mine", 60_000),
        ("c-quiet", "mine", 60_000),
        ("d-foreign", "theirs", 100),
        ("e-given-back", "mine", 100),
    ] {
        let lease = store
            .claim_and_hydrate(&of(key), boot, lease_ms, 1_000)
            .await
            .unwrap();
        fences.push(lease.fence);
    }
    for key in ["b-waiting", "d-foreign", "e-given-back"] {
        store
            .enqueue_mailbox(&of(key), &sample_envelope("t", 1_000), None)
            .await
            .unwrap();
    }
    store
        .release_lease_fenced(&of("e-given-back"), fences[4], "hibernated", 1_001)
        .await
        .unwrap();

    let list = async |limit, after: Option<&InstanceId>| {
        store
            .list_own_leases_page("mine", 2_000, limit, after)
            .await
            .unwrap()
    };
    let expected = [(of("a-expired"), fences[0]), (of("b-waiting"), fences[1])];
    assert_eq!(list(10, None).await, expected);
    assert_eq!(list(1, None).await, expected[..1]);
    assert_eq!(list(1, Some(&expected[0].0)).await, expected[1..]);
    assert!(list(1, Some(&expected[1].0)).await.is_empty());
}

async fn an_interrupted_turn_resumes_unless_an_undeclared_call_is_open<B: ConformanceBackend>(
    _backend: &B,
    store: B::Store,
    _location: &B::Location,
) {
    let max = DEFAULT_MAILBOX_MAX_ATTEMPTS;
    let stored = tool_result_entry;
    let declared = |seq, turn: &str, call_id: &str, recovery| {
        let mut entry = tool_call_entry(seq, turn, call_id);
        entry.metadata.recovery.insert(call_id.into(), recovery);
        entry
    };
    let cases: [(&str, Vec<FrameEntry>, Option<FailureCode>); 5] = [
        (
            "same-id-used-again-open",
            vec![
                tool_call_entry(1, "t", "c1"),
                stored(2, "t", "c1"),
                tool_call_entry(3, "t", "c1"),
            ],
            None,
        ),
        (
            "every-result-stored",
            vec![tool_call_entry(1, "t", "c1"), stored(2, "t", "c1")],
            Some(FailureCode::PoisonMessage),
        ),
        ("undeclared-open", vec![tool_call_entry(1, "t", "c1")], None),
        (
            "rerun-open",
            vec![declared(1, "t", "c1", borril_kernel::Recovery::Rerun)],
            Some(FailureCode::RecoveryRequired),
        ),
        (
            "earlier-batch-stored-later-undeclared-open",
            vec![
                declared(1, "t", "c1", borril_kernel::Recovery::Report),
                stored(2, "t", "c1"),
                tool_call_entry(3, "t", "c2"),
            ],
            None,
        ),
    ];
    for (key, entries, at_limit) in cases {
        let id = InstanceId::new("assistant", key);
        store
            .enqueue_mailbox(&id, &sample_envelope("t", 1_000), None)
            .await
            .expect("enqueue");
        let first = crash_turn(&store, &id, 10_000, &entries).await;
        assert_eq!(first, Some(0), "{key}");
        let Some(code) = at_limit else {
            assert_eq!(
                finished_outcomes(&store, &id).await,
                vec![FailureCode::RecoveryRequired],
                "{key}: an undeclared call that may have run is never run again"
            );
            assert_eq!(crash_turn(&store, &id, 20_000, &[]).await, None, "{key}");
            continue;
        };
        assert!(finished_outcomes(&store, &id).await.is_empty(), "{key}");
        for attempt in 1..max {
            let now = 10_000 + 10_000 * u64::from(attempt);
            assert_eq!(
                crash_turn(&store, &id, now, &[]).await,
                Some(attempt),
                "{key}: a resumable turn is delivered again and counts each crash"
            );
        }
        assert_eq!(
            finished_outcomes(&store, &id).await,
            vec![code],
            "{key}: the crash limit still ends a resumed turn"
        );
        let insp = store
            .inspect_instance(&id)
            .await
            .expect("inspect")
            .expect("exists");
        assert_eq!(
            (insp.mailbox_queued, insp.mailbox_dead_letter),
            (0, 1),
            "{key}"
        );
    }
}

async fn mailbox_poison_pill_dead_letters_after_max_attempts<B: ConformanceBackend>(
    _backend: &B,
    store: B::Store,
    _location: &B::Location,
) {
    let id = InstanceId::new("assistant", "poison-test");

    store
        .enqueue_mailbox(&id, &sample_envelope("turn-poison", 1_000), None)
        .await
        .expect("enqueue");

    let max = DEFAULT_MAILBOX_MAX_ATTEMPTS;
    for cycle in 1..max {
        let boot = format!("boot-{cycle}");
        let base_ts = 100_000 * u64::from(cycle);
        let hydrated = store
            .claim_and_hydrate(&id, &boot, 30_000, base_ts)
            .await
            .expect("claim");
        let popped = store
            .pop_mailbox_fenced(&id, hydrated.fence)
            .await
            .expect("pop")
            .expect("item present");
        assert_eq!(popped.attempts, cycle - 1);
        assert_eq!(popped.max_attempts, max);

        let next_boot = format!("boot-{}", cycle + 1);
        let not_yet = store
            .reap_orphaned_leases(&next_boot, base_ts + 500, false, 100)
            .await
            .expect("reap live");
        assert!(not_yet.is_empty());

        let reaped = store
            .reap_orphaned_leases(&next_boot, base_ts + 35_000, false, 100)
            .await
            .expect("reap expired");
        assert_eq!(reaped, vec![id.canonical()]);

        let insp = store
            .inspect_instance(&id)
            .await
            .expect("inspect")
            .expect("exists");
        assert_eq!(insp.mailbox_queued, 1);
        assert_eq!(insp.mailbox_dead_letter, 0);
    }

    let hydrated = store
        .claim_and_hydrate(
            &id,
            &format!("boot-{max}"),
            30_000,
            100_000 * u64::from(max),
        )
        .await
        .expect("claim 3");
    let popped = store
        .pop_mailbox_fenced(&id, hydrated.fence)
        .await
        .expect("pop 3")
        .expect("item present 3");
    assert_eq!(popped.attempts, max - 1);
    assert_eq!(popped.max_attempts, max);

    let reaped = store
        .reap_orphaned_leases(
            &format!("boot-{}", max + 1),
            100_000 * u64::from(max) + 35_000,
            false,
            100,
        )
        .await
        .expect("reap 3");
    assert_eq!(reaped, vec![id.canonical()]);

    let hydrated4 = store
        .claim_and_hydrate(
            &id,
            &format!("boot-{}", max + 1),
            30_000,
            100_000 * u64::from(max) + 40_000,
        )
        .await
        .expect("claim 4");
    assert!(
        store
            .pop_mailbox_fenced(&id, hydrated4.fence)
            .await
            .expect("pop 4")
            .is_none()
    );

    let insp = store
        .inspect_instance(&id)
        .await
        .expect("inspect 4")
        .expect("exists");
    assert_eq!(insp.mailbox_queued, 0);
    assert_eq!(insp.mailbox_claimed, 0);
    assert_eq!(insp.mailbox_dead_letter, 1);

    let events = store.events_since(&id, 0, 10).await.expect("events_since");
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].turn_id, "turn-poison");
    assert_eq!(events[0].event_seq, 1);
    match &events[0].event {
        HostEvent::TurnFinished {
            turn_id, outcome, ..
        } => {
            assert_eq!(turn_id, "turn-poison");
            match outcome {
                TurnOutcome::Failed { code, detail, .. } => {
                    assert_eq!(*code, FailureCode::PoisonMessage);
                    assert!(detail.contains(&format!("{max} crash restarts")));
                    assert!(detail.contains("poison message protection"));
                }
                other => panic!("expected TurnOutcome::Failed, got {other:?}"),
            }
        }
        other => panic!("expected HostEvent::TurnFinished, got {other:?}"),
    }

    store
        .append_frame_fenced(
            &id,
            hydrated4.fence,
            &[],
            &[HostEvent::TurnStarted {
                turn_id: "turn-next".into(),
                port_id: "chat".into(),
            }],
            None,
            30_000,
            100_000 * u64::from(max) + 40_500,
        )
        .await
        .expect("subsequent outbox append succeeds");
    let events2 = store
        .events_since(&id, 0, 10)
        .await
        .expect("events_since 2");
    assert_eq!(events2.len(), 2);
    assert_eq!(events2[1].event_seq, 2);
}

async fn advance_checkpoint_fenced_persists_summary_and_enforces_fence<B: ConformanceBackend>(
    _backend: &B,
    store: B::Store,
    _location: &B::Location,
) {
    let id = InstanceId::new("assistant", "compact-test");

    let hydrated = store
        .claim_and_hydrate(&id, "boot-1", 30_000, 1_000)
        .await
        .expect("claim");
    let fence = hydrated.fence;
    assert_eq!(hydrated.checkpoint_seq, 0);
    assert_eq!(hydrated.compaction_summary, None);

    let entries = vec![
        FrameEntry {
            seq: 1,
            turn_id: "t1".into(),
            kind: FrameEntryKind::UserInput {
                port_id: "chat".into(),
                payload: json!({"text": "msg 1"}),
                attachments: Vec::new(),
            },
            metadata: EntryMetadata::default(),
        },
        FrameEntry {
            seq: 2,
            turn_id: "t1".into(),
            kind: FrameEntryKind::AssistantText {
                text: "reply 1".into(),
                reasoning_blocks: Vec::new(),
            },
            metadata: EntryMetadata::default(),
        },
        FrameEntry {
            seq: 3,
            turn_id: "t2".into(),
            kind: FrameEntryKind::UserInput {
                port_id: "chat".into(),
                payload: json!({"text": "msg 2"}),
                attachments: Vec::new(),
            },
            metadata: EntryMetadata::default(),
        },
    ];
    store
        .append_frame_fenced(&id, fence, &entries, &[], None, 30_000, 1_100)
        .await
        .expect("append frames");
    store
        .commit_turn_fenced(
            &id,
            fence,
            "t1",
            &TurnOutcome::Completed {
                output: json!({"text": "reply 1"}),
                usage: TokenUsage {
                    input_tokens: 120,
                    output_tokens: 80,
                    ..TokenUsage::default()
                },
            },
            &borril_kernel::TurnCost::default(),
            &CoreProfile::default(),
            None,
            30_000,
            1_200,
        )
        .await
        .expect("commit turn");

    let mut baseline = CoreProfile::default();
    baseline
        .slots
        .entry("goals".into())
        .or_default()
        .insert("exam".into(), "Pass mechanics".into());
    let truth = json!({"course": "physics"});

    let err = store
        .advance_checkpoint_fenced(
            &id,
            fence + 99,
            3,
            "bad summary",
            &baseline,
            &truth,
            4,
            1_300,
        )
        .await
        .expect_err("stale fence must fail");
    assert!(matches!(err, StoreError::FenceLost { .. }));

    store
        .advance_checkpoint_fenced(
            &id,
            fence,
            3,
            "Summary of turns 1..2",
            &baseline,
            &truth,
            4,
            1_400,
        )
        .await
        .expect("advance checkpoint");

    let insp = store
        .inspect_instance(&id)
        .await
        .expect("inspect")
        .expect("exists");
    assert_eq!(insp.checkpoint_seq, 3);
    assert_eq!(
        insp.compaction_summary.as_deref(),
        Some("Summary of turns 1..2")
    );

    store
        .release_lease_fenced(&id, fence, "hibernated", 1_500)
        .await
        .expect("release");

    let forked_id = InstanceId::new("assistant", "compact-fork");
    store
        .fork_instance(&id, &forked_id, false, 1_550)
        .await
        .expect("fork");

    let rehydrated = store
        .claim_and_hydrate(&id, "boot-2", 30_000, 1_600)
        .await
        .expect("rehydrate");
    assert_eq!(rehydrated.checkpoint_seq, 3);
    assert_eq!(
        rehydrated.compaction_summary.as_deref(),
        Some("Summary of turns 1..2")
    );
    assert_eq!(rehydrated.frame_entries.len(), 1);
    assert_eq!(rehydrated.frame_entries[0].seq, 3);
    assert_eq!(rehydrated.core_profile_baseline.as_ref(), Some(&baseline));
    assert_eq!(rehydrated.host_truth_baseline, truth);
    assert_eq!(rehydrated.thinking_floor_seq, 4);

    let forked_hydrated = store
        .claim_and_hydrate(&forked_id, "boot-2", 30_000, 1_700)
        .await
        .expect("hydrate fork");
    assert_eq!(forked_hydrated.checkpoint_seq, 3);
    assert_eq!(
        forked_hydrated.compaction_summary.as_deref(),
        Some("Summary of turns 1..2")
    );
    assert_eq!(forked_hydrated.frame_entries.len(), 1);
    assert_eq!(forked_hydrated.frame_entries[0].seq, 3);
    assert_eq!(forked_hydrated.core_profile_baseline, Some(baseline));
    assert_eq!(forked_hydrated.thinking_floor_seq, 4);
}

async fn a_subagent_is_not_recorded_once_its_parent_is_deleted<B: ConformanceBackend>(
    _backend: &B,
    store: B::Store,
    _location: &B::Location,
) {
    let parent = InstanceId::new("boss", "carol");
    store
        .claim_and_hydrate(&parent, "boot", 1_000, 1)
        .await
        .unwrap();
    store.delete_instance(&parent, "boot", 2).await.unwrap();
    assert!(
        store
            .create_subagent(
                &subagent_record("sub_late", &parent),
                &SubagentSeed::default()
            )
            .await
            .is_err()
    );
    assert_nothing_stored(&store, &[parent, InstanceId::new("helper", "sub_late")]).await;
}

async fn proactive_events_list_by_template_in_cursor_order_and_cursors_survive_gc<
    B: ConformanceBackend,
>(
    _backend: &B,
    store: B::Store,
    _location: &B::Location,
) {
    let finished = |turn_id: &str| HostEvent::TurnFinished {
        turn_id: turn_id.into(),
        outcome: TurnOutcome::Completed {
            output: json!({"text": "hi"}),
            usage: TokenUsage::default(),
        },
        cost: None,
    };
    let failed_check = HostEvent::ProactiveCheckFailed {
        check_id: "proactive_check_1".into(),
        error: "key revoked".into(),
    };
    let buddy = InstanceId::new("buddy", "u1");
    let buddy2 = InstanceId::new("buddy2", "u1");
    let mut fences = std::collections::HashMap::new();
    for id in [&buddy, &buddy2] {
        store
            .enqueue_mailbox(id, &sample_envelope("seed", 1_000), None)
            .await
            .unwrap();
        let claimed = store
            .claim_and_hydrate(id, "boot-1", 30_000, 1_000)
            .await
            .unwrap();
        fences.insert(id.canonical(), claimed.fence);
    }
    let append = |id: &InstanceId, events: Vec<HostEvent>| {
        let store = &store;
        let fence = fences[&id.canonical()];
        let id = id.clone();
        async move {
            store
                .append_frame_fenced(&id, fence, &[], &events, None, 30_000, 1_100)
                .await
                .unwrap();
        }
    };
    assert_eq!(store.durable_event_cursor().await.unwrap(), 0);
    append(
        &buddy,
        vec![
            HostEvent::TurnStarted {
                turn_id: "turn_proactive_a".into(),
                port_id: "main".into(),
            },
            finished("turn_proactive_a"),
            finished("turn_plain"),
        ],
    )
    .await;
    append(&buddy2, vec![finished("turn_proactive_b")]).await;
    append(&buddy, vec![failed_check.clone()]).await;

    let all = store.proactive_events_after(None, 0, 10).await.unwrap();
    let turns: Vec<_> = all.iter().map(|e| e.record.turn_id.as_str()).collect();
    assert_eq!(
        turns,
        ["turn_proactive_a", "turn_proactive_b", "proactive_check_1"]
    );
    assert!(all.windows(2).all(|w| w[0].cursor < w[1].cursor));
    let only_buddy = store
        .proactive_events_after(Some("buddy"), 0, 10)
        .await
        .unwrap();
    assert_eq!(only_buddy.len(), 2);
    assert_eq!(only_buddy[1].record.event, failed_check);
    assert_eq!(only_buddy[1].record.event_seq, 4);
    let after_first = store
        .proactive_events_after(Some("buddy"), only_buddy[0].cursor, 10)
        .await
        .unwrap();
    assert_eq!(after_first.len(), 1);
    let head = store.durable_event_cursor().await.unwrap();
    assert_eq!(head, only_buddy[1].cursor);

    store
        .gc(&RetentionPolicy {
            instance_id: Some(buddy.canonical()),
            prune_durable_events: true,
            ..RetentionPolicy::default()
        })
        .await
        .unwrap();
    assert_eq!(store.durable_event_cursor().await.unwrap(), head);
    append(&buddy2, vec![finished("turn_proactive_c")]).await;
    let later = store.proactive_events_after(None, head, 10).await.unwrap();
    assert_eq!(later.len(), 1);
    assert_eq!(later[0].record.turn_id, "turn_proactive_c");

    append(
        &buddy2,
        vec![finished("turn_sched_sch_1_1"), finished("turn_plain_2")],
    )
    .await;
    let scheduled = store
        .proactive_events_after(None, later[0].cursor, 10)
        .await
        .unwrap();
    let turns: Vec<_> = scheduled
        .iter()
        .map(|e| e.record.turn_id.as_str())
        .collect();
    assert_eq!(turns, ["turn_sched_sch_1_1"]);
}

async fn retention_keeps_artifacts_the_live_context_points_to<B: ConformanceBackend>(
    _backend: &B,
    store: B::Store,
    _location: &B::Location,
) {
    let id = InstanceId::new("assistant", "retention");
    let fence = store
        .claim_and_hydrate(&id, "boot", 60_000, 1)
        .await
        .unwrap()
        .fence;
    let mentions = |seq: u64, artifact_id: &str| FrameEntry {
        seq,
        turn_id: format!("t{seq}"),
        kind: FrameEntryKind::UserInput {
            port_id: "chat".into(),
            payload: json!({"text": format!("read_artifact(artifact_id=\"{artifact_id}\")")}),
            attachments: Vec::new(),
        },
        metadata: EntryMetadata::default(),
    };
    store
        .append_frame_fenced(
            &id,
            fence,
            &[mentions(1, "art_compacted"), mentions(2, "art_compacted")],
            &[],
            None,
            60_000,
            2,
        )
        .await
        .unwrap();
    store
        .advance_checkpoint_fenced(
            &id,
            fence,
            2,
            "Bookmarks: `art_in_summary`",
            &CoreProfile::default(),
            &json!({}),
            3,
            3,
        )
        .await
        .unwrap();
    store
        .append_frame_fenced(
            &id,
            fence,
            &[mentions(3, "art_in_tail")],
            &[],
            None,
            60_000,
            4,
        )
        .await
        .unwrap();
    for artifact_id in [
        "art_compacted",
        "art_in_summary",
        "art_in_tail",
        "art_unused",
    ] {
        store
            .store_artifact(&turn_artifact(&id, artifact_id, "t1"))
            .await
            .unwrap();
    }

    let stats = store
        .gc(&RetentionPolicy::all_created_before(5_000))
        .await
        .unwrap();
    assert_eq!(stats.artifacts_deleted, 2);
    for (artifact_id, kept) in [
        ("art_compacted", false),
        ("art_in_summary", true),
        ("art_in_tail", true),
        ("art_unused", false),
    ] {
        assert_eq!(
            store.load_artifact(artifact_id).await.unwrap().is_some(),
            kept,
            "{artifact_id}"
        );
    }
}

fn turn_artifact(instance: &InstanceId, id: &str, turn: &str) -> ArtifactRecord {
    ArtifactRecord {
        artifact_id: id.into(),
        instance_id: instance.canonical(),
        turn_id: turn.into(),
        bookmark_key: None,
        content_type: "application/json".into(),
        byte_len: 2,
        sha256: "x".into(),
        content: "{}".into(),
        created_at_ms: 1,
        trusted: id.ends_with('1'),
    }
}

fn turn_trace(instance: &InstanceId, turn: &str) -> TraceRecord {
    TraceRecord {
        id: 0,
        instance_id: instance.canonical(),
        turn_id: turn.into(),
        root_turn_id: turn.into(),
        step_index: 0,
        event_type: super::TRACE_MODEL_CALL.into(),
        provider: None,
        model: None,
        tokens_in: 0,
        tokens_cached: 0,
        tokens_cache_write: 0,
        tokens_out: 0,
        tokens_reasoning: 0,
        cost_microdollars: 0,
        latency_ms: 0,
        payload: json!({}),
        created_at_ms: 1,
    }
}

fn turn_memory(instance: &InstanceId, id: &str, turn: &str) -> VaultEntry {
    VaultEntry {
        id: id.into(),
        namespace: format!("vault:{}", instance.canonical()),
        category: "fact".into(),
        content: "likes tea".into(),
        source_turn_id: turn.into(),
        confidence: 1.0,
        citation_count: 0,
        last_cited_at_ms: None,
        created_at_ms: 1,
    }
}

async fn turn_writes<S: BorrilStore + ?Sized>(
    store: &S,
    instance: &InstanceId,
    n: &str,
    turn: &str,
) -> [bool; 3] {
    [
        store
            .store_turn_artifact(&turn_artifact(instance, &format!("art_{n}"), turn))
            .await
            .unwrap(),
        store
            .append_turn_trace(&turn_trace(instance, turn))
            .await
            .unwrap(),
        store
            .vault_insert_for_turn(instance, &turn_memory(instance, &format!("v_{n}"), turn))
            .await
            .unwrap(),
    ]
}

async fn turn_writes_land_only_while_their_turn_exists_and_is_not_being_deleted<
    B: ConformanceBackend,
>(
    _backend: &B,
    store: B::Store,
    _location: &B::Location,
) {
    let id = InstanceId::new("boss", "kim");
    store
        .enqueue_mailbox(&id, &sample_envelope("t_live", 1), None)
        .await
        .unwrap();
    assert_eq!(
        turn_writes(&store, &id, "early", "t_live").await,
        [false; 3]
    );
    store
        .claim_and_hydrate(&id, "boot", 60_000, 1)
        .await
        .unwrap();
    assert_eq!(turn_writes(&store, &id, "live", "t_live").await, [true; 3]);
    assert_eq!(
        turn_writes(&store, &id, "stray", "t_other").await,
        [false; 3]
    );

    assert!(
        store
            .begin_deletion(&id, "boot", 60_000, 2, false)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(
        store
            .pending_deletions("boot", 3, false)
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        store
            .pending_deletions("boot", 60_003, false)
            .await
            .unwrap(),
        vec![id.clone()]
    );
    assert_eq!(
        turn_writes(&store, &id, "marked", "t_live").await,
        [false; 3]
    );
    assert!(matches!(
        store.claim_and_hydrate(&id, "boot", 60_000, 3).await,
        Err(StoreError::AlreadyLeased { .. })
    ));
    assert!(
        store
            .create_subagent(&subagent_record("sub_late", &id), &SubagentSeed::default())
            .await
            .is_err()
    );

    store.delete_instance(&id, "boot", 4).await.unwrap();
    assert!(
        store
            .pending_deletions("boot", 60_003, false)
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(turn_writes(&store, &id, "late", "t_live").await, [false; 3]);
    assert_nothing_stored(&store, &[id]).await;
}

async fn deletion_waits_out_a_live_foreign_lease_and_takes_over_an_expired_one<
    B: ConformanceBackend,
>(
    _backend: &B,
    store: B::Store,
    _location: &B::Location,
) {
    let id = InstanceId::new("boss", "lee");
    store
        .claim_and_hydrate(&id, "crashed-boot", 1_000, 10)
        .await
        .unwrap();
    assert!(matches!(
        store.begin_deletion(&id, "boot", 60_000, 500, false).await,
        Err(StoreError::AlreadyLeased { .. })
    ));
    assert!(
        store
            .pending_deletions("boot", 500, false)
            .await
            .unwrap()
            .is_empty()
    );
    store
        .begin_deletion(&id, "boot", 60_000, 2_000, false)
        .await
        .unwrap();
    assert!(matches!(
        store
            .begin_deletion(&id, "next-boot", 60_000, 2_001, false)
            .await,
        Err(StoreError::AlreadyLeased { .. })
    ));
    assert!(matches!(
        store.delete_instance(&id, "next-boot", 2_001).await,
        Err(StoreError::AlreadyLeased { .. })
    ));
    assert_eq!(
        store
            .pending_deletions("next-boot", 62_001, false)
            .await
            .unwrap(),
        vec![id.clone()]
    );
    store
        .begin_deletion(&id, "next-boot", 60_000, 62_001, false)
        .await
        .unwrap();
    assert!(
        store
            .pending_deletions("next-boot", 62_002, false)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(
        store
            .delete_instance(&id, "next-boot", 62_002)
            .await
            .unwrap()
            .existed
    );
}

async fn an_exclusive_owner_takes_over_leases_of_dead_boots_at_once<B: ConformanceBackend>(
    _backend: &B,
    store: B::Store,
    _location: &B::Location,
) {
    let id = InstanceId::new("boss", "lou");
    let kid = InstanceId::new("helper", "sub_kid");
    store
        .claim_and_hydrate(&id, "crashed-boot", 60_000, 10)
        .await
        .unwrap();
    store
        .create_subagent(&subagent_record("sub_kid", &id), &SubagentSeed::default())
        .await
        .unwrap();
    store
        .claim_and_hydrate(&kid, "crashed-boot", 60_000, 10)
        .await
        .unwrap();
    assert_eq!(
        store
            .begin_deletion(&id, "boot", 60_000, 20, true)
            .await
            .unwrap(),
        vec![kid.clone()]
    );
    assert!(
        store
            .pending_deletions("boot", 30, true)
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        store
            .pending_deletions("next-boot", 30, true)
            .await
            .unwrap(),
        vec![id.clone()]
    );
    assert!(
        store
            .pending_deletions("next-boot", 30, false)
            .await
            .unwrap()
            .is_empty()
    );
    let deleted = store.delete_instance(&id, "boot", 40).await.unwrap();
    assert_eq!(deleted.subagents, vec![kid.canonical()]);
}

async fn orphaned_leases_are_released_a_page_at_a_time<B: ConformanceBackend>(
    _backend: &B,
    store: B::Store,
    _location: &B::Location,
) {
    let ids: Vec<_> = (0..5)
        .map(|n| InstanceId::new("boss", format!("user-{n}")))
        .collect();
    for id in &ids {
        store
            .enqueue_mailbox(id, &sample_envelope(&id.key, 1), None)
            .await
            .unwrap();
        let lease = store
            .claim_and_hydrate(id, "dead-boot", 1_000, 10)
            .await
            .unwrap();
        store
            .pop_mailbox_fenced(id, lease.fence)
            .await
            .unwrap()
            .unwrap();
    }
    let live = InstanceId::new("boss", "live");
    store
        .claim_and_hydrate(&live, "other-boot", 60_000, 10)
        .await
        .unwrap();

    let mut released = Vec::new();
    for expected in [2, 2, 1, 0] {
        let page = store
            .reap_orphaned_leases("boot", 2_000, false, 2)
            .await
            .unwrap();
        assert_eq!(page.len(), expected, "after {released:?}");
        released.extend(page);
    }
    released.sort();
    let mut wanted: Vec<_> = ids.iter().map(InstanceId::canonical).collect();
    wanted.sort();
    assert_eq!(released, wanted);

    let mut queued = Vec::new();
    loop {
        let page = store
            .list_recovery_queue_page(2, queued.last())
            .await
            .unwrap();
        let last = page.len() < 2;
        queued.extend(page);
        if last {
            break;
        }
    }
    assert_eq!(queued, ids);
}

async fn the_event_log_keeps_its_identity_until_replaced_or_renewed<B: ConformanceBackend>(
    backend: &B,
    store: B::Store,
    location: &B::Location,
) {
    let id = store.event_log_id().await.unwrap();
    assert!(!id.is_empty());
    let store = restart(backend, store, location).await;
    assert_eq!(store.event_log_id().await.unwrap(), id);
    let renewed = store.renew_event_log_id().await.unwrap();
    assert_ne!(renewed, id);
    assert_eq!(store.event_log_id().await.unwrap(), renewed);
    let store = restart(backend, store, location).await;
    assert_eq!(store.event_log_id().await.unwrap(), renewed);
    let (other, _other_location) = backend.create().await;
    assert_ne!(other.event_log_id().await.unwrap(), renewed);
}

fn text_entry(seq: u64, turn_id: &str, text: &str) -> FrameEntry {
    FrameEntry {
        seq,
        turn_id: turn_id.into(),
        kind: FrameEntryKind::UserInput {
            port_id: "chat".into(),
            payload: json!({ "text": text }),
            attachments: Vec::new(),
        },
        metadata: EntryMetadata::default(),
    }
}

fn head_move(seq: u64, op_id: &str, kind: FrameEntryKind) -> (FrameEntry, HostEvent) {
    let (from_seq, to_seq, undone) = match &kind {
        FrameEntryKind::Rewind { from_seq, to_seq } => (*from_seq, *to_seq, true),
        _ => (0, 0, false),
    };
    let report = HeadMoveReport {
        op_id: op_id.into(),
        marker_seq: seq,
        from_seq,
        to_seq,
        turn_ids: Vec::new(),
        side_effects: Vec::new(),
    };
    let entry = FrameEntry {
        seq,
        turn_id: op_id.into(),
        kind,
        metadata: EntryMetadata::default(),
    };
    let event = if undone {
        HostEvent::TurnsUndone(report)
    } else {
        HostEvent::TurnsRedone(report)
    };
    (entry, event)
}

async fn head_moves_are_atomic_fenced_hidden_and_survive_a_restart<B: ConformanceBackend>(
    backend: &B,
    store: B::Store,
    location: &B::Location,
) {
    let id = InstanceId::new("assistant", "head-move");
    let namespace = format!("vault:{}", id.canonical());
    let claim = store
        .claim_and_hydrate(&id, "boot-a", 30_000, 1_000)
        .await
        .unwrap();
    let fence = claim.fence;
    store
        .append_frame_fenced(
            &id,
            fence,
            &[text_entry(1, "t1", "kept"), text_entry(2, "t2", "undone")],
            &[],
            None,
            30_000,
            1_001,
        )
        .await
        .unwrap();
    for (memory, turn) in [("kept-memory", "t1"), ("undone-memory", "t2")] {
        store
            .vault_insert(&turn_memory(&id, memory, turn))
            .await
            .unwrap();
    }
    store
        .enqueue_mailbox(&id, &sample_envelope("queued", 1_002), None)
        .await
        .unwrap();
    assert_eq!(store.pending_mailbox_count(&id).await.unwrap(), 1);

    let rewind = FrameEntryKind::Rewind {
        from_seq: 2,
        to_seq: 2,
    };
    let (marker, event) = head_move(3, "edit-turn", rewind);
    let edit = sample_envelope("edit-turn", 1_003);
    let apply = |fence: u64, now_ms: u64| {
        let (store, id, marker, event, edit) = (&store, &id, &marker, &event, &edit);
        async move {
            store
                .apply_head_move_fenced(
                    id,
                    fence,
                    std::slice::from_ref(marker),
                    event,
                    Some(900),
                    Some(edit),
                    30_000,
                    now_ms,
                )
                .await
        }
    };
    assert!(matches!(
        apply(fence, 1_003).await,
        Err(StoreError::MailboxBusy { pending: 1, .. })
    ));
    assert_eq!(store.list_frame_entries(&id, 0, 10).await.unwrap().len(), 2);
    assert_eq!(store.pending_mailbox_count(&id).await.unwrap(), 1);
    assert!(store.events_since(&id, 0, 10).await.unwrap().is_empty());
    let queued = store.pop_mailbox_fenced(&id, fence).await.unwrap().unwrap();
    store
        .set_mailbox_status_fenced(&id, fence, queued.row_id, "done")
        .await
        .unwrap();
    assert!(matches!(
        apply(fence + 1, 1_004).await,
        Err(StoreError::FenceLost { .. })
    ));
    assert_eq!(store.list_frame_entries(&id, 0, 10).await.unwrap().len(), 2);
    assert_eq!(store.pending_mailbox_count(&id).await.unwrap(), 0);

    apply(fence, 1_005).await.unwrap();
    assert_eq!(
        store.list_frame_entries(&id, 0, 10).await.unwrap(),
        vec![text_entry(1, "t1", "kept")]
    );
    assert_eq!(store.pending_mailbox_count(&id).await.unwrap(), 1);
    let events = store.events_since(&id, 0, 10).await.unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].event, event);
    assert_eq!(events[0].turn_id, "edit-turn");
    let recalled = store.vault_recall(&namespace, "tea", 5).await.unwrap();
    assert_eq!(
        recalled.iter().map(|v| v.id.as_str()).collect::<Vec<_>>(),
        vec!["kept-memory"]
    );
    assert!(
        !store
            .vault_insert_for_turn(&id, &turn_memory(&id, "late-memory", "t2"))
            .await
            .unwrap()
    );
    let export = store.export_instance(&id, 1_006).await.unwrap().unwrap();
    assert_eq!(export.hidden_history_seqs, vec![2, 3]);
    assert_eq!(export.history.len(), 3);

    let store = restart(backend, store, location).await;
    let rehydrated = store
        .claim_and_hydrate(&id, "boot-b", 30_000, 40_000)
        .await
        .unwrap();
    assert_eq!(rehydrated.last_message_at_ms, Some(900));
    assert_eq!(rehydrated.frame_entries.len(), 3);
    let log = FrameLog::from_persisted(rehydrated.frame_entries.clone());
    assert_eq!(log.entries(), &[text_entry(1, "t1", "kept")][..]);
    assert_eq!(log.redo_top().map(|r| r.rewind_seq), Some(3));
    assert_eq!(
        store
            .pop_mailbox_fenced(&id, rehydrated.fence)
            .await
            .unwrap()
            .unwrap()
            .envelope,
        edit
    );

    let (redo, redo_event) = head_move(4, "redo-op", FrameEntryKind::Redo { rewind_seq: 3 });
    assert!(matches!(
        store
            .apply_head_move_fenced(
                &id,
                rehydrated.fence,
                std::slice::from_ref(&redo),
                &redo_event,
                None,
                None,
                30_000,
                40_001,
            )
            .await,
        Err(StoreError::MailboxBusy { .. })
    ));
    assert!(matches!(
        store
            .apply_head_move_fenced(
                &id,
                fence,
                std::slice::from_ref(&redo),
                &redo_event,
                None,
                None,
                30_000,
                40_001,
            )
            .await,
        Err(StoreError::FenceLost { .. })
    ));
}

async fn notebook_documents_persist_list_pin_and_erase_with_instance<B: ConformanceBackend>(
    backend: &B,
    store: B::Store,
    location: &B::Location,
) {
    let a = InstanceId::new("assistant", "ada");
    let b = InstanceId::new("assistant", "bob");
    let doc_a1 = NotebookDoc {
        instance_id: a.canonical(),
        path: "heartbeat.md".into(),
        content: "# Heartbeat\n- check inbox\n".into(),
        byte_len: 26,
        rev: "11111111".into(),
        pinned: true,
        last_writer: NotebookWriter::User,
        created_at_ms: 100,
        updated_at_ms: 100,
    };
    let doc_a2 = NotebookDoc {
        instance_id: a.canonical(),
        path: "notes/plan.md".into(),
        content: "step 1\n".into(),
        byte_len: 7,
        rev: "22222222".into(),
        pinned: false,
        last_writer: NotebookWriter::Model,
        created_at_ms: 110,
        updated_at_ms: 110,
    };
    let doc_a3 = NotebookDoc {
        instance_id: a.canonical(),
        path: "notes_extra/other.md".into(),
        content: "other\n".into(),
        byte_len: 6,
        rev: "33333333".into(),
        pinned: false,
        last_writer: NotebookWriter::Model,
        created_at_ms: 120,
        updated_at_ms: 120,
    };
    let doc_b = NotebookDoc {
        instance_id: b.canonical(),
        path: "heartbeat.md".into(),
        content: "bob\n".into(),
        byte_len: 4,
        rev: "44444444".into(),
        pinned: true,
        last_writer: NotebookWriter::User,
        created_at_ms: 130,
        updated_at_ms: 130,
    };

    for id in [&a, &b] {
        store.claim_and_hydrate(id, "boot-a", 10, 1).await.unwrap();
    }
    for doc in [&doc_a1, &doc_a2, &doc_a3, &doc_b] {
        store.notebook_put(doc).await.unwrap();
    }

    let updated = NotebookDoc {
        content: "# Heartbeat\n- check calendar\n".into(),
        byte_len: 29,
        rev: "55555555".into(),
        last_writer: NotebookWriter::Model,
        created_at_ms: 999,
        updated_at_ms: 200,
        ..doc_a1.clone()
    };
    store.notebook_put(&updated).await.unwrap();

    let store = restart(backend, store, location).await;
    let got = store
        .notebook_get(&a, "heartbeat.md")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(got.content, "# Heartbeat\n- check calendar\n");
    assert_eq!(got.created_at_ms, 100);
    assert_eq!(got.updated_at_ms, 200);
    assert_eq!(got.last_writer, NotebookWriter::Model);
    assert!(got.pinned);

    let under_notes: Vec<String> = store
        .notebook_list(&a, Some("notes"))
        .await
        .unwrap()
        .into_iter()
        .map(|e| e.path)
        .collect();
    assert_eq!(under_notes, vec!["notes/plan.md"]);

    let pinned: Vec<String> = store
        .notebook_pinned(&a)
        .await
        .unwrap()
        .into_iter()
        .map(|d| d.path)
        .collect();
    assert_eq!(pinned, vec!["heartbeat.md"]);

    let usage = store.notebook_usage(&a).await.unwrap();
    assert_eq!(usage.file_count, 3);
    assert_eq!(usage.total_bytes, 29 + 7 + 6);

    assert!(
        store
            .notebook_delete(&a, "notes_extra/other.md")
            .await
            .unwrap()
    );
    assert!(
        !store
            .notebook_delete(&a, "notes_extra/other.md")
            .await
            .unwrap()
    );

    let cas_dup = NotebookDoc {
        instance_id: a.canonical(),
        path: "heartbeat.md".into(),
        content: "conflict".into(),
        byte_len: 8,
        rev: "99999999".into(),
        pinned: false,
        last_writer: NotebookWriter::User,
        created_at_ms: 235,
        updated_at_ms: 235,
    };
    assert!(!store.notebook_put_if_rev(&cas_dup, Some("")).await.unwrap());
    let cas_new = NotebookDoc {
        path: "cas_only.md".into(),
        ..cas_dup
    };
    assert!(store.notebook_put_if_rev(&cas_new, Some("")).await.unwrap());
    assert!(
        !store
            .notebook_put_if_rev(&cas_new, Some("00000000"))
            .await
            .unwrap()
    );
    let cas_updated = NotebookDoc {
        content: "updated".into(),
        byte_len: 7,
        rev: "aaaaaaaa".into(),
        updated_at_ms: 236,
        ..cas_new
    };
    assert!(
        store
            .notebook_put_if_rev(&cas_updated, Some("99999999"))
            .await
            .unwrap()
    );
    assert_eq!(
        store
            .notebook_get(&a, "cas_only.md")
            .await
            .unwrap()
            .unwrap()
            .rev,
        "aaaaaaaa"
    );
    for (rev, removed) in [("99999999", false), ("aaaaaaaa", true), ("aaaaaaaa", false)] {
        assert_eq!(
            store
                .notebook_delete_if_rev(&a, "cas_only.md", rev)
                .await
                .unwrap(),
            removed
        );
    }

    let hydrated = store
        .claim_and_hydrate(&a, "boot-a", 60_000, 240)
        .await
        .unwrap();
    let forked = InstanceId::new("assistant", "ada-fork");
    store.fork_instance(&a, &forked, true, 250).await.unwrap();
    let forked_hb = store
        .notebook_get(&forked, "heartbeat.md")
        .await
        .unwrap()
        .expect("fork must copy notebook_files");
    assert_eq!(forked_hb.content, "# Heartbeat\n- check calendar\n");
    assert!(forked_hb.pinned);
    assert_eq!(forked_hb.last_writer, NotebookWriter::Model);
    assert_eq!(store.notebook_list(&forked, None).await.unwrap().len(), 2);

    let file_sent = HostEvent::FileSent {
        turn_id: "t-send".into(),
        call_id: "c-send".into(),
        artifact_id: "art-1".into(),
        path: "%/heartbeat.md".into(),
        filename: "heartbeat.md".into(),
        media_type: "text/markdown; charset=utf-8".into(),
        encoding: "utf-8".into(),
        byte_len: 10,
        sha256: "deadbeef".into(),
        caption: Some("cap".into()),
    };
    assert!(matches!(
        store
            .append_durable_event_fenced(&a, hydrated.fence + 99, &file_sent, 261)
            .await,
        Err(StoreError::FenceLost { .. })
    ));
    let seq = store
        .append_durable_event_fenced(&a, hydrated.fence, &file_sent, 262)
        .await
        .unwrap();
    let replayed = store
        .events_since(&a, seq.saturating_sub(1), 10)
        .await
        .unwrap();
    assert!(
        replayed
            .iter()
            .any(|r| r.event_seq == seq && r.event == file_sent),
        "{replayed:?}"
    );

    let deletion = store.delete_instance(&a, "boot-a", 300).await.unwrap();
    assert!(deletion.existed);
    assert!(store.notebook_list(&a, None).await.unwrap().is_empty());
    assert_eq!(store.notebook_usage(&a).await.unwrap().file_count, 0);
    assert!(
        store
            .notebook_get(&forked, "heartbeat.md")
            .await
            .unwrap()
            .is_some(),
        "deleting source must leave forked notebook intact"
    );
    assert!(
        store
            .notebook_get(&b, "heartbeat.md")
            .await
            .unwrap()
            .is_some()
    );
}
