use borril_kernel::{
    EntryMetadata, FrameEntry, FrameEntryKind, InstanceId, SteerMessage, StopReason, TokenUsage,
};
use borril_providers::{ProviderEvent, ScriptedProvider};
use borril_runtime::{BorrilRuntime, BorrilStore, OutputHygiene, SqliteStore};
use borrild::wire::{WireFrame, read_frame, write_frame};
use serde_json::{Value, json};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use tokio::net::UnixStream;
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

struct Client {
    reader: OwnedReadHalf,
    writer: OwnedWriteHalf,
    next_id: u64,
}

impl Client {
    async fn connect(sock: &Path, role: &str) -> Self {
        let (reader, writer) = UnixStream::connect(sock).await.unwrap().into_split();
        let mut client = Self {
            reader,
            writer,
            next_id: 0,
        };
        client
            .call(
                "host.hello",
                json!({ "protocol_version": "0.15", "host_id": format!("erasure-{role}"), "role": role }),
            )
            .await
            .unwrap();
        client
    }

    async fn call(
        &mut self,
        method: &str,
        params: Value,
    ) -> Result<Value, borrild::wire::RpcError> {
        self.next_id += 1;
        let id = json!(self.next_id);
        write_frame(
            &mut self.writer,
            WireFrame::request(id.clone(), method, params),
        )
        .await
        .expect("write_frame");
        loop {
            match read_frame(&mut self.reader).await.expect("read_frame") {
                WireFrame::Response { id: rid, result } if rid == id => return result,
                WireFrame::Notification { .. } => {}
                other => panic!("unexpected frame while waiting for {method}: {other:?}"),
            }
        }
    }

