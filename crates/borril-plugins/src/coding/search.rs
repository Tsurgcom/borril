use super::files::{MAX_ENTRIES, looks_binary, masked_lines};
use super::paths::Project;
use borril_runtime::ToolError;
use globset::{GlobBuilder, GlobMatcher};
use ignore::WalkBuilder;
use regex::RegexBuilder;
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

const DEFAULT_GREP_RESULTS: usize = 250;
const MAX_GREP_RESULTS: usize = 2000;
const MAX_MATCH_LINE_CHARS: usize = 500;
const MAX_CONTEXT: usize = 10;
const MAX_GREP_FILE_BYTES: u64 = 16 * 1024 * 1024;
const MAX_NAMED_FILES: usize = 20;
const SNIFFED_BYTES: u64 = 8192;
pub(crate) const MAX_GLOB_TIME: Duration = Duration::from_secs(20);

pub(crate) fn walker(base: &Path, include_ignored: bool) -> WalkBuilder {
    let mut builder = WalkBuilder::new(base);
    builder
        .hidden(false)
        .git_ignore(!include_ignored)
        .git_global(!include_ignored)
        .git_exclude(!include_ignored)
        .ignore(!include_ignored)
        .parents(true)
        .require_git(false)
        .follow_links(false)
        .filter_entry(|entry| entry.file_name() != ".git");
    builder
}

fn static_glob_prefix(pattern: &str) -> Option<PathBuf> {
    let mut prefix = PathBuf::new();
    for segment in pattern.split('/') {
        if segment.is_empty() || segment == "." {
            continue;
        }
        if segment == ".." || segment.contains(['*', '?', '[', ']', '{', '}']) {
            break;
        }
        prefix.push(segment);
    }
    (!prefix.as_os_str().is_empty()).then_some(prefix)
}

fn matcher(pattern: &str) -> Result<GlobMatcher, ToolError> {
    GlobBuilder::new(pattern)
        .literal_separator(pattern.contains('/'))
        .build()
        .map(|g| g.compile_matcher())
        .map_err(|e| ToolError::model(format!("invalid glob '{pattern}': {e}")))
}

fn relative<'a>(base: &Path, path: &'a Path) -> &'a Path {
    path.strip_prefix(base).unwrap_or(path)
}

fn glob_matches(glob: &GlobMatcher, base: &Path, path: &Path) -> bool {
    glob.is_match(relative(base, path)) || path.file_name().is_some_and(|n| glob.is_match(n))
}

pub(crate) const PROTECTED_NOTE: &str = "These files hold secrets. Where reading them is \
     allowed, read and grep show each secret value as ***; otherwise reading them is refused or \
     needs a person's approval. bash refuses commands that print them unless a person approved \
     the command.";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Access {
    Plain,
    Masked,
    Skipped,
}

pub(crate) fn glob(
    project: &Project,
    pattern: &str,
    raw: Option<&str>,
    include_ignored: bool,
    protected: &dyn Fn(&Path) -> bool,
    limit: Duration,
) -> Result<Value, ToolError> {
    let resolved = project.resolve(raw.unwrap_or("."))?;
    let base = &resolved.real;
    if !base.is_dir() {
        return Err(ToolError::model(format!(
            "{} is not a directory",
            project.show(base)
        )));
    }
    let glob = matcher(pattern)?;
    let started = Instant::now();
    let mut stopped = false;
    let mut found: Vec<(SystemTime, PathBuf)> = Vec::new();
    for entry in walker(base, include_ignored).build() {
        if started.elapsed() >= limit {
            stopped = true;
            break;
        }
        let Ok(entry) = entry else { continue };
        if !entry
            .file_type()
            .is_some_and(|t| t.is_file() || t.is_symlink())
        {
            continue;
        }
        if !glob_matches(&glob, base, entry.path()) {
            continue;
        }
        let modified = entry
            .metadata()
            .ok()
            .and_then(|m| m.modified().ok())
            .unwrap_or(SystemTime::UNIX_EPOCH);
        found.push((modified, entry.into_path()));
    }
    found.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    let truncated = stopped || found.len() > MAX_ENTRIES;
    found.truncate(MAX_ENTRIES);
    let files: Vec<String> = found.iter().map(|(_, p)| project.show(p)).collect();
    let mut result = json!({ "files": files, "truncated": truncated });
    if found.is_empty() && !include_ignored && !stopped {
        let probe_root = static_glob_prefix(pattern)
            .map(|prefix| base.join(prefix))
            .filter(|candidate| candidate.exists())
            .or_else(|| {
                raw.filter(|p| !p.is_empty() && *p != ".")
                    .map(|_| base.clone())
            });
        if let Some(probe) = probe_root {
            let has_ignored = walker(&probe, true)
                .build()
                .take_while(|_| started.elapsed() < limit)
                .filter_map(Result::ok)
                .any(|e| {
                    e.file_type().is_some_and(|t| t.is_file() || t.is_symlink())
                        && glob_matches(&glob, base, e.path())
                });
            if has_ignored {
                result["ignored_hint"] = json!(
                    "Matched files are excluded by .gitignore/.ignore; pass include_ignored: true to include them."
                );
            }
        }
    }
    let marked: Vec<String> = found
        .iter()
        .filter(|(_, p)| protected(p))
        .map(|(_, p)| project.show(p))
        .collect();
    if !marked.is_empty() {
        result["protected"] = json!(marked);
        result["protected_note"] = json!(PROTECTED_NOTE);
    }
    Ok(result)
}

