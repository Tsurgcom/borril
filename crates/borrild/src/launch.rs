use crate::{BuiltinPlugins, DaemonConfig, OpenStore, StoreLocation};
use borril_providers::{ModelCatalog, build_provider};
use borril_runtime::{
    BorrilRuntime, ConfigFile, EffectiveLimits, LimitName, LimitOverrides, LimitSource,
    OutputHygiene, Profile, TelemetryConfig, TelemetryExporter, UpgradePolicy, resolve_profile,
};
use serde::Deserialize;
use std::collections::HashSet;
use std::path::PathBuf;

/// How `borrild` formats its log lines.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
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
    /// `--db` value: a path, `sqlite://PATH`, `:memory:` or a `postgres://` URL. Unset, the
    /// config file's `daemon.db`, then `BORRIL_DB`, then `borril.db` in development.
    pub db: Option<String>,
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
    /// Log line format; unset, JSON in production and text in development.
    pub log_format: Option<LogFormat>,
    /// `--profile`; unset, `BORRIL_PROFILE`, then the config file, then development.
    pub profile: Option<Profile>,
    /// `--config`; unset, `BORRIL_CONFIG`.
    pub config_path: Option<PathBuf>,
    /// Limits set by flags, above the config file.
    pub limits: LimitOverrides,
    /// Lets hosts set the `allow_all` permission mode under the production profile.
    pub confirm_allow_all: bool,
    /// File holding the Postgres password, so it stays out of `--db` and the process list.
    pub db_password_file: Option<PathBuf>,
    /// The PostgreSQL schema that holds the store's tables, created when missing, so several
    /// deployments can share one database. Unset, the config file's `daemon.db_schema`, then
    /// the first schema on the connection's `search_path`.
    pub db_schema: Option<String>,
    /// What [`DaemonOptions::prepare`] resolved; `None` until it runs.
    pub prepared: Option<Prepared>,
    /// Where the attach socket of a SQLite database goes: `None` for
    /// [`attach::default_dir`](crate::attach::default_dir).
    pub attach_dir: Option<PathBuf>,
    /// Serve no attach socket, so no other process can join this one.
    pub no_attach: bool,
    /// Requests one connection may have running at once, from `--max-inflight-requests`.
    pub max_inflight_requests: Option<usize>,
    /// Whether `--python-max-memory-mib` was given, so it wins over the config file's
    /// `daemon.python_max_memory_mib`.
    pub python_max_memory_flag: bool,
    /// `--listen` and the TLS and token flags that go with it.
    pub tcp: crate::tcp::TcpOptions,
}

