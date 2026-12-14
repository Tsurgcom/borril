#![cfg(feature = "postgres")]

mod pg_support;

use borril_kernel::{
    CoreProfile, EntryMetadata, FrameEntry, FrameEntryKind, InstanceId, TokenUsage, TurnOutcome,
};
use borril_runtime::store::postgres::wal_position;
use borril_runtime::{BorrilStore, PostgresStore};
use pg_support::PgSchema;
use serde_json::{Value, json};

const LEASE_MS: u64 = 3_600_000;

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
    let count = turns.clone().count() as u64;
    let start = wal_position(url).await.unwrap();
    for n in turns {
        run_turn(store, fence, n, baseline).await;
    }
    (wal_position(url).await.unwrap() - start) / count
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn per_turn_writes_stay_flat_as_history_grows_and_skip_unchanged_baselines() {
    let Some(url) = pg_support::url() else {
        return;
    };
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
