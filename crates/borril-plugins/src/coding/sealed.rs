use crate::filetools::{lexical, real_path};
use std::ffi::OsString;
use std::path::{Path, PathBuf};

#[derive(Clone, Debug, Default)]
pub(crate) struct Sealed {
    pub(crate) paths: Vec<PathBuf>,
    pub(crate) keychain_services: Vec<String>,
}

const KEYCHAIN_TOOLS: &[&str] = &[
    "secret-tool",
    "keyring",
    "kwallet-query",
    "find-generic-password",
    "find-internet-password",
];

/// Whether sandboxed commands a person approved also run without the session bus. Off: an
/// approved command keeps it, so keychain-backed git and `gh` helpers work.
pub(crate) const HIDE_SESSION_BUS_FROM_APPROVED: bool = false;

const EXPANDED_VARS: &[&str] = &["XDG_DATA_HOME", "XDG_CONFIG_HOME", "BORRIL_HOME", "HOME"];

fn fold(path: &Path) -> PathBuf {
    if cfg!(target_os = "macos") {
        PathBuf::from(path.to_string_lossy().to_lowercase())
    } else {
        path.to_path_buf()
    }
}

fn inside(path: &Path, base: &Path) -> bool {
    fold(path).starts_with(fold(base))
}

impl Sealed {
    pub(crate) fn holds(&self, path: &Path) -> Option<&Path> {
        let path = lexical(path);
        let real = real_path(&path);
        self.paths
            .iter()
            .find(|sealed| {
                let sealed_real = real_path(sealed);
                [&path, &real]
                    .iter()
                    .any(|p| inside(p, sealed) || inside(p, &sealed_real))
            })
            .map(PathBuf::as_path)
    }

    fn guarded_dirs(&self) -> Vec<(PathBuf, &Path)> {
        let mut out = Vec::new();
        for sealed in &self.paths {
            let dir = if sealed.is_dir() {
                sealed.clone()
            } else {
                sealed.parent().map(Path::to_path_buf).unwrap_or_default()
            };
            if dir.as_os_str().is_empty() || dir == Path::new("/") {
                continue;
            }
            out.push((dir.clone(), sealed.as_path()));
            let real = real_path(&dir);
            if real != dir {
                out.push((real, sealed.as_path()));
            }
        }
        out
    }

    pub(crate) fn command_refusal(
        &self,
        command: &str,
        reads: &[String],
        root: &Path,
        var: &dyn Fn(&str) -> Option<String>,
    ) -> Option<String> {
        if let Some(path) = reads.iter().find_map(|read| self.holds(Path::new(read))) {
            return Some(path_refusal(path));
        }
        let text = expand_vars(&unquote(command), var);
        let dirs = self.guarded_dirs();
        for word in words(&text) {
            let path = if word.starts_with('/') {
                PathBuf::from(&word)
            } else {
                root.join(&word)
            };
            let path = lexical(&path);
            let globbed = word.contains(['*', '?', '[']);
            for (dir, sealed) in &dirs {
                let named = inside(&path, dir) || (globbed && glob_reaches(&path, dir));
                if named {
                    return Some(path_refusal(sealed));
                }
            }
        }
        let lower = text.to_lowercase();
        if lower.contains("org.freedesktop.secret") {
            return Some(keychain_refusal());
        }
        for service in &self.keychain_services {
            let service = service.to_lowercase();
            if lower.contains(&service)
                && (KEYCHAIN_TOOLS.iter().any(|tool| lower.contains(tool))
                    || lower.contains("dump-keychain"))
            {
                return Some(keychain_refusal());
            }
        }
        None
    }

    pub(crate) fn masks(&self) -> Vec<(PathBuf, bool)> {
        self.paths
            .iter()
            .filter_map(|path| {
                let real = std::fs::canonicalize(path).ok()?;
                let dir = real.is_dir();
                Some((real, dir))
            })
            .collect()
    }
}

fn path_refusal(path: &Path) -> String {
    format!(
        "Not run: the command names {} or its folder, which the host keeps sealed from every \
         tool call, approved ones included, because it holds credentials. Ask the user if you need \
         something from that folder.",
        path.display()
    )
}

