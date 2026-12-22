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

/// The widest a user name is shown, in terminal columns.
pub const NAME_COLUMNS: usize = 24;

fn is_regional(c: char) -> bool {
    ('\u{1f1e6}'..='\u{1f1ff}').contains(&c)
}

fn joins(cluster: &str, c: char) -> bool {
    let Some(previous) = cluster.chars().last() else {
        return false;
    };
    if is_regional(c) {
        return cluster.chars().count() == 1 && is_regional(previous);
    }
    unicode_width::UnicodeWidthChar::width(c) == Some(0)
        || previous == '\u{200d}'
        || ('\u{1f3fb}'..='\u{1f3ff}').contains(&c)
}

fn clusters(text: &str) -> Vec<(String, usize)> {
    let mut out: Vec<(String, usize)> = Vec::new();
    for c in text.chars() {
        let width = if c == '\u{fe0f}' {
            2
        } else {
            unicode_width::UnicodeWidthChar::width(c).unwrap_or(0)
        };
        match out.last_mut() {
            Some((cluster, cluster_width)) if joins(cluster, c) => {
                cluster.push(c);
                *cluster_width = if is_regional(c) {
                    *cluster_width + width
                } else {
                    (*cluster_width).max(width)
                };
            }
            _ => out.push((c.to_string(), width)),
        }
    }
    out
}

/// Shortens `name` to at most `columns` terminal columns by putting an ellipsis in its middle.
///
/// Widths are measured in columns, not characters, and a character is never split from the
/// combining marks, joiners and modifiers that follow it. A name that fits is returned
/// unchanged.
pub fn shorten_middle(name: &str, columns: usize) -> String {
    let parts = clusters(name);
    let total: usize = parts.iter().map(|(_, w)| w).sum();
    if total <= columns {
        return name.to_string();
    }
    if columns == 0 {
        return String::new();
    }
    let room = columns - 1;
    let head_room = room.div_ceil(2);
    let mut head = String::new();
    let mut used = 0;
    let mut taken = 0;
    for (cluster, width) in &parts {
        if used + width > head_room {
            break;
        }
        head.push_str(cluster);
        used += width;
        taken += 1;
    }
    let mut tail: Vec<&str> = Vec::new();
    let mut tail_used = 0;
    for (cluster, width) in parts[taken..].iter().rev() {
        if used + tail_used + width > room {
            break;
        }
        tail.push(cluster);
        tail_used += width;
    }
    tail.reverse();
    format!("{head}…{}", tail.concat())
}

/// The name a user is shown by: cleaned of control characters and shortened to
/// [`NAME_COLUMNS`] columns with an ellipsis in the middle.
pub fn shown_name(user: &str) -> String {
    shorten_middle(crate::sanitize::clean_line(user).trim(), NAME_COLUMNS)
}

fn label_name(label: &str) -> Option<&str> {
    let (name, pid) = label.rsplit_once(" in terminal ")?;
    (!pid.is_empty() && pid.chars().all(|c| c.is_ascii_digit())).then_some(name)
}

/// The name to show for a message or answer that another client sent under `label`, seen by
/// the terminal whose own label is `own`.
///
/// A terminal labels itself with its user's shown name and its process, so a label of the
/// same user from another terminal reads as `another terminal`, another user's as that
/// user's name, and any other client's label as it is.
pub fn sender_name(label: &str, own: Option<&str>) -> String {
    let label = crate::sanitize::clean_line(label);
    match label_name(&label) {
        Some(name) if own.and_then(label_name) == Some(name) => "another terminal".into(),
        Some(name) => name.to_string(),
        None => label,
    }
}

/// The database a file agent keeps its users in when none is named.
///
/// It sits beside the file as `STEM.borril.db`, or under `BORRIL_HOME` when that is set.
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
    fn long_names_are_shortened_in_the_middle_by_width_without_splitting_characters() {
        use unicode_width::UnicodeWidthStr;
        assert_eq!(shown_name("ada"), "ada");
        let exact = "a".repeat(24);
        assert_eq!(shown_name(&exact), exact);
        let long = "abcdefghijklmnopqrstuvwxyz0123";
        let short = shown_name(long);
        assert_eq!(short, "abcdefghijkl…tuvwxyz0123");
        assert_eq!(short.width(), 24);
        let wide = "日本語の名前がとても長いユーザー";
        let short = shown_name(wide);
        assert!(short.width() <= 24, "{short}");
        assert!(short.starts_with("日本語の名前") && short.contains('…'));
        let marks = "e\u{301}".repeat(30);
        let short = shorten_middle(&marks, 7);
        assert_eq!(
            short,
            format!("{}…{}", "e\u{301}".repeat(3), "e\u{301}".repeat(3))
        );
        let family = "\u{1f468}\u{200d}\u{1f469}\u{200d}\u{1f467}";
        let short = shorten_middle(&format!("{family}{}{family}", "x".repeat(20)), 9);
        assert!(
            short.starts_with(family) && short.ends_with(family),
            "{short}"
        );
        assert_eq!(
            shorten_middle("\u{1f1ef}\u{1f1f5}\u{1f1fa}\u{1f1f8}abc", 4),
            "\u{1f1ef}\u{1f1f5}…c"
        );
        assert!(!shown_name("\u{1b}[31mada\n").chars().any(char::is_control));
        assert_eq!(shorten_middle("abc", 0), "");
    }

    #[test]
    fn senders_show_the_user_name_not_the_terminal_label() {
        let own = Some("ada in terminal 9");
        assert_eq!(sender_name("ada in terminal 7", own), "another terminal");
        assert_eq!(sender_name("bob in terminal 7", own), "bob");
        assert_eq!(sender_name("bob in terminal 7", None), "bob");
        assert_eq!(sender_name("gateway", own), "gateway");
        assert_eq!(sender_name("x in terminal y", own), "x in terminal y");
        let long = "u".repeat(80);
        let label = crate::link::terminal_label(&long);
        assert_eq!(sender_name(&label, None), shown_name(&long));
        let own = crate::link::terminal_label(&long);
        assert_eq!(sender_name(&label, Some(&own)), "another terminal");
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
            PathBuf::from("relative/fitness.borril.db")
        );
    }
}
