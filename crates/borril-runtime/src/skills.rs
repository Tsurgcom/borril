use crate::{ActorContext, ToolHandler};
use async_trait::async_trait;
use borril_kernel::{ConcurrencyClass, SkillSummary, ToolExecutionOutcome, ToolSpec, TrustLevel};
use cap_std::ambient_authority;
use cap_std::fs::Dir;
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::Arc;

const MAX_SKILLS: usize = 128;
const MAX_SKILL_BYTES: usize = 16 * 1024;
const MAX_RESOURCE_BYTES: usize = 64 * 1024;
const MAX_CATALOG_BYTES: usize = 8 * 1024 * 1024;
const MAX_SCANNED_ENTRIES: usize = 8192;
const MAX_RESOURCE_FILES: usize = 64;
const MAX_RESOURCE_DEPTH: usize = 4;
const RESOURCE_PAGE_BYTES: usize = 4 * 1024;
pub(crate) const RESOURCE_TOOL_NAME: &str = "read_skill_resource";

/// Text resources of one skill, keyed by skill-relative path.
pub type Resources = BTreeMap<String, Arc<str>>;
/// Text resources per skill ID, served to the model by `read_skill_resource`.
pub type SkillResources = BTreeMap<String, Resources>;

const RESOURCE_HINT: &str = "\n\nFor listed paths, use `read_skill_resource` with this skill ID. Omit the path to list available text resources.";

#[derive(Default)]
struct DiscoveryBudget {
    bytes: usize,
    entries: usize,
}

#[derive(Debug, thiserror::Error)]
pub enum FileSkillError {
    #[error("cannot read skill files at {path}: {source}")]
    Io { path: PathBuf, source: io::Error },
    #[error("invalid skill at {path}: {message}")]
    Invalid { path: PathBuf, message: String },
    #[error("file skill '{0}' was not found in the catalog")]
    Missing(String),
    #[error("skill '{0}' is already configured for this agent")]
    Duplicate(String),
}

#[derive(Clone, Debug, Default)]
pub struct FileSkillCatalog {
    skills: BTreeMap<String, FileSkill>,
}

#[derive(Clone, Debug)]
struct FileSkill {
    summary: SkillSummary,
    resources: Resources,
}

#[derive(Deserialize)]
struct Frontmatter {
    name: String,
    description: String,
}

impl FileSkillCatalog {
    pub fn discover(root: impl AsRef<Path>) -> Result<Self, FileSkillError> {
        let root = root.as_ref();
        let dir =
            Dir::open_ambient_dir(root, ambient_authority()).map_err(|err| io_error(root, err))?;
        let mut catalog = Self::default();
        let mut budget = DiscoveryBudget::default();
        for entry in sorted_entries(&dir, root, &mut budget)? {
            let child_path = root.join(entry.file_name());
            if !entry
                .file_type()
                .map_err(|err| io_error(&child_path, err))?
                .is_dir()
            {
                continue;
            }
            let child = dir
                .open_dir(entry.file_name())
                .map_err(|err| io_error(&child_path, err))?;
            let file_path = child_path.join("SKILL.md");
            let metadata = match child.symlink_metadata("SKILL.md") {
                Ok(metadata) => metadata,
                Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
                Err(err) => return Err(io_error(&file_path, err)),
            };
            if !metadata.is_file() {
                return Err(invalid(&file_path, "SKILL.md must be a regular file"));
            }
            if catalog.skills.len() >= MAX_SKILLS {
                return Err(invalid(
                    root,
                    format!("catalog has more than {MAX_SKILLS} skills"),
                ));
            }
            let source = read_text(&child, "SKILL.md", &file_path, MAX_SKILL_BYTES)?;
            let mut summary = parse_skill(&source, &file_path)?;
            account_bytes(root, &mut budget, source.len())?;
            let mut resources = Resources::new();
            for folder in ["assets", "references"] {
                let path = child_path.join(folder);
                match child.symlink_metadata(folder) {
                    Ok(metadata) if metadata.is_dir() => {
                        let subdir = child.open_dir(folder).map_err(|err| io_error(&path, err))?;
                        read_resources(&subdir, &path, folder, 1, &mut resources, &mut budget)?;
                    }
                    Ok(_) => {
                        return Err(invalid(
                            &path,
                            "resource directory must be a real directory",
                        ));
                    }
                    Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                    Err(err) => return Err(io_error(&path, err)),
                }
            }
            if !resources.is_empty() {
                add_resource_hint(&mut summary);
            }
            catalog
                .skills
                .insert(summary.id.clone(), FileSkill { summary, resources });
        }
        Ok(catalog)
    }

    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.skills.keys().map(String::as_str)
    }

    pub fn summary(&self, name: &str) -> Option<&SkillSummary> {
        self.skills.get(name).map(|skill| &skill.summary)
    }

    /// Returns the text resources of a skill in the catalog.
    pub fn resources(&self, name: &str) -> Option<&Resources> {
        self.skills.get(name).map(|skill| &skill.resources)
    }
}

