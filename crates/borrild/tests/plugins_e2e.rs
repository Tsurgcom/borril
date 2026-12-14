use borril_kernel::{InstanceId, ProjectedBlock, ProjectedRequest, StopReason, TokenUsage};
use borril_plugins::SandboxPlugin;
use borril_providers::{ProviderEvent, ScriptedProvider};
use borril_runtime::{BorrilRuntime, OutputHygiene, SqliteStore};
use borrild::BuiltinPlugins;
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
}

fn tool_calls(calls: &[(&str, &str, Value)]) -> Vec<ProviderEvent> {
    let mut events: Vec<ProviderEvent> = calls
        .iter()
        .enumerate()
        .map(
            |(index, (call_id, name, args))| ProviderEvent::ToolCallReady {
                index,
                call_id: (*call_id).into(),
                name: (*name).into(),
                args: args.clone(),
            },
        )
        .collect();
    events.push(ProviderEvent::Completed {
        stop_reason: StopReason::ToolUse,
        usage: TokenUsage::default(),
    });
    events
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

fn tool_result(requests: &[ProjectedRequest], id: &str) -> (Value, bool) {
    requests
        .iter()
        .flat_map(|r| r.layer3_messages.iter())
        .flat_map(|m| m.blocks.iter())
        .find_map(|b| match b {
            ProjectedBlock::ToolResult {
                call_id,
                content,
                is_error,
                ..
            } if call_id == id => Some((content.clone(), *is_error)),
            _ => None,
        })
        .unwrap_or_else(|| panic!("no tool result for {id}"))
}

#[tokio::test]
async fn templates_enable_builtin_and_host_plugins_by_name() {
    let sandbox_root =
        std::env::temp_dir().join(format!("borrild-plugins-{}", Uuid::new_v4().simple()));
    let provider = Arc::new(ScriptedProvider::new(
        "scripted",
        vec![
            tool_calls(&[
                (
                    "c_write",
                    "write_file",
                    json!({"path": "notes/a.txt", "content": "hello"}),
                ),
                ("c_note", "note_add", json!({"text": "remember"})),
                ("c_skill", "load_skill", json!({"skill_id": "note-style"})),
            ]),
            text("done"),
        ],
    ));
    let rt = BorrilRuntime::new(
        Arc::new(SqliteStore::open_in_memory().unwrap()),
        OutputHygiene::default(),
    );
    rt.register_provider(provider.clone()).await;
    borrild::register_builtin_plugins(&rt, &BuiltinPlugins::new(&sandbox_root))
        .await
        .unwrap();

    let sock: PathBuf =
        std::env::temp_dir().join(format!("borrild_plugins_{}.sock", Uuid::new_v4().simple()));
    let shutdown = CancellationToken::new();
    let daemon = tokio::spawn({
        let sock = sock.clone();
        let shutdown = shutdown.clone();
        async move { borrild::run_daemon(rt, &sock, shutdown).await.unwrap() }
    });
    for _ in 0..100 {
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
        json!({"protocol_version": "0.2", "host_id": "plugins-host", "role": "host"}),
    )
    .await
    .unwrap();

    let bad_resources = conn
        .rpc(
            "registry.register_skill",
            json!({
                "id": "bad", "version": "1", "summary": "s", "body_md": "b",
                "resources": {"../escape.md": "x"}
            }),
        )
        .await;
    assert!(bad_resources.is_err());

    let skill = json!({
        "id": "note-style", "version": "1", "summary": "How to write notes.",
        "body_md": "NOTE-BODY: keep notes short.",
        "resources": {"references/format.md": "FORMAT-CONTENT"}
    });
    conn.rpc("registry.register_skill", skill.clone())
        .await
        .unwrap();
    let mut changed = skill.clone();
    changed["resources"]["references/format.md"] = json!("OTHER");
    assert!(
        conn.rpc("registry.register_skill", changed).await.is_err(),
        "a skill's resources are immutable like its body"
    );
    conn.rpc(
        "registry.register_tool",
        json!({
            "name": "note_add", "description": "Add a note.",
            "params_schema": {"type": "object", "properties": {"text": {"type": "string"}}},
            "concurrency": "exclusive", "trust": "trusted"
        }),
    )
    .await
    .unwrap();

    let missing_tool = conn
        .rpc(
            "registry.register_plugin",
            json!({"name": "broken", "tools": ["nope"]}),
        )
        .await;
    assert!(missing_tool.is_err());
    let builtin_clash = conn
        .rpc("registry.register_plugin", json!({"name": "sandbox"}))
        .await;
    assert!(builtin_clash.is_err());

    let plugin = json!({
        "name": "notes",
        "description": "Note taking.",
        "tools": ["note_add"],
        "skills": ["note-style"],
        "instructions": "NOTES-INSTRUCTIONS: write things down."
    });
    conn.rpc("registry.register_plugin", plugin.clone())
        .await
        .unwrap();
    conn.rpc("registry.register_plugin", plugin.clone())
        .await
        .expect("registering the same plugin again is a no-op");
    let mut different = plugin.clone();
    different["instructions"] = json!("Something else.");
    assert!(
        conn.rpc("registry.register_plugin", different)
            .await
            .is_err()
    );

    let unknown = conn
        .rpc(
            "template.upsert",
            json!({"id": "bad", "model": "scripted/m1", "plugins": ["nope"]}),
        )
        .await;
    assert!(
        unknown
            .unwrap_err()
            .message
            .contains("unknown plugin 'nope'")
    );

    conn.rpc(
        "template.upsert",
        json!({
            "id": "coder", "model": "scripted/m1", "instructions": "Code well.",
            "plugins": ["sandbox", "notes"]
        }),
    )
    .await
    .unwrap();
    conn.rpc(
        "registry.register_template",
        json!({
            "id": "full", "version": "1", "persona": "Full.",
            "model_policy": {"primary": {"provider": "scripted", "model": "m1"}},
            "ports": [{"id": "ask", "output_schema": null, "stream_mode": "LiveText",
                       "has_verifier_gate": false, "max_gate_retries": 0}],
            "plugins": ["sandbox"]
        }),
    )
    .await
    .unwrap();

    let listed = conn
        .rpc(
            "registry.list",
            json!({"include": ["plugins", "templates", "skills"]}),
        )
        .await
        .unwrap();
    let plugins = listed["plugins"].as_array().unwrap();
    let find = |name: &str| plugins.iter().find(|p| p["name"] == name).unwrap().clone();
    assert_eq!(find("sandbox")["source"], "builtin");
    assert_eq!(
        find("sandbox")["tools"],
        json!(["bash", "read_file", "write_file", "edit_file", "list_files"])
    );
    assert_eq!(find("notes")["source"], "host");
    assert_eq!(find("notes")["tools"], json!(["note_add"]));
    assert_eq!(find("notes")["skills"], json!(["note-style"]));
    let coder = listed["templates"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["id"] == "coder")
        .unwrap();
    assert_eq!(coder["plugins"], json!(["sandbox", "notes"]));
    let skills = listed["skills"].as_array().unwrap();
    assert_eq!(skills[0]["resources"], json!(["references/format.md"]));

    let dispatched = conn
        .rpc(
            "instance.dispatch",
            json!({"instance_id": "coder:u1", "port_id": "chat", "payload": {"message": "go"}}),
        )
        .await
        .unwrap();
    let turn_id = dispatched["turn_id"].as_str().unwrap().to_string();
    let mut note_calls = 0;
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            match read_frame(&mut conn.reader).await.unwrap() {
                WireFrame::Request { id, method, params } if method == "host.invoke_tool" => {
                    assert_eq!(params["tool_name"], "note_add");
                    note_calls += 1;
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
                    break;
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
    assert_eq!(note_calls, 1);

    let requests = provider.seen_requests();
    let first = &requests[0];
    let names: Vec<&str> = first
        .layer1_direct_tools
        .iter()
        .map(|t| t.name.as_str())
        .collect();
    for expected in [
        "bash",
        "write_file",
        "note_add",
        "load_skill",
        "read_skill_resource",
    ] {
        assert!(
            names.contains(&expected),
            "{expected} missing from {names:?}"
        );
    }
    assert!(first.layer1_persona.starts_with("Code well."));
    assert!(first.layer1_persona.contains("<plugin name=\"sandbox\">"));
    assert!(first.layer1_persona.contains("NOTES-INSTRUCTIONS"));
    assert!(!first.layer1_persona.contains("NOTE-BODY"));

    assert!(!tool_result(&requests, "c_write").1);
    assert_eq!(tool_result(&requests, "c_note"), (json!("noted"), false));
    let (loaded, is_error) = tool_result(&requests, "c_skill");
    assert!(!is_error);
    assert_eq!(loaded["resources"], json!(["references/format.md"]));
    assert!(loaded.to_string().contains("NOTE-BODY"));
    assert!(!loaded.to_string().contains("FORMAT-CONTENT"));

    let workspace =
        SandboxPlugin::new(&sandbox_root).workspace_dir(&InstanceId::new("coder", "u1"));
    assert_eq!(
        std::fs::read_to_string(workspace.join("notes/a.txt")).unwrap(),
        "hello"
    );

    shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(5), daemon).await;
    let _ = std::fs::remove_dir_all(&sandbox_root);
}
