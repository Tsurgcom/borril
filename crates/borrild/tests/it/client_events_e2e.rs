use borril_kernel::{BudgetPolicy, StopReason, TokenUsage};
use borril_providers::{ProviderError, ProviderEvent, ScriptedProvider};
use borril_runtime::prelude::*;
use borrild::wire::{WireFrame, read_frame, write_frame};
use serde_json::{Value, json};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::net::UnixStream;
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

struct Conn {
    reader: OwnedReadHalf,
    writer: OwnedWriteHalf,
    next_id: u64,
    notes: Vec<(String, Value)>,
}

impl Conn {
    async fn open(sock: &PathBuf, version: &str, role: &str) -> Self {
        let (reader, writer) = UnixStream::connect(sock).await.unwrap().into_split();
        let mut conn = Self {
            reader,
            writer,
            next_id: 0,
            notes: Vec::new(),
        };
        let hello = conn
            .rpc(
                "host.hello",
                json!({
                    "protocol_version": version,
                    "host_id": format!("{role}-{}", Uuid::new_v4().simple()),
                    "role": role,
                }),
            )
            .await
            .unwrap();
        assert_eq!(hello["protocol_version"], version);
        conn
    }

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
                WireFrame::Notification { method, params } => self.notes.push((method, params)),
                other => panic!("unexpected frame: {other:?}"),
            }
        }
    }

    async fn until_completed(&mut self, turn_id: &str) {
        tokio::time::timeout(Duration::from_secs(20), async {
            if self
                .notes
                .iter()
                .any(|(m, p)| m == "turn.completed" && p["turn_id"] == turn_id)
            {
                return;
            }
            loop {
                match read_frame(&mut self.reader).await.unwrap() {
                    WireFrame::Request { id, method, params } if method == "host.invoke_tool" => {
                        assert_eq!(params["tool_name"], "edit");
                        write_frame(
                            &mut self.writer,
                            WireFrame::notification(
                                "host.tool_heartbeat",
                                json!({ "call_id": params["call_id"], "progress_text": "host is editing" }),
                            ),
                        )
                        .await
                        .unwrap();
                        tokio::time::sleep(Duration::from_millis(50)).await;
                        let reply = json!({
                            "kind": "ok",
                            "content": "edited",
                            "details": {"type": "diff", "path": "a.rs", "diff": "-DETAILS_MARKER\n+new\n"},
                        });
                        write_frame(&mut self.writer, WireFrame::ok_response(id, reply))
                            .await
                            .unwrap();
                    }
                    WireFrame::Notification { method, params } => {
                        let done = method == "turn.completed" && params["turn_id"] == turn_id;
                        assert_ne!(method, "turn.failed", "{params}");
                        self.notes.push((method, params));
                        if done {
                            return;
                        }
                    }
                    _ => {}
                }
            }
        })
        .await
        .expect("the turn completes");
    }

    fn methods(&self) -> Vec<&str> {
        self.notes.iter().map(|(m, _)| m.as_str()).collect()
    }

    fn of(&self, method: &str) -> Vec<&Value> {
        self.notes
            .iter()
            .filter(|(m, _)| m == method)
            .map(|(_, p)| p)
            .collect()
    }
}

struct SlowTool;

#[async_trait]
impl Tool for SlowTool {
    type Args = Value;
    fn name(&self) -> &str {
        "slow"
    }
    async fn call(&self, _args: Value, cx: ToolCx) -> Result<ToolOutput, ToolError> {
        cx.progress.send_text("halfway there");
        tokio::time::sleep(Duration::from_millis(50)).await;
        Ok(ToolOutput::text("slow done"))
    }
}

struct SlowPlugin;

impl Plugin for SlowPlugin {
    fn name(&self) -> &str {
        "slowpack"
    }
    fn register(&self, plugin: &mut PluginRegistrar) {
        plugin.tool(SlowTool);
    }
}

fn usage(input: u32, output: u32) -> TokenUsage {
    TokenUsage {
        input_tokens: input,
        output_tokens: output,
        ..Default::default()
    }
}

fn answer(text: &str, input: u32, output: u32) -> Vec<ProviderEvent> {
    vec![
        ProviderEvent::TextDelta(text.into()),
        ProviderEvent::Completed {
            stop_reason: StopReason::EndTurn,
            usage: usage(input, output),
        },
    ]
}

fn calls(events: Vec<ProviderEvent>) -> Vec<ProviderEvent> {
    let mut events = events;
    events.push(ProviderEvent::Completed {
        stop_reason: StopReason::ToolUse,
        usage: usage(900, 100),
    });
    events
}

async fn start(rt: BorrilRuntime) -> (PathBuf, CancellationToken) {
    let sock: PathBuf =
        std::env::temp_dir().join(format!("borrild_events_{}.sock", Uuid::new_v4().simple()));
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
    (sock, shutdown)
}

