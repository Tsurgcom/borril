use crate::server::{DaemonState, serve_connection};
use crate::wire::{MAX_FRAME_BYTES, RpcError, WireFrame, write_frame};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::fmt;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio_rustls::TlsAcceptor;
use tokio_rustls::rustls::ServerConfig;
use tokio_rustls::rustls::pki_types::pem::PemObject;
use tokio_rustls::rustls::pki_types::{CertificateDer, PrivateKeyDer};
use tokio_util::sync::CancellationToken;

/// Shortest auth token the daemon accepts, in bytes.
pub const MIN_AUTH_TOKEN_BYTES: usize = 32;

/// Environment variable holding the auth token when no token file is named.
pub const AUTH_TOKEN_ENV: &str = "BORRIL_AUTH_TOKEN";

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

const MAX_HELLO_BYTES: usize = 64 * 1024;

const MAX_ECHOED_ID_BYTES: usize = 128;

/// Most TCP peers that may be authenticating at once; more are closed on accept.
pub const MAX_PENDING_TCP_PEERS: usize = 32;

const KEEPALIVE_TIME: Duration = Duration::from_secs(30);

const KEEPALIVE_INTERVAL: Duration = Duration::from_secs(10);

/// The token a TCP peer must present, kept only as its SHA-256 digest.
#[derive(Clone)]
pub struct AuthToken([u8; 32]);

impl AuthToken {
    /// Takes a token, refusing one shorter than [`MIN_AUTH_TOKEN_BYTES`] once trailing
    /// whitespace is trimmed.
    ///
    /// # Errors
    ///
    /// Returns a message when the token is too short.
    pub fn new(token: &str) -> Result<Self, String> {
        let token = token.trim_end();
        if token.len() < MIN_AUTH_TOKEN_BYTES {
            return Err(format!(
                "the auth token must be at least {MIN_AUTH_TOKEN_BYTES} bytes; generate one with `openssl rand -hex 32`"
            ));
        }
        Ok(Self(Sha256::digest(token.as_bytes()).into()))
    }

    /// Reads the token from `file`, or else from `BORRIL_AUTH_TOKEN`.
    ///
    /// # Errors
    ///
    /// Returns a message when the file can't be read, neither source holds a token, or the
    /// token is too short.
    pub fn load(file: Option<&Path>) -> Result<Self, String> {
        match file {
            Some(path) => {
                let text = std::fs::read_to_string(path).map_err(|e| {
                    format!("cannot read the auth token file {}: {e}", path.display())
                })?;
                Self::new(&text).map_err(|e| format!("{}: {e}", path.display()))
            }
            None => match std::env::var(AUTH_TOKEN_ENV) {
                Ok(token) if !token.trim().is_empty() => {
                    Self::new(&token).map_err(|e| format!("{AUTH_TOKEN_ENV}: {e}"))
                }
                _ => Err(format!(
                    "--listen needs an auth token: pass --auth-token-file FILE or set {AUTH_TOKEN_ENV}"
                )),
            },
        }
    }

    fn matches(&self, presented: &str) -> bool {
        let digest: [u8; 32] = Sha256::digest(presented.as_bytes()).into();
        let diff = self
            .0
            .iter()
            .zip(digest.iter())
            .fold(0u8, |acc, (a, b)| acc | (a ^ b));
        std::hint::black_box(diff) == 0
    }
}

impl fmt::Debug for AuthToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("AuthToken(<redacted>)")
    }
}

/// What `--listen` and its companion flags give, before the files are read.
#[derive(Clone, Debug, Default)]
pub struct TcpOptions {
    /// `--listen`: the address and port to listen on, such as `0.0.0.0:7443`.
    pub listen: Option<String>,
    /// `--tls-cert`: PEM certificate chain the daemon presents.
    pub tls_cert: Option<PathBuf>,
    /// `--tls-key`: PEM private key of the certificate.
    pub tls_key: Option<PathBuf>,
    /// `--auth-token-file`: file holding the token peers must present.
    pub auth_token_file: Option<PathBuf>,
    /// `--listen-plaintext`: serve TCP without TLS, allowed only on a loopback address.
    pub plaintext: bool,
}

