//! Custom slash commands: Markdown files whose text becomes the user's message.

use borril_runtime::Command;
use std::collections::BTreeMap;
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
/// frontmatter block, is the message the command sends, with `$ARGUMENTS` and `$1` to `$9`
/// filled in from the rest of the line. A command is prompt text only: it never carries
/// permissions.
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
/// A missing folder holds no commands. Links are not followed, so a link in a project's
/// folder can't turn a file outside it, such as a credentials file, into a message. Files
/// over 64 KiB, names that are not lowercase letters, digits, `-`, `_` and `.`, and more
/// than 500 files are skipped with a warning.
pub fn load_commands(dir: &Path, origin: Origin) -> (Vec<CustomCommand>, Vec<String>) {
    let mut commands = Vec::new();
    let mut warnings = Vec::new();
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
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if kind.is_symlink() {
                warnings.push(format!("{}: a link, not followed", path.display()));
                continue;
            }
            if kind.is_dir() {
                if depth + 1 < MAX_DEPTH {
                    stack.push((path, depth + 1));
                }
                continue;
            }
            if !kind.is_file() || path.extension().is_none_or(|e| e != "md") {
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
            if entry.metadata().is_ok_and(|m| m.len() > MAX_COMMAND_BYTES) {
                warnings.push(format!("{}: larger than 64 KiB, skipped", path.display()));
                continue;
            }
            match std::fs::read_to_string(&path) {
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
