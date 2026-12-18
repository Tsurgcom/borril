use borril_kernel::{ProjectedBlock, ProjectedRequest, StopReason, TokenUsage};
use borril_providers::{ProviderEvent, ScriptedProvider};
use borril_runtime::{BorrilRuntime, OutputHygiene, SqliteStore};
use borrild::BuiltinPlugins;
use borrild::wire::{RpcError, WireFrame, read_frame, write_frame};
use serde_json::{Value, json};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::UnixStream;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

struct Conn<R, W> {
    reader: R,
    writer: W,
    next_id: u64,
}

impl<R: AsyncRead + Unpin, W: AsyncWrite + Unpin> Conn<R, W> {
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
                WireFrame::Notification { .. } => {}
                other => panic!("unexpected frame: {other:?}"),
            }
        }
    }

    async fn hello(&mut self) {
        self.rpc(
            "host.hello",
            json!({"protocol_version": "0.15", "host_id": "net-gate", "role": "host"}),
        )
        .await
        .unwrap();
    }

    async fn plugin_names(&mut self) -> Vec<String> {
        let listed = self
            .rpc("registry.list", json!({"include": ["plugins"]}))
            .await
            .unwrap();
        listed["plugins"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| p["name"].as_str().unwrap().to_owned())
            .collect()
    }

    async fn run_turn(&mut self, instance_id: &str) {
        let dispatched = self
            .rpc(
                "instance.dispatch",
                json!({"instance_id": instance_id, "port_id": "chat", "payload": {"message": "go"}}),
            )
            .await
            .unwrap();
        let turn_id = dispatched["turn_id"].clone();
        tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                if let WireFrame::Notification { method, params } =
                    read_frame(&mut self.reader).await.unwrap()
                {
                    match method.as_str() {
                        "turn.completed" if params["turn_id"] == turn_id => break,
                        "turn.failed" => panic!("turn failed: {params}"),
                        _ => {}
                    }
                }
            }
        })
        .await
        .expect("turn completes");
    }
}

fn bwrap_works() -> bool {
    std::process::Command::new("bwrap")
        .args(["--unshare-all", "--ro-bind", "/", "/", "true"])
        .status()
        .is_ok_and(|s| s.success())
}

fn network_probe(call_id: &str) -> Vec<ProviderEvent> {
    vec![
        ProviderEvent::ToolCallReady {
            index: 0,
            call_id: call_id.into(),
            name: "bash".into(),
            args: json!({"command": "grep -c : /proc/net/dev"}),
        },
        ProviderEvent::Completed {
            stop_reason: StopReason::ToolUse,
            usage: TokenUsage::default(),
        },
    ]
}

fn done() -> Vec<ProviderEvent> {
    vec![
        ProviderEvent::TextDelta("done".into()),
        ProviderEvent::Completed {
            stop_reason: StopReason::EndTurn,
            usage: TokenUsage::default(),
        },
    ]
}

fn interfaces(requests: &[ProjectedRequest], id: &str) -> u32 {
    let content = requests
        .iter()
        .flat_map(|r| r.layer3_messages.iter())
        .flat_map(|m| m.blocks.iter())
        .find_map(|b| match b {
            ProjectedBlock::ToolResult {
                call_id, content, ..
            } if call_id == id => Some(borril_kernel::unmark_untrusted(content)),
            _ => None,
        })
        .unwrap_or_else(|| panic!("no tool result for {id}"));
    content["output"]
        .as_str()
        .unwrap()
        .trim()
        .parse()
        .unwrap_or_else(|_| panic!("unexpected probe output: {content}"))
}

