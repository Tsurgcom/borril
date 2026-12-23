//! Model provider credentials for the `borril` CLI, kept in the OS keychain or an owner-only
//! file, never in the environment.
//!
//! Keys go to the OS keychain under the service [`SERVICE`] with the provider id as the
//! account: the macOS Keychain, the Windows Credential Manager or the Secret Service on
//! Linux. Where no keychain answers, they go to [`FILE_NAME`] in Borril's data directory,
//! a 0600 file in a 0700 directory. That file also records which providers keep their key
//! in the keychain, the base URLs of local providers that need no key, and whether
//! provider-soup is connected.

use crate::soup::PROVIDER;
use borril_runtime::paths;
use borrild::GivenCredentials;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

/// The keychain service Borril's entries are filed under.
pub const SERVICE: &str = "borril";

/// The name of the credentials file in Borril's data directory.
pub const FILE_NAME: &str = "credentials.toml";

/// Forces a store, `keychain` or `file`, for reading and writing; tests set it to `file`.
pub const STORE_ENV: &str = "BORRIL_CREDENTIAL_STORE";

const PROBE_ACCOUNT: &str = "__borril_probe__";
const PROBE_TIMEOUT: Duration = Duration::from_secs(5);
const KEYCHAIN_TIMEOUT: Duration = Duration::from_secs(60);

/// Where a key is kept.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StoreKind {
    /// The OS keychain.
    Keychain,
    /// The owner-only credentials file.
    File,
}

impl StoreKind {
    /// Parses `keychain` or `file`.
    ///
    /// # Errors
    ///
    /// Returns a message naming the accepted values.
    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim() {
            "keychain" => Ok(Self::Keychain),
            "file" => Ok(Self::File),
            other => Err(format!(
                "unknown credential store {other:?}: use keychain or file"
            )),
        }
    }

    /// The name `parse` accepts.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Keychain => "keychain",
            Self::File => "file",
        }
    }
}

/// A place secrets can be kept by provider id.
pub trait KeyStore: Send + Sync {
    /// Whether the store answers at all.
    fn probe(&self) -> Probe;
    /// Returns the key of `provider`, `None` when it has none.
    ///
    /// # Errors
    ///
    /// Returns why the store could not be read.
    fn get(&self, provider: &str) -> Result<Option<String>, String>;
    /// Stores `key` for `provider`, replacing any earlier one.
    ///
    /// # Errors
    ///
    /// Returns why the store could not be written.
    fn set(&self, provider: &str, key: &str) -> Result<(), String>;
    /// Removes the key of `provider`; removing a missing key is not an error.
    ///
    /// # Errors
    ///
    /// Returns why the store could not be written.
    fn delete(&self, provider: &str) -> Result<(), String>;
}

/// What a keychain probe found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Probe {
    /// The keychain answered.
    Ready,
    /// There is no keychain to talk to.
    Absent,
    /// The keychain did not answer in time, for example because it is locked.
    TimedOut,
}

/// What [`Credentials::remove`] did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Removal {
    /// Nothing was stored for the provider.
    Nothing,
    /// Everything stored for the provider is gone.
    Removed,
    /// The key and base URL are gone from the file but the keychain entry could not be
    /// deleted, for the reason given; the file still names it, so removing again retries.
    KeychainLeft(String),
}

/// The OS keychain, reached through the `keyring` crate.
///
/// Every call runs on a thread of its own and gives up after a timeout, so a locked
/// keychain waiting on an unlock prompt or a missing session bus never hangs the CLI.
pub struct Keychain {
    service: String,
}

impl Keychain {
    /// The keychain entries filed under `service`.
    pub fn new(service: impl Into<String>) -> Self {
        Self {
            service: service.into(),
        }
    }

    fn call<T: Send + 'static>(
        &self,
        account: &str,
        timeout: Duration,
        op: impl FnOnce(&keyring::Entry, &AtomicBool) -> Result<T, keyring::Error> + Send + 'static,
    ) -> Result<T, KeychainFailure> {
        if !cfg!(any(
            target_os = "linux",
            target_os = "macos",
            target_os = "windows"
        )) {
            return Err(KeychainFailure::Other(
                "no OS keychain on this platform".into(),
            ));
        }
        let service = self.service.clone();
        let account = account.to_string();
        let (tx, rx) = std::sync::mpsc::channel();
        let abandoned = Arc::new(AtomicBool::new(false));
        let worker = Arc::clone(&abandoned);
        std::thread::spawn(move || {
            let result =
                keyring::Entry::new(&service, &account).and_then(|entry| op(&entry, &worker));
            let _ = tx.send(result);
        });
        match rx.recv_timeout(timeout) {
            Ok(Ok(value)) => Ok(value),
            Ok(Err(keyring::Error::NoEntry)) => Err(KeychainFailure::Missing),
            Ok(Err(e)) => Err(KeychainFailure::Other(e.to_string())),
            Err(_) => {
                abandoned.store(true, Ordering::SeqCst);
                Err(KeychainFailure::TimedOut)
            }
        }
    }
}

