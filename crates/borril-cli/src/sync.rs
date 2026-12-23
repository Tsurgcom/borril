//! Keeps a running agent in step with its settings: the config file, the project's `.borril`
//! folder and the credentials file.

use super::{
    Coding, CodingPlace, ProjectHooks, Started, Target, coding_target, env_var, install_coding,
    provider_of, resolve_cli_theme,
};
use borril_agent::extensions::{user_config_dir, user_config_file};
use borril_agent::hooks::HookNotices;
use borril_cli::link::Backend;
use borril_cli::mention::SecretFiles;
use borril_cli::sanitize::clean_line;
use borril_cli::shell_keys::ShellKeys;
use borril_cli::soup;
use borril_cli::theme::Theme;
use borril_cli::ui::{AcceptEdits, Ready, Update};
use borril_providers::CatalogDocument;
use borril_runtime::config_file::ConfigMcpServer;
use borril_runtime::{BorrilRuntime, ConfigFile};
use borrild::launch::{DaemonOptions, Prepared};
use borrild::{GivenCredentials, ProviderCredentials, StoreLocation};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, SystemTime};
use tokio::sync::mpsc::UnboundedSender;

const LOOK_EVERY: Duration = Duration::from_secs(1);
const SETTLE: Duration = Duration::from_millis(150);
const OWNER_RELOADS: Duration = Duration::from_secs(3);
const MOST_FILES: usize = 2_000;

type Stamp = Vec<(PathBuf, Option<SystemTime>, u64)>;

/// What to keep in step once the agent is ready.
#[derive(Clone)]
pub(super) struct Settings {
    coding: Option<(Box<Coding>, StoreLocation)>,
    personal: Option<String>,
    configured_model: String,
    edits: Option<AcceptEdits>,
    theme_flag: Option<String>,
    updates: UnboundedSender<Update>,
    keys: ShellKeys,
}

/// Stops keeping the settings in step when dropped.
pub(super) struct Watching(tokio::task::JoinHandle<()>);

impl Drop for Watching {
    fn drop(&mut self) {
        self.0.abort();
    }
}

impl Settings {
    /// `configured_model` is the model the settings named before a first run could choose
    /// another.
    pub(super) fn new(
        target: &Target,
        started: &Started,
        configured_model: String,
        edits: Option<AcceptEdits>,
        theme_flag: Option<String>,
        updates: UnboundedSender<Update>,
        keys: ShellKeys,
    ) -> Self {
        let coding = match (target, started) {
            (Target::Coding(coding), Started::Local(launched, _)) => {
                Some((coding.clone(), launched.db.clone()))
            }
            _ => None,
        };
        let personal = match target {
            Target::Personal { model, .. } => Some(model.clone()),
            _ => None,
        };
        Self {
            coding,
            personal,
            configured_model,
            edits,
            theme_flag,
            updates,
            keys,
        }
    }

    /// Looks for changed settings until the result is dropped. A terminal attached to another
    /// process's agent follows its own theme and shows what that process then uses.
    pub(super) fn watch(&self, ready: &Ready) -> Watching {
        let mut live = Live {
            settings: self.clone(),
            ready: ready.clone(),
            theme: self.theme(),
            seen: None,
        };
        Watching(tokio::spawn(async move { live.run().await }))
    }

    fn theme(&self) -> Option<Theme> {
        resolve_cli_theme(self.theme_flag.as_deref()).ok()
    }

    fn paths(&self) -> Vec<PathBuf> {
        let mut paths = Vec::new();
        paths.extend(user_config_file(env_var).or_else(|| {
            borril_runtime::paths::config_dir(env_var)
                .map(|dir| dir.join(borril_runtime::paths::CONFIG_FILE))
        }));
        paths.extend(borril_cli::credentials::file_path(env_var));
        paths.extend(soup::models_path(env_var));
        if let Some((coding, _)) = &self.coding {
            let user = user_config_dir(env_var);
            let project = coding.root.join(borril_agent::extensions::PROJECT_DIR);
            paths.push(project.join(borril_runtime::paths::CONFIG_FILE));
            for dir in user.into_iter().chain([project]) {
                paths.extend([dir.join("commands"), dir.join("skills")]);
            }
        }
        paths
    }
}

