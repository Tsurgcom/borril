use borrild::default_socket_path;
use borrild::launch::{DaemonOptions, LogFormat, USAGE, launch};
use std::time::Duration;
use tokio::signal::unix::{SignalKind, signal};
use tokio_util::sync::CancellationToken;
use tracing_subscriber::filter::Targets;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;

const DEFAULT_LOG_FILTER: &str = "warn,borrild=info,borril_plugins::wasm=info";

const BLOCKING_IO_GRACE: Duration = Duration::from_secs(1);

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

fn main() -> Result<(), Box<dyn std::error::Error>> {
    if let Some(code) = borrild::run_python_worker_if_requested() {
        std::process::exit(i32::from(code));
    }
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    let ran = runtime.block_on(run());
    runtime.shutdown_timeout(BLOCKING_IO_GRACE);
    ran
}

async fn run() -> Result<(), Box<dyn std::error::Error>> {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    if let [flag] = args.as_slice()
        && (flag == "--version" || flag == "-V")
    {
        println!("borrild {}", env!("CARGO_PKG_VERSION"));
        return Ok(());
    }
    if args.first().map(String::as_str) == Some("health") {
        args.remove(0);
        let ready = args.iter().position(|arg| arg == "--ready");
        if let Some(at) = ready {
            args.remove(at);
        }
        let socket = match args.as_slice() {
            [] => default_socket_path()?,
            [flag, path] if flag == "--socket" => std::path::PathBuf::from(path),
            _ => {
                eprintln!("Usage: borrild health [--ready] [--socket PATH]");
                std::process::exit(2);
            }
        };
        let (answer, failed) = match ready {
            Some(_) => (borrild::probe_ready(&socket).await, "not ready"),
            None => (borrild::probe_health(&socket).await, "unhealthy"),
        };
        match answer {
            Ok(()) => return Ok(()),
            Err(reason) => {
                eprintln!("{failed}: {reason}");
                std::process::exit(1);
            }
        }
    }
    if args.first().map(String::as_str) == Some("upgrade") {
        args.remove(0);
        std::process::exit(borrild::launch::run_upgrade(args).await);
    }
    let mut opts = match DaemonOptions::parse(args) {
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

    opts.builtin_plugins.python_worker = borrild::python_worker_for_this_binary();
    if let Err(e) = opts.prepare() {
        eprintln!("{e}");
        std::process::exit(2);
    }
    let log_format = opts.log_format.unwrap_or(LogFormat::Text);
    if let Err(e) = install_logging(opts.log_level.clone(), log_format) {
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

    if let Some(db) = &opts.db
        && let Err(e) = borrild::StoreLocation::parse(db)
    {
        eprintln!("{e}");
        std::process::exit(2);
    }
    let stdio_mode = opts.stdio;
    let socket_path = opts.socket_path.clone();
    let tcp = if stdio_mode {
        None
    } else {
        match opts.tcp.resolve() {
            Ok(tcp) => tcp.map(std::sync::Arc::new),
            Err(e) => {
                eprintln!("{e}");
                std::process::exit(2);
            }
        }
    };
    let launched = match launch(opts).await {
        Ok(launched) => launched,
        Err(e) => {
            tracing::error!("{e}");
            std::process::exit(1);
        }
    };
    let runtime = launched.runtime;
    let mut daemon_cfg = launched.config;
    daemon_cfg.tcp = tcp;
    let db = launched.db;
    let sandbox_root = launched.sandbox_root;
    let temporary_sandbox = launched.temporary_sandbox;
    let temporary_checkpoints = launched.temporary_checkpoints;
    let env_providers = launched.env_providers;
    let profile = launched.prepared.profile.as_str();
    let profile_source = launched.prepared.profile_source;
    let config = match (
        &launched.prepared.config_file,
        launched.prepared.config_source,
    ) {
        (Some(file), Some(source)) => format!("{} (from {source})", file.path.display()),
        _ => "none".to_string(),
    };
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
        tracing::info!(
            profile,
            profile_source,
            config = %config,
            "running in --stdio mode (profile={profile} from {profile_source}, config={config}, db={db}, env_providers={env_providers:?})"
        );
        let served = borrild::run_stdio(runtime, daemon_cfg, shutdown).await;
        if temporary_sandbox {
            let _ = std::fs::remove_dir_all(&sandbox_root);
        }
        if let Some(dir) = &temporary_checkpoints {
            let _ = std::fs::remove_dir_all(dir);
        }
        served?;
    } else {
        let resolved_socket = match socket_path {
            Some(p) => p,
            None => default_socket_path()?,
        };
        tracing::info!(
            profile,
            profile_source,
            config = %config,
            "listening on {} (profile={profile} from {profile_source}, config={config}, db={}, env_providers={:?})",
            resolved_socket.display(),
            db,
            env_providers
        );
        let served =
            borrild::run_daemon_with_config(runtime, &resolved_socket, daemon_cfg, shutdown).await;
        if temporary_sandbox {
            let _ = std::fs::remove_dir_all(&sandbox_root);
        }
        if let Some(dir) = &temporary_checkpoints {
            let _ = std::fs::remove_dir_all(dir);
        }
        served?;
    }
    Ok(())
}