enum KeychainFailure {
    Missing,
    TimedOut,
    Other(String),
}

impl KeychainFailure {
    fn message(self) -> String {
        match self {
            Self::Missing => "the OS keychain lost the entry".into(),
            Self::TimedOut => format!("the OS keychain: {TIMED_OUT}"),
            Self::Other(e) => format!("the OS keychain: {e}"),
        }
    }
}

const TIMED_OUT: &str =
    "it did not answer in time; unlock the keychain and retry, or pass --store file";

impl KeyStore for Keychain {
    fn probe(&self) -> Probe {
        match self.call(PROBE_ACCOUNT, PROBE_TIMEOUT, |entry, _| {
            entry.get_password()
        }) {
            Ok(_) | Err(KeychainFailure::Missing) => Probe::Ready,
            Err(KeychainFailure::TimedOut) => Probe::TimedOut,
            Err(KeychainFailure::Other(_)) => Probe::Absent,
        }
    }

    fn get(&self, provider: &str) -> Result<Option<String>, String> {
        match self.call(provider, KEYCHAIN_TIMEOUT, |entry, _| entry.get_password()) {
            Ok(key) => Ok(Some(key)),
            Err(KeychainFailure::Missing) => Ok(None),
            Err(e) => Err(e.message()),
        }
    }

    fn set(&self, provider: &str, key: &str) -> Result<(), String> {
        let key = key.to_string();
        self.call(provider, KEYCHAIN_TIMEOUT, move |entry, abandoned| {
            if abandoned.load(Ordering::SeqCst) {
                return Err(keyring::Error::NoEntry);
            }
            entry.set_password(&key)?;
            if abandoned.load(Ordering::SeqCst) {
                let _ = entry.delete_credential();
            }
            Ok(())
        })
        .map_err(KeychainFailure::message)
    }

    fn delete(&self, provider: &str) -> Result<(), String> {
        match self.call(provider, KEYCHAIN_TIMEOUT, |entry, abandoned| {
            if abandoned.load(Ordering::SeqCst) {
                return Ok(());
            }
            entry.delete_credential()
        }) {
            Ok(()) | Err(KeychainFailure::Missing) => Ok(()),
            Err(e) => Err(e.message()),
        }
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Entry {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    key: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    keychain: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    base_url: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    connected: bool,
}

impl Entry {
    fn is_soup(&self, provider: &str) -> bool {
        provider == PROVIDER && (self.connected || self.base_url.is_some())
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Document {
    #[serde(default)]
    providers: BTreeMap<String, Entry>,
}

/// What one provider has stored, without its key.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Stored {
    /// The provider id.
    pub provider: String,
    /// Where its key is, `None` when it has none in Borril.
    pub key_in: Option<StoreKind>,
    /// Its base URL, for a local provider.
    pub base_url: Option<String>,
}

/// The credentials read at startup.
#[derive(Clone, Debug, Default)]
pub struct Loaded {
    /// Keys and base URLs by provider, to hand to the runtime.
    pub given: GivenCredentials,
    /// What each provider has stored.
    pub stored: Vec<Stored>,
    /// Whether provider-soup is connected.
    pub soup: bool,
    /// Keys the keychain could not give, or stored keys no request could send, with the
    /// reason.
    pub problems: Vec<String>,
}

/// Borril's credential store: the keychain, the file and the choice between them.
#[derive(Clone)]
pub struct Credentials {
    path: PathBuf,
    forced: Option<StoreKind>,
    configured: Option<StoreKind>,
    keychain: Arc<dyn KeyStore>,
}

impl std::fmt::Debug for Credentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Credentials")
            .field("path", &self.path)
            .field("forced", &self.forced)
            .field("configured", &self.configured)
            .finish()
    }
}

/// Checks that `key`, without its surrounding whitespace, could be sent as an API key: only
/// visible ASCII characters, with no space, line break or invisible character inside.
///
/// # Errors
///
/// Returns why the key cannot be used, without repeating it.
pub fn check_key(key: &str) -> Result<(), String> {
    let key = key.trim();
    if key.is_empty() {
        return Err("the key is empty".into());
    }
    if key.chars().all(|c| c.is_ascii_graphic()) {
        return Ok(());
    }
    Err(
        "the key has a space, a line break or a character that is not visible ASCII \
         inside it, so no request could send it; paste it again on one line"
            .into(),
    )
}

/// Checks that `url`, without its surrounding whitespace, is an absolute `http://` or
/// `https://` URL with a host.
///
/// # Errors
///
/// Returns why the URL cannot be used, without repeating it.
pub fn check_base_url(url: &str) -> Result<(), String> {
    let url = url.trim();
    if url.is_empty() {
        return Err("the base URL is empty".into());
    }
    let lower = url.to_ascii_lowercase();
    let rest = lower
        .strip_prefix("http://")
        .or_else(|| lower.strip_prefix("https://"));
    let host = rest
        .and_then(|rest| rest.split(['/', '?', '#']).next())
        .map(|authority| authority.rsplit('@').next().unwrap_or(authority))
        .unwrap_or("");
    let host = host.rsplit_once(':').map_or(host, |(host, _)| host);
    if rest.is_none() || host.is_empty() || !url.chars().all(|c| c.is_ascii_graphic()) {
        return Err(
            "the base URL must be an absolute http:// or https:// URL with a host and no \
             spaces, such as http://127.0.0.1:11434/v1"
                .into(),
        );
    }
    Ok(())
}

/// Returns the credentials file: [`FILE_NAME`] in Borril's data directory, made absolute.
pub fn file_path(var: impl Fn(&str) -> Option<String>) -> Option<PathBuf> {
    let dir = paths::data_dir(var)?;
    let file = dir.join(FILE_NAME);
    Some(std::path::absolute(&file).unwrap_or(file))
}

fn configured_store(path: Option<&Path>) -> Result<Option<StoreKind>, String> {
    let Some(file) = path else {
        return Ok(None);
    };
    let config = borril_runtime::ConfigFile::load(file).map_err(|e| e.to_string())?;
    for key in config.credentials.keys() {
        if key != "store" {
            return Err(format!(
                "{}: unknown key '{key}' in [credentials]; expected store",
                file.display()
            ));
        }
    }
    match config.credentials.get("store") {
        None => Ok(None),
        Some(value) => value
            .as_str()
            .ok_or_else(|| format!("{}: credentials.store must be a string", file.display()))
            .and_then(StoreKind::parse)
            .map(Some),
    }
}

impl Credentials {
    /// Opens the store the environment points at: the file under Borril's data directory,
    /// [`STORE_ENV`] and the `[credentials]` table of the user's config file.
    ///
    /// # Errors
    ///
    /// Returns why no data directory could be found, or a bad store setting.
    pub fn from_env(var: impl Fn(&str) -> Option<String>) -> Result<Self, String> {
        let config = paths::user_config_file(&var);
        Self::from_env_with_config(var, config.as_deref())
    }

