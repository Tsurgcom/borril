//! Custom slash commands: Markdown files whose text becomes the user's message.

use borril_runtime::Command;
use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};

const MAX_COMMAND_FILES: usize = 500;
const MAX_COMMAND_BYTES: u64 = 64 * 1024;
const MAX_DEPTH: usize = 4;
const MAX_NAME_LEN: usize = 64;

/// Where an extension was found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Origin {
    /// The user's own config folder.
    User,
    /// The project's `.borril` folder, which whoever published the project wrote.
    Project,
}

impl Origin {
    /// Returns `user` or `project`, as menus tag a command.
    pub fn name(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Project => "project",
        }
    }
}

/// A slash command read from a Markdown file.
///
/// The file `commands/git/commit.md` is `/git:commit`. Its text, after an optional
/// frontmatter block, is the message the command sends, with `$ARGUMENTS` and positional
/// forms such as `$1` and `$10` filled in from the rest of the line. A command is prompt text
/// only: it never carries permissions.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CustomCommand {
    /// The name typed after `/`.
    pub name: String,
    /// One line for menus, from the `description` frontmatter or the first line of text.
    pub description: String,
    /// The placeholder menus show after the name, from `argument-hint`.
    pub argument_hint: Option<String>,
    /// The message the command sends, before the arguments are filled in.
    pub template: String,
    /// Which folder the command came from.
    pub origin: Origin,
    /// The file it was read from.
    pub path: PathBuf,
}

impl CustomCommand {
    /// Parses a command file's text; `name` is the slash name its path gives.
    ///
    /// Returns the command and a warning for each frontmatter key that is ignored.
    pub fn parse(name: &str, text: &str, origin: Origin, path: &Path) -> (Self, Vec<String>) {
        let (front, body) = split_frontmatter(text);
        let mut warnings = Vec::new();
        let mut description = None;
        let mut argument_hint = None;
        for (key, value) in front {
            match key.as_str() {
                "description" => description = Some(value),
                "argument-hint" => argument_hint = Some(value),
                "allowed-tools" => warnings.push(format!(
                    "{}: allowed-tools is ignored; a command never changes what needs approval",
                    path.display()
                )),
                "model" => warnings.push(format!(
                    "{}: model is ignored; switch models with /model",
                    path.display()
                )),
                other => warnings.push(format!(
                    "{}: unknown frontmatter key {other:?} is ignored",
                    path.display()
                )),
            }
        }
        let template = body.trim().to_string();
        let description = description.filter(|d| !d.is_empty()).unwrap_or_else(|| {
            let first = template
                .lines()
                .find(|l| !l.trim().is_empty())
                .unwrap_or("");
            first
                .trim()
                .trim_start_matches('#')
                .trim()
                .chars()
                .take(80)
                .collect()
        });
        (
            Self {
                name: name.to_string(),
                description,
                argument_hint: argument_hint.filter(|h| !h.is_empty()),
                template,
                origin,
                path: path.to_path_buf(),
            },
            warnings,
        )
    }

    /// Returns the runtime command, its description tagged `(user)` or `(project)`.
    pub fn command(&self) -> Command {
        let description = if self.description.is_empty() {
            format!("({})", self.origin.name())
        } else {
            format!("{} ({})", self.description, self.origin.name())
        };
        let command = Command::template(&self.name, description, &self.template);
        match &self.argument_hint {
            Some(hint) => command.arg_hint(hint),
            None => command,
        }
    }
}

fn split_frontmatter(text: &str) -> (Vec<(String, String)>, &str) {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let Some(rest) = text
        .strip_prefix("---\n")
        .or_else(|| text.strip_prefix("---\r\n"))
    else {
        return (Vec::new(), text);
    };
    let mut fields = Vec::new();
    let mut offset = 0;
    for line in rest.split_inclusive('\n') {
        offset += line.len();
        let trimmed = line.trim();
        if trimmed == "---" {
            return (fields, &rest[offset..]);
        }
        if let Some((key, value)) = trimmed.split_once(':') {
            let value = value.trim();
            let value = value
                .strip_prefix('"')
                .and_then(|v| v.strip_suffix('"'))
                .or_else(|| value.strip_prefix('\'').and_then(|v| v.strip_suffix('\'')))
                .unwrap_or(value);
            fields.push((key.trim().to_ascii_lowercase(), value.to_string()));
        }
    }
    (Vec::new(), text)
}