struct Live {
    settings: Settings,
    ready: Ready,
    theme: Option<Theme>,
    seen: Option<Seen>,
}

/// The settings in effect.
struct Seen {
    prepared: Prepared,
    given: GivenCredentials,
    soup: Option<CatalogDocument>,
    mcp: Vec<ConfigMcpServer>,
    extensions: Stamp,
}

impl Live {
    async fn run(&mut self) {
        let paths = self.settings.paths();
        let mut stamp = stamped(&paths).await;
        self.seen = self.current().await.ok();
        loop {
            tokio::time::sleep(LOOK_EVERY).await;
            let mut now = stamped(&paths).await;
            if now == stamp {
                continue;
            }
            loop {
                tokio::time::sleep(SETTLE).await;
                let later = stamped(&paths).await;
                if later == now {
                    break;
                }
                now = later;
            }
            stamp = now;
            self.changed().await;
        }
    }

    async fn changed(&mut self) {
        let theme = self.settings.theme();
        if let Some(theme) = theme
            && self.theme.as_ref().map(|t| t.name) != Some(theme.name)
        {
            self.theme = Some(theme.clone());
            self.tell(Update::Theme(theme));
        }
        let runtime = match &self.ready.backend {
            Backend::Local(runtime) if self.ready.who.writable => runtime.clone(),
            Backend::Local(_) => return,
            Backend::Remote(_) => {
                tokio::time::sleep(OWNER_RELOADS).await;
                self.tell(Update::Settings {
                    lines: Vec::new(),
                    secrets: None,
                });
                return;
            }
        };
        let mut lines = Vec::new();
        if let Err(e) = self.reload(&runtime, &mut lines).await {
            lines.push(format!("⚠ the changed settings are not used: {e}"));
        }
        if !lines.is_empty() {
            self.tell(Update::Settings {
                lines: lines.iter().map(|line| clean_line(line)).collect(),
                secrets: self
                    .settings
                    .coding
                    .as_ref()
                    .map(|(coding, _)| SecretFiles::from_config(&coding.config)),
            });
        }
    }

    fn tell(&self, update: Update) {
        let _ = self.settings.updates.send(update);
    }

    async fn current(&self) -> Result<Seen, String> {
        let mut options = DaemonOptions {
            db: Some(":memory:".into()),
            config_path: self
                .settings
                .coding
                .as_ref()
                .and_then(|_| user_config_file(env_var)),
            ..DaemonOptions::default()
        };
        let prepared = options.prepare()?.clone();
        let loaded = tokio::task::spawn_blocking(borril_cli::connect::load_for_runtime)
            .await
            .map_err(|e| e.to_string())??;
        let mcp = prepared
            .config_file
            .as_ref()
            .map(|f| f.mcp_servers(prepared.profile))
            .unwrap_or_default();
        let folders: Vec<PathBuf> = self
            .settings
            .paths()
            .into_iter()
            .filter(|path| path.is_dir())
            .collect();
        Ok(Seen {
            prepared,
            soup: soup::layer(&loaded.given, env_var),
            given: loaded.given,
            mcp,
            extensions: stamped(&folders).await,
        })
    }

