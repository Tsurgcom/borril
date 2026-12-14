use crate::{BuiltinPlugins, DaemonConfig, OpenStore, StoreLocation};
use borril_providers::{ModelCatalog, ProviderApi, build_provider_from_env};
use borril_runtime::{BorrilRuntime, OutputHygiene, TelemetryConfig, TelemetryExporter};
use std::collections::HashSet;
use std::path::PathBuf;

/// How `borrild` formats its log lines.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LogFormat {
    /// One human-readable line per event.
    Text,
    /// One JSON object per line.
    Json,
}

/// The daemon's settings, as its command-line flags give them.
#[derive(Debug)]
pub struct DaemonOptions {
    /// Serve one peer over stdin and stdout.
    pub stdio: bool,
    /// Exit when this process exits.
    pub parent_pid: Option<u32>,
    /// Unix socket to listen on.
    pub socket_path: Option<PathBuf>,
    /// `--db` value: a path, `sqlite://PATH`, `:memory:` or a `postgres://` URL.
    pub db: String,
    /// File that OpenTelemetry spans are written to.
    pub otel_file: Option<PathBuf>,
    /// Model catalog files layered over the built-in one.
    pub models_files: Vec<PathBuf>,
    /// Connection, credential and WebAssembly settings.
    pub config: DaemonConfig,
    /// Directory for sandbox workspaces; a private temporary one when `None`.
    pub sandbox_root: Option<PathBuf>,
    /// Settings of the built-in sandbox and Python plugins.
    pub builtin_plugins: BuiltinPlugins,
    /// Log filter, such as `warn,borril_runtime=debug`.
    pub log_level: Option<String>,
    /// Log line format.
    pub log_format: LogFormat,
}

impl Default for DaemonOptions {
    fn default() -> Self {
        Self {
            stdio: false,
            parent_pid: None,
            socket_path: None,
            db: std::env::var("BORRIL_DB").unwrap_or_else(|_| "borril.db".to_string()),
            otel_file: None,
            models_files: Vec::new(),
            config: DaemonConfig::default(),
            sandbox_root: None,
            builtin_plugins: BuiltinPlugins::new(PathBuf::new()),
            log_level: None,
            log_format: LogFormat::Text,
        }
    }
}

/// The usage line `borrild --help` prints.
pub const USAGE: &str = "borrild [--stdio [--parent-pid PID] | --socket PATH] [--db PATH|sqlite://PATH|:memory:|postgres://URL] [--models PATH]... [--otel-file PATH] [--allow-api-key-env VAR] [--allow-api-key-base-url URL] [--sandbox-root DIR] [--sandbox-network] [--sandbox-bwrap PATH] [--sandbox-cgroup DIR] [--sandbox-read-only PATH]... [--sandbox-cpu-secs N] [--sandbox-memory-mib N] [--sandbox-max-procs N] [--sandbox-max-file-mib N] [--sandbox-max-open-files N] [--sandbox-quota-mib N] [--sandbox-expire-days N] [--python-timeout-secs N] [--python-max-code-bytes N] [--python-max-output-bytes N] [--python-max-recursion N] [--python-max-concurrency N] [--plugin FILE.wasm]... [--wasm-fuel N] [--wasm-memory-mb N] [--wasm-timeout-ms N] [--wasm-max-output-bytes N] [--wasm-max-concurrency N] [--log-level FILTER] [--log-format text|json]";