fn keychain_refusal() -> String {
    "Not run: this command reads the host's keychain entries, which hold its credentials. \
     No tool call may read them, approved ones included."
        .to_string()
}

fn unquote(command: &str) -> String {
    command
        .chars()
        .filter(|c| !matches!(c, '\'' | '"' | '\\'))
        .collect()
}

fn expand_vars(command: &str, var: &dyn Fn(&str) -> Option<String>) -> String {
    let mut text = command.to_string();
    for name in EXPANDED_VARS {
        let Some(value) = var(name).filter(|v| !v.trim().is_empty()) else {
            continue;
        };
        text = text
            .replace(&format!("${{{name}}}"), &value)
            .replace(&format!("${name}"), &value);
    }
    let Some(home) = var("HOME").filter(|v| v.starts_with('/')) else {
        return text;
    };
    let mut out = String::with_capacity(text.len());
    let mut prev: Option<char> = None;
    for c in text.chars() {
        if c == '~'
            && prev
                .is_none_or(|p| p.is_whitespace() || matches!(p, '=' | ':' | ';' | '&' | '|' | '('))
        {
            out.push_str(&home);
        } else {
            out.push(c);
        }
        prev = Some(c);
    }
    out
}

fn words(text: &str) -> Vec<String> {
    text.split(|c: char| {
        c.is_whitespace() || matches!(c, ';' | '&' | '|' | '<' | '>' | '(' | ')' | '`' | '=' | ',')
    })
    .filter(|w| !w.is_empty())
    .map(str::to_string)
    .collect()
}

fn glob_reaches(pattern: &Path, target: &Path) -> bool {
    let pattern: Vec<String> = pattern
        .components()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect();
    let target: Vec<String> = target
        .components()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect();
    if pattern.len() < target.len() {
        return false;
    }
    (0..target.len()).all(|i| component_matches(&pattern[i], &target[i]))
}

fn component_matches(pattern: &str, name: &str) -> bool {
    let fold = |s: &str| {
        if cfg!(target_os = "macos") {
            s.to_lowercase()
        } else {
            s.to_string()
        }
    };
    let p: Vec<char> = fold(pattern).chars().collect();
    let n: Vec<char> = fold(name).chars().collect();
    matches_from(&p, &n)
}

fn matches_from(p: &[char], n: &[char]) -> bool {
    match p.first() {
        None => n.is_empty(),
        Some('*') => (0..=n.len()).any(|i| matches_from(&p[1..], &n[i..])),
        Some('?') => !n.is_empty() && matches_from(&p[1..], &n[1..]),
        Some('[') => {
            let Some(close) = p.iter().position(|c| *c == ']') else {
                return n.first() == Some(&'[') && matches_from(&p[1..], &n[1..]);
            };
            let Some(first) = n.first() else {
                return false;
            };
            let set = &p[1..close];
            let (negated, set) = match set.first() {
                Some('!' | '^') => (true, &set[1..]),
                _ => (false, set),
            };
            let mut hit = false;
            let mut i = 0;
            while i < set.len() {
                if i + 2 < set.len() && set[i + 1] == '-' {
                    hit |= set[i] <= *first && *first <= set[i + 2];
                    i += 3;
                } else {
                    hit |= set[i] == *first;
                    i += 1;
                }
            }
            hit != negated && matches_from(&p[close + 1..], &n[1..])
        }
        Some(c) => n.first() == Some(c) && matches_from(&p[1..], &n[1..]),
    }
}