fn parse_skill(source: &str, path: &Path) -> Result<SkillSummary, FileSkillError> {
    let source = source.strip_prefix('\u{feff}').unwrap_or(source);
    let mut lines = source.split_inclusive('\n');
    let is_delimiter = |line: &str| line.trim_end_matches(['\n', '\r']) == "---";
    let Some(first) = lines.next().filter(|line| is_delimiter(line)) else {
        return Err(invalid(path, "expected YAML frontmatter starting with ---"));
    };
    let mut position = first.len();
    let mut closing = None;
    for line in lines {
        if is_delimiter(line) {
            closing = Some((position, position + line.len()));
            break;
        }
        position += line.len();
    }
    let (end, body_start) =
        closing.ok_or_else(|| invalid(path, "missing closing frontmatter delimiter"))?;
    let mut parser_options = serde_saphyr::Options::default();
    let mut budget = serde_saphyr::budget::Budget::default();
    budget.max_anchors = 0;
    budget.max_aliases = 0;
    budget.max_events = 1024;
    budget.flow_nesting_limit = 16;
    parser_options.budget = Some(budget);
    let metadata: Frontmatter =
        serde_saphyr::from_str_with_options(&source[first.len()..end], parser_options)
            .map_err(|err| invalid(path, format!("invalid YAML frontmatter: {err}")))?;
    let name = metadata.name;
    let directory = path
        .parent()
        .and_then(Path::file_name)
        .and_then(|value| value.to_str());
    if name.is_empty()
        || name.len() > 64
        || name.starts_with('-')
        || name.ends_with('-')
        || name.contains("--")
        || !name
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
        || directory != Some(name.as_str())
    {
        return Err(invalid(
            path,
            "name must match its directory and be a lowercase hyphenated identifier of at most 64 characters",
        ));
    }
    let summary = metadata
        .description
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if summary.is_empty() || metadata.description.trim().chars().count() > 1024 {
        return Err(invalid(path, "description must contain 1–1024 characters"));
    }
    let body = source[body_start..].trim();
    if body.is_empty() {
        return Err(invalid(path, "skill instructions are empty"));
    }
    Ok(SkillSummary {
        id: name,
        summary: borril_kernel::mask_text(&summary),
        body_md: Some(borril_kernel::mask_text(body)),
    })
}

fn sorted_entries(
    dir: &Dir,
    path: &Path,
    budget: &mut DiscoveryBudget,
) -> Result<Vec<cap_std::fs::DirEntry>, FileSkillError> {
    let mut entries = Vec::new();
    for entry in dir.entries().map_err(|err| io_error(path, err))? {
        budget.entries += 1;
        if budget.entries > MAX_SCANNED_ENTRIES {
            return Err(invalid(
                path,
                format!("catalog scan exceeds {MAX_SCANNED_ENTRIES} entries"),
            ));
        }
        if entries.len() >= 1024 {
            return Err(invalid(path, "directory has more than 1024 entries"));
        }
        entries.push(entry.map_err(|err| io_error(path, err))?);
    }
    entries.sort_by_key(|entry| entry.file_name());
    Ok(entries)
}