async fn serve(
    network: bool,
    provider: Arc<ScriptedProvider>,
    root: &std::path::Path,
) -> (
    Conn<tokio::net::unix::OwnedReadHalf, tokio::net::unix::OwnedWriteHalf>,
    CancellationToken,
    tokio::task::JoinHandle<()>,
) {
    let rt = BorrilRuntime::new(
        Arc::new(SqliteStore::open_in_memory().unwrap()),
        OutputHygiene::default(),
    );
    rt.register_provider(provider).await;
    let mut plugins = BuiltinPlugins::new(root);
    plugins.sandbox_network = network;
    borrild::register_builtin_plugins(&rt, &plugins)
        .await
        .unwrap();
    let sock: PathBuf =
        std::env::temp_dir().join(format!("borrild_netgate_{}.sock", Uuid::new_v4().simple()));
    let shutdown = CancellationToken::new();
    let daemon = tokio::spawn({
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
    let (reader, writer) = UnixStream::connect(&sock).await.unwrap().into_split();
    let mut conn = Conn {
        reader,
        writer,
        next_id: 0,
    };
    conn.hello().await;
    (conn, shutdown, daemon)
}

#[tokio::test]
async fn without_the_flag_no_host_can_enable_the_networked_sandbox() {
    let root = std::env::temp_dir().join(format!("borrild-netgate-{}", Uuid::new_v4().simple()));
    let provider = Arc::new(ScriptedProvider::new("scripted", vec![]));
    let (mut conn, shutdown, daemon) = serve(false, provider, &root).await;

    let names = conn.plugin_names().await;
    assert!(names.contains(&"sandbox".to_owned()), "{names:?}");
    assert!(!names.contains(&"sandbox-net".to_owned()), "{names:?}");

    let upsert = conn
        .rpc(
            "template.upsert",
            json!({"id": "online", "model": "scripted/m1", "plugins": ["sandbox-net"]}),
        )
        .await
        .unwrap_err();
    assert!(upsert.message.contains("--sandbox-network"), "{upsert:?}");
    assert!(upsert.message.contains("template 'online'"), "{upsert:?}");

    let register = conn
        .rpc(
            "registry.register_template",
            json!({
                "id": "online", "version": "1", "persona": "Online.",
                "model_policy": {"primary": {"provider": "scripted", "model": "m1"}},
                "ports": [{"id": "chat", "output_schema": null, "stream_mode": "LiveText",
                           "has_verifier_gate": false, "max_gate_retries": 0}],
                "plugins": ["sandbox", "sandbox-net"]
            }),
        )
        .await
        .unwrap_err();
    assert!(
        register.message.contains("--sandbox-network"),
        "{register:?}"
    );

    let impostor = conn
        .rpc("registry.register_plugin", json!({"name": "sandbox-net"}))
        .await
        .unwrap_err();
    assert!(impostor.message.contains("reserved"), "{impostor:?}");
    let names = conn.plugin_names().await;
    assert!(!names.contains(&"sandbox-net".to_owned()), "{names:?}");

    conn.rpc(
        "template.upsert",
        json!({"id": "offline", "model": "scripted/m1", "plugins": ["sandbox"]}),
    )
    .await
    .unwrap();

    shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(5), daemon).await;
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn with_the_flag_only_sandbox_net_has_the_network() {
    if !bwrap_works() {
        eprintln!("skipping: bwrap cannot create namespaces here");
        return;
    }
    let root = std::env::temp_dir().join(format!("borrild-netgate-{}", Uuid::new_v4().simple()));
    let provider = Arc::new(ScriptedProvider::new(
        "scripted",
        vec![
            network_probe("offline"),
            done(),
            network_probe("online"),
            done(),
        ],
    ));
    let (mut conn, shutdown, daemon) = serve(true, provider.clone(), &root).await;

    let names = conn.plugin_names().await;
    assert!(names.contains(&"sandbox".to_owned()), "{names:?}");
    assert!(names.contains(&"sandbox-net".to_owned()), "{names:?}");

    for (id, plugin) in [("offline", "sandbox"), ("online", "sandbox-net")] {
        conn.rpc(
            "template.upsert",
            json!({"id": id, "model": "scripted/m1", "plugins": [plugin], "permission_mode": "allow_all"}),
        )
        .await
        .unwrap();
    }
    conn.run_turn("offline:u").await;
    conn.run_turn("online:u").await;

    let requests = provider.seen_requests();
    assert_eq!(
        interfaces(&requests, "offline"),
        1,
        "sandbox stays offline even when the daemon offers the network"
    );
    assert!(
        interfaces(&requests, "online") > 1,
        "sandbox-net shares the host network"
    );

    shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(5), daemon).await;
    let _ = std::fs::remove_dir_all(&root);
}

async fn binary_offers(network: bool) -> (Vec<String>, RpcError) {
    let mut command = tokio::process::Command::new(env!("CARGO_BIN_EXE_borrild"));
    command.args(["--stdio", "--db", ":memory:"]);
    if network {
        command.arg("--sandbox-network");
    }
    let mut child = command
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut conn = Conn {
        reader: child.stdout.take().unwrap(),
        writer: child.stdin.take().unwrap(),
        next_id: 0,
    };
    conn.hello().await;
    let names = conn.plugin_names().await;
    let upsert = conn
        .rpc(
            "template.upsert",
            json!({"id": "online", "model": "nowhere/m1", "plugins": ["sandbox-net"]}),
        )
        .await
        .unwrap_err();
    drop(conn);
    let _ = tokio::time::timeout(Duration::from_secs(5), child.wait()).await;
    (names, upsert)
}

#[tokio::test]
async fn the_sandbox_network_flag_decides_what_borrild_offers() {
    let (names, upsert) = binary_offers(false).await;
    assert!(names.contains(&"sandbox".to_owned()), "{names:?}");
    assert!(!names.contains(&"sandbox-net".to_owned()), "{names:?}");
    assert!(upsert.message.contains("--sandbox-network"), "{upsert:?}");

    let (names, upsert) = binary_offers(true).await;
    assert!(names.contains(&"sandbox".to_owned()), "{names:?}");
    assert!(names.contains(&"sandbox-net".to_owned()), "{names:?}");
    assert!(!upsert.message.contains("--sandbox-network"), "{upsert:?}");
}
