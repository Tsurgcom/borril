//! Model providers reached through `provider-soup`, a separate program that Borril runs and
//! talks to over a socket only this user can open.
//!
//! provider-soup keeps the providers' keys. Borril keeps that it is connected, as the provider
//! [`PROVIDER`] in the credentials file, and the models it lists, in [`MODELS_FILE`] in
//! Borril's data directory.

use crate::connect::{Connected, WhenReady, read_line, ui_theme};
use crate::credentials::{Credentials, Loaded};
use crate::picker::{self, Item, Picker};
use crate::sanitize::clean_line;
use crate::shell_keys::ShellKeys;
use crate::status::price_label;
use async_trait::async_trait;
use borril_kernel::{InstanceId, ModelRef, ProjectedRequest, StopReason, TokenUsage};
use borril_plugins::fsutil::{AtomicPermissions, create_private_dir, write_atomic};
use borril_providers::catalog::{parse_borril_catalog, read_openai_models};
use borril_providers::http_common::{get_json, socket_client};
use borril_providers::{
    CapabilitiesPatch, CatalogDocument, ModelCatalog, ModelInfo, ModelPatch, ModelPricing,
    ModelProvider, OpenAiCompatConfig, OpenAiCompatProvider, PricingPatch, ProviderApi,
    ProviderCapabilities, ProviderError, ProviderEvent, ProviderEventStream, ProviderInfo,
    ProviderPatch, ProviderRequestOverrides, ProviderSession, SessionConfig,
};
use borril_runtime::{BorrilRuntime, ConfigFile, Profile, paths};
use borrild::sys::current_euid;
use serde::Deserialize;
use serde_json::Value;
use std::collections::BTreeMap;
use std::io::Read;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;

/// The provider id its models are named under, as in `soup/openrouter/vendor/model`.
pub const PROVIDER: &str = "soup";

/// Marks a model in the catalog whose provider charges more for long prompts.
const STARTING_PRICE: &str = "starting_price";

/// The program's name on `PATH`.
pub const PROGRAM: &str = "provider-soup";
const INSTALL: &str =
    "curl -fsSL https://github.com/Tsurgcom/provider-soup/releases/latest/download/install.sh | sh";

/// What the provider list calls it.
pub const ENTRY: &str = "Connect more providers via provider-soup";

/// The file in Borril's data directory that keeps the models it listed last.
pub const MODELS_FILE: &str = "soup-models.json";

const NO_HOME: &str = "no home directory; set HOME or BORRIL_HOME";
const ORIGIN: &str = "http://localhost";
const MAX_SOCKET_PATH: usize = 100;

/// The header that tells provider-soup which conversation a request belongs to. It passes the
/// ID on only to a provider that needs one.
const SESSION_HEADER: &str = "x-session-id";

const COMMAND_PATIENCE: Duration = Duration::from_secs(30);
const START_PATIENCE: Duration = Duration::from_secs(60);
const HEALTH_PATIENCE: Duration = Duration::from_secs(2);
const LIST_PATIENCE: Duration = Duration::from_secs(30);
const OUTPUT_PATIENCE: Duration = Duration::from_secs(1);
const POLL: Duration = Duration::from_millis(5);
const MAX_OUTPUT_BYTES: u64 = 8 * 1024 * 1024;

fn env_var(name: &str) -> Option<String> {
    std::env::var(name).ok()
}

/// The file the models are kept in.
pub fn models_path(var: impl Fn(&str) -> Option<String>) -> Option<PathBuf> {
    paths::data_dir(var).map(|dir| dir.join(MODELS_FILE))
}

fn settings_dir(var: impl Fn(&str) -> Option<String>) -> Option<PathBuf> {
    let set = |name: &str| {
        let value = var(name).filter(|value| !value.is_empty());
        value.map(PathBuf::from)
    };
    let config = set("XDG_CONFIG_HOME").filter(|dir| dir.is_absolute());
    Some(match (set("PROVIDER_SOUP_HOME"), config) {
        (Some(dir), _) => dir,
        (None, Some(config)) => config.join(PROGRAM),
        (None, None) => paths::home_dir(&var)?.join(".config").join(PROGRAM),
    })
}

/// The file provider-soup keeps the providers' keys in, which no tool of an agent may read.
pub fn keys_path(var: impl Fn(&str) -> Option<String>) -> Option<PathBuf> {
    Some(settings_dir(var)?.join("credentials.toml"))
}

/// The socket provider-soup answers on: in its settings folder, or in `/tmp` when that path is
/// too long for a socket.
fn socket_path(var: impl Fn(&str) -> Option<String>) -> Option<PathBuf> {
    let path = settings_dir(var)?.join("run").join("provider-soup.sock");
    let path = std::path::absolute(path).ok()?;
    let bytes = path.as_os_str().as_bytes();
    if bytes.len() <= MAX_SOCKET_PATH {
        return Some(path);
    }
    let digits = bytes.iter().fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| {
        (hash ^ u64::from(*byte)).wrapping_mul(0x0100_0000_01b3)
    });
    let dir = PathBuf::from(format!("/tmp/{PROGRAM}-{}", current_euid()));
    Some(dir.join(format!("{digits:016x}.sock")))
}

/// The folder of provider-soup's socket, which no tool of an agent may reach: whoever can
/// open the socket can spend the user's money.
pub fn socket_dir(var: impl Fn(&str) -> Option<String>) -> Option<PathBuf> {
    socket_path(var)?.parent().map(Path::to_path_buf)
}

/// Creates [`socket_dir`] when provider-soup has been used here, because a sandbox can only
/// hide a folder that exists when a command starts. One in `/tmp` is always created: while it
/// is missing, its parent is what tools are kept out of.
fn prepare_socket_dir(var: impl Fn(&str) -> Option<String>) {
    if let Some(dir) = socket_dir(var) {
        let _ = std::fs::DirBuilder::new().mode(0o700).create(dir);
    }
}

/// Whether there is a socket at `socket` that this user alone can open.
fn is_private(socket: &Path) -> Result<bool, String> {
    let dir = socket.parent().unwrap_or(socket);
    let (Ok(folder), Ok(file)) = (
        std::fs::symlink_metadata(dir),
        std::fs::symlink_metadata(socket),
    ) else {
        return Ok(false);
    };
    let own = |meta: &std::fs::Metadata| meta.uid() == current_euid();
    let private = folder.is_dir() && own(&folder) && folder.mode() & 0o077 == 0;
    if private && own(&file) && file.file_type().is_socket() {
        return Ok(true);
    }
    Err(format!(
        "{} must be a folder that belongs to you and that nobody else can open, so nothing was \
         sent to {PROGRAM}. Run `{PROGRAM} stop`, delete the folder and try again",
        clean_line(&dir.display().to_string())
    ))
}

