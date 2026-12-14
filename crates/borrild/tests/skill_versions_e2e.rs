use async_trait::async_trait;
use borril_kernel::{InstanceId, ProjectedBlock, ProjectedRequest, StopReason, TokenUsage};
use borril_providers::{
    ModelProvider, ProviderCapabilities, ProviderError, ProviderEvent, ProviderEventStream,
    ProviderSession, ScriptedProvider, SessionConfig,
};
use borril_runtime::{BorrilRuntime, OutputHygiene, SqliteStore};
use borrild::wire::{WireFrame, read_frame, write_frame};
use serde_json::{Value, json};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tokio::net::UnixStream;
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

struct Conn {
    reader: OwnedReadHalf,
    writer: OwnedWriteHalf,
    next_id: u64,
}

impl Conn {
    async fn rpc(&mut self, method: &str, params: Value) -> Result<Value, borrild::wire::RpcError> {
        self.next_id += 1;
        let id = self.next_id;
        write_frame(
            &mut self.writer,
            WireFrame::request(json!(id), method, params),
        )
        .await
        .unwrap();
        loop {
            match read_frame(&mut self.reader).await.unwrap() {
                WireFrame::Response { id: rid, result } if rid == json!(id) => return result,
                WireFrame::Notification { .. } => {}
                other => panic!("unexpected frame: {other:?}"),
            }
        }
    }

    async fn dispatch(&mut self, instance_id: &str, message: &str) -> String {
        let dispatched = self
            .rpc(
                "instance.dispatch",
                json!({"instance_id": instance_id, "port_id": "chat", "payload": {"message": message}}),
            )
            .await
            .unwrap();
        dispatched["turn_id"].as_str().unwrap().to_string()
    }

    async fn completed(&mut self, turn_id: &str) {
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                match read_frame(&mut self.reader).await.unwrap() {
                    WireFrame::Notification { method, params }
                        if method == "turn.completed" && params["turn_id"] == turn_id =>
                    {
                        return;
                    }
                    WireFrame::Notification { method, params } if method == "turn.failed" => {
                        panic!("turn failed: {params}");
                    }
                    _ => {}
                }
            }
        })
        .await
        .expect("turn completes");
    }

    async fn run(&mut self, instance_id: &str, message: &str) {
        let turn_id = self.dispatch(instance_id, message).await;
        self.completed(&turn_id).await;
    }

    async fn history(&mut self, instance_id: &str) -> Vec<String> {
        let reply = self
            .rpc(
                "instance.history",
                json!({"instance_id": instance_id, "limit": 1000}),
            )
            .await
            .unwrap();
        reply["entries"]
            .as_array()
            .unwrap()
            .iter()
            .map(Value::to_string)
            .collect()
    }
}

#[derive(Default)]
struct Gate {
    armed: AtomicBool,
    entered: Notify,
    release: Notify,
}

struct Gated {
    inner: Arc<ScriptedProvider>,
    gate: Arc<Gate>,
}

struct GatedSession {
    inner: Box<dyn ProviderSession>,
    gate: Arc<Gate>,
}

#[async_trait]
impl ModelProvider for Gated {
    fn id(&self) -> &str {
        "scripted"
    }

    fn capabilities(&self, model: &str) -> ProviderCapabilities {
        self.inner.capabilities(model)
    }

    async fn open_session(
        &self,
        config: SessionConfig,
    ) -> Result<Box<dyn ProviderSession>, ProviderError> {
        Ok(Box::new(GatedSession {
            inner: self.inner.open_session(config).await?,
            gate: self.gate.clone(),
        }))
    }
}

#[async_trait]
impl ProviderSession for GatedSession {
    async fn stream(
        &mut self,
        request: ProjectedRequest,
        cancel: CancellationToken,
    ) -> Result<ProviderEventStream, ProviderError> {
        if self.gate.armed.swap(false, Ordering::SeqCst) {
            self.gate.entered.notify_one();
            self.gate.release.notified().await;
        }
        self.inner.stream(request, cancel).await
    }

    async fn reset_continuation(&mut self, reason: &str) {
        self.inner.reset_continuation(reason).await;
    }
}

