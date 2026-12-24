use borril_kernel::{StopReason, TokenUsage};
use borril_providers::{ProviderError, ProviderEvent, ScriptedProvider};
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
    hello: Value,
}

impl Conn {
    async fn open(sock: &PathBuf, hello: Value) -> Result<Self, RpcError> {
        let (reader, writer) = UnixStream::connect(sock).await.unwrap().into_split();
        let mut conn = Self {
            reader,
            writer,
            next_id: 0,
            hello: Value::Null,
        };
        let mut params = json!({"protocol_version": PROTOCOL_VERSION, "host_id": "app"});
        for (key, value) in hello.as_object().unwrap() {
            params[key] = value.clone();
        }
        conn.hello = conn.rpc("host.hello", params).await?;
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
                let call = match frame {
                    WireFrame::Request { id, method, params }
                        if method.starts_with("host.invoke_") =>
                    {
                        Call {
                            member: index,
                            id,
                            method,
                            call_id: params["call_id"].as_str().unwrap_or_default().to_string(),
                        }
                    }
                    WireFrame::Notification { method, params }
                        if method == "proactive.check_failed" =>
                    {
                        Call {
                            member: index,
                            id: Value::Null,
                            method,
                            call_id: params["check_id"].as_str().unwrap_or_default().to_string(),
                        }
                    }
                    _ => continue,
                };
                let _ = calls.send(call);
            }
        });
        Self { writer, reader }
    }

    async fn send(&mut self, method: &str, params: Value) {
        write_frame(
            &mut self.writer,
            WireFrame::request(json!(Uuid::new_v4().to_string()), method, params),
        )
        .await
        .unwrap();
    }

    async fn reply(&mut self, call: &Call) {
        let result = match call.method.as_str() {
            "host.invoke_hook" => json!({"action": "allow"}),
            "host.invoke_gate" => json!({"verdict": "pass"}),
            _ => json!({"kind": "ok", "content": "done"}),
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
        members.push(Some(join(sock, index, hooks, &calls_tx).await));
    }
    (members, calls)
}

async fn join(
    sock: &PathBuf,
    index: usize,
    hooks: &[&str],
    calls: &mpsc::UnboundedSender<Call>,
) -> Member {
    let mut conn = Conn::open(sock, json!({"role": "host", "pool": "web"}))
        .await
        .unwrap();
    conn.register(&["work"]).await.unwrap();
    conn.rpc("registry.register_hooks", json!({"hooks": hooks}))
        .await
        .unwrap();
    Member::serve(index, conn, calls.clone())
}

async fn join_with_template(
    sock: &PathBuf,
    index: usize,
    hello: Value,
    method: &str,
    template: &Value,
    calls: &mpsc::UnboundedSender<Call>,
) -> (Member, Value) {
    let mut hello_params = json!({"role": "host", "pool": "web"});
    for (key, value) in hello.as_object().unwrap() {
        hello_params[key] = value.clone();
    }
    let mut conn = Conn::open(sock, hello_params).await.unwrap();
    conn.rpc(method, template.clone()).await.unwrap();
    let hello = conn.hello.clone();
    (Member::serve(index, conn, calls.clone()), hello)
}

async fn run_turn(client: &mut Conn, session: &str) -> BTreeSet<String> {
    dispatch_on(client, session, "chat", json!({"message": "go"})).await
}

async fn dispatch_on(
    client: &mut Conn,
    session: &str,
    port: &str,
    payload: Value,
) -> BTreeSet<String> {
    client
        .rpc(
            "instance.subscribe",
            json!({"instance_id": session, "after_seq": 0}),
        )
        .await
        .unwrap();
    let reply = client
        .rpc(
            "instance.dispatch",
            json!({"instance_id": session, "port_id": port, "payload": payload}),
        )
        .await
        .unwrap();
    BTreeSet::from([reply["turn_id"].as_str().unwrap().to_string()])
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
        turns.extend(run_turn(client, &format!("shop:u{i}")).await);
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
    assert_near_even(&per_member(&held), SESSIONS, 4);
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
            serde_json::to_string(r).unwrap().contains(
                "host peer disconnected before completing callback. The call may already have run",
            )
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
    let mut script: Vec<_> = (0..4).map(|i| tool_call(&format!("t{i}"))).collect();
    script.extend((0..4).map(|_| text("done")));
    let provider = Arc::new(ScriptedProvider::new("scripted", script));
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
    let mut deploy = Member::serve(1, deploy, calls_tx.clone());
    let _drifted = Member::serve(2, drifted, calls_tx.clone());
    let _checking = Member::serve(3, checking, calls_tx);
    let mut client = Conn::open(&sock, json!({"role": "client"})).await.unwrap();
    let turns = dispatch_all(&mut client, 4).await;
    let held = take_calls(&mut calls, 4).await;
    assert!(
        held.iter().all(|c| c.member == 1),
        "only the member that took over gets calls: {:?}",
        per_member(&held)
    );
    for call in &held {
        deploy.reply(call).await;
    }
    all_completed(&mut client, turns).await;
    shutdown.cancel();
    let _ = std::fs::remove_file(&sock);
}

