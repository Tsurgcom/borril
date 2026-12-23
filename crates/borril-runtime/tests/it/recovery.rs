use borril_kernel::{
    EntryMetadata, Envelope, FailureCode, FrameEntry, FrameEntryKind, HostEvent, InstanceId,
    PendingToolCall, SenderRef, StopReason, TokenUsage, TurnOutcome,
};
use borril_providers::{ProviderEvent, ScriptedProvider};
use borril_runtime::{AgentDef, BorrilRuntime, BorrilStore, SqliteStore};
use serde_json::json;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

fn envelope(turn_id: &str, now_ms: u64) -> Envelope {
    Envelope {
        turn_id: turn_id.into(),
        port_id: "ask".into(),
        sender: SenderRef::Host,
        payload: json!({"text": "resume test"}),
        attachments: Vec::new(),
        host_truth: None,
        timestamp_ms: now_ms,
        preamble: Vec::new(),
        provenance: Default::default(),
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
}

async fn wait_for_terminal(runtime: &BorrilRuntime, id: &InstanceId) -> HostEvent {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            for record in runtime.events_since(id, 0, 20).await.unwrap() {
                if matches!(record.event, HostEvent::TurnFinished { .. }) {
                    return record.event;
                }
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("a terminal event should be observable in the durable outbox")
}

#[tokio::test]
async fn expired_work_recovers_with_late_template_beyond_first_queue_page() {
    let store = Arc::new(SqliteStore::open_in_memory().unwrap());
    let now = now_ms();
    for number in 0..257 {
        let id = InstanceId::new("a-missing", format!("{number:03}"));
        store
            .enqueue_mailbox(&id, &envelope("missing-template", now), None)
            .await
            .unwrap();
    }
    let future = InstanceId::new("z-restored", "future-lease");
    let queued = InstanceId::new("z-restored", "queued");
    store
        .enqueue_mailbox(&future, &envelope("future-turn", now), None)
        .await
        .unwrap();
    store
        .enqueue_mailbox(&queued, &envelope("queued-turn", now), None)
        .await
        .unwrap();
    let lease = store
        .claim_and_hydrate(&future, "previous-boot", 60_000, now)
        .await
        .unwrap();
    store
        .pop_mailbox_fenced(&future, lease.fence)
        .await
        .unwrap()
        .unwrap();

    let model_turn = vec![
        ProviderEvent::TextDelta("recovered".into()),
        ProviderEvent::Completed {
            stop_reason: StopReason::EndTurn,
            usage: TokenUsage::default(),
        },
    ];
    let runtime = BorrilRuntime::builder()
        .store(store.clone())
        .provider(Arc::new(ScriptedProvider::new(
            "scripted",
            vec![model_turn; 2],
        )))
        .build()
        .await
        .unwrap();
    let template = AgentDef::work("z-restored")
        .model("scripted/demo")
        .into_template_spec(&HashMap::new(), None)
        .unwrap();
    runtime.register_template(template).await.unwrap();
    assert!(matches!(
        wait_for_terminal(&runtime, &queued).await,
        HostEvent::TurnFinished {
            outcome: TurnOutcome::Completed { .. },
            ..
        }
    ));
    let existing = runtime.inspect(&future).await.unwrap().unwrap();
    assert_eq!(existing.mailbox_claimed, 1);
    assert!(
        runtime
            .events_since(&future, 0, 20)
            .await
            .unwrap()
            .is_empty()
    );
    store
        .renew_lease_fenced(&future, lease.fence, now - 1, now)
        .await
        .unwrap();
    assert!(matches!(
        wait_for_terminal(&runtime, &future).await,
        HostEvent::TurnFinished {
            outcome: TurnOutcome::Completed { .. },
            ..
        }
    ));
    runtime.shutdown().await;
}

#[tokio::test]
async fn recovery_required_is_durable_and_the_protected_turn_is_not_replayed() {
    let store = Arc::new(SqliteStore::open_in_memory().unwrap());
    let id = InstanceId::new("agent", "external-effect");
    let now = now_ms();
    let turn_id = "ambiguous-tool";
    store
        .enqueue_mailbox(&id, &envelope(turn_id, now), Some("request"))
        .await
        .unwrap();
    let lease = store
        .claim_and_hydrate(&id, "previous-boot", 60_000, now)
        .await
        .unwrap();
    store
        .pop_mailbox_fenced(&id, lease.fence)
        .await
        .unwrap()
        .unwrap();
    store
        .append_frame_fenced(
            &id,
            lease.fence,
            &[FrameEntry {
                seq: 1,
                turn_id: turn_id.into(),
                kind: FrameEntryKind::AssistantToolCalls {
                    text: None,
                    calls: vec![PendingToolCall::new("call-1", "send_email", json!({}))],
                    reasoning_blocks: Vec::new(),
                },
                metadata: EntryMetadata::default(),
            }],
            &[],
            None,
            60_000,
            now,
        )
        .await
        .unwrap();
    let runtime = BorrilRuntime::builder()
        .store(store.clone())
        .build()
        .await
        .unwrap();
    store
        .renew_lease_fenced(&id, lease.fence, now - 1, now)
        .await
        .unwrap();
    assert!(
        matches!(wait_for_terminal(&runtime, &id).await, HostEvent::TurnFinished {
        turn_id: ended, outcome: TurnOutcome::Failed { code: FailureCode::RecoveryRequired, .. },
    } if ended == turn_id)
    );
    assert_eq!(runtime.reap_and_wake().await.unwrap(), (Vec::new(), 0));
    assert_eq!(runtime.events_since(&id, 0, 20).await.unwrap().len(), 1);
    let state = runtime.inspect(&id).await.unwrap().unwrap();
    assert_eq!(
        (
            state.mailbox_queued,
            state.mailbox_claimed,
            state.mailbox_dead_letter
        ),
        (0, 0, 1)
    );
    runtime.shutdown().await;
}
