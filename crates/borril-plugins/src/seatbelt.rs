//! Seatbelt profiles for the coding plugin's `bash` on macOS.
//!
//! macOS has no bubblewrap. `sandbox-exec` runs a command under a Seatbelt profile, the
//! policy language behind the App Sandbox, so the same policy is written as rules instead of
//! mounts: writes are refused outside the allowed paths, hidden files can't be read, and the
//! network and local sockets are refused when the call may not use them.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

/// The `sandbox-exec` that ships with macOS.
pub const SANDBOX_EXEC: &str = "/usr/bin/sandbox-exec";

const MDNS_RESPONDER: &str = "/private/var/run/mDNSResponder";

/// What a Seatbelt profile lets a command do.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Policy {
    /// Directories the command may write under.
    pub writable: Vec<PathBuf>,
    /// Directories and files the command may read but not write, even inside a writable one.
    pub read_only: Vec<PathBuf>,
    /// Directories and files the command can neither read nor write, nor connect to when they
    /// are or hold sockets.
    pub hidden: Vec<PathBuf>,
    /// Whether the command may use the network.
    pub network: bool,
    /// Whether the command may connect to local sockets outside its writable directories,
    /// such as an SSH or GPG agent.
    pub local_sockets: bool,
}

impl Policy {
    /// Writes the policy as a Seatbelt profile for `sandbox-exec -p`.
    ///
    /// Paths are resolved through links first, because Seatbelt matches the real path:
    /// `/tmp` is `/private/tmp` on macOS. Later rules take precedence over earlier ones, so
    /// read-only and hidden paths win over the writable directories that hold them.
    pub fn profile(&self) -> String {
        let writable: Vec<PathBuf> = self.writable.iter().map(|p| resolve(p)).collect();
        let mut out = String::from("(version 1)\n(allow default)\n");
        out.push_str("(deny file-write*)\n(allow file-write*");
        for path in &writable {
            let _ = write!(out, "\n  (subpath {})", quote(path));
        }
        out.push_str(
            "\n  (literal \"/dev/null\")\n  (literal \"/dev/zero\")\
             \n  (literal \"/dev/dtracehelper\")\n  (regex #\"^/dev/fd/[0-9]+$\"))\n",
        );
        if !self.read_only.is_empty() {
            out.push_str("(deny file-write*");
            for path in &self.read_only {
                let _ = write!(out, "\n  {}", path_filter(&resolve(path)));
            }
            out.push_str(")\n");
        }
        if !self.hidden.is_empty() {
            out.push_str("(deny file-read* file-write*");
            for path in &self.hidden {
                let _ = write!(out, "\n  {}", path_filter(&resolve(path)));
            }
            out.push_str(")\n");
        }
        out.push_str(
            "(deny file-read* file-write* file-ioctl\n  (literal \"/dev/tty\")\
             \n  (regex #\"^/dev/ttys[0-9]+$\"))\n",
        );
        out.push_str("(deny signal)\n(allow signal (target same-sandbox))\n");
        if !self.network {
            out.push_str("(deny network*)\n");
        } else if !self.local_sockets {
            out.push_str("(deny network-outbound (regex #\"^/\"))\n(allow network-outbound");
            let _ = write!(out, "\n  (literal {})", quote(Path::new(MDNS_RESPONDER)));
            for path in &writable {
                let _ = write!(out, "\n  (subpath {})", quote(path));
            }
            out.push_str(")\n");
        }
        if self.network && !self.hidden.is_empty() {
            out.push_str("(deny network-outbound");
            for path in &self.hidden {
                let _ = write!(out, "\n  {}", path_filter(&resolve(path)));
            }
            out.push_str(")\n");
        }
        out
    }
}

fn path_filter(path: &Path) -> String {
    format!("(subpath {})", quote(path))
}