fn read_resources(
    dir: &Dir,
    path: &Path,
    prefix: &str,
    depth: usize,
    resources: &mut Resources,
    budget: &mut DiscoveryBudget,
) -> Result<(), FileSkillError> {
    for entry in sorted_entries(dir, path, budget)? {
        let name = entry.file_name();
        let entry_path = path.join(&name);
        let Some(label) = name.to_str().filter(|name| {
            !name.starts_with('.')
                && !name.contains(['\\', '`'])
                && !name.chars().any(char::is_control)
        }) else {
            continue;
        };
        let relative = format!("{prefix}/{label}");
        let ty = entry
            .file_type()
            .map_err(|err| io_error(&entry_path, err))?;
        if ty.is_symlink() {
            return Err(invalid(
                &entry_path,
                "symlinked skill resources are not supported",
            ));
        }
        if ty.is_dir() {
            if depth >= MAX_RESOURCE_DEPTH {
                return Err(invalid(
                    &entry_path,
                    "skill resource directory nesting is too deep",
                ));
            }
            let nested = dir
                .open_dir(&name)
                .map_err(|err| io_error(&entry_path, err))?;
            read_resources(
                &nested,
                &entry_path,
                &relative,
                depth + 1,
                resources,
                budget,
            )?;
        } else if ty.is_file()
            && entry_path
                .extension()
                .and_then(|extension| extension.to_str())
                .is_some_and(|extension| {
                    matches!(
                        extension.to_ascii_lowercase().as_str(),
                        "md" | "txt" | "json" | "yaml" | "yml" | "toml" | "csv" | "tsv" | "xml"
                    )
                })
        {
            if resources.len() >= MAX_RESOURCE_FILES {
                return Err(invalid(
                    &entry_path,
                    format!("skill has more than {MAX_RESOURCE_FILES} resources"),
                ));
            }
            if relative.len() > 220 || relative.contains('"') {
                return Err(invalid(
                    &entry_path,
                    "resource path must be at most 220 bytes and contain no double quotes",
                ));
            }
            let content = read_text(dir, &name, &entry_path, MAX_RESOURCE_BYTES)?;
            account_bytes(path, budget, content.len())?;
            resources.insert(relative, Arc::from(content));
        }
    }
    Ok(())
}

/// Tells the model how to read a skill's resources, by appending a note to its instructions.
///
/// Call it once for a skill that has resources. File skills get the note when they are
/// discovered.
pub fn add_resource_hint(skill: &mut SkillSummary) {
    if let Some(body) = skill.body_md.as_mut()
        && !body.ends_with(RESOURCE_HINT)
    {
        body.push_str(RESOURCE_HINT);
    }
}

/// Checks text resources sent for a skill and converts them for the runtime.
///
/// Paths are relative, use `/` between parts, have at most five parts, none of them empty,
/// `.`, `..` or starting with `.`, and are at most 220 bytes without double quotes,
/// backslashes, backticks or control characters. The size limits match file skills.
///
/// # Errors
///
/// Returns [`FileSkillError::Invalid`] when a path or the total size breaks these rules.
pub fn skill_resources_from_text(
    skill_id: &str,
    files: impl IntoIterator<Item = (String, String)>,
) -> Result<Resources, FileSkillError> {
    let origin = Path::new(skill_id);
    let mut resources = Resources::new();
    let mut total = 0usize;
    for (path, content) in files {
        if resources.len() >= MAX_RESOURCE_FILES {
            return Err(invalid(
                origin,
                format!("skill has more than {MAX_RESOURCE_FILES} resources"),
            ));
        }
        let parts: Vec<&str> = path.split('/').collect();
        let bad_part = |part: &&str| {
            part.is_empty()
                || part.starts_with('.')
                || part.contains(['\\', '`', '"'])
                || part.chars().any(char::is_control)
        };
        if path.len() > 220 || parts.len() > MAX_RESOURCE_DEPTH + 1 || parts.iter().any(bad_part) {
            return Err(invalid(
                origin,
                format!(
                    "resource path '{}' is not a valid relative path",
                    path.escape_debug()
                ),
            ));
        }
        if content.len() > MAX_RESOURCE_BYTES {
            return Err(invalid(
                origin,
                format!("resource '{path}' exceeds {MAX_RESOURCE_BYTES} bytes"),
            ));
        }
        total += content.len();
        if total > MAX_CATALOG_BYTES {
            return Err(invalid(
                origin,
                format!("resources exceed {MAX_CATALOG_BYTES} bytes"),
            ));
        }
        resources.insert(path, Arc::from(content));
    }
    Ok(resources)
}

