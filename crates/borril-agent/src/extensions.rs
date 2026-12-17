//! The user's and the project's extensions: custom commands, skills, hooks and project
//! permission rules.
//!
//! The user's live in their config folder, `$XDG_CONFIG_HOME/borril` or
//! `~/.config/borril`; the project's in `<project root>/.borril`. Each has `commands/` and
//! `skills/`, and the project may have a `borril.toml` with hooks and rules that only
//! tighten. The project's folder is written by whoever published the project, so nothing in
//! it can loosen what needs approval, and its hooks run only once the user trusts them.

use crate::commands::{CustomCommand, Origin, load_commands_against, merge_commands};
use crate::hooks::{HookDef, parse_hooks};
use borril_runtime::skills::FileSkillCatalog;
use borril_runtime::{AgentDef, PermissionRule, RuleAction};
use serde_json::Value;
use std::path::{Path, PathBuf};

/// The folder in a project that holds its extensions.
pub const PROJECT_DIR: &str = ".borril";

/// The name of the config file in the user's folder and in a project's `.borril` folder.
pub const CONFIG_FILE: &str = "borril.toml";

/// Returns the user's borril config folder: `$XDG_CONFIG_HOME/borril`, else
/// `$HOME/.config/borril`, or `None` when neither variable is set.
pub fn user_config_dir(var: impl Fn(&str) -> Option<String>) -> Option<PathBuf> {
    let set = |name: &str| var(name).filter(|v| !v.trim().is_empty());
    set("XDG_CONFIG_HOME")
        .map(|dir| PathBuf::from(dir).join("borril"))
        .or_else(|| set("HOME").map(|home| PathBuf::from(home).join(".config").join("borril")))
}

/// Returns the config file the agent reads: the one `BORRIL_CONFIG` names, else
/// `borril.toml` in the user's config folder when it exists.
pub fn user_config_file(var: impl Fn(&str) -> Option<String>) -> Option<PathBuf> {
    if let Some(path) = var(borril_runtime::CONFIG_ENV).filter(|v| !v.trim().is_empty()) {
        return Some(PathBuf::from(path.trim()));
    }
    user_config_dir(var)
        .map(|dir| dir.join(CONFIG_FILE))
        .filter(|file| file.is_file())
}

/// What a project's `.borril/borril.toml` sets: hooks, and rules that deny or ask.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ProjectSettings {
    /// The file, when the project has one.
    pub path: Option<PathBuf>,
    /// The hooks of its `[[agent.hooks]]` list, which run only once the user trusts them.
    pub hooks: Vec<HookDef>,
    /// Its `deny` and `ask` rules.
    pub rules: Vec<PermissionRule>,
    /// Why each of its `allow` rules was ignored.
    pub refused: Vec<String>,
}