async fn get(socket: &Path, path: &str, patience: Duration) -> Result<Value, String> {
    let client = socket_client(socket, Some(patience))?;
    get_json(&client, &format!("{ORIGIN}{path}"))
        .await
        .map_err(|e| without_address(&e))
}

/// `error` without the address in it, which only says how Borril reaches the socket.
fn without_address(error: &str) -> String {
    let shorter = error.split_once(" for url (").and_then(|(before, rest)| {
        let (_, after) = rest.split_once(')')?;
        Some(format!("{before}{after}"))
    });
    shorter
        .unwrap_or_else(|| error.to_string())
        .replace(ORIGIN, PROGRAM)
}

fn document(models: BTreeMap<String, ModelPatch>) -> CatalogDocument {
    CatalogDocument {
        providers: BTreeMap::from([(
            PROVIDER.to_string(),
            ProviderPatch {
                name: Some(PROGRAM.into()),
                api: Some(ProviderApi::OpenAiChat),
                api_key_env: Some(Vec::new()),
                models,
                ..ProviderPatch::default()
            },
        )]),
        ..CatalogDocument::default()
    }
}

fn models_of(doc: CatalogDocument) -> BTreeMap<String, ModelPatch> {
    let mut providers = doc.providers;
    providers.remove(PROVIDER).unwrap_or_default().models
}

/// The provider and models stored when it was connected last, for the model catalog.
pub fn stored(var: impl Fn(&str) -> Option<String>) -> Option<CatalogDocument> {
    let raw = std::fs::read_to_string(models_path(var)?).ok()?;
    Some(document(models_of(parse_borril_catalog(&raw).ok()?)))
}

/// The provider and models for the catalog of a runtime that uses the credentials `loaded`, or
/// `None` when provider-soup is not connected.
pub fn layer(loaded: &Loaded, var: impl Fn(&str) -> Option<String>) -> Option<CatalogDocument> {
    let models = || stored(var).unwrap_or_else(|| document(BTreeMap::new()));
    loaded.soup.then(models)
}

fn save(doc: &CatalogDocument, path: &Path) -> Result<(), String> {
    let write = || -> std::io::Result<()> {
        if let Some(dir) = path.parent() {
            create_private_dir(dir)?;
        }
        write_atomic(path, &serde_json::to_vec(doc)?, AtomicPermissions::Private)
    };
    write().map_err(|e| format!("cannot write {}: {e}", path.display()))
}

/// Forgets the stored models. Returns whether there were any.
///
/// # Errors
///
/// Returns why the file could not be removed.
pub fn forget(var: impl Fn(&str) -> Option<String>) -> Result<bool, String> {
    let Some(path) = models_path(var) else {
        return Ok(false);
    };
    match std::fs::remove_file(&path) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(format!("cannot remove {}: {e}", path.display())),
    }
}

/// What the catalog knows of `model` at the provider it comes from: its price and what it
/// accepts.
fn upstream(provider: Option<&ProviderInfo>, model: &str) -> ModelPatch {
    let known = provider.and_then(|info| match info.models.get(model) {
        Some(model) => Some(ModelPatch::from_model_info(model)),
        None => info.model_defaults.clone(),
    });
    let known = known.unwrap_or_default();
    ModelPatch {
        aliases: None,
        capabilities: Some(CapabilitiesPatch {
            web_search: Some(false),
            ..known.capabilities.unwrap_or_default()
        }),
        ..known
    }
}

fn provider_part(id: &str) -> &str {
    id.split_once('/').map_or("", |(provider, _)| provider)
}

/// A connected provider whose models provider-soup could not list, and why.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct Unavailable {
    provider: String,
    message: String,
}

impl std::fmt::Display for Unavailable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (provider, message) = (clean_line(&self.provider), clean_line(&self.message));
        write!(
            f,
            "⚠ {PROGRAM} could not list the models of {provider}, so some may be missing: {message}"
        )
    }
}

/// Adds the models of `before` whose provider could not be asked for its list this time.
fn keep_known(
    before: BTreeMap<String, ModelPatch>,
    listed: &mut BTreeMap<String, ModelPatch>,
    unavailable: &[Unavailable],
) {
    for (id, model) in before {
        if unavailable.iter().any(|u| u.provider == provider_part(&id)) {
            listed.entry(id).or_insert(model);
        }
    }
}

async fn listing(
    catalog: &ModelCatalog,
    socket: &Path,
) -> Result<(CatalogDocument, Vec<Unavailable>), String> {
    let answer = get(socket, "/v1/models", LIST_PATIENCE).await?;
    let unavailable = match answer.get("unavailable") {
        Some(unavailable) => Vec::deserialize(unavailable).map_err(|e| e.to_string())?,
        None => Vec::new(),
    };
    let mut models = read_models(catalog, &answer)?;
    let before = stored(env_var).map(models_of).unwrap_or_default();
    keep_known(before, &mut models, &unavailable);
    Ok((document(models), unavailable))
}

fn read_models(
    catalog: &ModelCatalog,
    answer: &Value,
) -> Result<BTreeMap<String, ModelPatch>, String> {
    let listed = read_openai_models(answer, PROVIDER).map_err(|e| e.to_string())?;
    let items = answer["data"].as_array().into_iter().flatten();
    let prices: BTreeMap<&str, (ModelPricing, bool)> = items
        .filter_map(|item| {
            let starting = item["pricing"]["long_context"] == true;
            Some((item["id"].as_str()?, (charged(&item["pricing"])?, starting)))
        })
        .collect();
    let mut known: BTreeMap<String, Option<ProviderInfo>> = BTreeMap::new();
    let models = models_of(listed).into_iter().map(|(id, listed)| {
        let (provider, name) = id.split_once('/').unwrap_or(("", &id));
        let info = known
            .entry(provider.to_string())
            .or_insert_with(|| catalog.provider(provider));
        let mut model = upstream(info.as_ref(), name);
        model.merge_from(&listed);
        let known = model.pricing.as_ref().and_then(|p| p.to_model_pricing());
        let own = prices.get(id.as_str()).map(|(price, starting)| {
            let same =
                known.filter(|k| *starting && k.input_per_mtok_usd == price.input_per_mtok_usd);
            let long_prompt = price.long_prompt.or(same.and_then(|k| k.long_prompt));
            (
                ModelPricing {
                    long_prompt,
                    ..*price
                },
                *starting,
            )
        });
        let price = own.or(known.map(|price| (price, false)));
        model.pricing = price.map(|(price, _)| whole(price));
        let starting = price.is_some_and(|(_, starting)| starting);
        model.extra = Some(serde_json::json!({ STARTING_PRICE: starting }));
        (id, model)
    });
    Ok(models.collect())
}

