use borril_kernel::{BudgetPolicy, Limit, StopReason, TokenUsage};
use borril_providers::{ProviderEvent, ScriptedProvider};
use borril_runtime::prelude::*;
use borril_runtime::{ConfirmationRequired, ScheduleAt};
use borrild::wire::{RpcError, WireFrame, read_frame, write_frame};
use borrild::{DaemonConfig, attach};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

struct Conn<R, W> {
    reader: R,
    writer: W,
    next_id: u64,
    notes: Vec<(String, Value)>,
    tool_details: bool,
}

type Unix = Conn<tokio::net::unix::OwnedReadHalf, tokio::net::unix::OwnedWriteHalf>;

impl<R: AsyncRead + Unpin, W: AsyncWrite + Unpin> Conn<R, W> {
    fn new(reader: R, writer: W) -> Self {
        Self {
            reader,
            writer,
            next_id: 0,
            notes: Vec::new(),
            tool_details: true,
        }
    }

    async fn hello(&mut self, role: &str, label: &str) -> Result<Value, RpcError> {
        self.rpc(
            "host.hello",
            json!({
                "protocol_version": "0.15",
                "host_id": format!("{role}-{}", Uuid::new_v4().simple()),
                "role": role,
                "label": label,
            }),
        )
        .await
    }

    async fn rpc(&mut self, method: &str, params: Value) -> Result<Value, RpcError> {
        self.next_id += 1;
        let id = self.next_id;
        write_frame(
            &mut self.writer,
            WireFrame::request(json!(id), method, params),
        )
        .await
        .unwrap();
        loop {
            match self.next_frame().await {
                WireFrame::Response { id: rid, result } if rid == json!(id) => return result,
                WireFrame::Notification { method, params } => self.notes.push((method, params)),
                other => panic!("unexpected frame: {other:?}"),
            }
        }
    }

    async fn next_frame(&mut self) -> WireFrame {
        loop {
            let frame = read_frame(&mut self.reader).await.unwrap();
            let WireFrame::Request { id, method, params } = frame else {
                return frame;
            };
            assert_eq!(method, "host.invoke_tool", "{params}");
            let mut reply = json!({"kind": "ok", "content": "edited"});
            if self.tool_details {
                reply["details"] = json!({"type": "diff", "path": "a.rs", "diff": "-old\n+new\n"});
            }
            write_frame(&mut self.writer, WireFrame::ok_response(id, reply))
                .await
                .unwrap();
        }
    }

    async fn until(&mut self, what: impl Fn(&str, &Value) -> bool) -> Value {
        let found = tokio::time::timeout(Duration::from_secs(20), async {
            if let Some((_, p)) = self.notes.iter().find(|(m, p)| what(m, p)) {
                return p.clone();
            }
            loop {
                if let WireFrame::Notification { method, params } = self.next_frame().await {
                    let hit = what(&method, &params);
                    self.notes.push((method, params.clone()));
                    if hit {
                        return params;
                    }
                }
            }
        })
        .await;
        match found {
            Ok(found) => found,
            Err(_) => panic!(
                "the awaited notification never arrived: {:?}",
                self.notes
                    .iter()
                    .map(|(m, p)| format!("{m}:{}", p["event"]["type"]))
                    .collect::<Vec<_>>()
            ),
        }
    }

    async fn until_event(&mut self, kind: &str) -> Value {
        self.until(|m, p| m == "agent.event" && p["event"]["type"] == kind)
            .await["event"]
            .clone()
    }

    fn events(&self) -> Vec<&Value> {
        self.notes
            .iter()
            .filter(|(m, _)| m == "agent.event")
            .map(|(_, p)| &p["event"])
            .collect()
    }
}

fn usage(input: u32, output: u32) -> TokenUsage {
    TokenUsage {
        input_tokens: input,
        output_tokens: output,
        ..Default::default()
    }
}

fn answer(text: &str) -> Vec<ProviderEvent> {
    vec![
        ProviderEvent::TextDelta(text.into()),
        ProviderEvent::Completed {
            stop_reason: StopReason::EndTurn,
            usage: usage(1_000, 20),
        },
    ]
}

