use borril_kernel::{ProjectedBlock, StopReason, TurnOutcome};
use borril_providers::{ProviderEvent, ScriptedProvider};
use borril_runtime::{
    AgentDef, BorrilRuntime, McpClient, McpError, McpServerConfig, McpToolPolicy,
};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Modern,
    Legacy,
    LegacyRpcError,
    Redirect,
}

#[derive(Clone, Debug)]
struct Seen {
    verb: String,
    headers: BTreeMap<String, String>,
    body: Value,
}

#[derive(Clone)]
struct Server {
    url: String,
    seen: Arc<Mutex<Vec<Seen>>>,
}

impl Server {
    async fn start(mode: Mode) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/mcp", listener.local_addr().unwrap());
        let seen = Arc::new(Mutex::new(Vec::new()));
        let state = Arc::new(Mutex::new(State::default()));
        let recorded = seen.clone();
        tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    return;
                };
                let recorded = recorded.clone();
                let state = state.clone();
                tokio::spawn(async move {
                    let _ = serve(stream, mode, recorded, state).await;
                });
            }
        });
        Self { url, seen }
    }

    fn seen(&self) -> Vec<Seen> {
        self.seen.lock().unwrap().clone()
    }
}

#[derive(Default)]
struct State {
    sessions: u32,
    calls: u32,
}

async fn read_request(
    stream: &mut TcpStream,
) -> Option<(String, BTreeMap<String, String>, Vec<u8>)> {
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 4096];
    let header_end = loop {
        if let Some(index) = buffer.windows(4).position(|w| w == b"\r\n\r\n") {
            break index;
        }
        let read = stream.read(&mut chunk).await.ok()?;
        if read == 0 {
            return None;
        }
        buffer.extend_from_slice(&chunk[..read]);
    };
    let head = String::from_utf8_lossy(&buffer[..header_end]).to_string();
    let mut lines = head.split("\r\n");
    let verb = lines.next()?.split(' ').next()?.to_string();
    let headers: BTreeMap<String, String> = lines
        .filter_map(|line| line.split_once(':'))
        .map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_string()))
        .collect();
    let length: usize = headers
        .get("content-length")
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    let mut body = buffer[header_end + 4..].to_vec();
    while body.len() < length {
        let read = stream.read(&mut chunk).await.ok()?;
        if read == 0 {
            break;
        }
        body.extend_from_slice(&chunk[..read]);
    }
    Some((verb, headers, body))
}

async fn respond(stream: &mut TcpStream, status: &str, headers: &[(&str, String)], body: &str) {
    let mut out = format!(
        "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n",
        body.len()
    );
    for (name, value) in headers {
        out.push_str(&format!("{name}: {value}\r\n"));
    }
    out.push_str("\r\n");
    out.push_str(body);
    let _ = stream.write_all(out.as_bytes()).await;
    let _ = stream.shutdown().await;
}

fn tools() -> Value {
    json!({"tools": [
        {"name": "echo", "description": "Echo a value", "inputSchema": {
            "type": "object",
            "properties": {"value": {"type": "string", "x-mcp-header": "Value"}},
            "required": ["value"]
        }}
    ]})
}

