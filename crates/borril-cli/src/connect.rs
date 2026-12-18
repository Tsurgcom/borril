//! Setting up model providers: `borril connect`, the first-run prompt, `/connect`, and the
//! provider keys the CLI finds in its environment and refuses to use.

use crate::credentials::{Credentials, Loaded, Removal, StoreKind};
use borril_providers::{ModelCatalog, ModelProvider, ProviderInfo, build_provider};
use borril_runtime::BorrilRuntime;
use borrild::{GivenCredentials, ProviderCredentials};
use std::io::{BufRead, IsTerminal, Write};
use std::sync::Arc;

/// Names, comma-separated, the provider key variables the CLI removed from its own
/// environment when it started; set by the CLI on itself, never a value.
pub const IGNORED_ENV: &str = "BORRIL_IGNORED_KEY_ENVS";

/// The catalog the CLI's runtime starts with: the built-in one, `BORRIL_MODELS` files and
/// the user's config file. A file that cannot be read is skipped here; the runtime reports
/// it when it starts.
pub fn cli_catalog(var: impl Fn(&str) -> Option<String>) -> ModelCatalog {
    let (catalog, _) = ModelCatalog::from_env();
    if let Some(path) = borril_runtime::paths::user_config_file(var)
        && path.is_file()
        && let Ok(file) = borril_runtime::ConfigFile::load(&path)
    {
        let _ = file.apply_catalog(&catalog);
    }
    catalog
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
    !borrild::credentials::requires_api_key(info) && !info.base_url_env.is_empty()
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
    write!(err, "{prompt}")?;
    err.flush()?;
    crossterm::terminal::enable_raw_mode()?;
    let result = read_masked();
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

/// Prints `prompt` to stderr and reads an echoed line from stdin.
///
/// # Errors
///
/// Returns an error when stdin closes first.
pub fn read_line(prompt: &str) -> std::io::Result<String> {
    let mut err = std::io::stderr();
    write!(err, "{prompt}")?;
    err.flush()?;
    read_plain_line()
}

/// A provider that now has credentials. Its `Debug` output never shows the key.
#[derive(Clone)]
pub struct Connected {
    /// The provider id.
    pub provider: String,
    key: Option<String>,
    /// Its base URL, for a local provider.
    pub base_url: Option<String>,
}

impl std::fmt::Debug for Connected {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Connected")
            .field("provider", &self.provider)
            .field("key", &self.key.as_ref().map(|_| "***"))
            .field("base_url", &self.base_url)
            .finish()
    }
}

/// Stores a key or base URL for `info` and returns what was stored, with a line saying
/// which store took the key when it was not chosen explicitly.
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
    };
    if let Some(url) = base_url.map(str::trim).filter(|u| !u.is_empty()) {
        creds.save_base_url(&info.id, url)?;
        connected.base_url = Some(url.to_string());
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
        Some(name) if name != &info.id => format!("{} ({name})", info.id),
        _ => info.id.clone(),
    }
}

