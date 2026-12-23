use borril_kernel::{StopReason, TokenUsage};
use borril_providers::{ProviderEvent, ScriptedProvider};
use borril_runtime::{BorrilRuntime, OutputHygiene, SqliteStore};
use borrild::wire::{PROTOCOL_VERSION, RpcError, WireFrame, read_frame, write_frame};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::net::UnixStream;
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

const WAIT: Duration = Duration::from_secs(20);

struct Conn {
    reader: OwnedReadHalf,
    writer: OwnedWriteHalf,
    next_id: u64,
}

impl Conn {
    async fn open(sock: &PathBuf, hello: Value) -> Result<Self, RpcError> {
        let (reader, writer) = UnixStream::connect(sock).await.unwrap().into_split();
        let mut conn = Self {
            reader,
            writer,
            next_id: 0,
        };
        let mut params = json!({"protocol_version": PROTOCOL_VERSION, "host_id": "app"});
        for (key, value) in hello.as_object().unwrap() {
            params[key] = value.clone();
        }
        conn.rpc("host.hello", params).await?;
        Ok(conn)
    }

    async fn rpc(&mut self, method: &str, params: Value) -> Result<Value, RpcError> {
        self.next_id += 1;
        let id = json!(self.next_id);
        write_frame(
            &mut self.writer,
            WireFrame::request(id.clone(), method, params),
        )
        .await
        .unwrap();
        loop {
            match read_frame(&mut self.reader).await.unwrap() {
                WireFrame::Response { id: rid, result } if rid == id => return result,
                WireFrame::Request { method, .. } => panic!("unexpected request {method}"),
                _ => {}
            }
        }
    }

    async fn register(&mut self, tools: &[&str]) -> Result<Value, RpcError> {
        for name in tools {
            self.rpc("registry.register_tool", tool(name)).await?;
        }
        self.rpc("template.upsert", template(tools)).await
    }
}

fn tool(name: &str) -> Value {
    json!({
        "name": name,
        "description": "Does work for the host.",
        "concurrency": "read_only_parallel",
        "trust": "trusted",
        "timeout_ms": 60_000,
        "permission": "allow",
    })
}

fn template(tools: &[&str]) -> Value {
    json!({"id": "shop", "model": "scripted/m", "tools": tools})
}