impl TcpOptions {
    /// Checks the options and reads the certificate, key and token they name.
    ///
    /// Returns `None` when no `--listen` address was given.
    ///
    /// # Errors
    ///
    /// Returns a message for an address that is not `IP:PORT`, TLS files that are missing
    /// or unreadable, plaintext on an address that is not loopback, or a missing or short
    /// token.
    pub fn resolve(&self) -> Result<Option<TcpEndpoint>, String> {
        let Some(listen) = &self.listen else {
            if self.plaintext
                || self.tls_cert.is_some()
                || self.tls_key.is_some()
                || self.auth_token_file.is_some()
            {
                return Err(
                    "--tls-cert, --tls-key, --auth-token-file and --listen-plaintext need --listen ADDR:PORT"
                        .to_string(),
                );
            }
            return Ok(None);
        };
        let addr: SocketAddr = listen.parse().map_err(|_| {
            format!("--listen needs an IP address and port, such as 0.0.0.0:7443, got '{listen}'")
        })?;
        let tls = match (&self.tls_cert, &self.tls_key, self.plaintext) {
            (cert, key, true) if cert.is_some() || key.is_some() => {
                return Err(
                    "--listen-plaintext cannot be used with --tls-cert or --tls-key".into(),
                );
            }
            (_, _, true) => {
                if !addr.ip().is_loopback() {
                    return Err(format!(
                        "--listen-plaintext is allowed only on a loopback address such as 127.0.0.1, not {addr}; give --tls-cert and --tls-key instead"
                    ));
                }
                None
            }
            (Some(cert), Some(key), false) => Some(TlsAcceptor::from(server_config(cert, key)?)),
            _ => {
                return Err(
                    "--listen needs --tls-cert FILE and --tls-key FILE, or --listen-plaintext on a loopback address"
                        .into(),
                );
            }
        };
        let token = AuthToken::load(self.auth_token_file.as_deref())?;
        Ok(Some(TcpEndpoint { addr, tls, token }))
    }
}

#[allow(deprecated)]
fn ring_provider() -> tokio_rustls::rustls::crypto::CryptoProvider {
    tokio_rustls::rustls::crypto::ring::default_provider()
}

fn server_config(cert: &Path, key: &Path) -> Result<Arc<ServerConfig>, String> {
    let chain = CertificateDer::pem_file_iter(cert)
        .and_then(|iter| iter.collect::<Result<Vec<_>, _>>())
        .map_err(|e| format!("cannot read --tls-cert {}: {e}", cert.display()))?;
    if chain.is_empty() {
        return Err(format!(
            "--tls-cert {} holds no certificate",
            cert.display()
        ));
    }
    let key = PrivateKeyDer::from_pem_file(key)
        .map_err(|e| format!("cannot read --tls-key {}: {e}", key.display()))?;
    let config = ServerConfig::builder_with_provider(Arc::new(ring_provider()))
        .with_safe_default_protocol_versions()
        .map_err(|e| format!("TLS setup failed: {e}"))?
        .with_no_client_auth()
        .with_single_cert(chain, key)
        .map_err(|e| format!("--tls-cert and --tls-key don't make a usable pair: {e}"))?;
    Ok(Arc::new(config))
}

/// A resolved TCP listener: where to bind, the TLS acceptor unless plaintext, and the token.
#[derive(Clone)]
pub struct TcpEndpoint {
    /// The address to bind.
    pub addr: SocketAddr,
    tls: Option<TlsAcceptor>,
    token: AuthToken,
}

impl TcpEndpoint {
    /// Whether connections are served over TLS.
    pub fn is_tls(&self) -> bool {
        self.tls.is_some()
    }
}

