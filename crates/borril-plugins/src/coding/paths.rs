use borril_runtime::ToolError;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

pub(crate) type Guard = Arc<dyn Fn(&Path) -> Option<String> + Send + Sync>;

#[derive(Clone)]
pub(crate) struct Project {
    pub(crate) root: PathBuf,
    pub(crate) protected: Vec<PathBuf>,
    pub(crate) guard: Option<Guard>,
}

#[derive(Clone, Debug)]
pub(crate) struct Resolved {
    pub(crate) real: PathBuf,
}

pub(crate) fn home() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|home| home.is_absolute())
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

pub(crate) fn canonical_root(root: &Path) -> PathBuf {
    let absolute = std::path::absolute(root).unwrap_or_else(|_| root.to_path_buf());
    std::fs::canonicalize(&absolute).unwrap_or_else(|_| lexical(&absolute))
}

fn real_path(path: &Path) -> PathBuf {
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

impl Project {
    fn named(&self, raw: &str) -> PathBuf {
        let raw = raw.trim();
        let raw = if raw.is_empty() { "." } else { raw };
        let expanded = match (raw.strip_prefix('~'), home()) {
            (Some(""), Some(home)) => home,
            (Some(rest), Some(home)) if rest.starts_with('/') => home.join(&rest[1..]),
            _ => PathBuf::from(raw),
        };
        if expanded.is_absolute() {
            expanded
        } else {
            self.root.join(expanded)
        }
    }

    pub(crate) fn expand(&self, raw: &str) -> PathBuf {
        lexical(&self.named(raw))
    }

    pub(crate) fn resolve_real(&self, raw: &str) -> PathBuf {
        real_path(&self.named(raw))
    }

    pub(crate) fn resolve(&self, raw: &str) -> Result<Resolved, ToolError> {
        let named = self.expand(raw);
        let real = real_path(&named);
        if real == named {
            return Ok(Resolved { real });
        }
        if named.starts_with(&self.root) && !real.starts_with(&self.root) {
            return Err(ToolError::model(format!(
                "{} leads through a symbolic link to {}, outside the project. Use that path \
                 instead, so the permissions for paths outside the project apply.",
                self.show(&named),
                real.display()
            )));
        }
        if let Some(denied) = self.guard.as_ref().and_then(|guard| guard(&real)) {
            return Err(ToolError::model(format!(
                "Not run: {} leads through a symbolic link to {}, and the permission rule \
                 {denied} denies that path.",
                self.show(&named),
                self.show(&real)
            )));
        }
        Ok(Resolved { real })
    }

    pub(crate) fn resolve_for_write(&self, raw: &str) -> Result<Resolved, ToolError> {
        let resolved = self.resolve(raw)?;
        if resolved.real.strip_prefix(&self.root).is_ok_and(|rel| {
            rel.components()
                .any(|part| part == Component::Normal(".git".as_ref()))
        }) {
            return Err(ToolError::model(format!(
                "{} is inside a .git directory, which the file tools never change: \
                 git runs the hooks and settings kept there. Use git commands instead.",
                self.show(&resolved.real)
            )));
        }
        if let Some(protected) = self.protected.iter().find(|p| resolved.real.starts_with(p)) {
            return Err(ToolError::model(format!(
                "{} is protected: the host doesn't let tools change {}",
                self.show(&resolved.real),
                self.show(protected)
            )));
        }
        Ok(resolved)
    }

    pub(crate) fn show(&self, path: &Path) -> String {
        match path.strip_prefix(&self.root) {
            Ok(rel) if rel.as_os_str().is_empty() => ".".into(),
            Ok(rel) => rel.display().to_string(),
            Err(_) => path.display().to_string(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lexical_paths_never_climb_above_the_root_of_the_file_system() {
        assert_eq!(lexical(Path::new("/a/b/../c")), PathBuf::from("/a/c"));
        assert_eq!(lexical(Path::new("/a/../../..")), PathBuf::from("/"));
        assert_eq!(lexical(Path::new("/a/./b/")), PathBuf::from("/a/b"));
    }

    #[test]
    fn real_paths_follow_links_of_existing_parents() {
        let dir = std::env::temp_dir().join(format!("borril-paths-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("proj")).unwrap();
        std::fs::create_dir_all(dir.join("outside")).unwrap();
        std::os::unix::fs::symlink(dir.join("outside"), dir.join("proj/link")).unwrap();
        let project = Project {
            root: canonical_root(&dir.join("proj")),
            protected: Vec::new(),
            guard: Some(Arc::new(|real: &Path| {
                real.to_string_lossy()
                    .contains("/secrets")
                    .then(|| "read(secrets/**)=deny".to_string())
            })),
        };
        std::fs::create_dir_all(dir.join("proj/secrets")).unwrap();
        std::os::unix::fs::symlink(dir.join("proj/secrets"), dir.join("proj/alias")).unwrap();
        let inside = project.resolve("new/file.txt").unwrap();
        assert!(inside.real.starts_with(&project.root));
        assert!(project.resolve("link/x.txt").is_err());
        assert!(project.resolve("link").is_err());
        std::fs::create_dir_all(dir.join("proj/real")).unwrap();
        std::os::unix::fs::symlink(dir.join("proj/real"), dir.join("proj/linked")).unwrap();
        assert!(project.resolve("alias/key").is_err());
        assert!(project.resolve("secrets/key").is_ok());
        assert_eq!(
            project.resolve("linked/x").unwrap().real,
            project.root.join("real/x")
        );
        let outside = project.resolve("../outside/x.txt").unwrap();
        assert_eq!(
            outside.real,
            canonical_root(&dir.join("outside")).join("x.txt")
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn secret_resolution_follows_links_outside_the_root() {
        let dir = std::env::temp_dir().join(format!("borril-paths-{}-secret", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("proj")).unwrap();
        std::fs::create_dir_all(dir.join("outside/sub")).unwrap();
        std::fs::write(dir.join("outside/.env"), "API_KEY=x\n").unwrap();
        std::os::unix::fs::symlink(dir.join("outside/.env"), dir.join("proj/link")).unwrap();
        std::os::unix::fs::symlink(dir.join("outside"), dir.join("proj/out")).unwrap();
        let project = Project {
            root: canonical_root(&dir.join("proj")),
            protected: Vec::new(),
            guard: None,
        };
        let outside_env = canonical_root(&dir.join("outside")).join(".env");
        assert_eq!(project.resolve_real("link"), outside_env);
        assert_eq!(project.resolve_real("out/.env"), outside_env);
        assert_eq!(project.resolve_real("out/sub/../.env"), outside_env);
        assert_eq!(
            project.resolve_real("new/file.txt"),
            project.root.join("new/file.txt")
        );
        assert!(project.resolve("link").is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