async fn serve(
    mut stream: TcpStream,
    mode: Mode,
    seen: Arc<Mutex<Vec<Seen>>>,
    state: Arc<Mutex<State>>,
) -> Option<()> {
    let (verb, headers, body) = read_request(&mut stream).await?;
    let message: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    seen.lock().unwrap().push(Seen {
        verb: verb.clone(),
        headers: headers.clone(),
        body: message.clone(),
    });
    let json_type = ("Content-Type", "application/json".to_string());
    if mode == Mode::Redirect {
        respond(
            &mut stream,
            "307 Temporary Redirect",
            &[("Location", "http://127.0.0.1:1/mcp".into())],
            "",
        )
        .await;
        return Some(());
    }
    if verb == "DELETE" {
        respond(&mut stream, "200 OK", &[], "").await;
        return Some(());
    }
    let id = message.get("id").cloned();
    let method = message["method"].as_str().unwrap_or("").to_string();
    match mode {
        Mode::Modern => {
            let version_ok = headers.get("mcp-protocol-version").map(String::as_str)
                == Some("2026-07-28")
                && message.pointer("/params/_meta/io.modelcontextprotocol~1protocolVersion")
                    == Some(&json!("2026-07-28"))
                && headers.get("mcp-method") == Some(&method);
            if !version_ok {
                let error = json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32020, "message": "header mismatch"}});
                respond(
                    &mut stream,
                    "400 Bad Request",
                    &[json_type],
                    &error.to_string(),
                )
                .await;
                return Some(());
            }
            let result = match method.as_str() {
                "server/discover" => json!({
                    "resultType": "complete",
                    "supportedVersions": ["2026-07-28"],
                    "capabilities": {"tools": {}},
                    "ttlMs": 0,
                    "cacheScope": "private"
                }),
                "tools/list" => tools(),
                "tools/call" => {
                    let value = message
                        .pointer("/params/arguments/value")
                        .cloned()
                        .unwrap_or(Value::Null);
                    json!({
                        "resultType": "complete",
                        "content": [{"type": "text", "text": format!(
                            "echo {} name={} param={} auth={}",
                            value.as_str().unwrap_or(""),
                            headers.get("mcp-name").cloned().unwrap_or_default(),
                            headers.get("mcp-param-value").cloned().unwrap_or_default(),
                            headers.get("authorization").cloned().unwrap_or_default(),
                        )}]
                    })
                }
                _ => {
                    let error = json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32601, "message": "Method not found"}});
                    respond(
                        &mut stream,
                        "404 Not Found",
                        &[json_type],
                        &error.to_string(),
                    )
                    .await;
                    return Some(());
                }
            };
            let reply = json!({"jsonrpc": "2.0", "id": id, "result": result});
            respond(&mut stream, "200 OK", &[json_type], &reply.to_string()).await;
        }
        Mode::Legacy | Mode::LegacyRpcError => {
            if method == "server/discover" && mode == Mode::LegacyRpcError {
                let error = json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32601, "message": "Method not found"}});
                respond(&mut stream, "200 OK", &[json_type], &error.to_string()).await;
                return Some(());
            }
            if method == "server/discover" {
                respond(&mut stream, "400 Bad Request", &[], "").await;
                return Some(());
            }
            if method == "initialize" {
                let session = {
                    let mut state = state.lock().unwrap();
                    state.sessions += 1;
                    format!("session-{}", state.sessions)
                };
                let reply = json!({"jsonrpc": "2.0", "id": id, "result": {
                    "protocolVersion": "2025-11-25",
                    "capabilities": {"tools": {}},
                    "serverInfo": {"name": "legacy", "version": "1"}
                }});
                respond(
                    &mut stream,
                    "200 OK",
                    &[json_type, ("Mcp-Session-Id", session)],
                    &reply.to_string(),
                )
                .await;
                return Some(());
            }
            let current = format!("session-{}", state.lock().unwrap().sessions);
            if headers.get("mcp-session-id") != Some(&current) {
                respond(&mut stream, "404 Not Found", &[], "").await;
                return Some(());
            }
            if id.is_none() {
                respond(&mut stream, "202 Accepted", &[], "").await;
                return Some(());
            }
            match method.as_str() {
                "tools/list" => {
                    let reply = json!({"jsonrpc": "2.0", "id": id, "result": tools()});
                    respond(&mut stream, "200 OK", &[json_type], &reply.to_string()).await;
                }
                "tools/call" => {
                    let expire = {
                        let mut state = state.lock().unwrap();
                        state.calls += 1;
                        state.calls == 2
                    };
                    if expire {
                        state.lock().unwrap().sessions += 1;
                        respond(&mut stream, "404 Not Found", &[], "").await;
                        return Some(());
                    }
                    let value = message
                        .pointer("/params/arguments/value")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let progress = json!({"jsonrpc": "2.0", "method": "notifications/progress", "params": {"progress": 1}});
                    let reply = json!({"jsonrpc": "2.0", "id": id, "result": {
                        "content": [{"type": "text", "text": format!("legacy {value} via {current}")}]
                    }});
                    let body = format!("id: 1\ndata:\n\ndata: {progress}\n\ndata: {reply}\n\n");
                    respond(
                        &mut stream,
                        "200 OK",
                        &[("Content-Type", "text/event-stream".into())],
                        &body,
                    )
                    .await;
                }
                _ => respond(&mut stream, "400 Bad Request", &[], "").await,
            }
        }
        Mode::Redirect => {}
    }
    Some(())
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

fn results(provider: &ScriptedProvider) -> Vec<String> {
    provider
        .seen_requests()
        .last()
        .map(|request| {
            request
                .layer3_messages
                .iter()
                .flat_map(|message| &message.blocks)
                .filter_map(|block| match block {
                    ProjectedBlock::ToolResult { content, .. } => Some(content.to_string()),
                    _ => None,
                })
                .collect()
        })
        .unwrap_or_default()
}