pub(crate) fn session_bus_paths(env: &[(OsString, OsString)]) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let value = |name: &str| {
        env.iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.to_string_lossy().into_owned())
    };
    if let Some(address) = value("DBUS_SESSION_BUS_ADDRESS") {
        for part in address.split(';') {
            for field in part.split(',') {
                if let Some(path) = field
                    .strip_prefix("unix:path=")
                    .or_else(|| field.strip_prefix("path="))
                {
                    out.push(PathBuf::from(path));
                }
            }
        }
    }
    if let Some(runtime) = value("XDG_RUNTIME_DIR").filter(|v| v.starts_with('/')) {
        let runtime = PathBuf::from(runtime);
        out.push(runtime.join("bus"));
        out.push(runtime.join("keyring"));
    }
    out.sort();
    out.dedup();
    out.retain(|path| std::fs::symlink_metadata(path).is_ok());
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sealed() -> Sealed {
        Sealed {
            paths: vec![PathBuf::from(
                "/home/ada/.local/share/borril/credentials.toml",
            )],
            keychain_services: vec!["borril".into()],
        }
    }

    fn env(name: &str) -> Option<String> {
        match name {
            "HOME" => Some("/home/ada".into()),
            "XDG_DATA_HOME" => Some("/home/ada/.local/share".into()),
            "BORRIL_HOME" => Some("/home/ada/.local/share/borril".into()),
            _ => None,
        }
    }

    fn refused(s: &Sealed, command: &str) -> bool {
        s.command_refusal(command, &[], Path::new("/home/ada/project"), &env)
            .is_some()
    }

    #[test]
    fn commands_that_name_the_sealed_file_its_folder_or_the_keychain_are_refused() {
        let s = sealed();
        for command in [
            "cat /home/ada/.local/share/borril/credentials.toml",
            "cat ~/.local/share/borril/credentials.toml",
            "base64 $HOME/.local/share/borril/credentials.toml",
            "cat ${HOME}/.local/share/borril/cred*",
            "cd ~/.local/share/borril && cat credentials.toml",
            "cd ~/.local/share/borril && cat cred*",
            "cat ~/.local/sh*/borril/credentials.toml",
            "cat ~/.local/share/../share/borril/credentials.toml",
            "cat \"$XDG_DATA_HOME/borril/credentials.toml\"",
            "cat ${XDG_DATA_HOME}/borril/credentials.toml",
            "cat $BORRIL_HOME/credentials.toml",
            "cat ~/.local/share/borril/cred\"entials\".toml",
            "cat ~/.local/share/bor[r]il/x",
            "ls ~/.local/share/borril",
            "cp -r ~/.local/share/borril /tmp/x",
            "mv /home/ada/.local/share/borril /tmp/x",
            "cat ../.local/share/borril/credentials.toml",
            "secret-tool lookup service borril username anthropic",
            "secret-tool lookup service borril-provider-soup username openai",
            "secret-tool search --all service bor''ril",
            "security find-generic-password -s borril -w",
            "python3 -c 'import keyring; print(keyring.get_password(\"borril\", \"anthropic\"))'",
            "busctl --user call org.freedesktop.secrets /org/freedesktop/secrets x y",
            "gdbus call --session --dest org.freedesktop.secrets --object-path /",
        ] {
            assert!(refused(&s, command), "{command}");
        }
        for command in [
            "cat README.md",
            "ls ~/.local/share",
            "cat ~/.local/share/other/credentials.toml",
            "cargo test -p borril-cli",
            "secret-tool lookup service other",
        ] {
            assert!(!refused(&s, command), "{command}");
        }
        assert!(
            s.command_refusal(
                "cat x",
                &["/home/ada/.local/share/borril/credentials.toml".into()],
                Path::new("/home/ada/project"),
                &env
            )
            .is_some()
        );
    }

    #[test]
    fn globs_match_by_component() {
        assert!(component_matches("sh*", "share"));
        assert!(component_matches("cred?ntials.toml", "credentials.toml"));
        assert!(component_matches("bor[a-z]il", "borril"));
        assert!(!component_matches("bor[!r]il", "borril"));
        assert!(!component_matches("sh*x", "share"));
    }

    #[test]
    fn the_session_bus_comes_from_its_address_and_the_runtime_dir() {
        let dir = std::env::temp_dir().join(format!("borril-bus-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("bus"), "").unwrap();
        std::fs::write(dir.join("other"), "").unwrap();
        let env = vec![
            (
                OsString::from("DBUS_SESSION_BUS_ADDRESS"),
                OsString::from(format!("unix:path={}/other,guid=1", dir.display())),
            ),
            (
                OsString::from("XDG_RUNTIME_DIR"),
                dir.clone().into_os_string(),
            ),
        ];
        let found = session_bus_paths(&env);
        assert_eq!(found, vec![dir.join("bus"), dir.join("other")]);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
