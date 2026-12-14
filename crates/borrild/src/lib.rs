pub mod bridge;
pub mod server;
pub mod sys;
mod wasm;
pub mod wire;

pub use server::{DaemonConfig, DaemonState, EnvPolicy, serve_connection};
pub use sys::{ExclusiveFileLock, acquire_db_lock, default_socket_path};

use borril_plugins::SandboxPlugin;
use borril_runtime::{BorrilRuntime, RuntimeError};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::UnixStream;
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;

/// Settings for the plugins `borrild` ships with.
#[derive(Clone, Debug)]
pub struct BuiltinPlugins {
    /// Directory that holds a workspace per agent instance for the `sandbox` plugin.
    pub sandbox_root: PathBuf,
    /// Whether sandboxed commands may use the network.
    pub sandbox_network: bool,
    /// The `bwrap` executable, by path or by name on `PATH`.
    pub sandbox_bwrap: PathBuf,
}

impl BuiltinPlugins {
    /// Uses `sandbox_root` for workspaces, with the network off and `bwrap` from `PATH`.
    pub fn new(sandbox_root: impl Into<PathBuf>) -> Self {
        Self {
            sandbox_root: sandbox_root.into(),
            sandbox_network: false,
            sandbox_bwrap: PathBuf::from("bwrap"),
        }
    }
}

/// Registers the built-in plugins, such as `sandbox`, so templates can enable them by name.
///
/// # Errors
///
/// Returns [`RuntimeError::Validation`] when a plugin of the same name is already registered.
pub async fn register_builtin_plugins(
    runtime: &BorrilRuntime,
    plugins: &BuiltinPlugins,
) -> Result<(), RuntimeError> {
    runtime
        .register_plugin(
            SandboxPlugin::new(&plugins.sandbox_root)
                .network(plugins.sandbox_network)
                .bwrap_path(&plugins.sandbox_bwrap),
        )
        .await?;
    Ok(())
}

pub async fn run_daemon(
    runtime: BorrilRuntime,
    socket_path: impl AsRef<Path>,
    shutdown: CancellationToken,
) -> std::io::Result<()> {
    run_daemon_with_config(runtime, socket_path, DaemonConfig::default(), shutdown).await
}

pub async fn run_daemon_with_config(
    runtime: BorrilRuntime,
    socket_path: impl AsRef<Path>,
    config: DaemonConfig,
    shutdown: CancellationToken,
) -> std::io::Result<()> {
    let socket_path: PathBuf = socket_path.as_ref().to_path_buf();

    sys::ensure_private_parent_dir(&socket_path)?;

    let _socket_lock = sys::acquire_socket_lock(&socket_path)?;

    if socket_path.exists() {
        if UnixStream::connect(&socket_path).await.is_ok() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::AddrInUse,
                format!(
                    "another borrild instance is already listening on {}",
                    socket_path.display()
                ),
            ));
        }
        let _ = std::fs::remove_file(&socket_path);
    }

    let reaped_orphans = runtime
        .reap_orphans_on_boot()
        .await
        .map_err(|e| std::io::Error::other(e.to_string()))?;

    let listener = sys::bind_private_unix_listener(&socket_path)?;

    let max_conns = config.max_connections.max(1);
    let allowed_uids = config.allowed_uids.clone();
    let state = Arc::new(DaemonState::with_config(
        runtime.clone(),
        reaped_orphans,
        config,
    ));
    state.load_configured_wasm_plugins().await?;
    state.install_hook_router().await;
    server::spawn_proactive_forwarder(&state);

    let conn_shutdown = CancellationToken::new();
    let conn_sem = Arc::new(Semaphore::new(max_conns));

    loop {
        tokio::select! {
            biased;
            () = shutdown.cancelled() => {
                break;
            }
            accepted = listener.accept() => {
                match accepted {
                    Ok((stream, _addr)) => {
                        if let Err(err) = sys::verify_peer_uid(&stream, &allowed_uids) {
                            eprintln!("borrild rejected unauthorized UDS peer: {err}");
                            drop(stream);
                            continue;
                        }
                        let Ok(permit) = conn_sem.clone().try_acquire_owned() else {
                            eprintln!("borrild rejected connection: max_connections ({max_conns}) reached");
                            drop(stream);
                            continue;
                        };
                        let (reader, writer) = stream.into_split();
                        let st = state.clone();
                        let cs = conn_shutdown.clone();
                        state.tasks.spawn(async move {
                            let _permit = permit;
                            serve_connection(reader, writer, st, cs).await;
                        });
                    }
                    Err(e) => {
                        eprintln!("borrild accept error: {e}");
                    }
                }
            }
        }
    }

    drop(listener);
    let _ = std::fs::remove_file(&socket_path);

    let _ = runtime.shutdown_with_timeout(Duration::from_secs(5)).await;

    state.daemon_shutdown.cancel();
    conn_shutdown.cancel();
    state.tasks.close();
    let _ = tokio::time::timeout(Duration::from_secs(3), state.tasks.wait()).await;

    Ok(())
}

pub async fn run_stdio_streams<R, W>(
    runtime: BorrilRuntime,
    reader: R,
    writer: W,
    config: DaemonConfig,
    shutdown: CancellationToken,
) -> std::io::Result<()>
where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let reaped_orphans = runtime
        .reap_orphans_on_boot()
        .await
        .map_err(|e| std::io::Error::other(e.to_string()))?;

    let state = Arc::new(DaemonState::with_config(
        runtime.clone(),
        reaped_orphans,
        config,
    ));
    state.load_configured_wasm_plugins().await?;
    state.install_hook_router().await;
    server::spawn_proactive_forwarder(&state);

    let conn_shutdown = shutdown.child_token();
    serve_connection(reader, writer, state.clone(), conn_shutdown).await;

    let _ = runtime.shutdown_with_timeout(Duration::from_secs(5)).await;
    state.daemon_shutdown.cancel();
    state.tasks.close();
    let _ = tokio::time::timeout(Duration::from_secs(3), state.tasks.wait()).await;

    Ok(())
}

pub async fn run_stdio(
    runtime: BorrilRuntime,
    config: DaemonConfig,
    shutdown: CancellationToken,
) -> std::io::Result<()> {
    run_stdio_streams(
        runtime,
        tokio::io::stdin(),
        tokio::io::stdout(),
        config,
        shutdown,
    )
    .await
}