    async fn run(&mut self, instance_id: &str, message: &str) {
        self.call(
            "instance.dispatch",
            json!({
                "instance_id": instance_id,
                "port_id": "chat",
                "payload": { "message": message },
                "subscribe_deltas": false
            }),
        )
        .await
        .unwrap();
        for _ in 0..200 {
            let events = self
                .call(
                    "instance.events_since",
                    json!({ "instance_id": instance_id, "after_seq": 0 }),
                )
                .await
                .unwrap();
            if events["events"]
                .as_array()
                .unwrap()
                .iter()
                .any(|e| e["event"].get("TurnFinished").is_some())
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("turn on {instance_id} did not finish");
    }

    async fn recall(&mut self, instance_id: &str, query: &str) -> usize {
        let res = self
            .call(
                "vault.recall",
                json!({ "instance_id": instance_id, "query": query }),
            )
            .await
            .unwrap();
        res["entries"].as_array().unwrap().len()
    }
}

fn text(text: &str) -> Vec<ProviderEvent> {
    vec![
        ProviderEvent::TextDelta(text.into()),
        ProviderEvent::Completed {
            stop_reason: StopReason::EndTurn,
            usage: TokenUsage::default(),
        },
    ]
}

fn vault_entry(instance_id: &str, content: &str) -> Value {
    json!({
        "id": format!("v_{}", Uuid::new_v4().simple()),
        "namespace": format!("vault:{instance_id}"),
        "category": "fact",
        "content": content,
        "source_turn_id": "t1",
        "confidence": 1.0,
        "citation_count": 0,
        "last_cited_at_ms": null,
        "created_at_ms": 1
    })
}

#[tokio::test]
async fn a_notebook_of_a_session_that_never_ran_is_exported_and_counted_when_deleted() {
    let rt = BorrilRuntime::new(
        Arc::new(SqliteStore::open_in_memory().unwrap()),
        OutputHygiene::default(),
    );
    let sock = std::env::temp_dir().join(format!("borrild_erase_{}.sock", Uuid::new_v4().simple()));
    let shutdown = CancellationToken::new();
    let daemon = tokio::spawn({
        let sock = sock.clone();
        let shutdown = shutdown.clone();
        async move { borrild::run_daemon(rt, &sock, shutdown).await.unwrap() }
    });
    for _ in 0..80 {
        if sock.exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let mut host = Client::connect(&sock, "host").await;
    for key in ["ada", "bob", "cy"] {
        host.call(
            "notebook.put",
            json!({
                "instance_id": format!("notes:{key}"),
                "path": "plan.md",
                "content": format!("{key} plans"),
                "pinned": true
            }),
        )
        .await
        .unwrap();
    }

    let ada = json!({ "template_id": "notes", "key": "ada" });
    let exported = host.call("instance.export", ada.clone()).await.unwrap();
    let export = &exported["export"];
    assert!(export["state"].is_null(), "{exported}");
    let [doc] = export["notebook"].as_array().unwrap().as_slice() else {
        panic!("expected one notebook document: {exported}");
    };
    assert_eq!(doc["path"], "plan.md");
    assert_eq!(doc["content"], "ada plans");
    assert_eq!(doc["pinned"], true);
    assert_eq!(doc["last_writer"], "user");

    let deleted = host.call("instance.delete", ada.clone()).await.unwrap();
    assert_eq!(deleted["existed"], true);
    assert_eq!(deleted["notebook_documents"], 1);
    let gone = host.call("instance.export", ada).await.unwrap();
    assert!(gone["export"].is_null());

    let by_key = host
        .call("instance.delete_key", json!({ "key": "bob" }))
        .await
        .unwrap();
    assert_eq!(by_key["deleted"][0]["instance_id"], "notes:bob");
    assert_eq!(by_key["deleted"][0]["notebook_documents"], 1);
    let by_agent = host
        .call("agent.delete", json!({ "agent": "notes" }))
        .await
        .unwrap();
    assert_eq!(by_agent["deleted"][0]["instance_id"], "notes:cy");
    assert_eq!(by_agent["deleted"][0]["notebook_documents"], 1);

    shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(5), daemon).await;
}

#[tokio::test]
async fn a_client_reads_masked_messages_however_it_asks_for_the_export() {
    let secret = "sk-proj-abc123def456ghi789jkl";
    let store = Arc::new(SqliteStore::open_in_memory().unwrap());
    let ada = InstanceId::new("notes", "ada");
    let lease = store
        .claim_and_hydrate(&ada, "old-boot", 60_000, 1)
        .await
        .unwrap();
    let entry = FrameEntry {
        seq: 1,
        turn_id: "t1".into(),
        kind: FrameEntryKind::UserInput {
            port_id: "chat".into(),
            payload: json!({ "message": format!("my key is {secret}") }),
            attachments: Vec::new(),
        },
        metadata: EntryMetadata::default(),
    };
    store
        .append_frame_fenced(&ada, lease.fence, &[entry], &[], None, 60_000, 2)
        .await
        .unwrap();
    store
        .insert_pending_steer_fenced(
            &ada,
            lease.fence,
            "t1",
            &SteerMessage {
                content: format!("no, it is {secret}"),
                timestamp_ms: 3,
                seq: 0,
                sender: None,
            },
        )
        .await
        .unwrap();
    store
        .release_lease_fenced(&ada, lease.fence, "hibernated", 4)
        .await
        .unwrap();
    let rt = BorrilRuntime::new(store, OutputHygiene::default());
    rt.register_provider(Arc::new(ScriptedProvider::new("scripted", Vec::new())))
        .await;

    let sock = std::env::temp_dir().join(format!("borrild_erase_{}.sock", Uuid::new_v4().simple()));
    let shutdown = CancellationToken::new();
    let daemon = tokio::spawn({
        let sock = sock.clone();
        let shutdown = shutdown.clone();
        async move { borrild::run_daemon(rt, &sock, shutdown).await.unwrap() }
    });
    for _ in 0..80 {
        if sock.exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let mut host = Client::connect(&sock, "host").await;
    host.call(
        "template.upsert",
        json!({ "id": "notes", "model": "scripted/m1" }),
    )
    .await
    .unwrap();
    let calls = [
        (
            "instance.export",
            json!({ "template_id": "notes", "key": "ada" }),
        ),
        (
            "command.invoke",
            json!({ "instance_id": "notes:ada", "name": "export" }),
        ),
        (
            "instance.dispatch",
            json!({ "instance_id": "notes:ada", "payload": "/export", "parse_commands": true }),
        ),
    ];
    let mut client = Client::connect(&sock, "client").await;
    for (method, params) in calls {
        let shown = host.call(method, params.clone()).await.unwrap().to_string();
        assert!(shown.contains(secret), "{method}: {shown}");
        let shown = client.call(method, params).await.unwrap().to_string();
        assert!(!shown.contains(secret), "{method}: {shown}");
        assert!(shown.contains("my key is ***"), "{method}: {shown}");
        assert!(shown.contains("no, it is ***"), "{method}: {shown}");
    }

    shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(5), daemon).await;
}

#[tokio::test]
async fn instances_are_deleted_and_exported_over_the_wire_and_observers_cannot_delete() {
    let provider = Arc::new(ScriptedProvider::new(
        "scripted",
        vec![
            vec![
                ProviderEvent::ToolCallReady {
                    index: 0,
                    call_id: "c_spawn".into(),
                    name: "spawn_subagent".into(),
                    args: json!({ "template_id": "helper", "brief": "dig" }),
                },
                ProviderEvent::Completed {
                    stop_reason: StopReason::ToolUse,
                    usage: TokenUsage::default(),
                },
            ],
            text("helper done"),
            text("boss done"),
            text("noted"),
        ],
    ));
    let rt = BorrilRuntime::new(
        Arc::new(SqliteStore::open_in_memory().unwrap()),
        OutputHygiene::default(),
    );
    rt.register_provider(provider).await;

    let sock = std::env::temp_dir().join(format!("borrild_erase_{}.sock", Uuid::new_v4().simple()));
    let shutdown = CancellationToken::new();
    let daemon = tokio::spawn({
        let sock = sock.clone();
        let shutdown = shutdown.clone();
        async move { borrild::run_daemon(rt, &sock, shutdown).await.unwrap() }
    });
    for _ in 0..80 {
        if sock.exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let mut host = Client::connect(&sock, "host").await;
    for template in [
        json!({ "id": "helper", "model": "scripted/m1" }),
        json!({ "id": "boss", "model": "scripted/m1", "subagents": ["helper"], "permission_mode": "allow_all" }),
        json!({ "id": "notes", "model": "scripted/m1" }),
    ] {
        host.call("template.upsert", template).await.unwrap();
    }

    host.run("boss:alice", "delegate").await;
    host.run("notes:bob", "remember").await;
    for (instance, fact) in [
        ("boss:alice", "alice likes marmalade"),
        ("notes:bob", "bob likes marmalade"),
    ] {
        host.call("vault.insert", vault_entry(instance, fact))
            .await
            .unwrap();
    }
    assert_eq!(host.recall("boss:alice", "marmalade").await, 1);

    let bad_entries = [
        json!({ "namespace": "boss:alice" }),
        json!({ "namespace": "vault:boss" }),
        json!({ "confidence": 5.0 }),
        json!({ "confidence": -1.0 }),
        json!({ "id": "" }),
        json!({ "content": " " }),
    ];
    for overrides in bad_entries {
        let mut entry = vault_entry("boss:alice", "alice hides from erasure");
        for (field, value) in overrides.as_object().unwrap() {
            entry[field] = value.clone();
        }
        let err = host
            .call("vault.insert", entry)
            .await
            .expect_err("a malformed vault entry is refused");
        assert_eq!(err.code, -32002, "{overrides}: {err:?}");
    }

    let alice = json!({ "template_id": "boss", "key": "alice" });
    let exported = host.call("instance.export", alice.clone()).await.unwrap();
    assert_eq!(exported["instance_id"], "boss:alice");
    let export = &exported["export"];
    assert!(!export["history"].as_array().unwrap().is_empty());
    assert_eq!(export["vault"].as_array().unwrap().len(), 1);
    let subagents = export["subagents"].as_array().unwrap();
    assert_eq!(subagents.len(), 1);
    assert_eq!(subagents[0]["record"]["task"], "dig");
    assert!(
        !subagents[0]["export"]["history"]
            .as_array()
            .unwrap()
            .is_empty()
    );

    let mut observer = Client::connect(&sock, "observer").await;
    let observed_export = observer
        .call("instance.export", alice.clone())
        .await
        .unwrap();
    assert_eq!(observed_export["instance_id"], "boss:alice");
    assert_eq!(
        observed_export["export"]["vault"].as_array().unwrap().len(),
        1
    );
    for (method, params) in [
        ("instance.delete", alice.clone()),
        ("instance.delete_key", json!({ "key": "alice" })),
        ("agent.delete", json!({ "agent": "notes" })),
    ] {
        let err = observer.call(method, params).await.unwrap_err();
        assert!(
            err.message.contains("read-only"),
            "{method}: {}",
            err.message
        );
    }

    let deleted = host.call("instance.delete", alice.clone()).await.unwrap();
    assert_eq!(deleted["instance_id"], "boss:alice");
    assert_eq!(deleted["existed"], true);
    assert_eq!(deleted["vault_entries"], 1);
    assert_eq!(deleted["subagents"].as_array().unwrap().len(), 1);
    assert_eq!(host.recall("boss:alice", "marmalade").await, 0);
    assert_eq!(host.recall("notes:bob", "marmalade").await, 1);
    let mut client = Client::connect(&sock, "client").await;
    let refused = client
        .call(
            "instance.delete",
            json!({ "template_id": "boss", "key": "bob" }),
        )
        .await
        .unwrap_err();
    assert!(
        refused.message.contains("attach socket"),
        "a client of the daemon's own socket can't delete: {}",
        refused.message
    );
    for (method, params) in [
        (
            "command.invoke",
            json!({ "instance_id": "notes:bob", "name": "delete", "args": { "confirm": true } }),
        ),
        (
            "command.invoke",
            json!({ "instance_id": "notes:bob", "name": "fork" }),
        ),
        (
            "instance.dispatch",
            json!({ "instance_id": "notes:bob", "payload": "/fork", "parse_commands": true }),
        ),
    ] {
        let refused = client.call(method, params.clone()).await.unwrap_err();
        assert!(
            refused.message.contains("attach socket"),
            "{method} {params}: {}",
            refused.message
        );
    }
    let exported = client
        .call(
            "command.invoke",
            json!({ "instance_id": "notes:bob", "name": "export" }),
        )
        .await
        .unwrap();
    assert_eq!(exported["name"], "export");
    let gone = host.call("instance.export", alice.clone()).await.unwrap();
    assert!(gone["export"].is_null());
    let listed = host.call("subagent.list", alice.clone()).await.unwrap();
    assert!(listed["subagents"].as_array().unwrap().is_empty());
    let again = host.call("instance.delete", alice).await.unwrap();
    assert_eq!(again["existed"], false);

    assert!(
        host.call("instance.delete_key", json!({ "key": "" }))
            .await
            .is_err()
    );
    let by_key = host
        .call("instance.delete_key", json!({ "key": "bob" }))
        .await
        .unwrap();
    let deleted = by_key["deleted"].as_array().unwrap();
    assert_eq!(deleted.len(), 1);
    assert_eq!(deleted[0]["instance_id"], "notes:bob");
    assert_eq!(host.recall("notes:bob", "marmalade").await, 0);

    for (instance, fact) in [
        ("notes:carol", "carol likes marmalade"),
        ("notes:dave", "dave likes marmalade"),
        ("boss:erin", "erin likes marmalade"),
    ] {
        host.call("vault.insert", vault_entry(instance, fact))
            .await
            .unwrap();
    }
    assert!(
        host.call("agent.delete", json!({ "agent": "" }))
            .await
            .is_err()
    );
    let by_agent = host
        .call("agent.delete", json!({ "agent": "notes" }))
        .await
        .unwrap();
    assert_eq!(by_agent["agent"], "notes");
    let ids: Vec<_> = by_agent["deleted"]
        .as_array()
        .unwrap()
        .iter()
        .map(|d| d["instance_id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, ["notes:carol", "notes:dave"]);
    assert_eq!(host.recall("notes:carol", "marmalade").await, 0);
    assert_eq!(host.recall("boss:erin", "marmalade").await, 1);
    let stats = host.call("daemon.stats", json!({})).await.unwrap();
    assert_eq!(stats["registered_counts"]["templates"], 3);

    shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(5), daemon).await;
}

async fn stdio_call(
    stdin: &mut tokio::process::ChildStdin,
    stdout: &mut tokio::process::ChildStdout,
    id: u64,
    method: &str,
    params: Value,
) -> Value {
    write_frame(stdin, WireFrame::request(json!(id), method, params))
        .await
        .unwrap();
    loop {
        match read_frame(stdout).await.unwrap() {
            WireFrame::Response { id: rid, result } if rid == json!(id) => {
                return result.unwrap_or_else(|e| panic!("{method} failed: {e:?}"));
            }
            WireFrame::Notification { .. } => {}
            other => panic!("unexpected frame while waiting for {method}: {other:?}"),
        }
    }
}

#[tokio::test]
async fn the_daemon_deletes_right_after_a_crash_without_waiting_out_the_dead_lease() {
    let dir = std::env::temp_dir().join(format!("borril-crash-{}", Uuid::new_v4().simple()));
    std::fs::create_dir_all(&dir).unwrap();
    let db = dir.join("borril.db");
    let alice = InstanceId::new("boss", "alice");
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    SqliteStore::open_file(&db)
        .unwrap()
        .claim_and_hydrate(&alice, "crashed-boot", 3_600_000, now_ms)
        .await
        .unwrap();

    let mut child = tokio::process::Command::new(env!("CARGO_BIN_EXE_borrild"))
        .arg("--stdio")
        .arg("--db")
        .arg(&db)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = child.stdout.take().unwrap();
    stdio_call(
        &mut stdin,
        &mut stdout,
        1,
        "host.hello",
        json!({ "protocol_version": "0.15", "host_id": "erasure-crash", "role": "host" }),
    )
    .await;
    let key = json!({ "template_id": "boss", "key": "alice" });
    let deleted = tokio::time::timeout(
        Duration::from_secs(20),
        stdio_call(&mut stdin, &mut stdout, 2, "instance.delete", key.clone()),
    )
    .await
    .expect("the deletion waited for the dead boot's lease");
    assert_eq!(deleted["existed"], true);
    let gone = stdio_call(&mut stdin, &mut stdout, 3, "instance.export", key).await;
    assert!(gone["export"].is_null());

    drop(stdin);
    let _ = tokio::time::timeout(Duration::from_secs(5), child.wait()).await;
    let _ = std::fs::remove_dir_all(&dir);
}
