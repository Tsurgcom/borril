use borril_providers::{ModelCatalog, ProviderApi, build_provider_from_env};
use borril_runtime::{
    BorrilRuntime, OutputHygiene, SqliteStore, TelemetryConfig, TelemetryExporter,
};
use borrild::{BuiltinPlugins, DaemonConfig, acquire_db_lock, default_socket_path};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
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

#[derive(Clone, Copy, PartialEq)]
enum LogFormat {
    Text,
    Json,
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

fn default_db_path() -> String {
    std::env::var("BORRIL_DB").unwrap_or_else(|_| "borril.db".to_string())
}

async fn register_providers(
    runtime: &BorrilRuntime,
    catalog: &ModelCatalog,
    builtin_provider_ids: &HashSet<String>,
) -> Vec<String> {
    let mut loaded = Vec::new();
    let has_env = |vars: &[String]| -> bool {
        vars.iter()
            .any(|k| std::env::var(k).ok().is_some_and(|v| !v.trim().is_empty()))
    };

    for info in catalog.providers() {
        let key_present = has_env(&info.api_key_env);
        let url_present = has_env(&info.base_url_env);
        let requires_api_key = matches!(
            info.api,
            ProviderApi::AnthropicMessages | ProviderApi::OpenAiResponses
        ) || (!info.api_key_env.is_empty() && info.base_url_env.is_empty());
        let is_custom_keyless = !builtin_provider_ids.contains(&info.id)
            && !requires_api_key
            && !info.base_url.trim().is_empty();

        let should_register = if requires_api_key {
            key_present
        } else {
            key_present || url_present || is_custom_keyless
        };

        if !should_register {
            continue;
        }

        match build_provider_from_env(&info, catalog) {
            Ok(provider) => {
                let id = provider.id().to_string();
                runtime.register_provider(provider).await;
                loaded.push(id);
            }
            Err(err) => {
                tracing::warn!("failed to initialize catalog provider '{}': {err}", info.id);
            }
        }
    }
    loaded
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut stdio_mode = false;
    let mut parent_pid: Option<u32> = None;
    let mut socket_path: Option<PathBuf> = None;
    let mut db_path = default_db_path();
    let mut otel_file: Option<PathBuf> = None;
    let mut models_files: Vec<PathBuf> = Vec::new();
    let mut daemon_cfg = DaemonConfig::default();
    let mut sandbox_root: Option<PathBuf> = None;
    let mut builtin_plugins = BuiltinPlugins::new(PathBuf::new());
    let mut log_level: Option<String> = None;
    let mut log_format = LogFormat::Text;

    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--stdio" => {
                stdio_mode = true;
            }
            "--parent-pid" => {
                if let Some(val) = args.next() {
                    parent_pid = Some(val.parse::<u32>().map_err(|_| {
                        format!("--parent-pid requires a numeric PID, got '{val}'")
                    })?);
                } else {
                    eprintln!("--parent-pid requires a PID argument");
                    std::process::exit(2);
                }
            }
            "--socket" => {
                if let Some(val) = args.next() {
                    socket_path = Some(PathBuf::from(val));
                } else {
                    eprintln!("--socket requires a path argument");
                    std::process::exit(2);
                }
            }
            "--db" => {
                if let Some(val) = args.next() {
                    db_path = val;
                } else {
                    eprintln!("--db requires a path argument");
                    std::process::exit(2);
                }
            }
            "--otel-file" => {
                if let Some(val) = args.next() {
                    otel_file = Some(PathBuf::from(val));
                } else {
                    eprintln!("--otel-file requires a path argument");
                    std::process::exit(2);
                }
            }
            "--models" => {
                if let Some(val) = args.next() {
                    models_files.push(PathBuf::from(val));
                } else {
                    eprintln!("--models requires a JSON file path argument");
                    std::process::exit(2);
                }
            }
            "--allow-api-key-env" => {
                if let Some(val) = args.next() {
                    daemon_cfg.env_policy.allowed_api_key_envs.insert(val);
                } else {
                    eprintln!("--allow-api-key-env requires an env var name");
                    std::process::exit(2);
                }
            }
            "--allow-api-key-base-url" => {
                if let Some(val) = args.next() {
                    daemon_cfg.env_policy.allowed_api_key_base_urls.push(val);
                } else {
                    eprintln!("--allow-api-key-base-url requires a URL argument");
                    std::process::exit(2);
                }
            }
            "--sandbox-root" => {
                if let Some(val) = args.next() {
                    sandbox_root = Some(PathBuf::from(val));
                } else {
                    eprintln!("--sandbox-root requires a directory argument");
                    std::process::exit(2);
                }
            }
            "--log-level" => {
                if let Some(val) = args.next() {
                    log_level = Some(val);
                } else {
                    eprintln!(
                        "--log-level requires a level or a filter such as 'warn,borril_runtime=debug'"
                    );
                    std::process::exit(2);
                }
            }
            "--log-format" => match args.next().as_deref() {
                Some("text") => log_format = LogFormat::Text,
                Some("json") => log_format = LogFormat::Json,
                _ => {
                    eprintln!("--log-format requires 'text' or 'json'");
                    std::process::exit(2);
                }
            },
            "--plugin" => {
                if let Some(val) = args.next() {
                    daemon_cfg.wasm_plugins.push(PathBuf::from(val));
                } else {
                    eprintln!("--plugin requires a path to a .wasm file");
                    std::process::exit(2);
                }
            }
            "--wasm-fuel"
            | "--wasm-memory-mb"
            | "--wasm-timeout-ms"
            | "--wasm-max-output-bytes"
            | "--wasm-max-concurrency" => {
                let Some(val) = args.next() else {
                    eprintln!("{arg} requires a number");
                    std::process::exit(2);
                };
                if let Err(e) = daemon_cfg.set_wasm_limit(&arg, &val) {
                    eprintln!("{e}");
                    std::process::exit(2);
                }
            }
            flag if flag.starts_with("--sandbox-") || flag.starts_with("--python-") => {
                match builtin_plugins.apply_flag(flag, || args.next()) {
                    Ok(true) => {}
                    Ok(false) => {
                        eprintln!("unknown argument: {flag}");
                        std::process::exit(2);
                    }
                    Err(message) => {
                        eprintln!("{message}");
                        std::process::exit(2);
                    }
                }
            }
            "--help" | "-h" => {
                eprintln!(
                    "borrild {}\nUsage: borrild [--stdio [--parent-pid PID] | --socket PATH] [--db PATH|:memory:] [--models PATH]... [--otel-file PATH] [--allow-api-key-env VAR] [--allow-api-key-base-url URL] [--sandbox-root DIR] [--sandbox-network] [--sandbox-bwrap PATH] [--sandbox-cgroup DIR] [--sandbox-read-only PATH]... [--sandbox-cpu-secs N] [--sandbox-memory-mib N] [--sandbox-max-procs N] [--sandbox-max-file-mib N] [--sandbox-max-open-files N] [--sandbox-quota-mib N] [--sandbox-expire-days N] [--python-timeout-secs N] [--python-max-code-bytes N] [--python-max-output-bytes N] [--python-max-recursion N] [--python-max-concurrency N] [--plugin FILE.wasm]... [--wasm-fuel N] [--wasm-memory-mb N] [--wasm-timeout-ms N] [--wasm-max-output-bytes N] [--wasm-max-concurrency N] [--log-level FILTER] [--log-format text|json]",
                    env!("CARGO_PKG_VERSION")
                );
                return Ok(());
            }
            other => {
                eprintln!("unknown argument: {other}");
                std::process::exit(2);
            }
        }
    }

    if let Err(e) = install_logging(log_level, log_format) {
        eprintln!("--log-level: {e}");
        std::process::exit(2);
    }

    if let Err(e) = daemon_cfg.wasm_limits.validate() {
        eprintln!("--wasm-*: {e}");
        std::process::exit(2);
    }

    if stdio_mode || parent_pid.is_some() {
        match borrild::sys::install_parent_death_signal(parent_pid) {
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

    let _db_lock = if db_path == ":memory:" {
        None
    } else {
        Some(acquire_db_lock(Path::new(&db_path))?)
    };

    let store = if db_path == ":memory:" {
        Arc::new(SqliteStore::open_in_memory()?)
    } else {
        Arc::new(SqliteStore::open_file(&db_path)?)
    };
    let builtin_provider_ids: HashSet<String> = ModelCatalog::with_builtin_defaults()
        .providers()
        .into_iter()
        .map(|p| p.id)
        .collect();
    let (catalog, catalog_warnings) = ModelCatalog::from_env();
    for warn in catalog_warnings {
        tracing::warn!("catalog: {warn}");
    }
    for path in &models_files {
        catalog.merge_file(path)?;
    }

    for info in catalog.providers() {
        for var in &info.api_key_env {
            daemon_cfg
                .env_policy
                .allowed_api_key_envs
                .insert(var.clone());
        }
        if !info.base_url.trim().is_empty()
            && !daemon_cfg
                .env_policy
                .allowed_api_key_base_urls
                .contains(&info.base_url)
        {
            daemon_cfg
                .env_policy
                .allowed_api_key_base_urls
                .push(info.base_url.clone());
        }
    }

    let mut tel_cfg = TelemetryConfig::from_env();
    if let Some(path) = otel_file {
        tel_cfg.jsonl_path = Some(path);
    }
    let runtime = BorrilRuntime::with_telemetry_and_catalog(
        store,
        OutputHygiene::default(),
        TelemetryExporter::new(tel_cfg),
        catalog.clone(),
    );
    runtime.set_exclusive_store(true);
    let env_providers = register_providers(&runtime, &catalog, &builtin_provider_ids).await;

    let temporary_sandbox = sandbox_root.is_none() && db_path == ":memory:";
    let sandbox_root = sandbox_root.unwrap_or_else(|| {
        if temporary_sandbox {
            std::env::temp_dir().join(format!("borril-sandbox-{}", std::process::id()))
        } else {
            PathBuf::from(format!("{db_path}.sandbox"))
        }
    });
    builtin_plugins.sandbox_root = sandbox_root.clone();
    borrild::register_builtin_plugins(&runtime, &builtin_plugins).await?;
    daemon_cfg.sandbox_root = Some(sandbox_root.clone());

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
        tracing::info!("running in --stdio mode (db={db_path}, env_providers={env_providers:?})");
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
            db_path,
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
