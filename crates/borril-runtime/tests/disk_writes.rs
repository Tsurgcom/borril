use borril_kernel::InstanceId;
use borril_providers::ScriptedProvider;
use borril_runtime::{AgentDef, BorrilRuntime, TurnInput};
use rusqlite::Connection;
use serde_json::json;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

const PAGE_FRAME_BYTES: u64 = 4096 + 24;

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "borril-disk-writes-{name}-{}",
        uuid::Uuid::new_v4().simple()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn data_version(conn: &Connection) -> i64 {
    conn.query_row("PRAGMA data_version", [], |r| r.get(0))
        .unwrap()
}

fn wal_len(db: &Path) -> u64 {
    std::fs::metadata(format!("{}-wal", db.display()))
        .map(|m| m.len())
        .unwrap_or(0)
}

fn pin_wal(db: &Path) -> Connection {
    let conn = Connection::open(db).unwrap();
    conn.execute_batch("BEGIN; SELECT count(*) FROM instances;")
        .unwrap();
    conn
}

async fn wait_until_hibernated(rt: &BorrilRuntime) {
    let started = Instant::now();
    while rt.resident_count().await > 0 {
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "instances never hibernated"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hibernated_instances_write_nothing_while_every_sweeper_runs() {
    let dir = scratch("idle");
    let db = dir.join("borril.sqlite3");
    let provider = Arc::new(ScriptedProvider::new(
        "scripted",
        vec![
            ScriptedProvider::text("one"),
            ScriptedProvider::text("two"),
            ScriptedProvider::text("three"),
        ],
    ));
    let rt = BorrilRuntime::builder()
        .sqlite_file(&db)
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
    for key in ["a", "b", "c"] {
        rt.session("assistant", key).run("hello").await.unwrap();
    }
    rt.session("assistant", "a")
        .schedule_every(Duration::from_secs(86_400), "daily")
        .await
        .unwrap();
    wait_until_hibernated(&rt).await;
    tokio::time::sleep(Duration::from_millis(300)).await;

    let observer = Connection::open(&db).unwrap();
    let before = data_version(&observer);
    tokio::time::sleep(Duration::from_millis(1_500)).await;
    assert_eq!(
        data_version(&observer),
        before,
        "an idle fleet committed while nothing was due"
    );
    assert!(
        rt.inspect(&InstanceId::new("assistant", "a"))
            .await
            .unwrap()
            .is_some()
    );
    rt.shutdown().await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn turn_writes_stay_flat_as_history_grows_and_resident_idle_only_renews_its_lease() {
    let dir = scratch("turns");
    let db = dir.join("borril.sqlite3");
    let turns = 24;
    let provider = Arc::new(ScriptedProvider::new(
        "scripted",
        (0..turns)
            .map(|i| ScriptedProvider::text(format!("reply {i}")))
            .collect(),
    ));
    let lease = Duration::from_secs(3);
    let rt = BorrilRuntime::builder()
        .sqlite_file(&db)
        .provider(provider)
        .lease_duration(lease)
        .agent(
            AgentDef::new("assistant")
                .model("scripted/model")
                .idle_evict(Duration::from_secs(3_600)),
        )
        .build()
        .await
        .unwrap();
    let session = rt.session("assistant", "long");
    let baseline = json!({ "notes": "n".repeat(100_000) });
    session
        .run(TurnInput::text("first").with_host_truth(baseline))
        .await
        .unwrap();

    let _pin = pin_wal(&db);
    let mut per_turn = Vec::new();
    for i in 1..turns {
        let before = wal_len(&db);
        session.run(format!("message {i}")).await.unwrap();
        per_turn.push(wal_len(&db) - before);
    }
    let pages: Vec<u64> = per_turn.iter().map(|b| b / PAGE_FRAME_BYTES).collect();
    let mean = |slice: &[u64]| slice.iter().sum::<u64>() as f64 / slice.len() as f64;
    assert!(
        mean(&pages[pages.len() - 6..]) <= mean(&pages[..6]) + 3.0,
        "pages per turn grew with history: {pages:?}"
    );
    assert!(
        pages.iter().all(|p| *p <= 36),
        "a text turn wrote more than 36 pages, so a commit rewrites the 100 KB baseline: {pages:?}"
    );

    let before = wal_len(&db);
    let idle = Duration::from_millis(3_500);
    tokio::time::sleep(idle).await;
    let idle_pages = (wal_len(&db) - before) / PAGE_FRAME_BYTES;
    let renewals = idle.as_millis() / (lease.as_millis() / 3) + 1;
    assert!(
        idle_pages <= renewals as u64 * 3,
        "a resident idle instance wrote {idle_pages} pages in {idle:?}"
    );
    rt.shutdown().await;
    let _ = std::fs::remove_dir_all(&dir);
}