    /// Opens the store the environment points at, reading `[credentials]` from `config`
    /// instead of the environment's config file.
    ///
    /// # Errors
    ///
    /// Returns why no data directory could be found, or a bad store setting.
    pub fn from_env_with_config(
        var: impl Fn(&str) -> Option<String>,
        config: Option<&Path>,
    ) -> Result<Self, String> {
        let path = file_path(&var)
            .ok_or("cannot find Borril's data directory: set HOME, XDG_DATA_HOME or BORRIL_HOME")?;
        let forced = match var(STORE_ENV).filter(|v| !v.trim().is_empty()) {
            Some(raw) => Some(StoreKind::parse(&raw).map_err(|e| format!("{STORE_ENV}: {e}"))?),
            None => None,
        };
        let configured = configured_store(config)?;
        Ok(Self::with_keychain(
            path,
            forced,
            configured,
            Arc::new(Keychain::new(SERVICE)),
        ))
    }

    /// Opens a store with its parts given, for tests.
    pub fn with_keychain(
        path: PathBuf,
        forced: Option<StoreKind>,
        configured: Option<StoreKind>,
        keychain: Arc<dyn KeyStore>,
    ) -> Self {
        Self {
            path,
            forced,
            configured,
            keychain,
        }
    }

    /// The credentials file.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Whether `BORRIL_CREDENTIAL_STORE=file` rules the keychain out.
    fn keychain_allowed(&self) -> bool {
        self.forced != Some(StoreKind::File)
    }

    /// Picks the store a new key goes to: `flag`, else [`STORE_ENV`], else the config
    /// file's choice, else the keychain when it answers and the file otherwise. Returns the
    /// store and, when the choice was not explicit, a line saying which was used.
    ///
    /// # Errors
    ///
    /// Returns why an explicitly chosen keychain cannot be used.
    pub fn choose(&self, flag: Option<StoreKind>) -> Result<(StoreKind, Option<String>), String> {
        if let Some(kind) = flag.or(self.forced).or(self.configured) {
            if kind == StoreKind::Keychain {
                match self.keychain.probe() {
                    Probe::Ready => {}
                    Probe::TimedOut => return Err(format!("the OS keychain: {TIMED_OUT}")),
                    Probe::Absent => {
                        return Err(
                            "the OS keychain is not reachable (no Secret Service); use --store file"
                                .into(),
                        );
                    }
                }
            }
            return Ok((kind, None));
        }
        let probe = self.keychain.probe();
        if probe == Probe::TimedOut {
            return Err(format!("the OS keychain: {TIMED_OUT}"));
        }
        if probe == Probe::Ready {
            Ok((
                StoreKind::Keychain,
                Some("stored in the OS keychain".into()),
            ))
        } else {
            Ok((
                StoreKind::File,
                Some(format!(
                    "no OS keychain answered, so the key is stored in {}",
                    self.path.display()
                )),
            ))
        }
    }

