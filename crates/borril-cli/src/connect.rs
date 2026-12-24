//! Setting up model providers: `borril connect`, the first-run prompt, `/connect`, and the
//! provider keys the CLI finds in its environment and refuses to use.

use crate::credentials::{Credentials, Loaded, Removal, StoreKind, check_base_url, check_key};
use crate::graphemes;
use crate::picker::{self, Item, Picker};
use crate::sanitize::clean_line;
use crate::shell_keys::ShellKeys;
use crate::soup;
use crate::theme::{THEME_ENV, Theme, config_ui, resolve_theme};
use borril_providers::{ModelCatalog, ModelProvider, ProviderApi, ProviderInfo, build_provider};
use borril_runtime::BorrilRuntime;
use borrild::{GivenCredentials, ProviderCredentials};
use std::io::{BufRead, IsTerminal, Write};
use std::sync::Arc;

/// Names, comma-separated, the provider key variables the CLI removed from its own
/// environment when it started; set by the CLI on itself, never a value.
pub const IGNORED_ENV: &str = "BORRIL_IGNORED_KEY_ENVS";

/// The catalog the CLI's runtime starts with: the built-in one, what `borril models update`
/// downloaded, `BORRIL_MODELS` files, the stored models of provider-soup and the user's config
/// file.
///
/// # Errors
///
/// Returns why the user's config file could not be read.
pub fn cli_catalog(var: impl Fn(&str) -> Option<String>) -> Result<ModelCatalog, String> {
    let (catalog, _) = ModelCatalog::from_env_with_update(
        borril_runtime::paths::models_update_path(&var).as_deref(),
    );
    if let Some(doc) = soup::stored(&var) {
        catalog.merge_document(&doc);
    }
    if let Some(path) = borril_runtime::paths::user_config_file(&var) {
        let file = borril_runtime::ConfigFile::load(&path).map_err(|e| e.to_string())?;
        file.apply_catalog(&catalog).map_err(|e| e.to_string())?;
    }
    Ok(catalog)
}

/// Every provider key variable the catalog names, with its provider.
pub fn key_vars(catalog: &ModelCatalog) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = catalog
        .providers()
        .into_iter()
        .flat_map(|info| {
            info.api_key_env
                .iter()
                .map(|var| (var.clone(), info.id.clone()))
                .collect::<Vec<_>>()
        })
        .collect();
    out.sort();
    out.dedup();
    out
}

/// Whether the runtime would register `info` from what the store holds.
pub fn provider_ready(info: &ProviderInfo, given: &GivenCredentials) -> bool {
    let builtin = ModelCatalog::builtin_shared().provider(&info.id).is_some();
    ProviderCredentials::Given(given.clone()).registers(info, builtin)
}

/// Whether `info` is a local server that takes a base URL instead of a key.
pub fn is_local(info: &ProviderInfo) -> bool {
    !borrild::credentials::requires_api_key(info)
}

/// Reads one line from stdin; on a terminal the typed characters are not echoed. The
/// prompt goes to stderr, and only on a terminal.
///
/// # Errors
///
/// Returns an error when stdin closes first, or `Interrupted` when the person pressed
/// Ctrl-C or Esc.
pub fn read_secret(prompt: &str) -> std::io::Result<String> {
    if !std::io::stdin().is_terminal() {
        return read_plain_line();
    }
    let mut err = std::io::stderr();
    crossterm::terminal::enable_raw_mode()?;
    let result = write!(err, "{prompt}")
        .and_then(|()| err.flush())
        .and_then(|()| read_masked());
    let _ = crossterm::terminal::disable_raw_mode();
    writeln!(err)?;
    result
}

fn read_masked() -> std::io::Result<String> {
    use crossterm::event::{Event, KeyEventKind, read};
    let mut text = String::new();
    loop {
        match read()? {
            Event::Key(key) if key.kind != KeyEventKind::Release => {
                if let Some(done) = masked_key(&mut text, key) {
                    return done.map(|()| text);
                }
            }
            Event::Paste(pasted) => text.push_str(pasted.trim_end_matches(['\r', '\n'])),
            _ => {}
        }
    }
}

fn masked_key(text: &mut String, key: crossterm::event::KeyEvent) -> Option<std::io::Result<()>> {
    use crossterm::event::{KeyCode, KeyModifiers};
    let chord = key
        .modifiers
        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER);
    match key.code {
        KeyCode::Enter => return Some(Ok(())),
        KeyCode::Esc => return Some(Err(std::io::ErrorKind::Interrupted.into())),
        KeyCode::Char('c' | 'd') if key.modifiers.contains(KeyModifiers::CONTROL) => {
            return Some(Err(std::io::ErrorKind::Interrupted.into()));
        }
        KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => text.clear(),
        KeyCode::Backspace => {
            text.pop();
        }
        KeyCode::Char(c) if !chord => text.push(c),
        _ => {}
    }
    None
}

fn read_plain_line() -> std::io::Result<String> {
    let mut line = String::new();
    if std::io::stdin().lock().read_line(&mut line)? == 0 {
        return Err(std::io::ErrorKind::UnexpectedEof.into());
    }
    Ok(line.trim_end_matches(['\r', '\n']).to_string())
}

/// Prints `prompt` to stderr and reads an echoed line from stdin. On a terminal the keys are
/// read raw, so Ctrl-C cancels the prompt instead of interrupting the process.
///
/// # Errors
///
/// Returns an error when stdin closes first, or `Interrupted` when the person pressed
/// Ctrl-C, Ctrl-D or Esc at a terminal.
pub fn read_line(prompt: &str) -> std::io::Result<String> {
    let mut err = std::io::stderr();
    write!(err, "{prompt}")?;
    err.flush()?;
    if !std::io::stdin().is_terminal() {
        return read_plain_line();
    }
    crossterm::terminal::enable_raw_mode()?;
    let result = read_echoed();
    let _ = crossterm::terminal::disable_raw_mode();
    writeln!(err)?;
    result
}