/// Resolves `path` through links, or the longest part of it that exists when it doesn't.
pub fn resolve(path: &Path) -> PathBuf {
    if let Ok(real) = std::fs::canonicalize(path) {
        return real;
    }
    let mut rest: Vec<&std::ffi::OsStr> = Vec::new();
    let mut base = path;
    while let Some(parent) = base.parent() {
        if let Some(name) = base.file_name() {
            rest.push(name);
        }
        if let Ok(real) = std::fs::canonicalize(parent) {
            return rest.iter().rev().fold(real, |acc, name| acc.join(name));
        }
        base = parent;
    }
    path.to_path_buf()
}

fn quote(path: &Path) -> String {
    let mut out = String::from("\"");
    for c in path.to_string_lossy().chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_control() => {
                let _ = write!(out, "\\x{:02x}", u32::from(c));
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn policy(dir: &Path) -> Policy {
        Policy {
            writable: vec![dir.join("project")],
            read_only: vec![dir.join("project/.git")],
            hidden: vec![dir.join("project/.env"), dir.join("secrets")],
            network: false,
            local_sockets: false,
        }
    }

    fn temp() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("borril-seatbelt-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(dir.join("project/.git")).unwrap();
        std::fs::create_dir_all(dir.join("secrets")).unwrap();
        std::fs::write(dir.join("project/.env"), "K=v").unwrap();
        std::fs::canonicalize(dir).unwrap()
    }

    #[test]
    fn writes_are_refused_outside_the_writable_paths() {
        let dir = temp();
        let profile = policy(&dir).profile();
        let deny = profile.find("(deny file-write*)").unwrap();
        let allow = profile.find("(allow file-write*").unwrap();
        assert!(deny < allow, "{profile}");
        assert!(profile.contains(&format!("(subpath \"{}/project\")", dir.display())));
        assert!(profile.contains("(literal \"/dev/null\")"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn read_only_and_hidden_paths_come_after_the_writable_ones() {
        let dir = temp();
        let profile = policy(&dir).profile();
        let allow = profile.find("(allow file-write*").unwrap();
        let git = profile
            .find(&format!("(subpath \"{}/project/.git\")", dir.display()))
            .unwrap();
        let env = profile
            .find(&format!("(subpath \"{}/project/.env\")", dir.display()))
            .unwrap();
        let secrets = profile
            .find(&format!("(subpath \"{}/secrets\")", dir.display()))
            .unwrap();
        assert!(allow < git && git < env && env < secrets, "{profile}");
        assert!(profile.contains("(deny file-read* file-write*\n"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn the_network_is_refused_unless_allowed() {
        let dir = temp();
        let mut p = policy(&dir);
        assert!(p.profile().contains("(deny network*)"));
        p.network = true;
        let profile = p.profile();
        assert!(!profile.contains("(deny network*)"), "{profile}");
        assert!(profile.contains("(deny network-outbound (regex #\"^/\"))"));
        assert!(profile.contains(MDNS_RESPONDER));
        p.local_sockets = true;
        let profile = p.profile();
        let (_, hidden) = profile
            .split_once("(deny network-outbound\n")
            .expect("hidden sockets are refused");
        assert!(
            hidden.contains(&format!("(subpath \"{}/secrets\")", dir.display())),
            "{profile}"
        );
        p.hidden.clear();
        let profile = p.profile();
        assert!(!profile.contains("network"), "{profile}");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn the_terminal_and_other_processes_are_out_of_reach() {
        let profile = Policy::default().profile();
        assert!(profile.contains("(literal \"/dev/tty\")"));
        assert!(profile.contains("(deny signal)\n(allow signal (target same-sandbox))"));
    }

    #[test]
    fn paths_resolve_through_links_even_when_they_do_not_exist_yet() {
        let dir = temp();
        let link = dir.join("link");
        std::os::unix::fs::symlink(dir.join("project"), &link).unwrap();
        assert_eq!(
            resolve(&link.join("new/file")),
            dir.join("project/new/file")
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn quotes_cannot_end_a_string_early() {
        let profile = Policy {
            writable: vec![PathBuf::from("/no/such/a\")(allow file-read* (subpath \"x")],
            ..Policy::default()
        }
        .profile();
        assert!(
            profile.contains("(subpath \"/no/such/a\\\")(allow file-read* (subpath \\\"x\")"),
            "{profile}"
        );
    }
}