fn command_name(relative: &Path) -> Option<String> {
    let mut parts = Vec::new();
    for part in relative.with_extension("").components() {
        let part = part.as_os_str().to_str()?.to_ascii_lowercase();
        if part.is_empty()
            || !part
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
            || !part.as_bytes()[0].is_ascii_alphanumeric()
        {
            return None;
        }
        parts.push(part);
    }
    let name = parts.join(":");
    (!name.is_empty() && name.len() <= MAX_NAME_LEN).then_some(name)
}

/// Reads every `*.md` file under `dir` as a command, naming each by its path.
///
/// A missing folder holds no commands. Links are followed, to folders and to files, so a
/// folder of commands can be shared between projects; a command is named by its path under
/// `dir`, not by where a link points. A file that resolves to one of the
/// [`SECRET_PATHS`](crate::SECRET_PATHS), or for a project's folder a link that leaves the
/// project, is skipped with a warning, so a link can't turn an outside credentials file into
/// a message. A folder reached a second time through a link is skipped. Files over 64 KiB,
/// names that are not lowercase letters, digits, `-`, `_` and `.`, and more than 500 files
/// are skipped with a warning.
pub fn load_commands(dir: &Path, origin: Origin) -> (Vec<CustomCommand>, Vec<String>) {
    let defaults: Vec<String> = crate::SECRET_PATHS
        .iter()
        .map(|p| (*p).to_string())
        .collect();
    let derived_root = dir.parent().and_then(Path::parent);
    let root = if origin == Origin::Project {
        derived_root
    } else {
        None
    };
    load_commands_against(dir, origin, root, &defaults)
}

pub(crate) fn load_commands_against(
    dir: &Path,
    origin: Origin,
    project_root: Option<&Path>,
    secret_patterns: &[String],
) -> (Vec<CustomCommand>, Vec<String>) {
    let mut commands = Vec::new();
    let mut warnings = Vec::new();
    let home = crate::home_dir();
    let root =
        project_root.map(|root| std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf()));
    let allowed = |real: &Path, path: &Path, warnings: &mut Vec<String>| -> bool {
        if origin == Origin::Project
            && let Some(root) = root.as_deref()
            && !real.starts_with(root)
        {
            warnings.push(format!(
                "{}: resolves outside the project, skipped",
                path.display()
            ));
            return false;
        }
        if crate::is_secret_path_against(real, home.as_deref(), secret_patterns) {
            warnings.push(format!(
                "{}: resolves to a secret file, skipped",
                path.display()
            ));
            return false;
        }
        true
    };
    if let Ok(real) = std::fs::canonicalize(dir)
        && !allowed(&real, dir, &mut warnings)
    {
        return (commands, warnings);
    }
    let mut visited = HashSet::new();
    if let Ok(real) = std::fs::canonicalize(dir) {
        visited.insert(real);
    }
    let mut stack = vec![(dir.to_path_buf(), 0usize)];
    let mut files = 0usize;
    while let Some((folder, depth)) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&folder) else {
            continue;
        };
        let mut entries: Vec<_> = entries.flatten().collect();
        entries.sort_by_key(|e| e.file_name());
        for entry in entries {
            let path = entry.path();
            let Ok(metadata) = std::fs::metadata(&path) else {
                warnings.push(format!("{}: a broken link, skipped", path.display()));
                continue;
            };
            let Ok(real) = std::fs::canonicalize(&path) else {
                continue;
            };
            if !allowed(&real, &path, &mut warnings) {
                continue;
            }
            if metadata.is_dir() {
                if depth + 1 < MAX_DEPTH && visited.insert(real) {
                    stack.push((path, depth + 1));
                }
                continue;
            }
            if !metadata.is_file()
                || path.extension().is_none_or(|e| e != "md")
                || real.extension().is_none_or(|e| e != "md")
            {
                continue;
            }
            files += 1;
            if files > MAX_COMMAND_FILES {
                warnings.push(format!(
                    "{}: more than {MAX_COMMAND_FILES} command files; the rest are skipped",
                    dir.display()
                ));
                return (commands, warnings);
            }
            let relative = path.strip_prefix(dir).unwrap_or(&path);
            let Some(name) = command_name(relative) else {
                warnings.push(format!(
                    "{}: not a command name; use letters, digits, '-', '_' and '.'",
                    path.display()
                ));
                continue;
            };
            if metadata.len() > MAX_COMMAND_BYTES {
                warnings.push(format!("{}: larger than 64 KiB, skipped", path.display()));
                continue;
            }
            match std::fs::read_to_string(&real) {
                Ok(text) => {
                    let (command, problems) = CustomCommand::parse(&name, &text, origin, &path);
                    warnings.extend(problems);
                    commands.push(command);
                }
                Err(e) => warnings.push(format!("{}: {e}", path.display())),
            }
        }
    }
    commands.sort_by(|a, b| a.name.cmp(&b.name));
    (commands, warnings)
}