fn read_echoed() -> std::io::Result<String> {
    use crossterm::event::{Event, KeyEventKind, read};
    let mut err = std::io::stderr();
    let mut text = String::new();
    loop {
        let before = text.chars().count();
        let done = match read()? {
            Event::Key(key) if key.kind != KeyEventKind::Release => masked_key(&mut text, key),
            Event::Paste(pasted) => {
                text.push_str(pasted.trim_end_matches(['\r', '\n']));
                None
            }
            _ => None,
        };
        write!(err, "{}", echo_change(&text, before))?;
        err.flush()?;
        if let Some(done) = done {
            return done.map(|()| text);
        }
    }
}

fn echo_change(text: &str, before: usize) -> String {
    let after = text.chars().count();
    if after < before {
        "\u{8} \u{8}".repeat(before - after)
    } else {
        clean_line(&text.chars().skip(before).collect::<String>())
    }
}

/// A provider that now has credentials. Its `Debug` output never shows the key.
#[derive(Clone)]
pub struct Connected {
    /// The provider id.
    pub provider: String,
    pub(crate) key: Option<String>,
    /// Its base URL, for a local provider.
    pub base_url: Option<String>,
    /// The model of it the person chose, as `provider/model`.
    pub model: Option<String>,
}

impl std::fmt::Debug for Connected {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Connected")
            .field("provider", &self.provider)
            .field("key", &self.key.as_ref().map(|_| "***"))
            .field("base_url", &self.base_url)
            .field("model", &self.model)
            .finish()
    }
}

fn url_path(url: &str) -> &str {
    let address = url.split_once("://").map_or(url, |(_, address)| address);
    address
        .split_once('/')
        .map_or("", |(_, path)| path.trim_matches('/'))
}

fn missing_path(info: &ProviderInfo, url: &str) -> Option<String> {
    let usual = url_path(&info.base_url);
    (url_path(url).is_empty() && !usual.is_empty()).then(|| {
        format!(
            "the URL has no path, and the API of {} is usually under /{usual}. If requests fail \
             with HTTP 404, connect it again with {}/{usual}",
            clean_line(&info.id),
            shown_url(url.trim_end_matches('/'))
        )
    })
}

/// Stores a key or base URL for `info` and returns what was stored, with a line saying
/// which store took the key when it was not chosen explicitly, or that the base URL lacks the
/// path the provider's usual one has.
///
/// # Errors
///
/// Returns why the store could not be written.
pub fn store(
    creds: &Credentials,
    info: &ProviderInfo,
    key: Option<&str>,
    base_url: Option<&str>,
    kind: Option<StoreKind>,
) -> Result<(Connected, Option<String>), String> {
    let mut notice = None;
    let mut connected = Connected {
        provider: info.id.clone(),
        key: None,
        base_url: None,
        model: None,
    };
    if let Some(url) = base_url.map(str::trim).filter(|u| !u.is_empty()) {
        creds.save_base_url(&info.id, url)?;
        connected.base_url = Some(url.to_string());
        notice = missing_path(info, url);
    }
    if let Some(key) = key.map(str::trim).filter(|k| !k.is_empty()) {
        let (kind, chosen) = creds.choose(kind)?;
        creds.save_key(&info.id, key, kind)?;
        notice = chosen;
        connected.key = Some(key.to_string());
    }
    Ok((connected, notice))
}

fn label(info: &ProviderInfo) -> String {
    match &info.name {
        Some(name) if name != &info.id => {
            format!("{} ({})", clean_line(&info.id), clean_line(name))
        }
        _ => clean_line(&info.id),
    }
}

fn type_provider(providers: &[ProviderInfo]) -> Option<ProviderInfo> {
    eprintln!("Model providers:");
    for info in providers {
        eprintln!("  {}", label(info));
    }
    let default = clean_line(&providers.first()?.id);
    loop {
        let answer = read_line(&format!("Provider [{default}]: ")).ok()?;
        let answer = match answer.trim() {
            "" => default.as_str(),
            typed => typed,
        };
        match providers.iter().find(|p| clean_line(&p.id) == answer) {
            Some(info) => return Some(info.clone()),
            None => eprintln!("No provider {:?}; type its id.", clean_line(answer)),
        }
    }
}

pub(crate) fn ui_theme() -> Theme {
    let var = |name: &str| std::env::var(name).ok();
    let config = borril_runtime::paths::user_config_file(var)
        .and_then(|path| borril_runtime::ConfigFile::load(&path).ok())
        .and_then(|file| config_ui(&file).ok())
        .and_then(|ui| ui.theme);
    resolve_theme(None, var(THEME_ENV).as_deref(), config.as_deref()).unwrap_or_default()
}

/// Asks a yes or no question with the arrow keys, or as a typed `[y/N]` where those can't be
/// used. The cursor starts on `no`.
///
/// # Errors
///
/// Returns `Interrupted` when the person cancelled, or why the terminal could not be read.
pub fn ask(question: &str, yes: &str, no: &str) -> std::io::Result<bool> {
    if !picker::available() {
        let answer = read_line(&format!("{question} [y/N] "))?;
        return Ok(matches!(answer.trim().to_lowercase().as_str(), "y" | "yes"));
    }
    let items = [yes, no].map(|name| Item {
        name: name.into(),
        ..Item::default()
    });
    eprintln!("{question}");
    let picked = picker::pick(Picker::new("", items.into(), 1, false), ui_theme())?;
    picked
        .map(|index| index == 0)
        .ok_or_else(|| std::io::ErrorKind::Interrupted.into())
}

fn shown_url(url: &str) -> String {
    clean_line(&borril_kernel::mask_text(url))
}

fn soup_entry() -> ProviderInfo {
    ProviderInfo {
        id: soup::PROVIDER.into(),
        name: Some(soup::ENTRY.into()),
        api: ProviderApi::OpenAiChat,
        base_url: String::new(),
        base_url_env: Vec::new(),
        api_key_env: Vec::new(),
        headers: Default::default(),
        options: Default::default(),
        model_defaults: None,
        models: Default::default(),
    }
}