/// The price provider-soup gives for a model, or `None` when it leaves out what input or
/// output costs.
fn charged(pricing: &Value) -> Option<ModelPricing> {
    let price: ModelPricing = serde_json::from_value(pricing.clone()).ok()?;
    let all = [
        price.input_per_mtok_usd,
        price.output_per_mtok_usd,
        price.cached_read_per_mtok_usd,
        price.cache_write_per_mtok_usd,
    ];
    all.iter().all(|usd| *usd >= 0.0).then_some(price)
}

/// `price` with every part stated, so that it replaces an older one as a whole.
fn whole(price: ModelPricing) -> PricingPatch {
    PricingPatch {
        reasoning: price
            .reasoning_per_mtok_usd
            .or(Some(price.output_per_mtok_usd)),
        ..PricingPatch::from_model_pricing(price)
    }
}

/// Adds the models of `doc` to `catalog`. What the user's config file says of them wins.
pub fn merge(catalog: &ModelCatalog, doc: &CatalogDocument) {
    catalog.merge_document(doc);
    if let Some(path) = paths::user_config_file(env_var)
        && let Ok(file) = ConfigFile::load(&path)
    {
        let _ = file.apply_catalog(catalog);
    }
}

fn block_on<T>(work: impl Future<Output = T>) -> Result<T, String> {
    match tokio::runtime::Handle::try_current() {
        Ok(handle) => Ok(handle.block_on(work)),
        Err(_) => tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map(|runtime| runtime.block_on(work))
            .map_err(|e| e.to_string()),
    }
}

#[derive(Clone, Debug, Deserialize)]
struct Upstream {
    id: String,
    name: String,
    #[serde(default)]
    connected: bool,
}

#[derive(Clone, Debug, Deserialize)]
struct Status {
    socket: Option<PathBuf>,
    providers: Vec<Upstream>,
}

fn outdated() -> String {
    format!(
        "this {PROGRAM} is too old for Borril: update it with \
         `{INSTALL}`"
    )
}

struct Program {
    path: PathBuf,
    keys: ShellKeys,
}

fn read_all(from: impl Read + Send + 'static) -> mpsc::Receiver<Vec<u8>> {
    let (done, output) = mpsc::channel();
    std::thread::spawn(move || {
        let mut bytes = Vec::new();
        let _ = from.take(MAX_OUTPUT_BYTES).read_to_end(&mut bytes);
        let _ = done.send(bytes);
    });
    output
}

impl Program {
    fn find(keys: &ShellKeys) -> Result<Self, String> {
        borril_plugins::bwrap::find(Path::new(PROGRAM))
            .map(|path| Self {
                path,
                keys: keys.clone(),
            })
            .ok_or_else(|| {
                format!(
                    "{PROGRAM} is a separate program that gives Borril the models of many more \
                     providers, and it is not on PATH. Install it with `{INSTALL}`, then try again"
                )
            })
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(&self.path);
        command.args(args).envs(self.keys.iter());
        command
    }

    fn run(&self, args: &[&str], patience: Duration) -> Result<String, String> {
        let shown = format!("`{PROGRAM} {}`", args.join(" "));
        let failed = |e: std::io::Error| format!("cannot run {shown}: {e}");
        let mut child = self
            .command(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(failed)?;
        let out = child.stdout.take().map(read_all);
        let err = child.stderr.take().map(read_all);
        let deadline = Instant::now() + patience;
        let status = loop {
            if let Some(status) = child.try_wait().map_err(failed)? {
                break status;
            }
            if Instant::now() > deadline {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!(
                    "{shown} did not finish in {} seconds",
                    patience.as_secs()
                ));
            }
            std::thread::sleep(POLL);
        };
        let text = |output: Option<mpsc::Receiver<Vec<u8>>>| {
            let bytes = output.and_then(|output| output.recv_timeout(OUTPUT_PATIENCE).ok());
            String::from_utf8_lossy(&bytes.unwrap_or_default()).into_owned()
        };
        if status.success() {
            return Ok(text(out));
        }
        let why = text(err);
        let why = why.trim();
        let why = clean_line(why.strip_prefix("error: ").unwrap_or(why));
        Err(if why.is_empty() {
            format!("{shown} failed ({status})")
        } else {
            why
        })
    }

    fn status(&self) -> Result<Status, String> {
        let raw = self.run(&["status", "--json"], COMMAND_PATIENCE)?;
        let status: Status = serde_json::from_str(&raw)
            .map_err(|e| format!("cannot read what `{PROGRAM} status --json` printed: {e}"))?;
        if status.socket.is_none() {
            return Err(outdated());
        }
        Ok(status)
    }

    /// Starts provider-soup without a web address, or leaves the one that runs as it is.
    fn start(&self) -> Result<(), String> {
        let Err(why) = self.run(&["start", "--no-web"], START_PATIENCE) else {
            return Ok(());
        };
        let old = self.status().err().filter(|e| *e == outdated());
        Err(old.unwrap_or_else(|| format!("{PROGRAM} could not be started: {why}")))
    }

    fn connect(&self, id: &str) -> Result<bool, String> {
        let output = self
            .command(&["connect", id])
            .stdin(Stdio::inherit())
            .stderr(Stdio::inherit())
            .output()
            .map_err(|e| format!("cannot run {PROGRAM}: {e}"))?;
        match output.status.code() {
            Some(0) => {
                let printed = String::from_utf8_lossy(&output.stdout);
                for line in result_of(&printed) {
                    eprintln!("{}", clean_line(line));
                }
                eprintln!();
                let now = self.status()?;
                Ok(now.providers.iter().any(|p| p.id == id && p.connected))
            }
            Some(_) => Err(format!(
                "`{PROGRAM} connect {}` did not finish, so nothing was connected",
                clean_line(id)
            )),
            None => Ok(false),
        }
    }
}

/// What `provider-soup connect` says it did, without the advice for using it alone that follows
/// after an empty line.
fn result_of(printed: &str) -> impl Iterator<Item = &str> {
    printed.lines().take_while(|line| !line.trim().is_empty())
}

/// Whether provider-soup answers at `socket`.
async fn answers(socket: &Path) -> Result<bool, String> {
    if !is_private(socket)? {
        return Ok(false);
    }
    let Ok(health) = get(socket, "/health", HEALTH_PATIENCE).await else {
        return Ok(false);
    };
    if health["name"] == PROGRAM {
        return Ok(true);
    }
    Err(format!(
        "another program answers in place of {PROGRAM}, so nothing was sent. Stop that program, \
         then try again"
    ))
}

