use borril_kernel::{Envelope, InstanceId, SenderRef, StopReason, TokenUsage};
use borril_providers::{ProviderError, ProviderEvent, ScriptedProvider};
use borril_runtime::prelude::*;
use borril_runtime::{
    ArtifactRecord, BorrilStore, SqliteStore, SubagentRecord, SubagentSeed, SubagentStatus,
};
use borrild::methods::{METHODS, PeerRole, allows_role};
use borrild::wire::{
    ALREADY_ANSWERED_CODE, CURSOR_EXPIRED_CODE, CURSOR_INVALID_CODE, IDEMPOTENCY_CONFLICT_CODE,
    INTERACTION_NOT_PENDING_CODE, OUT_OF_SCOPE_CODE, OVERLOADED_CODE, ROLE_FORBIDDEN_CODE,
    RpcError, WireFrame, read_frame, write_frame,
};
use serde_json::{Value, json};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use tokio::net::UnixStream;
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

const AGENT: &str = "shop";

struct Conn {
    reader: OwnedReadHalf,
    writer: OwnedWriteHalf,
    next_id: u64,
    notes: Vec<(String, Value)>,
}

impl Conn {
    async fn hello(sock: &PathBuf, extra: Value) -> (Self, Result<Value, RpcError>) {
        let (reader, writer) = UnixStream::connect(sock).await.unwrap().into_split();
        let mut conn = Self {
            reader,
            writer,
            next_id: 0,
            notes: Vec::new(),
        };
        let mut params = json!({
            "protocol_version": borrild::wire::PROTOCOL_VERSION,
            "host_id": format!("t-{}", Uuid::new_v4().simple()),
            "role": "client",
        });
        for (k, v) in extra.as_object().unwrap() {
            params[k] = v.clone();
        }
        let reply = conn.rpc("host.hello", params).await;
        (conn, reply)
    }

    async fn open(sock: &PathBuf, extra: Value) -> Self {
        let (conn, reply) = Self::hello(sock, extra).await;
        reply.unwrap();
        conn
    }

    async fn send_raw(&mut self, frame: Value) -> u64 {
        self.next_id += 1;
        let mut frame = frame;
        frame["jsonrpc"] = json!("2.0");
        frame["id"] = json!(self.next_id);
        let body = serde_json::to_vec(&frame).unwrap();
        self.writer
            .write_all(&(body.len() as u32).to_be_bytes())
            .await
            .unwrap();
        self.writer.write_all(&body).await.unwrap();
        self.writer.flush().await.unwrap();
        self.next_id
    }

    async fn reply(&mut self, id: u64) -> Result<Value, RpcError> {
        loop {
            match read_frame(&mut self.reader).await.unwrap() {
                WireFrame::Response { id: rid, result } if rid == json!(id) => return result,
                WireFrame::Notification { method, params } => self.notes.push((method, params)),
                _ => {}
            }
        }
    }

    async fn rpc(&mut self, method: &str, params: Value) -> Result<Value, RpcError> {
        let id = self
            .send_raw(json!({"method": method, "params": params}))
            .await;
        self.reply(id).await
    }

    async fn rpc_as(
        &mut self,
        principal: &str,
        method: &str,
        params: Value,
    ) -> Result<Value, RpcError> {
        let id = self
            .send_raw(json!({"method": method, "params": params, "principal": principal}))
            .await;
        self.reply(id).await
    }

    async fn until(&mut self, method: &str, turn_id: &str) -> Value {
        tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                if let Some((_, p)) = self
                    .notes
                    .iter()
                    .find(|(m, p)| m == method && p["turn_id"] == turn_id)
                {
                    return p.clone();
                }
                match read_frame(&mut self.reader).await.unwrap() {
                    WireFrame::Notification { method, params } => self.notes.push((method, params)),
                    WireFrame::Request { id, method, params } if method == "host.invoke_tool" => {
                        let _ = params;
                        write_frame(
                            &mut self.writer,
                            WireFrame::ok_response(id, json!({"kind": "ok", "content": "paid"})),
                        )
                        .await
                        .unwrap();
                    }
                    _ => {}
                }
            }
        })
        .await
        .expect("the notification arrives")
    }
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

fn pay() -> Vec<ProviderEvent> {
    vec![
        ProviderEvent::ToolCallReady {
            index: 0,
            call_id: "c1".into(),
            name: "transfer".into(),
            args: json!({"amount": 5}),
        },
        ProviderEvent::Completed {
            stop_reason: StopReason::ToolUse,
            usage: TokenUsage::default(),
        },
    ]
}

async fn daemon(script: Vec<Vec<ProviderEvent>>) -> (PathBuf, CancellationToken, Conn) {
    daemon_on(Arc::new(SqliteStore::open_in_memory().unwrap()), script).await
}

async fn daemon_on(
    store: Arc<SqliteStore>,
    script: Vec<Vec<ProviderEvent>>,
) -> (PathBuf, CancellationToken, Conn) {
    let rt = BorrilRuntime::builder()
        .store(store)
        .provider(Arc::new(ScriptedProvider::new("scripted", script)))
        .build()
        .await
        .unwrap();
    let sock: PathBuf =
        std::env::temp_dir().join(format!("borrild_bump_{}.sock", Uuid::new_v4().simple()));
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
    let mut host = Conn::open(&sock, json!({"role": "host"})).await;
    host.rpc(
        "registry.register_tool",
        json!({
            "name": "transfer", "description": "Moves money.",
            "params_schema": {"type": "object", "properties": {"amount": {"type": "integer"}}},
            "concurrency": "exclusive", "trust": "trusted", "permission": "ask"
        }),
    )
    .await
    .unwrap();
    host.rpc(
        "template.upsert",
        json!({"id": AGENT, "model": "scripted/m", "tools": ["transfer"]}),
    )
    .await
    .unwrap();
    (sock, shutdown, host)
}

fn pump(mut host: Conn) {
    tokio::spawn(async move {
        while let Ok(frame) = read_frame(&mut host.reader).await {
            if let WireFrame::Request { id, method, .. } = frame
                && method == "host.invoke_tool"
            {
                let reply = json!({"kind": "ok", "content": "paid"});
                if write_frame(&mut host.writer, WireFrame::ok_response(id, reply))
                    .await
                    .is_err()
                {
                    return;
                }
            }
        }
    });
}

fn is_finished(event: &Value) -> bool {
    event["type"] == "turn.completed"
}

fn inst(key: &str) -> String {
    format!("{AGENT}:{key}")
}

async fn dispatch(conn: &mut Conn, key: &str, text: &str) -> String {
    let res = conn
        .rpc(
            "instance.dispatch",
            json!({"instance_id": inst(key), "port_id": "chat", "payload": {"text": text}}),
        )
        .await
        .unwrap();
    res["turn_id"].as_str().unwrap().to_string()
}