fn offered_providers(catalog: &ModelCatalog, suggested: Option<&str>) -> Vec<ProviderInfo> {
    let mut providers = catalog.providers();
    providers.retain(|info| info.id != soup::PROVIDER);
    providers.sort_by_key(|info| info.id.clone());
    providers.push(soup_entry());
    providers.sort_by_key(|info| Some(info.id.as_str()) != suggested);
    providers
}

fn provider_item(info: &ProviderInfo, given: &GivenCredentials) -> Item {
    if info.id == soup::PROVIDER {
        return Item {
            name: soup::ENTRY.into(),
            id: soup::ENTRY.into(),
            ..Item::default()
        };
    }
    let url = given.base_url(&info.id).map(shown_url);
    let done = match (given.key(&info.id).is_some(), &url) {
        (true, Some(url)) => format!("key stored · {url}"),
        (true, None) => "key stored".into(),
        (false, Some(url)) => url.clone(),
        (false, None) => String::new(),
    };
    let local = is_local(info);
    let group = match (provider_ready(info, given) && !done.is_empty(), local) {
        (true, _) => "Ready to use",
        (false, false) => "Needs an API key",
        (false, true) => "Local servers",
    };
    Item {
        group: group.into(),
        name: clean_line(info.name.as_deref().unwrap_or(&info.id)),
        id: clean_line(&info.id),
        detail: if local && url.is_none() {
            shown_url(&info.base_url)
        } else {
            String::new()
        },
        done,
    }
}

fn provider_rows(
    providers: Vec<ProviderInfo>,
    given: &GivenCredentials,
) -> Vec<(Item, ProviderInfo)> {
    const GROUPS: [&str; 4] = ["Ready to use", "Needs an API key", "Local servers", ""];
    let mut rows: Vec<(Item, ProviderInfo)> = providers
        .into_iter()
        .map(|info| (provider_item(&info, given), info))
        .collect();
    rows.sort_by_key(|(item, _)| {
        let group = GROUPS.iter().position(|group| *group == item.group);
        (group, item.name.to_lowercase())
    });
    rows
}

fn pick_provider(
    providers: Vec<ProviderInfo>,
    given: &GivenCredentials,
    suggested: Option<&str>,
) -> Result<Option<ProviderInfo>, String> {
    let mut rows = provider_rows(providers, given);
    let start = rows
        .iter()
        .position(|(_, info)| Some(info.id.as_str()) == suggested)
        .unwrap_or(0);
    let items = rows.iter().map(|(item, _)| item.clone()).collect();
    let picker = Picker::new("Choose a model provider", items, start, true);
    let picked = picker::pick(picker, ui_theme()).map_err(|e| e.to_string())?;
    Ok(picked.map(|index| rows.swap_remove(index).1))
}

/// What [`setup_interactive`] does when the person picks a provider that can be used already.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WhenReady {
    /// Returns it with what is stored, asking nothing more.
    Use,
    /// Asks for a key or base URL that replaces the stored one.
    Replace,
}

/// Asks, on the terminal, which provider to set up and for its key or base URL, then stores
/// it. The last choice leads to the providers of provider-soup, see [`soup::setup`]. The
/// cursor starts on `suggested`. Returns `None` when the person cancels.
///
/// # Errors
///
/// Returns why the store could not be read or written.
pub fn setup_interactive(
    catalog: &ModelCatalog,
    creds: &Credentials,
    suggested: Option<&str>,
    when_ready: WhenReady,
    access: &soup::Access,
) -> Result<Option<Connected>, String> {
    let loaded = creds.load()?;
    let providers = offered_providers(catalog, suggested);
    let mut err = std::io::stderr();
    let picked = if picker::available() {
        pick_provider(providers, &loaded.given, suggested)?
    } else {
        type_provider(&providers)
    };
    let Some(info) = picked else {
        return Ok(None);
    };
    if info.id == soup::PROVIDER {
        return soup::setup(catalog, creds, when_ready, access);
    }
    if when_ready == WhenReady::Use && provider_ready(&info, &loaded.given) {
        return Ok(Some(Connected {
            provider: info.id,
            key: None,
            base_url: None,
            model: None,
        }));
    }
    let replaces = if loaded.given.key(&info.id).is_some() {
        "replaces the stored one; "
    } else {
        ""
    };
    let (key, base_url) = if is_local(&info) {
        loop {
            let url = match read_line(&format!(
                "Base URL of {} [{}]: ",
                clean_line(&info.id),
                shown_url(&info.base_url)
            )) {
                Ok(url) if url.trim().is_empty() => info.base_url.clone(),
                Ok(url) => url,
                Err(_) => return Ok(None),
            };
            match check_base_url(&url) {
                Ok(()) => break (None, Some(url)),
                Err(e) => {
                    let _ = writeln!(err, "{}", clean_line(&e));
                }
            }
        }
    } else {
        loop {
            let key = match read_secret(&format!(
                "API key for {} ({replaces}not shown; Esc cancels): ",
                clean_line(&info.id)
            )) {
                Ok(key) if !key.trim().is_empty() => key,
                _ => return Ok(None),
            };
            match check_key(&key) {
                Ok(()) => break (Some(key), None),
                Err(e) => {
                    let _ = writeln!(err, "{}", clean_line(&e));
                }
            }
        }
    };
    let (connected, notice) = store(creds, &info, key.as_deref(), base_url.as_deref(), None)?;
    let _ = writeln!(
        err,
        "{}: {}",
        clean_line(&info.id),
        clean_line(&notice.unwrap_or_else(|| "stored".into()))
    );
    Ok(Some(connected))
}