/// Asks, on the terminal, which provider to set up and for its key or base URL, then stores
/// it. `suggested` is offered first. Returns `None` when the person cancels.
///
/// # Errors
///
/// Returns why the store could not be read or written.
pub fn setup_interactive(
    catalog: &ModelCatalog,
    creds: &Credentials,
    suggested: Option<&str>,
) -> Result<Option<Connected>, String> {
    let loaded = creds.load()?;
    let mut providers = catalog.providers();
    providers.sort_by_key(|info| (Some(info.id.as_str()) != suggested, info.id.clone()));
    if providers.is_empty() {
        return Err("the model catalog has no providers".into());
    }
    let mut err = std::io::stderr();
    let _ = writeln!(err, "Connect a model provider:");
    for (i, info) in providers.iter().enumerate() {
        let state = if loaded.given.key(&info.id).is_some() {
            "  [key stored]"
        } else if loaded.given.base_url(&info.id).is_some() {
            "  [base URL stored]"
        } else if is_local(info) {
            "  [local]"
        } else {
            ""
        };
        let _ = writeln!(err, "  {:>2}) {}{state}", i + 1, label(info));
    }
    let default = providers[0].id.clone();
    let info = loop {
        let Ok(answer) = read_line(&format!("Provider [1, {default}]: ")) else {
            return Ok(None);
        };
        let answer = answer.trim();
        if answer.is_empty() {
            break providers[0].clone();
        }
        let picked = answer
            .parse::<usize>()
            .ok()
            .and_then(|n| n.checked_sub(1))
            .and_then(|n| providers.get(n))
            .or_else(|| providers.iter().find(|p| p.id == answer));
        match picked {
            Some(info) => break info.clone(),
            None => {
                let _ = writeln!(err, "No provider {answer:?}; type its number or id.");
            }
        }
    };
    let (key, base_url) = if is_local(&info) {
        let url = match read_line(&format!("Base URL of {} [{}]: ", info.id, info.base_url)) {
            Ok(url) if url.trim().is_empty() => info.base_url.clone(),
            Ok(url) => url,
            Err(_) => return Ok(None),
        };
        (None, Some(url))
    } else {
        match read_secret(&format!(
            "API key for {} (not shown; Esc cancels): ",
            info.id
        )) {
            Ok(key) if !key.trim().is_empty() => (Some(key), None),
            _ => return Ok(None),
        }
    };
    let (connected, notice) = store(creds, &info, key.as_deref(), base_url.as_deref(), None)?;
    let _ = writeln!(
        err,
        "{}: {}",
        info.id,
        notice.unwrap_or_else(|| "stored".into())
    );
    Ok(Some(connected))
}

/// Registers the provider `connected` set up on a running runtime and records its key as a
/// secret, so tools mask it and a call that would send it asks a person first.
///
/// # Errors
///
/// Returns why the provider could not be built.
pub async fn apply(runtime: &BorrilRuntime, connected: &Connected) -> Result<(), String> {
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

/// Records every stored key as a secret of `runtime`.
pub fn guard_keys(runtime: &BorrilRuntime, given: &GivenCredentials) {
    for (provider, key) in given.keys() {
        runtime.add_host_secret(&format!("the {provider} API key"), key.to_string());
    }
}

/// A model of `provider` to switch to: the coding agent's default when it is that
/// provider's, else the provider's first model in the catalog.
pub fn model_for(catalog: &ModelCatalog, provider: &str) -> Option<String> {
    if borril_agent::DEFAULT_MODEL.split_once('/').map(|(p, _)| p) == Some(provider) {
        return Some(borril_agent::DEFAULT_MODEL.to_string());
    }
    let info = catalog.provider(provider)?;
    info.models.keys().next().map(|m| format!("{provider}/{m}"))
}

/// Loads the stored credentials for a runtime the CLI starts, printing what the keychain
/// could not give.
///
/// # Errors
///
/// Returns why the store could not be opened or read.
pub fn load_for_runtime() -> Result<Loaded, String> {
    let creds = Credentials::from_env(|n| std::env::var(n).ok())?;
    let loaded = creds.load()?;
    for problem in &loaded.problems {
        eprintln!("borril: {problem}");
    }
    Ok(loaded)
}

/// The line that tells someone a provider key in the environment is ignored.
pub fn ignored_hint(var: &str, provider: &str) -> String {
    format!(
        "borril: ignoring {var}: borril reads provider keys only from its credential store. \
         Run `borril connect {provider}` to store it, then unset {var}: any program you run \
         can read it from your shell's environment"
    )
}

/// Runs `borril connect` and returns the line to print.
///
/// # Errors
///
/// Returns the message to print and the exit status.
pub fn command(args: &crate::cli::ConnectArgs) -> Result<String, (String, u8)> {
    let usage = |e: String| (e, 2);
    let failed = |e: String| (e, 1);
    let creds = Credentials::from_env(|n| std::env::var(n).ok()).map_err(usage)?;
    let catalog = cli_catalog(|n| std::env::var(n).ok());
    if args.list {
        let loaded = creds.load().map_err(failed)?;
        return Ok(list(&catalog, &creds, &loaded));
    }
    if let Some(provider) = &args.remove {
        return match creds.remove(provider).map_err(failed)? {
            Removal::Removed => Ok(format!("removed the credentials of {provider}")),
            Removal::Nothing => Ok(format!("nothing was stored for {provider}")),
            Removal::KeychainLeft(e) => Err((
                format!(
                    "removed {provider} from the credential file, but its key was left behind \
                     in the OS keychain ({e}); delete the \"{}\" entry of service \"{}\" by hand \
                     or retry once the keychain is unlocked",
                    provider,
                    crate::credentials::SERVICE
                ),
                1,
            )),
        };
    }
    let provider = args.provider.as_deref().unwrap_or_default();
    let info = catalog.provider(provider).ok_or_else(|| {
        usage(format!(
            "unknown provider {provider:?}; `borril connect --list` shows them"
        ))
    })?;
    let kind = args
        .store
        .as_deref()
        .map(StoreKind::parse)
        .transpose()
        .map_err(usage)?;
    if let Some(url) = &args.base_url {
        store(&creds, &info, None, Some(url), kind).map_err(failed)?;
        return Ok(format!(
            "stored the base URL of {provider} in {}",
            creds.path().display()
        ));
    }
    let key = read_secret(&format!("API key for {provider} (not shown): "))
        .map_err(|e| usage(format!("no key read from stdin: {e}")))?;
    if key.trim().is_empty() {
        return Err(usage("no key read from stdin".into()));
    }
    let (_, notice) = store(&creds, &info, Some(&key), None, kind).map_err(failed)?;
    Ok(match notice {
        Some(notice) => format!("{provider}: {notice}"),
        None => format!("stored the {provider} key"),
    })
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
            Err(e) => format!("unavailable: {e}"),
        },
    }
}

