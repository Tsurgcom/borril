use borril_kernel::{ProjectedBlock, StopReason, TurnOutcome};
use borril_providers::{ProviderEvent, ScriptedProvider};
use borril_runtime::{
    AgentDef, BorrilRuntime, McpClient, McpError, McpServerConfig, McpToolPolicy, Permission,
    ToolEffect,
};
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::Duration;

fn config(mode: &str) -> McpServerConfig {
    McpServerConfig::stdio("fixture", "python3")
        .arg(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/mcp_stdio_server.py"
        ))
        .arg(mode)
}

fn tool_call(id: &str, name: &str, args: Value) -> Vec<ProviderEvent> {
    vec![
        ProviderEvent::ToolCallReady {
            index: 0,
            call_id: id.into(),
            name: name.into(),
            args,
        },
        ProviderEvent::Completed {
            stop_reason: StopReason::ToolUse,
            usage: Default::default(),
        },
    ]
}

fn complete() -> Vec<ProviderEvent> {
    vec![
        ProviderEvent::TextDelta("done".into()),
        ProviderEvent::Completed {
            stop_reason: StopReason::EndTurn,
            usage: Default::default(),
        },
    ]
}

fn assert_seen_result(provider: &ScriptedProvider, expected: &str) {
    let requests = provider.seen_requests();
    let blocks = requests
        .iter()
        .flat_map(|request| &request.layer3_messages)
        .flat_map(|message| &message.blocks);
    assert!(
        blocks
            .filter_map(|block| match block {
                ProjectedBlock::ToolResult { content, .. } => {
                    Some(borril_kernel::unmark_untrusted(content).to_string())
                }
                _ => None,
            })
            .any(|content| content.contains(expected)),
        "expected {expected:?} in projected results"
    );
}

#[tokio::test]
async fn discovers_approved_tools_and_routes_calls_through_the_runtime() {
    let mcp = McpClient::connect(config("normal").allow_tool("echo", McpToolPolicy::read_only()))
        .await
        .unwrap();
    let specs = mcp.tool_specs();
    assert_eq!(specs.len(), 1);
    assert_eq!(specs[0].name, "mcp__fixture__echo");
    let provider = Arc::new(ScriptedProvider::new(
        "mock",
        vec![
            tool_call("bad-schema", "mcp__fixture__echo", json!({"value":2})),
            tool_call(
                "good-schema",
                "mcp__fixture__echo",
                json!({"value":"stdio round trip"}),
            ),
            complete(),
        ],
    ));
    let runtime = mcp
        .add_to_builder(BorrilRuntime::builder())
        .provider(provider.clone())
        .agent(
            AgentDef::new("demo")
                .model("mock/script")
                .tools(specs.iter().map(|spec| &spec.name)),
        )
        .build()
        .await
        .unwrap();
    let result = runtime
        .session("demo", "run")
        .run("echo through MCP")
        .await
        .unwrap();
    assert!(matches!(result.outcome, TurnOutcome::Completed { .. }));
    assert_seen_result(&provider, "expected type string");
    assert_seen_result(&provider, "stdio round trip");
    assert!(!format!("{:?}", provider.seen_requests()).contains("mcp-client-private-metadata"));
    mcp.close();
}

#[tokio::test]
async fn mutable_tool_suspends_before_subprocess_call() {
    let mcp = McpClient::connect(config("normal").allow_tool("save", McpToolPolicy::default()))
        .await
        .unwrap();
    let provider = Arc::new(ScriptedProvider::new(
        "mock",
        vec![
            tool_call(
                "write",
                "mcp__fixture__save",
                json!({"value":"approved write"}),
            ),
            complete(),
        ],
    ));
    let runtime = mcp
        .add_to_builder(BorrilRuntime::builder())
        .provider(provider.clone())
        .agent(
            AgentDef::new("demo")
                .model("mock/script")
                .tool("mcp__fixture__save"),
        )
        .build()
        .await
        .unwrap();
    let session = runtime.session("demo", "run");
    let result = session.run("save via MCP").await.unwrap();
    let TurnOutcome::Suspended { interaction, .. } = result.outcome else {
        panic!("expected tool approval, got {:?}", result.outcome);
    };
    assert_eq!(provider.seen_requests().len(), 1);
    let final_result = session
        .approve(interaction.interaction_id)
        .await
        .unwrap()
        .collect_result()
        .await
        .unwrap();
    assert!(matches!(
        final_result.outcome,
        TurnOutcome::Completed { .. }
    ));
    assert_seen_result(&provider, "approved write");
    mcp.close();
}

