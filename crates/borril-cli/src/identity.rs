//! Which user's agent a command opens, and whether it may write to it.

use std::path::{Path, PathBuf};

/// The user a command acts as, where that came from, and whether it may send.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Who {
    /// The user, which is the instance key in the runtime.
    pub user: String,
    /// Where the user came from, such as `login name` or `--user`.
    pub source: String,
    /// Whether messages, approvals and `/clear` may be sent to this user's agent.
    pub writable: bool,
    /// Whether this is another user's agent, opened with `--write`.
    pub foreign: bool,
}

/// The login name from `USER`, else `LOGNAME`, read through `var`.
pub fn login_name(var: impl Fn(&str) -> Option<String>) -> Option<String> {
    ["USER", "LOGNAME"]
        .into_iter()
        .filter_map(var)
        .map(|v| v.trim().to_string())
        .find(|v| !v.is_empty())
}

/// Resolves the user from `--user`, `--write` and `--temp`, with `login` as the default.
///
/// Sending to a user other than the login name needs `write`, unless `temp` keeps
/// nothing.
///
/// # Errors
///
/// Returns a message when no user is given and no login name is known.
pub fn resolve(
    flag: Option<String>,
    write: bool,
    temp: bool,
    login: Option<String>,
) -> Result<Who, String> {
    let (user, source) = match flag {
        Some(user) => (user, "--user"),
        None => match &login {
            Some(login) => (login.clone(), "login name"),
            None => {
                return Err(
                    "cannot tell your login name from $USER or $LOGNAME; pass --user ID".into(),
                );
            }
        },
    };
    if user.trim().is_empty() {
        return Err("--user needs a non-empty ID".into());
    }
    let own = login.as_deref() == Some(user.as_str());
    Ok(Who {
        writable: own || write || temp,
        foreign: !own && !temp,
        user,
        source: source.into(),
    })
}

impl Who {
    /// Explains how to write to this user's agent.
    pub fn refusal(&self) -> String {
        format!(
            "{} is not your login name, so its agent is read-only; pass --write to send \
             to {}'s agent",
            self.user, self.user
        )
    }
}

/// The database a file agent keeps its users in when none is named.
///
/// It sits beside the file as `STEM.borril.db`, or under `BORRIL_HOME` when that is an
/// absolute path.
pub fn default_db(file: &Path, borril_home: Option<String>) -> PathBuf {
    default_db_with(file, |name| {
        if name == "BORRIL_HOME" {
            borril_home.clone()
        } else {
            None
        }
    })
}

fn default_db_with(file: &Path, var: impl Fn(&str) -> Option<String>) -> PathBuf {
    let stem = file
        .file_stem()
        .map_or_else(|| "agent".into(), |s| s.to_string_lossy().into_owned());
    let name = format!("{stem}.borril.db");
    match borril_runtime::paths::borril_home(&var) {
        Some(home) => home.join(name),
        None => file
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .map_or_else(|| PathBuf::from(&name), |dir| dir.join(&name)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn login() -> Option<String> {
        Some("ada".into())
    }

    #[test]
    fn the_login_name_is_the_default_user_and_may_write() {
        let who = resolve(None, false, false, login()).unwrap();
        assert_eq!(who.user, "ada");
        assert_eq!(who.source, "login name");
        assert!(who.writable && !who.foreign);
        let named = resolve(Some("ada".into()), false, false, login()).unwrap();
        assert!(named.writable);
        assert_eq!(named.source, "--user");
    }

    #[test]
    fn another_user_needs_write_unless_temporary() {
        let other = resolve(Some("bob".into()), false, false, login()).unwrap();
        assert!(!other.writable && other.foreign);
        assert!(other.refusal().contains("--write"));
        assert!(
            resolve(Some("bob".into()), true, false, login())
                .unwrap()
                .writable
        );
        let temp = resolve(Some("bob".into()), false, true, login()).unwrap();
        assert!(temp.writable && !temp.foreign);
        assert!(
            !resolve(Some("bob".into()), false, false, None)
                .unwrap()
                .writable
        );
    }

    #[test]
    fn without_a_login_name_the_user_must_be_named() {
        assert!(resolve(None, false, false, None).is_err());
        assert!(resolve(Some(" ".into()), true, false, login()).is_err());
        let var = |name: &str| match name {
            "USER" => Some(" ".to_string()),
            "LOGNAME" => Some("grace".to_string()),
            _ => None,
        };
        assert_eq!(login_name(var).as_deref(), Some("grace"));
        assert_eq!(login_name(|_| None), None);
    }

    #[test]
    fn the_default_database_sits_beside_the_file_or_under_borril_home() {
        assert_eq!(
            default_db(Path::new("/w/fitness.py"), None),
            PathBuf::from("/w/fitness.borril.db")
        );
        assert_eq!(
            default_db(Path::new("coach.json"), Some(" ".into())),
            PathBuf::from("coach.borril.db")
        );
        assert_eq!(
            default_db(Path::new("/w/fitness.py"), Some("/h".into())),
            PathBuf::from("/h/fitness.borril.db")
        );
        assert_eq!(
            default_db(Path::new("/w/fitness.py"), Some("relative".into())),
            PathBuf::from("/w/fitness.borril.db")
        );
    }
}
