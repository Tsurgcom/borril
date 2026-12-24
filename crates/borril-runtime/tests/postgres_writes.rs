#![cfg(feature = "postgres")]

#[path = "it/pg_support.rs"]
mod pg_support;

use borril_kernel::{
    CoreProfile, EntryMetadata, FrameEntry, FrameEntryKind, InstanceId, TokenUsage, TurnOutcome,
};
use borril_providers::ScriptedProvider;
use borril_runtime::store::postgres::{row_versions, wal_position};
use borril_runtime::{AgentDef, BorrilRuntime, BorrilStore, PostgresStore};
use pg_support::PgSchema;
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::{Duration, Instant};

const LEASE_MS: u64 = 3_600_000;

static MEASURING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

async fn run_turn(store: &PostgresStore, fence: u64, n: u64, baseline: &Value) {
    let id = InstanceId::new("assistant", "writes");
    let turn_id = format!("t{n}");
    let now = 2_000 + n;
    let entry = FrameEntry {
        seq: n,
        turn_id: turn_id.clone(),
        kind: FrameEntryKind::UserInput {
            port_id: "chat".into(),
            payload: json!(format!("message {n}")),
            attachments: Vec::new(),
        },
        metadata: EntryMetadata::default(),
    };
    store
        .append_frame_fenced(&id, fence, &[entry], &[], Some(baseline), LEASE_MS, now)
        .await
        .unwrap();
    let profile = CoreProfile::default();
    store
        .commit_turn_fenced(
            &id,
            fence,
            &turn_id,
            &TurnOutcome::Completed {
                output: json!({"text": "ok"}),
                usage: TokenUsage::default(),
            },
            &borril_kernel::TurnCost::default(),
            &profile,
            Some(&profile),
            LEASE_MS,
            now,
        )
        .await
        .unwrap();
}

async fn wal_per_turn(
    url: &str,
    store: &PostgresStore,
    fence: u64,
    turns: std::ops::RangeInclusive<u64>,
    baseline: &Value,
) -> u64 {
    let mut least = u64::MAX;
    for n in turns {
        let start = wal_position(url).await.unwrap();
        run_turn(store, fence, n, baseline).await;
        least = least.min(wal_position(url).await.unwrap() - start);
    }
    least
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hibernated_instances_write_nothing_while_every_sweeper_runs() {
    let Some(url) = pg_support::url() else {
        return;
    };
    let _measuring = MEASURING.lock().await;
    let schema = PgSchema::new(&url);
    let store: Arc<dyn BorrilStore> = Arc::new(schema.open().await);
    let provider = Arc::new(ScriptedProvider::new(
        "scripted",
        vec![ScriptedProvider::text("one"), ScriptedProvider::text("two")],
    ));
    let rt = BorrilRuntime::builder()
        .store(store)
        .provider(provider)
        .idle_compaction_sweep_interval(Duration::from_millis(50))
        .schedule_sweep_interval(Duration::from_millis(50))
        .agent(
            AgentDef::new("assistant")
                .model("scripted/model")
                .idle_evict(Duration::from_millis(100)),
        )
        .build()
        .await
        .unwrap();
    for key in ["a", "b"] {
        rt.session("assistant", key).run("hello").await.unwrap();
    }
    rt.session("assistant", "a")
        .schedule_every(Duration::from_secs(86_400), "daily")
        .await
        .unwrap();
    let started = Instant::now();
    while rt.resident_count().await > 0 {
        assert!(started.elapsed() < Duration::from_secs(10));
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    tokio::time::sleep(Duration::from_millis(300)).await;

    let before = row_versions(&url, &schema.schema).await.unwrap();
    tokio::time::sleep(Duration::from_millis(1_500)).await;
    assert_eq!(
        row_versions(&url, &schema.schema).await.unwrap(),
        before,
        "an idle fleet wrote rows while nothing was due"
    );
    rt.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn per_turn_writes_stay_flat_as_history_grows_and_skip_unchanged_baselines() {
    let Some(url) = pg_support::url() else {
        return;
    };
    let _measuring = MEASURING.lock().await;
    let schema = PgSchema::new(&url);
    let store = schema.open().await;
    let id = InstanceId::new("assistant", "writes");
    let fence = store
        .claim_and_hydrate(&id, "boot", LEASE_MS, 1_000)
        .await
        .unwrap()
        .fence;
    let baseline_text: String = (0..6_000)
        .map(|_| uuid::Uuid::new_v4().simple().to_string())
        .collect();
    let baseline = json!({ "facts": baseline_text });
    run_turn(&store, fence, 1, &baseline).await;
    let early = wal_per_turn(&url, &store, fence, 2..=21, &baseline).await;
    for n in 22..=300 {
        run_turn(&store, fence, n, &baseline).await;
    }
    let late = wal_per_turn(&url, &store, fence, 301..=320, &baseline).await;
    assert!(
        late <= early * 2 + 4_096,
        "per-turn WAL grew with history: {early} B early, {late} B late"
    );
    assert!(
        late < baseline_text.len() as u64 / 4,
        "an unchanged {} B baseline is rewritten every turn: {late} B per turn",
        baseline_text.len()
    );
}