/// Registers the provider `connected` set up on a running runtime and records its key as a
/// secret, so tools mask it and a call that would send it asks a person first. Only
/// provider-soup gets `keys`.
///
/// # Errors
///
/// Returns why the provider could not be built.
pub async fn apply(
    runtime: &BorrilRuntime,
    connected: &Connected,
    keys: &ShellKeys,
) -> Result<(), String> {
    if connected.provider == soup::PROVIDER {
        return soup::register(runtime, keys).await;
    }
    let catalog = runtime.catalog();
    let mut info = catalog
        .provider(&connected.provider)
        .ok_or_else(|| format!("no provider {:?} in the catalog", connected.provider))?;
    let mut given = GivenCredentials::new();
    if let Some(key) = &connected.key {
        given.set_key(&info.id, key);
        runtime.add_host_secret(&format!("the {} API key", info.id), key.clone());
    }
    if let Some(url) = &connected.base_url {
        given.set_base_url(&info.id, url);
        info.base_url = url.clone();
        info.base_url_env.clear();
    }
    let source = ProviderCredentials::Given(given);
    let provider: Arc<dyn ModelProvider> =
        build_provider(&info, catalog, |var| source.lookup(&info, var))
            .map_err(|e| e.to_string())?;
    runtime.register_provider(provider).await;
    Ok(())
}

/// `text` as one word of a shell command, quoted when the shell would read it as more.
pub fn shell_word(text: &str) -> String {
    let plain = |c: char| c.is_ascii_alphanumeric() || "/._-:@%+,".contains(c);
    if !text.is_empty() && !text.starts_with('-') && text.chars().all(plain) {
        return text.to_string();
    }
    format!("'{}'", text.replace('\'', r"'\''"))
}

/// What connecting provider-soup needs to know, with the profile the user's config file and
/// environment choose.
///
/// # Errors
///
/// Returns why the config file could not be read or that it names no profile.
pub fn access(
    keys: &ShellKeys,
    var: impl Fn(&str) -> Option<String>,
) -> Result<soup::Access, String> {
    let file = borril_runtime::paths::user_config_file(&var)
        .map(|path| borril_runtime::ConfigFile::load(&path))
        .transpose()
        .map_err(|e| e.to_string())?;
    let (profile, _) = borril_runtime::config_file::resolve_profile(None, file.as_ref())
        .map_err(|e| e.to_string())?;
    Ok(soup::Access {
        keys: keys.clone(),
        production: profile == borril_runtime::Profile::Production,
    })
}

/// Records every stored key as a secret of `runtime`.
pub fn guard_keys(runtime: &BorrilRuntime, given: &GivenCredentials) {
    for (provider, key) in given.keys() {
        runtime.add_host_secret(&format!("the {provider} API key"), key.to_string());
    }
}

/// A model of `provider` to switch to: the coding agent's default when it is that
/// provider's, else the provider's first model in the catalog that is not deprecated, else
/// its first model.
pub fn model_for(catalog: &ModelCatalog, provider: &str) -> Option<String> {
    if borril_agent::DEFAULT_MODEL.split_once('/').map(|(p, _)| p) == Some(provider) {
        return Some(borril_agent::DEFAULT_MODEL.to_string());
    }
    let info = catalog.provider(provider)?;
    info.models
        .iter()
        .find(|(_, model)| !model.deprecated)
        .or_else(|| info.models.iter().next())
        .map(|(m, _)| format!("{provider}/{m}"))
}

/// Reads the stored credentials a runtime uses.
///
/// # Errors
///
/// Returns why the credential store could not be read.
pub fn load_for_runtime() -> Result<Loaded, String> {
    Credentials::from_env(|n| std::env::var(n).ok())?.load()
}

/// The line that tells someone a provider key in the environment is ignored.
pub fn ignored_hint(var: &str, provider: &str) -> String {
    format!(
        "borril: ignoring {var}: borril reads provider keys only from its credential store. \
         Run `borril connect {provider}` to store it, then unset {var}: any program you run \
         can read it from your shell's environment"
    )
}

/// Validates the config file's `[ui]` table before a command that uses it has side effects.
///
/// # Errors
///
/// Returns why the config file could not be read or its `[ui]` table is invalid.
pub fn check_ui_config(var: impl Fn(&str) -> Option<String>) -> Result<(), String> {
    let Some(path) = borril_runtime::paths::user_config_file(var) else {
        return Ok(());
    };
    let file = borril_runtime::ConfigFile::load(&path).map_err(|e| e.to_string())?;
    crate::theme::config_ui(&file).map(|_| ())
}

fn classify_secret_input(result: std::io::Result<String>) -> Result<Option<String>, (String, u8)> {
    match result {
        Ok(key) => Ok(Some(key)),
        Err(e) if e.kind() == std::io::ErrorKind::Interrupted => Ok(None),
        Err(e) => Err((clean_line(&format!("no key read from stdin: {e}")), 2)),
    }
}

