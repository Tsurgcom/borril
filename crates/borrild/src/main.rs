use borrild::default_socket_path;
use borrild::launch::{DaemonOptions, LogFormat, USAGE, launch};
use tokio::signal::unix::{SignalKind, signal};
use tokio_util::sync::CancellationToken;
use tracing_subscriber::filter::Targets;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;

const DEFAULT_LOG_FILTER: &str = "warn,borrild=info,borril_plugins::wasm=info";

fn default_log_filter() -> Targets {
    DEFAULT_LOG_FILTER
        .parse()
        .expect("the default log filter parses")
}

fn install_logging(flag: Option<String>, format: LogFormat) -> Result<(), String> {
    let mut env_error = None;
    let filter: Targets = match flag {
        Some(spec) => spec
            .parse()
            .map_err(|e| format!("invalid log filter '{spec}': {e}"))?,
        None => match std::env::var("RUST_LOG") {
            Ok(spec) if !spec.trim().is_empty() => spec.parse().unwrap_or_else(|e| {
                env_error = Some(format!(
                    "ignoring RUST_LOG '{spec}' ({e}); using '{DEFAULT_LOG_FILTER}'"
                ));
                default_log_filter()
            }),
            _ => default_log_filter(),
        },
    };
    let layer = tracing_subscriber::fmt::layer()
        .with_writer(std::io::stderr)
        .with_ansi(false);
    let registry = tracing_subscriber::registry().with(filter);
    let installed = match format {
        LogFormat::Text => registry.with(layer).try_init(),
        LogFormat::Json => registry.with(layer.json()).try_init(),
    };
    if let Some(message) = env_error {
        tracing::warn!("{message}");
    }
    installed.map_err(|e| e.to_string())
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let opts = match DaemonOptions::parse(std::env::args().skip(1)) {
        Ok(Some(opts)) => opts,
        Ok(None) => {
            eprintln!("borrild {}\nUsage: {USAGE}", env!("CARGO_PKG_VERSION"));
            return Ok(());
        }
        Err(message) => {
            eprintln!("{message}");
            std::process::exit(2);
        }
    };

    if let Err(e) = install_logging(opts.log_level.clone(), opts.log_format) {
        eprintln!("--log-level: {e}");
        std::process::exit(2);
    }

    if let Err(e) = opts.config.wasm_limits.validate() {
        eprintln!("--wasm-*: {e}");
        std::process::exit(2);
    }

    if opts.stdio || opts.parent_pid.is_some() {
        match borrild::sys::install_parent_death_signal(opts.parent_pid) {
            Ok(true) => {}
            Ok(false) => {
                tracing::warn!("parent process already exited; shutting down immediately");
                return Ok(());
            }
            Err(e) => {
                tracing::warn!("failed to install PR_SET_PDEATHSIG: {e}");
            }
        }
    }

    if let Err(e) = borrild::StoreLocation::parse(&opts.db) {
        eprintln!("{e}");
        std::process::exit(2);
    }
    let stdio_mode = opts.stdio;
    let socket_path = opts.socket_path.clone();
    let launched = launch(opts).await?;
    let runtime = launched.runtime;
    let daemon_cfg = launched.config;
    let db = launched.db;
    let sandbox_root = launched.sandbox_root;
    let temporary_sandbox = launched.temporary_sandbox;
    let env_providers = launched.env_providers;
    let _store = launched.store;

    let shutdown = CancellationToken::new();
    let shutdown_sig = shutdown.clone();
    tokio::spawn(async move {
        async fn wait_once(sig: &mut Option<tokio::signal::unix::Signal>) {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {}
                _ = async {
                    if let Some(s) = sig.as_mut() {
                        s.recv().await;
                    } else {
                        std::future::pending::<()>().await;
                    }
                } => {}
            }
        }
        let mut sigterm = signal(SignalKind::terminate()).ok();
        wait_once(&mut sigterm).await;
        shutdown_sig.cancel();
        wait_once(&mut sigterm).await;
        tracing::warn!("received second shutdown signal; forcing immediate exit");
        std::process::exit(130);
    });

    if stdio_mode {
        tracing::info!("running in --stdio mode (db={db}, env_providers={env_providers:?})");
        let served = borrild::run_stdio(runtime, daemon_cfg, shutdown).await;
        if temporary_sandbox {
            let _ = std::fs::remove_dir_all(&sandbox_root);
        }
        served?;
    } else {
        let resolved_socket = match socket_path {
            Some(p) => p,
            None => default_socket_path()?,
        };
        tracing::info!(
            "listening on {} (db={}, env_providers={:?})",
            resolved_socket.display(),
            db,
            env_providers
        );
        let served =
            borrild::run_daemon_with_config(runtime, &resolved_socket, daemon_cfg, shutdown).await;
        if temporary_sandbox {
            let _ = std::fs::remove_dir_all(&sandbox_root);
        }
        served?;
    }
    Ok(())
}