fn call(call_id: &str, name: &str, args: Value) -> Vec<ProviderEvent> {
    vec![
        ProviderEvent::ToolCallReady {
            index: 0,
            call_id: call_id.into(),
            name: name.into(),
            args,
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

fn tool_result(request: &ProjectedRequest, id: &str) -> Value {
    request
        .layer3_messages
        .iter()
        .flat_map(|m| m.blocks.iter())
        .find_map(|b| match b {
            ProjectedBlock::ToolResult {
                call_id, content, ..
            } if call_id == id => Some(content.clone()),
            _ => None,
        })
        .unwrap_or_else(|| panic!("no tool result for {id}"))
}

fn loaded(request: &ProjectedRequest, id: &str) -> String {
    let result = tool_result(request, id);
    let body = result["body_md"].as_str().unwrap();
    body.split("\n\n").next().unwrap().to_owned()
}

fn pinned(request: &ProjectedRequest) -> String {
    request.layer1_pinned_skills[0]
        .body_md
        .clone()
        .unwrap_or_default()
}

async fn start(scripted: Arc<ScriptedProvider>, gate: Arc<Gate>) -> (BorrilRuntime, Conn) {
    let rt = BorrilRuntime::new(
        Arc::new(SqliteStore::open_in_memory().unwrap()),
        OutputHygiene::default(),
    );
    rt.register_provider(Arc::new(Gated {
        inner: scripted,
        gate,
    }))
    .await;
    let sock: PathBuf =
        std::env::temp_dir().join(format!("borrild_skillver_{}.sock", Uuid::new_v4().simple()));
    let shutdown = CancellationToken::new();
    tokio::spawn({
        let (rt, sock) = (rt.clone(), sock.clone());
        async move { borrild::run_daemon(rt, &sock, shutdown).await.unwrap() }
    });
    for _ in 0..200 {
        if sock.exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let (reader, writer) = UnixStream::connect(&sock).await.unwrap().into_split();
    let mut conn = Conn {
        reader,
        writer,
        next_id: 0,
    };
    conn.rpc(
        "host.hello",
        json!({"protocol_version": "0.3", "host_id": "skill-host", "role": "host"}),
    )
    .await
    .unwrap();
    (rt, conn)
}

async fn register_skills(conn: &mut Conn, version: &str) -> (Value, Value) {
    let style = conn
        .rpc(
            "registry.register_skill",
            json!({
                "id": "style", "version": "1", "summary": "House style.",
                "body_md": format!("STYLE-{version}")
            }),
        )
        .await
        .unwrap();
    let guide = conn
        .rpc(
            "registry.register_skill",
            json!({
                "id": "guide", "version": "1", "summary": "How to write a guide.",
                "body_md": format!("GUIDE-{version}"),
                "resources": {"references/r.md": format!("RES-{version}")}
            }),
        )
        .await
        .unwrap();
    (style, guide)
}

async fn upsert_writer(conn: &mut Conn) {
    conn.rpc(
        "template.upsert",
        json!({
            "id": "writer", "model": "scripted/m1", "instructions": "Write.",
            "pinned_skills": ["style"], "available_skills": ["guide"],
            "idle_evict_ms": 300
        }),
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn a_changed_skill_is_a_new_version_for_new_snapshots_only() {
    let scripted = Arc::new(ScriptedProvider::new(
        "scripted",
        vec![
            call("c1", "load_skill", json!({"skill_id": "guide"})),
            text("one"),
        ],
    ));
    let gate = Arc::new(Gate::default());
    let (rt, mut conn) = start(scripted.clone(), gate.clone()).await;

    let (style_v1, _) = register_skills(&mut conn, "v1").await;
    assert_eq!(style_v1["changed"], json!(true));
    let (style_again, guide_again) = register_skills(&mut conn, "v1").await;
    assert_eq!(style_again["changed"], json!(false));
    assert_eq!(guide_again["changed"], json!(false));
    assert_eq!(style_again["digest"], style_v1["digest"]);
    upsert_writer(&mut conn).await;

    conn.run("writer:alice", "go").await;
    let requests = scripted.seen_requests();
    assert_eq!(loaded(&requests[1], "c1"), "GUIDE-v1");
    let first_history = conn.history("writer:alice").await;

    let (style_v2, guide_v2) = register_skills(&mut conn, "v2").await;
    assert_eq!(style_v2["changed"], json!(true));
    assert_eq!(guide_v2["changed"], json!(true));
    assert_ne!(style_v2["digest"], style_v1["digest"]);
    let listed = conn
        .rpc("registry.list", json!({"include": ["skills"]}))
        .await
        .unwrap();
    let style = listed["skills"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["id"] == "style")
        .unwrap();
    assert_eq!(style["digest"], style_v2["digest"]);

    scripted.push_script(text("bob"));
    conn.run("writer:bob", "go").await;
    let bob = scripted.seen_requests().pop().unwrap();
    assert_eq!(
        pinned(&bob),
        "STYLE-v1",
        "a template keeps the skill versions it was registered with"
    );

    scripted.push_script(call("c2", "load_skill", json!({"skill_id": "guide"})));
    scripted.push_script(call(
        "c3",
        "read_skill_resource",
        json!({"skill_id": "guide", "path": "references/r.md"}),
    ));
    scripted.push_script(text("two"));
    gate.armed.store(true, Ordering::SeqCst);
    let turn_id = conn.dispatch("writer:alice", "again").await;
    tokio::time::timeout(Duration::from_secs(5), gate.entered.notified())
        .await
        .unwrap();
    upsert_writer(&mut conn).await;
    gate.release.notify_one();
    conn.completed(&turn_id).await;
    let requests = scripted.seen_requests();
    let second_turn = &requests[requests.len() - 3..];
    for request in second_turn {
        assert_eq!(pinned(request), "STYLE-v1");
    }
    let last_running = second_turn[2].clone();
    assert_eq!(loaded(&last_running, "c2"), "GUIDE-v1");
    assert_eq!(tool_result(&last_running, "c3")["content"], "RES-v1");
    let second_history = conn.history("writer:alice").await;
    assert_eq!(second_history[..first_history.len()], first_history[..]);

    scripted.push_script(text("carol"));
    conn.run("writer:carol", "go").await;
    let carol = scripted.seen_requests().pop().unwrap();
    assert_eq!(pinned(&carol), "STYLE-v2");

    let alice = InstanceId::new("writer", "alice");
    tokio::time::timeout(Duration::from_secs(5), async {
        while rt.is_resident(&alice).await {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("alice hibernates");

    scripted.push_script(call("c4", "load_skill", json!({"skill_id": "guide"})));
    scripted.push_script(call(
        "c5",
        "read_skill_resource",
        json!({"skill_id": "guide", "path": "references/r.md"}),
    ));
    scripted.push_script(text("three"));
    conn.run("writer:alice", "later").await;
    let requests = scripted.seen_requests();
    let reloaded = &requests[requests.len() - 3];
    assert_eq!(pinned(reloaded), "STYLE-v2");
    assert!(
        reloaded
            .layer3_messages
            .starts_with(&last_running.layer3_messages),
        "the reloaded request extends the history the old versions produced"
    );
    assert_eq!(loaded(reloaded, "c1"), "GUIDE-v1");
    assert_eq!(loaded(reloaded, "c2"), "GUIDE-v1");
    let last = &requests[requests.len() - 1];
    assert_eq!(loaded(last, "c4"), "GUIDE-v2");
    assert_eq!(tool_result(last, "c5")["content"], "RES-v2");
    let third_history = conn.history("writer:alice").await;
    assert_eq!(third_history[..second_history.len()], second_history[..]);
}

#[tokio::test]
async fn a_changed_host_plugin_is_a_new_version_for_templates_registered_after_it() {
    let scripted = Arc::new(ScriptedProvider::new("scripted", vec![]));
    let (_rt, mut conn) = start(scripted.clone(), Arc::default()).await;
    let tips =
        |body: &str| json!({"id": "tips", "version": "1", "summary": "Tips.", "body_md": body});
    conn.rpc("registry.register_skill", tips("TIPS-v1"))
        .await
        .unwrap();
    let plugin = |instructions: &str| json!({"name": "notes", "pinned_skills": ["tips"], "instructions": instructions});
    let first = conn
        .rpc("registry.register_plugin", plugin("NOTES-v1"))
        .await
        .unwrap();
    assert_eq!(first["changed"], json!(true));
    let upsert = json!({"id": "noter", "model": "scripted/m1", "plugins": ["notes"]});
    conn.rpc("template.upsert", upsert.clone()).await.unwrap();

    let renamed = conn
        .rpc("registry.register_plugin", plugin("NOTES-v2"))
        .await
        .unwrap();
    assert_eq!(renamed["changed"], json!(true));
    conn.rpc("registry.register_skill", tips("TIPS-v2"))
        .await
        .unwrap();
    let reskilled = conn
        .rpc("registry.register_plugin", plugin("NOTES-v2"))
        .await
        .unwrap();
    assert_eq!(
        reskilled["changed"],
        json!(true),
        "a plugin's skills are part of its content"
    );
    let same = conn
        .rpc("registry.register_plugin", plugin("NOTES-v2"))
        .await
        .unwrap();
    assert_eq!(same["changed"], json!(false));

    scripted.push_script(text("old"));
    conn.run("noter:u1", "go").await;
    let old = scripted.seen_requests().pop().unwrap();
    assert!(old.layer1_persona.contains("NOTES-v1"));
    assert_eq!(pinned(&old), "TIPS-v1");

    conn.rpc("template.upsert", upsert).await.unwrap();
    scripted.push_script(text("new"));
    conn.run("noter:u2", "go").await;
    let new = scripted.seen_requests().pop().unwrap();
    assert!(new.layer1_persona.contains("NOTES-v2"));
    assert!(!new.layer1_persona.contains("NOTES-v1"));
    assert_eq!(pinned(&new), "TIPS-v2");

    let listed = conn
        .rpc("registry.list", json!({"include": ["plugins"]}))
        .await
        .unwrap();
    let notes = listed["plugins"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["name"] == "notes")
        .unwrap()
        .clone();
    assert_eq!(notes["source"], "host");
    assert_eq!(notes["instructions"], "NOTES-v2");
}

async fn invoked_timeout(conn: &mut Conn, instance_id: &str) -> Value {
    let turn_id = conn.dispatch(instance_id, "go").await;
    let mut timeout_ms = Value::Null;
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            match read_frame(&mut conn.reader).await.unwrap() {
                WireFrame::Request { id, method, params } if method == "host.invoke_tool" => {
                    timeout_ms = params["timeout_ms"].clone();
                    write_frame(
                        &mut conn.writer,
                        WireFrame::ok_response(id, json!({"kind": "ok", "content": "noted"})),
                    )
                    .await
                    .unwrap();
                }
                WireFrame::Notification { method, params }
                    if method == "turn.completed" && params["turn_id"] == turn_id =>
                {
                    return;
                }
                WireFrame::Notification { method, params } if method == "turn.failed" => {
                    panic!("turn failed: {params}");
                }
                _ => {}
            }
        }
    })
    .await
    .expect("turn completes");
    timeout_ms
}

async fn register_note_tool(conn: &mut Conn, settings: Value) -> Value {
    let mut tool = json!({
        "name": "note_add", "description": "Add a note.",
        "params_schema": {"type": "object", "properties": {"text": {"type": "string"}}},
        "concurrency": "read_only_parallel", "trust": "trusted", "timeout_ms": 1000
    });
    tool.as_object_mut()
        .unwrap()
        .extend(settings.as_object().unwrap().clone());
    conn.rpc("registry.register_tool", tool).await.unwrap();
    conn.rpc(
        "registry.register_plugin",
        json!({"name": "notes", "tools": ["note_add"]}),
    )
    .await
    .unwrap()["changed"]
        .clone()
}

#[tokio::test]
async fn a_host_plugin_tool_setting_change_is_a_new_plugin_version() {
    let scripted = Arc::new(ScriptedProvider::new("scripted", vec![]));
    let (_rt, mut conn) = start(scripted.clone(), Arc::default()).await;
    assert_eq!(register_note_tool(&mut conn, json!({})).await, json!(true));
    assert_eq!(register_note_tool(&mut conn, json!({})).await, json!(false));
    conn.rpc(
        "template.upsert",
        json!({"id": "before", "model": "scripted/m1", "plugins": ["notes"]}),
    )
    .await
    .unwrap();

    assert_eq!(
        register_note_tool(&mut conn, json!({"timeout_ms": 2000})).await,
        json!(true),
        "a tool's timeout is part of its plugin's content"
    );
    assert_eq!(
        register_note_tool(&mut conn, json!({"timeout_ms": 2000})).await,
        json!(false)
    );
    conn.rpc(
        "template.upsert",
        json!({"id": "after", "model": "scripted/m1", "plugins": ["notes"]}),
    )
    .await
    .unwrap();

    for (settings, what) in [
        (
            json!({"timeout_ms": 2000, "max_wall_ms": 900_000}),
            "wall clock limit",
        ),
        (
            json!({"timeout_ms": 2000, "concurrency": "exclusive"}),
            "concurrency",
        ),
        (
            json!({"timeout_ms": 2000, "trust": "untrusted_external"}),
            "trust",
        ),
        (json!({"timeout_ms": 2000, "deferred": true}), "deferral"),
    ] {
        assert_eq!(
            register_note_tool(&mut conn, settings).await,
            json!(true),
            "{what}"
        );
    }
    register_note_tool(&mut conn, json!({"timeout_ms": 2000})).await;

    for (instance, expected) in [("before:u1", 1000), ("after:u1", 2000)] {
        scripted.push_script(call("c1", "note_add", json!({"text": "milk"})));
        scripted.push_script(text("done"));
        assert_eq!(invoked_timeout(&mut conn, instance).await, json!(expected));
    }
}
