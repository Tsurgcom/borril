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

impl Sealed {
    pub(crate) fn holds(&self, path: &Path) -> Option<&Path> {
        let path = lexical(path);
        self.paths
            .iter()
            .find(|sealed| path.starts_with(sealed) || path.starts_with(real_path(sealed)))
            .map(PathBuf::as_path)
    }

    pub(crate) fn command_refusal(
        &self,
        command: &str,
        reads: &[String],
        home: Option<&Path>,
    ) -> Option<String> {
        if let Some(path) = reads.iter().find_map(|read| self.holds(Path::new(read))) {
            return Some(path_refusal(path));
        }
        let text = expand_home(command, home);
        for sealed in &self.paths {
            let full = sealed.display().to_string();
            let named = text.contains(&full);
            let globbed = sealed.parent().is_some_and(|parent| {
                let parent = parent.display().to_string();
                text.match_indices(&parent).any(|(at, _)| {
                    let rest = &text[at + parent.len()..];
                    let next: String = rest
                        .trim_start_matches('/')
                        .chars()
                        .take_while(|c| !c.is_whitespace() && !matches!(c, '"' | '\'' | ';'))
                        .collect();
                    next.contains(['*', '?', '['])
                        || sealed
                            .file_name()
                            .is_some_and(|name| text.contains(name.to_string_lossy().as_ref()))
                })
            });
            if named || globbed {
                return Some(path_refusal(sealed));
            }
        }
        let lower = command.to_lowercase();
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
                let meta = std::fs::symlink_metadata(path).ok()?;
                Some((path.clone(), meta.is_dir()))
            })
            .collect()
    }
}

fn path_refusal(path: &Path) -> String {
    format!(
        "Not run: {} is sealed. The host keeps it from every tool call, approved ones \
         included, because it holds credentials. Ask the user if you need something from it.",
        path.display()
    )
}

fn keychain_refusal() -> String {
    "Not run: this command reads the host's keychain entries, which hold its credentials. \
     No tool call may read them, approved ones included."
        .to_string()
}

fn expand_home(command: &str, home: Option<&Path>) -> String {
    let Some(home) = home else {
        return command.to_string();
    };
    let home = home.display().to_string();
    let mut text = command.replace("${HOME}", &home).replace("$HOME", &home);
    let mut out = String::with_capacity(text.len());
    let mut prev: Option<char> = None;
    for c in text.drain(..) {
        if c == '~' && prev.is_none_or(|p| p.is_whitespace() || matches!(p, '=' | ':' | '"' | '\''))
        {
            out.push_str(&home);
        } else {
            out.push(c);
        }
        prev = Some(c);
    }
    out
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

    #[test]
    fn commands_that_name_the_sealed_file_or_the_keychain_are_refused() {
        let home = Some(Path::new("/home/ada"));
        let s = sealed();
        for command in [
            "cat /home/ada/.local/share/borril/credentials.toml",
            "cat ~/.local/share/borril/credentials.toml",
            "base64 $HOME/.local/share/borril/credentials.toml",
            "cat ${HOME}/.local/share/borril/cred*",
            "cd ~/.local/share/borril && cat credentials.toml",
            "secret-tool lookup service borril username anthropic",
            "security find-generic-password -s borril -w",
            "python3 -c 'import keyring; print(keyring.get_password(\"borril\", \"anthropic\"))'",
            "busctl --user call org.freedesktop.secrets /org/freedesktop/secrets x y",
            "gdbus call --session --dest org.freedesktop.secrets --object-path /",
        ] {
            assert!(s.command_refusal(command, &[], home).is_some(), "{command}");
        }
        for command in [
            "cat README.md",
            "ls ~/.local/share/borril",
            "cargo test -p borril-cli",
            "secret-tool lookup service other",
        ] {
            assert!(s.command_refusal(command, &[], home).is_none(), "{command}");
        }
        assert!(
            s.command_refusal(
                "cat x",
                &["/home/ada/.local/share/borril/credentials.toml".into()],
                home
            )
            .is_some()
        );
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