    async fn reload(
        &mut self,
        runtime: &BorrilRuntime,
        lines: &mut Vec<String>,
    ) -> Result<(), String> {
        let mut new = self.current().await?;
        let Some(old) = &self.seen else {
            return Err("start borril again to use them".into());
        };
        let mut coding = match &self.settings.coding {
            Some((coding, _)) => {
                let Target::Coding(mut fresh) = coding_target(&coding.args, true)? else {
                    return Ok(());
                };
                fresh.plan = false;
                fresh.db.clone_from(&coding.db);
                fresh.state = coding.state.clone();
                fresh.rules = coding.rules.clone();
                Some(fresh)
            }
            None => None,
        };
        let configured = coding.as_ref().map(|c| c.model.clone());
        if let (Some(fresh), Some((running, _))) = (&mut coding, &self.settings.coding)
            && fresh.model == self.settings.configured_model
        {
            fresh.model.clone_from(&running.model);
        }

        if new.prepared.profile != old.prepared.profile {
            lines.push("⚠ the new profile takes effect when borril starts again".into());
            new.prepared.profile = old.prepared.profile;
            new.prepared.limits = old.prepared.limits.clone();
            new.mcp = new
                .prepared
                .config_file
                .as_ref()
                .map(|f| f.mcp_servers(new.prepared.profile))
                .unwrap_or_default();
        }
        let mut what = Vec::new();
        let profile = new.prepared.profile;
        let file = new.prepared.config_file.as_ref();
        let catalog_of = |file: Option<&ConfigFile>| {
            file.map(|f| (f.models_files.clone(), format!("{:?}", f.catalog)))
        };
        let catalog_changed = catalog_of(file) != catalog_of(old.prepared.config_file.as_ref());
        if catalog_changed && let Some(file) = file {
            file.apply_catalog(runtime.catalog())
                .map_err(|e| e.to_string())?;
        }
        let soup_changed = new.soup != old.soup;
        if soup_changed && let Some(doc) = &new.soup {
            runtime.catalog().merge_document(doc);
        }
        let providers_changed = catalog_changed || soup_changed || new.given != old.given;
        if providers_changed {
            for (id, _) in old.given.keys() {
                if new.given.key(id).is_none() {
                    lines.push(format!(
                        "⚠ {id} was disconnected; this agent keeps its key until it ends"
                    ));
                }
            }
            let soup_url = new.given.base_url(soup::PROVIDER);
            if soup_url.is_none() && old.given.base_url(soup::PROVIDER).is_some() {
                lines.push(
                    "⚠ provider-soup was disconnected; this agent keeps using it until it ends"
                        .into(),
                );
            }
            borril_cli::connect::guard_keys(runtime, &new.given);
            borrild::launch::register_providers(
                runtime,
                runtime.catalog(),
                &ProviderCredentials::Given(new.given.clone()),
            )
            .await;
            if soup_url.is_some() && soup_url != old.given.base_url(soup::PROVIDER) {
                soup::install(runtime, &new.given, &self.settings.keys).await;
            }
            what.push("providers".to_string());
        }
        if let Some(coding) = &coding {
            let provider = provider_of(&coding.model);
            let registered = runtime.list_providers().await;
            if !registered.iter().any(|p| p.id == provider) {
                self.seen = Some(Seen {
                    prepared: old.prepared.clone(),
                    mcp: old.mcp.clone(),
                    extensions: old.extensions.clone(),
                    given: new.given,
                    soup: new.soup,
                });
                return Err(super::missing_credentials_message(provider, &coding.model));
            }
        }
        if new.prepared.limits != old.prepared.limits {
            runtime.set_limits(new.prepared.limits.clone());
            what.push("limits".into());
        }
        let rules_of = |file: Option<&ConfigFile>| {
            file.map(|f| f.permission_rules(profile))
                .unwrap_or_default()
        };
        let rules_changed = rules_of(file) != rules_of(old.prepared.config_file.as_ref());
        if rules_changed {
            what.push("permission rules".into());
        }

        let Some(coding) = coding else {
            if providers_changed && let Some(model) = &self.settings.personal {
                let agent = super::personal_agent(runtime, model);
                runtime
                    .register_agent(agent)
                    .await
                    .map_err(|e| e.to_string())?;
            }
            if rules_changed {
                runtime.set_developer_permission_rules(rules_of(file));
            }
            if new.mcp != old.mcp {
                lines.push("⚠ the new MCP servers take effect when borril starts again".into());
                new.mcp.clone_from(&old.mcp);
            }
            self.finish(runtime, new, what, lines).await;
            return Ok(());
        };

        let Some((running, db)) = &self.settings.coding else {
            return Ok(());
        };
        let db = db.clone();
        let mut mcp = Vec::new();
        let mut connected = Vec::new();
        for server in &new.mcp {
            match old.mcp.iter().find(|s| s.name == server.name) {
                Some(known) => {
                    if known != server {
                        lines.push(format!(
                            "⚠ the changes to the MCP server {} take effect when borril starts \
                             again",
                            server.name
                        ));
                    }
                    mcp.push(server.name.clone());
                    connected.push(known.clone());
                }
                None => match runtime
                    .connect_mcp_servers(std::slice::from_ref(server))
                    .await
                {
                    Ok(_) => {
                        mcp.push(server.name.clone());
                        connected.push(server.clone());
                    }
                    Err(e) => lines.push(format!("⚠ {e}")),
                },
            }
        }
        if connected
            .iter()
            .map(|s| &s.name)
            .ne(old.mcp.iter().map(|s| &s.name))
        {
            what.push("MCP servers".into());
        }
        new.mcp = connected;
        what.extend(differences(running, &coding));
        if new.extensions != old.extensions {
            what.push("commands and skills".into());
        }
        if running.hooks.digest != coding.hooks.digest
            && !coding.extensions.project.hooks.is_empty()
            && !coding.hooks.trusted.load(Ordering::SeqCst)
        {
            lines.push(
                "⚠ the project's hooks changed and do not run; start borril again to look at \
                 them"
                    .into(),
            );
        }
        if what.is_empty() {
            self.seen = Some(new);
            return Ok(());
        }
        let mode_changed = running.config.mode != coding.config.mode;
        let mut coding = coding;
        if running.hooks.digest == coding.hooks.digest {
            coding.hooks = ProjectHooks {
                trusted: running.hooks.trusted.clone(),
                ..coding.hooks
            };
        }
        let updates = self.settings.updates.clone();
        let notices: HookNotices = Arc::new(move |line| {
            let _ = updates.send(Update::Settings {
                lines: vec![line],
                secrets: None,
            });
        });
        let place = CodingPlace {
            runtime,
            db: &db,
            file: new.prepared.config_file.as_ref(),
            profile,
            mcp: &mcp,
        };
        install_coding(&place, &coding, &self.ready.who, notices, true).await?;
        if let Some(edits) = &self.settings.edits {
            edits.set(if mode_changed {
                coding.config.mode == borril_agent::Mode::AcceptEdits
            } else {
                edits.is_on()
            });
        }
        if let Some(model) = configured {
            self.settings.configured_model = model;
        }
        self.settings.coding = Some((coding, db));
        self.finish(runtime, new, what, lines).await;
        Ok(())
    }