/// Runs `borril connect` and returns the line to print, or `None` when the person cancels the
/// key prompt with Esc or Ctrl-C.
///
/// # Errors
///
/// Returns the message to print and the exit status.
pub fn command(
    args: &crate::cli::ConnectArgs,
    keys: &ShellKeys,
) -> Result<Option<String>, (String, u8)> {
    let usage = |e: String| (clean_line(&e), 2);
    let failed = |e: String| (clean_line(&e), 1);
    let creds = Credentials::from_env(|n| std::env::var(n).ok()).map_err(usage)?;
    check_ui_config(|n| std::env::var(n).ok()).map_err(usage)?;
    let catalog = cli_catalog(|n| std::env::var(n).ok()).map_err(usage)?;
    if args.list {
        let loaded = creds.load().map_err(failed)?;
        return Ok(Some(list(&catalog, &creds, &loaded)));
    }
    if let Some(provider) = &args.remove {
        let shown = clean_line(provider);
        if provider == soup::PROVIDER {
            let stored = creds.remove(provider).map_err(failed)? != Removal::Nothing;
            let listed = soup::forget(|n| std::env::var(n).ok()).map_err(failed)?;
            return Ok(Some(if stored || listed {
                format!(
                    "removed {0} from Borril; it still has its providers' keys, and \
                     `{0} disconnect PROVIDER` forgets one",
                    soup::PROGRAM
                )
            } else {
                format!("nothing was stored for {shown}")
            }));
        }
        return match creds.remove(provider).map_err(failed)? {
            Removal::Removed => Ok(Some(format!("removed the credentials of {shown}"))),
            Removal::Nothing => Ok(Some(format!("nothing was stored for {shown}"))),
            Removal::KeychainLeft(e) => Err((
                format!(
                    "removed {shown}'s settings from the credential file, but its key was left \
                     behind in the OS keychain ({}); run `borril connect --remove {shown}` again \
                     once the keychain is unlocked, or delete the \"{shown}\" entry of service \
                     \"{}\" by hand",
                    clean_line(&e),
                    crate::credentials::SERVICE
                ),
                1,
            )),
        };
    }
    let terminal = std::io::stdin().is_terminal() && std::io::stderr().is_terminal();
    let access = access(keys, |n| std::env::var(n).ok()).map_err(usage)?;
    let connected = match args.provider.as_deref() {
        Some(soup::PROVIDER) if args.base_url.is_some() || args.store.is_some() => {
            return Err(usage(format!(
                "{} runs on this machine and keeps its own keys, so it takes no --base-url or \
                 --store",
                soup::PROGRAM
            )));
        }
        Some(soup::PROVIDER) if !terminal => {
            return Err(usage(format!(
                "`borril connect {}` asks which provider and model to use, so it needs a terminal",
                soup::PROVIDER
            )));
        }
        Some(soup::PROVIDER) => {
            Some(soup::setup(&catalog, &creds, WhenReady::Replace, &access).map_err(failed)?)
        }
        Some(_) => None,
        None if terminal && args.base_url.is_none() && args.store.is_none() => {
            let connected = setup_interactive(&catalog, &creds, None, WhenReady::Replace, &access);
            Some(connected.map_err(failed)?)
        }
        None => {
            return Err(usage(
                "name a provider, such as `borril connect openai`; `borril connect --list` \
                 shows them"
                    .into(),
            ));
        }
    };
    if let Some(connected) = connected {
        return Ok(connected.filter(|c| c.provider == soup::PROVIDER).map(|c| {
            let model = c
                .model
                .as_deref()
                .map(|model| shell_word(&clean_line(model)));
            let model = model.unwrap_or_else(|| format!("{}/PROVIDER/MODEL", soup::PROVIDER));
            format!("connected; use it with: borril agent --model {model}")
        }));
    }
    let provider = args.provider.as_deref().unwrap_or_default();
    let shown = clean_line(provider);
    let info = catalog.provider(provider).ok_or_else(|| {
        usage(format!(
            "unknown provider {shown:?}; `borril connect --list` shows them"
        ))
    })?;
    let kind = args
        .store
        .as_deref()
        .map(StoreKind::parse)
        .transpose()
        .map_err(usage)?;
    if let Some(url) = &args.base_url {
        let url = url.trim();
        if url.is_empty() {
            return Err(usage("--base-url needs a non-empty URL".into()));
        }
        takes_base_url(&info).map_err(usage)?;
        check_base_url(url).map_err(usage)?;
        let (_, notice) = store(&creds, &info, None, Some(url), kind).map_err(failed)?;
        let stored = format!(
            "stored the base URL of {} in {}",
            clean_line(&info.id),
            creds.path().display()
        );
        return Ok(Some(with_notice(stored, notice)));
    }
    if is_local(&info) {
        let url = match read_line(&format!(
            "Base URL of {} [{}]: ",
            clean_line(&info.id),
            shown_url(&info.base_url)
        )) {
            Ok(url) if !url.trim().is_empty() => url.trim().to_string(),
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => return Ok(None),
            _ => info.base_url.clone(),
        };
        if url.trim().is_empty() {
            return Err(usage(format!(
                "{} needs no key but has no default base URL; pass --base-url URL",
                clean_line(&info.id)
            )));
        }
        check_base_url(&url).map_err(usage)?;
        let (_, notice) = store(&creds, &info, None, Some(&url), kind).map_err(failed)?;
        let stored = format!(
            "{} needs no key; stored its base URL {} in {}",
            clean_line(&info.id),
            shown_url(&url),
            creds.path().display()
        );
        return Ok(Some(with_notice(stored, notice)));
    }
    let key = classify_secret_input(read_secret(&format!(
        "API key for {} (not shown; Esc cancels): ",
        clean_line(&info.id)
    )))?;
    let Some(key) = key else {
        return Ok(None);
    };
    if key.trim().is_empty() {
        return Err(usage("no key read from stdin".into()));
    }
    check_key(&key).map_err(usage)?;
    let (_, notice) = store(&creds, &info, Some(&key), None, kind).map_err(failed)?;
    Ok(Some(match notice {
        Some(notice) => format!("{}: {}", clean_line(&info.id), clean_line(&notice)),
        None => format!("stored the {} key", clean_line(&info.id)),
    }))
}

fn with_notice(stored: String, notice: Option<String>) -> String {
    match notice {
        Some(notice) => format!("{stored}; {notice}"),
        None => stored,
    }
}

fn takes_base_url(info: &ProviderInfo) -> Result<(), String> {
    if is_local(info) {
        Ok(())
    } else {
        Err(format!(
            "{} needs an API key and takes no base URL; --base-url is only for local providers \
             that need no key",
            clean_line(&info.id)
        ))
    }
}

/// Describes the store in use, for `--list` and `doctor`.
pub fn store_in_use(creds: &Credentials, loaded: &Loaded) -> String {
    let in_keychain = loaded
        .stored
        .iter()
        .any(|s| s.key_in == Some(StoreKind::Keychain));
    let in_file = loaded
        .stored
        .iter()
        .any(|s| s.key_in == Some(StoreKind::File));
    match (in_keychain, in_file) {
        (true, true) => "mixed (keychain and file)".into(),
        (true, false) => "keychain".into(),
        (false, true) => "file".into(),
        (false, false) => match creds.choose(None) {
            Ok((kind, _)) => kind.as_str().into(),
            Err(e) => format!("unavailable: {}", clean_line(&e)),
        },
    }
}