impl fmt::Debug for TcpEndpoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TcpEndpoint")
            .field("addr", &self.addr)
            .field("tls", &self.tls.is_some())
            .field("token", &self.token)
            .finish()
    }
}

/// Serves one accepted TCP connection: TLS, then the token in its first frame, then the
/// protocol as on the Unix socket.
pub(crate) async fn serve_tcp_connection(
    stream: TcpStream,
    peer: SocketAddr,
    endpoint: Arc<TcpEndpoint>,
    state: Arc<DaemonState>,
    conn_shutdown: CancellationToken,
    admission: Admission,
) {
    let _ = stream.set_nodelay(true);
    let keepalive = socket2::TcpKeepalive::new()
        .with_time(KEEPALIVE_TIME)
        .with_interval(KEEPALIVE_INTERVAL);
    let _ = socket2::SockRef::from(&stream).set_tcp_keepalive(&keepalive);
    match &endpoint.tls {
        Some(acceptor) => {
            let tls = match tokio::time::timeout(HANDSHAKE_TIMEOUT, acceptor.accept(stream)).await {
                Ok(Ok(tls)) => tls,
                Ok(Err(e)) => {
                    tracing::warn!(%peer, error = %e, "rejected a TCP peer: TLS handshake failed");
                    return;
                }
                Err(_) => {
                    tracing::warn!(%peer, "rejected a TCP peer: TLS handshake timed out");
                    return;
                }
            };
            authenticate_and_serve(tls, peer, &endpoint.token, state, conn_shutdown, admission)
                .await;
        }
        None => {
            authenticate_and_serve(
                stream,
                peer,
                &endpoint.token,
                state,
                conn_shutdown,
                admission,
            )
            .await;
        }
    }
}

/// The permits a TCP peer passes through: one of the few for peers still authenticating,
/// then, once its token checks out, one of the daemon's connections.
pub(crate) struct Admission {
    /// Held while the peer has not yet authenticated.
    pub(crate) pending: OwnedSemaphorePermit,
    /// The daemon's connection limit, shared with the Unix socket.
    pub(crate) connections: Arc<Semaphore>,
}

async fn authenticate_and_serve<S>(
    stream: S,
    peer: SocketAddr,
    token: &AuthToken,
    state: Arc<DaemonState>,
    conn_shutdown: CancellationToken,
    admission: Admission,
) where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let (mut reader, mut writer) = tokio::io::split(stream);
    let hello = match tokio::time::timeout(HANDSHAKE_TIMEOUT, read_hello(&mut reader)).await {
        Ok(Ok(hello)) => hello,
        Ok(Err(e)) => {
            tracing::warn!(%peer, "rejected a TCP peer: {e}");
            return;
        }
        Err(_) => {
            tracing::warn!(%peer, "rejected a TCP peer: no host.hello within {HANDSHAKE_TIMEOUT:?}");
            return;
        }
    };
    let frame = match check_hello(hello, token) {
        Ok(frame) => frame,
        Err((id, reason)) => {
            tracing::warn!(%peer, "rejected a TCP peer: {reason}");
            let refusal = async {
                let frame = WireFrame::Response {
                    id,
                    result: Err(RpcError::unauthorized(reason)),
                };
                let _ = write_frame(&mut writer, frame).await;
                let _ = writer.shutdown().await;
            };
            let _ = tokio::time::timeout(HANDSHAKE_TIMEOUT, refusal).await;
            return;
        }
    };
    drop(admission.pending);
    let Ok(_permit) = admission.connections.try_acquire_owned() else {
        tracing::warn!(%peer, "rejected a TCP connection: max_connections reached");
        return;
    };
    let replay = std::io::Cursor::new(frame);
    serve_connection(replay.chain(reader), writer, state, conn_shutdown).await;
}