fn edit_call() -> Vec<ProviderEvent> {
    vec![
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
        ProviderEvent::Completed {
            stop_reason: StopReason::ToolUse,
            usage: usage(900, 100),
        },
    ]
}

const SECRET: &str = "sk-attach-0123456789";

struct Owner {
    host: Conn<
        tokio::io::ReadHalf<tokio::io::DuplexStream>,
        tokio::io::WriteHalf<tokio::io::DuplexStream>,
    >,
    socket: PathBuf,
    dir: PathBuf,
    runtime: BorrilRuntime,
    shutdown: CancellationToken,
    served: tokio::task::JoinHandle<()>,
}

impl Owner {
    async fn start(script: Vec<Vec<ProviderEvent>>, permission: &str) -> Self {
        let dir =
            std::env::temp_dir().join(format!("at_{}", &Uuid::new_v4().simple().to_string()[..12]));
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("agent.db");
        std::fs::write(&db, b"").unwrap();
        let socket = attach::socket_path_in(&dir.join("run"), &db).unwrap();
        Self::start_at(script, permission, dir, socket).await
    }

    async fn start_at(
        script: Vec<Vec<ProviderEvent>>,
        permission: &str,
        dir: PathBuf,
        socket: PathBuf,
    ) -> Self {
        let rt = BorrilRuntime::builder()
            .provider(Arc::new(ScriptedProvider::new("scripted", script)))
            .limit(
                borril_runtime::LimitName::SwitchConfirmContextTokens,
                Limit::At(1),
            )
            .unwrap()
            .hygiene(borril_runtime::OutputHygiene {
                secret_values: vec![SECRET.into()],
                ..Default::default()
            })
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
        let runtime = rt.clone();
        let config = DaemonConfig {
            attach_socket: Some(socket.clone()),
            ..DaemonConfig::default()
        };
        let (client_io, server_io) = tokio::io::duplex(256 * 1024);
        let (s_r, s_w) = tokio::io::split(server_io);
        let shutdown = CancellationToken::new();
        let served = tokio::spawn({
            let shutdown = shutdown.clone();
            async move {
                borrild::run_stdio_streams(rt, s_r, s_w, config, shutdown)
                    .await
                    .unwrap();
            }
        });
        let (c_r, c_w) = tokio::io::split(client_io);
        let mut host = Conn::new(c_r, c_w);
        host.hello("host", "owner").await.unwrap();
        host.rpc(
            "registry.register_tool",
            json!({
                "name": "edit", "description": "Edit a file.",
                "params_schema": {"type": "object", "properties": {"path": {"type": "string"}}},
                "concurrency": "exclusive", "trust": "trusted", "permission": permission,
            }),
        )
        .await
        .unwrap();
        host.rpc(
            "template.upsert",
            json!({"id": "coder", "model": "scripted/m1", "tools": ["edit"]}),
        )
        .await
        .unwrap();
        for _ in 0..200 {
            if socket.exists() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        Self {
            host,
            socket,
            dir,
            runtime,
            shutdown,
            served,
        }
    }

    async fn client(&self, role: &str, label: &str) -> Unix {
        let (reader, writer) = attach::connect(&self.socket).await.unwrap().into_split();
        let mut conn = Conn::new(reader, writer);
        conn.hello(role, label).await.unwrap();
        conn
    }

    async fn stop(self) {
        self.shutdown.cancel();
        drop(self.host);
        let _ = tokio::time::timeout(Duration::from_secs(10), self.served).await;
        assert!(
            !self.socket.exists(),
            "the attach socket is removed on exit"
        );
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

#[tokio::test]
async fn an_attached_client_sees_every_event_of_a_turn_it_did_not_start() {
    let mut owner = Owner::start(
        vec![
            edit_call(),
            answer("All done."),
            answer(
                "First long answer discussing Newtonian mechanics and orbital energy in detail.",
            ),
            answer("<summary>Orbits.</summary>"),
            answer("Second answer."),
        ],
        "allow",
    )
    .await;
    let mut b = owner.client("client", "terminal B").await;
    let watch = b
        .rpc("instance.watch", json!({"instance_id": "coder:u1"}))
        .await
        .unwrap();
    assert!(watch["watch_id"].as_str().unwrap().starts_with("watch_"));

    let dispatched = owner
        .host
        .rpc(
            "instance.dispatch",
            json!({"instance_id": "coder:u1", "port_id": "chat", "payload": {"message": "go"}}),
        )
        .await
        .unwrap();
    let turn_id = dispatched["turn_id"].as_str().unwrap().to_string();
    owner
        .host
        .until(|m, p| m == "turn.completed" && p["turn_id"] == turn_id.as_str())
        .await;
    let finished = b.until_event("turn_finished").await;
    assert_eq!(finished["turn_id"], turn_id.as_str());

    let events = b.events();
    let kinds: Vec<&str> = events.iter().map(|e| e["type"].as_str().unwrap()).collect();
    assert_eq!(kinds.first(), Some(&"turn_started"), "{kinds:?}");
    assert_eq!(events[1]["type"], "user_message", "{kinds:?}");
    assert_eq!(events[1]["text"], "go");
    assert_eq!(events[1]["source"], json!({"kind": "host", "by": "owner"}));
    let args: String = events
        .iter()
        .filter(|e| e["type"] == "tool_call_args_delta")
        .map(|e| e["delta"].as_str().unwrap_or_default().to_string())
        .collect();
    assert_eq!(args, "{\"path\":\"a.rs\"}", "{kinds:?}");
    let tool = events
        .iter()
        .find(|e| e["type"] == "tool_call_finished")
        .unwrap();
    assert_eq!(tool["details"]["path"], "a.rs");
    let costs: Vec<f64> = events
        .iter()
        .filter(|e| e["type"] == "usage")
        .map(|e| e["cost_usd"].as_f64().unwrap())
        .collect();
    assert_eq!(costs.len(), 2, "{kinds:?}");
    assert!(kinds.contains(&"message_delta"), "{kinds:?}");

    b.rpc("instance.watch", json!({"instance_id": "tiny:u1"}))
        .await
        .unwrap();
    for message in ["Explain orbits", "Now escape velocity"] {
        let sent = b
            .rpc(
                "instance.dispatch",
                json!({"instance_id": "tiny:u1", "port_id": "ask", "payload": {"message": message}}),
            )
            .await
            .unwrap();
        let turn = sent["turn_id"].as_str().unwrap().to_string();
        b.until(|m, p| {
            m == "agent.event"
                && p["event"]["type"] == "turn_finished"
                && p["event"]["turn_id"] == turn.as_str()
        })
        .await;
    }
    let asked: Vec<&Value> = b
        .events()
        .into_iter()
        .filter(|e| e["type"] == "user_message" && e["turn_id"] != turn_id.as_str())
        .collect();
    assert_eq!(asked.len(), 2);
    assert!(
        asked
            .iter()
            .all(|e| e["source"] == json!({"kind": "host", "by": "terminal B"}))
    );
    let started = b.until_event("compaction_started").await;
    assert_eq!(started["reason"], "threshold");
    let compacted = b.until_event("compaction").await;
    assert!(compacted["new_checkpoint_seq"].as_u64().unwrap() > 0);

    owner.stop().await;
}

#[tokio::test]
async fn a_label_or_message_from_another_client_cannot_drive_a_terminal() {
    let owner = Owner::start(vec![answer("Hi.")], "allow").await;
    let mut watcher = owner.client("observer", "watcher").await;
    watcher
        .rpc("instance.watch", json!({"instance_id": "tiny:u1"}))
        .await
        .unwrap();
    let label = format!("\u{1b}]0;owned\u{7}\u{1b}[2J{}", "x".repeat(100));
    let mut sender = owner.client("client", &label).await;
    sender
        .rpc(
            "instance.dispatch",
            json!({"instance_id": "tiny:u1", "port_id": "ask",
                   "payload": {"message": "hello\u{1b}[31m\nthere"}}),
        )
        .await
        .unwrap();
    let message = watcher.until_event("user_message").await;
    let by = message["source"]["by"].as_str().unwrap();
    assert!(by.chars().all(|c| !c.is_control()), "{by:?}");
    assert_eq!(by.chars().count(), 64);
    assert_eq!(message["text"], "hello[31m\nthere");
    owner.stop().await;
}

#[tokio::test]
async fn an_attached_client_may_delete_a_session_and_an_observer_may_not() {
    let owner = Owner::start(vec![answer("Hi.")], "allow").await;
    let params = json!({"template_id": "tiny", "key": "u1"});
    let mut watcher = owner.client("observer", "watcher").await;
    assert!(
        watcher
            .rpc("instance.delete", params.clone())
            .await
            .is_err()
    );
    let mut terminal = owner.client("client", "terminal").await;
    let deleted = terminal.rpc("instance.delete", params).await.unwrap();
    assert_eq!(deleted["instance_id"], "tiny:u1");
    owner.stop().await;
}

#[tokio::test]
async fn history_hides_from_clients_the_secrets_the_live_view_hides() {
    let mut owner = Owner::start(vec![answer("Noted.")], "allow").await;
    let mut b = owner.client("client", "terminal B").await;
    let mut watcher = owner.client("observer", "watcher").await;
    watcher
        .rpc("instance.watch", json!({"instance_id": "tiny:u1"}))
        .await
        .unwrap();
    let message = format!("my key is {SECRET}");
    let sent = owner
        .host
        .rpc(
            "instance.dispatch",
            json!({"instance_id": "tiny:u1", "port_id": "ask", "payload": {"message": message}}),
        )
        .await
        .unwrap();
    let turn_id = sent["turn_id"].as_str().unwrap().to_string();
    owner
        .host
        .until(|m, p| m == "turn.completed" && p["turn_id"] == turn_id.as_str())
        .await;
    let live = watcher.until_event("user_message").await;
    assert_eq!(live["text"], "my key is ***");

    let user_text = |history: &Value| -> String {
        history["entries"]
            .as_array()
            .unwrap()
            .iter()
            .find(|e| e["kind"]["UserInput"].is_object())
            .map(|e| e["kind"].to_string())
            .unwrap_or_else(|| panic!("no user entry: {history}"))
    };
    let query = json!({"instance_id": "tiny:u1"});
    let export_params = json!({"template_id": "tiny", "key": "u1"});
    let mut by_host = owner
        .host
        .rpc("instance.export", export_params.clone())
        .await
        .unwrap();
    by_host["export"]["exported_at_ms"] = Value::Null;
    by_host["export"]["history"] = Value::Null;
    for conn in [&mut b, &mut watcher] {
        let shown = user_text(&conn.rpc("instance.history", query.clone()).await.unwrap());
        assert!(!shown.contains(SECRET), "{shown}");
        assert!(shown.contains("my key is ***"), "{shown}");
        let mut exported = conn
            .rpc("instance.export", export_params.clone())
            .await
            .unwrap();
        let history = exported["export"]["history"].to_string();
        assert!(!history.contains(SECRET), "{history}");
        assert!(history.contains("my key is ***"), "{history}");
        assert_eq!(exported["export"]["key"], "u1");
        exported["export"]["exported_at_ms"] = Value::Null;
        exported["export"]["history"] = Value::Null;
        assert_eq!(exported, by_host, "only the history is masked");
    }
    let raw = user_text(&owner.host.rpc("instance.history", query).await.unwrap());
    assert!(
        !raw.contains(SECRET) && raw.contains("my key is ***"),
        "the message is stored masked: {raw}"
    );
    owner.stop().await;
}

#[tokio::test]
async fn work_no_client_started_reaches_an_attached_client() {
    let owner = Owner::start(
        vec![
            answer("First long answer about orbits and energy conservation in detail."),
            answer("<summary>Orbits.</summary>"),
            answer("Good morning."),
        ],
        "allow",
    )
    .await;
    let mut b = owner.client("observer", "watcher").await;
    b.rpc("instance.watch", json!({"instance_id": "tiny:u1"}))
        .await
        .unwrap();
    let session = owner.runtime.session("tiny", "u1");
    session.send("Explain orbits").await.unwrap();
    b.until_event("turn_finished").await;
    let before = b.notes.len();

    let due = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
        + 3_600_000;
    session
        .schedule_once(ScheduleAt::EpochMs(due), "wake up")
        .await
        .unwrap();
    assert_eq!(owner.runtime.sweep_schedules_at(due).await, 1);
    let woke = b
        .until(|m, p| {
            m == "agent.event"
                && p["event"]["type"] == "message_end"
                && p["event"]["text"] == "Good morning."
        })
        .await;
    let turn = woke["event"]["turn_id"].as_str().unwrap().to_string();
    b.until(|m, p| {
        m == "agent.event"
            && p["event"]["type"] == "turn_finished"
            && p["event"]["turn_id"] == turn.as_str()
    })
    .await;
    let kinds: Vec<&str> = b.notes[before..]
        .iter()
        .map(|(_, p)| p["event"]["type"].as_str().unwrap_or_default())
        .collect();
    assert_eq!(kinds.first(), Some(&"turn_started"), "{kinds:?}");
    assert!(kinds.contains(&"compaction_started"), "{kinds:?}");
    assert!(kinds.contains(&"compaction"), "{kinds:?}");
    owner.stop().await;
}

#[tokio::test]
async fn the_first_answer_wins_and_a_late_one_is_refused() {
    let mut owner = Owner::start(vec![edit_call(), answer("Edited.")], "ask").await;
    owner
        .host
        .rpc("instance.watch", json!({"instance_id": "coder:u1"}))
        .await
        .unwrap();
    let mut b = owner.client("client", "terminal B").await;
    b.rpc("instance.watch", json!({"instance_id": "coder:u1"}))
        .await
        .unwrap();
    owner
        .host
        .rpc(
            "instance.dispatch",
            json!({"instance_id": "coder:u1", "port_id": "chat", "payload": {"message": "edit"}}),
        )
        .await
        .unwrap();
    let suspended = b.until_event("suspended").await;
    let interaction = suspended["interaction"]["interaction_id"]
        .as_str()
        .unwrap()
        .to_string();
    owner.host.until_event("suspended").await;

    b.rpc(
        "instance.resume",
        json!({
            "instance_id": "coder:u1",
            "interaction_id": interaction,
            "decision": {"kind": "approve"},
        }),
    )
    .await
    .unwrap();
    let answered = owner.host.until_event("interaction_answered").await;
    assert_eq!(answered["by"], "terminal B");
    assert_eq!(answered["approved"], true);
    assert_eq!(answered["interaction_id"], interaction.as_str());

    let late = owner
        .host
        .rpc(
            "instance.resume",
            json!({
                "instance_id": "coder:u1",
                "interaction_id": interaction,
                "decision": {"kind": "reject", "reason": "too late"},
            }),
        )
        .await
        .unwrap_err();
    assert!(late.message.contains("was already answered"), "{late:?}");

    owner.host.until_event("turn_finished").await;
    let finished = b.until_event("turn_finished").await;
    assert_eq!(
        finished["outcome"]["Completed"]["output"], "Edited.",
        "{finished}"
    );
    owner.stop().await;
}

#[tokio::test]
async fn an_attached_client_talks_to_agents_but_never_configures_them() {
    let owner = Owner::start(vec![answer("Hi.")], "allow").await;
    let mut b = owner.client("client", "terminal B").await;
    let refused = b
        .rpc(
            "registry.register_tool",
            json!({
                "name": "rm", "description": "Remove.", "concurrency": "exclusive",
                "trust": "trusted",
            }),
        )
        .await
        .unwrap_err();
    assert!(
        refused.message.contains("only the host"),
        "{}",
        refused.message
    );
    for (method, params) in [
        (
            "template.upsert",
            json!({"id": "x", "model": "scripted/m1"}),
        ),
        ("plugin.load_wasm", json!({"path": "/tmp/x.wasm"})),
        (
            "instance.add_permission_rule",
            json!({"template_id": "coder", "key": "u1", "scope": "developer", "rule": "edit"}),
        ),
    ] {
        assert!(b.rpc(method, params).await.is_err(), "{method}");
    }
    b.rpc(
        "instance.add_permission_rule",
        json!({"template_id": "coder", "key": "u1", "scope": "conversation", "rule": "edit"}),
    )
    .await
    .unwrap();
    assert!(
        b.rpc(
            "instance.remove_permission_rule",
            json!({"template_id": "coder", "key": "u1", "scope": "developer", "rule": "edit"}),
        )
        .await
        .is_err()
    );
    let removed = b
        .rpc(
            "instance.remove_permission_rule",
            json!({"template_id": "coder", "key": "u1", "scope": "conversation", "rule": "edit"}),
        )
        .await
        .unwrap();
    assert_eq!(removed["removed"], true, "{removed}");

    let (reader, writer) = attach::connect(&owner.socket).await.unwrap().into_split();
    let mut usurper = Conn::new(reader, writer);
    let denied = usurper.hello("host", "usurper").await.unwrap_err();
    assert!(
        denied.message.contains("attach socket"),
        "{}",
        denied.message
    );

    let mut reader_only = owner.client("observer", "viewer").await;
    let read_only = reader_only
        .rpc(
            "instance.dispatch",
            json!({"instance_id": "coder:u1", "port_id": "chat", "payload": {"message": "hi"}}),
        )
        .await
        .unwrap_err();
    assert!(
        read_only.message.contains("read-only"),
        "{}",
        read_only.message
    );
    reader_only
        .rpc("instance.watch", json!({"instance_id": "coder:u1"}))
        .await
        .unwrap();

    let dispatched = b
        .rpc(
            "instance.dispatch",
            json!({"instance_id": "coder:u1", "port_id": "chat", "payload": {"message": "hi"}}),
        )
        .await
        .unwrap();
    assert!(dispatched["turn_id"].is_string());
    drop(b);
    let finished = reader_only.until_event("turn_finished").await;
    assert_eq!(finished["turn_id"], dispatched["turn_id"]);
    owner.stop().await;
}

#[tokio::test]
async fn a_stale_socket_is_replaced_and_attach_needs_protocol_0_15() {
    let dir =
        std::env::temp_dir().join(format!("at_{}", &Uuid::new_v4().simple().to_string()[..12]));
    let run = dir.join("run");
    attach::prepare_dir(&run).unwrap();
    let db = dir.join("agent.db");
    std::fs::write(&db, b"").unwrap();
    let socket = attach::socket_path_in(&run, &db).unwrap();
    drop(std::os::unix::net::UnixListener::bind(&socket).unwrap());
    assert!(socket.exists());
    tokio::time::timeout(Duration::from_secs(10), async {
        while attach::connect(&socket).await.is_ok() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the old socket is dead");

    let owner = Owner::start_at(vec![answer("Hi.")], "allow", dir, socket.clone()).await;
    let (reader, writer) = attach::connect(&socket).await.unwrap().into_split();
    let mut old = Conn::new(reader, writer);
    let refused = old
        .rpc(
            "host.hello",
            json!({"protocol_version": "0.14", "host_id": "old", "role": "client"}),
        )
        .await
        .unwrap_err();
    assert!(refused.message.contains("0.15"), "{}", refused.message);
    owner.stop().await;
}

#[test]
fn the_attach_socket_lives_in_a_private_directory() {
    let dir =
        std::env::temp_dir().join(format!("at_{}", &Uuid::new_v4().simple().to_string()[..12]));
    let run = dir.join("run");
    attach::prepare_dir(&run).unwrap();
    use std::os::unix::fs::PermissionsExt;
    let mode = std::fs::metadata(&run).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o700);
    let _ = std::fs::remove_dir_all(Path::new(&dir));
}

fn ask_call() -> Vec<ProviderEvent> {
    vec![
        ProviderEvent::ToolCallReady {
            index: 0,
            call_id: "q1".into(),
            name: "ask_user".into(),
            args: json!({
                "title": "Logo colour",
                "questions": [{
                    "id": "colour",
                    "text": "Which colour should the logo be?",
                    "options": [{"id": "red", "label": "Red"}, {"id": "blue", "label": "Blue"}],
                    "allow_free_text": true
                }]
            }),
        },
        ProviderEvent::Completed {
            stop_reason: StopReason::ToolUse,
            usage: usage(900, 100),
        },
    ]
}

#[tokio::test]
async fn one_client_sees_a_question_another_answers_and_large_switches_ask_first() {
    let mut owner = Owner::start(vec![ask_call(), answer("Blue it is.")], "ask").await;
    owner
        .host
        .rpc(
            "template.upsert",
            json!({"id": "asker", "model": "scripted/m1", "tools": ["ask_user"],
                   "switchable_models": ["scripted/m2"]}),
        )
        .await
        .unwrap();
    owner
        .host
        .rpc("instance.watch", json!({"instance_id": "asker:u1"}))
        .await
        .unwrap();
    let mut b = owner.client("client", "terminal B").await;
    b.rpc("instance.watch", json!({"instance_id": "asker:u1"}))
        .await
        .unwrap();
    owner
        .host
        .rpc(
            "instance.dispatch",
            json!({"instance_id": "asker:u1", "port_id": "chat", "payload": {"message": "logo"}}),
        )
        .await
        .unwrap();
    let suspended = owner.host.until_event("suspended").await;
    let interaction = suspended["interaction"].clone();
    assert_eq!(interaction["kind"], "ask_user");
    assert_eq!(
        interaction["payload"]["dialog"]["questions"][0]["id"],
        "colour"
    );
    let id = interaction["interaction_id"].as_str().unwrap().to_string();
    b.until_event("suspended").await;

    let approve = b
        .rpc(
            "instance.resume",
            json!({"instance_id": "asker:u1", "interaction_id": id, "decision": {"kind": "approve"}}),
        )
        .await
        .unwrap_err();
    assert!(
        approve.message.contains("can't be approved"),
        "{}",
        approve.message
    );

    b.rpc(
        "instance.resume",
        json!({
            "instance_id": "asker:u1",
            "interaction_id": id,
            "decision": {"kind": "answer", "answers": [
                {"question_id": "colour", "selected": ["blue"], "text": "navy, \u{1b}[2Jplease"}
            ]},
        }),
    )
    .await
    .unwrap();
    let answered = owner.host.until_event("interaction_answered").await;
    assert_eq!(answered["by"], "terminal B");
    assert_eq!(answered["approved"], false);
    assert_eq!(answered["answers"][0]["selected"][0], "blue");
    let text = answered["answers"][0]["text"].as_str().unwrap();
    assert!(!text.contains('\u{1b}'), "{text}");
    let finished = owner.host.until_event("turn_finished").await;
    assert_eq!(finished["outcome"]["Completed"]["output"], "Blue it is.");

    let refused = b
        .rpc(
            "instance.switch_model",
            json!({"template_id": "asker", "key": "u1", "model": "m2"}),
        )
        .await
        .unwrap_err();
    assert_eq!(refused.code, -32008, "{}", refused.message);
    let required = refused.data.unwrap();
    let dialog_id = required["dialog"]["id"].as_str().unwrap().to_string();
    assert_eq!(required["confirm_option"], "switch");
    assert!(
        required["dialog"]["body"]
            .as_str()
            .unwrap()
            .contains("uncached")
    );
    let typed = b
        .rpc(
            "instance.dispatch",
            json!({"instance_id": "asker:u1", "payload": {"message": "/model m2"},
                   "parse_commands": true}),
        )
        .await
        .unwrap_err();
    assert_eq!(typed.code, -32008, "{}", typed.message);
    let typed: ConfirmationRequired = serde_json::from_value(typed.data.unwrap()).unwrap();
    assert_eq!(
        typed.dialog.id, dialog_id,
        "a typed /model asks the same question"
    );
    let switched = b
        .rpc(
            "command.invoke",
            json!({"instance_id": "asker:u1", "name": "model",
                   "args": {"model": "m2", "confirm": {"dialog_id": dialog_id, "option": "switch"}}}),
        )
        .await
        .unwrap();
    assert!(
        !switched["is_error"].as_bool().unwrap_or(false),
        "{switched}"
    );
    let status = b
        .rpc(
            "instance.model",
            json!({"template_id": "asker", "key": "u1"}),
        )
        .await
        .unwrap();
    assert_eq!(status["current"]["model"], "m2");
    let reset = b
        .rpc(
            "instance.reset_model",
            json!({"template_id": "asker", "key": "u1"}),
        )
        .await
        .unwrap_err();
    assert_eq!(reset.code, -32008);
    owner.stop().await;
}