#[tokio::test]
async fn rich_client_events_reach_the_wire_and_only_durable_ones_replay() {
    let provider = Arc::new(ScriptedProvider::new(
        "scripted",
        vec![
            vec![ProviderEvent::Error(ProviderError::TransientRateLimit {
                retry_after_ms: Some(1),
            })],
            calls(vec![
                ProviderEvent::ToolCallStarted {
                    index: 0,
                    call_id: "c1".into(),
                    name: "edit".into(),
                },
                ProviderEvent::ToolCallArgsDelta {
                    index: 0,
                    delta: "{\"path\":".into(),
                },
                ProviderEvent::ToolCallArgsDelta {
                    index: 0,
                    delta: "\"a.rs\"}".into(),
                },
                ProviderEvent::ToolCallReady {
                    index: 0,
                    call_id: "c1".into(),
                    name: "edit".into(),
                    args: json!({"path": "a.rs"}),
                },
            ]),
            calls(vec![ProviderEvent::ToolCallReady {
                index: 0,
                call_id: "c2".into(),
                name: "slow".into(),
                args: json!({}),
            }]),
            answer("All done.", 1_200, 30),
            answer("Second.", 1_300, 10),
        ],
    ));
    let rt = BorrilRuntime::builder()
        .provider(provider.clone())
        .build()
        .await
        .unwrap();
    rt.register_plugin(SlowPlugin).await.unwrap();
    let (sock, shutdown) = start(rt).await;

    let mut host = Conn::open(&sock, "0.15", "host").await;
    host.rpc(
        "registry.register_tool",
        json!({
            "name": "edit", "description": "Edit a file.",
            "params_schema": {"type": "object", "properties": {"path": {"type": "string"}}},
            "concurrency": "exclusive", "trust": "trusted", "permission": "allow"
        }),
    )
    .await
    .unwrap();
    host.rpc(
        "template.upsert",
        json!({"id": "coder", "model": "scripted/m1", "tools": ["edit"], "plugins": ["slowpack"]}),
    )
    .await
    .unwrap();

    let dispatched = host
        .rpc(
            "instance.dispatch",
            json!({"instance_id": "coder:u1", "port_id": "chat", "payload": {"message": "go"}}),
        )
        .await
        .unwrap();
    let turn_id = dispatched["turn_id"].as_str().unwrap().to_string();
    host.until_completed(&turn_id).await;

    let retry = host.of("turn.retrying");
    assert_eq!(retry.len(), 1, "{:?}", host.methods());
    assert_eq!(retry[0]["attempt"], 1);
    assert_eq!(retry[0]["turn_id"], turn_id.as_str());

    let deltas: String = host
        .of("tool.args_delta")
        .iter()
        .map(|p| {
            assert_eq!(
                (&p["call_id"], &p["tool_name"]),
                (&json!("c1"), &json!("edit"))
            );
            p["args_delta"].as_str().unwrap().to_string()
        })
        .collect();
    assert_eq!(deltas, "{\"path\":\"a.rs\"}");
    let methods = host.methods();
    let last_delta = methods
        .iter()
        .rposition(|m| *m == "tool.args_delta")
        .unwrap();
    let started = methods
        .iter()
        .zip(&host.notes)
        .position(|(m, (_, p))| *m == "tool.started" && p["call_id"] == "c1")
        .unwrap();
    assert!(last_delta < started, "{methods:?}");
    assert_eq!(host.notes[started].1["args"], json!({ "path": "a.rs" }));

    let finished = host
        .of("tool.finished")
        .into_iter()
        .find(|p| p["call_id"] == "c1")
        .unwrap()
        .clone();
    assert_eq!(finished["details"]["type"], "diff");
    assert_eq!(finished["details"]["path"], "a.rs");
    let slow = host
        .of("tool.finished")
        .into_iter()
        .find(|p| p["call_id"] == "c2")
        .unwrap()
        .clone();
    assert!(slow.get("details").is_none());

    let progress = host.of("tool.progress");
    assert!(
        progress
            .iter()
            .any(|p| p["call_id"] == "c2" && p["message"] == "halfway there"),
        "{progress:?}"
    );
    assert!(
        progress.iter().any(|p| p["call_id"] == "c1"
            && p["tool_name"] == "edit"
            && p["message"] == "host is editing"),
        "a wire host tool's heartbeat text is tool progress: {progress:?}"
    );

    let usage = host.of("model.usage");
    assert_eq!(usage.len(), 3, "one per model call that answered");
    let last = usage.last().unwrap();
    assert_eq!(last["provider"], "scripted");
    assert_eq!(last["model"], "m1");
    assert_eq!(last["usage"]["input_tokens"], 1_200);
    assert!(last["cost"].get("total_usd").is_some());
    assert!(last["turn_spend"].get("spent_microdollars").is_some());
    assert_eq!(last["context"]["tokens"], 1_230);
    assert!(last["context"]["context_window"].as_u64().unwrap() > 0);

    let history = host
        .rpc(
            "instance.history",
            json!({"instance_id": "coder:u1", "after_seq": 0, "limit": 100}),
        )
        .await
        .unwrap();
    let stored = history["entries"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["kind"]["ToolResult"]["call_id"] == "c1")
        .expect("the result entry");
    assert_eq!(stored["metadata"]["tool_details"]["path"], "a.rs");
    let rendered = serde_json::to_string(&provider.seen_requests()).unwrap();
    assert!(
        !rendered.contains("DETAILS_MARKER"),
        "details reached the model"
    );

    let mut new = Conn::open(&sock, "0.15", "observer").await;
    new.rpc(
        "instance.subscribe",
        json!({"instance_id": "coder:u1", "after_seq": 0, "subscribe_deltas": true}),
    )
    .await
    .unwrap();
    let second = host
        .rpc(
            "instance.dispatch",
            json!({"instance_id": "coder:u1", "port_id": "chat", "payload": {"message": "again"}}),
        )
        .await
        .unwrap();
    let second_id = second["turn_id"].as_str().unwrap().to_string();
    host.until_completed(&second_id).await;
    new.until_completed(&second_id).await;

    let replayed_usage: Vec<_> = new
        .of("model.usage")
        .into_iter()
        .map(|p| p["turn_id"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(
        replayed_usage,
        std::slice::from_ref(&second_id),
        "usage is live only, never replayed"
    );
    assert!(
        new.of("turn.completed")
            .iter()
            .any(|p| p["turn_id"] == turn_id.as_str())
    );

    shutdown.cancel();
}

#[tokio::test]
async fn compaction_notifications_reach_the_wire() {
    let provider = Arc::new(ScriptedProvider::new(
        "scripted",
        vec![
            answer(
                "First long answer discussing Newtonian mechanics and orbital energy conservation in detail.",
                120,
                40,
            ),
            answer("<summary>Compacted summary.</summary>", 120, 12),
            answer("Second answer.", 60, 15),
        ],
    ));
    let rt = BorrilRuntime::builder()
        .provider(provider)
        .agent(
            AgentDef::new("tiny")
                .model("scripted/m1")
                .budget_policy(BudgetPolicy {
                    max_context_tokens: 150,
                    compact_reserve_tokens: 50,
                    compact_keep_recent_tokens: 10,
                    compact_ahead_percent: 0,
                    compaction_enabled: true,
                    ..Default::default()
                }),
        )
        .build()
        .await
        .unwrap();
    let (sock, shutdown) = start(rt).await;
    let mut host = Conn::open(&sock, "0.15", "host").await;
    for message in ["Explain orbits", "Now escape velocity"] {
        let dispatched = host
            .rpc(
                "instance.dispatch",
                json!({"instance_id": "tiny:u1", "port_id": "ask", "payload": {"message": message}}),
            )
            .await
            .unwrap();
        host.until_completed(dispatched["turn_id"].as_str().unwrap())
            .await;
    }
    let started = host.of("compaction.started");
    let finished = host.of("compaction.finished");
    assert_eq!(started.len(), 1, "{:?}", host.methods());
    assert_eq!(started[0]["reason"], "threshold");
    assert_eq!(finished.len(), 1);
    assert_eq!(finished[0]["reason"], "threshold");
    assert!(finished[0]["new_checkpoint_seq"].as_u64().unwrap() > 0);
    assert!(host.of("compaction.failed").is_empty());
    shutdown.cancel();
}

#[tokio::test]
async fn an_upserted_template_compacts_where_its_budget_says() {
    let cases = [
        (json!({}), 128_000),
        (json!({"max_context_tokens": 300_000}), 283_616),
        (json!({"compact_at_tokens": 50_000}), 50_000),
        (json!({"compact_at_tokens": null}), 383_616),
        (
            json!({"max_context_tokens": 300_000, "compact_at_tokens": 200_000}),
            200_000,
        ),
    ];
    let provider = Arc::new(
        ScriptedProvider::new("scripted", vec![answer("ok", 1_000, 1); cases.len()])
            .with_context_window("m1", 1_000_000),
    );
    let rt = BorrilRuntime::builder()
        .provider(provider)
        .build()
        .await
        .unwrap();
    let (sock, shutdown) = start(rt).await;
    let mut host = Conn::open(&sock, "0.18", "host").await;
    for (index, (budget, expected)) in cases.into_iter().enumerate() {
        let id = format!("budget{index}");
        let mut template = json!({"id": id, "model": "scripted/m1"});
        let fields = budget.as_object().unwrap().clone();
        template.as_object_mut().unwrap().extend(fields);
        host.rpc("template.upsert", template).await.unwrap();
        let dispatched = host
            .rpc(
                "instance.dispatch",
                json!({"instance_id": format!("{id}:u1"), "port_id": "chat", "payload": {"message": "go"}, "deliver": "caller"}),
            )
            .await
            .unwrap();
        host.until_completed(dispatched["turn_id"].as_str().unwrap())
            .await;
        let usage = host.of("model.usage");
        assert_eq!(
            usage[index]["context"]["compaction_threshold"], expected,
            "{budget}"
        );
    }
    shutdown.cancel();
}