impl ProjectSettings {
    /// Parses a project's config file. Only `[agent] hooks` and `[permissions] rules` may be
    /// set; an `allow` rule is ignored and explained in [`refused`](Self::refused).
    ///
    /// # Errors
    ///
    /// Returns what is wrong, naming the file and the key: anything else the file sets, a
    /// bad hook or a rule that does not parse.
    pub fn parse(path: &Path, raw: &str) -> Result<Self, String> {
        let invalid = |detail: String| format!("{}: {detail}", path.display());
        let top: Value =
            toml::from_str(raw).map_err(|e| invalid(format!("not valid TOML: {e}")))?;
        let Value::Object(top) = top else {
            return Err(invalid("the file must be a table of settings".into()));
        };
        let mut out = Self {
            path: Some(path.to_path_buf()),
            ..Self::default()
        };
        for (key, value) in &top {
            match key.as_str() {
                "agent" => {
                    let table = value
                        .as_object()
                        .ok_or_else(|| invalid("agent must be a table".into()))?;
                    for (key, value) in table {
                        if key != "hooks" {
                            return Err(invalid(format!(
                                "a project file may not set 'agent.{key}'; only agent.hooks \
                                 and permissions.rules. Put other settings in your own config"
                            )));
                        }
                        out.hooks = parse_hooks(value).map_err(invalid)?;
                    }
                }
                "permissions" => {
                    let table = value
                        .as_object()
                        .ok_or_else(|| invalid("permissions must be a table".into()))?;
                    for (key, value) in table {
                        if key != "rules" {
                            return Err(invalid(format!(
                                "unknown key 'permissions.{key}'; expected 'rules'"
                            )));
                        }
                        let items = value.as_array().ok_or_else(|| {
                            invalid("permissions.rules must be a list of strings".into())
                        })?;
                        for item in items {
                            let text = item.as_str().ok_or_else(|| {
                                invalid("permissions.rules must be a list of strings".into())
                            })?;
                            let rule = PermissionRule::parse(text)
                                .map_err(|e| invalid(format!("permissions.rules: {e}")))?;
                            if rule.action == RuleAction::Allow {
                                out.refused.push(format!(
                                    "{}: the rule {text:?} allows calls, and a project's own \
                                     file may only deny or ask, so it is ignored; put allow \
                                     rules in your own config",
                                    path.display()
                                ));
                            } else {
                                out.rules.push(rule);
                            }
                        }
                    }
                }
                other => {
                    return Err(invalid(format!(
                        "a project file may not set '{other}'; only agent.hooks and \
                         permissions.rules"
                    )));
                }
            }
        }
        Ok(out)
    }

    /// Reads `.borril/borril.toml` under `root`, or returns the empty settings when there is
    /// none.
    ///
    /// # Errors
    ///
    /// Returns what [`parse`](Self::parse) returns, or why the file can't be read.
    pub fn load(root: &Path) -> Result<Self, String> {
        let path = root.join(PROJECT_DIR).join(CONFIG_FILE);
        let root_real = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
        let real = match std::fs::canonicalize(&path) {
            Ok(real) => real,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(e) => return Err(format!("{}: {e}", path.display())),
        };
        if !real.starts_with(&root_real) {
            return Err(format!(
                "{}: resolves outside the project, so it is not loaded",
                path.display()
            ));
        }
        match std::fs::read_to_string(&real) {
            Ok(raw) => Self::parse(&path, &raw),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(format!("{}: {e}", path.display())),
        }
    }
}

/// A folder of skills and where it came from.
#[derive(Clone, Debug)]
pub struct SkillFolder {
    /// The folder, which holds one `NAME/SKILL.md` per skill.
    pub path: PathBuf,
    /// Whose it is.
    pub origin: Origin,
    /// Its skills.
    pub catalog: FileSkillCatalog,
}

/// The extensions found for one project: commands, skills, project settings and what went
/// wrong reading them.
#[derive(Clone, Debug, Default)]
pub struct Extensions {
    /// Custom commands, project ones replacing user ones of the same name.
    pub commands: Vec<CustomCommand>,
    /// The skill folders found, the project's first.
    pub skills: Vec<SkillFolder>,
    /// The project's `.borril/borril.toml`.
    pub project: ProjectSettings,
    /// The extension folders that exist, for `borril doctor`.
    pub folders: Vec<PathBuf>,
    /// Problems that skipped something without stopping the agent.
    pub warnings: Vec<String>,
}

impl Extensions {
    /// Reads the extensions of the project at `root` and of the user's config folder
    /// `user_dir`, if any. Commands named as in `reserved`, such as the built-ins, are
    /// skipped with a warning.
    ///
    /// # Errors
    ///
    /// Returns the problem with the project's `.borril/borril.toml`, which stops the agent
    /// rather than run without the rules it sets.
    pub fn load(root: &Path, user_dir: Option<&Path>, reserved: &[String]) -> Result<Self, String> {
        let defaults: Vec<String> = crate::SECRET_PATHS
            .iter()
            .map(|p| (*p).to_string())
            .collect();
        Self::load_against(root, user_dir, reserved, &defaults)
    }