fn list(catalog: &ModelCatalog, creds: &Credentials, loaded: &Loaded) -> String {
    let mut lines = vec![
        format!("store: {}", store_in_use(creds, loaded)),
        format!("credential file: {}", creds.path().display()),
    ];
    let mut rows = Vec::new();
    let mut missing_key = false;
    for info in catalog.providers() {
        let id = clean_line(&info.id);
        if info.id == soup::PROVIDER {
            let state = if loaded.soup {
                "connected"
            } else {
                "not connected"
            };
            rows.push((id, state.into()));
            continue;
        }
        let stored = loaded.stored.iter().find(|s| s.provider == info.id);
        let state = match stored.map(|s| (s.key_in, &s.base_url)) {
            Some((Some(kind), Some(url))) => {
                format!("key in {}, base URL {}", kind.as_str(), shown_url(url))
            }
            Some((Some(kind), None)) => format!("key in {}", kind.as_str()),
            Some((None, Some(url))) => {
                if !is_local(&info) {
                    missing_key = true;
                }
                format!("base URL {}", shown_url(url))
            }
            _ if is_local(&info) => "local, no base URL stored".into(),
            _ => {
                missing_key = true;
                "no key".into()
            }
        };
        rows.push((id, state));
    }
    let width = rows
        .iter()
        .map(|(id, _)| graphemes::width(id))
        .max()
        .unwrap_or(0)
        .max(14);
    for (id, state) in rows {
        let pad = width.saturating_sub(graphemes::width(&id));
        lines.push(format!("  {id}{} {state}", " ".repeat(pad)));
    }
    if missing_key {
        lines.push("add a key with: borril connect PROVIDER".into());
    }
    lines.join("\n")
}

/// Launches a runtime with the providers in Borril's credential store, never the
/// environment's keys, and records each stored key as a secret of the runtime. Once it runs,
/// `report` gets a line for each stored key that could not be used.
///
/// # Errors
///
/// Returns why the store could not be read or the runtime could not start.
pub async fn launch_with_store(
    opts: borrild::launch::DaemonOptions,
    keys: &ShellKeys,
    report: impl Fn(String),
) -> Result<borrild::launch::Launched, Box<dyn std::error::Error>> {
    let loaded = tokio::task::spawn_blocking(load_for_runtime).await??;
    let launched = launch_with_loaded(opts, &loaded, keys).await?;
    for problem in &loaded.problems {
        report(format!("borril: {problem}"));
    }
    Ok(launched)
}

/// Launches a runtime for read-only observation, never reading the credential store or
/// environment, registering no providers and starting no maintenance, recovery or sweeps.
///
/// # Errors
///
/// Returns why the runtime could not start.
pub async fn launch_read_only(
    mut opts: borrild::launch::DaemonOptions,
) -> Result<borrild::launch::Launched, Box<dyn std::error::Error>> {
    opts.config.credentials = ProviderCredentials::Given(GivenCredentials::new());
    opts.builtin_plugins
        .coding_sealed_paths
        .extend(sealed_paths(|n| std::env::var(n).ok()));
    opts.builtin_plugins
        .coding_sealed_keychain_services
        .push(crate::credentials::SERVICE.to_string());
    borrild::launch::launch_read_only(opts).await
}

/// What no tool of an agent may reach: the files that hold provider keys, Borril's own and
/// the one of provider-soup, and the folder of provider-soup's socket.
pub fn sealed_paths(var: impl Fn(&str) -> Option<String>) -> Vec<std::path::PathBuf> {
    let paths = [
        crate::credentials::file_path(&var),
        soup::keys_path(&var),
        soup::socket_dir(&var),
    ];
    paths.into_iter().flatten().collect()
}

/// Launches the daemon with credentials the caller already loaded, sealed and masked the
/// same way as [`launch_with_store`], so the keychain is asked only once. Unless `opts` names
/// a Python worker, `python` calls run in worker processes of the running binary, which must
/// be `borril`.
///
/// # Errors
///
/// Returns why the daemon could not start: a [`borrild::DatabaseHeld`] when another process
/// holds the database.
pub async fn launch_with_loaded(
    mut opts: borrild::launch::DaemonOptions,
    loaded: &Loaded,
    keys: &ShellKeys,
) -> Result<borrild::launch::Launched, Box<dyn std::error::Error>> {
    opts.config.credentials = ProviderCredentials::Given(loaded.given.clone());
    if opts.builtin_plugins.python_worker.is_none() {
        opts.builtin_plugins.python_worker = borrild::python_worker_for_this_binary();
    }
    opts.builtin_plugins
        .coding_sealed_paths
        .extend(sealed_paths(|n| std::env::var(n).ok()));
    opts.builtin_plugins
        .coding_sealed_keychain_services
        .push(crate::credentials::SERVICE.to_string());
    let mut launched = borrild::launch::launch(opts)
        .await
        .map_err(newer_database_hint)?;
    guard_keys(&launched.runtime, &loaded.given);
    let layer = soup::layer(loaded, |n| std::env::var(n).ok());
    if soup::install(&launched.runtime, layer.as_ref(), keys).await {
        launched.env_providers.push(soup::PROVIDER.into());
    }
    Ok(launched)
}

