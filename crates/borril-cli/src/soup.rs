//! Model providers reached through `provider-soup`, a separate program that Borril runs and
//! talks to over HTTP.
//!
//! provider-soup keeps the providers' keys. Borril keeps its address, as the base URL of the
//! provider [`PROVIDER`] in the credentials file, and the models it lists, in [`MODELS_FILE`]
//! in Borril's data directory.

use crate::connect::{Connected, WhenReady, read_line, ui_theme};
use crate::credentials::{Credentials, check_base_url};
use crate::picker::{self, Item, Picker};
use crate::sanitize::clean_line;
use crate::shell_keys::ShellKeys;
use async_trait::async_trait;
use borril_kernel::{InstanceId, ModelRef, ProjectedRequest, StopReason, TokenUsage};
use borril_plugins::fsutil::{AtomicPermissions, create_private_dir, write_atomic};
use borril_providers::catalog::{parse_borril_catalog, read_openai_models};
use borril_providers::http_common::get_json;
use borril_providers::{
    CapabilitiesPatch, CatalogDocument, ModelCatalog, ModelPatch, ModelProvider, ProviderApi,
    ProviderCapabilities, ProviderError, ProviderEvent, ProviderEventStream, ProviderInfo,
    ProviderPatch, ProviderRequestOverrides, ProviderSession, SessionConfig, build_provider,
};
use borril_runtime::{BorrilRuntime, Profile, paths};
use borrild::GivenCredentials;
use serde::Deserialize;
use std::collections::BTreeMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, PoisonError, mpsc};
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;

/// The provider id its models are named under, as in `soup/openrouter/vendor/model`.
pub const PROVIDER: &str = "soup";

/// The program's name on `PATH`.
pub const PROGRAM: &str = "provider-soup";

/// What the provider list calls it.
pub const ENTRY: &str = "Connect more providers via provider-soup";

/// The file in Borril's data directory that keeps the models it listed last.
pub const MODELS_FILE: &str = "soup-models.json";

const COMMAND_PATIENCE: Duration = Duration::from_secs(5);
const START_PATIENCE: Duration = Duration::from_secs(20);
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