fn tool_call(call_id: &str) -> Vec<ProviderEvent> {
    vec![
        ProviderEvent::ToolCallReady {
            index: 0,
            call_id: call_id.into(),
            name: "work".into(),
            args: json!({}),
        },
        ProviderEvent::Completed {
            stop_reason: StopReason::ToolUse,
            usage: TokenUsage::default(),
        },
    ]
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

async fn start(provider: Arc<ScriptedProvider>) -> (CancellationToken, PathBuf) {
    let rt = BorrilRuntime::new(
        Arc::new(SqliteStore::open_in_memory().unwrap()),
        OutputHygiene::default(),
    );
    rt.register_provider(provider).await;
    let sock = std::env::temp_dir().join(format!("borrild_pool_{}.sock", Uuid::new_v4().simple()));
    let shutdown = CancellationToken::new();
    tokio::spawn({
        let sock = sock.clone();
        let shutdown = shutdown.clone();
        async move { borrild::run_daemon(rt, &sock, shutdown).await.unwrap() }
    });
    for _ in 0..200 {
        if sock.exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    (shutdown, sock)
}

struct Call {
    member: usize,
    id: Value,
    method: String,
    call_id: String,
}

struct Member {
    writer: OwnedWriteHalf,
    reader: JoinHandle<()>,
}

impl Member {
    fn serve(index: usize, conn: Conn, calls: mpsc::UnboundedSender<Call>) -> Self {
        let Conn {
            mut reader, writer, ..
        } = conn;
        let reader = tokio::spawn(async move {
            while let Ok(frame) = read_frame(&mut reader).await {
                if let WireFrame::Request { id, method, params } = frame
                    && (method == "host.invoke_tool" || method == "host.invoke_hook")
                {
                    let call_id = params["call_id"].as_str().unwrap_or_default().to_string();
                    let _ = calls.send(Call {
                        member: index,
                        id,
                        method,
                        call_id,
                    });
                }
            }
        });
        Self { writer, reader }
    }

    async fn reply(&mut self, call: &Call) {
        let result = if call.method == "host.invoke_hook" {
            json!({"action": "allow"})
        } else {
            json!({"kind": "ok", "content": "done"})
        };
        write_frame(
            &mut self.writer,
            WireFrame::ok_response(call.id.clone(), result),
        )
        .await
        .unwrap();
    }

    fn kill(self) {
        self.reader.abort();
        drop(self.writer);
    }
}

async fn pool_of_four(
    sock: &PathBuf,
    hooks: &[&str],
) -> (Vec<Option<Member>>, mpsc::UnboundedReceiver<Call>) {
    let (calls_tx, calls) = mpsc::unbounded_channel();
    let mut members = Vec::new();
    for index in 0..4 {
        let mut conn = Conn::open(sock, json!({"role": "host", "pool": "web"}))
            .await
            .unwrap();
        conn.register(&["work"]).await.unwrap();
        conn.rpc("registry.register_hooks", json!({"hooks": hooks}))
            .await
            .unwrap();
        members.push(Some(Member::serve(index, conn, calls_tx.clone())));
    }
    (members, calls)
}

async fn take_calls(calls: &mut mpsc::UnboundedReceiver<Call>, n: usize) -> Vec<Call> {
    let mut taken = Vec::new();
    while taken.len() < n {
        let call = tokio::time::timeout(WAIT, calls.recv())
            .await
            .expect("every expected tool call arrives")
            .unwrap();
        taken.push(call);
    }
    taken
}

async fn dispatch_all(client: &mut Conn, sessions: usize) -> BTreeSet<String> {
    let mut turns = BTreeSet::new();
    for i in 0..sessions {
        client
            .rpc(
                "instance.subscribe",
                json!({"instance_id": format!("shop:u{i}"), "after_seq": 0}),
            )
            .await
            .unwrap();
        let reply = client
            .rpc(
                "instance.dispatch",
                json!({"instance_id": format!("shop:u{i}"), "port_id": "chat", "payload": {"message": "go"}}),
            )
            .await
            .unwrap();
        turns.insert(reply["turn_id"].as_str().unwrap().to_string());
    }
    turns
}

async fn all_completed(client: &mut Conn, mut turns: BTreeSet<String>) {
    while !turns.is_empty() {
        let frame = tokio::time::timeout(WAIT, read_frame(&mut client.reader))
            .await
            .expect("every turn finishes")
            .unwrap();
        if let WireFrame::Notification { method, params } = frame {
            match method.as_str() {
                "turn.completed" => {
                    turns.remove(params["turn_id"].as_str().unwrap());
                }
                "turn.failed" => panic!("turn failed: {params}"),
                _ => {}
            }
        }
    }
}

fn per_member(calls: &[Call]) -> BTreeMap<usize, usize> {
    let mut counts = BTreeMap::new();
    for call in calls {
        *counts.entry(call.member).or_insert(0) += 1;
    }
    counts
}

#[tokio::test]
async fn tool_calls_spread_evenly_across_four_pool_members() {
    const SESSIONS: usize = 40;
    let mut script: Vec<_> = (0..SESSIONS).map(|i| tool_call(&format!("c{i}"))).collect();
    script.extend((0..SESSIONS).map(|_| text("done")));
    let provider = Arc::new(ScriptedProvider::new("scripted", script));
    let (shutdown, sock) = start(provider).await;
    let (mut members, mut calls) = pool_of_four(&sock, &[]).await;
    let mut client = Conn::open(&sock, json!({"role": "client"})).await.unwrap();

    let turns = dispatch_all(&mut client, SESSIONS).await;
    let held = take_calls(&mut calls, SESSIONS).await;
    let counts = per_member(&held);
    let even = SESSIONS / 4;
    for member in 0..4 {
        let n = counts.get(&member).copied().unwrap_or(0);
        assert!(
            n.abs_diff(even) * 4 <= even,
            "member {member} got {n} of {SESSIONS} calls: {counts:?}"
        );
    }
    for call in &held {
        members[call.member].as_mut().unwrap().reply(call).await;
    }
    all_completed(&mut client, turns).await;

    let stats = client.rpc("daemon.stats", json!({})).await.unwrap();
    let pool = &stats["host_pools"][0];
    assert_eq!(pool["name"], "web");
    let digests: BTreeSet<&str> = pool["members"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["registration_digest"].as_str().unwrap())
        .collect();
    assert_eq!(digests.len(), 1, "every member registered the same: {pool}");
    shutdown.cancel();
    let _ = std::fs::remove_file(&sock);
}

#[tokio::test]
async fn a_member_killed_mid_turn_fails_only_its_calls_and_the_next_calls_run_on_the_others() {
    const SESSIONS: usize = 8;
    let mut script: Vec<_> = (0..SESSIONS).map(|i| tool_call(&format!("a{i}"))).collect();
    script.extend((0..SESSIONS).map(|i| tool_call(&format!("b{i}"))));
    script.extend((0..SESSIONS).map(|_| text("done")));
    let provider = Arc::new(ScriptedProvider::new("scripted", script));
    let (shutdown, sock) = start(provider.clone()).await;
    let (mut members, mut calls) = pool_of_four(&sock, &[]).await;
    let mut client = Conn::open(&sock, json!({"role": "client"})).await.unwrap();

    let turns = dispatch_all(&mut client, SESSIONS).await;
    let first = take_calls(&mut calls, SESSIONS).await;
    let victim = first[0].member;
    let held_by_victim: BTreeSet<&str> = first
        .iter()
        .filter(|c| c.member == victim)
        .map(|c| c.call_id.as_str())
        .collect();
    assert!(!held_by_victim.is_empty());
    members[victim].take().unwrap().kill();
    for call in first.iter().filter(|c| c.member != victim) {
        members[call.member].as_mut().unwrap().reply(call).await;
    }

    let second = take_calls(&mut calls, SESSIONS).await;
    assert!(second.iter().all(|c| c.member != victim));
    let first_ids: BTreeSet<&str> = first.iter().map(|c| c.call_id.as_str()).collect();
    assert!(
        second
            .iter()
            .all(|c| !first_ids.contains(c.call_id.as_str())),
        "a call sent to the killed member is never sent again"
    );
    for call in &second {
        members[call.member].as_mut().unwrap().reply(call).await;
    }
    all_completed(&mut client, turns).await;

    let requests = provider.seen_requests();
    let disconnected = requests[SESSIONS..2 * SESSIONS]
        .iter()
        .filter(|r| {
            serde_json::to_string(r)
                .unwrap()
                .contains("host peer disconnected")
        })
        .count();
    assert_eq!(disconnected, held_by_victim.len());
    shutdown.cancel();
    let _ = std::fs::remove_file(&sock);
}

#[tokio::test]
async fn hooks_spread_across_pool_members_and_a_killed_member_fails_only_its_hooks() {
    const SESSIONS: usize = 8;
    let mut script: Vec<_> = (0..SESSIONS).map(|i| tool_call(&format!("h{i}"))).collect();
    script.extend((0..SESSIONS).map(|_| text("done")));
    let provider = Arc::new(ScriptedProvider::new("scripted", script));
    let (shutdown, sock) = start(provider).await;
    let (mut members, mut calls) = pool_of_four(&sock, &["before_tool"]).await;
    let mut client = Conn::open(&sock, json!({"role": "client"})).await.unwrap();

    let turns = dispatch_all(&mut client, SESSIONS).await;
    let hooks = take_calls(&mut calls, SESSIONS).await;
    assert!(hooks.iter().all(|c| c.method == "host.invoke_hook"));
    let counts = per_member(&hooks);
    assert!(counts.values().all(|&n| n == SESSIONS / 4), "{counts:?}");
    let victim = hooks[0].member;
    members[victim].take().unwrap().kill();
    let survivors: Vec<&Call> = hooks.iter().filter(|c| c.member != victim).collect();
    for call in &survivors {
        members[call.member].as_mut().unwrap().reply(call).await;
    }
    let tools = take_calls(&mut calls, survivors.len()).await;
    assert!(
        tools
            .iter()
            .all(|c| c.method == "host.invoke_tool" && c.member != victim)
    );
    for call in &tools {
        members[call.member].as_mut().unwrap().reply(call).await;
    }
    all_completed(&mut client, turns).await;
    shutdown.cancel();
    let _ = std::fs::remove_file(&sock);
}

#[tokio::test]
async fn a_member_with_a_different_tool_set_is_refused_unless_it_takes_over() {
    let provider = Arc::new(ScriptedProvider::new(
        "scripted",
        vec![tool_call("t1"), text("done")],
    ));
    let (shutdown, sock) = start(provider).await;
    let mut first = Conn::open(&sock, json!({"role": "host", "pool": "web"}))
        .await
        .unwrap();
    first.register(&["work"]).await.unwrap();

    let mut drifted = Conn::open(&sock, json!({"role": "host", "pool": "web"}))
        .await
        .unwrap();
    let refused = drifted.register(&["work", "refund"]).await.unwrap_err();
    assert_eq!(refused.code, -32005);
    assert!(
        refused.message.contains("agent 'shop'"),
        "{}",
        refused.message
    );
    assert!(
        refused.message.contains("tools: +refund"),
        "{}",
        refused.message
    );
    assert_eq!(refused.data.as_ref().unwrap()["pool"], "web");

    let mut changed = tool("work");
    changed["timeout_ms"] = json!(5_000);
    let mut checking = Conn::open(&sock, json!({"role": "host", "pool": "web"}))
        .await
        .unwrap();
    let refused = checking
        .rpc("registry.register_tool", changed.clone())
        .await
        .unwrap_err();
    assert!(
        refused.message.contains("tool 'work'"),
        "{}",
        refused.message
    );
    assert!(
        refused.message.contains("timeout_ms"),
        "{}",
        refused.message
    );
    let stats = checking.rpc("daemon.stats", json!({})).await.unwrap();
    let refused_members = stats["host_pools"][0]["members"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|m| m["refused"] == true)
        .count();
    assert_eq!(refused_members, 2);

    let mut deploy = Conn::open(
        &sock,
        json!({"role": "host", "pool": "web", "takeover": true}),
    )
    .await
    .unwrap();
    deploy.rpc("registry.register_tool", changed).await.unwrap();
    deploy
        .rpc("registry.register_tool", tool("refund"))
        .await
        .unwrap();
    deploy
        .rpc("template.upsert", template(&["work", "refund"]))
        .await
        .unwrap();
    let (calls_tx, mut calls) = mpsc::unbounded_channel();
    let _first = Member::serve(0, first, calls_tx.clone());
    let mut deploy = Member::serve(1, deploy, calls_tx);
    let mut client = Conn::open(&sock, json!({"role": "client"})).await.unwrap();
    let turns = dispatch_all(&mut client, 1).await;
    let call = take_calls(&mut calls, 1).await.remove(0);
    assert_eq!(call.member, 1, "a call goes to the member that took over");
    deploy.reply(&call).await;
    all_completed(&mut client, turns).await;
    shutdown.cancel();
    let _ = std::fs::remove_file(&sock);
}

#[tokio::test]
async fn a_pool_and_a_lone_host_never_share_a_daemon_silently() {
    let provider = Arc::new(ScriptedProvider::new("scripted", vec![]));
    let (shutdown, sock) = start(provider).await;
    let lone = Conn::open(&sock, json!({"role": "host"})).await.unwrap();
    let refused = Conn::open(&sock, json!({"role": "host", "pool": "web"}))
        .await
        .err()
        .unwrap();
    assert_eq!(refused.code, -32005);
    drop(lone);
    tokio::time::sleep(Duration::from_millis(100)).await;

    let member = Conn::open(&sock, json!({"role": "host", "pool": "web"}))
        .await
        .unwrap();
    let refused = Conn::open(&sock, json!({"role": "host", "host_id": "other"}))
        .await
        .err()
        .unwrap();
    assert_eq!(refused.code, -32005);
    let refused = Conn::open(&sock, json!({"role": "host", "pool": "api"}))
        .await
        .err()
        .unwrap();
    assert_eq!(refused.code, -32005);
    let refused = Conn::open(
        &sock,
        json!({"role": "host", "host_id": "web", "takeover": true}),
    )
    .await
    .err()
    .unwrap();
    assert_eq!(refused.code, -32005);
    let refused = Conn::open(&sock, json!({"role": "client", "pool": "web"}))
        .await
        .err()
        .unwrap();
    assert_eq!(refused.code, -32602);
    drop(member);
    shutdown.cancel();
    let _ = std::fs::remove_file(&sock);
}