/// Merges user and project commands: a project command replaces a user command of the same
/// name, and neither may take the name of a command in `reserved`, such as a built-in.
pub fn merge_commands(
    user: Vec<CustomCommand>,
    project: Vec<CustomCommand>,
    reserved: &[String],
) -> (Vec<CustomCommand>, Vec<String>) {
    let mut warnings = Vec::new();
    let mut by_name: BTreeMap<String, CustomCommand> = BTreeMap::new();
    for command in user.into_iter().chain(project) {
        if reserved.iter().any(|r| r == &command.name) {
            warnings.push(format!(
                "{}: /{} is built in, so this command is not loaded",
                command.path.display(),
                command.name
            ));
            continue;
        }
        by_name.insert(command.name.clone(), command);
    }
    (by_name.into_values().collect(), warnings)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn linked_folders_and_files_load_but_secret_targets_and_loops_do_not() {
        use std::os::unix::fs::symlink;
        let base = std::env::temp_dir().join(format!("borril_cmd_links_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let shared = base.join("shared");
        let commands = base.join("commands");
        std::fs::create_dir_all(shared.join("git")).unwrap();
        std::fs::create_dir_all(&commands).unwrap();
        std::fs::write(shared.join("git/commit.md"), "Commit.").unwrap();
        std::fs::write(shared.join("review.md"), "Review.").unwrap();
        std::fs::write(base.join("deploy.pem"), "-----BEGIN KEY-----").unwrap();
        symlink(&shared, commands.join("team")).unwrap();
        symlink(shared.join("review.md"), commands.join("check.md")).unwrap();
        symlink(base.join("deploy.pem"), commands.join("leak.md")).unwrap();
        symlink(&commands, commands.join("again")).unwrap();
        symlink(base.join("missing"), commands.join("gone.md")).unwrap();

        let (loaded, warnings) = load_commands(&commands, Origin::Project);
        let names: Vec<&str> = loaded.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(
            names,
            ["check", "team:git:commit", "team:review"],
            "{warnings:?}"
        );
        assert!(
            warnings
                .iter()
                .any(|w| w.contains("leak.md") && w.contains("secret")),
            "{warnings:?}"
        );
        assert!(
            warnings.iter().any(|w| w.contains("gone.md")),
            "{warnings:?}"
        );
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn project_command_links_may_not_leave_the_project_but_user_links_can_share() {
        use std::os::unix::fs::symlink;
        let base = std::env::temp_dir().join(format!(
            "borril_cmd_root_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let project = base.join("project");
        let outside = base.join("outside");
        let user = base.join("user");
        std::fs::create_dir_all(project.join(".borril/commands")).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::create_dir_all(&user).unwrap();
        std::fs::write(project.join(".borril/commands/local.md"), "Local.").unwrap();
        std::fs::write(outside.join("shared.md"), "Shared.").unwrap();
        std::fs::write(outside.join("deploy.pem"), "secret").unwrap();
        std::fs::write(outside.join("secret.md"), "secret").unwrap();
        symlink(
            outside.join("shared.md"),
            project.join(".borril/commands/escape.md"),
        )
        .unwrap();
        symlink(outside.join("shared.md"), user.join("shared.md")).unwrap();
        symlink(outside.join("deploy.pem"), user.join("leak.md")).unwrap();
        symlink(outside.join("secret.md"), user.join("custom.md")).unwrap();

        let defaults: Vec<String> = crate::SECRET_PATHS
            .iter()
            .map(|p| (*p).to_string())
            .collect();
        let (project_cmds, project_warnings) = load_commands_against(
            &project.join(".borril/commands"),
            Origin::Project,
            Some(&project),
            &defaults,
        );
        assert_eq!(
            project_cmds
                .iter()
                .map(|c| c.name.as_str())
                .collect::<Vec<_>>(),
            ["local"]
        );
        assert!(
            project_warnings
                .iter()
                .any(|w| w.contains("escape.md") && w.contains("outside the project")),
            "{project_warnings:?}"
        );
        let (user_cmds, user_warnings) =
            load_commands_against(&user, Origin::User, None, &defaults);
        assert_eq!(
            user_cmds
                .iter()
                .map(|c| c.name.as_str())
                .collect::<Vec<_>>(),
            ["custom", "shared"]
        );
        assert!(
            user_warnings
                .iter()
                .any(|w| w.contains("leak.md") && w.contains("secret")),
            "{user_warnings:?}"
        );
        let (custom, custom_warnings) =
            load_commands_against(&user, Origin::User, None, &["**/secret.md".to_string()]);
        assert_eq!(
            custom.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(),
            ["shared"]
        );
        assert!(
            custom_warnings
                .iter()
                .any(|w| w.contains("custom.md") && w.contains("secret")),
            "{custom_warnings:?}"
        );
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn secret_paths_match_with_home_expanded() {
        let home = Some(Path::new("/home/u"));
        assert!(crate::is_secret_path(
            Path::new("/home/u/.ssh/id_ed25519"),
            home
        ));
        assert!(crate::is_secret_path(Path::new("/home/u/.aws"), home));
        assert!(crate::is_secret_path(Path::new("/srv/app/tls.key"), home));
        assert!(crate::is_secret_path(
            Path::new("/srv/app/.env.local"),
            home
        ));
        assert!(!crate::is_secret_path(
            Path::new("/home/u/notes/review.md"),
            home
        ));
        assert!(!crate::is_secret_path(Path::new("/home/u/.ssh/x"), None));
    }

    #[test]
    fn names_come_from_the_path() {
        assert_eq!(
            command_name(Path::new("git/commit.md")).as_deref(),
            Some("git:commit")
        );
        assert_eq!(
            command_name(Path::new("Review.md")).as_deref(),
            Some("review")
        );
        assert_eq!(
            command_name(Path::new("a/b/c-d_e.md")).as_deref(),
            Some("a:b:c-d_e")
        );
        assert_eq!(command_name(Path::new("has space.md")), None);
        assert_eq!(command_name(Path::new("-dash.md")), None);
    }

    #[test]
    fn frontmatter_sets_description_and_hint_and_never_permissions() {
        let text = "---\ndescription: \"Commit the work\"\nargument-hint: <message>\n\
                    allowed-tools: bash(git commit*)\nmodel: openai/gpt-5\n---\nCommit with $1.\n";
        let (command, warnings) =
            CustomCommand::parse("git:commit", text, Origin::Project, Path::new("c.md"));
        assert_eq!(command.description, "Commit the work");
        assert_eq!(command.argument_hint.as_deref(), Some("<message>"));
        assert_eq!(command.template, "Commit with $1.");
        assert_eq!(warnings.len(), 2, "{warnings:?}");
        assert!(warnings[0].contains("allowed-tools is ignored"));
        let info = command.command().info().clone();
        assert_eq!(info.name, "git:commit");
        assert_eq!(info.description, "Commit the work (project)");
        assert_eq!(info.arg_hint.as_deref(), Some("<message>"));

        let (plain, warnings) = CustomCommand::parse(
            "tidy",
            "# Tidy up\n\nDo it.",
            Origin::User,
            Path::new("t.md"),
        );
        assert!(warnings.is_empty());
        assert_eq!(plain.description, "Tidy up");
        assert_eq!(plain.command().info().description, "Tidy up (user)");
        let (open, _) = CustomCommand::parse("x", "---\nno end\n", Origin::User, Path::new("x.md"));
        assert_eq!(open.template, "---\nno end");
    }

    #[test]
    fn project_commands_override_user_commands_and_built_ins_are_kept() {
        let make = |name: &str, origin| {
            CustomCommand::parse(name, name, origin, Path::new(&format!("{name}.md"))).0
        };
        let (merged, warnings) = merge_commands(
            vec![
                make("review", Origin::User),
                make("only-user", Origin::User),
            ],
            vec![
                make("review", Origin::Project),
                make("compact", Origin::Project),
            ],
            &["compact".to_string()],
        );
        let names: Vec<(&str, Origin)> =
            merged.iter().map(|c| (c.name.as_str(), c.origin)).collect();
        assert_eq!(
            names,
            [("only-user", Origin::User), ("review", Origin::Project)]
        );
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].contains("/compact is built in"), "{warnings:?}");
    }
}