async fn suspended(conn: &mut Conn, key: &str) -> String {
    for _ in 0..400 {
        let res = conn
            .rpc("instance.inspect", json!({"instance_id": inst(key)}))
            .await
            .unwrap();
        if res["instance"]["lifecycle"] == "suspended"
            && let Some(id) = res["instance"]["suspended_interaction"]["interaction_id"].as_str()
        {
            return id.to_string();
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("{key} never suspended");
}

async fn finished(conn: &mut Conn, key: &str, count: usize) -> Value {
    for _ in 0..400 {
        let res = conn
            .rpc("instance.events_since", json!({"instance_id": inst(key)}))
            .await
            .unwrap();
        let done = res["events"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|e| is_finished(e))
            .count();
        if done >= count {
            return res;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("{key} never finished {count} turns");
}

#[tokio::test]
async fn a_client_on_the_previous_protocol_connects_and_dispatches() {
    let (sock, shutdown, _host) = daemon(vec![answer("hi")]).await;
    let mut old = Conn::open(&sock, json!({"protocol_version": "0.15"})).await;
    let turn = dispatch(&mut old, "old", "hello").await;
    old.until("turn.completed", &turn).await;
    shutdown.cancel();
}

#[tokio::test]
async fn a_hello_below_0_15_is_refused() {
    let (sock, shutdown, _host) = daemon(vec![]).await;
    let (_, reply) = Conn::hello(&sock, json!({"protocol_version": "0.14"})).await;
    assert!(reply.is_err(), "{reply:?}");
    shutdown.cancel();
}

#[tokio::test]
async fn the_principal_of_a_request_is_stored_with_its_answer_and_message() {
    let (sock, shutdown, host) = daemon(vec![pay(), answer("paid")]).await;
    pump(host);
    let mut gw = Conn::open(&sock, json!({"label": "gateway"})).await;
    gw.rpc_as(
        "alice",
        "instance.dispatch",
        json!({"instance_id": inst("a"), "port_id": "chat", "payload": {"text": "pay"}}),
    )
    .await
    .unwrap();
    let iid = suspended(&mut gw, "a").await;
    let resumed = gw
        .rpc_as(
            "alice",
            "instance.resume",
            json!({"instance_id": inst("a"), "interaction_id": iid, "decision": {"kind": "approve"}}),
        )
        .await
        .unwrap();
    assert!(resumed["turn_id"].as_str().is_some());
    let events = finished(&mut gw, "a", 1).await;
    let answered: Vec<&Value> = events["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["type"] == "interaction.answered")
        .collect();
    assert_eq!(answered.len(), 1);
    assert_eq!(answered[0]["data"]["principal"], "alice");
    assert_eq!(answered[0]["data"]["by"], "gateway");
    let history = gw
        .rpc("instance.history", json!({"instance_id": inst("a")}))
        .await
        .unwrap();
    let principals: Vec<&Value> = history["entries"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|e| e.get("principal"))
        .collect();
    assert_eq!(principals, [&json!("alice"), &json!("alice")]);
    shutdown.cancel();
}

#[tokio::test]
async fn a_principal_is_refused_when_empty_or_not_a_string() {
    let (sock, shutdown, _host) = daemon(vec![]).await;
    let mut gw = Conn::open(&sock, json!({})).await;
    let err = gw.rpc_as("", "daemon.stats", json!({})).await.unwrap_err();
    assert_eq!(err.code, -32602);
    shutdown.cancel();
}

const SCOPE_NEUTRAL: &[&str] = &[
    "host.hello",
    "daemon.health",
    "daemon.stats",
    "registry.list",
    "instance.list",
    "instance.unsubscribe",
];

const SCOPED_BY_OWNER: &[&str] = &["artifact.get"];

#[tokio::test]
async fn a_scoped_client_is_refused_every_method_outside_its_scope() {
    let (sock, shutdown, mut host) = daemon(vec![answer("hi")]).await;
    dispatch(&mut host, "bob", "hi").await;
    finished(&mut host, "bob", 1).await;
    let mut scoped = Conn::open(&sock, json!({"scope": {"keys": ["alice"]}})).await;
    let target = json!({
        "instance_id": inst("bob"),
        "template_id": AGENT,
        "key": "bob",
        "user_id": "bob",
        "port_id": "chat",
        "payload": {"text": "x"},
        "interaction_id": "i",
        "decision": {"kind": "approve"},
        "text": "x",
    });
    for spec in METHODS {
        if SCOPE_NEUTRAL.contains(&spec.name) || SCOPED_BY_OWNER.contains(&spec.name) {
            continue;
        }
        if !allows_role(PeerRole::Client, spec.name, &target) {
            let err = scoped.rpc(spec.name, target.clone()).await.unwrap_err();
            assert_eq!(err.code, ROLE_FORBIDDEN_CODE, "{}", spec.name);
            continue;
        }
        let err = scoped.rpc(spec.name, target.clone()).await.unwrap_err();
        assert_eq!(err.code, OUT_OF_SCOPE_CODE, "{}: {err:?}", spec.name);
    }
    let listed = scoped
        .rpc("instance.list", json!({"template_id": AGENT}))
        .await
        .unwrap();
    assert_eq!(listed["instances"], json!([]));
    shutdown.cancel();
}

#[tokio::test]
async fn a_scoped_client_cannot_name_another_key_through_a_second_param() {
    let (sock, shutdown, mut host) = daemon(vec![answer("hi")]).await;
    dispatch(&mut host, "bob", "hi").await;
    finished(&mut host, "bob", 1).await;
    let mut scoped = Conn::open(&sock, json!({"scope": {"keys": ["alice"]}})).await;
    let rest = json!({
        "user_id": "bob",
        "port_id": "chat",
        "payload": {"text": "x"},
        "interaction_id": "i",
        "subagent_id": "s",
        "decision": {"kind": "approve"},
        "text": "x",
        "query": "x",
    });
    let with = |extra: Value| {
        let mut params = rest.clone();
        for (k, v) in extra.as_object().unwrap() {
            params[k] = v.clone();
        }
        params
    };
    let mixes = [
        with(json!({"instance_id": inst("alice"), "template_id": AGENT, "key": "bob"})),
        with(json!({"instance_id": inst("bob"), "template_id": AGENT, "key": "alice"})),
        with(json!({"instance_id": inst("alice"), "key": "bob"})),
        with(json!({"template_id": AGENT, "key": "alice", "target_instance_id": inst("bob")})),
    ];
    for spec in METHODS {
        if SCOPE_NEUTRAL.contains(&spec.name) || SCOPED_BY_OWNER.contains(&spec.name) {
            continue;
        }
        for params in &mixes {
            if !allows_role(PeerRole::Client, spec.name, params) {
                continue;
            }
            let err = scoped.rpc(spec.name, params.clone()).await.unwrap_err();
            assert!(
                err.code == OUT_OF_SCOPE_CODE || err.code == -32602,
                "{} {params}: {err:?}",
                spec.name
            );
        }
    }
    for (method, params) in [
        ("subagent.list", mixes[0].clone()),
        ("schedule.list", mixes[0].clone()),
        ("subagent.answer", mixes[0].clone()),
        ("instance.export", mixes[0].clone()),
        ("user.daily_spend", mixes[2].clone()),
        ("trace.query", json!({"key": "alice"})),
        (
            "metrics.summary",
            json!({"template_id": AGENT, "key": "alice"}),
        ),
        ("subagent.list", mixes[3].clone()),
    ] {
        let err = scoped.rpc(method, params.clone()).await.unwrap_err();
        assert!(
            err.code == OUT_OF_SCOPE_CODE || err.code == -32602,
            "{method} {params}: {err:?}"
        );
    }
    let mut open = Conn::open(&sock, json!({})).await;
    let err = open
        .rpc("subagent.list", mixes[0].clone())
        .await
        .unwrap_err();
    assert_eq!(err.code, -32602);
    let err = open
        .rpc(
            "trace.query",
            json!({"instance_id": inst("alice"), "since_ms": "x"}),
        )
        .await
        .unwrap_err();
    assert_eq!(err.code, -32602);
    scoped
        .rpc(
            "subagent.list",
            json!({"template_id": AGENT, "key": "alice"}),
        )
        .await
        .unwrap();
    scoped
        .rpc("user.daily_spend", json!({"key": "alice"}))
        .await
        .unwrap();
    scoped
        .rpc("trace.query", json!({"instance_id": inst("alice")}))
        .await
        .unwrap();
    shutdown.cancel();
}

#[tokio::test]
async fn a_second_hello_is_refused_and_the_scope_stays() {
    let (sock, shutdown, mut host) = daemon(vec![answer("hi")]).await;
    dispatch(&mut host, "bob", "hi").await;
    finished(&mut host, "bob", 1).await;
    let mut scoped = Conn::open(&sock, json!({"scope": {"keys": ["alice"]}})).await;
    let err = scoped
        .rpc(
            "host.hello",
            json!({
                "protocol_version": borrild::wire::PROTOCOL_VERSION,
                "host_id": "again",
                "role": "client",
            }),
        )
        .await
        .unwrap_err();
    assert_eq!(err.code, -32600, "{err:?}");
    let err = scoped
        .rpc("instance.inspect", json!({"instance_id": inst("bob")}))
        .await
        .unwrap_err();
    assert_eq!(err.code, OUT_OF_SCOPE_CODE);
    let (mut retry, first) = Conn::hello(&sock, json!({"protocol_version": "0.1"})).await;
    assert!(first.is_err());
    retry
        .rpc(
            "host.hello",
            json!({
                "protocol_version": borrild::wire::PROTOCOL_VERSION,
                "host_id": "retry",
                "role": "client",
            }),
        )
        .await
        .unwrap();
    shutdown.cancel();
}

#[tokio::test]
async fn a_scope_must_be_non_empty_and_is_refused_on_a_host() {
    let (sock, shutdown, _host) = daemon(vec![]).await;
    for scope in [
        json!({"keys": []}),
        json!({"keys": [""]}),
        json!({"key_prefix": ""}),
    ] {
        let (_, reply) = Conn::hello(&sock, json!({"scope": scope})).await;
        assert_eq!(reply.unwrap_err().code, -32602, "{scope}");
    }
    let (_, reply) = Conn::hello(
        &sock,
        json!({"role": "host", "takeover": true, "scope": {"keys": ["a"]}}),
    )
    .await;
    assert_eq!(reply.unwrap_err().code, -32602);
    shutdown.cancel();
}

#[tokio::test]
async fn a_principal_with_a_control_character_is_refused() {
    let (sock, shutdown, _host) = daemon(vec![]).await;
    let mut gw = Conn::open(&sock, json!({})).await;
    for bad in ["a\nb", "a\u{0}", "\u{7f}", "a\u{85}"] {
        let err = gw.rpc_as(bad, "daemon.stats", json!({})).await.unwrap_err();
        assert_eq!(err.code, -32602, "{bad:?}");
    }
    gw.rpc_as("alice é", "daemon.stats", json!({}))
        .await
        .unwrap();
    shutdown.cancel();
}

#[tokio::test]
async fn a_subagent_resolves_to_its_root_sessions_key_for_scope() {
    let store = Arc::new(SqliteStore::open_in_memory().unwrap());
    for (subagent_id, root) in [("sub_alice", "alice"), ("sub_bob", "bob")] {
        store
            .claim_and_hydrate(&InstanceId::new(AGENT, root), "boot", 1, 1)
            .await
            .unwrap();
        store
            .create_subagent(
                &SubagentRecord {
                    subagent_id: subagent_id.into(),
                    template_id: AGENT.into(),
                    parent_id: inst(root),
                    root_id: inst(root),
                    parent_turn_id: "t1".into(),
                    parent_call_id: Some("c1".into()),
                    depth: 1,
                    port_id: "chat".into(),
                    task: json!("dig"),
                    warm_fork: false,
                    allowed_tools: None,
                    max_steps: 4,
                    max_depth: 3,
                    prompt_cache_key: format!("{AGENT}:{subagent_id}"),
                    seed_seq: 0,
                    status: SubagentStatus::Stopped,
                    outcome: None,
                    runs: 0,
                    created_at_ms: 1,
                    updated_at_ms: 1,
                },
                &SubagentSeed::default(),
            )
            .await
            .unwrap();
    }
    let (sock, shutdown, _host) = daemon_on(store, vec![]).await;
    let mut alice = Conn::open(&sock, json!({"scope": {"keys": ["alice"]}})).await;
    alice
        .rpc(
            "instance.inspect",
            json!({"instance_id": inst("sub_alice")}),
        )
        .await
        .unwrap();
    let err = alice
        .rpc("instance.inspect", json!({"instance_id": inst("sub_bob")}))
        .await
        .unwrap_err();
    assert_eq!(err.code, OUT_OF_SCOPE_CODE);
    assert_eq!(err.data.unwrap()["instance_id"], inst("sub_bob"));
    shutdown.cancel();
}

#[tokio::test]
async fn artifact_get_is_refused_for_another_keys_artifact() {
    let store = Arc::new(SqliteStore::open_in_memory().unwrap());
    for (artifact_id, key) in [("art_alice", "alice"), ("art_bob", "bob")] {
        store
            .store_artifact(&ArtifactRecord {
                artifact_id: artifact_id.into(),
                instance_id: inst(key),
                turn_id: "t1".into(),
                bookmark_key: None,
                content_type: "application/json".into(),
                byte_len: 2,
                sha256: "x".into(),
                content: "{}".into(),
                created_at_ms: 1,
                trusted: true,
            })
            .await
            .unwrap();
    }
    let (sock, shutdown, _host) = daemon_on(store, vec![]).await;
    let mut alice = Conn::open(&sock, json!({"scope": {"key_prefix": "ali"}})).await;
    let mine = alice
        .rpc("artifact.get", json!({"artifact_id": "art_alice"}))
        .await
        .unwrap();
    assert_eq!(mine["found"], true);
    let err = alice
        .rpc("artifact.get", json!({"artifact_id": "art_bob"}))
        .await
        .unwrap_err();
    assert_eq!(err.code, OUT_OF_SCOPE_CODE);
    shutdown.cancel();
}

#[tokio::test]
async fn a_scoped_client_issues_and_revokes_tokens_only_for_its_own_keys() {
    let (sock, shutdown, mut host) = daemon(vec![]).await;
    let bob = json!({"template_id": AGENT, "key": "bob"});
    let alice = json!({"template_id": AGENT, "key": "alice"});
    let bobs = host.rpc("client_token.issue", bob.clone()).await.unwrap();
    let mut scoped = Conn::open(&sock, json!({"scope": {"keys": ["alice"]}})).await;
    for method in [
        "client_token.issue",
        "client_token.list",
        "client_token.revoke",
    ] {
        let err = scoped.rpc(method, bob.clone()).await.unwrap_err();
        assert_eq!(err.code, OUT_OF_SCOPE_CODE, "{method}: {err:?}");
    }
    scoped
        .rpc_as("al@example.com", "client_token.issue", alice.clone())
        .await
        .unwrap();
    let listed = scoped
        .rpc("client_token.list", alice.clone())
        .await
        .unwrap();
    assert_eq!(listed["tokens"][0]["principal"], "al@example.com");
    let mut foreign = alice.clone();
    foreign["token_id"] = bobs["token_id"].clone();
    let revoked = scoped.rpc("client_token.revoke", foreign).await.unwrap();
    assert_eq!(revoked["revoked"], 0);
    let revoked = scoped.rpc("client_token.revoke", alice).await.unwrap();
    assert_eq!(revoked["revoked"], 1);
    let left = host.rpc("client_token.list", bob).await.unwrap();
    assert_eq!(left["tokens"][0]["token_id"], bobs["token_id"]);
    shutdown.cancel();
}

#[tokio::test]
async fn a_scoped_client_cannot_answer_or_cancel_another_keys_turn_through_its_own_session() {
    let (sock, shutdown, mut host) = daemon(vec![answer("hi"), pay(), answer("paid")]).await;
    dispatch(&mut host, "alice", "hi").await;
    finished(&mut host, "alice", 1).await;
    let turn = dispatch(&mut host, "bob", "pay").await;
    let interaction = suspended(&mut host, "bob").await;
    let mut alice = Conn::open(&sock, json!({"scope": {"keys": ["alice"]}})).await;

    for (method, params) in [
        (
            "instance.resume",
            json!({"instance_id": inst("bob"), "interaction_id": interaction, "decision": {"kind": "approve"}}),
        ),
        (
            "instance.cancel",
            json!({"instance_id": inst("bob"), "turn_id": turn}),
        ),
    ] {
        let err = alice.rpc(method, params).await.unwrap_err();
        assert_eq!(err.code, OUT_OF_SCOPE_CODE, "{method}: {err:?}");
    }
    let err = alice
        .rpc(
            "instance.resume",
            json!({"instance_id": inst("alice"), "interaction_id": interaction, "decision": {"kind": "approve"}}),
        )
        .await
        .unwrap_err();
    assert_eq!(err.code, INTERACTION_NOT_PENDING_CODE, "{err:?}");
    let cancelled = alice
        .rpc(
            "instance.cancel",
            json!({"instance_id": inst("alice"), "turn_id": turn}),
        )
        .await
        .unwrap();
    assert_eq!(cancelled["cancelled"], false);
    assert_eq!(suspended(&mut host, "bob").await, interaction);
    shutdown.cancel();
}

#[tokio::test]
async fn a_scope_is_refused_below_0_16_and_echoed_from_it() {
    let (sock, shutdown, _host) = daemon(vec![]).await;
    let (_, old) = Conn::hello(
        &sock,
        json!({"protocol_version": "0.15", "scope": {"keys": ["a"]}}),
    )
    .await;
    assert_eq!(old.unwrap_err().code, -32602);
    let (_, new) = Conn::hello(&sock, json!({"scope": {"key_prefix": "u-"}})).await;
    assert_eq!(new.unwrap()["scope"], json!({"key_prefix": "u-"}));
    shutdown.cancel();
}

#[tokio::test]
async fn instance_list_filters_by_key() {
    let (sock, shutdown, _host) = daemon(vec![pay(), pay()]).await;
    let mut gw = Conn::open(&sock, json!({})).await;
    dispatch(&mut gw, "alice", "pay").await;
    dispatch(&mut gw, "bob", "pay").await;
    suspended(&mut gw, "alice").await;
    suspended(&mut gw, "bob").await;
    let listed = gw
        .rpc(
            "instance.list",
            json!({"template_id": AGENT, "lifecycle": "suspended", "key": "alice"}),
        )
        .await
        .unwrap();
    let ids: Vec<&Value> = listed["instances"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| &i["instance_id"])
        .collect();
    assert_eq!(ids, [&json!(inst("alice"))]);
    shutdown.cancel();
}

#[tokio::test]
async fn answer_and_role_failures_have_distinct_codes() {
    let (sock, shutdown, host) = daemon(vec![pay(), answer("paid")]).await;
    pump(host);
    let mut gw = Conn::open(&sock, json!({})).await;
    dispatch(&mut gw, "a", "pay").await;
    let iid = suspended(&mut gw, "a").await;
    let approve = json!({"kind": "approve"});
    for (target, interaction) in [(inst("a"), "bogus".to_string()), (inst("b"), iid.clone())] {
        let err = gw
            .rpc(
                "instance.resume",
                json!({"instance_id": target, "interaction_id": interaction, "decision": approve}),
            )
            .await
            .unwrap_err();
        assert_eq!(err.code, INTERACTION_NOT_PENDING_CODE);
    }
    let params = json!({"instance_id": inst("a"), "interaction_id": iid, "decision": approve});
    let first = gw
        .rpc_as("alice", "instance.resume", params.clone())
        .await
        .unwrap();
    let err = gw.rpc("instance.resume", params).await.unwrap_err();
    assert_eq!(err.code, ALREADY_ANSWERED_CODE);
    let data = err.data.unwrap();
    assert_eq!(data["principal"], "alice");
    assert_eq!(data["turn_id"], first["turn_id"]);
    let mut observer = Conn::open(&sock, json!({"role": "observer"})).await;
    let err = observer
        .rpc("instance.cancel", json!({"instance_id": inst("a")}))
        .await
        .unwrap_err();
    assert_eq!(err.code, ROLE_FORBIDDEN_CODE);
    shutdown.cancel();
}

#[tokio::test]
async fn a_cursor_past_the_head_is_refused() {
    let (sock, shutdown, _host) = daemon(vec![answer("hi")]).await;
    let mut gw = Conn::open(&sock, json!({})).await;
    dispatch(&mut gw, "a", "hi").await;
    let events = finished(&mut gw, "a", 1).await;
    let head = events["latest_seq"].as_u64().unwrap();
    assert_eq!(events["oldest_seq"], json!(head));
    let err = gw
        .rpc(
            "instance.events_since",
            json!({"instance_id": inst("a"), "after_seq": head + 1}),
        )
        .await
        .unwrap_err();
    assert_eq!(err.code, CURSOR_INVALID_CODE);
    assert_eq!(err.data.unwrap()["latest_seq"], json!(head));
    let at_head = gw
        .rpc(
            "instance.events_since",
            json!({"instance_id": inst("a"), "after_seq": head}),
        )
        .await
        .unwrap();
    assert_eq!(at_head["events"], json!([]));
    assert_eq!(at_head["latest_seq"], json!(head));
    shutdown.cancel();
}

#[tokio::test]
async fn a_cursor_no_store_can_hold_is_answered_and_matches_nothing() {
    let (sock, shutdown, _host) = daemon(vec![answer("hi")]).await;
    let mut gw = Conn::open(&sock, json!({})).await;
    dispatch(&mut gw, "a", "hi").await;
    finished(&mut gw, "a", 1).await;
    let mut old = Conn::open(&sock, json!({"protocol_version": "0.15"})).await;
    for after_seq in [u64::MAX, i64::MAX as u64 + 1] {
        let params = json!({"instance_id": inst("a"), "after_seq": after_seq});
        for method in ["instance.events_since", "instance.subscribe"] {
            let answered =
                tokio::time::timeout(Duration::from_secs(5), gw.rpc(method, params.clone()))
                    .await
                    .expect("a huge cursor must be answered");
            assert_eq!(answered.unwrap_err().code, CURSOR_INVALID_CODE);
        }
        let history = gw.rpc("instance.history", params.clone()).await.unwrap();
        assert_eq!(history["entries"], json!([]));
        let events = old.rpc("instance.events_since", params).await.unwrap();
        assert_eq!(events["events"], json!([]));
    }
    shutdown.cancel();
}

#[tokio::test]
async fn the_principal_of_an_edit_is_stored_with_the_new_message() {
    let (sock, shutdown, _host) = daemon(vec![answer("one"), answer("two")]).await;
    let mut gw = Conn::open(&sock, json!({"label": "gateway"})).await;
    let turn = dispatch(&mut gw, "a", "first").await;
    finished(&mut gw, "a", 1).await;
    gw.rpc_as(
        "alice",
        "instance.edit",
        json!({
            "instance_id": inst("a"), "turn_id": turn, "port_id": "chat",
            "payload": {"text": "second"},
        }),
    )
    .await
    .unwrap();
    finished(&mut gw, "a", 2).await;
    let history = gw
        .rpc("instance.history", json!({"instance_id": inst("a")}))
        .await
        .unwrap();
    let principals: Vec<&Value> = history["entries"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|e| e.get("principal"))
        .collect();
    assert_eq!(principals, [&json!("alice")]);
    shutdown.cancel();
}

#[tokio::test]
async fn reaped_orphans_name_only_sessions_the_connection_may_see() {
    let store = Arc::new(SqliteStore::open_in_memory().unwrap());
    for key in ["alice", "bob"] {
        store
            .claim_and_hydrate(&InstanceId::new(AGENT, key), "old-boot", 1, 1)
            .await
            .unwrap();
    }
    let rt = BorrilRuntime::builder()
        .store(store)
        .provider(Arc::new(ScriptedProvider::new("scripted", vec![])))
        .build()
        .await
        .unwrap();
    let state = Arc::new(borrild::DaemonState::new(
        rt,
        vec![inst("alice"), inst("bob")],
    ));
    let sock: PathBuf =
        std::env::temp_dir().join(format!("borrild_orphan_{}.sock", Uuid::new_v4().simple()));
    let listener = tokio::net::UnixListener::bind(&sock).unwrap();
    let shutdown = CancellationToken::new();
    tokio::spawn({
        let shutdown = shutdown.clone();
        async move {
            while let Ok((stream, _)) = listener.accept().await {
                let (reader, writer) = stream.into_split();
                tokio::spawn(borrild::serve_connection(
                    reader,
                    writer,
                    state.clone(),
                    shutdown.clone(),
                ));
            }
        }
    });

    let all = json!([inst("alice"), inst("bob")]);
    for (extra, visible) in [
        (json!({"role": "host"}), all.clone()),
        (json!({}), all),
        (
            json!({"scope": {"keys": ["alice"]}}),
            json!([inst("alice")]),
        ),
        (
            json!({"role": "observer", "scope": {"key_prefix": "team-"}}),
            json!([]),
        ),
    ] {
        let (mut conn, hello) = Conn::hello(&sock, extra).await;
        assert_eq!(hello.unwrap()["reaped_orphans"], visible);
        for method in ["daemon.stats", "daemon.health"] {
            let stats = conn.rpc(method, json!({})).await.unwrap();
            assert_eq!(stats["reaped_orphans"], visible, "{method}");
        }
    }

    let (reader, writer) = UnixStream::connect(&sock).await.unwrap().into_split();
    let mut stranger = Conn {
        reader,
        writer,
        next_id: 0,
        notes: Vec::new(),
    };
    let health = stranger.rpc("daemon.health", json!({})).await.unwrap();
    assert_eq!(health["status"], "ok");
    assert_eq!(health["reaped_orphans"], json!([]));
    shutdown.cancel();
    let _ = std::fs::remove_file(&sock);
}

async fn serve_empty_mcp(listener: tokio::net::TcpListener) {
    use tokio::io::AsyncReadExt;
    while let Ok((mut stream, _)) = listener.accept().await {
        let mut buf = Vec::new();
        let message: Value = loop {
            let mut chunk = [0u8; 4096];
            let read = stream.read(&mut chunk).await.unwrap_or(0);
            if read == 0 {
                break Value::Null;
            }
            buf.extend_from_slice(&chunk[..read]);
            if let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n")
                && let Ok(message) = serde_json::from_slice(&buf[end + 4..])
            {
                break message;
            }
        };
        let result = match message["method"].as_str() {
            Some("server/discover") => json!({
                "resultType": "complete",
                "supportedVersions": ["2026-07-28"],
                "capabilities": {"tools": {}},
                "ttlMs": 0,
                "cacheScope": "private",
            }),
            Some("tools/list") => json!({"tools": []}),
            _ => json!({}),
        };
        let (status, body) = match message.get("id") {
            Some(id) => (
                "200 OK",
                json!({"jsonrpc": "2.0", "id": id, "result": result}).to_string(),
            ),
            None => ("202 Accepted", String::new()),
        };
        let reply = format!(
            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\
             Connection: close\r\n\r\n{body}",
            body.len()
        );
        let _ = stream.write_all(reply.as_bytes()).await;
    }
}

#[tokio::test]
async fn registry_list_shows_url_credentials_only_to_a_host() {
    let (sock, shutdown, mut host) = daemon(vec![]).await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(serve_empty_mcp(listener));
    let mount_url = format!("http://user:pw@{addr}/mcp?api_key=s3cret");
    let base_url = "https://user:pw@models.example.com/v1?api_key=s3cret#part";
    host.rpc(
        "registry.register_mount",
        json!({"id": "web", "transport": "http", "url": mount_url, "trust": "trusted"}),
    )
    .await
    .unwrap();
    host.rpc(
        "registry.register_provider",
        json!({"id": "own", "kind": "openai_compat", "base_url": base_url, "api_key": "k"}),
    )
    .await
    .unwrap();

    let listed = |registry: Value| {
        let provider = registry["providers"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["id"] == "own")
            .unwrap()["base_url"]
            .clone();
        (registry["mounts"][0]["target"].clone(), provider)
    };
    let full = host.rpc("registry.list", json!({})).await.unwrap();
    assert_eq!(listed(full), (json!(mount_url), json!(base_url)));
    for role in ["client", "observer"] {
        let mut conn = Conn::open(&sock, json!({"role": role})).await;
        let shown = conn.rpc("registry.list", json!({})).await.unwrap();
        assert!(!shown.to_string().contains("s3cret"), "{role}");
        assert_eq!(
            listed(shown),
            (
                json!(format!("http://{addr}")),
                json!("https://models.example.com")
            )
        );
    }
    server.abort();
    shutdown.cancel();
}

#[tokio::test]
async fn a_mount_that_never_answers_does_not_block_the_registry_or_health() {
    let (sock, shutdown, mut host) = daemon(vec![]).await;
    let mount = host
        .send_raw(json!({
            "method": "registry.register_mount",
            "params": {
                "id": "slow", "transport": "stdio", "command": "sleep", "args": ["100"],
                "trust": "trusted", "timeout_secs": 4,
            },
        }))
        .await;
    let started = std::time::Instant::now();
    tokio::time::sleep(Duration::from_millis(300)).await;
    let mut other = Conn::open(&sock, json!({})).await;
    for method in ["daemon.health", "registry.list"] {
        tokio::time::timeout(Duration::from_secs(2), other.rpc(method, json!({})))
            .await
            .unwrap_or_else(|_| panic!("{method} waits for the mount"))
            .unwrap();
    }
    let refused = host.reply(mount).await.unwrap_err();
    assert!(
        started.elapsed() > Duration::from_secs(3),
        "the mount must still be connecting while the others answer: {refused:?}"
    );
    shutdown.cancel();
}

#[tokio::test]
async fn seqs_stay_monotonic_across_erasure_and_old_cursors_expire() {
    let (_sock, shutdown, mut host) = daemon(vec![answer("one"), answer("two")]).await;
    dispatch(&mut host, "a", "one").await;
    let before = finished(&mut host, "a", 1).await;
    let old_head = before["latest_seq"].as_u64().unwrap();
    host.rpc("instance.delete", json!({"template_id": AGENT, "key": "a"}))
        .await
        .unwrap();
    dispatch(&mut host, "a", "two").await;
    let after = finished(&mut host, "a", 1).await;
    let first_new = after["events"][0]["event_seq"].as_u64().unwrap();
    assert!(first_new > old_head);
    let err = host
        .rpc(
            "instance.events_since",
            json!({"instance_id": inst("a"), "after_seq": old_head}),
        )
        .await
        .unwrap_err();
    assert_eq!(err.code, CURSOR_EXPIRED_CODE);
    shutdown.cancel();
}

#[tokio::test]
async fn a_reused_idempotency_key_is_its_own_error() {
    let (sock, shutdown, _host) = daemon(vec![answer("a"), answer("b")]).await;
    let mut gw = Conn::open(&sock, json!({})).await;
    let send = |text: &str| json!({"instance_id": inst("k"), "port_id": "chat", "payload": {"text": text}, "idempotency_key": "z"});
    let first = gw.rpc("instance.dispatch", send("a")).await.unwrap();
    let err = gw.rpc("instance.dispatch", send("b")).await.unwrap_err();
    assert_eq!(err.code, IDEMPOTENCY_CONFLICT_CODE);
    assert_eq!(err.data.unwrap()["turn_id"], first["turn_id"]);
    shutdown.cancel();
}

async fn flood(gw: Conn) -> Vec<RpcError> {
    let Conn {
        mut reader,
        mut writer,
        ..
    } = gw;
    let total = 300;
    tokio::spawn(async move {
        for i in 0..total {
            let frame = json!({
                "jsonrpc": "2.0",
                "id": i,
                "method": "instance.dispatch",
                "params": {"instance_id": inst(&format!("o{i}")), "port_id": "chat", "payload": {"text": "hi"}},
            });
            let body = serde_json::to_vec(&frame).unwrap();
            writer
                .write_all(&(body.len() as u32).to_be_bytes())
                .await
                .unwrap();
            writer.write_all(&body).await.unwrap();
        }
        writer.flush().await.unwrap();
        tokio::time::sleep(Duration::from_secs(60)).await;
    });
    let mut errors = Vec::new();
    let mut replies = 0;
    while replies < total {
        if let WireFrame::Response { result, .. } = read_frame(&mut reader).await.unwrap() {
            replies += 1;
            if let Err(err) = result {
                errors.push(err);
            }
        }
    }
    errors
}

#[tokio::test]
async fn overload_has_its_own_retryable_code() {
    let (sock, shutdown, _host) = daemon(vec![answer("x"); 400]).await;
    let errors = flood(Conn::open(&sock, json!({})).await).await;
    assert!(!errors.is_empty());
    for err in errors {
        assert_eq!(err.code, OVERLOADED_CODE, "{err:?}");
        let data = err.data.unwrap();
        assert!(data["retry_after_ms"].as_u64().unwrap() > 0);
        assert!(data["max_inflight"].as_u64().is_some());
        assert!(data["max_queued"].as_u64().is_some());
    }
    shutdown.cancel();
}

#[tokio::test]
async fn a_0_15_client_keeps_the_previous_shapes_and_codes() {
    let (sock, shutdown, _host) = daemon(
        std::iter::once(answer("hi"))
            .chain(std::iter::repeat_n(answer("x"), 400))
            .collect(),
    )
    .await;
    let mut old = Conn::open(&sock, json!({"protocol_version": "0.15"})).await;
    let turn = dispatch(&mut old, "old", "hello").await;
    let done = old.until("turn.completed", &turn).await;
    assert!(done.get("durable").is_none(), "{done}");
    assert!(done["event_seq"].as_u64().unwrap() > 0);
    let started = old.until("turn.started", &turn).await;
    assert!(started.get("durable").is_none(), "{started}");
    assert!(started.get("event_seq").is_some(), "{started}");
    let page = old
        .rpc("instance.events_since", json!({"instance_id": inst("old")}))
        .await
        .unwrap();
    let record = &page["events"][0];
    assert!(record["event"].get("TurnFinished").is_some(), "{record}");
    assert!(record.get("type").is_none());
    let past = old
        .rpc(
            "instance.events_since",
            json!({"instance_id": inst("old"), "after_seq": 1_000_000}),
        )
        .await
        .unwrap();
    assert_eq!(past["latest_seq"], 1_000_000);
    assert!(past.get("oldest_seq").is_none());
    let errors = flood(Conn::open(&sock, json!({"protocol_version": "0.15"})).await).await;
    assert!(!errors.is_empty());
    assert!(errors.iter().all(|e| e.code == -32603), "{errors:?}");
    shutdown.cancel();
}

#[tokio::test]
async fn a_0_15_client_keeps_the_previous_answer_role_and_history_shapes() {
    let (sock, shutdown, host) = daemon(vec![pay(), answer("paid")]).await;
    pump(host);
    let (mut old, hello) = Conn::hello(&sock, json!({"protocol_version": "0.15"})).await;
    let capabilities = &hello.unwrap()["capabilities"];
    assert!(capabilities.get("principal").is_none(), "{capabilities}");
    assert!(capabilities.get("scope").is_none(), "{capabilities}");
    assert!(
        capabilities.get("client_tokens").is_none(),
        "{capabilities}"
    );
    let (_, current) = Conn::hello(&sock, json!({})).await;
    let current = &current.unwrap()["capabilities"];
    assert_eq!(current["scope"], true);
    assert_eq!(current["client_tokens"], true);

    let turn = old
        .rpc_as(
            "alice",
            "instance.dispatch",
            json!({"instance_id": inst("a"), "port_id": "chat", "payload": {"text": "pay"}}),
        )
        .await
        .unwrap()["turn_id"]
        .as_str()
        .unwrap()
        .to_string();
    let iid = suspended(&mut old, "a").await;
    let params =
        json!({"instance_id": inst("a"), "interaction_id": iid, "decision": {"kind": "approve"}});
    let resumed = old
        .rpc_as("alice", "instance.resume", params.clone())
        .await
        .unwrap();
    assert_eq!(resumed, json!({"ok": true, "turn_id": turn}));
    let second = old.rpc("instance.resume", params).await.unwrap_err();
    assert_eq!(second.code, RpcError::validation("").code);
    let stale = old
        .rpc(
            "instance.resume",
            json!({"instance_id": inst("a"), "interaction_id": "nope", "decision": {"kind": "approve"}}),
        )
        .await
        .unwrap_err();
    assert_eq!(stale.code, RpcError::validation("").code);
    old.until("turn.completed", &turn).await;

    let cancelled = old
        .rpc("instance.cancel", json!({"instance_id": inst("a")}))
        .await
        .unwrap();
    assert!(cancelled.get("status").is_some(), "{cancelled}");
    assert!(cancelled.get("cancelled").is_none(), "{cancelled}");
    let steered = old
        .rpc(
            "instance.steer",
            json!({"instance_id": inst("a"), "content": "x"}),
        )
        .await
        .unwrap();
    assert_eq!(steered, json!({"action": "not_applied", "applied": false}));

    let history = old
        .rpc("instance.history", json!({"instance_id": inst("a")}))
        .await
        .unwrap();
    assert!(!history["entries"].as_array().unwrap().is_empty());
    assert!(!history.to_string().contains("principal"), "{history}");
    let mut gw = Conn::open(&sock, json!({})).await;
    let current = gw
        .rpc("instance.history", json!({"instance_id": inst("a")}))
        .await
        .unwrap();
    assert!(
        current.to_string().contains("\"principal\":\"alice\""),
        "{current}"
    );

    let subscribed = old
        .rpc(
            "instance.subscribe",
            json!({"instance_id": inst("a"), "after_seq": 0}),
        )
        .await
        .unwrap();
    assert!(subscribed.get("oldest_seq").is_none(), "{subscribed}");
    assert!(subscribed.get("active_turn").is_none(), "{subscribed}");

    let mut observer = Conn::open(
        &sock,
        json!({"protocol_version": "0.15", "role": "observer"}),
    )
    .await;
    let refused = observer
        .rpc("instance.cancel", json!({"instance_id": inst("a")}))
        .await
        .unwrap_err();
    assert_eq!(refused.code, RpcError::validation("").code);
    assert_ne!(refused.code, ROLE_FORBIDDEN_CODE);
    shutdown.cancel();
}

#[tokio::test]
async fn a_0_15_watcher_sees_no_principal_and_a_host_source() {
    let (sock, shutdown, host) = daemon(vec![pay(), answer("paid")]).await;
    pump(host);
    let mut old = Conn::open(
        &sock,
        json!({"protocol_version": "0.15", "label": "gateway"}),
    )
    .await;
    old.rpc("instance.watch", json!({"instance_id": inst("a")}))
        .await
        .unwrap();
    let turn = old
        .rpc_as(
            "alice",
            "instance.dispatch",
            json!({"instance_id": inst("a"), "port_id": "chat", "payload": {"text": "pay"}}),
        )
        .await
        .unwrap()["turn_id"]
        .as_str()
        .unwrap()
        .to_string();
    let iid = suspended(&mut old, "a").await;
    old.rpc_as(
        "alice",
        "instance.resume",
        json!({"instance_id": inst("a"), "interaction_id": iid, "decision": {"kind": "approve"}}),
    )
    .await
    .unwrap();
    old.until("turn.completed", &turn).await;
    let watched = |kind: &str| -> Vec<Value> {
        old.notes
            .iter()
            .filter(|(m, p)| m == "agent.event" && p["event"]["type"] == kind)
            .map(|(_, p)| p["event"].clone())
            .collect()
    };
    let users = watched("user_message");
    assert_eq!(users[0]["source"], json!({"kind": "host", "by": "gateway"}));
    let answers = watched("interaction_answered");
    assert_eq!(answers.len(), 1, "{answers:?}");
    assert!(answers[0].get("principal").is_none(), "{}", answers[0]);
    assert!(
        old.notes.iter().all(|(m, _)| m != "interaction.answered"),
        "{:?}",
        old.notes
    );
    let page = old
        .rpc("instance.events_since", json!({"instance_id": inst("a")}))
        .await
        .unwrap();
    assert!(!page.to_string().contains("InteractionAnswered"), "{page}");
    shutdown.cancel();
}

#[tokio::test]
async fn durable_events_use_the_notification_vocabulary() {
    let (sock, shutdown, _host) = daemon(vec![answer("hi")]).await;
    let mut gw = Conn::open(&sock, json!({})).await;
    dispatch(&mut gw, "a", "hi").await;
    let events = finished(&mut gw, "a", 1).await;
    let record = &events["events"][0];
    assert_eq!(record["type"], "turn.completed");
    assert_eq!(record["durable"], true);
    assert!(record["event_seq"].as_u64().is_some());
    shutdown.cancel();
}

fn schema_branch<'a>(schema: &'a Value, kind: &str) -> &'a Value {
    schema["oneOf"]
        .as_array()
        .unwrap()
        .iter()
        .find(|branch| {
            let t = &branch["properties"]["type"];
            t["const"] == kind
                || t["enum"]
                    .as_array()
                    .is_some_and(|e| e.contains(&json!(kind)))
        })
        .unwrap_or_else(|| panic!("no schema branch for {kind}"))
}

fn assert_required(object: &Value, schema: &Value) {
    for key in schema["required"].as_array().into_iter().flatten() {
        let key = key.as_str().unwrap();
        assert!(object.get(key).is_some(), "{key} missing from {object}");
    }
}

#[tokio::test]
async fn durable_records_match_their_schema() {
    let schema: Value =
        serde_json::from_str(include_str!("../../schema/durable-event.schema.json")).unwrap();
    let refused = vec![ProviderEvent::Error(ProviderError::InvalidRequest {
        detail: "refused".into(),
    })];
    let (sock, shutdown, host) = daemon(vec![answer("hi"), pay(), answer("paid"), refused]).await;
    pump(host);
    let mut gw = Conn::open(&sock, json!({})).await;
    dispatch(&mut gw, "a", "hi").await;
    finished(&mut gw, "a", 1).await;
    dispatch(&mut gw, "a", "pay").await;
    let iid = suspended(&mut gw, "a").await;
    gw.rpc_as(
        "alice",
        "instance.resume",
        json!({"instance_id": inst("a"), "interaction_id": iid, "decision": {"kind": "approve"}, "idempotency_key": "r1"}),
    )
    .await
    .unwrap();
    finished(&mut gw, "a", 2).await;
    gw.rpc("instance.undo", json!({"instance_id": inst("a")}))
        .await
        .unwrap();
    gw.rpc("instance.redo", json!({"instance_id": inst("a")}))
        .await
        .unwrap();
    let failing = dispatch(&mut gw, "a", "refused").await;
    let mut events = Value::Null;
    for _ in 0..400 {
        events = gw
            .rpc("instance.events_since", json!({"instance_id": inst("a")}))
            .await
            .unwrap();
        if events["events"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["type"] == "turn.failed" && r["turn_id"] == json!(failing))
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let records = events["events"].as_array().unwrap();
    for kind in [
        "turn.suspended",
        "turn.failed",
        "turns.undone",
        "turns.redone",
    ] {
        assert!(
            records.iter().any(|r| r["type"] == kind),
            "{kind}: {records:?}"
        );
    }
    let answered = records
        .iter()
        .find(|r| r["type"] == "interaction.answered")
        .expect("the answer is stored");
    assert_eq!(answered["data"]["principal"], "alice");
    assert_eq!(answered["data"]["idempotency_key"], "r1");
    assert_eq!(answered["data"]["interaction_id"], json!(iid));
    assert_eq!(answered["data"]["turn_id"], answered["turn_id"]);
    let kinds = schema["properties"]["type"]["enum"].as_array().unwrap();
    for record in records {
        assert_required(record, &schema);
        assert!(kinds.contains(&record["type"]), "{record}");
        assert_eq!(record["durable"], true);
        let branch = schema_branch(&schema, record["type"].as_str().unwrap());
        assert_required(&record["data"], &branch["properties"]["data"]);
    }
    shutdown.cancel();
}

#[tokio::test]
async fn cancel_by_turn_id_reports_whether_it_cancelled() {
    let (sock, shutdown, _host) = daemon(vec![answer("hi")]).await;
    let mut gw = Conn::open(&sock, json!({})).await;
    let turn = dispatch(&mut gw, "a", "hi").await;
    finished(&mut gw, "a", 1).await;
    let res = gw
        .rpc(
            "instance.cancel",
            json!({"instance_id": inst("a"), "turn_id": turn}),
        )
        .await
        .unwrap();
    assert_eq!(res["cancelled"], false);
    assert_eq!(res["turn_id"], json!(turn));
    shutdown.cancel();
}

#[tokio::test]
async fn a_dispatch_without_a_stream_sends_no_turn_events_back() {
    let (sock, shutdown, _host) = daemon(vec![answer("hi")]).await;
    let mut gw = Conn::open(&sock, json!({})).await;
    let turn = dispatch(&mut gw, "a", "hi").await;
    finished(&mut gw, "a", 1).await;
    gw.rpc("daemon.stats", json!({})).await.unwrap();
    assert!(
        gw.notes.iter().all(|(_, p)| p["turn_id"] != json!(turn)),
        "{:?}",
        gw.notes
    );
    shutdown.cancel();
}

#[tokio::test]
async fn live_events_carry_no_event_seq() {
    let (sock, shutdown, _host) = daemon(vec![answer("hi")]).await;
    let mut gw = Conn::open(&sock, json!({})).await;
    gw.rpc(
        "instance.subscribe",
        json!({"instance_id": inst("a"), "after_seq": 0}),
    )
    .await
    .unwrap();
    let turn = dispatch(&mut gw, "a", "hi").await;
    gw.until("turn.completed", &turn).await;
    let started = gw.until("turn.started", &turn).await;
    assert_eq!(started["durable"], false);
    assert!(started.get("event_seq").is_none());
    let completed = gw.until("turn.completed", &turn).await;
    assert_eq!(completed["durable"], true);
    assert!(completed["event_seq"].as_u64().is_some());
    shutdown.cancel();
}

#[tokio::test]
async fn a_subscriber_sees_the_answer_as_a_durable_event_before_the_turn_ends() {
    let (sock, shutdown, host) = daemon(vec![pay(), answer("paid")]).await;
    pump(host);
    let mut gw = Conn::open(&sock, json!({"label": "gateway"})).await;
    gw.rpc(
        "instance.subscribe",
        json!({"instance_id": inst("a"), "after_seq": 0}),
    )
    .await
    .unwrap();
    let turn = dispatch(&mut gw, "a", "pay").await;
    let iid = suspended(&mut gw, "a").await;
    gw.rpc_as(
        "alice",
        "instance.resume",
        json!({"instance_id": inst("a"), "interaction_id": iid, "decision": {"kind": "approve"}}),
    )
    .await
    .unwrap();
    gw.until("turn.completed", &turn).await;
    let methods: Vec<&str> = gw
        .notes
        .iter()
        .filter(|(m, p)| {
            p["turn_id"] == json!(turn)
                && ["interaction.answered", "turn.completed"].contains(&m.as_str())
        })
        .map(|(m, _)| m.as_str())
        .collect();
    assert_eq!(methods, ["interaction.answered", "turn.completed"]);
    let answered = gw.until("interaction.answered", &turn).await;
    assert_eq!(answered["durable"], true);
    assert_eq!(answered["principal"], "alice");
    let completed = gw.until("turn.completed", &turn).await;
    assert!(answered["event_seq"].as_u64().unwrap() < completed["event_seq"].as_u64().unwrap());
    shutdown.cancel();
}

#[tokio::test]
async fn a_resume_retried_with_its_key_is_answered_once() {
    let (sock, shutdown, host) = daemon(vec![pay(), answer("paid")]).await;
    pump(host);
    let mut gw = Conn::open(&sock, json!({})).await;
    dispatch(&mut gw, "a", "pay").await;
    let iid = suspended(&mut gw, "a").await;
    let params = |key: &str| json!({"instance_id": inst("a"), "interaction_id": iid, "decision": {"kind": "approve"}, "idempotency_key": key});
    let first = gw.rpc("instance.resume", params("r1")).await.unwrap();
    let again = gw.rpc("instance.resume", params("r1")).await.unwrap();
    assert_eq!(first["turn_id"], again["turn_id"]);
    assert_eq!(again["replayed"], true);
    finished(&mut gw, "a", 1).await;
    let err = gw.rpc("instance.resume", params("r2")).await.unwrap_err();
    assert_eq!(err.code, ALREADY_ANSWERED_CODE);
    shutdown.cancel();
}

#[tokio::test]
async fn a_mid_turn_subscriber_gets_every_later_delta_once() {
    let slow_call = vec![
        ProviderEvent::ToolCallReady {
            index: 0,
            call_id: "c-slow".into(),
            name: "slow".into(),
            args: json!({}),
        },
        ProviderEvent::Completed {
            stop_reason: StopReason::ToolUse,
            usage: TokenUsage::default(),
        },
    ];
    let script = vec![
        answer("warm one"),
        answer("warm two"),
        answer("warm three"),
        slow_call,
        answer("AFTER TOOL TEXT"),
    ];
    let (sock, shutdown, mut host) = daemon(script).await;
    host.rpc(
        "registry.register_tool",
        json!({
            "name": "slow", "description": "Waits.",
            "params_schema": {"type": "object", "properties": {}},
            "concurrency": "exclusive", "trust": "trusted", "permission": "allow"
        }),
    )
    .await
    .unwrap();
    host.rpc(
        "template.upsert",
        json!({"id": AGENT, "model": "scripted/m", "tools": ["transfer", "slow"]}),
    )
    .await
    .unwrap();
    tokio::spawn(async move {
        while let Ok(frame) = read_frame(&mut host.reader).await {
            if let WireFrame::Request { id, method, .. } = frame
                && method == "host.invoke_tool"
            {
                tokio::time::sleep(Duration::from_millis(1500)).await;
                let reply = json!({"kind": "ok", "content": "done"});
                if write_frame(&mut host.writer, WireFrame::ok_response(id, reply))
                    .await
                    .is_err()
                {
                    return;
                }
            }
        }
    });
    let mut gw = Conn::open(&sock, json!({})).await;
    for (n, text) in ["one", "two", "three"].into_iter().enumerate() {
        dispatch(&mut gw, "a", text).await;
        finished(&mut gw, "a", n + 1).await;
    }
    let turn = dispatch(&mut gw, "a", "go").await;
    let mut tool_running = false;
    for _ in 0..200 {
        let res = gw
            .rpc("instance.inspect", json!({"instance_id": inst("a")}))
            .await
            .unwrap();
        if !res["instance"]["active_turn"]["tool"].is_null() {
            tool_running = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(tool_running, "the slow tool never started");

    let mut sub = Conn::open(&sock, json!({})).await;
    let head = finished(&mut sub, "a", 3).await["latest_seq"].clone();
    let reply = sub
        .rpc(
            "instance.subscribe",
            json!({"instance_id": inst("a"), "after_seq": head}),
        )
        .await
        .unwrap();
    let snapshot = &reply["active_turn"];
    assert_eq!(snapshot["turn_id"], json!(turn), "{reply}");
    let shown_seq = snapshot["stream_seq"].as_u64().unwrap();
    let mut seen = snapshot["text"].as_str().unwrap().to_string();
    sub.until("turn.completed", &turn).await;
    for (method, params) in &sub.notes {
        if method == "stream.delta"
            && params["turn_id"] == json!(turn)
            && params["stream_seq"].as_u64().unwrap() > shown_seq
        {
            seen.push_str(params["text_delta"].as_str().unwrap());
        }
    }
    assert_eq!(seen, "AFTER TOOL TEXT");
    shutdown.cancel();
}

#[tokio::test]
async fn a_resume_key_reused_with_another_decision_is_a_conflict() {
    let (sock, shutdown, host) = daemon(vec![pay(), answer("paid")]).await;
    pump(host);
    let mut gw = Conn::open(&sock, json!({})).await;
    dispatch(&mut gw, "a", "pay").await;
    let iid = suspended(&mut gw, "a").await;
    let params = |decision: Value| json!({"instance_id": inst("a"), "interaction_id": iid, "decision": decision, "idempotency_key": "w"});
    let first = gw
        .rpc("instance.resume", params(json!({"kind": "approve"})))
        .await
        .unwrap();
    let err = gw
        .rpc(
            "instance.resume",
            params(json!({"kind": "reject", "reason": "no", "source": "user"})),
        )
        .await
        .unwrap_err();
    assert_eq!(err.code, IDEMPOTENCY_CONFLICT_CODE);
    let data = err.data.unwrap();
    assert_eq!(data["idempotency_key"], "w");
    assert_eq!(data["turn_id"], first["turn_id"]);
    let again = gw
        .rpc("instance.resume", params(json!({"kind": "approve"})))
        .await
        .unwrap();
    assert_eq!(again["replayed"], true);
    shutdown.cancel();
}

#[tokio::test]
async fn an_old_answer_replays_after_a_restart_and_a_later_answer() {
    let dir = std::env::temp_dir().join(format!("borrild_answer_{}", Uuid::new_v4().simple()));
    std::fs::create_dir_all(&dir).unwrap();
    let db = dir.join("borril.db");
    let mut pay_again = pay();
    if let ProviderEvent::ToolCallReady { call_id, .. } = &mut pay_again[0] {
        *call_id = "c2".into();
    }
    let script = vec![pay(), answer("paid"), pay_again, answer("paid again")];
    let (sock, shutdown, host) =
        daemon_on(Arc::new(SqliteStore::open_file(&db).unwrap()), script).await;
    pump(host);
    let mut gw = Conn::open(&sock, json!({})).await;
    dispatch(&mut gw, "a", "pay").await;
    let first_iid = suspended(&mut gw, "a").await;
    let params = |iid: &str, key: &str| json!({"instance_id": inst("a"), "interaction_id": iid, "decision": {"kind": "approve"}, "idempotency_key": key});
    let won = gw
        .rpc("instance.resume", params(&first_iid, "k1"))
        .await
        .unwrap();
    finished(&mut gw, "a", 1).await;
    dispatch(&mut gw, "a", "pay again").await;
    let second_iid = suspended(&mut gw, "a").await;
    gw.rpc("instance.resume", params(&second_iid, "k2"))
        .await
        .unwrap();
    finished(&mut gw, "a", 2).await;
    shutdown.cancel();
    drop(gw);
    tokio::time::sleep(Duration::from_millis(200)).await;

    let (sock, shutdown, _host) =
        daemon_on(Arc::new(SqliteStore::open_file(&db).unwrap()), Vec::new()).await;
    let mut gw = Conn::open(&sock, json!({})).await;
    let replayed = gw
        .rpc("instance.resume", params(&first_iid, "k1"))
        .await
        .unwrap();
    assert_eq!(replayed["replayed"], true);
    assert_eq!(replayed["turn_id"], won["turn_id"]);
    let err = gw
        .rpc("instance.resume", params(&first_iid, "other"))
        .await
        .unwrap_err();
    assert_eq!(err.code, ALREADY_ANSWERED_CODE);
    shutdown.cancel();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_queued_message_under_a_colon_template_is_never_run_by_another_agent() {
    let dir = std::env::temp_dir().join(format!("borrild_colon_{}", Uuid::new_v4().simple()));
    std::fs::create_dir_all(&dir).unwrap();
    let db = dir.join("borril.db");
    let orphan = InstanceId::new("assistant:pro", "x");
    let envelope = Envelope {
        turn_id: "t-orphan".into(),
        port_id: "chat".into(),
        sender: SenderRef::Host,
        payload: json!({"text": "hello"}),
        attachments: Vec::new(),
        host_truth: None,
        timestamp_ms: 1,
        preamble: Vec::new(),
        provenance: Default::default(),
    };
    let store = SqliteStore::open_file(&db).unwrap();
    assert!(
        store
            .enqueue_mailbox(&orphan, &envelope, None)
            .await
            .is_err(),
        "a template id with a colon must be refused before it is stored"
    );
    drop(store);
    let _ = std::fs::remove_dir_all(dir);
}
