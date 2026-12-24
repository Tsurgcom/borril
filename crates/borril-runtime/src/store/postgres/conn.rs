use std::future::Future;
use std::io;
use std::path::PathBuf;
use std::pin::Pin;
use std::str::FromStr;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::Duration;

use rustls::ClientConfig;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, ServerName};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::sync::{Semaphore, SemaphorePermit};
use tokio::task::JoinHandle;
use tokio_postgres::config::SslMode;
use tokio_postgres::error::SqlState;
use tokio_postgres::tls::{ChannelBinding, MakeTlsConnect, TlsConnect, TlsStream};
use tokio_postgres::{Client, Config, SimpleQueryMessage, Transaction};

use crate::store::StoreError;

pub(super) fn map_pg_err(e: tokio_postgres::Error) -> StoreError {
    if let Some(db) = e.as_db_error() {
        let code = db.code();
        let message = format!("{}: {}", code.code(), db.message());
        if *code == SqlState::T_R_DEADLOCK_DETECTED
            || *code == SqlState::T_R_SERIALIZATION_FAILURE
            || *code == SqlState::LOCK_NOT_AVAILABLE
            || *code == SqlState::ADMIN_SHUTDOWN
            || *code == SqlState::CANNOT_CONNECT_NOW
            || *code == SqlState::TOO_MANY_CONNECTIONS
        {
            return StoreError::Busy(message);
        }
        return StoreError::Db(message);
    }
    let message = describe(&e);
    if e.is_closed() || std::error::Error::source(&e).is_some_and(|s| s.is::<io::Error>()) {
        StoreError::Busy(message)
    } else {
        StoreError::Db(message)
    }
}

fn describe(e: &tokio_postgres::Error) -> String {
    let mut message = e.to_string();
    let mut source = std::error::Error::source(e);
    while let Some(inner) = source {
        let text = inner.to_string();
        if !message.contains(&text) {
            message.push_str(": ");
            message.push_str(&text);
        }
        source = inner.source();
    }
    message
}

pub(super) struct ConnectTarget {
    pub(super) config: Config,
    pub(super) tls: RustlsConnector,
}

pub(super) fn parse_target(url: &str, schema: Option<&str>) -> Result<ConnectTarget, StoreError> {
    if let Some(name) = schema {
        let valid = !name.is_empty()
            && name.len() <= 63
            && name.starts_with(|c: char| c.is_ascii_lowercase() || c == '_')
            && name
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
            && !name.starts_with("pg_");
        if !valid {
            return Err(StoreError::Db(format!(
                "invalid PostgreSQL schema name '{name}': use up to 63 lowercase letters, digits and underscores, starting with a letter or underscore and not with pg_"
            )));
        }
    }
    let (base, query) = match url.split_once('?') {
        Some((base, query)) => (base, Some(query)),
        None => (url, None),
    };
    let mut kept = Vec::new();
    let mut root_cert = None;
    for pair in query.into_iter().flat_map(|q| q.split('&')) {
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        match key {
            "sslrootcert" => root_cert = Some(PathBuf::from(percent_decode(value)?)),
            "sslmode" if matches!(value, "verify-ca" | "verify-full") => {
                kept.push("sslmode=require".to_string());
            }
            "" => {}
            _ => kept.push(pair.to_string()),
        }
    }
    let cleaned = if kept.is_empty() {
        base.to_string()
    } else {
        format!("{base}?{}", kept.join("&"))
    };
    let mut config = Config::from_str(&cleaned).map_err(|e| {
        StoreError::Db(format!(
            "invalid PostgreSQL connection URL: {}",
            describe(&e)
        ))
    })?;
    if config.get_connect_timeout().is_none() {
        config.connect_timeout(Duration::from_secs(10));
    }
    if config.get_application_name().is_none() {
        config.application_name("borril");
    }
    if let Some(schema) = schema {
        let options = match config.get_options() {
            Some(existing) => format!("{existing} -c search_path={schema}"),
            None => format!("-c search_path={schema}"),
        };
        config.options(options);
    }
    if root_cert.is_some() && config.get_ssl_mode() == SslMode::Disable {
        return Err(StoreError::Db(
            "sslrootcert is set but sslmode=disable turns TLS off".into(),
        ));
    }
    Ok(ConnectTarget {
        config,
        tls: RustlsConnector::new(root_cert)?,
    })
}

