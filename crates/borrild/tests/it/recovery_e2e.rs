use borril_kernel::{Envelope, InstanceId, SenderRef};
use borril_runtime::{BorrilStore, RetentionPolicy, SqliteStore};
use borrild::wire::{RpcError, WireFrame, read_frame, write_frame};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;
use tokio::net::UnixStream;
use uuid::Uuid;

const PATIENCE: Duration = Duration::from_secs(60);

struct Home(PathBuf);

impl Home {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!("borrild_rec_{}", Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn db(&self) -> PathBuf {
        self.0.join("borril.db")
    }

    fn sock(&self) -> PathBuf {
        self.0.join("d.sock")
    }

    async fn start(&self) -> tokio::process::Child {
        let _ = std::fs::remove_file(self.sock());
        let child = tokio::process::Command::new(env!("CARGO_BIN_EXE_borrild"))
            .arg("--socket")
            .arg(self.sock())
            .arg("--db")
            .arg(self.db())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .expect("spawn borrild");
        tokio::time::timeout(PATIENCE, async {
            while UnixStream::connect(self.sock()).await.is_err() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("borrild listens");
        child
    }

    async fn health(&self, flags: &[&str]) -> (Option<i32>, String) {
        let output = tokio::process::Command::new(env!("CARGO_BIN_EXE_borrild"))
            .arg("health")
            .args(flags)
            .arg("--socket")
            .arg(self.sock())
            .output()
            .await
            .unwrap();
        let stderr = String::from_utf8(output.stderr).unwrap();
        (output.status.code(), stderr.trim().to_string())
    }
}

impl Drop for Home {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct Conn {
    stream: UnixStream,
    next_id: u64,
    held: Vec<(String, Value)>,
}

impl Conn {
    async fn open(sock: &Path, extra: Value) -> Self {
        let mut conn = Self {
            stream: UnixStream::connect(sock).await.unwrap(),
            next_id: 0,
            held: Vec::new(),
        };
        let mut hello = json!({
            "protocol_version": borrild::wire::PROTOCOL_VERSION,
            "host_id": "recovery-host",
            "role": "host",
        });
        for (key, value) in extra.as_object().unwrap() {
            hello[key] = value.clone();
        }
        conn.rpc("host.hello", hello).await.unwrap();
        conn
    }

    async fn rpc(&mut self, method: &str, params: Value) -> Result<Value, RpcError> {
        self.next_id += 1;
        let id = json!(self.next_id);
        write_frame(
            &mut self.stream,
            WireFrame::request(id.clone(), method, params),
        )
        .await
        .unwrap();
        loop {
            match read_frame(&mut self.stream).await.unwrap() {
                WireFrame::Response { id: rid, result } if rid == id => return result,
                WireFrame::Notification { method, params } => self.held.push((method, params)),
                _ => {}
            }
        }
    }

    async fn until(
        &mut self,
        method: &str,
        params: Value,
        holds: impl Fn(&Value) -> bool,
    ) -> Value {
        let mut last = Value::Null;
        tokio::time::timeout(PATIENCE, async {
            loop {
                last = self.rpc(method, params.clone()).await.unwrap();
                if holds(&last) {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("{method} never got there: {last}"));
        last
    }
}

fn message(turn_id: &str) -> Envelope {
    Envelope {
        turn_id: turn_id.into(),
        port_id: "chat".into(),
        sender: SenderRef::Host,
        payload: json!({"text": "hello"}),
        attachments: Vec::new(),
        host_truth: None,
        timestamp_ms: 1,
        preamble: Vec::new(),
        provenance: Default::default(),
    }
}

#[tokio::test]
async fn a_daemon_is_ready_once_its_agents_are_and_names_the_sessions_that_wait() {
    let home = Home::new();
    let store = SqliteStore::open_file(home.db()).unwrap();
    store
        .enqueue_mailbox(&InstanceId::new("shop", "ada"), &message("t-waiting"), None)
        .await
        .unwrap();
    drop(store);
    let _daemon = home.start().await;

    assert_eq!(home.health(&[]).await, (Some(0), String::new()));
    let mut host = Conn::open(&home.sock(), json!({})).await;
    let stats = host
        .until("daemon.stats", json!({}), |stats| {
            stats["recovery"]["blocked_sessions"] == 1
        })
        .await;
    assert_eq!(stats["ready"], false, "{stats}");
    assert_eq!(stats["not_ready"], "no agent is registered");
    assert_eq!(
        stats["recovery"]["blocked"],
        json!([{
            "agent": "shop",
            "sessions": 1,
            "reason": "agent_not_registered",
            "missing": ["shop"],
            "detail": "agent 'shop' is not registered",
        }])
    );
    assert_eq!(
        home.health(&["--ready"]).await,
        (Some(1), "not ready: no agent is registered".into())
    );
    let waiting = json!({"instance_id": "shop:ada"});
    let inspected = host.rpc("instance.inspect", waiting.clone()).await.unwrap();
    assert_eq!(inspected["found"], false, "{inspected}");
    assert_eq!(inspected["pending_messages"], 1);
    assert_eq!(inspected["blocked"]["reason"], "agent_not_registered");

    let scope = json!({"role": "client", "host_id": "scoped", "scope": {"keys": ["bob"]}});
    let mut scoped = Conn::open(&home.sock(), scope).await;
    let seen = scoped.rpc("daemon.stats", json!({})).await.unwrap();
    assert_eq!(seen["recovery"], Value::Null, "{seen}");
    assert_eq!(seen["ready"], false);

    host.rpc(
        "registry.register_provider",
        json!({"id": "scripted", "kind": "scripted", "replies": [{"text": "hi"}]}),
    )
    .await
    .unwrap();
    host.rpc(
        "template.upsert",
        json!({"id": "shop", "model": "scripted/demo"}),
    )
    .await
    .unwrap();
    let answered = host
        .until("instance.inspect", waiting, |reply| {
            reply["pending_messages"] == 0
        })
        .await;
    assert_eq!(answered["found"], true, "{answered}");
    assert_eq!(answered["blocked"], Value::Null);
    let stats = host
        .until("daemon.stats", json!({}), |stats| {
            stats["recovery"]["blocked_sessions"] == 0
        })
        .await;
    assert_eq!(stats["ready"], true, "{stats}");
    assert_eq!(stats["not_ready"], Value::Null);
    assert_eq!(home.health(&["--ready"]).await, (Some(0), String::new()));
}

fn text(reply: &str) -> Value {
    json!({ "text": reply })
}

fn calls(tool: &str) -> Value {
    json!({ "tool_calls": [{ "name": tool, "args": {} }] })
}

async fn register(
    host: &mut Conn,
    agent: &str,
    recovery: &str,
    permission: &str,
    replies: Vec<Value>,
) {
    for (method, params) in [
        (
            "registry.register_provider",
            json!({"id": format!("m-{agent}"), "kind": "scripted", "replies": replies}),
        ),
        (
            "registry.register_tool",
            json!({
                "name": format!("{agent}_tool"),
                "description": "Does work for the host.",
                "concurrency": "exclusive",
                "trust": "trusted",
                "permission": permission,
                "recovery": recovery,
                "timeout_ms": 600_000,
            }),
        ),
        (
            "template.upsert",
            json!({
                "id": agent,
                "model": format!("m-{agent}/demo"),
                "tools": [format!("{agent}_tool")],
            }),
        ),
    ] {
        host.rpc(method, params).await.unwrap();
    }
}

struct Host {
    calls: tokio::sync::mpsc::UnboundedReceiver<Value>,
    receipts: tokio::sync::mpsc::UnboundedReceiver<Result<Value, RpcError>>,
    task: tokio::task::JoinHandle<()>,
}

impl Host {
    fn serve(mut conn: Conn, answers: bool) -> Self {
        let (call_tx, calls) = tokio::sync::mpsc::unbounded_channel();
        let (receipt_tx, receipts) = tokio::sync::mpsc::unbounded_channel();
        let task = tokio::spawn(async move {
            while let Ok(frame) = read_frame(&mut conn.stream).await {
                let reply = match frame {
                    WireFrame::Request { id, method, params } if method == "host.invoke_tool" => {
                        let call_id = params["call_id"].clone();
                        let leaves_a_receipt = params["tool_name"] == "receipt_tool";
                        let _ = call_tx.send(params);
                        if answers {
                            WireFrame::ok_response(id, json!({"kind": "ok", "content": "did it"}))
                        } else if leaves_a_receipt {
                            WireFrame::request(
                                json!("receipt"),
                                "tool.receipt",
                                json!({"call_id": call_id, "content": {"refund_id": "re_1"}}),
                            )
                        } else {
                            continue;
                        }
                    }
                    WireFrame::Response { result, .. } => {
                        let _ = receipt_tx.send(result);
                        continue;
                    }
                    _ => continue,
                };
                if write_frame(&mut conn.stream, reply).await.is_err() {
                    return;
                }
            }
        });
        Self {
            calls,
            receipts,
            task,
        }
    }

    async fn next_call(&mut self) -> Value {
        tokio::time::timeout(PATIENCE, self.calls.recv())
            .await
            .expect("the daemon sends the call")
            .unwrap()
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        self.task.abort();
    }
}

fn client() -> Value {
    json!({"role": "client", "host_id": "recovery-client"})
}

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
enum Fate {
    Completed,
    NeedsRecovery,
    Suspended,
    Blocked,
    Lost,
}

async fn fate(conn: &mut Conn, id: &str, turn_id: &str) -> Fate {
    let events = conn
        .rpc("instance.events_since", json!({"instance_id": id}))
        .await
        .unwrap();
    let ends: Vec<&Value> = events["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["type"] == "turn.completed" || e["type"] == "turn.failed")
        .collect();
    if let [end] = ends.as_slice() {
        assert_eq!(end["turn_id"], turn_id, "{id}: {end}");
        return if end["type"] == "turn.completed" {
            Fate::Completed
        } else {
            assert!(end.to_string().contains("RecoveryRequired"), "{id}: {end}");
            Fate::NeedsRecovery
        };
    }
    assert!(ends.is_empty(), "{id} ended more than once: {events}");
    let inspected = conn
        .rpc("instance.inspect", json!({"instance_id": id}))
        .await
        .unwrap();
    if inspected["blocked"]["reason"] == "agent_not_registered" {
        return Fate::Blocked;
    }
    let suspended = events["events"]
        .as_array()
        .unwrap()
        .iter()
        .any(|e| e["type"] == "turn.suspended" && e["turn_id"] == turn_id);
    if suspended {
        Fate::Suspended
    } else {
        Fate::Lost
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_kill_with_hundreds_of_pending_ids_leaves_every_one_ended_suspended_or_blocked() {
    const EACH: usize = 70;
    const OTHERS: usize = 15;
    let classes = [
        ("done", OTHERS, Fate::Completed),
        ("ask", OTHERS, Fate::Suspended),
        ("manual", EACH, Fate::NeedsRecovery),
        ("report", EACH, Fate::Completed),
        ("receipt", EACH, Fate::Completed),
        ("gone", EACH, Fate::Blocked),
    ];
    let home = Home::new();
    let mut daemon = home.start().await;
    let mut conn = Conn::open(&home.sock(), json!({})).await;
    register(
        &mut conn,
        "done",
        "manual",
        "allow",
        vec![text("ok"); OTHERS],
    )
    .await;
    register(
        &mut conn,
        "ask",
        "manual",
        "ask",
        vec![calls("ask_tool"); OTHERS],
    )
    .await;
    for (agent, recovery) in [
        ("manual", "manual"),
        ("report", "report"),
        ("receipt", "manual"),
        ("gone", "rerun"),
    ] {
        let replies = vec![calls(&format!("{agent}_tool")); EACH];
        register(&mut conn, agent, recovery, "allow", replies).await;
    }
    let mut host = Host::serve(conn, false);
    let mut client_conn = Conn::open(&home.sock(), client()).await;

    let mut accepted = Vec::new();
    for (agent, count, expected) in classes {
        for n in 0..count {
            let id = format!("{agent}:u{n}");
            let reply = client_conn
                .rpc(
                    "instance.dispatch",
                    json!({"instance_id": id, "payload": "go"}),
                )
                .await
                .unwrap();
            let turn_id = reply["turn_id"].as_str().unwrap().to_string();
            accepted.push((id, turn_id, expected));
        }
    }
    for _ in 0..4 * EACH {
        host.next_call().await;
    }
    for _ in 0..EACH {
        let stored = tokio::time::timeout(PATIENCE, host.receipts.recv()).await;
        assert_eq!(stored.unwrap().unwrap().unwrap(), json!({"ok": true}));
    }
    for (id, turn_id, expected) in &accepted {
        if matches!(id.split(':').next(), Some("done" | "ask")) {
            tokio::time::timeout(PATIENCE, async {
                while fate(&mut client_conn, id, turn_id).await != *expected {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            })
            .await
            .unwrap_or_else(|_| panic!("{id} never got to {expected:?}"));
        }
    }
    daemon.kill().await.unwrap();
    drop(host);

    let _daemon = home.start().await;
    let mut conn = Conn::open(&home.sock(), json!({})).await;
    for (agent, recovery) in [
        ("done", "manual"),
        ("ask", "manual"),
        ("manual", "manual"),
        ("report", "report"),
        ("receipt", "manual"),
    ] {
        register(&mut conn, agent, recovery, "allow", vec![text("ok"); EACH]).await;
    }
    let mut late = Conn::open(
        &home.sock(),
        json!({"role": "client", "host_id": "recovery-client"}),
    )
    .await;
    for (id, turn_id, expected) in &accepted {
        let mut seen = Fate::Lost;
        let _ = tokio::time::timeout(PATIENCE, async {
            while seen != *expected {
                seen = fate(&mut late, id, turn_id).await;
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await;
        assert_eq!(seen, *expected, "{id}");
    }
    let stats = late
        .until("daemon.stats", json!({}), |stats| {
            stats["recovery"]["blocked_sessions"] == EACH
        })
        .await;
    assert_eq!(stats["recovery"]["blocked"][0]["agent"], "gone", "{stats}");

    register(&mut conn, "gone", "rerun", "allow", vec![text("ok"); EACH]).await;
    let mut host = Host::serve(conn, true);
    for (id, turn_id, _) in accepted.iter().filter(|(id, ..)| id.starts_with("gone:")) {
        tokio::time::timeout(PATIENCE, async {
            while fate(&mut late, id, turn_id).await != Fate::Completed {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("{id} did not finish once its agent was back"));
    }
    for _ in 0..EACH {
        let call = host.next_call().await;
        assert_eq!(call["tool_name"], "gone_tool", "nothing else runs again");
    }
    assert!(host.calls.try_recv().is_err(), "each call runs again once");
}

#[tokio::test]
async fn only_the_connection_that_serves_a_call_can_leave_its_receipt() {
    let home = Home::new();
    let _daemon = home.start().await;
    let mut conn = Conn::open(&home.sock(), json!({})).await;
    register(
        &mut conn,
        "shop",
        "manual",
        "allow",
        vec![calls("shop_tool"), text("ok")],
    )
    .await;
    let mut client_conn = Conn::open(&home.sock(), client()).await;
    client_conn
        .rpc(
            "instance.dispatch",
            json!({"instance_id": "shop:ada", "payload": "go"}),
        )
        .await
        .unwrap();
    let (rpc_id, call_id) = loop {
        if let WireFrame::Request { id, method, params } =
            read_frame(&mut conn.stream).await.unwrap()
            && method == "host.invoke_tool"
        {
            break (id, params["call_id"].clone());
        }
    };
    let receipt = json!({"call_id": call_id, "content": {"refund_id": "forged"}});
    let refused = client_conn.rpc("tool.receipt", receipt.clone()).await;
    assert_eq!(refused.unwrap_err().code, -32013, "a client can't");
    let unknown = conn
        .rpc(
            "tool.receipt",
            json!({"call_id": "shop:ada::t::other", "content": 1}),
        )
        .await
        .unwrap_err();
    assert_eq!(unknown.code, -32002, "{unknown:?}");

    let taken = conn
        .rpc(
            "tool.receipt",
            json!({"call_id": call_id, "content": {"refund_id": "re_1"}}),
        )
        .await;
    assert_eq!(taken.unwrap(), json!({"ok": true}));
    let failed = json!({"kind": "error", "message": "the printer is out of paper"});
    write_frame(&mut conn.stream, WireFrame::ok_response(rpc_id, failed))
        .await
        .unwrap();
    let history = client_conn
        .until(
            "instance.history",
            json!({"instance_id": "shop:ada"}),
            |history| history.to_string().contains("out of paper"),
        )
        .await
        .to_string();
    assert!(history.contains("re_1"), "{history}");
    assert!(!history.contains("forged"), "{history}");
    let ended = conn.rpc("tool.receipt", receipt).await.unwrap_err();
    assert_eq!(ended.code, -32002, "the call has ended: {ended:?}");
}

#[tokio::test]
async fn a_host_that_dies_after_a_receipt_answers_the_call_with_it() {
    let home = Home::new();
    let _daemon = home.start().await;
    let mut conn = Conn::open(&home.sock(), json!({})).await;
    let script = vec![calls("receipt_tool"), text("ok")];
    register(&mut conn, "receipt", "manual", "allow", script).await;
    let mut host = Host::serve(conn, false);
    let mut client_conn = Conn::open(&home.sock(), client()).await;
    client_conn
        .rpc(
            "instance.dispatch",
            json!({"instance_id": "receipt:ada", "payload": "go"}),
        )
        .await
        .unwrap();
    host.next_call().await;
    let stored = tokio::time::timeout(PATIENCE, host.receipts.recv()).await;
    assert_eq!(stored.unwrap().unwrap().unwrap(), json!({"ok": true}));
    drop(host);
    let history = client_conn
        .until(
            "instance.history",
            json!({"instance_id": "receipt:ada"}),
            |history| history.to_string().contains("re_1"),
        )
        .await
        .to_string();
    assert!(!history.contains("may already have run"), "{history}");
}

struct Follower {
    cursor: u64,
    seen: Vec<(u64, String)>,
}

impl Follower {
    async fn read_until(&mut self, sock: &Path, stop: &str) {
        let mut conn = Conn::open(sock, client()).await;
        conn.rpc(
            "instance.subscribe",
            json!({"instance_id": "shop:ada", "after_seq": self.cursor}),
        )
        .await
        .unwrap();
        let mut held = std::mem::take(&mut conn.held).into_iter();
        tokio::time::timeout(PATIENCE, async {
            loop {
                let (method, params) = match held.next() {
                    Some(note) => note,
                    None => match read_frame(&mut conn.stream).await.unwrap() {
                        WireFrame::Notification { method, params } => (method, params),
                        _ => continue,
                    },
                };
                if let Some(seq) = params["event_seq"].as_u64() {
                    self.cursor = seq;
                    self.seen.push((seq, method.clone()));
                }
                if method == stop {
                    return;
                }
            }
        })
        .await
        .unwrap_or_else(|_| panic!("no {stop} after {:?}", self.seen));
    }
}

#[tokio::test]
async fn one_cursor_follows_a_session_through_disconnects_an_approval_and_a_kill() {
    let home = Home::new();
    let mut daemon = home.start().await;
    let script = vec![calls("shop_tool"), text("paid"), text("again")];
    let mut conn = Conn::open(&home.sock(), json!({})).await;
    register(&mut conn, "shop", "report", "ask", script).await;
    let mut host = Host::serve(conn, false);
    let mut client_conn = Conn::open(&home.sock(), client()).await;
    let send = json!({"instance_id": "shop:ada", "payload": "pay"});
    client_conn
        .rpc("instance.dispatch", send.clone())
        .await
        .unwrap();
    let mut follower = Follower {
        cursor: 0,
        seen: Vec::new(),
    };
    follower.read_until(&home.sock(), "turn.suspended").await;

    let inspected = client_conn
        .until(
            "instance.inspect",
            json!({"instance_id": "shop:ada"}),
            |reply| reply["instance"]["lifecycle"] == "suspended",
        )
        .await;
    let interaction = &inspected["instance"]["suspended_interaction"]["interaction_id"];
    client_conn
        .rpc(
            "instance.resume",
            json!({
                "instance_id": "shop:ada",
                "interaction_id": interaction,
                "decision": {"kind": "approve"},
            }),
        )
        .await
        .unwrap();
    follower
        .read_until(&home.sock(), "interaction.answered")
        .await;
    host.next_call().await;
    daemon.kill().await.unwrap();
    drop(host);

    let mut daemon = home.start().await;
    let mut conn = Conn::open(&home.sock(), json!({})).await;
    let script = vec![text("paid"), text("again")];
    register(&mut conn, "shop", "report", "ask", script).await;
    follower.read_until(&home.sock(), "turn.completed").await;
    let mut client_conn = Conn::open(&home.sock(), client()).await;
    client_conn.rpc("instance.dispatch", send).await.unwrap();
    let stored = client_conn
        .until(
            "instance.events_since",
            json!({"instance_id": "shop:ada"}),
            |stored| stored["events"].as_array().unwrap().len() == 4,
        )
        .await;
    follower.read_until(&home.sock(), "turn.completed").await;
    let stored: Vec<(u64, String)> = stored["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| {
            let kind = e["type"].as_str().unwrap().to_string();
            (e["event_seq"].as_u64().unwrap(), kind)
        })
        .collect();
    assert_eq!(follower.seen, stored, "no gap and no duplicate");

    daemon.kill().await.unwrap();
    let store = SqliteStore::open_file(home.db()).unwrap();
    let pruned = store
        .gc(&RetentionPolicy {
            prune_durable_events: true,
            ..RetentionPolicy::default()
        })
        .await
        .unwrap();
    drop(store);
    let _daemon = home.start().await;
    let mut late = Conn::open(&home.sock(), client()).await;
    let behind = json!({"instance_id": "shop:ada", "after_seq": stored[0].0});
    for method in ["instance.subscribe", "instance.events_since"] {
        let expired = late.rpc(method, behind.clone()).await.unwrap_err();
        assert_eq!(
            expired.code,
            borrild::wire::CURSOR_EXPIRED_CODE,
            "{method}: {expired:?} after {pruned:?}"
        );
    }
}