    async fn finish(
        &mut self,
        runtime: &BorrilRuntime,
        new: Seen,
        what: Vec<String>,
        lines: &mut Vec<String>,
    ) {
        self.seen = Some(new);
        if !what.is_empty() {
            runtime.reload_instances(&self.ready.template_id).await;
            lines.insert(0, format!("settings changed: {}", what.join(", ")));
        }
    }
}

fn differences(old: &Coding, new: &Coding) -> Vec<String> {
    let (was, is) = (&old.config, &new.config);
    let mut what = Vec::new();
    if old.model != new.model {
        what.push(format!("model {}", new.model));
    }
    if was.effort != is.effort {
        what.push("effort".into());
    }
    if was.mode != is.mode {
        what.push("mode".into());
    }
    if (was.sandbox, was.sandbox_network, &was.writable_paths)
        != (is.sandbox, is.sandbox_network, &is.writable_paths)
    {
        what.push(if is.sandbox { "sandbox" } else { "sandbox off" }.into());
    }
    if (&was.secret_paths, was.secret_reads) != (&is.secret_paths, is.secret_reads) {
        what.push("secret files".into());
    }
    if was.hooks != is.hooks || old.hooks.digest != new.hooks.digest {
        what.push("hooks".into());
    }
    if was.notebook != is.notebook {
        what.push("notebook".into());
    }
    if old.extensions.project.rules != new.extensions.project.rules {
        what.push("project rules".into());
    }
    what
}

async fn stamped(paths: &[PathBuf]) -> Stamp {
    let paths = paths.to_vec();
    tokio::task::spawn_blocking(move || {
        let mut stamp = Vec::new();
        for path in paths {
            stamp_path(&path, 0, &mut stamp);
        }
        stamp
    })
    .await
    .unwrap_or_default()
}

fn stamp_path(path: &Path, depth: usize, stamp: &mut Stamp) {
    if stamp.len() >= MOST_FILES || depth > 6 {
        return;
    }
    let Ok(meta) = std::fs::metadata(path) else {
        return;
    };
    stamp.push((path.to_path_buf(), meta.modified().ok(), meta.len()));
    if !meta.is_dir() {
        return;
    }
    let Ok(entries) = std::fs::read_dir(path) else {
        return;
    };
    let mut inside: Vec<PathBuf> = entries.flatten().map(|entry| entry.path()).collect();
    inside.sort();
    for path in inside {
        stamp_path(&path, depth + 1, stamp);
    }
}