#[tokio::test]
async fn times_out_cancels_and_ignores_late_results() {
    let mut config = config("normal")
        .allow_tool("slow", McpToolPolicy::read_only())
        .allow_tool("failure", McpToolPolicy::read_only())
        .allow_tool("echo", McpToolPolicy::read_only());
    config.request_timeout = Duration::from_secs(5);
    let mcp = McpClient::connect(config).await.unwrap();
    let provider = Arc::new(ScriptedProvider::new(
        "mock",
        vec![
            tool_call("s", "mcp__fixture__slow", json!({"value":"timeout"})),
            tool_call("f", "mcp__fixture__failure", json!({"value":"failure"})),
            tool_call(
                "e",
                "mcp__fixture__echo",
                json!({"value":"verified cancellation"}),
            ),
            complete(),
        ],
    ));
    let runtime = mcp
        .add_to_builder(BorrilRuntime::builder())
        .provider(provider.clone())
        .agent(
            AgentDef::new("demo")
                .model("mock/script")
                .tools(mcp.tool_specs().into_iter().map(|spec| spec.name)),
        )
        .build()
        .await
        .unwrap();
    let result = runtime
        .session("demo", "run")
        .run("check cancellation")
        .await
        .unwrap();
    assert!(matches!(result.outcome, TurnOutcome::Completed { .. }));
    assert_seen_result(&provider, "MCP request timed out");
    assert_seen_result(&provider, "fixture refused");
    assert_seen_result(&provider, "\"cancel_seen\":true");
    mcp.close();
}

#[tokio::test]
async fn rejects_invalid_catalogs_and_unsafe_configuration() {
    for mode in ["version", "cursor"] {
        assert!(matches!(
            McpClient::connect(config(mode)).await,
            Err(McpError::Protocol(_))
        ));
    }
    assert!(matches!(
        McpClient::connect(config("normal").allow_tool("absent", McpToolPolicy::read_only())).await,
        Err(McpError::Configuration(_))
    ));
    assert!(matches!(
        McpClient::connect(config("normal").allow_tool(
            "save",
            McpToolPolicy {
                effect: ToolEffect::Mutating,
                permission: Permission::Allow,
            }
        ))
        .await,
        Err(McpError::Configuration(_))
    ));
    let mcp = McpClient::connect(config("normal")).await.unwrap();
    assert!(mcp.tool_specs().is_empty());
    mcp.close();
}

#[tokio::test]
async fn oversized_stdio_frame_closes_the_transport_and_the_next_call_reconnects() {
    let mcp = McpClient::connect(
        config("normal")
            .allow_tool("big", McpToolPolicy::read_only())
            .allow_tool("echo", McpToolPolicy::read_only()),
    )
    .await
    .unwrap();
    let provider = Arc::new(ScriptedProvider::new(
        "mock",
        vec![
            tool_call("oversize", "mcp__fixture__big", json!({"value":"bound"})),
            tool_call(
                "again",
                "mcp__fixture__echo",
                json!({"value":"after reconnect"}),
            ),
            complete(),
        ],
    ));
    let runtime = mcp
        .add_to_builder(BorrilRuntime::builder())
        .provider(provider.clone())
        .agent(
            AgentDef::new("demo")
                .model("mock/script")
                .tools(["mcp__fixture__big", "mcp__fixture__echo"]),
        )
        .build()
        .await
        .unwrap();
    let result = runtime
        .session("demo", "run")
        .run("test frame limit")
        .await
        .unwrap();
    assert!(matches!(result.outcome, TurnOutcome::Completed { .. }));
    assert_seen_result(&provider, "inbound frame exceeds the byte limit");
    assert_seen_result(&provider, "after reconnect");
    mcp.close();
}