/// Adds the command that fixes a database written by a newer Borril to that launch error, and
/// returns any other as it is.
fn newer_database_hint(error: Box<dyn std::error::Error>) -> Box<dyn std::error::Error> {
    let message = error.to_string();
    if !message.contains("newer than this build") {
        return error;
    }
    format!(
        "{message}; this borril is {}, so upgrade it with `borril upgrade`, or in a project that installed the borril Python package run its own with `uv run borril`",
        env!("CARGO_PKG_VERSION")
    )
    .into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    #[test]
    fn switching_to_a_provider_picks_a_model_that_is_not_deprecated() {
        let catalog = ModelCatalog::with_builtin_defaults();
        for info in catalog.providers() {
            if !info.models.values().any(|m| !m.deprecated) {
                continue;
            }
            let picked = model_for(&catalog, &info.id).unwrap();
            let name = picked.split_once('/').unwrap().1;
            assert!(!info.models[name].deprecated, "{picked}");
        }
    }

    #[test]
    fn a_printed_model_name_is_one_word_for_the_shell() {
        for plain in ["soup/router/vendor/large-1.5:free", "a_b@c%d+e,f"] {
            assert_eq!(shell_word(plain), plain);
        }
        for name in [
            "",
            "-x",
            "Big Model",
            "a;touch /tmp/x",
            "$(id)`id`",
            "it's",
            "a'$(id)'b",
            "~root",
            "a\\b\"c",
        ] {
            let command = format!("printf %s {}", shell_word(name));
            let out = std::process::Command::new("sh")
                .args(["-c", &command])
                .output()
                .unwrap();
            assert_eq!(String::from_utf8(out.stdout).unwrap(), name);
        }
    }

    #[test]
    fn provider_soup_is_offered_once_and_last_unless_it_is_suggested() {
        let catalog = ModelCatalog::with_builtin_defaults();
        catalog.upsert_provider(soup::PROVIDER, borril_providers::ProviderPatch::default());
        let given = GivenCredentials::new();
        for (suggested, first) in [
            (None, catalog.providers()[0].id.clone()),
            (Some("openai"), "openai".into()),
            (Some(soup::PROVIDER), soup::PROVIDER.into()),
        ] {
            let offered = offered_providers(&catalog, suggested);
            assert_eq!(offered[0].id, first);
            let rows = provider_rows(offered, &given);
            assert_eq!(rows.len(), catalog.providers().len());
            let (item, info) = rows.last().unwrap();
            assert_eq!(item.name, "Connect more providers via provider-soup");
            assert_eq!(info.id, soup::PROVIDER);
            assert!(
                rows[..rows.len() - 1]
                    .iter()
                    .all(|(_, p)| p.id != soup::PROVIDER)
            );
        }
    }

    #[test]
    fn escaping_the_key_prompt_cancels_connect_cleanly() {
        let interrupted = std::io::Error::from(std::io::ErrorKind::Interrupted);
        assert!(classify_secret_input(Err(interrupted)).unwrap().is_none());
        let failed = classify_secret_input(Err(std::io::Error::new(
            std::io::ErrorKind::UnexpectedEof,
            "eof",
        )))
        .unwrap_err();
        assert_eq!(failed.1, 2);
        assert!(failed.0.contains("no key read from stdin"), "{}", failed.0);
        assert_eq!(
            classify_secret_input(Ok("sk-test".into())).unwrap(),
            Some("sk-test".into())
        );
    }

    #[test]
    fn the_echoed_prompt_shows_typing_and_erases_what_is_removed() {
        assert_eq!(echo_change("ab", 1), "b");
        assert_eq!(echo_change("a", 2), "\u{8} \u{8}");
        assert_eq!(echo_change("", 3), "\u{8} \u{8}".repeat(3));
        assert_eq!(echo_change("x\u{1b}[2J", 1), clean_line("\u{1b}[2J"));
    }

    #[test]
    fn the_masked_input_ignores_chords_other_than_its_own() {
        let mut text = String::new();
        let key = |code, mods| KeyEvent::new(code, mods);
        assert!(masked_key(&mut text, key(KeyCode::Char('s'), KeyModifiers::NONE)).is_none());
        assert!(masked_key(&mut text, key(KeyCode::Char('K'), KeyModifiers::SHIFT)).is_none());
        for chord in [KeyModifiers::CONTROL, KeyModifiers::ALT] {
            assert!(masked_key(&mut text, key(KeyCode::Char('v'), chord)).is_none());
        }
        assert_eq!(text, "sK");
        masked_key(&mut text, key(KeyCode::Char('u'), KeyModifiers::CONTROL));
        assert_eq!(text, "");
        assert!(matches!(
            masked_key(&mut text, key(KeyCode::Char('c'), KeyModifiers::CONTROL)),
            Some(Err(_))
        ));
        assert!(matches!(
            masked_key(&mut text, key(KeyCode::Enter, KeyModifiers::NONE)),
            Some(Ok(()))
        ));
    }

    fn vars(pairs: &[(&str, String)]) -> impl Fn(&str) -> Option<String> + use<> {
        let pairs: Vec<(String, String)> = pairs
            .iter()
            .map(|(key, value)| ((*key).to_string(), value.clone()))
            .collect();
        move |name| {
            pairs
                .iter()
                .find(|(key, _)| key == name)
                .map(|(_, value)| value.clone())
        }
    }

    #[test]
    fn explicit_config_must_exist_while_absent_default_is_ok() {
        let dir =
            std::env::temp_dir().join(format!("borril-connect-config-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let valid = dir.join("valid.toml");
        std::fs::write(&valid, "[ui]\ntheme = \"ansi\"\n").unwrap();
        let missing = dir.join("missing.toml");
        let valid_text = valid.to_string_lossy().into_owned();
        let missing_text = missing.to_string_lossy().into_owned();
        let dir_text = dir.to_string_lossy().into_owned();
        assert!(check_ui_config(vars(&[])).is_ok());
        assert!(check_ui_config(vars(&[("HOME", "/nonexistent".into())])).is_ok());
        let valid_vars = || vars(&[("BORRIL_CONFIG", valid_text.clone())]);
        let missing_vars = || vars(&[("BORRIL_CONFIG", missing_text.clone())]);
        let dir_vars = || vars(&[("BORRIL_CONFIG", dir_text.clone())]);
        assert!(check_ui_config(valid_vars()).is_ok());
        let missing_err = check_ui_config(missing_vars()).unwrap_err();
        assert!(missing_err.contains("config file"), "{missing_err}");
        let dir_err = check_ui_config(dir_vars()).unwrap_err();
        assert!(dir_err.contains("config file"), "{dir_err}");
        assert!(cli_catalog(missing_vars()).is_err());
        assert!(cli_catalog(dir_vars()).is_err());
        assert!(cli_catalog(valid_vars()).is_ok());
        assert!(cli_catalog(vars(&[])).is_ok());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_store_in_use_says_mixed_when_keys_live_in_both() {
        let creds = Credentials::with_keychain(
            std::env::temp_dir().join("borril-unused-credentials.toml"),
            None,
            None,
            std::sync::Arc::new(crate::credentials::MemoryKeychain::default()),
        );
        let entry = |provider: &str, kind| crate::credentials::Stored {
            provider: provider.into(),
            key_in: Some(kind),
            base_url: None,
        };
        let mut loaded = Loaded::default();
        loaded.stored.push(entry("anthropic", StoreKind::Keychain));
        assert_eq!(store_in_use(&creds, &loaded), "keychain");
        loaded.stored.push(entry("openai", StoreKind::File));
        assert!(store_in_use(&creds, &loaded).starts_with("mixed"));
    }

    #[test]
    fn the_list_keeps_columns_and_hints_missing_keys() {
        let creds = Credentials::with_keychain(
            std::env::temp_dir().join("borril-unused-credentials.toml"),
            None,
            None,
            std::sync::Arc::new(crate::credentials::MemoryKeychain::default()),
        );
        let mut loaded = Loaded::default();
        loaded.stored.push(crate::credentials::Stored {
            provider: "anthropic".into(),
            key_in: Some(StoreKind::File),
            base_url: None,
        });
        let listed = list(&ModelCatalog::builtin_shared(), &creds, &loaded);
        assert!(listed.contains("anthropic      key in file"), "{listed}");
        assert!(listed.contains("openai         no key"), "{listed}");
        assert!(
            listed.contains("add a key with: borril connect PROVIDER"),
            "{listed}"
        );
        loaded.stored.push(crate::credentials::Stored {
            provider: "gemini".into(),
            key_in: None,
            base_url: Some("https://example.test/v1".into()),
        });
        loaded.stored.push(crate::credentials::Stored {
            provider: "openai".into(),
            key_in: Some(StoreKind::File),
            base_url: Some("http://gateway.test/v1".into()),
        });
        let listed = list(&ModelCatalog::builtin_shared(), &creds, &loaded);
        assert!(
            listed.contains("gemini") && listed.contains("base URL https://example.test/v1"),
            "{listed}"
        );
        assert!(
            listed.contains("openai         key in file, base URL http://gateway.test/v1"),
            "{listed}"
        );
        assert!(
            listed.contains("add a key with: borril connect PROVIDER"),
            "{listed}"
        );
    }

    #[test]
    fn the_password_in_a_base_url_is_never_shown() {
        let creds = Credentials::with_keychain(
            std::env::temp_dir().join("borril-unused-credentials.toml"),
            None,
            None,
            std::sync::Arc::new(crate::credentials::MemoryKeychain::default()),
        );
        let url = "http://ada:hunter22@gateway.test/v1";
        let mut loaded = Loaded::default();
        for (provider, key_in) in [("ollama", None), ("openai", Some(StoreKind::File))] {
            loaded.stored.push(crate::credentials::Stored {
                provider: provider.into(),
                key_in,
                base_url: Some(url.into()),
            });
        }
        let catalog = ModelCatalog::builtin_shared();
        let listed = list(&catalog, &creds, &loaded);
        assert!(!listed.contains("hunter22"), "{listed}");
        assert_eq!(listed.matches("http://ada:***@gateway.test/v1").count(), 2);

        let ollama = catalog.provider("ollama").unwrap();
        let mut given = GivenCredentials::new();
        given.set_base_url("ollama", url);
        let item = provider_item(&ollama, &given);
        assert_eq!(item.done, "http://ada:***@gateway.test/v1");
    }

    #[test]
    fn a_launch_error_keeps_its_type_unless_it_gets_a_hint() {
        let held = newer_database_hint(Box::new(borrild::DatabaseHeld {
            path: "chat.db".into(),
            source: std::io::ErrorKind::AddrInUse.into(),
        }));
        assert!(held.downcast_ref::<borrild::DatabaseHeld>().is_some());
        let newer = newer_database_hint("schema 99 is newer than this build".into());
        assert!(newer.to_string().contains("borril upgrade"), "{newer}");
    }

    #[test]
    fn only_local_providers_take_a_base_url() {
        let catalog = ModelCatalog::builtin_shared();
        let anthropic = catalog.provider("anthropic").unwrap();
        let err = takes_base_url(&anthropic).unwrap_err();
        assert!(err.contains("anthropic needs an API key"), "{err}");
        let ollama = catalog.provider("ollama").unwrap();
        assert!(takes_base_url(&ollama).is_ok());
    }

    #[test]
    fn keyless_providers_are_local_with_or_without_a_base_url_variable() {
        let catalog = ModelCatalog::with_builtin_defaults();
        catalog
            .merge_json_str(
                r#"{
                    "providers": {
                        "local-responses": {
                            "api": "openai_responses",
                            "base_url": "http://127.0.0.1:18080/v1",
                            "api_key_env": []
                        },
                        "local-chat": {
                            "api": "openai_chat",
                            "base_url": "http://127.0.0.1:18081/v1",
                            "api_key_env": []
                        }
                    }
                }"#,
            )
            .unwrap();
        for id in ["local-responses", "local-chat", "ollama"] {
            assert!(is_local(&catalog.provider(id).unwrap()), "{id}");
        }
        for id in ["openai", "anthropic"] {
            assert!(!is_local(&catalog.provider(id).unwrap()), "{id}");
        }
        let creds = Credentials::with_keychain(
            std::env::temp_dir().join("borril-unused-credentials.toml"),
            None,
            None,
            std::sync::Arc::new(crate::credentials::MemoryKeychain::default()),
        );
        let listed = list(&catalog, &creds, &Loaded::default());
        assert!(
            listed
                .lines()
                .any(|line| line.contains("local-chat") && line.contains("local, no base URL")),
            "{listed}"
        );
    }
}