async fn read_hello<R: AsyncRead + Unpin>(reader: &mut R) -> Result<Value, String> {
    let mut len_buf = [0u8; 4];
    reader
        .read_exact(&mut len_buf)
        .await
        .map_err(|e| format!("no first frame: {e}"))?;
    let len = u32::from_be_bytes(len_buf) as usize;
    if len == 0 || len > MAX_HELLO_BYTES.min(MAX_FRAME_BYTES) {
        return Err(format!("first frame of {len} bytes is not a host.hello"));
    }
    let mut body = vec![0u8; len];
    reader
        .read_exact(&mut body)
        .await
        .map_err(|e| format!("truncated first frame: {e}"))?;
    serde_json::from_slice(&body).map_err(|_| "first frame is not JSON".to_string())
}

fn echoed_id(id: &Value) -> Value {
    match id {
        Value::Number(_) => id.clone(),
        Value::String(text) if text.len() <= MAX_ECHOED_ID_BYTES => id.clone(),
        _ => Value::Null,
    }
}

fn check_hello(mut hello: Value, token: &AuthToken) -> Result<Vec<u8>, (Value, String)> {
    let sent_id = hello.get("id").unwrap_or(&Value::Null);
    let id = echoed_id(sent_id);
    if hello.get("method").and_then(Value::as_str) != Some("host.hello") || sent_id.is_null() {
        return Err((
            id,
            "a TCP connection must start with host.hello carrying auth_token".to_string(),
        ));
    }
    let presented = hello
        .get_mut("params")
        .and_then(Value::as_object_mut)
        .and_then(|params| params.remove("auth_token"));
    let authorized = match &presented {
        Some(Value::String(presented)) => token.matches(presented),
        _ => false,
    };
    if !authorized {
        let reason = if presented.is_some() {
            "auth_token does not match"
        } else {
            "host.hello carries no auth_token"
        };
        return Err((id, reason.to_string()));
    }
    let body = serde_json::to_vec(&hello).map_err(|e| (id.clone(), e.to_string()))?;
    let mut frame = Vec::with_capacity(body.len() + 4);
    frame.extend_from_slice(&(body.len() as u32).to_be_bytes());
    frame.extend_from_slice(&body);
    Ok(frame)
}

