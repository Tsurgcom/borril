use borril_runtime::ToolError;
use std::path::{Component, Path, PathBuf};

pub(crate) const MAX_LIST_ENTRIES: usize = 1000;
pub(crate) const SNIFF_BYTES: usize = 8192;

pub(crate) fn looks_binary(bytes: &[u8]) -> bool {
    bytes[..bytes.len().min(SNIFF_BYTES)].contains(&0)
}

pub(crate) struct TextReadOptions<'a> {
    pub(crate) max_bytes: u64,
    pub(crate) too_large: &'a dyn Fn(&str) -> String,
    pub(crate) binary: Option<&'a dyn Fn(&str) -> String>,
}

pub(crate) fn read_text_with(
    path: &Path,
    is_file: bool,
    len: u64,
    show: impl Fn(&Path) -> String,
    read: impl FnOnce() -> Result<Vec<u8>, ToolError>,
    options: TextReadOptions<'_>,
) -> Result<String, ToolError> {
    let shown = show(path);
    if !is_file {
        return Err(ToolError::model(format!("{shown} is not a regular file")));
    }
    if len > options.max_bytes {
        return Err(ToolError::model((options.too_large)(&shown)));
    }
    let bytes = read()?;
    if let Some(binary) = options.binary
        && looks_binary(&bytes)
    {
        return Err(ToolError::model(binary(&shown)));
    }
    String::from_utf8(bytes).map_err(|_| ToolError::model(format!("{shown} is not UTF-8 text")))
}

pub(crate) fn write_text(
    content: &str,
    check: impl FnOnce(u64) -> Result<(), ToolError>,
    create_parents: impl FnOnce() -> Result<(), ToolError>,
    write: impl FnOnce() -> Result<(), ToolError>,
) -> Result<usize, ToolError> {
    check(content.len() as u64)?;
    create_parents()?;
    write()?;
    Ok(content.len())
}

pub(crate) enum ReplaceError {
    NotFound,
    Multiple(usize),
}

pub(crate) fn replace_text(
    text: &str,
    old: &str,
    new: &str,
    replace_all: bool,
) -> Result<(String, usize), ReplaceError> {
    let count = text.matches(old).count();
    match count {
        0 => Err(ReplaceError::NotFound),
        1 => Ok((text.replacen(old, new, 1), 1)),
        n if replace_all => Ok((text.replace(old, new), n)),
        n => Err(ReplaceError::Multiple(n)),
    }
}

pub(crate) struct ListCollector {
    entries: Vec<String>,
    max: usize,
    truncated: bool,
}

impl ListCollector {
    pub(crate) fn new(max: usize) -> Self {
        Self {
            entries: Vec::new(),
            max,
            truncated: false,
        }
    }

    pub(crate) fn push(&mut self, name: &str, is_dir: bool, is_symlink: bool) -> bool {
        if self.entries.len() >= self.max {
            self.truncated = true;
            return false;
        }
        let shown = if is_symlink {
            format!("{name}@")
        } else if is_dir {
            format!("{name}/")
        } else {
            name.to_owned()
        };
        self.entries.push(shown);
        true
    }

    pub(crate) fn mark_truncated(&mut self) {
        self.truncated = true;
    }

    pub(crate) fn is_full(&self) -> bool {
        self.entries.len() >= self.max
    }

    pub(crate) fn finish(self) -> (Vec<String>, bool) {
        (self.entries, self.truncated)
    }
}

pub(crate) fn lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::from("/");
    for component in path.components() {
        match component {
            Component::ParentDir => {
                out.pop();
            }
            Component::Normal(part) => out.push(part),
            Component::RootDir | Component::CurDir | Component::Prefix(_) => {}
        }
    }
    out
}

pub(crate) fn real_path(path: &Path) -> PathBuf {
    let mut rest: Vec<std::ffi::OsString> = Vec::new();
    let mut current = path.to_path_buf();
    loop {
        if let Ok(found) = std::fs::canonicalize(&current) {
            let mut out = found;
            for part in rest.iter().rev() {
                out.push(part);
            }
            return out;
        }
        match (current.file_name(), current.parent()) {
            (Some(name), Some(parent)) => {
                rest.push(name.to_os_string());
                current = parent.to_path_buf();
            }
            _ => return path.to_path_buf(),
        }
    }
}

pub(crate) fn workspace_path(raw: &str) -> Result<PathBuf, ToolError> {
    let trimmed = raw.trim();
    let relative = match trimmed.strip_prefix("/workspace") {
        Some("") => "",
        Some(rest) if rest.starts_with('/') => rest.trim_start_matches('/'),
        _ => trimmed,
    };
    if relative.starts_with('/') {
        return Err(ToolError::model(format!(
            "'{raw}' is outside the workspace; use a relative path or one starting with /workspace/"
        )));
    }
    let path = Path::new(relative);
    if path.components().any(|c| matches!(c, Component::ParentDir)) {
        return Err(ToolError::model(format!(
            "'{raw}' uses '..'; paths must stay inside the workspace"
        )));
    }
    Ok(if relative.is_empty() {
        PathBuf::from(".")
    } else {
        path.to_path_buf()
    })
}
