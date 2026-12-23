//! Resolution of Borril's home, data and configuration directories.
//!
//! Environment values are trimmed and empty ones are ignored. `BORRIL_HOME` is an explicit
//! override and may be relative; relative `HOME` and XDG directories are ignored. Data lives
//! under `BORRIL_HOME`, else `XDG_DATA_HOME/borril`, else `~/.local/share/borril`. Config
//! lives under `XDG_CONFIG_HOME/borril`, else `~/.config/borril`.

use crate::config_file::CONFIG_ENV;
use std::path::PathBuf;

/// The folder Borril keeps in the user's data and config directories.
pub const APP_DIR: &str = "borril";

/// The name of the user's config file in the Borril config directory.
pub const CONFIG_FILE: &str = "borril.toml";

/// The name of the file that records which project hooks the user trusts.
pub const TRUSTED_HOOKS_FILE: &str = "trusted-hooks.json";

/// The name of the file `borril models update` writes.
pub const MODELS_UPDATE_FILE: &str = "models-update.json";

fn env_value(var: &impl Fn(&str) -> Option<String>, name: &str) -> Option<String> {
    var(name)
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

fn env_path(var: &impl Fn(&str) -> Option<String>, name: &str) -> Option<PathBuf> {
    env_value(var, name)
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
}

/// Returns the user's home directory from `HOME`, when it is absolute.
pub fn home_dir(var: impl Fn(&str) -> Option<String>) -> Option<PathBuf> {
    env_path(&var, "HOME")
}

/// Returns the Borril home directory from `BORRIL_HOME`, when it is set and not blank.
pub fn borril_home(var: impl Fn(&str) -> Option<String>) -> Option<PathBuf> {
    env_value(&var, "BORRIL_HOME").map(PathBuf::from)
}

/// Returns Borril's data directory: `BORRIL_HOME`, else `XDG_DATA_HOME/borril`, else
/// `HOME/.local/share/borril`.
pub fn data_dir(var: impl Fn(&str) -> Option<String>) -> Option<PathBuf> {
    if let Some(home) = borril_home(&var) {
        return Some(home);
    }
    if let Some(data) = env_path(&var, "XDG_DATA_HOME") {
        return Some(data.join(APP_DIR));
    }
    home_dir(&var).map(|home| home.join(".local").join("share").join(APP_DIR))
}

/// Returns the user's Borril config directory: `XDG_CONFIG_HOME/borril`, else
/// `HOME/.config/borril`.
pub fn config_dir(var: impl Fn(&str) -> Option<String>) -> Option<PathBuf> {
    if let Some(config) = env_path(&var, "XDG_CONFIG_HOME") {
        return Some(config.join(APP_DIR));
    }
    home_dir(&var).map(|home| home.join(".config").join(APP_DIR))
}

/// Returns the config file the agent reads: the one `BORRIL_CONFIG` names, else `borril.toml`
/// in [`config_dir`] when it exists.
pub fn user_config_file(var: impl Fn(&str) -> Option<String>) -> Option<PathBuf> {
    if let Some(path) = env_value(&var, CONFIG_ENV) {
        return Some(PathBuf::from(path));
    }
    config_dir(&var)
        .map(|dir| dir.join(CONFIG_FILE))
        .filter(|file| file.is_file())
}

/// Returns the path of the file that records the user's trusted project hooks.
pub fn trusted_hooks_path(var: impl Fn(&str) -> Option<String>) -> Option<PathBuf> {
    data_dir(var).map(|dir| dir.join(TRUSTED_HOOKS_FILE))
}

/// Returns the path of the model list `borril models update` downloaded, which the CLI and the
/// daemon layer over the built-in catalog.
pub fn models_update_path(var: impl Fn(&str) -> Option<String>) -> Option<PathBuf> {
    data_dir(var).map(|dir| dir.join(MODELS_UPDATE_FILE))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn from(pairs: &'static [(&'static str, &'static str)]) -> impl Fn(&str) -> Option<String> {
        move |name| {
            pairs
                .iter()
                .find(|(key, _)| *key == name)
                .map(|(_, value)| (*value).to_owned())
        }
    }

    #[test]
    fn data_dir_follows_borril_home_then_xdg_then_home() {
        assert_eq!(
            data_dir(from(&[
                ("BORRIL_HOME", " /b "),
                ("XDG_DATA_HOME", "/x"),
                ("HOME", "/h"),
            ])),
            Some(PathBuf::from("/b"))
        );
        assert_eq!(
            data_dir(from(&[
                ("BORRIL_HOME", " "),
                ("XDG_DATA_HOME", "/x"),
                ("HOME", "/h")
            ])),
            Some(PathBuf::from("/x/borril"))
        );
        assert_eq!(
            data_dir(from(&[("BORRIL_HOME", "data"), ("HOME", "/h")])),
            Some(PathBuf::from("data"))
        );
        assert_eq!(
            data_dir(from(&[("XDG_DATA_HOME", "relative"), ("HOME", "/h"),])),
            Some(PathBuf::from("/h/.local/share/borril"))
        );
        assert_eq!(
            data_dir(from(&[("BORRIL_HOME", " "), ("HOME", "/h")])),
            Some(PathBuf::from("/h/.local/share/borril"))
        );
        assert_eq!(data_dir(from(&[])), None);
    }

    #[test]
    fn config_dir_follows_xdg_then_home() {
        assert_eq!(
            config_dir(from(&[("XDG_CONFIG_HOME", " /x "), ("HOME", "/h")])),
            Some(PathBuf::from("/x/borril"))
        );
        assert_eq!(
            config_dir(from(&[("XDG_CONFIG_HOME", "relative"), ("HOME", "/h")])),
            Some(PathBuf::from("/h/.config/borril"))
        );
        assert_eq!(
            config_dir(from(&[("XDG_CONFIG_HOME", " "), ("HOME", "/h")])),
            Some(PathBuf::from("/h/.config/borril"))
        );
        assert_eq!(config_dir(from(&[("HOME", "relative")])), None);
        assert_eq!(config_dir(from(&[])), None);
    }

    #[test]
    fn config_file_and_trusted_hooks_paths_follow_the_overrides() {
        let dynamic = || {
            |name: &str| match name {
                "BORRIL_CONFIG" => Some(" /etc/b.toml ".to_owned()),
                _ => None,
            }
        };
        assert_eq!(
            user_config_file(dynamic()),
            Some(PathBuf::from("/etc/b.toml"))
        );
        assert_eq!(
            user_config_file(from(&[("XDG_CONFIG_HOME", "/no/such/dir")])),
            None
        );
        assert_eq!(
            trusted_hooks_path(from(&[("BORRIL_HOME", "/b")])),
            Some(PathBuf::from("/b/trusted-hooks.json"))
        );
    }
}