async fn run_calls(client: &McpClient, calls: Vec<(&str, Value)>) -> (Vec<String>, bool) {
    let mut script: Vec<Vec<ProviderEvent>> = calls
        .iter()
        .enumerate()
        .map(|(i, (name, args))| tool_call(&format!("c{i}"), name, args.clone()))
        .collect();
    script.push(complete());
    let provider = Arc::new(ScriptedProvider::new("mock", script));
    let runtime = BorrilRuntime::builder()
        .provider(provider.clone())
        .plugin(client.clone())
        .agent(
            AgentDef::new("demo")
                .model("mock/script")
                .plugin(format!("mcp-{}", client.config().namespace)),
        )
        .build()
        .await
        .unwrap();
    let session = runtime.session("demo", "run");
    let result = session.run("use MCP over HTTP").await.unwrap();
    assert!(
        matches!(result.outcome, TurnOutcome::Completed { .. }),
        "{:?}",
        result.outcome
    );
    let tainted = runtime
        .inspect(session.instance_id())
        .await
        .unwrap()
        .unwrap()
        .tainted;
    (results(&provider), tainted)
}

#[tokio::test]
async fn modern_server_gets_request_metadata_and_its_output_is_untrusted() {
    let server = Server::start(Mode::Modern).await;
    let client = McpClient::connect(
        McpServerConfig::http("web", &server.url)
            .header("Authorization", "Bearer secret-token")
            .allow_tool("echo", McpToolPolicy::read_only()),
    )
    .await
    .unwrap();
    assert_eq!(client.tool_specs()[0].name, "mcp__web__echo");
    let (results, tainted) =
        run_calls(&client, vec![("mcp__web__echo", json!({"value": "héllo"}))]).await;
    let text = results.join("\n");
    assert!(text.contains("<untrusted_data"), "{text}");
    assert!(text.contains("echo héllo name=echo"), "{text}");
    assert!(text.contains("param==?base64?aMOpbGxv?="), "{text}");
    assert!(text.contains("auth=Bearer secret-token"), "{text}");
    assert!(tainted);
    assert!(
        server
            .seen()
            .iter()
            .all(|s| !s.headers.contains_key("mcp-session-id"))
    );
    assert!(
        server
            .seen()
            .iter()
            .all(|s| s.body["method"] != "initialize")
    );
    client.close();
}

#[tokio::test]
async fn legacy_server_uses_a_session_reads_event_streams_and_starts_again_on_expiry() {
    let server = Server::start(Mode::Legacy).await;
    let client = McpClient::connect(
        McpServerConfig::http("old", &server.url)
            .allow_tool("echo", McpToolPolicy::read_only())
            .trusted(true),
    )
    .await
    .unwrap();
    let (results, tainted) = run_calls(
        &client,
        vec![
            ("mcp__old__echo", json!({"value": "one"})),
            ("mcp__old__echo", json!({"value": "two"})),
        ],
    )
    .await;
    let text = results.join("\n");
    assert!(text.contains("legacy one via session-1"), "{text}");
    assert!(text.contains("legacy two via session-3"), "{text}");
    assert!(!text.contains("<untrusted_data"), "{text}");
    assert!(!tainted);
    let seen = server.seen();
    let calls: Vec<&Seen> = seen
        .iter()
        .filter(|s| s.body["method"] == "tools/call")
        .collect();
    assert!(
        calls.iter().all(
            |s| s.headers.get("mcp-protocol-version").map(String::as_str) == Some("2025-11-25")
        )
    );
    client.close();
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    assert!(server.seen().iter().any(|s| s.verb == "DELETE"));
}

#[tokio::test]
async fn redirects_are_refused() {
    let server = Server::start(Mode::Redirect).await;
    let error = McpClient::connect(
        McpServerConfig::http("moved", &server.url).header("Authorization", "Bearer secret"),
    )
    .await
    .err()
    .expect("a redirect must fail");
    assert!(matches!(error, McpError::Http(_)), "{error}");
    assert_eq!(server.seen().len(), 1);
}

#[tokio::test]
async fn closed_client_fails_calls_cleanly() {
    let server = Server::start(Mode::Modern).await;
    let client = McpClient::connect(
        McpServerConfig::http("web", &server.url).allow_tool("echo", McpToolPolicy::read_only()),
    )
    .await
    .unwrap();
    client.close();
    let (results, _) = run_calls(&client, vec![("mcp__web__echo", json!({"value": "x"}))]).await;
    assert!(results.join("\n").contains("MCP connection is closed"));
}

#[tokio::test]
async fn a_legacy_server_that_answers_discover_with_an_error_falls_back() {
    let server = Server::start(Mode::LegacyRpcError).await;
    let client = McpClient::connect(
        McpServerConfig::http("old", &server.url).allow_tool("echo", McpToolPolicy::read_only()),
    )
    .await
    .unwrap();
    assert!(
        server
            .seen()
            .iter()
            .any(|s| s.body["method"] == "initialize")
    );
    client.close();
}