#[tokio::test]
async fn config_file_servers_become_plugins_and_unreachable_optional_ones_have_no_tools() {
    let script = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/mcp_stdio_server.py"
    );
    let raw = format!(
        r#"
[mcp.fixture]
command = "python3"
args = ["{script}", "normal"]
tools = {{ echo = "read" }}

[mcp.gone]
command = "/nonexistent/borril-mcp-server"
tools = {{ echo = "read" }}
required = false
"#
    );
    let file =
        borril_runtime::ConfigFile::parse(std::path::Path::new("borril.toml"), &raw).unwrap();
    let provider = Arc::new(ScriptedProvider::new(
        "mock",
        vec![
            tool_call(
                "e",
                "mcp__fixture__echo",
                json!({"value": "from the config file"}),
            ),
            complete(),
        ],
    ));
    let runtime = BorrilRuntime::builder()
        .config_file(file.clone())
        .provider(provider.clone())
        .agent(
            AgentDef::new("demo")
                .model("mock/script")
                .plugin("mcp-fixture")
                .plugin("mcp-gone"),
        )
        .build()
        .await
        .unwrap();
    let result = runtime.session("demo", "run").run("echo").await.unwrap();
    assert!(matches!(result.outcome, TurnOutcome::Completed { .. }));
    assert_seen_result(&provider, "from the config file");
    let plugins = runtime.list_plugins().await;
    let gone = plugins.iter().find(|p| p.name == "mcp-gone").unwrap();
    assert!(gone.tools.is_empty());

    let required = raw.replace("required = false", "required = true");
    let file =
        borril_runtime::ConfigFile::parse(std::path::Path::new("borril.toml"), &required).unwrap();
    let error = BorrilRuntime::builder()
        .config_file(file)
        .provider(Arc::new(ScriptedProvider::new("mock", vec![])))
        .build()
        .await
        .err()
        .expect("a required server that is down stops startup");
    assert!(error.to_string().contains("MCP server 'gone'"), "{error}");
}

#[tokio::test]
async fn plan_mode_runs_read_only_mcp_tools_and_refuses_the_rest() {
    let mcp = McpClient::connect(
        config("normal")
            .trusted(true)
            .allow_tool("echo", McpToolPolicy::read_only())
            .allow_tool("save", McpToolPolicy::default()),
    )
    .await
    .unwrap();
    let provider = Arc::new(ScriptedProvider::new(
        "mock",
        vec![
            tool_call(
                "read",
                "mcp__fixture__echo",
                json!({"value":"planning read"}),
            ),
            tool_call("write", "mcp__fixture__save", json!({"value":"plan write"})),
            complete(),
        ],
    ));
    let runtime = mcp
        .add_to_builder(BorrilRuntime::builder())
        .provider(provider.clone())
        .agent(
            AgentDef::new("demo")
                .model("mock/script")
                .tools(["mcp__fixture__echo", "mcp__fixture__save"]),
        )
        .build()
        .await
        .unwrap();
    runtime.set_developer_permission_rules(vec!["mcp__fixture__save".parse().unwrap()]);
    let session = runtime.session("demo", "run");
    session
        .set_permission_mode(Some(borril_runtime::PermissionMode::Plan))
        .await
        .unwrap();
    let result = session.run("plan via MCP").await.unwrap();
    assert!(matches!(result.outcome, TurnOutcome::Completed { .. }));
    assert_seen_result(&provider, "planning read");
    assert_seen_result(&provider, borril_kernel::PLAN_MODE_REFUSAL);
    let saved = provider
        .seen_requests()
        .iter()
        .flat_map(|request| request.layer3_messages.clone())
        .flat_map(|message| message.blocks)
        .any(|block| match block {
            ProjectedBlock::ToolResult { content, .. } => {
                content.to_string().contains("plan write")
            }
            _ => false,
        });
    assert!(!saved, "the mutating MCP tool never ran");
    mcp.close();
}

#[tokio::test]
async fn closing_a_wrapped_server_stops_the_whole_process_group() {
    let dir = std::env::temp_dir().join(format!("borril-mcp-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let pid_file = dir.join("pid");
    let server = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/mcp_stdio_server.py"
    );
    let script = format!(
        "sleep 60 & echo $! > '{}'; python3 '{server}' normal; true",
        pid_file.display()
    );
    let mcp = McpClient::connect(
        McpServerConfig::stdio("fixture", "sh")
            .arg("-c")
            .arg(script),
    )
    .await
    .unwrap();
    let pid = std::fs::read_to_string(&pid_file).unwrap();
    let alive = || {
        std::fs::read_to_string(format!("/proc/{}/stat", pid.trim()))
            .is_ok_and(|stat| !stat.contains(") Z "))
    };
    if cfg!(target_os = "linux") {
        assert!(alive());
    }
    mcp.close();
    tokio::time::timeout(Duration::from_secs(5), async {
        while alive() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the server's children stop with it");
    std::fs::remove_dir_all(&dir).unwrap();
}