    /// Stores that provider-soup is connected.
    ///
    /// # Errors
    ///
    /// Returns why the file could not be written.
    pub fn save_soup(&self) -> Result<(), String> {
        let _lock = self.lock()?;
        self.write_soup(self.read()?)
    }

    /// Returns whether provider-soup is connected. An entry of an older Borril, which holds an
    /// address, is written again without it.
    ///
    /// # Errors
    ///
    /// Returns why the file could not be read or written.
    pub fn keep_soup(&self) -> Result<bool, String> {
        let _lock = self.lock()?;
        let doc = self.read()?;
        let Some(entry) = doc.providers.get(PROVIDER) else {
            return Ok(false);
        };
        if entry.is_soup(PROVIDER) && entry.base_url.is_some() {
            self.write_soup(doc)?;
            return Ok(true);
        }
        Ok(entry.connected)
    }

    fn write_soup(&self, mut doc: Document) -> Result<(), String> {
        let entry = Entry {
            connected: true,
            ..Entry::default()
        };
        doc.providers.insert(PROVIDER.into(), entry);
        self.write(&doc)
    }

    fn read(&self) -> Result<Document, String> {
        read_private(&self.path)
    }

    fn write(&self, doc: &Document) -> Result<(), String> {
        write_private(&self.path, doc)
    }