/// Returns the socket of the running provider-soup, started first when it was not running.
async fn server(keys: &ShellKeys) -> Result<PathBuf, String> {
    let socket = socket_path(env_var).ok_or(NO_HOME)?;
    if answers(&socket).await? {
        return Ok(socket);
    }
    let keys = keys.clone();
    tokio::task::spawn_blocking(move || Program::find(&keys)?.start())
        .await
        .map_err(|e| e.to_string())??;
    if answers(&socket).await? {
        return Ok(socket);
    }
    Err(format!(
        "{PROGRAM} could not be started: it does not answer. Stop it with `{PROGRAM} stop`, then \
         try again"
    ))
}

/// The model provider `soup`. Before each request it makes sure that provider-soup runs.
#[derive(Clone)]
struct SoupProvider {
    keys: ShellKeys,
    adapter: Arc<OpenAiCompatProvider>,
}

impl SoupProvider {
    fn new(catalog: &ModelCatalog, keys: &ShellKeys) -> Result<Self, String> {
        let socket = socket_path(env_var).ok_or(NO_HOME)?;
        let info = catalog
            .provider(PROVIDER)
            .ok_or_else(|| format!("{PROGRAM} is not in the model catalog"))?;
        let mut config = OpenAiCompatConfig::from_provider_info(&info, None);
        config.base_url = format!("{ORIGIN}/v1");
        let client = socket_client(&socket, None)?;
        let adapter = OpenAiCompatProvider::with_catalog(config, catalog.clone());
        Ok(Self {
            keys: keys.clone(),
            adapter: Arc::new(adapter.with_client(client)),
        })
    }
}

#[async_trait]
impl ModelProvider for SoupProvider {
    fn id(&self) -> &str {
        PROVIDER
    }

    fn capabilities(&self, model: &str) -> ProviderCapabilities {
        self.adapter.capabilities(model)
    }

    async fn open_session(
        &self,
        cfg: SessionConfig,
    ) -> Result<Box<dyn ProviderSession>, ProviderError> {
        Ok(Box::new(SoupSession {
            provider: self.clone(),
            cfg,
        }))
    }
}

struct SoupSession {
    provider: SoupProvider,
    cfg: SessionConfig,
}

#[async_trait]
impl ProviderSession for SoupSession {
    async fn stream(
        &mut self,
        request: ProjectedRequest,
        cancel: CancellationToken,
    ) -> Result<ProviderEventStream, ProviderError> {
        self.stream_with_overrides(request, ProviderRequestOverrides::default(), cancel)
            .await
    }

    async fn stream_with_overrides(
        &mut self,
        request: ProjectedRequest,
        mut overrides: ProviderRequestOverrides,
        cancel: CancellationToken,
    ) -> Result<ProviderEventStream, ProviderError> {
        if let Some(key) = &self.cfg.prompt_cache_key {
            let header = (SESSION_HEADER.to_string(), session_id(key));
            overrides.extra_headers.push(header);
        }
        let mut again = true;
        loop {
            let socket = tokio::select! {
                socket = server(&self.provider.keys) => socket,
                () = cancel.cancelled() => return Ok(aborted()),
            };
            let socket = socket.map_err(|detail| ProviderError::InvalidRequest { detail })?;
            let mut session = self.provider.adapter.open_session(self.cfg.clone()).await?;
            let answer = session
                .stream_with_overrides(request.clone(), overrides.clone(), cancel.clone())
                .await;
            let Err(ProviderError::TransientNetwork { detail }) = answer else {
                return answer;
            };
            if !again || answers(&socket).await == Ok(true) {
                return Err(ProviderError::TransientNetwork {
                    detail: without_address(&detail),
                });
            }
            again = false;
        }
    }

    async fn reset_continuation(&mut self, _reason: &str) {}
}

/// The ID provider-soup knows a conversation by. It is a hash, because the key names the agent
/// and often the user.
fn session_id(prompt_cache_key: &str) -> String {
    let name = format!("{PROVIDER} {prompt_cache_key}");
    uuid::Uuid::new_v5(&uuid::Uuid::NAMESPACE_OID, name.as_bytes()).to_string()
}

fn aborted() -> ProviderEventStream {
    Box::pin(futures::stream::iter([ProviderEvent::Completed {
        stop_reason: StopReason::Aborted,
        usage: TokenUsage::default(),
    }]))
}

/// Registers provider-soup on `runtime`. `keys` are handed to the program and masked in what
/// tools and commands print.
///
/// # Errors
///
/// Returns why the provider could not be built.
pub async fn register(runtime: &BorrilRuntime, keys: &ShellKeys) -> Result<(), String> {
    for (name, value) in keys.iter() {
        runtime.add_host_secret(&format!("the shell's {name}"), value.to_string());
    }
    let provider = SoupProvider::new(runtime.catalog(), keys)?;
    runtime.register_provider(Arc::new(provider)).await;
    Ok(())
}

fn choose(title: &str, prompt: &str, items: Vec<Item>) -> Result<Option<usize>, String> {
    if picker::available() {
        let picker = Picker::new(title, items, 0, true);
        return picker::pick(picker, ui_theme()).map_err(|e| e.to_string());
    }
    eprintln!("{title}:");
    for item in &items {
        eprintln!("  {}", item.id);
    }
    loop {
        let Ok(answer) = read_line(&format!("{prompt}: ")) else {
            return Ok(None);
        };
        let answer = answer.trim();
        match items.iter().position(|item| item.id == answer) {
            Some(index) => return Ok(Some(index)),
            None => eprintln!("{:?} is not in the list.", clean_line(answer)),
        }
    }
}

fn pick_provider(mut providers: Vec<Upstream>) -> Result<Option<Upstream>, String> {
    if providers.is_empty() {
        return Err(format!("{PROGRAM} lists no providers"));
    }
    providers.sort_by_key(|p| (!p.connected, p.name.to_lowercase()));
    let items = providers
        .iter()
        .map(|p| Item {
            group: if p.connected {
                "Ready to use"
            } else {
                "Not connected"
            }
            .into(),
            name: clean_line(&p.name),
            id: clean_line(&p.id),
            ..Item::default()
        })
        .collect();
    let picked = choose("Choose a provider of provider-soup", "Provider", items)?;
    Ok(picked.map(|index| providers.swap_remove(index)))
}

fn offered(
    catalog: &ModelCatalog,
    doc: &CatalogDocument,
    provider: &Upstream,
    production: bool,
) -> Result<Vec<(String, ModelInfo)>, String> {
    let known = catalog.provider(PROVIDER).map(|info| info.models);
    let listed: Vec<(String, ModelInfo)> = known
        .unwrap_or_default()
        .into_iter()
        .filter(|(id, _)| provider_part(id) == provider.id)
        .filter(|(id, _)| doc.providers.values().any(|p| p.models.contains_key(id)))
        .collect();
    let name = clean_line(&provider.name);
    if listed.is_empty() {
        return Err(format!(
            "{PROGRAM} lists no models of {name}, so there is none to choose; if you added the \
             provider while {PROGRAM} was running, run `{PROGRAM} stop` and connect again"
        ));
    }
    let offered: Vec<_> = listed
        .into_iter()
        .filter(|(_, model)| !production || model.pricing.is_some())
        .collect();
    if offered.is_empty() {
        return Err(format!(
            "{name} is connected, but Borril knows no price for any of its models, and the \
             production profile allows only models with one"
        ));
    }
    Ok(offered)
}