/// The file provider-soup keeps the providers' keys in, which no tool of an agent may read.
pub fn keys_path(var: impl Fn(&str) -> Option<String>) -> Option<PathBuf> {
    let set = |name: &str| {
        let value = var(name).filter(|value| !value.is_empty());
        value.map(PathBuf::from)
    };
    let config = set("XDG_CONFIG_HOME").filter(|dir| dir.is_absolute());
    let dir = match (set("PROVIDER_SOUP_HOME"), config) {
        (Some(dir), _) => dir,
        (None, Some(config)) => config.join(PROGRAM),
        (None, None) => paths::home_dir(&var)?.join(".config").join(PROGRAM),
    };
    Some(dir.join("credentials.toml"))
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

/// The provider and models for the catalog of a runtime that uses the credentials `given`, or
/// `None` when provider-soup is not connected.
pub fn layer(
    given: &GivenCredentials,
    var: impl Fn(&str) -> Option<String>,
) -> Option<CatalogDocument> {
    given.base_url(PROVIDER)?;
    Some(stored(var).unwrap_or_else(|| document(BTreeMap::new())))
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
    url: &str,
) -> Result<(CatalogDocument, Vec<Unavailable>), String> {
    let url = format!("{}/models", url.trim_end_matches('/'));
    let answer = get_json(&url, LIST_PATIENCE).await?;
    let unavailable = match answer.get("unavailable") {
        Some(unavailable) => Vec::deserialize(unavailable).map_err(|e| e.to_string())?,
        None => Vec::new(),
    };
    let listed = read_openai_models(&answer, PROVIDER).map_err(|e| e.to_string())?;
    let mut known: BTreeMap<String, Option<ProviderInfo>> = BTreeMap::new();
    let mut models: BTreeMap<String, ModelPatch> = models_of(listed)
        .into_iter()
        .map(|(id, listed)| {
            let (provider, name) = id.split_once('/').unwrap_or(("", &id));
            let info = known
                .entry(provider.to_string())
                .or_insert_with(|| catalog.provider(provider));
            let mut model = upstream(info.as_ref(), name);
            model.merge_from(&listed);
            (id, model)
        })
        .collect();
    let before = stored(env_var).map(models_of).unwrap_or_default();
    keep_known(before, &mut models, &unavailable);
    Ok((document(models), unavailable))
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
    running: bool,
    url: String,
    providers: Vec<Upstream>,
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
                    "{PROGRAM} is not on PATH. It is not published yet: build it in a checkout \
                     of the Borril repository with `cargo install --path provider-soup`, then \
                     try again"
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
        check_base_url(&status.url)?;
        Ok(status)
    }

    fn start(&self) -> Result<Status, String> {
        let status = self.status()?;
        if status.running {
            return Ok(status);
        }
        self.run(&["start"], START_PATIENCE)
            .map_err(|e| format!("{PROGRAM} could not be started: {e}"))?;
        let status = self.status()?;
        if status.running {
            Ok(status)
        } else {
            Err(format!(
                "{PROGRAM} could not be started: it does not answer at {}. Stop it with \
                 `{PROGRAM} stop`, then try again",
                clean_line(&status.url)
            ))
        }
    }

    fn connect(&self, id: &str) -> Result<bool, String> {
        let status = self
            .command(&["connect", id])
            .status()
            .map_err(|e| format!("cannot run {PROGRAM}: {e}"))?;
        match status.code() {
            Some(0) => {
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

fn health_url(url: &str) -> String {
    let url = url.trim_end_matches('/');
    format!("{}/health", url.strip_suffix("/v1").unwrap_or(url))
}

async fn is_provider_soup(url: &str) -> bool {
    let health = get_json(&health_url(url), HEALTH_PATIENCE).await;
    health.is_ok_and(|health| health["name"] == PROGRAM)
}

/// The running provider-soup, started first when it was not running.
async fn server(keys: &ShellKeys) -> Result<Status, String> {
    let keys = keys.clone();
    let status = tokio::task::spawn_blocking(move || Program::find(&keys)?.start())
        .await
        .map_err(|e| e.to_string())??;
    if is_provider_soup(&status.url).await {
        return Ok(status);
    }
    Err(format!(
        "{PROGRAM} should run at {}, but what answers there does not say it is {PROGRAM}. Run \
         `{PROGRAM} status`",
        clean_line(&status.url)
    ))
}

/// The model provider `soup`. Before each request it makes sure that provider-soup runs and
/// asks it for its address, so a prompt never goes to another program that took its port.
#[derive(Clone)]
struct SoupProvider {
    keys: ShellKeys,
    catalog: ModelCatalog,
    adapter: Arc<Mutex<(String, Arc<dyn ModelProvider>)>>,
}

impl SoupProvider {
    fn new(url: &str, catalog: &ModelCatalog, keys: &ShellKeys) -> Result<Self, ProviderError> {
        Ok(Self {
            keys: keys.clone(),
            catalog: catalog.clone(),
            adapter: Arc::new(Mutex::new((url.to_string(), adapter(url, catalog)?))),
        })
    }

    fn current(&self) -> Arc<dyn ModelProvider> {
        let adapter = self.adapter.lock().unwrap_or_else(PoisonError::into_inner);
        adapter.1.clone()
    }

    fn at(&self, url: &str) -> Result<Arc<dyn ModelProvider>, ProviderError> {
        let mut current = self.adapter.lock().unwrap_or_else(PoisonError::into_inner);
        if current.0 != url {
            *current = (url.to_string(), adapter(url, &self.catalog)?);
        }
        Ok(current.1.clone())
    }
}

fn adapter(url: &str, catalog: &ModelCatalog) -> Result<Arc<dyn ModelProvider>, ProviderError> {
    let mut info = catalog
        .provider(PROVIDER)
        .ok_or_else(|| ProviderError::InvalidRequest {
            detail: format!("{PROGRAM} is not in the model catalog"),
        })?;
    info.base_url = url.to_string();
    info.models.clear();
    build_provider(&info, catalog, |_| None)
}

#[async_trait]
impl ModelProvider for SoupProvider {
    fn id(&self) -> &str {
        PROVIDER
    }

    fn capabilities(&self, model: &str) -> ProviderCapabilities {
        self.current().capabilities(model)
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
        overrides: ProviderRequestOverrides,
        cancel: CancellationToken,
    ) -> Result<ProviderEventStream, ProviderError> {
        let mut again = true;
        loop {
            let status = tokio::select! {
                status = server(&self.provider.keys) => status,
                () = cancel.cancelled() => return Ok(aborted()),
            };
            let url = status
                .map_err(|detail| ProviderError::InvalidRequest { detail })?
                .url;
            let mut session = self
                .provider
                .at(&url)?
                .open_session(self.cfg.clone())
                .await?;
            let answer = session
                .stream_with_overrides(request.clone(), overrides.clone(), cancel.clone())
                .await;
            let lost = again && matches!(answer, Err(ProviderError::TransientNetwork { .. }));
            if !lost || is_provider_soup(&url).await {
                return answer;
            }
            again = false;
        }
    }

    async fn reset_continuation(&mut self, _reason: &str) {}
}

fn aborted() -> ProviderEventStream {
    Box::pin(futures::stream::iter([ProviderEvent::Completed {
        stop_reason: StopReason::Aborted,
        usage: TokenUsage::default(),
    }]))
}

/// Registers provider-soup on `runtime`, reached at `url` until it says otherwise. `keys` are
/// handed to the program and masked in what tools and commands print.
///
/// # Errors
///
/// Returns why the provider could not be built.
pub async fn register(runtime: &BorrilRuntime, url: &str, keys: &ShellKeys) -> Result<(), String> {
    for (name, value) in keys.iter() {
        runtime.add_host_secret(&format!("the shell's {name}"), value.to_string());
    }
    let provider = SoupProvider::new(url, runtime.catalog(), keys).map_err(|e| e.to_string())?;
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

fn offered<'a>(
    doc: &'a CatalogDocument,
    provider: &Upstream,
    production: bool,
) -> Result<Vec<(&'a String, &'a ModelPatch)>, String> {
    let listed: Vec<(&String, &ModelPatch)> = doc
        .providers
        .values()
        .flat_map(|p| &p.models)
        .filter(|(id, _)| provider_part(id) == provider.id)
        .collect();
    let name = clean_line(&provider.name);
    if listed.is_empty() {
        return Err(format!(
            "{PROGRAM} lists no models of {name}, so there is none to choose; `{PROGRAM} \
             models` shows what it has"
        ));
    }
    let priced = |(_, model): &(&String, &ModelPatch)| {
        let pricing = model.pricing.as_ref();
        pricing.is_some_and(|p| p.to_model_pricing().is_some())
    };
    let offered: Vec<_> = listed
        .into_iter()
        .filter(|model| !production || priced(model))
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
    doc: &CatalogDocument,
    provider: &Upstream,
    production: bool,
) -> Result<Option<String>, String> {
    let models = offered(doc, provider, production)?;
    let items = models
        .iter()
        .map(|(id, model)| {
            let id = clean_line(&format!("{PROVIDER}/{id}"));
            let name = model.name.as_deref().map(clean_line);
            Item {
                name: name
                    .filter(|name| !id.ends_with(name.as_str()))
                    .unwrap_or_else(|| id.clone()),
                id,
                ..Item::default()
            }
        })
        .collect();
    let title = format!("Choose a model of {}", clean_line(&provider.name));
    let picked = choose(&title, "Model", items)?;
    Ok(picked.map(|index| format!("{PROVIDER}/{}", models[index].0)))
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
    let status = block_on(server(&access.keys))??;
    let (doc, unavailable) = block_on(listing(catalog, &status.url))?
        .map_err(|e| format!("cannot read the models of {PROGRAM}: {e}"))?;
    let path = models_path(env_var).ok_or("no home directory; set HOME or BORRIL_HOME")?;
    save(&doc, &path)?;
    creds.save_base_url(PROVIDER, &status.url)?;
    catalog.merge_document(&doc);
    if let Some(failed) = unavailable.iter().find(|u| u.provider == provider.id) {
        eprintln!("{failed}");
    }
    let model = pick_model(&doc, &provider, access.production)?;
    Ok(Some(Connected {
        provider: PROVIDER.into(),
        key: None,
        base_url: Some(status.url),
        model,
    }))
}

/// Registers provider-soup and its stored models on `runtime` when `given` says it is
/// connected. Returns whether it is registered.
pub async fn install(runtime: &BorrilRuntime, given: &GivenCredentials, keys: &ShellKeys) -> bool {
    let (Some(url), Some(doc)) = (given.base_url(PROVIDER), layer(given, env_var)) else {
        runtime.explain_missing_provider(PROVIDER, format!("run `borril connect {PROVIDER}`"));
        return false;
    };
    runtime.catalog().merge_document(&doc);
    register(runtime, url, keys).await.is_ok()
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
    let status = server(keys).await.map_err(|e| {
        format!(
            "cannot use {PROVIDER}/{}: {e}",
            clean_line(&status.current.model)
        )
    })?;
    tokio::spawn(refresh(runtime.catalog().clone(), status));
    Ok(())
}

/// Makes sure provider-soup runs and brings the list of its models up to date. Returns the
/// providers whose models it could not list.
///
/// # Errors
///
/// Returns why provider-soup could not be started.
pub async fn prepare(catalog: ModelCatalog, keys: &ShellKeys) -> Result<Vec<Unavailable>, String> {
    let status = server(keys).await?;
    Ok(refresh(catalog, status).await)
}

async fn refresh(catalog: ModelCatalog, status: Status) -> Vec<Unavailable> {
    let Ok((doc, unavailable)) = listing(&catalog, &status.url).await else {
        return Vec::new();
    };
    let saved = tokio::task::spawn_blocking({
        let doc = doc.clone();
        move || {
            let creds = Credentials::from_env(env_var)?;
            let Some(url) = creds.base_url(PROVIDER)? else {
                return Ok(false);
            };
            if url != status.url {
                creds.save_base_url(PROVIDER, &status.url)?;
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
        catalog.merge_document(&doc);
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
            let dir = std::env::temp_dir().join(format!("borril-soup-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn var(&self) -> impl Fn(&str) -> Option<String> + use<> {
            let home = self.0.to_string_lossy().into_owned();
            move |name| (name == "BORRIL_HOME").then(|| home.clone())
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
        let mut models = models(&["router/a", "router/b", "other/c"]);
        models.get_mut("router/b").unwrap().pricing = Some(borril_providers::PricingPatch {
            input: Some(1.0),
            ..Default::default()
        });
        let doc = document(models);
        let ids = |production| {
            offered(&doc, &router(), production).map(|models| {
                let ids = models.into_iter().map(|(id, _)| id.clone());
                ids.collect::<Vec<_>>()
            })
        };
        assert_eq!(ids(false).unwrap(), ["router/a", "router/b"]);
        assert_eq!(ids(true).unwrap(), ["router/b"]);
        let error = offered(&listed(&["router/a"]), &router(), true).unwrap_err();
        assert!(error.contains("production profile"), "{error}");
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
        for (body, expected) in [
            (r#"{"name":"provider-soup","status":"ok"}"#, true),
            (r#"{"status":"ok"}"#, false),
            ("ok", false),
        ] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://{}/v1", listener.local_addr().unwrap());
            let server = tokio::spawn(async move {
                let (mut stream, _) = listener.accept().await.unwrap();
                let _ = stream.read(&mut [0; 4096]).await;
                let length = body.len();
                let answer = format!(
                    "HTTP/1.1 200 OK\r\ncontent-length: {length}\r\nconnection: close\r\n\r\n{body}"
                );
                stream.write_all(answer.as_bytes()).await.unwrap();
            });
            assert_eq!(is_provider_soup(&url).await, expected, "{body}");
            server.await.unwrap();
        }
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

        let mut given = GivenCredentials::new();
        assert!(layer(&given, dir.var()).is_none());
        given.set_base_url(PROVIDER, "http://127.0.0.1:9000/v1");
        assert_eq!(layer(&given, dir.var()).unwrap(), listed(&["groq/llama"]));
        assert_eq!(forget(dir.var()), Ok(true));
        assert_eq!(forget(dir.var()), Ok(false));
        assert_eq!(layer(&given, dir.var()).unwrap(), listed(&[]));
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
    fn the_keys_file_is_where_provider_soup_keeps_it() {
        let var = |set: &'static [(&'static str, &'static str)]| {
            move |name: &str| {
                let found = set.iter().find(|(key, _)| *key == name);
                found.map(|(_, value)| (*value).to_string())
            }
        };
        for (set, path) in [
            (
                &[("HOME", "/h"), ("PROVIDER_SOUP_HOME", "/p")][..],
                "/p/credentials.toml",
            ),
            (
                &[("HOME", "/h"), ("XDG_CONFIG_HOME", "/x")][..],
                "/x/provider-soup/credentials.toml",
            ),
            (
                &[("HOME", "/h"), ("XDG_CONFIG_HOME", "relative")][..],
                "/h/.config/provider-soup/credentials.toml",
            ),
        ] {
            assert_eq!(keys_path(var(set)), Some(PathBuf::from(path)));
        }
    }

    #[test]
    fn a_failed_start_says_why_and_a_process_it_leaves_behind_holds_nothing_up() {
        let dir = Dir::new();
        let status = r#"{"running": false, "url": "http://127.0.0.1:1/v1", "providers": []}"#;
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
        let error = program.start().unwrap_err();
        assert!(error.contains("does not answer"), "{error}");
        assert!(begun.elapsed() < Duration::from_secs(4));

        let dir = Dir::new();
        let error = dir.program("echo nonsense").status().unwrap_err();
        assert!(error.contains("status --json"), "{error}");
        let dir = Dir::new();
        let slow = dir.program("sleep 5");
        let error = slow.run(&["status"], Duration::from_millis(100));
        assert!(error.unwrap_err().contains("did not finish"));
    }

    #[test]
    fn the_health_check_is_beside_the_api() {
        for url in ["http://127.0.0.1:8790/v1", "http://127.0.0.1:8790/v1/"] {
            assert_eq!(health_url(url), "http://127.0.0.1:8790/health");
        }
    }
}
