use borril_runtime::{BorrilRuntime, OutputHygiene, SqliteStore};
use borrild::DaemonConfig;
use borrild::tcp::{TcpEndpoint, TcpOptions};
use borrild::wire::{OUT_OF_SCOPE_CODE, RpcError, WireError, WireFrame, read_frame, write_frame};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt, ReadHalf, WriteHalf};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;
use tokio_rustls::rustls::pki_types::pem::PemObject;
use tokio_rustls::rustls::pki_types::{CertificateDer, ServerName};
use tokio_rustls::rustls::{ClientConfig, RootCertStore};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

const TOKEN: &str = "tcp-e2e-token-0123456789abcdef0123456789";

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/tls")
        .join(name)
}

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

struct Daemon {
    port: u16,
    shutdown: CancellationToken,
    task: tokio::task::JoinHandle<()>,
    dir: PathBuf,
}

impl Daemon {
    async fn start(tls: bool) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "tcp_{}",
            &Uuid::new_v4().simple().to_string()[..12]
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let token_file = dir.join("token");
        std::fs::write(&token_file, format!("{TOKEN}\n")).unwrap();
        let port = free_port();
        let options = TcpOptions {
            listen: Some(format!("127.0.0.1:{port}")),
            tls_cert: tls.then(|| fixture("server.pem")),
            tls_key: tls.then(|| fixture("server.key")),
            auth_token_file: Some(token_file),
            plaintext: !tls,
        };
        let endpoint: TcpEndpoint = options.resolve().unwrap().unwrap();
        let config = DaemonConfig {
            tcp: Some(Arc::new(endpoint)),
            ..DaemonConfig::default()
        };
        let rt = BorrilRuntime::new(
            Arc::new(SqliteStore::open_in_memory().unwrap()),
            OutputHygiene::default(),
        );
        let shutdown = CancellationToken::new();
        let sock = dir.join("borril.sock");
        let task = tokio::spawn({
            let shutdown = shutdown.clone();
            async move {
                borrild::run_daemon_with_config(rt, &sock, config, shutdown)
                    .await
                    .unwrap();
            }
        });
        for _ in 0..200 {
            if TcpStream::connect(("127.0.0.1", port)).await.is_ok() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        Self {
            port,
            shutdown,
            task,
            dir,
        }
    }