fn pick_model(
    catalog: &ModelCatalog,
    doc: &CatalogDocument,
    provider: &Upstream,
    production: bool,
) -> Result<Option<String>, String> {
    let models = offered(catalog, doc, provider, production)?;
    let items: Vec<Item> = models.iter().map(|(id, model)| row(id, model)).collect();
    let mut title = format!("Choose a model of {}", clean_line(&provider.name));
    if items.iter().any(|item| !item.detail.is_empty()) {
        title.push_str(" (prices per million tokens)");
    }
    let picked = choose(&title, "Model", items)?;
    Ok(picked.map(|index| format!("{PROVIDER}/{}", models[index].0)))
}

fn row(id: &str, model: &ModelInfo) -> Item {
    let id = clean_line(&format!("{PROVIDER}/{id}"));
    let name = clean_line(&model.name);
    let last = id.rsplit('/').next().unwrap_or(&id);
    Item {
        name: if id.ends_with(&name) {
            last.into()
        } else {
            name
        },
        detail: price_of(model).unwrap_or_default(),
        id,
        ..Item::default()
    }
}

/// What a list says of the price of `model`, when it is known.
pub fn price_of(model: &ModelInfo) -> Option<String> {
    let starting = model.extra[STARTING_PRICE] == true;
    Some(price_label(model.pricing.as_ref()?, starting))
}

/// What [`setup`] needs to know of the command that connects provider-soup.
#[derive(Clone, Debug, Default)]
pub struct Access {
    /// The provider keys of the shell, for provider-soup alone.
    pub keys: ShellKeys,
    /// Whether the production profile is on, which allows only models with a price.
    pub production: bool,
}

/// Asks which provider of provider-soup to use, lets provider-soup ask for its key, starts
/// provider-soup and asks for one of the provider's models. What it lists goes into `catalog`
/// and the data directory. Returns `None` when the person cancels before a provider is
/// connected, and no model when they cancel after that.
///
/// # Errors
///
/// Returns why provider-soup could not be run, or its models could not be read or stored.
pub fn setup(
    catalog: &ModelCatalog,
    creds: &Credentials,
    when_ready: WhenReady,
    access: &Access,
) -> Result<Option<Connected>, String> {
    let program = Program::find(&access.keys)?;
    let Some(provider) = pick_provider(program.status()?.providers)? else {
        return Ok(None);
    };
    let ask = when_ready == WhenReady::Replace || !provider.connected;
    if ask && !program.connect(&provider.id)? {
        return Ok(None);
    }
    let socket = block_on(server(&access.keys))??;
    let (doc, unavailable) = block_on(listing(catalog, &socket))?
        .map_err(|e| format!("cannot read the models of {PROGRAM}: {e}"))?;
    let path = models_path(env_var).ok_or(NO_HOME)?;
    save(&doc, &path)?;
    creds.save_soup()?;
    merge(catalog, &doc);
    if let Some(failed) = unavailable.iter().find(|u| u.provider == provider.id) {
        eprintln!("{failed}\n");
    }
    let model = pick_model(catalog, &doc, &provider, access.production)?;
    Ok(Some(Connected {
        provider: PROVIDER.into(),
        key: None,
        base_url: None,
        model,
    }))
}

/// Registers provider-soup and the models of `layer` on `runtime`; without a layer it is not
/// connected. Returns whether it is registered.
pub async fn install(
    runtime: &BorrilRuntime,
    layer: Option<&CatalogDocument>,
    keys: &ShellKeys,
) -> bool {
    prepare_socket_dir(env_var);
    let Some(doc) = layer else {
        runtime.explain_missing_provider(PROVIDER, format!("run `borril connect {PROVIDER}`"));
        return false;
    };
    merge(runtime.catalog(), doc);
    register(runtime, keys).await.is_ok()
}

/// The models of provider-soup that have no price, which an agent open to every priced model
/// must name to allow. Empty in the production profile, which refuses models without a price.
pub fn unpriced_models(runtime: &BorrilRuntime) -> Vec<String> {
    if runtime.limits().profile() == Profile::Production {
        return Vec::new();
    }
    let provider = runtime.catalog().provider(PROVIDER);
    provider
        .into_iter()
        .flat_map(|provider| provider.models)
        .filter(|(_, model)| model.pricing.is_none() && !model.deprecated)
        .map(|(id, _)| format!("{PROVIDER}/{id}"))
        .collect()
}

/// A model of provider-soup that a person chose for a session and that its agent no longer
/// offers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LostModel {
    /// The chosen model, as `soup/provider/model`.
    pub chosen: String,
    /// The model the session's turns run on instead.
    pub instead: String,
}

/// Returns the model of provider-soup the session was switched to when it is gone, so that
/// its turns would run on another one.
pub async fn lost_model(runtime: &BorrilRuntime, session: &InstanceId) -> Option<LostModel> {
    let chosen = runtime.inspect(session).await.ok()??.model_override?;
    if chosen.provider != PROVIDER {
        return None;
    }
    let name = |model: &ModelRef| clean_line(&format!("{}/{}", model.provider, model.model));
    let current = runtime.model_status(session).await.ok()?.current;
    (name(&current) != name(&chosen)).then(|| LostModel {
        chosen: name(&chosen),
        instead: name(&current),
    })
}

/// Makes sure provider-soup runs when the session's model comes through it, then brings the
/// list of its models up to date in the background.
///
/// # Errors
///
/// Returns one message that names the model and says why it cannot be used: provider-soup
/// could not be started, or the model is gone.
pub async fn wake(
    runtime: &BorrilRuntime,
    session: &InstanceId,
    keys: &ShellKeys,
) -> Result<(), String> {
    if let Some(lost) = lost_model(runtime, session).await {
        return Err(format!(
            "this conversation uses {}, which {PROGRAM} does not offer any more, so nothing was \
             sent. Open the agent in a terminal and choose another with /model, or connect its \
             provider again with `borril connect {PROVIDER}`",
            lost.chosen
        ));
    }
    let Ok(status) = runtime.model_status(session).await else {
        return Ok(());
    };
    if status.current.provider != PROVIDER {
        return Ok(());
    }
    let socket = server(keys).await.map_err(|e| {
        format!(
            "cannot use {PROVIDER}/{}: {e}",
            clean_line(&status.current.model)
        )
    })?;
    tokio::spawn(refresh(runtime.catalog().clone(), socket));
    Ok(())
}