impl DaemonOptions {
    /// Parses `borrild`'s flags, without the program name.
    ///
    /// Returns `None` for `--help`.
    ///
    /// # Errors
    ///
    /// Returns a message naming an unknown flag or a flag with a missing or invalid value.
    pub fn parse(args: impl IntoIterator<Item = String>) -> Result<Option<Self>, String> {
        let mut opts = Self::default();
        let mut args = args.into_iter();
        while let Some(arg) = args.next() {
            match arg.as_str() {
                "--stdio" => {
                    opts.stdio = true;
                }
                "--parent-pid" => {
                    if let Some(val) = args.next() {
                        opts.parent_pid = Some(val.parse::<u32>().map_err(|_| {
                            format!("--parent-pid requires a numeric PID, got '{val}'")
                        })?);
                    } else {
                        return Err("--parent-pid requires a PID argument".to_string());
                    }
                }
                "--socket" => {
                    if let Some(val) = args.next() {
                        opts.socket_path = Some(PathBuf::from(val));
                    } else {
                        return Err("--socket requires a path argument".to_string());
                    }
                }
                "--db" => {
                    if let Some(val) = args.next() {
                        opts.db = val;
                    } else {
                        return Err("--db requires a path, :memory: or a database URL".to_string());
                    }
                }
                "--otel-file" => {
                    if let Some(val) = args.next() {
                        opts.otel_file = Some(PathBuf::from(val));
                    } else {
                        return Err("--otel-file requires a path argument".to_string());
                    }
                }
                "--models" => {
                    if let Some(val) = args.next() {
                        opts.models_files.push(PathBuf::from(val));
                    } else {
                        return Err("--models requires a JSON file path argument".to_string());
                    }
                }
                "--allow-api-key-env" => {
                    if let Some(val) = args.next() {
                        opts.config.env_policy.allowed_api_key_envs.insert(val);
                    } else {
                        return Err("--allow-api-key-env requires an env var name".to_string());
                    }
                }
                "--allow-api-key-base-url" => {
                    if let Some(val) = args.next() {
                        opts.config.env_policy.allowed_api_key_base_urls.push(val);
                    } else {
                        return Err("--allow-api-key-base-url requires a URL argument".to_string());
                    }
                }
                "--sandbox-root" => {
                    if let Some(val) = args.next() {
                        opts.sandbox_root = Some(PathBuf::from(val));
                    } else {
                        return Err("--sandbox-root requires a directory argument".to_string());
                    }
                }
                "--log-level" => {
                    if let Some(val) = args.next() {
                        opts.log_level = Some(val);
                    } else {
                        return Err("--log-level requires a level or a filter such as 'warn,borril_runtime=debug'".to_string());
                    }
                }
                "--log-format" => match args.next().as_deref() {
                    Some("text") => opts.log_format = LogFormat::Text,
                    Some("json") => opts.log_format = LogFormat::Json,
                    _ => {
                        return Err("--log-format requires 'text' or 'json'".to_string());
                    }
                },
                "--plugin" => {
                    if let Some(val) = args.next() {
                        opts.config.wasm_plugins.push(PathBuf::from(val));
                    } else {
                        return Err("--plugin requires a path to a .wasm file".to_string());
                    }
                }
                "--wasm-fuel"
                | "--wasm-memory-mb"
                | "--wasm-timeout-ms"
                | "--wasm-max-output-bytes"
                | "--wasm-max-concurrency" => {
                    let Some(val) = args.next() else {
                        return Err(format!("{arg} requires a number"));
                    };
                    if let Err(e) = opts.config.set_wasm_limit(&arg, &val) {
                        return Err(e.to_string());
                    }
                }
                flag if flag.starts_with("--sandbox-") || flag.starts_with("--python-") => {
                    match opts.builtin_plugins.apply_flag(flag, || args.next()) {
                        Ok(true) => {}
                        Ok(false) => {
                            return Err(format!("unknown argument: {flag}"));
                        }
                        Err(message) => {
                            return Err(message);
                        }
                    }
                }
                "--help" | "-h" => return Ok(None),
                other => {
                    return Err(format!("unknown argument: {other}"));
                }
            }
        }
        Ok(Some(opts))
    }
}

/// A runtime opened from [`DaemonOptions`], ready to serve.
pub struct Launched {
    /// The runtime, with the catalog's providers and the built-in plugins registered.
    pub runtime: BorrilRuntime,
    /// Settings to serve connections with.
    pub config: DaemonConfig,
    /// Where the store lives.
    pub db: StoreLocation,
    /// Directory of sandbox workspaces.
    pub sandbox_root: PathBuf,
    /// Whether `sandbox_root` is temporary and should be removed on exit.
    pub temporary_sandbox: bool,
    /// Providers registered because their credentials are in the environment.
    pub env_providers: Vec<String>,
    /// Keeps the store's file lock for as long as it is held.
    pub store: OpenStore,
}

/// Opens the store, the model catalog, the providers and the built-in plugins.
///
/// # Errors
///
/// Returns an error if the store or a catalog file cannot be opened, or a plugin cannot be
/// registered.
pub async fn launch(opts: DaemonOptions) -> Result<Launched, Box<dyn std::error::Error>> {
    let DaemonOptions {
        db,
        otel_file,
        models_files,
        config: mut daemon_cfg,
        sandbox_root,
        mut builtin_plugins,
        ..
    } = opts;
    daemon_cfg.wasm_limits.validate()?;
    let db = StoreLocation::parse(&db)?;
    let opened = db.open().await?;
    let store = opened.store.clone();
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

    let (sandbox_root, temporary_sandbox) = match sandbox_root {
        Some(root) => (root, false),
        None => db.default_sandbox_root()?,
    };
    builtin_plugins.sandbox_root = sandbox_root.clone();
    crate::register_builtin_plugins(&runtime, &builtin_plugins).await?;
    daemon_cfg.sandbox_root = Some(sandbox_root.clone());

    Ok(Launched {
        runtime,
        config: daemon_cfg,
        db,
        sandbox_root,
        temporary_sandbox,
        env_providers,
        store: opened,
    })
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