/// Binds the TCP listener `endpoint` names.
///
/// # Errors
///
/// Returns the bind error, with the address.
pub(crate) async fn bind(endpoint: &TcpEndpoint) -> std::io::Result<TcpListener> {
    TcpListener::bind(endpoint.addr).await.map_err(|e| {
        std::io::Error::new(e.kind(), format!("cannot listen on {}: {e}", endpoint.addr))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const TOKEN: &str = "0123456789abcdef0123456789abcdef";

    fn hello(params: Value) -> Value {
        serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "host.hello", "params": params})
    }

    #[test]
    fn a_short_token_is_refused() {
        assert!(AuthToken::new("short").is_err());
        assert!(AuthToken::new(&format!("{TOKEN}\n")).is_ok());
    }

    #[test]
    fn the_token_is_redacted_from_debug_output() {
        let token = AuthToken::new(TOKEN).unwrap();
        assert!(!format!("{token:?}").contains("0123"));
    }

    #[test]
    fn a_matching_token_is_stripped_before_the_hello_is_served() {
        let token = AuthToken::new(TOKEN).unwrap();
        let frame = check_hello(
            hello(serde_json::json!({"host_id": "h", "auth_token": TOKEN})),
            &token,
        )
        .unwrap();
        let body: Value = serde_json::from_slice(&frame[4..]).unwrap();
        assert_eq!(body["params"], serde_json::json!({"host_id": "h"}));
        assert_eq!(
            u32::from_be_bytes(frame[..4].try_into().unwrap()) as usize,
            frame.len() - 4
        );
    }

    #[test]
    fn a_wrong_missing_or_misplaced_token_is_refused() {
        let token = AuthToken::new(TOKEN).unwrap();
        let wrong = format!("{TOKEN}x");
        for frame in [
            hello(serde_json::json!({"auth_token": wrong})),
            hello(serde_json::json!({"auth_token": 7})),
            hello(serde_json::json!({})),
            serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "daemon.health", "params": {"auth_token": TOKEN}}),
            serde_json::json!({"jsonrpc": "2.0", "method": "host.hello", "params": {"auth_token": TOKEN}}),
        ] {
            assert!(check_hello(frame, &token).is_err());
        }
    }

    #[test]
    fn a_refusal_echoes_only_an_id_of_bounded_size() {
        let token = AuthToken::new(TOKEN).unwrap();
        let short = serde_json::json!("req-1");
        for (id, echoed) in [
            (serde_json::json!(7), serde_json::json!(7)),
            (short.clone(), short),
            (serde_json::json!("x".repeat(60_000)), Value::Null),
            (serde_json::json!([1e15, 1e15]), Value::Null),
        ] {
            let mut frame = hello(serde_json::json!({}));
            frame["id"] = id;
            assert_eq!(check_hello(frame, &token).unwrap_err().0, echoed);
        }
        let mut long = hello(serde_json::json!({"auth_token": TOKEN}));
        long["id"] = serde_json::json!("x".repeat(1_000));
        assert!(check_hello(long, &token).is_ok());
    }

    #[tokio::test(start_paused = true)]
    async fn a_refused_peer_that_never_reads_gives_its_place_back() {
        let store = borril_runtime::SqliteStore::open_in_memory().unwrap();
        let runtime = borril_runtime::BorrilRuntime::new(
            Arc::new(store),
            borril_runtime::OutputHygiene::default(),
        );
        let state = Arc::new(DaemonState::new(runtime, Vec::new()));
        let places = Arc::new(Semaphore::new(1));
        let admission = Admission {
            pending: places.clone().try_acquire_owned().unwrap(),
            connections: Arc::new(Semaphore::new(1)),
        };
        let (mut peer, served) = tokio::io::duplex(16);
        let token = AuthToken::new(TOKEN).unwrap();
        let serving = tokio::spawn(async move {
            let from = "127.0.0.1:1".parse().unwrap();
            let shutdown = CancellationToken::new();
            authenticate_and_serve(served, from, &token, state, shutdown, admission).await;
        });
        let body = serde_json::to_vec(&hello(serde_json::json!({}))).unwrap();
        peer.write_all(&(body.len() as u32).to_be_bytes())
            .await
            .unwrap();
        peer.write_all(&body).await.unwrap();
        tokio::time::timeout(HANDSHAKE_TIMEOUT * 3, serving)
            .await
            .expect("the refusal gives up")
            .unwrap();
        assert_eq!(places.available_permits(), 1);
    }

    #[test]
    fn plaintext_is_refused_off_loopback_and_tls_needs_both_files() {
        let plain = |listen: &str| TcpOptions {
            listen: Some(listen.to_string()),
            plaintext: true,
            ..TcpOptions::default()
        };
        let err = plain("0.0.0.0:7443").resolve().unwrap_err();
        assert!(err.contains("loopback"), "{err}");
        let err = plain("[::]:7443").resolve().unwrap_err();
        assert!(err.contains("loopback"), "{err}");
        let half = TcpOptions {
            listen: Some("0.0.0.0:7443".into()),
            tls_cert: Some("cert.pem".into()),
            ..TcpOptions::default()
        };
        assert!(half.resolve().unwrap_err().contains("--tls-key"));
        let orphan = TcpOptions {
            plaintext: true,
            ..TcpOptions::default()
        };
        assert!(orphan.resolve().unwrap_err().contains("need --listen"));
        let host = TcpOptions {
            listen: Some("borrild:7443".into()),
            plaintext: true,
            ..TcpOptions::default()
        };
        assert!(host.resolve().unwrap_err().contains("IP address"));
    }
}