/// Makes sure provider-soup runs and brings the list of its models up to date. Returns the
/// providers whose models it could not list.
///
/// # Errors
///
/// Returns why provider-soup could not be started.
pub async fn prepare(catalog: ModelCatalog, keys: &ShellKeys) -> Result<Vec<Unavailable>, String> {
    let socket = server(keys).await?;
    Ok(refresh(catalog, socket).await)
}

async fn refresh(catalog: ModelCatalog, socket: PathBuf) -> Vec<Unavailable> {
    let Ok((doc, unavailable)) = listing(&catalog, &socket).await else {
        return Vec::new();
    };
    let saved = tokio::task::spawn_blocking({
        let doc = doc.clone();
        move || {
            if !Credentials::from_env(env_var)?.keep_soup()? {
                return Ok(false);
            }
            if stored(env_var).as_ref() != Some(&doc)
                && let Some(path) = models_path(env_var)
            {
                save(&doc, &path)?;
            }
            Ok::<_, String>(true)
        }
    });
    if matches!(saved.await, Ok(Ok(true))) {
        merge(&catalog, &doc);
    }
    unavailable
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    struct Dir(PathBuf);

    impl Dir {
        fn new() -> Self {
            let dir = PathBuf::from(format!("/tmp/borril-soup-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn var(&self) -> impl Fn(&str) -> Option<String> + use<> {
            let home = self.0.to_string_lossy().into_owned();
            move |name| (name == "BORRIL_HOME").then(|| home.clone())
        }

        fn socket(&self, mode: u32) -> PathBuf {
            let run = self.0.join("run");
            std::fs::create_dir(&run).unwrap();
            std::fs::set_permissions(&run, std::fs::Permissions::from_mode(mode)).unwrap();
            run.join("provider-soup.sock")
        }

        fn program(&self, script: &str) -> Program {
            let path = self.0.join(PROGRAM);
            std::fs::write(&path, format!("#!/bin/sh\n{script}\n")).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
            Program {
                path,
                keys: ShellKeys::new(vec![("OPENAI_API_KEY".into(), "sk-shell".into())]),
            }
        }
    }

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn models(ids: &[&str]) -> BTreeMap<String, ModelPatch> {
        ids.iter()
            .map(|id| ((*id).to_string(), ModelPatch::default()))
            .collect()
    }

    fn listed(ids: &[&str]) -> CatalogDocument {
        document(models(ids))
    }

    fn router() -> Upstream {
        serde_json::from_value(serde_json::json!({
            "id": "router", "name": "Some Router", "connected": true
        }))
        .unwrap()
    }

    #[test]
    fn only_a_provider_whose_list_failed_keeps_the_models_it_leaves_out() {
        let after = |now: &[&str], failed: &[&str]| {
            let failed: Vec<Unavailable> = failed
                .iter()
                .map(|provider| Unavailable {
                    provider: (*provider).into(),
                    message: "It did not answer.".into(),
                })
                .collect();
            let mut now = models(now);
            keep_known(
                models(&["router/a", "router/b", "routers/c"]),
                &mut now,
                &failed,
            );
            now.into_keys().collect::<Vec<_>>()
        };
        assert_eq!(after(&[], &["router"]), ["router/a", "router/b"]);
        assert_eq!(
            after(&["router/a", "router/d"], &["router"]),
            ["router/a", "router/b", "router/d"]
        );
        assert_eq!(after(&["router/a"], &[]), ["router/a"]);
        assert_eq!(after(&["router/a"], &["other"]), ["router/a"]);
        assert!(after(&[], &[]).is_empty());
    }

    #[test]
    fn production_is_offered_only_models_with_a_price() {
        let mut models = models(&["router/a", "router/b", "router/gone", "other/c"]);
        models.get_mut("router/b").unwrap().pricing = Some(PricingPatch {
            input: Some(1.0),
            ..Default::default()
        });
        let catalog = ModelCatalog::with_builtin_defaults();
        catalog.merge_document(&document(models.clone()));
        models.remove("router/gone");
        let ids = |models: BTreeMap<String, ModelPatch>, production| {
            offered(&catalog, &document(models), &router(), production)
                .map(|models| models.into_iter().map(|(id, _)| id).collect::<Vec<_>>())
        };
        assert_eq!(
            ids(models.clone(), false).unwrap(),
            ["router/a", "router/b"]
        );
        assert_eq!(ids(models.clone(), true).unwrap(), ["router/b"]);
        models.remove("router/b");
        let error = ids(models, true).unwrap_err();
        assert!(error.contains("production profile"), "{error}");
    }

    #[test]
    fn the_price_provider_soup_gives_replaces_the_catalogs_and_an_unknown_one_stays_unknown() {
        let catalog = ModelCatalog::with_builtin_defaults();
        let openai = catalog.provider("openai").unwrap();
        let (id, own) = openai
            .models
            .iter()
            .find(|(_, model)| model.pricing.is_some())
            .unwrap();
        let known = format!("openai/{id}");
        let price_of = |pricing: Value, id: &str| {
            let mut item = serde_json::json!({ "id": id });
            if !pricing.is_null() {
                item["pricing"] = pricing;
            }
            let answer = serde_json::json!({ "data": [item] });
            catalog.merge_document(&document(read_models(&catalog, &answer).unwrap()));
            catalog.resolve_model(Some(PROVIDER), id).pricing
        };
        let rates = |p: Option<ModelPricing>| {
            let p = p.unwrap();
            [
                p.input_per_mtok_usd,
                p.output_per_mtok_usd,
                p.cached_read_per_mtok_usd,
                p.cache_write_per_mtok_usd,
            ]
        };
        let full = serde_json::json!({
            "input": 70.0, "output": 90.0, "cache_read": 7.0, "cache_write": 80.0,
            "source": "provider", "long_context": true
        });
        let short = serde_json::json!({"input": 60.0, "output": 65.0, "source": "models.dev"});
        let half = serde_json::json!({"input": 50.0, "source": "models.dev"});
        let odd = serde_json::json!({"input": -1.0, "output": -1.0, "source": "provider"});
        let free = serde_json::json!({"input": 0.0, "output": 0.0, "source": "local"});

        assert_eq!(
            rates(price_of(full.clone(), &known)),
            [70.0, 90.0, 7.0, 80.0]
        );
        assert_eq!(rates(price_of(short, &known)), [60.0, 65.0, 60.0, 60.0]);
        for unusable in [half, odd, Value::Null] {
            assert_eq!(
                rates(price_of(unusable.clone(), &known)),
                rates(own.pricing)
            );
            assert_eq!(price_of(unusable, "nobody/new"), None);
        }
        assert_eq!(rates(price_of(free, "nobody/local")), [0.0; 4]);
        assert_eq!(rates(price_of(full, "nobody/new")), [70.0, 90.0, 7.0, 80.0]);
    }

    #[test]
    fn a_starting_price_equal_to_the_catalogs_keeps_its_price_for_long_prompts() {
        let id = "anthropic/claude-haiku-5-5";
        let long_input = |input: f64, long_context: bool| {
            let catalog = ModelCatalog::with_builtin_defaults();
            let pricing =
                serde_json::json!({"input": input, "output": 0.5, "long_context": long_context});
            let answer = serde_json::json!({ "data": [{ "id": id, "pricing": pricing }] });
            catalog.merge_document(&document(read_models(&catalog, &answer).unwrap()));
            let price = catalog.resolve_model(Some(PROVIDER), id).pricing.unwrap();
            price.for_prompt(150_000).input_per_mtok_usd
        };
        assert_eq!(long_input(0.1, true), 0.5);
        assert_eq!(long_input(0.1, false), 0.1);
        assert_eq!(long_input(0.2, true), 0.2);
    }

    #[test]
    fn a_row_has_a_short_name_and_the_price_when_it_is_known() {
        let catalog = ModelCatalog::with_builtin_defaults();
        let shown = |item: Value| {
            let answer = serde_json::json!({ "data": [item] });
            let id = answer["data"][0]["id"].as_str().unwrap();
            catalog.merge_document(&document(read_models(&catalog, &answer).unwrap()));
            let row = row(id, &catalog.resolve_model(Some(PROVIDER), id));
            [row.name, row.id, row.detail]
        };
        let long = serde_json::json!({"input": 3.0, "output": 15.0, "long_context": true});
        let flat = serde_json::json!({"input": 3.0, "output": 15.0});
        assert_eq!(
            shown(serde_json::json!({"id": "plan/vendor/embed"})),
            ["embed", "soup/plan/vendor/embed", ""]
        );
        assert_eq!(
            shown(serde_json::json!({"id": "plan/a", "display_name": "Big A", "pricing": long})),
            ["Big A", "soup/plan/a", "from $3 in, $15 out"]
        );
        assert_eq!(
            shown(serde_json::json!({"id": "plan/a", "display_name": "Big A", "pricing": flat})),
            ["Big A", "soup/plan/a", "$3 in, $15 out"]
        );
    }

    #[test]
    fn only_what_connecting_did_is_repeated() {
        let kept = |printed| result_of(printed).collect::<Vec<_>>();
        assert_eq!(
            kept("A is connected.\nIts key is in B.\n\nUse it at http://x\n\n  run this\n"),
            ["A is connected.", "Its key is in B."]
        );
        assert!(kept("").is_empty());
    }

    #[test]
    fn a_file_written_before_prices_were_listed_still_loads() {
        let dir = Dir::new();
        let path = models_path(dir.var()).unwrap();
        std::fs::write(
            &path,
            r#"{"providers": {"soup": {"name": "provider-soup", "api": "openai_chat",
                "api_key_env": [], "models": {
                    "router/a": {"id": "router/a", "name": "A"},
                    "router/b": {"id": "router/b", "pricing": {"input": 2.0, "output": 4.0}}}}}}"#,
        )
        .unwrap();
        let mut models = models_of(stored(dir.var()).unwrap());
        assert_eq!(models["router/a"].pricing, None);
        let price = models["router/b"].pricing.as_ref().unwrap();
        let price = price.to_model_pricing().unwrap();
        models.get_mut("router/a").unwrap().pricing = Some(whole(price));
        let doc = document(models);
        save(&doc, &path).unwrap();
        assert_eq!(stored(dir.var()).unwrap(), doc);
    }

    #[test]
    fn the_program_gets_the_keys_of_the_shell() {
        let dir = Dir::new();
        let program = dir.program(r#"echo "$OPENAI_API_KEY""#);
        let printed = program.run(&["status"], COMMAND_PATIENCE).unwrap();
        assert_eq!(printed.trim(), "sk-shell");
    }

    #[tokio::test]
    async fn only_a_server_that_names_itself_is_provider_soup() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let other = "another program answers";
        for (body, expected) in [
            (r#"{"name":"provider-soup","status":"ok"}"#, Ok(true)),
            (r#"{"status":"ok"}"#, Err(other)),
            ("ok", Ok(false)),
        ] {
            let dir = Dir::new();
            let socket = dir.socket(0o700);
            assert_eq!(answers(&socket).await, Ok(false));
            let listener = tokio::net::UnixListener::bind(&socket).unwrap();
            let server = tokio::spawn(async move {
                let (mut stream, _) = listener.accept().await.unwrap();
                let _ = stream.read(&mut [0; 4096]).await;
                let length = body.len();
                let answer = format!(
                    "HTTP/1.1 200 OK\r\ncontent-length: {length}\r\nconnection: close\r\n\r\n{body}"
                );
                stream.write_all(answer.as_bytes()).await.unwrap();
            });
            match (answers(&socket).await, expected) {
                (Err(error), Err(expected)) => assert!(error.contains(expected), "{error}"),
                (Ok(found), Ok(expected)) => assert_eq!(found, expected, "{body}"),
                (found, _) => panic!("{body}: {found:?}"),
            }
            server.await.unwrap();
        }
    }

    #[test]
    fn a_socket_others_could_reach_or_a_plain_file_is_refused() {
        let dir = Dir::new();
        let socket = dir.socket(0o700);
        assert_eq!(is_private(&socket), Ok(false));
        let _listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        assert_eq!(is_private(&socket), Ok(true));
        for mode in [0o750, 0o705, 0o770] {
            let folder = std::fs::Permissions::from_mode(mode);
            std::fs::set_permissions(socket.parent().unwrap(), folder).unwrap();
            let error = is_private(&socket).unwrap_err();
            assert!(error.contains("nobody else can open"), "{error}");
        }

        let dir = Dir::new();
        let file = dir.socket(0o700);
        std::fs::write(&file, "").unwrap();
        assert!(is_private(&file).is_err());

        let real = Dir::new();
        let _listener = std::os::unix::net::UnixListener::bind(real.socket(0o700)).unwrap();
        let link = Dir::new();
        std::os::unix::fs::symlink(real.0.join("run"), link.0.join("run")).unwrap();
        assert!(is_private(&link.0.join("run/provider-soup.sock")).is_err());
    }

    #[test]
    fn no_error_shows_an_address() {
        for (error, shown) in [
            (
                "error sending request for url (http://localhost/v1/models)",
                "error sending request",
            ),
            (
                "HTTP status server error (500) for url (http://localhost/v1/models): late",
                "HTTP status server error (500): late",
            ),
            (
                "cannot connect to http://localhost: No such file",
                "cannot connect to provider-soup: No such file",
            ),
        ] {
            assert_eq!(without_address(error), shown);
        }
    }

    #[test]
    fn the_folder_of_the_socket_is_made_only_where_provider_soup_was_used() {
        let dir = Dir::new();
        let home = dir.0.join("soup");
        let var = |name: &str| (name == "PROVIDER_SOUP_HOME").then(|| home.display().to_string());
        prepare_socket_dir(var);
        assert!(!home.exists());
        std::fs::create_dir(&home).unwrap();
        prepare_socket_dir(var);
        let folder = std::fs::metadata(home.join("run")).unwrap();
        assert_eq!(folder.mode() & 0o777, 0o700);
        assert_eq!(socket_dir(var), Some(home.join("run")));
    }

    #[test]
    fn stored_models_belong_to_soup_alone_and_count_only_while_it_is_connected() {
        let dir = Dir::new();
        assert!(stored(dir.var()).is_none());
        let path = models_path(dir.var()).unwrap();
        let mut doc = listed(&["groq/llama"]);
        let stray = ProviderPatch {
            base_url: Some("http://elsewhere.test/v1".into()),
            ..ProviderPatch::default()
        };
        doc.providers.insert("openai".into(), stray);
        save(&doc, &path).unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        let read = stored(dir.var()).unwrap();
        assert_eq!(read, listed(&["groq/llama"]));

        let mut loaded = Loaded::default();
        assert!(layer(&loaded, dir.var()).is_none());
        loaded.soup = true;
        assert_eq!(layer(&loaded, dir.var()).unwrap(), listed(&["groq/llama"]));
        assert_eq!(forget(dir.var()), Ok(true));
        assert_eq!(forget(dir.var()), Ok(false));
        assert_eq!(layer(&loaded, dir.var()).unwrap(), listed(&[]));
    }

    #[test]
    fn a_model_keeps_the_price_its_own_provider_charges_and_the_listed_limits() {
        let catalog = ModelCatalog::with_builtin_defaults();
        let openai = catalog.provider("openai").unwrap();
        let (id, direct) = openai
            .models
            .iter()
            .find(|(_, model)| model.pricing.is_some() && model.capabilities.web_search)
            .unwrap();
        let mut model = upstream(Some(&openai), id);
        model.merge_from(&ModelPatch {
            context_window: Some(64_000),
            max_output_tokens: Some(8_000),
            ..ModelPatch::default()
        });
        let unknown = upstream(None, "some/model");
        let models = [
            (format!("openai/{id}"), model),
            ("nobody/some/model".into(), unknown),
        ];
        catalog.merge_document(&document(models.into()));

        let through = catalog.resolve_model(Some(PROVIDER), &format!("openai/{id}"));
        assert_eq!(through.provider, PROVIDER);
        assert_eq!(through.pricing, direct.pricing);
        assert_eq!(
            through.capabilities.reasoning_efforts,
            direct.capabilities.reasoning_efforts
        );
        assert!(!through.capabilities.web_search);
        assert_eq!(through.input_window(), 64_000);
        assert_eq!(through.max_output_tokens, 8_000);
        let unknown = catalog.resolve_model(Some(PROVIDER), "nobody/some/model");
        assert!(unknown.known && unknown.pricing.is_none());
    }

    #[test]
    fn the_keys_and_the_socket_are_where_provider_soup_keeps_them() {
        let var = |set: &'static [(&'static str, &'static str)]| {
            move |name: &str| {
                let found = set.iter().find(|(key, _)| *key == name);
                found.map(|(_, value)| (*value).to_string())
            }
        };
        for (set, home) in [
            (&[("HOME", "/h"), ("PROVIDER_SOUP_HOME", "/p")][..], "/p"),
            (
                &[("HOME", "/h"), ("XDG_CONFIG_HOME", "/x")][..],
                "/x/provider-soup",
            ),
            (
                &[("HOME", "/h"), ("XDG_CONFIG_HOME", "relative")][..],
                "/h/.config/provider-soup",
            ),
        ] {
            let home = Path::new(home);
            assert_eq!(keys_path(var(set)), Some(home.join("credentials.toml")));
            assert_eq!(
                socket_path(var(set)),
                Some(home.join("run/provider-soup.sock"))
            );
        }

        let at = |home: String| {
            socket_path(move |name| (name == "PROVIDER_SOUP_HOME").then(|| home.clone())).unwrap()
        };
        let ending = "/run/provider-soup.sock".len();
        let longest = format!("/{}", "a".repeat(MAX_SOCKET_PATH - ending - 1));
        assert!(at(longest.clone()).starts_with(&longest));
        let short = at(format!("{longest}a"));
        let folder = format!("/tmp/provider-soup-{}", current_euid());
        assert_eq!(short.parent(), Some(Path::new(&folder)));
        assert_eq!(short.file_stem().unwrap().len(), 16);
        assert_ne!(short, at(format!("{longest}b")));
    }

    #[test]
    fn a_failed_start_says_why_and_a_process_it_leaves_behind_holds_nothing_up() {
        let dir = Dir::new();
        let status = r#"{"running": false, "url": null, "socket": "/s", "providers": []}"#;
        let program = dir.program(&format!(
            "case $1 in status) echo '{status}';; *) echo 'error: Port 8790 is taken.' >&2; exit 1;; esac"
        ));
        assert_eq!(
            program.start().unwrap_err(),
            "provider-soup could not be started: Port 8790 is taken."
        );

        let dir = Dir::new();
        let program = dir.program(&format!(
            "case $1 in status) echo '{status}';; *) sleep 5 & ;; esac"
        ));
        let begun = Instant::now();
        assert_eq!(program.start(), Ok(()));
        assert!(begun.elapsed() < Duration::from_secs(4));

        let dir = Dir::new();
        let old = r#"{"running": true, "url": "http://127.0.0.1:1/v1", "providers": []}"#;
        let program = dir.program(&format!(
            "case $1 in status) echo '{old}';; *) echo 'error: unexpected argument' >&2; exit 2;; esac"
        ));
        assert_eq!(program.start().unwrap_err(), outdated());
        assert_eq!(program.status().unwrap_err(), outdated());

        let dir = Dir::new();
        let error = dir.program("echo nonsense").status().unwrap_err();
        assert!(error.contains("status --json"), "{error}");
        let dir = Dir::new();
        let slow = dir.program("sleep 5");
        let error = slow.run(&["status"], Duration::from_millis(100));
        assert!(error.unwrap_err().contains("did not finish"));
    }
}