    /// Reads extensions like [`load`](Self::load), refusing links to files matching
    /// `secret_patterns` as well as the defaults, and refusing project links that leave the
    /// project.
    pub fn load_against(
        root: &Path,
        user_dir: Option<&Path>,
        reserved: &[String],
        secret_patterns: &[String],
    ) -> Result<Self, String> {
        let project_dir = root.join(PROJECT_DIR);
        let root_real = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
        let mut out = Self {
            project: ProjectSettings::load(root)?,
            ..Self::default()
        };
        out.warnings.extend(out.project.refused.iter().cloned());
        let found = |path: PathBuf, folders: &mut Vec<PathBuf>| {
            if path.is_dir() {
                folders.push(path);
            }
        };
        let mut sets = Vec::new();
        for (dir, origin) in [
            (user_dir.map(Path::to_path_buf), Origin::User),
            (Some(project_dir), Origin::Project),
        ] {
            let Some(dir) = dir else {
                sets.push(Vec::new());
                continue;
            };
            let commands_dir = dir.join("commands");
            found(commands_dir.clone(), &mut out.folders);
            let project_root = (origin == Origin::Project).then_some(root_real.as_path());
            let (commands, warnings) =
                load_commands_against(&commands_dir, origin, project_root, secret_patterns);
            out.warnings.extend(warnings);
            sets.push(commands);
            let skills_dir = dir.join("skills");
            if skills_dir.is_dir() {
                let home = crate::home_dir();
                let project_root = project_root.map(Path::to_path_buf);
                let allow = |path: &Path| {
                    if let Some(root) = project_root.as_deref()
                        && !path.starts_with(root)
                    {
                        return false;
                    }
                    !crate::is_secret_path_against(path, home.as_deref(), secret_patterns)
                };
                if let Ok(real) = std::fs::canonicalize(&skills_dir)
                    && !allow(&real)
                {
                    out.warnings.push(format!(
                        "{}: resolves outside the project or to a secret path, so skills are not loaded",
                        skills_dir.display()
                    ));
                    continue;
                }
                match FileSkillCatalog::discover_following_links(&skills_dir, &allow) {
                    Ok(catalog) => {
                        out.folders.push(skills_dir.clone());
                        out.skills.insert(
                            0,
                            SkillFolder {
                                path: skills_dir,
                                origin,
                                catalog,
                            },
                        );
                    }
                    Err(e) => out.warnings.push(format!("skills not loaded: {e}")),
                }
            }
        }
        let project = sets.pop().unwrap_or_default();
        let user = sets.pop().unwrap_or_default();
        let (commands, warnings) = merge_commands(user, project, reserved);
        out.commands = commands;
        out.warnings.extend(warnings);
        Ok(out)
    }

    /// Adds the skills to `agent`. A project skill replaces a user skill of the same name.
    ///
    /// # Errors
    ///
    /// Returns the error when a skill clashes with one the agent already has.
    pub fn with_skills(&self, mut agent: AgentDef) -> Result<AgentDef, String> {
        let mut seen: Vec<&str> = Vec::new();
        for folder in &self.skills {
            for name in folder.catalog.names() {
                if seen.contains(&name) {
                    continue;
                }
                agent = agent
                    .file_skill(&folder.catalog, name)
                    .map_err(|e| e.to_string())?;
                seen.push(name);
            }
        }
        Ok(agent)
    }

    /// Adds the commands to `agent`, except those named as in `taken`, such as the commands
    /// of the agent's plugins, which are skipped with a warning.
    pub fn with_commands(&self, mut agent: AgentDef, taken: &[String]) -> (AgentDef, Vec<String>) {
        let mut warnings = Vec::new();
        for command in &self.commands {
            if taken.contains(&command.name) {
                warnings.push(format!(
                    "{}: /{} is built in, so this command is not loaded",
                    command.path.display(),
                    command.name
                ));
                continue;
            }
            agent = agent.command(command.command());
        }
        (agent, warnings)
    }
}