#[tokio::test]
async fn a_tool_only_a_departed_release_had_is_never_sent_to_an_old_worker() {
    let mut refund = tool_call("r1");
    if let ProviderEvent::ToolCallReady { name, .. } = &mut refund[0] {
        *name = "refund".into();
    }
    let provider = Arc::new(ScriptedProvider::new(
        "scripted",
        vec![refund, tool_call("w1"), text("done")],
    ));
    let (shutdown, sock) = start(provider).await;
    let (calls_tx, mut calls) = mpsc::unbounded_channel();
    let mut old = join(&sock, 0, &[], &calls_tx).await;
    let mut deploy = Conn::open(
        &sock,
        json!({"role": "host", "pool": "web", "takeover": true}),
    )
    .await
    .unwrap();
    deploy.register(&["work", "refund"]).await.unwrap();
    drop(deploy);

    let mut client = Conn::open(&sock, json!({"role": "client"})).await.unwrap();
    for _ in 0..500 {
        let stats = client.rpc("daemon.stats", json!({})).await.unwrap();
        if stats["host_pools"][0]["members"].as_array().unwrap().len() == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let turns = run_turn(&mut client, "shop:ana").await;
    let call = take_calls(&mut calls, 1).await.remove(0);
    assert!(call.call_id.ends_with("::w1"), "{}", call.call_id);
    old.reply(&call).await;
    all_completed(&mut client, turns).await;
    let page = client
        .rpc("instance.history", json!({"instance_id": "shop:ana"}))
        .await
        .unwrap();
    assert!(
        page.to_string()
            .contains("no connected member of host pool 'web' serves the current tool 'refund'"),
        "{page}"
    );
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
    let member = tokio::time::timeout(WAIT, async {
        loop {
            match Conn::open(&sock, json!({"role": "host", "pool": "web"})).await {
                Ok(member) => return member,
                Err(error) => assert_eq!(error.code, -32005),
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the pool joins once the lone host has gone");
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

fn assert_near_even(counts: &BTreeMap<usize, usize>, total: usize, members: usize) {
    let even = total / members;
    for member in 0..members {
        let n = counts.get(&member).copied().unwrap_or(0);
        assert!(
            n.abs_diff(even) * 4 <= even,
            "member {member} got {n} of {total}: {counts:?}"
        );
    }
}

#[tokio::test]
async fn hooks_and_tool_calls_of_back_to_back_turns_each_spread_across_the_pool() {
    const TURNS: usize = 40;
    let script: Vec<_> = (0..TURNS)
        .flat_map(|i| [tool_call(&format!("s{i}")), text("done")])
        .collect();
    let provider = Arc::new(ScriptedProvider::new("scripted", script));
    let (shutdown, sock) = start(provider).await;
    let (mut members, mut calls) = pool_of_four(&sock, &["before_tool"]).await;
    let mut client = Conn::open(&sock, json!({"role": "client"})).await.unwrap();

    let mut hooks = Vec::new();
    let mut tools = Vec::new();
    for _ in 0..TURNS {
        let turns = run_turn(&mut client, "shop:solo").await;
        for _ in 0..2 {
            let call = take_calls(&mut calls, 1).await.remove(0);
            members[call.member].as_mut().unwrap().reply(&call).await;
            if call.method == "host.invoke_hook" {
                hooks.push(call);
            } else {
                tools.push(call);
            }
        }
        all_completed(&mut client, turns).await;
    }
    assert_eq!(hooks.len(), TURNS);
    assert_eq!(tools.len(), TURNS);
    assert_near_even(&per_member(&hooks), TURNS, 4);
    assert_near_even(&per_member(&tools), TURNS, 4);
    shutdown.cancel();
    let _ = std::fs::remove_file(&sock);
}

#[tokio::test]
async fn a_session_started_on_one_member_spreads_to_members_that_join_later() {
    let script: Vec<_> = (0..5)
        .flat_map(|i| [tool_call(&format!("l{i}")), text("done")])
        .collect();
    let provider = Arc::new(ScriptedProvider::new("scripted", script));
    let (shutdown, sock) = start(provider).await;
    let (calls_tx, mut calls) = mpsc::unbounded_channel();
    let mut members = vec![join(&sock, 0, &[], &calls_tx).await];
    let mut client = Conn::open(&sock, json!({"role": "client"})).await.unwrap();

    let turns = run_turn(&mut client, "shop:early").await;
    let call = take_calls(&mut calls, 1).await.remove(0);
    assert_eq!(call.member, 0);
    members[0].reply(&call).await;
    all_completed(&mut client, turns).await;

    for index in 1..4 {
        members.push(join(&sock, index, &[], &calls_tx).await);
    }
    let mut served = BTreeSet::new();
    for _ in 0..4 {
        let turns = run_turn(&mut client, "shop:early").await;
        let call = take_calls(&mut calls, 1).await.remove(0);
        served.insert(call.member);
        members[call.member].reply(&call).await;
        all_completed(&mut client, turns).await;
    }
    assert_eq!(served, BTreeSet::from([0, 1, 2, 3]));
    shutdown.cancel();
    let _ = std::fs::remove_file(&sock);
}

#[tokio::test]
async fn verifier_gates_spread_across_pool_members() {
    const SESSIONS: usize = 8;
    const SURVIVOR_SESSIONS: usize = 6;
    let script: Vec<_> = (0..SESSIONS + SURVIVOR_SESSIONS)
        .map(|_| text(r#"{"valid": true}"#))
        .collect();
    let provider = Arc::new(ScriptedProvider::new("scripted", script));
    let (shutdown, sock) = start(provider).await;
    let tutor = json!({
        "id": "tutor",
        "version": "0.1.0",
        "persona": "You check answers.",
        "model_policy": {"primary": {"provider": "scripted", "model": "m"}},
        "ports": [{
            "id": "solve",
            "output_schema": {"type": "object"},
            "stream_mode": "LiveWithRollback",
            "has_verifier_gate": true,
            "max_gate_retries": 0
        }]
    });
    let (calls_tx, mut calls) = mpsc::unbounded_channel();
    let mut members = Vec::new();
    for index in 0..4 {
        let (member, _) = join_with_template(
            &sock,
            index,
            json!({}),
            "registry.register_template",
            &tutor,
            &calls_tx,
        )
        .await;
        members.push(member);
    }
    let mut client = Conn::open(&sock, json!({"role": "client"})).await.unwrap();
    let mut turns = BTreeSet::new();
    for i in 0..SESSIONS {
        turns.extend(
            dispatch_on(
                &mut client,
                &format!("tutor:u{i}"),
                "solve",
                json!({"q": "?"}),
            )
            .await,
        );
    }
    let gates = take_calls(&mut calls, SESSIONS).await;
    assert!(gates.iter().all(|c| c.method == "host.invoke_gate"));
    let counts = per_member(&gates);
    assert!(counts.values().all(|&n| n == SESSIONS / 4), "{counts:?}");
    for call in &gates {
        members[call.member].reply(call).await;
    }
    all_completed(&mut client, turns).await;

    members.pop().unwrap().kill();
    let mut turns = BTreeSet::new();
    for i in 0..SURVIVOR_SESSIONS {
        turns.extend(
            dispatch_on(
                &mut client,
                &format!("tutor:v{i}"),
                "solve",
                json!({"q": "?"}),
            )
            .await,
        );
    }
    let gates = take_calls(&mut calls, SURVIVOR_SESSIONS).await;
    assert!(
        gates
            .iter()
            .all(|c| c.method == "host.invoke_gate" && c.member != 3),
        "gates go to the members still live once the last to register is gone"
    );
    for call in &gates {
        members[call.member].reply(call).await;
    }
    all_completed(&mut client, turns).await;
    shutdown.cancel();
    let _ = std::fs::remove_file(&sock);
}

#[tokio::test]
async fn hooks_and_tool_calls_keep_running_when_the_last_member_to_register_is_killed() {
    const TURNS: usize = 6;
    let script: Vec<_> = (0..TURNS)
        .flat_map(|i| [tool_call(&format!("z{i}")), text("done")])
        .collect();
    let provider = Arc::new(ScriptedProvider::new("scripted", script));
    let (shutdown, sock) = start(provider).await;
    let (mut members, mut calls) = pool_of_four(&sock, &["before_tool"]).await;
    members[3].take().unwrap().kill();
    let mut client = Conn::open(&sock, json!({"role": "client"})).await.unwrap();

    let mut hooks = 0;
    let mut tools = 0;
    for _ in 0..TURNS {
        let turns = run_turn(&mut client, "shop:last").await;
        for _ in 0..2 {
            let call = take_calls(&mut calls, 1).await.remove(0);
            assert_ne!(call.member, 3, "{} went to the killed member", call.method);
            match call.method.as_str() {
                "host.invoke_hook" => hooks += 1,
                _ => tools += 1,
            }
            members[call.member].as_mut().unwrap().reply(&call).await;
        }
        all_completed(&mut client, turns).await;
    }
    assert_eq!(
        (hooks, tools),
        (TURNS, TURNS),
        "before_tool still runs on every call"
    );
    shutdown.cancel();
    let _ = std::fs::remove_file(&sock);
}

fn buddy() -> Value {
    json!({
        "id": "buddy",
        "model": "scripted/m",
        "time": {"proactive": {"every_ms": 3_600_000, "instructions": "Check in."}},
    })
}

fn revoked() -> Vec<ProviderEvent> {
    vec![ProviderEvent::Error(ProviderError::AuthFatal {
        detail: "key revoked".into(),
    })]
}

#[tokio::test]
async fn each_proactive_event_reaches_exactly_one_pool_member() {
    const CHECKS: usize = 6;
    let provider = Arc::new(ScriptedProvider::new(
        "scripted",
        (0..CHECKS).map(|_| revoked()).collect(),
    ));
    let (shutdown, sock) = start(provider).await;
    let (calls_tx, mut calls) = mpsc::unbounded_channel();
    let mut members = Vec::new();
    for index in 0..4 {
        let (member, _) = join_with_template(
            &sock,
            index,
            json!({}),
            "template.upsert",
            &buddy(),
            &calls_tx,
        )
        .await;
        members.push(member);
    }
    let mut seen = BTreeSet::new();
    for i in 0..CHECKS {
        members[i % 4]
            .send(
                "proactive.check",
                json!({"template_id": "buddy", "key": format!("u{i}")}),
            )
            .await;
        let note = take_calls(&mut calls, 1).await.remove(0);
        assert_eq!(note.method, "proactive.check_failed");
        assert!(
            seen.insert(note.call_id.clone()),
            "{} was delivered twice",
            note.call_id
        );
    }
    assert_eq!(seen.len(), CHECKS);
    shutdown.cancel();
    let _ = std::fs::remove_file(&sock);
}

#[tokio::test]
async fn a_member_joining_a_live_pool_does_not_replay_proactive_events_from_its_cursors() {
    let provider = Arc::new(ScriptedProvider::new(
        "scripted",
        vec![revoked(), revoked()],
    ));
    let (shutdown, sock) = start(provider).await;
    let (calls_tx, mut calls) = mpsc::unbounded_channel();
    let (mut a, hello) =
        join_with_template(&sock, 0, json!({}), "template.upsert", &buddy(), &calls_tx).await;
    let event_log = hello["event_log"].clone();
    let (b, _) =
        join_with_template(&sock, 1, json!({}), "template.upsert", &buddy(), &calls_tx).await;
    a.send(
        "proactive.check",
        json!({"template_id": "buddy", "key": "u0"}),
    )
    .await;
    let first = take_calls(&mut calls, 1).await.remove(0);
    assert_eq!(first.method, "proactive.check_failed");
    a.kill();

    let (mut c, _) = join_with_template(
        &sock,
        2,
        json!({"proactive_cursors": {"buddy": 0}, "event_log": event_log}),
        "template.upsert",
        &buddy(),
        &calls_tx,
    )
    .await;
    b.kill();
    c.send(
        "proactive.check",
        json!({"template_id": "buddy", "key": "u1"}),
    )
    .await;
    let next = take_calls(&mut calls, 1).await.remove(0);
    assert_eq!(next.member, 2);
    assert_eq!(next.method, "proactive.check_failed");
    assert_ne!(
        next.call_id, first.call_id,
        "a member joining a live pool starts from the pool's position"
    );
    shutdown.cancel();
    let _ = std::fs::remove_file(&sock);
}