    async fn stop(self) {
        self.shutdown.cancel();
        let _ = self.task.await;
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn connector(roots: RootCertStore) -> TlsConnector {
    #[allow(deprecated)]
    let provider = tokio_rustls::rustls::crypto::ring::default_provider();
    let config = ClientConfig::builder_with_provider(Arc::new(provider))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
    TlsConnector::from(Arc::new(config))
}

fn fixture_roots() -> RootCertStore {
    let mut roots = RootCertStore::empty();
    for cert in CertificateDer::pem_file_iter(fixture("ca.pem")).unwrap() {
        roots.add(cert.unwrap()).unwrap();
    }
    roots
}

type Split<S> = (ReadHalf<S>, WriteHalf<S>);

async fn tls_connect(port: u16) -> Split<tokio_rustls::client::TlsStream<TcpStream>> {
    let tcp = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    let tls = connector(fixture_roots())
        .connect(ServerName::try_from("localhost").unwrap(), tcp)
        .await
        .unwrap();
    tokio::io::split(tls)
}

async fn rpc<S: AsyncRead + AsyncWrite>(
    conn: &mut Split<S>,
    id: u64,
    method: &str,
    params: Value,
) -> Result<Value, RpcError> {
    write_frame(&mut conn.1, WireFrame::request(json!(id), method, params))
        .await
        .unwrap();
    loop {
        match read_frame(&mut conn.0).await.unwrap() {
            WireFrame::Response { id: rid, result } if rid == json!(id) => return result,
            WireFrame::Notification { .. } => {}
            other => panic!("unexpected frame: {other:?}"),
        }
    }
}

async fn closed<S: AsyncRead + AsyncWrite>(conn: &mut Split<S>) -> bool {
    matches!(
        tokio::time::timeout(Duration::from_secs(5), read_frame(&mut conn.0)).await,
        Ok(Err(WireError::Eof | WireError::Io(_)))
    )
}

fn hello(extra: Value) -> Value {
    let mut params = json!({"protocol_version": "0.19", "host_id": "tcp-e2e"});
    params
        .as_object_mut()
        .unwrap()
        .extend(extra.as_object().unwrap().clone());
    params
}

#[tokio::test]
async fn a_tls_peer_must_present_the_token_in_its_first_frame() {
    let daemon = Daemon::start(true).await;

    let mut missing = tls_connect(daemon.port).await;
    let err = rpc(&mut missing, 1, "host.hello", hello(json!({})))
        .await
        .unwrap_err();
    assert_eq!(err.code, -32004, "{err:?}");
    assert!(closed(&mut missing).await);

    let mut wrong = tls_connect(daemon.port).await;
    let err = rpc(
        &mut wrong,
        1,
        "host.hello",
        hello(json!({"auth_token": format!("{TOKEN}x")})),
    )
    .await
    .unwrap_err();
    assert_eq!(err.code, -32004);
    assert!(!err.message.contains(TOKEN));
    assert!(closed(&mut wrong).await);

    let mut early = tls_connect(daemon.port).await;
    let err = rpc(&mut early, 1, "daemon.health", json!({"auth_token": TOKEN}))
        .await
        .unwrap_err();
    assert_eq!(err.code, -32004);
    assert!(closed(&mut early).await);

    let mut host = tls_connect(daemon.port).await;
    let reply = rpc(
        &mut host,
        1,
        "host.hello",
        hello(json!({"auth_token": TOKEN})),
    )
    .await
    .unwrap();
    assert_eq!(reply["role"], "host");
    let health = rpc(&mut host, 2, "daemon.health", json!({})).await.unwrap();
    assert_eq!(health["status"], "ok", "{health}");

    daemon.stop().await;
}

#[tokio::test]
async fn a_scoped_client_over_tls_is_held_to_its_scope() {
    let daemon = Daemon::start(true).await;
    let mut client = tls_connect(daemon.port).await;
    let reply = rpc(
        &mut client,
        1,
        "host.hello",
        hello(json!({
            "auth_token": TOKEN,
            "role": "client",
            "scope": {"key_prefix": "u-"},
        })),
    )
    .await
    .unwrap();
    assert_eq!(reply["role"], "client");
    assert_eq!(reply["scope"], json!({"key_prefix": "u-"}));
    let err = rpc(
        &mut client,
        2,
        "instance.inspect",
        json!({"instance_id": "support:admin"}),
    )
    .await
    .unwrap_err();
    assert_eq!(err.code, OUT_OF_SCOPE_CODE, "{err:?}");
    daemon.stop().await;
}

#[tokio::test]
async fn tls_refuses_plaintext_peers_and_untrusted_certificates() {
    let daemon = Daemon::start(true).await;

    let tcp = TcpStream::connect(("127.0.0.1", daemon.port))
        .await
        .unwrap();
    let mut plain = tokio::io::split(tcp);
    let _ = write_frame(
        &mut plain.1,
        WireFrame::request(json!(1), "host.hello", hello(json!({"auth_token": TOKEN}))),
    )
    .await;
    let answered = tokio::time::timeout(Duration::from_secs(5), read_frame(&mut plain.0)).await;
    assert!(matches!(answered, Ok(Err(_))), "{answered:?}");

    let tcp = TcpStream::connect(("127.0.0.1", daemon.port))
        .await
        .unwrap();
    let refused = connector(RootCertStore::empty())
        .connect(ServerName::try_from("localhost").unwrap(), tcp)
        .await;
    assert!(refused.is_err());

    let tcp = TcpStream::connect(("127.0.0.1", daemon.port))
        .await
        .unwrap();
    let wrong_name = connector(fixture_roots())
        .connect(ServerName::try_from("borrild.example").unwrap(), tcp)
        .await;
    assert!(wrong_name.is_err());

    daemon.stop().await;
}

#[tokio::test]
async fn idle_tcp_peers_take_no_connection_from_authenticated_ones() {
    let daemon = Daemon::start(true).await;
    let mut idle = Vec::new();
    for _ in 0..borrild::tcp::MAX_PENDING_TCP_PEERS + 8 {
        idle.push(
            TcpStream::connect(("127.0.0.1", daemon.port))
                .await
                .unwrap(),
        );
    }
    let stream = tokio::net::UnixStream::connect(daemon.dir.join("borril.sock"))
        .await
        .unwrap();
    let mut local = tokio::io::split(stream);
    let reply = rpc(&mut local, 1, "host.hello", hello(json!({})))
        .await
        .unwrap();
    assert_eq!(reply["role"], "host");
    drop(idle);
    let mut late = None;
    for _ in 0..100 {
        let tcp = TcpStream::connect(("127.0.0.1", daemon.port))
            .await
            .unwrap();
        if let Ok(tls) = connector(fixture_roots())
            .connect(ServerName::try_from("localhost").unwrap(), tcp)
            .await
        {
            late = Some(tokio::io::split(tls));
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let mut late = late.expect("a TCP peer is admitted once the idle ones leave");
    let reply = rpc(
        &mut late,
        1,
        "host.hello",
        hello(json!({"auth_token": TOKEN, "role": "observer"})),
    )
    .await
    .unwrap();
    assert_eq!(reply["role"], "observer");
    daemon.stop().await;
}

#[tokio::test]
async fn refused_tcp_peers_that_never_read_make_room_for_others() {
    let daemon = Daemon::start(false).await;
    let id = vec!["1e15"; 13_000].join(",");
    let body = format!(r#"{{"jsonrpc":"2.0","method":"host.hello","params":{{}},"id":[{id}]}}"#);
    let mut stuck = Vec::new();
    for _ in 0..borrild::tcp::MAX_PENDING_TCP_PEERS {
        let socket = tokio::net::TcpSocket::new_v4().unwrap();
        socket.set_recv_buffer_size(1024).unwrap();
        let mut stream = socket
            .connect(([127, 0, 0, 1], daemon.port).into())
            .await
            .unwrap();
        stream
            .write_all(&(body.len() as u32).to_be_bytes())
            .await
            .unwrap();
        stream.write_all(body.as_bytes()).await.unwrap();
        stuck.push(stream);
    }
    let mut admitted = false;
    for _ in 0..100 {
        let tcp = TcpStream::connect(("127.0.0.1", daemon.port))
            .await
            .unwrap();
        let mut peer = tokio::io::split(tcp);
        let greeting = WireFrame::request(1, "host.hello", hello(json!({"auth_token": TOKEN})));
        if write_frame(&mut peer.1, greeting).await.is_ok()
            && let Ok(WireFrame::Response { result: Ok(_), .. }) = read_frame(&mut peer.0).await
        {
            admitted = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(admitted, "the refused peers still hold every place");
    drop(stuck);
    daemon.stop().await;
}

#[tokio::test]
async fn plaintext_loopback_still_needs_the_token() {
    let daemon = Daemon::start(false).await;

    let tcp = TcpStream::connect(("127.0.0.1", daemon.port))
        .await
        .unwrap();
    let mut anonymous = tokio::io::split(tcp);
    let err = rpc(&mut anonymous, 1, "host.hello", hello(json!({})))
        .await
        .unwrap_err();
    assert_eq!(err.code, -32004);

    let tcp = TcpStream::connect(("127.0.0.1", daemon.port))
        .await
        .unwrap();
    let mut observer = tokio::io::split(tcp);
    let reply = rpc(
        &mut observer,
        1,
        "host.hello",
        hello(json!({"auth_token": TOKEN, "role": "observer"})),
    )
    .await
    .unwrap();
    assert_eq!(reply["role"], "observer");
    daemon.stop().await;
}