/// The profile, config file and limits [`DaemonOptions::prepare`] resolved.
#[derive(Clone, Debug)]
pub struct Prepared {
    /// The active profile.
    pub profile: Profile,
    /// Where the profile came from: `flag`, `BORRIL_PROFILE`, `config file` or `default`.
    pub profile_source: &'static str,
    /// The config file, if one was named.
    pub config_file: Option<ConfigFile>,
    /// Where the config file was named: `flag` or `BORRIL_CONFIG`.
    pub config_source: Option<&'static str>,
    /// The effective limits with their sources.
    pub limits: EffectiveLimits,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct DaemonSection {
    db: Option<String>,
    socket: Option<PathBuf>,
    sandbox_root: Option<PathBuf>,
    log_format: Option<LogFormat>,
    log_level: Option<String>,
    allowed_uids: Option<Vec<u32>>,
    models: Option<Vec<PathBuf>>,
    confirm_allow_all: Option<bool>,
    sandbox: Option<bool>,
    db_password_file: Option<PathBuf>,
    db_schema: Option<String>,
    coding_root: Option<PathBuf>,
    coding_sandbox: Option<bool>,
    coding_secret_paths: Option<Vec<String>>,
    max_inflight_requests: Option<usize>,
    python_max_memory_mib: Option<u64>,
    listen: Option<String>,
    tls_cert: Option<PathBuf>,
    tls_key: Option<PathBuf>,
    auth_token_file: Option<PathBuf>,
    listen_plaintext: Option<bool>,
}

fn parse_inflight(val: &str) -> Result<usize, String> {
    match val.parse::<usize>() {
        Ok(n) if n > 0 => Ok(n),
        _ => Err(format!("expected a positive number, got '{val}'")),
    }
}

impl Default for DaemonOptions {
    fn default() -> Self {
        Self {
            stdio: false,
            parent_pid: None,
            socket_path: None,
            db: None,
            otel_file: None,
            models_files: Vec::new(),
            config: DaemonConfig::default(),
            sandbox_root: None,
            builtin_plugins: BuiltinPlugins::new(PathBuf::new()),
            log_level: None,
            log_format: None,
            profile: None,
            config_path: None,
            limits: LimitOverrides::default(),
            confirm_allow_all: false,
            db_password_file: None,
            db_schema: None,
            prepared: None,
            attach_dir: None,
            no_attach: false,
            max_inflight_requests: None,
            python_max_memory_flag: false,
            tcp: crate::tcp::TcpOptions::default(),
        }
    }
}

/// The usage line `borrild --help` prints.
pub const USAGE: &str = "borrild [--stdio [--parent-pid PID] | --socket PATH] [--db PATH|sqlite://PATH|:memory:|postgres://URL] [--models PATH]... [--otel-file PATH] [--allow-api-key-env VAR] [--allow-api-key-base-url URL] [--coding-root DIR [--coding-sandbox] [--no-coding-instructions] [--coding-checkpoints DIR | --no-coding-checkpoints] [--coding-checkpoint-turns N] [--coding-checkpoint-max-mib N] [--coding-checkpoint-file-mib N] [--coding-secret-path PATTERN]...] [--sandbox-root DIR | --no-sandbox] [--sandbox-network] [--sandbox-bwrap PATH] [--sandbox-cgroup DIR] [--sandbox-read-only PATH]... [--sandbox-cpu-secs N] [--sandbox-memory-mib N] [--sandbox-max-procs N] [--sandbox-max-file-mib N] [--sandbox-max-open-files N] [--sandbox-quota-mib N] [--sandbox-expire-days N] [--python-timeout-secs N] [--python-max-code-bytes N] [--python-max-output-bytes N] [--python-max-recursion N] [--python-max-concurrency N] [--python-max-memory-mib N] [--plugin FILE.wasm]... [--wasm-fuel N] [--wasm-memory-mb N] [--wasm-timeout-ms N] [--wasm-max-output-bytes N] [--wasm-max-concurrency N] [--log-level FILTER] [--log-format text|json] [--profile development|production] [--config FILE.toml] [--allow-uid UID]... [--confirm-allow-all] [--db-password-file FILE] [--db-schema NAME] [--attach-dir DIR | --no-attach] [--listen IP:PORT (--tls-cert FILE --tls-key FILE | --listen-plaintext) [--auth-token-file FILE]] [--max-inflight-requests N] [--max-steps-per-turn N|unlimited] [--max-turn-spend-usd USD|unlimited] [--daily-spend-per-user-usd USD|unlimited] [--max-subagent-depth N] [--max-concurrent-subagents N] [--max-turn-model-calls N|unlimited] [--wrap-up-warning-at FRACTION] [--wrap-up-allowance-usd USD] [--wrap-up-steps N] [--wrap-up-notice-amounts true|false] [--switch-confirm-context-tokens N|unlimited]\n       borrild --version\n       borrild health [--socket PATH]\n       borrild upgrade [--db PATH|sqlite://PATH|postgres://URL] [--db-password-file FILE] [--db-schema NAME] [--config FILE] [--profile development|production] [--check]";

impl DaemonOptions {
    /// Parses `borrild`'s flags, without the program name.
    ///
    /// Returns `None` for `--help`.
    ///
    /// # Errors
    ///
    /// Returns a message naming an unknown flag, a flag with a missing or invalid value, or
    /// contradictory flags.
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
                        opts.db = Some(val);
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
                    Some("text") => opts.log_format = Some(LogFormat::Text),
                    Some("json") => opts.log_format = Some(LogFormat::Json),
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
                "--db-password-file" => {
                    let val = args.next().ok_or(
                        "--db-password-file requires a path to a file holding the password",
                    )?;
                    opts.db_password_file = Some(PathBuf::from(val));
                }
                "--db-schema" => {
                    let val = args
                        .next()
                        .ok_or("--db-schema requires a PostgreSQL schema name")?;
                    crate::db::check_schema_name(&val)?;
                    opts.db_schema = Some(val);
                }
                flag if flag.starts_with("--sandbox-")
                    || flag.starts_with("--python-")
                    || flag.starts_with("--coding-")
                    || flag.starts_with("--no-coding-")
                    || flag == "--no-sandbox" =>
                {
                    match opts.builtin_plugins.apply_flag(flag, || args.next()) {
                        Ok(true) => {
                            if flag == "--python-max-memory-mib" {
                                opts.python_max_memory_flag = true;
                            }
                        }
                        Ok(false) => {
                            return Err(format!("unknown argument: {flag}"));
                        }
                        Err(message) => {
                            return Err(message);
                        }
                    }
                }
                "--profile" => {
                    let val = args
                        .next()
                        .ok_or("--profile requires 'development' or 'production'")?;
                    opts.profile = Some(
                        val.parse::<Profile>()
                            .map_err(|e| format!("--profile: {e}"))?,
                    );
                }
                "--config" => {
                    let val = args
                        .next()
                        .ok_or("--config requires a path to a TOML file")?;
                    opts.config_path = Some(PathBuf::from(val));
                }
                "--allow-uid" => {
                    let val = args.next().ok_or("--allow-uid requires a numeric UID")?;
                    let uid = val
                        .parse::<u32>()
                        .map_err(|_| format!("--allow-uid requires a numeric UID, got '{val}'"))?;
                    opts.config.allowed_uids.push(uid);
                }
                "--confirm-allow-all" => {
                    opts.confirm_allow_all = true;
                }
                "--attach-dir" => {
                    let dir = args.next().ok_or("--attach-dir requires a directory")?;
                    opts.attach_dir = Some(PathBuf::from(dir));
                }
                "--no-attach" => {
                    opts.no_attach = true;
                }
                "--listen" => {
                    let val = args
                        .next()
                        .ok_or("--listen requires an IP address and port, such as 0.0.0.0:7443")?;
                    opts.tcp.listen = Some(val);
                }
                "--tls-cert" => {
                    let val = args
                        .next()
                        .ok_or("--tls-cert requires a path to a PEM certificate chain")?;
                    opts.tcp.tls_cert = Some(PathBuf::from(val));
                }
                "--tls-key" => {
                    let val = args
                        .next()
                        .ok_or("--tls-key requires a path to a PEM private key")?;
                    opts.tcp.tls_key = Some(PathBuf::from(val));
                }
                "--auth-token-file" => {
                    let val = args
                        .next()
                        .ok_or("--auth-token-file requires a path to a file holding the token")?;
                    opts.tcp.auth_token_file = Some(PathBuf::from(val));
                }
                "--listen-plaintext" => {
                    opts.tcp.plaintext = true;
                }
                "--max-inflight-requests" => {
                    let val = args
                        .next()
                        .ok_or("--max-inflight-requests requires a positive number")?;
                    opts.max_inflight_requests = Some(
                        parse_inflight(&val)
                            .map_err(|e| format!("--max-inflight-requests: {e}"))?,
                    );
                }
                flag if flag
                    .strip_prefix("--")
                    .and_then(|k| LimitName::from_key(&k.replace('-', "_")))
                    .is_some() =>
                {
                    let name = LimitName::from_key(&flag[2..].replace('-', "_"))
                        .ok_or_else(|| format!("unknown argument: {flag}"))?;
                    let val = args
                        .next()
                        .ok_or_else(|| format!("{flag} requires a value or 'unlimited'"))?;
                    let limit = LimitOverrides::parse_value(name, &val)
                        .map_err(|e| format!("{flag}: {e}"))?;
                    opts.limits
                        .set(name, limit)
                        .map_err(|e| format!("{flag}: {e}"))?;
                }
                "--help" | "-h" => return Ok(None),
                other => {
                    return Err(format!("unknown argument: {other}"));
                }
            }
        }
        if opts.stdio && opts.socket_path.is_some() {
            return Err("--stdio and --socket cannot be used together".to_string());
        }
        if opts.stdio && opts.tcp.listen.is_some() {
            return Err("--stdio and --listen cannot be used together".to_string());
        }
        if opts.sandbox_root.is_some() && !opts.builtin_plugins.sandbox_enabled {
            return Err("--sandbox-root and --no-sandbox cannot be used together".to_string());
        }
        if opts.attach_dir.is_some() && opts.no_attach {
            return Err("--attach-dir and --no-attach cannot be used together".to_string());
        }
        if opts.builtin_plugins.coding_checkpoints.is_some()
            && opts.builtin_plugins.coding_checkpoints_off
        {
            return Err(
                "--coding-checkpoints and --no-coding-checkpoints cannot be used together"
                    .to_string(),
            );
        }
        Ok(Some(opts))
    }

    /// Reads the config file, picks the profile and fills settings no flag gave from the
    /// file's `[daemon]` table, then works out the effective limits. Runs once; later calls
    /// do nothing.
    ///
    /// # Errors
    ///
    /// Returns a message when the config file can't be read or has an unknown key or a bad
    /// value, or `BORRIL_PROFILE` names no profile.
    pub fn prepare(&mut self) -> Result<&Prepared, String> {
        if self.prepared.is_none() {
            let (file, config_source) = match &self.config_path {
                Some(path) => (
                    Some(ConfigFile::load(path).map_err(|e| e.to_string())?),
                    "flag",
                ),
                None => (
                    ConfigFile::from_env().map_err(|e| e.to_string())?,
                    "BORRIL_CONFIG",
                ),
            };
            let (profile, profile_source) =
                resolve_profile(self.profile, file.as_ref()).map_err(|e| e.to_string())?;
            let mut limits = EffectiveLimits::for_profile(profile);
            if let Some(file) = &file {
                let section: DaemonSection =
                    serde_json::from_value(serde_json::Value::Object(file.daemon.clone()))
                        .map_err(|e| {
                            format!("config file {}: [daemon]: {e}", file.path.display())
                        })?;
                let base = file.path.parent().map(PathBuf::from).unwrap_or_default();
                if self.db.is_none() {
                    self.db = section.db;
                }
                if self.socket_path.is_none() {
                    self.socket_path = section.socket.map(|p| base.join(p));
                }
                if self.sandbox_root.is_none() {
                    self.sandbox_root = section.sandbox_root.map(|p| base.join(p));
                }
                if self.log_format.is_none() {
                    self.log_format = section.log_format;
                }
                if self.log_level.is_none() {
                    self.log_level = section.log_level;
                }
                if self.config.allowed_uids.is_empty() {
                    self.config.allowed_uids = section.allowed_uids.unwrap_or_default();
                }
                let flag_models = std::mem::take(&mut self.models_files);
                self.models_files = section
                    .models
                    .unwrap_or_default()
                    .into_iter()
                    .map(|m| base.join(m))
                    .chain(flag_models)
                    .collect();
                self.confirm_allow_all |= section.confirm_allow_all.unwrap_or(false);
                if section.sandbox == Some(false) {
                    self.builtin_plugins.sandbox_enabled = false;
                }
                if self.db_password_file.is_none() {
                    self.db_password_file = section.db_password_file.map(|p| base.join(p));
                }
                if self.tcp.listen.is_none() {
                    self.tcp.listen = section.listen;
                }
                if self.tcp.tls_cert.is_none() {
                    self.tcp.tls_cert = section.tls_cert.map(|p| base.join(p));
                }
                if self.tcp.tls_key.is_none() {
                    self.tcp.tls_key = section.tls_key.map(|p| base.join(p));
                }
                if self.tcp.auth_token_file.is_none() {
                    self.tcp.auth_token_file = section.auth_token_file.map(|p| base.join(p));
                }
                self.tcp.plaintext |= section.listen_plaintext.unwrap_or(false);
                if self.db_schema.is_none()
                    && let Some(schema) = section.db_schema
                {
                    crate::db::check_schema_name(&schema).map_err(|e| {
                        format!(
                            "config file {}: [daemon] db_schema: {e}",
                            file.path.display()
                        )
                    })?;
                    self.db_schema = Some(schema);
                }
                if section.max_inflight_requests == Some(0) {
                    return Err(format!(
                        "config file {}: [daemon]: max_inflight_requests must be positive",
                        file.path.display()
                    ));
                }
                if self.max_inflight_requests.is_none() {
                    self.max_inflight_requests = section.max_inflight_requests;
                }
                if !self.python_max_memory_flag
                    && let Some(mib) = section.python_max_memory_mib
                {
                    let mut python = self.builtin_plugins.python_limits.clone();
                    python.max_memory_bytes = mib.saturating_mul(1 << 20);
                    python.validate().map_err(|e| {
                        format!(
                            "config file {}: [daemon] python_max_memory_mib: {e}",
                            file.path.display()
                        )
                    })?;
                    self.builtin_plugins.python_limits = python;
                }
                if self.builtin_plugins.coding_root.is_none()
                    && let Some(root) = section.coding_root.map(|p| base.join(p))
                {
                    if !root.is_dir() {
                        return Err(format!(
                            "config file {}: [daemon] coding_root '{}' is not a directory",
                            file.path.display(),
                            root.display()
                        ));
                    }
                    self.builtin_plugins.coding_root = Some(root);
                }
                if section.coding_sandbox == Some(true) {
                    self.builtin_plugins.coding_sandbox = true;
                }
                let configured = section.coding_secret_paths.unwrap_or_default();
                if configured.iter().any(|p| p.trim().is_empty()) {
                    return Err(format!(
                        "config file {}: [daemon] coding_secret_paths holds an empty pattern",
                        file.path.display()
                    ));
                }
                let flagged = std::mem::take(&mut self.builtin_plugins.coding_secret_paths);
                self.builtin_plugins.coding_secret_paths =
                    configured.into_iter().chain(flagged).collect();
                limits.apply(file.limits(profile), LimitSource::ConfigFile);
            }
            if self.db.is_none() {
                self.db = std::env::var("BORRIL_DB")
                    .ok()
                    .filter(|v| !v.trim().is_empty());
            }
            if self.db.is_none() && profile == Profile::Development {
                self.db = Some("borril.db".to_string());
            }
            if self.log_format.is_none() {
                self.log_format = Some(match profile {
                    Profile::Production => LogFormat::Json,
                    Profile::Development => LogFormat::Text,
                });
            }
            limits.apply(&self.limits, LimitSource::Flag);
            self.prepared = Some(Prepared {
                profile,
                profile_source,
                config_source: file.as_ref().map(|_| config_source),
                config_file: file,
                limits,
            });
        }
        Ok(self.prepared.as_ref().expect("prepared above"))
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
    /// A checkpoint directory made for an in-memory database, to remove on exit.
    pub temporary_checkpoints: Option<PathBuf>,
    /// Providers registered because [`DaemonConfig::credentials`] holds their credentials.
    pub env_providers: Vec<String>,
    /// Keeps the store's file lock for as long as it is held.
    pub store: OpenStore,
    /// The profile, config file and limits the daemon runs under.
    pub prepared: Prepared,
}