fn percent_decode(value: &str) -> Result<String, StoreError> {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or("");
            let byte = u8::from_str_radix(hex, 16)
                .map_err(|_| StoreError::Db("invalid escape in sslrootcert".into()))?;
            out.push(byte);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).map_err(|_| StoreError::Db("sslrootcert is not UTF-8".into()))
}

#[allow(deprecated)]
fn ring_provider() -> rustls::crypto::CryptoProvider {
    rustls::crypto::ring::default_provider()
}

#[derive(Clone)]
pub(super) struct RustlsConnector(Arc<ClientConfig>);

impl RustlsConnector {
    fn new(root_cert: Option<PathBuf>) -> Result<Self, StoreError> {
        let mut roots = rustls::RootCertStore::empty();
        match root_cert {
            Some(path) => {
                let certs = CertificateDer::pem_file_iter(&path)
                    .and_then(|iter| iter.collect::<Result<Vec<_>, _>>())
                    .map_err(|e| {
                        StoreError::Db(format!("cannot read sslrootcert {}: {e}", path.display()))
                    })?;
                for cert in certs {
                    roots.add(cert).map_err(|e| {
                        StoreError::Db(format!("invalid certificate in sslrootcert: {e}"))
                    })?;
                }
            }
            None => roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned()),
        }
        let config = ClientConfig::builder_with_provider(Arc::new(ring_provider()))
            .with_safe_default_protocol_versions()
            .map_err(|e| StoreError::Db(format!("TLS setup failed: {e}")))?
            .with_root_certificates(roots)
            .with_no_client_auth();
        Ok(Self(Arc::new(config)))
    }
}

impl<S> MakeTlsConnect<S> for RustlsConnector
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    type Stream = RustlsStream<S>;
    type TlsConnect = RustlsConnect;
    type Error = rustls::pki_types::InvalidDnsNameError;

    fn make_tls_connect(&mut self, domain: &str) -> Result<RustlsConnect, Self::Error> {
        Ok(RustlsConnect {
            config: self.0.clone(),
            name: ServerName::try_from(domain.to_string())?,
        })
    }
}

pub(super) struct RustlsConnect {
    config: Arc<ClientConfig>,
    name: ServerName<'static>,
}

impl<S> TlsConnect<S> for RustlsConnect
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    type Stream = RustlsStream<S>;
    type Error = io::Error;
    type Future = Pin<Box<dyn Future<Output = io::Result<RustlsStream<S>>> + Send>>;

    fn connect(self, stream: S) -> Self::Future {
        Box::pin(async move {
            tokio_rustls::TlsConnector::from(self.config)
                .connect(self.name, stream)
                .await
                .map(RustlsStream)
        })
    }
}

pub(super) struct RustlsStream<S>(tokio_rustls::client::TlsStream<S>);

impl<S: AsyncRead + AsyncWrite + Unpin> AsyncRead for RustlsStream<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.0).poll_read(cx, buf)
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin> AsyncWrite for RustlsStream<S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.0).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.0).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.0).poll_shutdown(cx)
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin> TlsStream for RustlsStream<S> {
    fn channel_binding(&self) -> ChannelBinding {
        ChannelBinding::none()
    }
}

pub(super) async fn connect(
    target: &ConnectTarget,
) -> Result<(Client, JoinHandle<()>), StoreError> {
    let (client, connection) = target
        .config
        .connect(target.tls.clone())
        .await
        .map_err(|e| match map_pg_err(e) {
            StoreError::Busy(m) => StoreError::Busy(format!("cannot connect to PostgreSQL: {m}")),
            StoreError::Db(m) => StoreError::Db(format!("cannot connect to PostgreSQL: {m}")),
            other => other,
        })?;
    let driver = tokio::spawn(async move {
        if let Err(e) = connection.await {
            tracing::warn!("PostgreSQL connection closed: {}", describe(&e));
        }
    });
    Ok((client, driver))
}

pub(super) struct Pool {
    target: ConnectTarget,
    idle: Mutex<Vec<Client>>,
    slots: Semaphore,
    read_only: bool,
}

impl Pool {
    pub(super) fn new(target: ConnectTarget, size: usize) -> Self {
        Self::with_mode(target, size, false)
    }

    pub(super) fn new_read_only(target: ConnectTarget, size: usize) -> Self {
        Self::with_mode(target, size, true)
    }

    fn with_mode(target: ConnectTarget, size: usize, read_only: bool) -> Self {
        Self {
            target,
            idle: Mutex::new(Vec::new()),
            slots: Semaphore::new(size.max(1)),
            read_only,
        }
    }