/// How grep reports what it found.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub(crate) enum OutputMode {
    /// The paths of files with at least one match. The default.
    #[default]
    FilesWithMatches,
    /// Matching lines as `path:line:text`, with context lines as `path-line-text`.
    Content,
    /// The number of matching lines per file, as `path:count`.
    Count,
}

pub(crate) struct GrepQuery<'a> {
    pub(crate) pattern: &'a str,
    pub(crate) path: Option<&'a str>,
    pub(crate) glob: Option<&'a str>,
    pub(crate) mode: OutputMode,
    pub(crate) case_insensitive: bool,
    pub(crate) include_ignored: bool,
    pub(crate) context: usize,
    pub(crate) max_results: Option<usize>,
    pub(crate) max_per_file: Option<usize>,
    pub(crate) access: &'a (dyn Fn(&Path) -> Access + Sync),
    pub(crate) known: &'a [String],
}

fn text_file(path: &Path) -> bool {
    let mut start = Vec::new();
    File::open(path)
        .and_then(|file| file.take(SNIFFED_BYTES).read_to_end(&mut start))
        .is_ok_and(|_| !looks_binary(&start))
}

pub(crate) fn grep(project: &Project, query: &GrepQuery<'_>) -> Result<Value, ToolError> {
    let regex = RegexBuilder::new(query.pattern)
        .case_insensitive(query.case_insensitive)
        .size_limit(10 * (1 << 20))
        .build()
        .map_err(|e| ToolError::model(format!("invalid regex: {e}")))?;
    let filter = query.glob.map(matcher).transpose()?;
    let resolved = project.resolve(query.path.unwrap_or("."))?;
    let base = resolved.real;
    let limit = query
        .max_results
        .unwrap_or(DEFAULT_GREP_RESULTS)
        .clamp(1, MAX_GREP_RESULTS);
    let context = query.context.min(MAX_CONTEXT);
    let files: Vec<PathBuf> = if base.is_file() {
        vec![base.clone()]
    } else {
        let mut files: Vec<PathBuf> = walker(&base, query.include_ignored)
            .build()
            .filter_map(Result::ok)
            .filter(|e| e.file_type().is_some_and(|t| t.is_file()))
            .filter(|e| {
                filter
                    .as_ref()
                    .is_none_or(|g| glob_matches(g, &base, e.path()))
            })
            .map(ignore::DirEntry::into_path)
            .collect();
        files.sort();
        files
    };
    let searched_files = files.len();
    let mut results: Vec<String> = Vec::new();
    let mut paths: Vec<String> = Vec::new();
    let mut truncated = false;
    let mut matched_files = 0usize;
    let mut skipped = 0usize;
    let mut too_large: Vec<PathBuf> = Vec::new();
    let mut capped: Vec<String> = Vec::new();
    'files: for file in files {
        let access = (query.access)(&file);
        if access == Access::Skipped {
            skipped += 1;
            continue;
        }
        let Ok(meta) = std::fs::metadata(&file) else {
            continue;
        };
        if meta.len() > MAX_GREP_FILE_BYTES {
            if text_file(&file) {
                too_large.push(file);
            }
            continue;
        }
        let Ok(bytes) = std::fs::read(&file) else {
            continue;
        };
        if looks_binary(&bytes) {
            continue;
        }
        let text = String::from_utf8_lossy(&bytes);
        let lines = masked_lines(&file, access == Access::Masked, query.known, &text);
        let hits: Vec<usize> = lines
            .iter()
            .enumerate()
            .filter(|(_, line)| regex.is_match(line))
            .map(|(i, _)| i)
            .collect();
        if hits.is_empty() {
            continue;
        }
        if results.len() >= limit {
            truncated = true;
            break 'files;
        }
        matched_files += 1;
        let shown = project.show(&file);
        match query.mode {
            OutputMode::FilesWithMatches => results.push(shown),
            OutputMode::Count => results.push(format!("{shown}:{}", hits.len())),
            OutputMode::Content => {
                paths.push(shown.clone());
                let kept = query.max_per_file.map_or(hits.len(), |max| max.max(1));
                let end = hits.get(kept).copied().unwrap_or(lines.len());
                if kept < hits.len() {
                    capped.push(format!("{shown}:{}", hits.len()));
                }
                let mut printed_to = 0usize;
                for &hit in hits.iter().take(kept) {
                    let from = hit.saturating_sub(context).max(printed_to);
                    let to = (hit + context + 1).min(end);
                    if from > printed_to && printed_to > 0 && context > 0 {
                        if results.len() >= limit {
                            truncated = true;
                            break 'files;
                        }
                        results.push("--".into());
                    }
                    for (i, line) in lines.iter().enumerate().take(to).skip(from) {
                        if results.len() >= limit {
                            truncated = true;
                            break 'files;
                        }
                        let sep = if i == hit || regex.is_match(line) {
                            ':'
                        } else {
                            '-'
                        };
                        let line: String = if line.chars().count() > MAX_MATCH_LINE_CHARS {
                            let kept: String = line.chars().take(MAX_MATCH_LINE_CHARS).collect();
                            format!("{kept}…")
                        } else {
                            line.clone()
                        };
                        results.push(format!("{shown}{sep}{}{sep}{line}", i + 1));
                    }
                    printed_to = to;
                }
                continue;
            }
        }
    }
    let mut out = json!({
        "mode": match query.mode {
            OutputMode::FilesWithMatches => "files_with_matches",
            OutputMode::Content => "content",
            OutputMode::Count => "count",
        },
        "results": results,
        "files_matched": matched_files,
        "truncated": truncated,
    });
    if query.mode == OutputMode::Content && !paths.is_empty() {
        out["paths"] = json!(paths);
    }
    if !capped.is_empty() {
        out["capped_files"] = json!(capped);
    }
    if skipped > 0 {
        out["skipped_protected_files"] = json!(skipped);
    }
    if !too_large.is_empty() {
        let named: Vec<String> = too_large
            .iter()
            .take(MAX_NAMED_FILES)
            .map(|file| project.show(file))
            .collect();
        out["skipped_large_files"] = json!(named);
        out["skipped_large_files_note"] = json!(format!(
            "{} not searched, being over {} MiB; search with bash instead.",
            match too_large.len() {
                1 => "1 file was".to_string(),
                n => format!("{n} files were"),
            },
            MAX_GREP_FILE_BYTES >> 20
        ));
    }
    if results.is_empty() && searched_files == 0 && !query.include_ignored && base.is_dir() {
        let probe_root = query
            .glob
            .and_then(static_glob_prefix)
            .map(|prefix| base.join(prefix))
            .filter(|candidate| candidate.exists())
            .or_else(|| {
                query
                    .path
                    .filter(|p| !p.is_empty() && *p != ".")
                    .map(|_| base.clone())
            });
        if let Some(probe) = probe_root {
            let has_ignored = walker(&probe, true)
                .build()
                .filter_map(Result::ok)
                .filter(|e| e.file_type().is_some_and(|t| t.is_file()))
                .any(|e| {
                    filter
                        .as_ref()
                        .is_none_or(|g| glob_matches(g, &base, e.path()))
                });
            if has_ignored {
                out["ignored_hint"] = json!(
                    "Target directory is excluded by .gitignore/.ignore; pass include_ignored: true to search ignored files."
                );
            }
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn glob_reports_a_walk_that_ran_out_of_time_as_truncated() {
        let dir = std::env::temp_dir().join(format!("borril-glob-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.txt"), "").unwrap();
        let project = Project {
            root: super::super::paths::canonical_root(&dir),
            protected: Vec::new(),
            guarded: Vec::new(),
            sealed: Arc::default(),
            guard: None,
            rev_key: [0; 32],
        };
        for (limit, files, truncated) in [
            (MAX_GLOB_TIME, json!(["a.txt"]), false),
            (Duration::ZERO, json!([]), true),
        ] {
            let found = glob(&project, "*.txt", None, false, &|_| false, limit).unwrap();
            assert_eq!(found["files"], files, "{found}");
            assert_eq!(found["truncated"], truncated, "{found}");
        }
        let _ = std::fs::remove_dir_all(dir);
    }
}