fn list(catalog: &ModelCatalog, creds: &Credentials, loaded: &Loaded) -> String {
    let mut lines = vec![
        format!("store: {}", store_in_use(creds, loaded)),
        format!("credential file: {}", creds.path().display()),
    ];
    for info in catalog.providers() {
        let stored = loaded.stored.iter().find(|s| s.provider == info.id);
        let state = match stored.map(|s| (s.key_in, &s.base_url)) {
            Some((Some(kind), _)) => format!("key in {}", kind.as_str()),
            Some((None, Some(url))) => format!("base URL {url}"),
            _ if is_local(&info) => "local, no base URL stored".into(),
            _ => "no key".into(),
        };
        lines.push(format!("  {:<14} {state}", info.id));
    }
    lines.join("\n")
}

/// Launches a runtime with the providers in Borril's credential store, never the
/// environment's keys, and records each stored key as a secret of the runtime.
///
/// # Errors
///
/// Returns why the store could not be read or the runtime could not start.
pub async fn launch_with_store(
    opts: borrild::launch::DaemonOptions,
) -> Result<borrild::launch::Launched, Box<dyn std::error::Error>> {
    let loaded = tokio::task::spawn_blocking(load_for_runtime).await??;
    launch_with_loaded(opts, &loaded).await
}

/// Launches the daemon with credentials the caller already loaded, sealed and masked the
/// same way as [`launch_with_store`], so the keychain is asked only once.
///
/// # Errors
///
/// Returns why the daemon could not start.
pub async fn launch_with_loaded(
    mut opts: borrild::launch::DaemonOptions,
    loaded: &Loaded,
) -> Result<borrild::launch::Launched, Box<dyn std::error::Error>> {
    opts.config.credentials = ProviderCredentials::Given(loaded.given.clone());
    if let Some(file) = crate::credentials::file_path(|n| std::env::var(n).ok()) {
        opts.builtin_plugins.coding_sealed_paths.push(file);
    }
    opts.builtin_plugins
        .coding_sealed_keychain_services
        .push(crate::credentials::SERVICE.to_string());
    let launched = borrild::launch::launch(opts).await?;
    guard_keys(&launched.runtime, &loaded.given);
    Ok(launched)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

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
}
