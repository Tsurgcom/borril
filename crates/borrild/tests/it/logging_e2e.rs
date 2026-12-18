use borrild::wire::{WireFrame, read_frame, write_frame};
use serde_json::{Value, json};
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio::process::{ChildStdin, ChildStdout};

const PROBE: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../borril-plugins/tests/fixtures/probe.wasm"
);

fn sse(events: &[Value]) -> String {
    events
        .iter()
        .map(|e| format!("event: {}\ndata: {e}\n\n", e["type"].as_str().unwrap()))
        .collect()
}

fn tool_use(id: &str, name: &str, args: Value) -> String {
    sse(&[
        json!({"type": "message_start", "message": {"usage": {"input_tokens": 20}}}),
        json!({"type": "content_block_start", "index": 0, "content_block": {"type": "tool_use", "id": id, "name": name, "input": {}}}),
        json!({"type": "content_block_delta", "index": 0, "delta": {"type": "input_json_delta", "partial_json": args.to_string()}}),
        json!({"type": "content_block_stop", "index": 0}),
        json!({"type": "message_delta", "delta": {"stop_reason": "tool_use"}, "usage": {"output_tokens": 5}}),
        json!({"type": "message_stop"}),
    ])
}

fn text_reply(text: &str) -> String {
    sse(&[
        json!({"type": "message_start", "message": {"usage": {"input_tokens": 20}}}),
        json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}),
        json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": text}}),
        json!({"type": "message_delta", "delta": {"stop_reason": "end_turn"}, "usage": {"output_tokens": 5}}),
        json!({"type": "message_stop"}),
    ])
}

async fn mock_model(replies: Vec<String>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        for reply in replies {
            let (stream, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(stream);
            let mut content_length = 0;
            loop {
                let mut line = String::new();
                stream.read_line(&mut line).await.unwrap();
                if line == "\r\n" || line.is_empty() {
                    break;
                }
                if let Some((name, value)) = line.split_once(':')
                    && name.eq_ignore_ascii_case("content-length")
                {
                    content_length = value.trim().parse().unwrap();
                }
            }
            let mut body = vec![0; content_length];
            stream.read_exact(&mut body).await.unwrap();
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
                reply.len()
            );
            stream
                .get_mut()
                .write_all(response.as_bytes())
                .await
                .unwrap();
            stream.get_mut().shutdown().await.unwrap();
        }
    });
    format!("http://{addr}")
}

async fn rpc(
    stdout: &mut ChildStdout,
    stdin: &mut ChildStdin,
    id: u64,
    method: &str,
    params: Value,
) -> Value {
    write_frame(stdin, WireFrame::request(json!(id), method, params))
        .await
        .unwrap();
    loop {
        match read_frame(stdout).await.unwrap() {
            WireFrame::Response { id: rid, result } if rid == json!(id) => {
                return result.unwrap_or_else(|e| panic!("{method} failed: {e:?}"));
            }
            WireFrame::Notification { .. } => {}
            other => panic!("unexpected frame: {other:?}"),
        }
    }
}

#[tokio::test]
async fn wasm_plugin_log_lines_go_to_stderr_and_stdout_carries_only_frames() {
    let base_url = mock_model(vec![
        tool_use(
            "toolu_log",
            "log",
            json!({"text": "probe says hello", "level": "info", "times": 1}),
        ),
        text_reply("Logged."),
    ])
    .await;
    let mut child = tokio::process::Command::new(env!("CARGO_BIN_EXE_borrild"))
        .args([
            "--stdio",
            "--db",
            ":memory:",
            "--plugin",
            PROBE,
            "--log-format",
            "json",
        ])
        .env_remove("RUST_LOG")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .expect("spawn borrild");
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = child.stdout.take().unwrap();
    let stderr = child.stderr.take().unwrap();
    let (line_tx, mut line_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
    let stderr_task = tokio::spawn(async move {
        let mut lines = BufReader::new(stderr).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            let _ = line_tx.send(line);
        }
    });

    let hello = json!({"protocol_version": "0.15", "host_id": "log-host", "role": "host"});
    rpc(&mut stdout, &mut stdin, 1, "host.hello", hello).await;
    rpc(
        &mut stdout,
        &mut stdin,
        2,
        "registry.register_provider",
        json!({"id": "mock", "kind": "anthropic", "base_url": base_url, "api_key": "sk-mock"}),
    )
    .await;
    rpc(
        &mut stdout,
        &mut stdin,
        3,
        "template.upsert",
        json!({"id": "logger", "model": "mock/claude-sonnet-4-5", "plugins": ["probe"]}),
    )
    .await;
    let dispatched = rpc(
        &mut stdout,
        &mut stdin,
        4,
        "instance.dispatch",
        json!({"instance_id": "logger:u1", "port_id": "chat", "payload": {"message": "log it"}}),
    )
    .await;
    let turn_id = dispatched["turn_id"].as_str().unwrap().to_string();

    let plugin_line = tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            let line = line_rx
                .recv()
                .await
                .expect("stderr closed before the log line");
            let entry: Value = serde_json::from_str(&line)
                .unwrap_or_else(|e| panic!("stderr line is not JSON ({e}): {line}"));
            if entry["fields"]["message"] == "probe says hello 0" {
                return entry;
            }
        }
    })
    .await
    .expect("the plugin's log line reaches stderr");
    assert_eq!(plugin_line["level"], "INFO");
    assert_eq!(plugin_line["target"], "borril_plugins::wasm");
    assert_eq!(plugin_line["fields"]["plugin"], "probe");
    assert_eq!(plugin_line["fields"]["tool"], "log");

    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            match read_frame(&mut stdout).await.unwrap() {
                WireFrame::Notification { method, params }
                    if method == "turn.completed" && params["turn_id"] == turn_id =>
                {
                    break;
                }
                WireFrame::Notification { .. } => {}
                other => panic!("unexpected frame: {other:?}"),
            }
        }
    })
    .await
    .expect("the turn completes");

    drop(stdin);
    let mut rest = Vec::new();
    tokio::time::timeout(Duration::from_secs(20), stdout.read_to_end(&mut rest))
        .await
        .expect("stdout closes after stdin does")
        .unwrap();
    let mut remaining = rest.as_slice();
    while !remaining.is_empty() {
        read_frame(&mut remaining)
            .await
            .unwrap_or_else(|e| panic!("stdout holds a non-frame byte sequence: {e:?}"));
    }
    let status = tokio::time::timeout(Duration::from_secs(20), child.wait())
        .await
        .expect("borrild exits")
        .unwrap();
    assert!(status.success(), "borrild exited with {status}");
    stderr_task.await.unwrap();
    while let Ok(line) = line_rx.try_recv() {
        serde_json::from_str::<Value>(&line)
            .unwrap_or_else(|e| panic!("stderr line is not JSON ({e}): {line}"));
    }
}

#[tokio::test]
async fn an_invalid_log_level_flag_is_a_usage_error() {
    let output = tokio::process::Command::new(env!("CARGO_BIN_EXE_borrild"))
        .args(["--stdio", "--db", ":memory:", "--log-level", "borrild=loud"])
        .stdin(Stdio::null())
        .output()
        .await
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
    assert!(output.stdout.is_empty());
    assert!(String::from_utf8_lossy(&output.stderr).contains("invalid log filter"));
}