/// Opens the store, the model catalog, the providers and the built-in plugins.
///
/// # Errors
///
/// Returns an error if the store or a catalog file cannot be opened, or a plugin cannot be
/// registered.
pub async fn launch(opts: DaemonOptions) -> Result<Launched, Box<dyn std::error::Error>> {
    launch_with_mode(opts, false).await
}

/// Opens an existing store for read-only observation.
///
/// The store is opened without a lock, schema creation or migration. No stored credentials
/// are registered, no maintenance, recovery or sweep runs, and MCP servers are not
/// connected. No attach socket is offered.
///
/// # Errors
///
/// Returns an error if the store or a catalog file cannot be read, the store has another
/// schema version, or a plugin cannot be registered.
pub async fn launch_read_only(opts: DaemonOptions) -> Result<Launched, Box<dyn std::error::Error>> {
    launch_with_mode(opts, true).await
}

async fn launch_with_mode(
    mut opts: DaemonOptions,
    read_only: bool,
) -> Result<Launched, Box<dyn std::error::Error>> {
    let prepared = opts.prepare()?.clone();
    let DaemonOptions {
        db,
        otel_file,
        models_files,
        config: mut daemon_cfg,
        sandbox_root,
        mut builtin_plugins,
        db_password_file,
        db_schema,
        confirm_allow_all,
        attach_dir,
        no_attach,
        max_inflight_requests,
        ..
    } = opts;
    daemon_cfg.wasm_limits.validate()?;
    if let Some(limit) = max_inflight_requests {
        daemon_cfg.max_inflight_requests_per_conn = limit;
    }
    let db = store_location(db, db_password_file.as_deref(), db_schema)?;
    let production = prepared.profile == Profile::Production;
    if production && matches!(db, StoreLocation::Memory) && !read_only {
        return Err("the production profile needs a durable database, not :memory:: pass --db PATH or --db postgres://URL".into());
    }
    if production && builtin_plugins.sandbox_enabled && sandbox_root.is_none() && !read_only {
        return Err("the production profile needs a lasting sandbox directory: pass --sandbox-root DIR, or turn the sandbox off with --no-sandbox; a temporary directory loses the workspaces on restart".into());
    }
    let opened = if read_only {
        db.open_read_only().await?
    } else {
        db.open(if production {
            UpgradePolicy::Explicit
        } else {
            UpgradePolicy::Automatic
        })
        .await?
    };
    let store = opened.store.clone();
    let (catalog, catalog_warnings) = ModelCatalog::from_env_with_update(
        borril_runtime::paths::models_update_path(|name| std::env::var(name).ok()).as_deref(),
    );
    for warn in catalog_warnings {
        tracing::warn!("catalog: {warn}");
    }
    if let Some(file) = &prepared.config_file {
        file.apply_catalog(&catalog)?;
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

    let telemetry = if read_only {
        TelemetryExporter::disabled()
    } else {
        let mut tel_cfg = TelemetryConfig::from_env();
        if let Some(path) = otel_file {
            tel_cfg.jsonl_path = Some(path);
        }
        TelemetryExporter::new(tel_cfg)
    };
    let runtime = BorrilRuntime::with_telemetry_and_catalog_and_maintenance(
        store,
        OutputHygiene::from_env(),
        telemetry,
        catalog.clone(),
        !read_only,
    );
    runtime.set_exclusive_store(!read_only && !matches!(db, StoreLocation::Postgres { .. }));
    runtime.set_limits(prepared.limits.clone());
    if let Some(file) = &prepared.config_file {
        runtime.set_developer_permission_rules(file.permission_rules(prepared.profile));
    }
    runtime.set_allow_all_confirmed(confirm_allow_all);
    let env_providers = if read_only {
        Vec::new()
    } else {
        register_providers(&runtime, &catalog, &daemon_cfg.credentials).await
    };

    if read_only {
        builtin_plugins.sandbox_expiry = None;
        builtin_plugins.coding_checkpoints = None;
        builtin_plugins.coding_checkpoints_off = true;
    }
    let (sandbox_root, temporary_sandbox) = match sandbox_root {
        Some(root) => (root, false),
        None if !builtin_plugins.sandbox_enabled => (PathBuf::new(), false),
        None if read_only => db
            .default_sandbox_root()
            .unwrap_or_else(|_| (PathBuf::new(), false)),
        None => db.default_sandbox_root()?,
    };
    builtin_plugins.sandbox_root = sandbox_root.clone();
    let mut temporary_checkpoints = None;
    if !read_only
        && builtin_plugins.coding_root.is_some()
        && builtin_plugins.coding_checkpoints.is_none()
        && !builtin_plugins.coding_checkpoints_off
    {
        builtin_plugins.coding_checkpoints = db.default_checkpoints_dir();
        if matches!(db, StoreLocation::Memory) {
            temporary_checkpoints = builtin_plugins.coding_checkpoints.clone();
        }
    }
    if let StoreLocation::Sqlite(path) = &db {
        builtin_plugins.coding_checkpoint_exclude.push(path.clone());
    }
    crate::register_builtin_plugins(&runtime, &builtin_plugins).await?;
    if !read_only && let Some(file) = &prepared.config_file {
        runtime
            .connect_mcp_servers(&file.mcp_servers(prepared.profile))
            .await?;
    }
    daemon_cfg.sandbox_root = builtin_plugins
        .sandbox_enabled
        .then(|| sandbox_root.clone());
    if !read_only
        && let StoreLocation::Sqlite(path) = &db
        && !no_attach
    {
        let dir = attach_dir.unwrap_or_else(crate::attach::default_dir);
        let socket = crate::attach::socket_path_in(&dir, path);
        match socket {
            Ok(socket) => daemon_cfg.attach_socket = Some(socket),
            Err(e) => tracing::warn!("no attach socket for {}: {e}", path.display()),
        }
    }

    Ok(Launched {
        runtime,
        config: daemon_cfg,
        db,
        sandbox_root,
        temporary_sandbox,
        temporary_checkpoints,
        env_providers,
        store: opened,
        prepared,
    })
}

/// Registers every provider of `catalog` that `credentials` cover, replacing ones registered
/// before under the same id, and returns their ids.
pub async fn register_providers(
    runtime: &BorrilRuntime,
    catalog: &ModelCatalog,
    credentials: &crate::ProviderCredentials,
) -> Vec<String> {
    let builtin_provider_ids: HashSet<String> = ModelCatalog::with_builtin_defaults()
        .providers()
        .into_iter()
        .map(|p| p.id)
        .collect();
    let mut loaded = Vec::new();
    for mut info in catalog.providers() {
        if !credentials.registers(&info, builtin_provider_ids.contains(&info.id)) {
            if let Some(remedy) = credentials.remedy(&info) {
                runtime.explain_missing_provider(&info.id, remedy);
            }
            continue;
        }
        if let crate::ProviderCredentials::Given(given) = credentials
            && let Some(url) = given.base_url(&info.id)
        {
            info.base_url = url.to_string();
            info.base_url_env.clear();
        }
        match build_provider(&info, catalog, |var| credentials.lookup(&info, var)) {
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

fn store_location(
    db: Option<String>,
    password_file: Option<&std::path::Path>,
    schema: Option<String>,
) -> Result<StoreLocation, String> {
    let db = db.ok_or(
        "the production profile needs a durable database: pass --db PATH or --db postgres://URL",
    )?;
    let db = match password_file {
        Some(file) => with_password_file(&db, file)?,
        None => db,
    };
    StoreLocation::parse(&db)?.with_schema(schema)
}

/// Usage of `borrild upgrade`.
pub const UPGRADE_USAGE: &str = "borrild upgrade [--db PATH|sqlite://PATH|postgres://URL] [--db-password-file FILE] [--db-schema NAME] [--config FILE] [--profile development|production] [--check]";

/// Runs `borrild upgrade`: reports where the store's schema stands and, without `--check`,
/// upgrades it to this build's version. Nothing else starts: no runtime, providers or
/// plugins. Returns the process exit code.
pub async fn run_upgrade(args: Vec<String>) -> i32 {
    let mut check = false;
    let mut rest = Vec::new();
    let mut iter = args.into_iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--check" => check = true,
            "--db" | "--db-password-file" | "--db-schema" | "--config" | "--profile" => {
                let Some(value) = iter.next() else {
                    eprintln!("{arg} needs a value\nUsage: {UPGRADE_USAGE}");
                    return 2;
                };
                rest.push(arg);
                rest.push(value);
            }
            "-h" | "--help" => {
                println!("Usage: {UPGRADE_USAGE}");
                return 0;
            }
            other => {
                eprintln!("unknown argument '{other}'\nUsage: {UPGRADE_USAGE}");
                return 2;
            }
        }
    }
    let mut opts = match DaemonOptions::parse(rest) {
        Ok(Some(opts)) => opts,
        Ok(None) => return 0,
        Err(message) => {
            eprintln!("{message}");
            return 2;
        }
    };
    if let Err(message) = opts.prepare() {
        eprintln!("{message}");
        return 2;
    }
    let db = match store_location(
        opts.db.take(),
        opts.db_password_file.as_deref(),
        opts.db_schema.take(),
    ) {
        Ok(db) => db,
        Err(message) => {
            eprintln!("{message}");
            return 2;
        }
    };
    let status = match db.schema_status().await {
        Ok(status) => status,
        Err(message) => {
            eprintln!("{message}");
            return 1;
        }
    };
    println!("database: {db}");
    println!("schema: {}", status.current);
    println!("this build: {}", status.target);
    if status.current > status.target {
        eprintln!(
            "the database is newer than this build: upgrade Borril to use it; Borril never downgrades a database"
        );
        return 1;
    }
    let pending = borril_runtime::store::upgrade::steps_between(status.current, status.target);
    if status.current == 0 {
        println!(
            "the database is empty; it is created with schema {} on first start",
            status.target
        );
        return 0;
    }
    if pending.is_empty() {
        println!("up to date");
        return 0;
    }
    println!("pending steps:");
    for step in &pending {
        println!("  {step}");
    }
    if check {
        println!("nothing changed (--check)");
        return 0;
    }
    if matches!(db, StoreLocation::Postgres { .. }) {
        println!(
            "PostgreSQL: the steps run in one transaction under the migration lock; take a backup with pg_dump first, because nothing here copies the data"
        );
    }
    match db.upgrade().await {
        Ok(report) => {
            if let Some(backup) = &report.backup {
                println!("backup: {} (verified)", backup.display());
            }
            println!(
                "upgraded from schema {} to {}; integrity, foreign keys and schema shape checked",
                report.from, report.to
            );
            0
        }
        Err(message) => {
            eprintln!("upgrade failed: {message}");
            1
        }
    }
}

fn with_password_file(db: &str, file: &std::path::Path) -> Result<String, String> {
    if !(db.starts_with("postgres://") || db.starts_with("postgresql://")) {
        return Err("--db-password-file needs a postgres:// database".into());
    }
    let raw = std::fs::read_to_string(file)
        .map_err(|e| format!("--db-password-file {}: {e}", file.display()))?;
    let password = raw.trim_end_matches(['\n', '\r']);
    let encoded: String = password
        .bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
                (b as char).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect();
    let sep = if db.contains('?') { '&' } else { '?' };
    Ok(format!("{db}{sep}password={encoded}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Result<Option<DaemonOptions>, String> {
        DaemonOptions::parse(args.iter().map(|a| (*a).to_string()))
    }

    #[test]
    fn refuses_contradictory_flag_pairs_in_either_order() {
        let cases: &[(&[&str], &str)] = &[
            (
                &["--stdio", "--socket", "/tmp/borril.sock"],
                "--stdio and --socket cannot be used together",
            ),
            (
                &["--socket", "/tmp/borril.sock", "--stdio"],
                "--stdio and --socket cannot be used together",
            ),
            (
                &["--sandbox-root", "/tmp/workspaces", "--no-sandbox"],
                "--sandbox-root and --no-sandbox cannot be used together",
            ),
            (
                &["--no-sandbox", "--sandbox-root", "/tmp/workspaces"],
                "--sandbox-root and --no-sandbox cannot be used together",
            ),
            (
                &["--attach-dir", "/tmp/attach", "--no-attach"],
                "--attach-dir and --no-attach cannot be used together",
            ),
            (
                &["--no-attach", "--attach-dir", "/tmp/attach"],
                "--attach-dir and --no-attach cannot be used together",
            ),
            (
                &[
                    "--coding-checkpoints",
                    "/tmp/checkpoints",
                    "--no-coding-checkpoints",
                ],
                "--coding-checkpoints and --no-coding-checkpoints cannot be used together",
            ),
            (
                &[
                    "--no-coding-checkpoints",
                    "--coding-checkpoints",
                    "/tmp/checkpoints",
                ],
                "--coding-checkpoints and --no-coding-checkpoints cannot be used together",
            ),
        ];

        for (args, expected) in cases {
            let err = parse(args).expect_err(&format!("expected error for {args:?}"));
            assert_eq!(err, *expected, "args: {args:?}");
        }
    }

    #[test]
    fn accepts_each_mutually_exclusive_flag_individually() {
        let stdio = parse(&["--stdio"]).unwrap().unwrap();
        assert!(stdio.stdio);
        assert!(stdio.socket_path.is_none());

        let socket = parse(&["--socket", "/tmp/borril.sock"]).unwrap().unwrap();
        assert!(!socket.stdio);
        assert_eq!(
            socket.socket_path.as_deref(),
            Some(std::path::Path::new("/tmp/borril.sock"))
        );

        let sandbox_root = parse(&["--sandbox-root", "/tmp/workspaces"])
            .unwrap()
            .unwrap();
        assert!(sandbox_root.builtin_plugins.sandbox_enabled);
        assert_eq!(
            sandbox_root.sandbox_root.as_deref(),
            Some(std::path::Path::new("/tmp/workspaces"))
        );

        let no_sandbox = parse(&["--no-sandbox"]).unwrap().unwrap();
        assert!(!no_sandbox.builtin_plugins.sandbox_enabled);
        assert!(no_sandbox.sandbox_root.is_none());

        let attach_dir = parse(&["--attach-dir", "/tmp/attach"]).unwrap().unwrap();
        assert!(!attach_dir.no_attach);
        assert_eq!(
            attach_dir.attach_dir.as_deref(),
            Some(std::path::Path::new("/tmp/attach"))
        );

        let no_attach = parse(&["--no-attach"]).unwrap().unwrap();
        assert!(no_attach.no_attach);
        assert!(no_attach.attach_dir.is_none());

        let checkpoints = parse(&["--coding-checkpoints", "/tmp/checkpoints"])
            .unwrap()
            .unwrap();
        assert!(!checkpoints.builtin_plugins.coding_checkpoints_off);
        assert_eq!(
            checkpoints.builtin_plugins.coding_checkpoints.as_deref(),
            Some(std::path::Path::new("/tmp/checkpoints"))
        );

        let no_checkpoints = parse(&["--no-coding-checkpoints"]).unwrap().unwrap();
        assert!(no_checkpoints.builtin_plugins.coding_checkpoints_off);
        assert!(no_checkpoints.builtin_plugins.coding_checkpoints.is_none());
    }
}