fn account_bytes(
    path: &Path,
    budget: &mut DiscoveryBudget,
    count: usize,
) -> Result<(), FileSkillError> {
    budget.bytes += count;
    if budget.bytes > MAX_CATALOG_BYTES {
        return Err(invalid(
            path,
            format!("catalog exceeds {MAX_CATALOG_BYTES} bytes"),
        ));
    }
    Ok(())
}

fn read_text(
    dir: &Dir,
    name: impl AsRef<Path>,
    path: &Path,
    max_bytes: usize,
) -> Result<String, FileSkillError> {
    let file = dir.open(name).map_err(|err| io_error(path, err))?;
    if !file
        .metadata()
        .map_err(|err| io_error(path, err))?
        .is_file()
    {
        return Err(invalid(path, "expected a regular file"));
    }
    let mut bytes = Vec::new();
    file.take(max_bytes as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|err| io_error(path, err))?;
    if bytes.len() > max_bytes {
        return Err(invalid(path, format!("file exceeds {max_bytes} bytes")));
    }
    String::from_utf8(bytes).map_err(|_| invalid(path, "skill files must be UTF-8 text"))
}

fn io_error(path: &Path, source: io::Error) -> FileSkillError {
    FileSkillError::Io {
        path: path.into(),
        source,
    }
}

fn invalid(path: &Path, message: impl Into<String>) -> FileSkillError {
    FileSkillError::Invalid {
        path: path.into(),
        message: message.into(),
    }
}

pub(crate) struct SkillResourceHandler(pub(crate) SkillResources);

impl SkillResourceHandler {
    pub(crate) fn spec() -> ToolSpec {
        ToolSpec {
            name: RESOURCE_TOOL_NAME.into(),
            description: "Read a listed text resource from a skill granted to this agent. Results are paginated by UTF-8 byte offset.".into(),
            params_schema: json!({
                "type": "object",
                "properties": {
                    "skill_id": {"type": "string"},
                    "path": {"type": "string", "description": "Exact skill-relative path. Omit to list available text resources."},
                    "byte_offset": {"type": "integer", "minimum": 0, "description": "Optional next_offset from the previous result."}
                },
                "required": ["skill_id"],
                "additionalProperties": false
            }),
            concurrency: ConcurrencyClass::ReadOnlyParallel,
            trust: TrustLevel::UntrustedExternal,
            deferred: false,
        }
    }
}

#[async_trait]
impl ToolHandler for SkillResourceHandler {
    async fn execute(
        &self,
        _ctx: &ActorContext,
        args: Value,
        _approved: bool,
    ) -> ToolExecutionOutcome {
        let skill_id = args.get("skill_id").and_then(Value::as_str).unwrap_or("");
        let Some(resources) = self.0.get(skill_id) else {
            return ToolExecutionOutcome::Error {
                message: "resource is not available on this template".into(),
            };
        };
        let Some(path) = args.get("path").and_then(Value::as_str) else {
            return resource_result(
                json!({"skill_id": skill_id, "paths": resources.keys().collect::<Vec<_>>() }),
            );
        };
        let Some(resource) = resources.get(path) else {
            return ToolExecutionOutcome::Error {
                message: "resource is not available on this template".into(),
            };
        };
        let start = args.get("byte_offset").and_then(Value::as_u64).unwrap_or(0);
        let Ok(start) = usize::try_from(start) else {
            return ToolExecutionOutcome::Error {
                message: "byte offset is out of range".into(),
            };
        };
        if !resource.is_char_boundary(start) {
            return ToolExecutionOutcome::Error {
                message: "byte offset must be a UTF-8 boundary within the resource".into(),
            };
        }
        let mut end = start
            .saturating_add(RESOURCE_PAGE_BYTES)
            .min(resource.len());
        while !resource.is_char_boundary(end) {
            end -= 1;
        }
        resource_result(json!({
            "skill_id": skill_id, "path": path, "content": &resource[start..end],
            "next_offset": (end < resource.len()).then_some(end)
        }))
    }
}

fn resource_result(content: Value) -> ToolExecutionOutcome {
    ToolExecutionOutcome::Ok {
        details: None,
        raw_byte_len: content.to_string().len(),
        content,
        profile_patch: None,
        trust: TrustLevel::Trusted,
    }
}