/// Returns the developer rules the runtime applies: the project's `deny` and `ask` rules
/// first, so they win over the user's, then the user's own from their config, then
/// [`default_rules`](crate::default_rules).
///
/// Only the user's rules can let a floor command skip asking, because only an `allow` rule
/// does that and a project's file has none.
pub fn rules_with_project(
    project: &ProjectSettings,
    user: &[PermissionRule],
    config: &crate::AgentConfig,
) -> Vec<PermissionRule> {
    let mut rules: Vec<PermissionRule> = project
        .rules
        .iter()
        .filter(|r| r.action != RuleAction::Allow)
        .cloned()
        .collect();
    rules.extend(crate::developer_rules(user, config));
    rules
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "borril_ext_{name}_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write(path: &Path, text: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    #[test]
    fn the_user_folder_follows_xdg_then_home_and_borril_config_wins() {
        let vars = |pairs: &'static [(&'static str, &'static str)]| {
            move |name: &str| {
                pairs
                    .iter()
                    .find(|(k, _)| *k == name)
                    .map(|(_, v)| (*v).to_string())
            }
        };
        assert_eq!(
            user_config_dir(vars(&[("XDG_CONFIG_HOME", "/x"), ("HOME", "/h")])),
            Some(PathBuf::from("/x/borril"))
        );
        assert_eq!(
            user_config_dir(vars(&[("XDG_CONFIG_HOME", " "), ("HOME", "/h")])),
            Some(PathBuf::from("/h/.config/borril"))
        );
        assert_eq!(user_config_dir(vars(&[])), None);
        assert_eq!(
            user_config_file(vars(&[("BORRIL_CONFIG", "/etc/b.toml")])),
            Some(PathBuf::from("/etc/b.toml"))
        );
        assert_eq!(
            user_config_file(vars(&[("XDG_CONFIG_HOME", "/no/such/dir")])),
            None
        );
    }

    #[test]
    fn a_project_file_only_tightens() {
        let path = Path::new("/p/.borril/borril.toml");
        let settings = ProjectSettings::parse(
            path,
            r#"
[permissions]
rules = ["bash(git push*)", "bash(rm *)=deny", "web_fetch=ask"]

[[agent.hooks]]
event = "before_tool"
command = "true"
"#,
        )
        .unwrap();
        let rules: Vec<String> = settings.rules.iter().map(ToString::to_string).collect();
        assert_eq!(rules, ["bash(rm *)=deny", "web_fetch=ask"]);
        assert_eq!(settings.refused.len(), 1);
        assert!(
            settings.refused[0].contains("may only deny or ask"),
            "{:?}",
            settings.refused
        );
        assert_eq!(settings.hooks.len(), 1);
        for (bad, key) in [
            ("[agent]\nmode = \"allow-all\"", "agent.mode"),
            ("[agent]\nsandbox = false", "agent.sandbox"),
            ("[mcp.x]\ncommand = \"x\"", "'mcp'"),
            ("profile = \"production\"", "'profile'"),
            ("[permissions]\nallow = [\"bash\"]", "permissions.allow"),
        ] {
            let err = ProjectSettings::parse(path, bad).unwrap_err();
            assert!(err.contains(key), "{bad}: {err}");
        }
    }

    #[test]
    fn project_rules_come_first_and_never_allow() {
        let project = ProjectSettings::parse(
            Path::new("p"),
            "[permissions]\nrules = [\"bash(git *)=ask\"]",
        )
        .unwrap();
        let user = vec![PermissionRule::parse("bash(git push*)").unwrap()];
        let rules: Vec<String> =
            rules_with_project(&project, &user, &crate::AgentConfig::default())
                .iter()
                .map(ToString::to_string)
                .collect();
        assert_eq!(rules[0], "bash(git *)=ask");
        assert_eq!(rules[1], "bash(git push*)=allow");
    }

    #[test]
    fn extensions_load_from_both_folders_with_the_project_winning() {
        let root = temp("root");
        let user = temp("user");
        let skill = |dir: &Path, name: &str, text: &str| {
            write(
                &dir.join("skills").join(name).join("SKILL.md"),
                &format!("---\nname: {name}\ndescription: {text}\n---\n{text} body\n"),
            );
        };
        skill(&user, "style", "user style");
        skill(&user, "only-user", "user only");
        skill(&root.join(PROJECT_DIR), "style", "project style");
        write(&user.join("commands/review.md"), "User review");
        write(&user.join("commands/help.md"), "Shadow help");
        write(&root.join(".borril/commands/review.md"), "Project review");
        write(&root.join(".borril/commands/git/commit.md"), "Commit $1");
        let ext = Extensions::load(&root, Some(&user), &["help".to_string()]).unwrap();
        let commands: Vec<(&str, Origin)> = ext
            .commands
            .iter()
            .map(|c| (c.name.as_str(), c.origin))
            .collect();
        assert_eq!(
            commands,
            [("git:commit", Origin::Project), ("review", Origin::Project)]
        );
        assert!(ext.warnings.iter().any(|w| w.contains("/help is built in")));
        assert_eq!(ext.folders.len(), 4, "{:?}", ext.folders);
        let skills: Vec<(Origin, Vec<&str>)> = ext
            .skills
            .iter()
            .map(|f| (f.origin, f.catalog.names().collect()))
            .collect();
        assert_eq!(
            skills,
            [
                (Origin::Project, vec!["style"]),
                (Origin::User, vec!["only-user", "style"])
            ]
        );
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&user);
    }

    #[cfg(unix)]
    #[test]
    fn project_extension_links_stay_inside_the_project_and_respect_secret_paths() {
        use std::os::unix::fs::symlink;
        let base = temp("links");
        let root = base.join("root");
        let outside = base.join("outside");
        let user = base.join("user");
        write(&outside.join("shared.md"), "Outside command.");
        write(
            &outside.join("skills/shared/SKILL.md"),
            "---\nname: shared\ndescription: Shared skill\n---\nBody.\n",
        );
        write(&outside.join("secret.md"), "API_KEY=abc12345\n");
        write(
            &root.join("skills/local/SKILL.md"),
            "---\nname: local\ndescription: Local skill\n---\nBody.\n",
        );
        std::fs::create_dir_all(root.join(".borril/skills")).unwrap();
        std::fs::create_dir_all(user.join("skills")).unwrap();
        std::fs::create_dir_all(user.join("commands")).unwrap();
        symlink(
            outside.join("skills/shared"),
            root.join(".borril/skills/shared"),
        )
        .unwrap();
        symlink(outside.join("skills/shared"), user.join("skills/shared")).unwrap();
        symlink(outside.join("secret.md"), user.join("commands/leak.md")).unwrap();
        write(&root.join(".borril/borril.toml"), "[permissions]\n");
        let ext = Extensions::load(&root, Some(&user), &[]).unwrap();
        assert!(
            ext.skills
                .iter()
                .all(|folder| folder.origin != Origin::Project
                    || !folder.catalog.names().any(|name| name == "shared")),
            "project skill link outside must be refused: {:?}",
            ext.warnings
        );
        assert!(
            ext.skills.iter().any(|folder| folder.origin == Origin::User
                && folder.catalog.names().any(|name| name == "shared")),
            "user skill link can share: {:?}",
            ext.warnings
        );
        let custom = vec!["**/secret.md".to_string()];
        let ext = Extensions::load_against(&root, Some(&user), &[], &custom).unwrap();
        assert!(
            ext.commands.iter().all(|c| c.name != "leak"),
            "configured secret path must be refused: {:?}",
            ext.warnings
        );
        assert!(
            ext.warnings
                .iter()
                .any(|w| w.contains("leak.md") && w.contains("secret")),
            "{:?}",
            ext.warnings
        );
        let secret_root = base.join("secret_root");
        std::fs::create_dir_all(secret_root.join(".borril")).unwrap();
        symlink(
            outside.join("secret.md"),
            secret_root.join(".borril/borril.toml"),
        )
        .unwrap();
        assert!(ProjectSettings::load(&secret_root).is_err());
        let _ = std::fs::remove_dir_all(&base);
    }
}