    pub(super) fn target(&self) -> &ConnectTarget {
        &self.target
    }

    pub(super) async fn get(&self) -> Result<PooledClient<'_>, StoreError> {
        let permit = self
            .slots
            .acquire()
            .await
            .map_err(|_| StoreError::Db("PostgreSQL pool closed".into()))?;
        loop {
            let reused = self.idle.lock().map(|mut idle| idle.pop()).unwrap_or(None);
            match reused {
                Some(client) if client.is_closed() => continue,
                Some(client) => {
                    return Ok(PooledClient {
                        client: Some(client),
                        pool: self,
                        _permit: permit,
                    });
                }
                None => break,
            }
        }
        let (client, _driver) = connect(&self.target).await?;
        if self.read_only {
            client
                .batch_execute("SET default_transaction_read_only = on")
                .await
                .map_err(map_pg_err)?;
        }
        Ok(PooledClient {
            client: Some(client),
            pool: self,
            _permit: permit,
        })
    }
}

const COMMIT_OUTCOME_WAIT: Duration = Duration::from_secs(5);
const COMMIT_OUTCOME_POLL: Duration = Duration::from_millis(50);

impl Pool {
    /// Commits a transaction. When the connection is lost before the server answers, asks the
    /// server on another connection whether the commit happened.
    ///
    /// Callers repeat an operation that fails with [`StoreError::Busy`], so that error is
    /// returned only for a transaction that was not applied.
    pub(super) async fn commit(&self, tx: Transaction<'_>) -> Result<(), StoreError> {
        let written = first_value(
            &tx.simple_query("SELECT txid_current_if_assigned()")
                .await
                .map_err(map_pg_err)?,
        )
        .and_then(|xid| xid.parse::<i64>().ok());
        let Err(error) = tx.commit().await else {
            return Ok(());
        };
        match written.filter(|_| lost_before_answer(&error)) {
            Some(xid) => self.settle_commit(xid, &error).await,
            None => Err(map_pg_err(error)),
        }
    }

    async fn settle_commit(
        &self,
        xid: i64,
        error: &tokio_postgres::Error,
    ) -> Result<(), StoreError> {
        let deadline = tokio::time::Instant::now() + COMMIT_OUTCOME_WAIT;
        while let Ok(status) =
            tokio::time::timeout_at(deadline, transaction_status(&self.target, xid)).await
        {
            match status.as_deref() {
                Some("committed") => return Ok(()),
                Some("aborted") => return Err(StoreError::Busy(describe(error))),
                _ => tokio::time::sleep(COMMIT_OUTCOME_POLL).await,
            }
        }
        Err(StoreError::Db(format!(
            "the connection was lost during a commit, and PostgreSQL did not say whether it was applied: {}",
            describe(error)
        )))
    }
}

async fn transaction_status(target: &ConnectTarget, xid: i64) -> Option<String> {
    let (client, _driver) = connect(target).await.ok()?;
    let rows = client
        .simple_query(&format!("SELECT txid_status({xid})"))
        .await
        .ok()?;
    first_value(&rows).map(str::to_string)
}

fn first_value(messages: &[SimpleQueryMessage]) -> Option<&str> {
    messages.iter().find_map(|message| match message {
        SimpleQueryMessage::Row(row) => row.get(0),
        _ => None,
    })
}

fn lost_before_answer(error: &tokio_postgres::Error) -> bool {
    error.as_db_error().is_none_or(|db| {
        let code = db.code();
        *code == SqlState::ADMIN_SHUTDOWN || *code == SqlState::CRASH_SHUTDOWN
    })
}

pub(super) struct PooledClient<'a> {
    client: Option<Client>,
    pool: &'a Pool,
    _permit: SemaphorePermit<'a>,
}

impl std::ops::Deref for PooledClient<'_> {
    type Target = Client;

    fn deref(&self) -> &Client {
        self.client
            .as_ref()
            .expect("pooled client is present until drop")
    }
}

impl std::ops::DerefMut for PooledClient<'_> {
    fn deref_mut(&mut self) -> &mut Client {
        self.client
            .as_mut()
            .expect("pooled client is present until drop")
    }
}

impl Drop for PooledClient<'_> {
    fn drop(&mut self) {
        if let Some(client) = self.client.take()
            && !client.is_closed()
            && let Ok(mut idle) = self.pool.idle.lock()
        {
            idle.push(client);
        }
    }
}