    fn lock(&self) -> Result<std::fs::File, String> {
        use borril_plugins::fsutil::{create_private_dir, lock_path, open_lock};
        let lock = lock_path(&self.path);
        if let Some(dir) = self.path.parent() {
            create_private_dir(dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
        }
        let (file, _) =
            open_lock(&lock).map_err(|e| format!("cannot open {}: {e}", lock.display()))?;
        file.lock()
            .map_err(|e| format!("cannot lock {}: {e}", lock.display()))?;
        Ok(file)
    }

    /// Reads every stored credential: keys marked as in the keychain from the keychain,
    /// the rest from the file.
    ///
    /// # Errors
    ///
    /// Returns why the file cannot be read, such as permissions that let others read it.
    pub fn load(&self) -> Result<Loaded, String> {
        let doc = self.read()?;
        let mut loaded = Loaded::default();
        for (provider, entry) in &doc.providers {
            if entry.is_soup(provider) {
                loaded.soup = true;
                loaded.stored.push(Stored {
                    provider: provider.clone(),
                    key_in: None,
                    base_url: None,
                });
                continue;
            }
            let mut key_in = None;
            let mut key = None;
            if entry.keychain && self.keychain_allowed() {
                match self.keychain.get(provider) {
                    Ok(Some(found)) => {
                        key = Some(found);
                        key_in = Some(StoreKind::Keychain);
                    }
                    Ok(None) => loaded
                        .problems
                        .push(format!("the keychain has no key for {provider} any more")),
                    Err(e) => loaded.problems.push(format!("{provider}: {e}")),
                }
            }
            if key_in.is_none()
                && let Some(found) = entry.key.as_deref().filter(|k| !k.trim().is_empty())
            {
                key = Some(found.to_string());
                key_in = Some(StoreKind::File);
            }
            if let Some(key) = key {
                match check_key(&key) {
                    Ok(()) => loaded.given.set_key(provider, key.trim()),
                    Err(e) => loaded.problems.push(format!(
                        "the stored {provider} key cannot be used: {e}; run `borril connect \
                         {provider}` to store it again"
                    )),
                }
            }
            if let Some(url) = &entry.base_url {
                loaded.given.set_base_url(provider, url);
            }
            if key_in.is_some() || entry.base_url.is_some() {
                loaded.stored.push(Stored {
                    provider: provider.clone(),
                    key_in,
                    base_url: entry.base_url.clone(),
                });
            }
        }
        Ok(loaded)
    }

    /// Stores `key` for `provider` in `kind`, removing any copy from the other store.
    ///
    /// # Errors
    ///
    /// Returns why either store could not be written.
    pub fn save_key(&self, provider: &str, key: &str, kind: StoreKind) -> Result<(), String> {
        check_key(key)?;
        let key = key.trim();
        let _lock = self.lock()?;
        let mut doc = self.read()?;
        let entry = doc.providers.entry(provider.to_string()).or_default();
        match kind {
            StoreKind::Keychain => {
                self.keychain.set(provider, key)?;
                entry.keychain = true;
                entry.key = None;
            }
            StoreKind::File => {
                if entry.keychain {
                    if self.keychain_allowed() {
                        self.keychain.delete(provider)?;
                        entry.keychain = false;
                    } else {
                        entry.keychain = self.keychain.delete(provider).is_err();
                    }
                }
                entry.key = Some(key.to_string());
            }
        }
        self.write(&doc)
    }

    /// Stores the base URL of a local `provider` that needs no key.
    ///
    /// # Errors
    ///
    /// Returns why the file could not be written.
    pub fn save_base_url(&self, provider: &str, url: &str) -> Result<(), String> {
        check_base_url(url)?;
        let url = url.trim();
        let _lock = self.lock()?;
        let mut doc = self.read()?;
        doc.providers
            .entry(provider.to_string())
            .or_default()
            .base_url = Some(url.to_string());
        self.write(&doc)
    }

    /// Removes everything stored for `provider`, from the keychain too when the file says
    /// the key is there, even with the file store forced.
    ///
    /// # Errors
    ///
    /// Returns why the file could not be written.
    pub fn remove(&self, provider: &str) -> Result<Removal, String> {
        let _lock = self.lock()?;
        let mut doc = self.read()?;
        let Some(entry) = doc.providers.remove(provider) else {
            return Ok(Removal::Nothing);
        };
        let left = if entry.keychain {
            self.keychain.delete(provider).err()
        } else {
            None
        };
        if left.is_some() {
            doc.providers.insert(
                provider.to_string(),
                Entry {
                    keychain: true,
                    ..Entry::default()
                },
            );
        }
        self.write(&doc)?;
        Ok(match left {
            Some(e) => Removal::KeychainLeft(e),
            None => Removal::Removed,
        })
    }
}

fn read_private(path: &Path) -> Result<Document, String> {
    use std::os::unix::fs::MetadataExt;
    let meta = match std::fs::metadata(path) {
        Ok(meta) => meta,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Document::default()),
        Err(e) => return Err(format!("cannot read {}: {e}", path.display())),
    };
    let me = borrild::sys::current_euid();
    if meta.uid() != me {
        return Err(format!(
            "refusing to read {}: it belongs to uid {}, not to you (uid {me})",
            path.display(),
            meta.uid()
        ));
    }
    if meta.mode() & 0o077 != 0 {
        return Err(format!(
            "refusing to read {}: other users can read or change it (mode {:o}); run \
             `chmod 600 {}`",
            path.display(),
            meta.mode() & 0o777,
            path.display()
        ));
    }
    let raw = std::fs::read_to_string(path)
        .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    toml::from_str(&raw).map_err(|e| format!("{}: {e}", path.display()))
}

fn write_private(path: &Path, doc: &Document) -> Result<(), String> {
    use borril_plugins::fsutil::{AtomicPermissions, create_private_dir, write_atomic};
    let dir = path
        .parent()
        .ok_or_else(|| format!("{} has no parent directory", path.display()))?;
    create_private_dir(dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
    let text = toml::to_string(doc).map_err(|e| e.to_string())?;
    write_atomic(path, text.as_bytes(), AtomicPermissions::Private)
        .map_err(|e| format!("cannot write {}: {e}", path.display()))
}

/// A keychain held in memory, for tests.
#[derive(Default)]
pub struct MemoryKeychain {
    keys: std::sync::Mutex<BTreeMap<String, String>>,
    unreachable: bool,
    timing_out: bool,
}

impl MemoryKeychain {
    /// A keychain whose probe never answers in time, like a locked one.
    pub fn timing_out() -> Self {
        Self {
            unreachable: true,
            timing_out: true,
            ..Self::default()
        }
    }

    /// A keychain that answers no call, like a machine without a Secret Service.
    pub fn unreachable() -> Self {
        Self {
            unreachable: true,
            ..Self::default()
        }
    }
}

impl KeyStore for MemoryKeychain {
    fn probe(&self) -> Probe {
        match (self.unreachable, self.timing_out) {
            (_, true) => Probe::TimedOut,
            (true, _) => Probe::Absent,
            _ => Probe::Ready,
        }
    }

    fn get(&self, provider: &str) -> Result<Option<String>, String> {
        if self.unreachable {
            return Err("unreachable".into());
        }
        Ok(self
            .keys
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(provider)
            .cloned())
    }

    fn set(&self, provider: &str, key: &str) -> Result<(), String> {
        if self.unreachable {
            return Err("unreachable".into());
        }
        self.keys
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(provider.into(), key.into());
        Ok(())
    }

    fn delete(&self, provider: &str) -> Result<(), String> {
        if self.unreachable {
            return Err("unreachable".into());
        }
        self.keys
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(provider);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    struct Dir(PathBuf);

    impl Dir {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir()
                .join(format!("borril-credentials-{}-{name}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            Self(dir)
        }
    }

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn store(dir: &Dir, keychain: Arc<dyn KeyStore>, forced: Option<StoreKind>) -> Credentials {
        Credentials::with_keychain(dir.0.join("borril").join(FILE_NAME), forced, None, keychain)
    }

    #[test]
    fn a_locked_keychain_fails_a_write_instead_of_falling_back() {
        let dir = Dir::new("timeout");
        let creds = store(&dir, Arc::new(MemoryKeychain::timing_out()), None);
        let err = creds.choose(None).unwrap_err();
        assert!(err.contains("unlock the keychain and retry"), "{err}");
        assert!(err.contains("--store file"), "{err}");
        assert!(creds.choose(Some(StoreKind::Keychain)).is_err());
        assert_eq!(
            creds.choose(Some(StoreKind::File)).unwrap(),
            (StoreKind::File, None)
        );
    }

    #[test]
    fn removing_under_a_forced_file_store_still_clears_the_keychain() {
        let dir = Dir::new("forced-remove");
        let keychain = Arc::new(MemoryKeychain::default());
        let open = store(&dir, keychain.clone(), None);
        open.save_key(
            "anthropic",
            "sk-ant-keychain-0123456789",
            StoreKind::Keychain,
        )
        .unwrap();
        let forced = store(&dir, keychain.clone(), Some(StoreKind::File));
        assert_eq!(forced.remove("anthropic").unwrap(), Removal::Removed);
        assert_eq!(keychain.get("anthropic").unwrap(), None);
    }

    #[test]
    fn removing_reports_a_keychain_entry_it_could_not_delete() {
        let dir = Dir::new("left-behind");
        let keychain = Arc::new(MemoryKeychain::default());
        let open = store(&dir, keychain.clone(), None);
        open.save_key(
            "anthropic",
            "sk-ant-keychain-0123456789",
            StoreKind::Keychain,
        )
        .unwrap();
        let locked = store(&dir, Arc::new(MemoryKeychain::unreachable()), None);
        assert!(matches!(
            locked.remove("anthropic").unwrap(),
            Removal::KeychainLeft(_)
        ));
        assert!(locked.load().unwrap().stored.is_empty());
        assert!(keychain.get("anthropic").unwrap().is_some());
        assert_eq!(open.remove("anthropic").unwrap(), Removal::Removed);
        assert_eq!(keychain.get("anthropic").unwrap(), None);
        assert_eq!(open.remove("anthropic").unwrap(), Removal::Nothing);
    }

    #[test]
    fn replacing_a_keychain_key_under_a_forced_file_store_leaves_none_behind() {
        let dir = Dir::new("forced-replace");
        let keychain = Arc::new(MemoryKeychain::default());
        let open = store(&dir, keychain.clone(), None);
        open.save_key("anthropic", "sk-ant-old-0123456789", StoreKind::Keychain)
            .unwrap();
        let forced = store(&dir, keychain.clone(), Some(StoreKind::File));
        forced
            .save_key("anthropic", "sk-ant-new-0123456789", StoreKind::File)
            .unwrap();
        assert_eq!(keychain.get("anthropic").unwrap(), None);
        assert_eq!(
            forced.load().unwrap().given.key("anthropic"),
            Some("sk-ant-new-0123456789")
        );
        assert_eq!(forced.remove("anthropic").unwrap(), Removal::Removed);
    }

    #[test]
    fn a_keychain_key_a_forced_file_store_cannot_delete_stays_recorded() {
        let dir = Dir::new("forced-replace-locked");
        let keychain = Arc::new(MemoryKeychain::default());
        let open = store(&dir, keychain.clone(), None);
        open.save_key("anthropic", "sk-ant-old-0123456789", StoreKind::Keychain)
            .unwrap();
        let forced = store(
            &dir,
            Arc::new(MemoryKeychain::unreachable()),
            Some(StoreKind::File),
        );
        forced
            .save_key("anthropic", "sk-ant-new-0123456789", StoreKind::File)
            .unwrap();
        assert_eq!(open.remove("anthropic").unwrap(), Removal::Removed);
        assert_eq!(keychain.get("anthropic").unwrap(), None);
    }

    #[test]
    fn keys_no_request_could_send_are_refused_and_flagged() {
        for bad in [
            "sk-a\nsk-b",
            "sk-sp ace",
            "sk-\u{200b}z",
            "sk-é",
            "sk-\ttab",
        ] {
            let err = check_key(bad).unwrap_err();
            assert!(!err.contains(bad), "{err}");
        }
        assert!(check_key("  sk-ant-0123456789\n").is_ok());
        assert!(check_key(" \n").is_err());
        let dir = Dir::new("bad-key");
        let creds = store(&dir, Arc::new(MemoryKeychain::unreachable()), None);
        assert!(
            creds
                .save_key("anthropic", "sk-a\nsk-b", StoreKind::File)
                .is_err()
        );
        std::fs::create_dir_all(creds.path().parent().unwrap()).unwrap();
        write_private(
            creds.path(),
            &Document {
                providers: [(
                    "anthropic".to_string(),
                    Entry {
                        key: Some("sk-sp ace".into()),
                        ..Entry::default()
                    },
                )]
                .into(),
            },
        )
        .unwrap();
        let loaded = creds.load().unwrap();
        assert_eq!(loaded.given.key("anthropic"), None);
        assert_eq!(loaded.problems.len(), 1, "{:?}", loaded.problems);
        assert!(
            loaded.problems[0].contains("borril connect anthropic"),
            "{:?}",
            loaded.problems
        );
        assert!(!loaded.problems[0].contains("sp ace"));
    }

    #[test]
    fn base_urls_must_be_absolute_http_urls_with_a_host() {
        for good in [
            "http://127.0.0.1:11434/v1",
            "https://example.test",
            " HTTP://localhost:8080/v1 ",
            "http://[::1]:8000/v1",
        ] {
            assert!(check_base_url(good).is_ok(), "{good}");
        }
        for bad in [
            "sk-oops-this-is-a-key",
            "localhost:11434",
            "http://",
            "http:///v1",
            "ftp://host/v1",
            "http://host/v 1",
            "",
        ] {
            let err = check_base_url(bad).unwrap_err();
            let echoed = err.replace("https://", "").replace("http://", "");
            assert!(bad.is_empty() || !echoed.contains(bad), "{err}");
        }
        let dir = Dir::new("bad-url");
        let creds = store(&dir, Arc::new(MemoryKeychain::unreachable()), None);
        assert!(creds.save_base_url("ollama", "localhost:11434").is_err());
    }

    #[test]
    fn concurrent_saves_keep_every_provider() {
        let dir = Dir::new("concurrent");
        let path = dir.0.join("borril").join(FILE_NAME);
        let threads: Vec<_> = (0..16)
            .map(|i| {
                let path = path.clone();
                std::thread::spawn(move || {
                    let creds = Credentials::with_keychain(
                        path,
                        Some(StoreKind::File),
                        None,
                        Arc::new(MemoryKeychain::unreachable()),
                    );
                    creds
                        .save_key(
                            &format!("p{i}"),
                            "sk-concurrent-0123456789",
                            StoreKind::File,
                        )
                        .unwrap();
                })
            })
            .collect();
        for thread in threads {
            thread.join().unwrap();
        }
        let creds = store(&dir, Arc::new(MemoryKeychain::unreachable()), None);
        assert_eq!(creds.load().unwrap().stored.len(), 16);
    }

    #[test]
    fn provider_soup_is_stored_as_connected_without_an_address() {
        let dir = Dir::new("soup");
        let creds = store(&dir, Arc::new(MemoryKeychain::unreachable()), None);
        assert_eq!(creds.keep_soup(), Ok(false));
        assert!(!creds.load().unwrap().soup);
        creds.save_soup().unwrap();
        let written = std::fs::read_to_string(creds.path()).unwrap();
        assert_eq!(written.trim(), "[providers.soup]\nconnected = true");

        write_private(
            creds.path(),
            &toml::from_str("[providers.soup]\nbase_url = \"http://127.0.0.1:8790/v1\"\n").unwrap(),
        )
        .unwrap();
        let loaded = creds.load().unwrap();
        assert!(loaded.soup && loaded.given.is_empty(), "{loaded:?}");
        assert_eq!(creds.keep_soup(), Ok(true));
        assert_eq!(std::fs::read_to_string(creds.path()).unwrap(), written);
        assert_eq!(creds.keep_soup(), Ok(true));
        assert_eq!(creds.remove(PROVIDER).unwrap(), Removal::Removed);
        assert!(!creds.load().unwrap().soup);
    }

    #[test]
    fn a_file_key_is_written_owner_only_and_read_back() {
        let dir = Dir::new("file");
        let creds = store(&dir, Arc::new(MemoryKeychain::unreachable()), None);
        let (kind, notice) = creds.choose(None).unwrap();
        assert_eq!(kind, StoreKind::File);
        assert!(notice.unwrap().contains(FILE_NAME));
        creds
            .save_key("anthropic", "sk-ant-file-key-0123456789", kind)
            .unwrap();
        creds
            .save_base_url("ollama", "http://127.0.0.1:11434/v1")
            .unwrap();
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(creds.path()), 0o600);
        assert_eq!(mode(creds.path().parent().unwrap()), 0o700);
        let loaded = creds.load().unwrap();
        assert_eq!(
            loaded.given.key("anthropic"),
            Some("sk-ant-file-key-0123456789")
        );
        assert_eq!(
            loaded.given.base_url("ollama"),
            Some("http://127.0.0.1:11434/v1")
        );
        assert_eq!(loaded.stored.len(), 2);
        assert_eq!(creds.remove("anthropic").unwrap(), Removal::Removed);
        assert_eq!(creds.remove("anthropic").unwrap(), Removal::Nothing);
        assert_eq!(creds.load().unwrap().given.key("anthropic"), None);
    }

    #[test]
    fn a_loose_or_foreign_file_is_refused() {
        let dir = Dir::new("loose");
        let creds = store(&dir, Arc::new(MemoryKeychain::unreachable()), None);
        creds
            .save_key("anthropic", "sk-ant-file-key-0123456789", StoreKind::File)
            .unwrap();
        std::fs::set_permissions(creds.path(), std::fs::Permissions::from_mode(0o644)).unwrap();
        let err = creds.load().unwrap_err();
        assert!(err.contains("refusing to read"), "{err}");
        assert!(err.contains("chmod 600"), "{err}");
        assert!(!err.contains("sk-ant"), "{err}");
    }

    #[test]
    fn a_keychain_key_stays_out_of_the_file() {
        let dir = Dir::new("keychain");
        let keychain = Arc::new(MemoryKeychain::default());
        let creds = store(&dir, keychain.clone(), None);
        let (kind, _) = creds.choose(None).unwrap();
        assert_eq!(kind, StoreKind::Keychain);
        creds
            .save_key("openai", "sk-proj-keychain-0123456789", kind)
            .unwrap();
        let text = std::fs::read_to_string(creds.path()).unwrap();
        assert!(!text.contains("sk-proj"), "{text}");
        assert!(text.contains("keychain = true"), "{text}");
        let loaded = creds.load().unwrap();
        assert_eq!(
            loaded.given.key("openai"),
            Some("sk-proj-keychain-0123456789")
        );
        assert_eq!(loaded.stored[0].key_in, Some(StoreKind::Keychain));
        creds
            .save_key("openai", "sk-proj-file-0123456789", StoreKind::File)
            .unwrap();
        assert_eq!(keychain.get("openai").unwrap(), None);
    }

    #[test]
    fn forcing_the_file_store_never_touches_the_keychain() {
        let dir = Dir::new("forced");
        let keychain = Arc::new(MemoryKeychain::default());
        keychain
            .set("anthropic", "sk-ant-in-keychain-0123456789")
            .unwrap();
        let creds = store(&dir, keychain, Some(StoreKind::File));
        assert_eq!(creds.choose(None).unwrap(), (StoreKind::File, None));
        std::fs::create_dir_all(creds.path().parent().unwrap()).unwrap();
        write_private(
            creds.path(),
            &Document {
                providers: [(
                    "anthropic".to_string(),
                    Entry {
                        keychain: true,
                        ..Entry::default()
                    },
                )]
                .into(),
            },
        )
        .unwrap();
        assert_eq!(creds.load().unwrap().given.key("anthropic"), None);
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
    fn configured_store_requires_an_explicit_config_file() {
        let dir = Dir::new("config");
        std::fs::create_dir_all(&dir.0).unwrap();
        let file = dir.0.join("borril.toml");
        std::fs::write(&file, "[credentials]\nstore = \"file\"\n").unwrap();
        assert_eq!(
            configured_store(Some(&file)).unwrap(),
            Some(StoreKind::File)
        );
        let missing = dir.0.join("missing.toml");
        assert!(configured_store(Some(&missing)).is_err());
        assert!(configured_store(Some(&dir.0)).is_err());
        assert_eq!(configured_store(None).unwrap(), None);
        let explicit = dir.0.join("explicit.toml");
        std::fs::write(&explicit, "[credentials]\nstore = \"file\"\n").unwrap();
        let env_config = dir.0.join("env.toml");
        std::fs::write(&env_config, "[credentials]\nstore = \"nope\"\n").unwrap();
        let with_env = vars(&[
            ("BORRIL_CONFIG", env_config.to_string_lossy().into_owned()),
            ("HOME", dir.0.to_string_lossy().into_owned()),
        ]);
        assert!(Credentials::from_env(&with_env).is_err());
        let creds = Credentials::from_env_with_config(&with_env, Some(&explicit)).unwrap();
        assert_eq!(creds.choose(None).unwrap().0, StoreKind::File);
        let absent_default = vars(&[("HOME", dir.0.to_string_lossy().into_owned())]);
        let creds = Credentials::from_env_with_config(&absent_default, None).unwrap();
        assert_eq!(
            creds.path(),
            dir.0
                .join(".local")
                .join("share")
                .join("borril")
                .join(FILE_NAME)
        );
    }

    #[test]
    fn an_explicit_keychain_that_does_not_answer_is_an_error() {
        let dir = Dir::new("explicit");
        let creds = store(&dir, Arc::new(MemoryKeychain::unreachable()), None);
        assert!(creds.choose(Some(StoreKind::Keychain)).is_err());
    }
}
