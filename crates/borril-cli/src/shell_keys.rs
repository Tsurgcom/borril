//! The provider keys of the shell's environment, which Borril takes out of its own and hands
//! to provider-soup alone.
//!
//! They cross a restart of the process, or go to the child that runs the interface, through a
//! socket the receiver reads once, so they are never in an environment or a file.

use borrild::sys;
use std::io::{Read, Write};
use std::os::fd::{AsFd, AsRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::process::Command;
use std::sync::Arc;

/// Names the socket and the process it is for, as `self:PID:FD` or `child:PID:FD`.
const SOCKET_ENV: &str = "BORRIL_SHELL_KEYS_FD";
const MAX_BYTES: u64 = 1024 * 1024;

/// Provider keys found in the environment, by variable.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct ShellKeys(Arc<Vec<(String, String)>>);

impl std::fmt::Debug for ShellKeys {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let names = self.0.iter().map(|(name, _)| name);
        f.debug_list().entries(names).finish()
    }
}

/// Who reads the keys.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Receiver {
    /// This process, after it replaced its program.
    Itself,
    /// A child of this process.
    Child,
}

impl ShellKeys {
    /// The keys `keys`, as variables and values.
    pub fn new(keys: Vec<(String, String)>) -> Self {
        Self(Arc::new(keys))
    }

    /// Every variable and its value.
    pub fn iter(&self) -> impl Iterator<Item = (&str, &str)> {
        self.0.iter().map(|(name, value)| (&**name, &**value))
    }

    /// Lets `command` read the keys with [`from_env`](Self::from_env). Keep what it returns
    /// until the command runs. When the keys cannot be passed on, the command gets none.
    pub fn pass_to(&self, command: &mut Command, receiver: Receiver) -> Option<OwnedFd> {
        command.env_remove(SOCKET_ENV);
        if self.0.is_empty() {
            return None;
        }
        let (mut ours, theirs) = UnixStream::pair().ok()?;
        ours.set_nonblocking(true).ok()?;
        ours.write_all(&serde_json::to_vec(&*self.0).ok()?).ok()?;
        sys::pass_to_children(theirs.as_fd()).ok()?;
        let receiver = match receiver {
            Receiver::Itself => "self",
            Receiver::Child => "child",
        };
        let given = format!("{receiver}:{}:{}", std::process::id(), theirs.as_raw_fd());
        command.env(SOCKET_ENV, given);
        Some(theirs.into())
    }

    /// Takes the keys [`pass_to`](Self::pass_to) handed this process, once. A program that
    /// only inherited the variable gets none.
    pub fn from_env() -> Self {
        Self::take().unwrap_or_default()
    }

    fn take() -> Option<Self> {
        let given = std::env::var(SOCKET_ENV).ok()?;
        let fd = addressed(&given, std::process::id(), sys::current_ppid())?;
        let stream = UnixStream::from(sys::adopt_inherited_fd(fd).ok()?);
        let mut bytes = Vec::new();
        stream.take(MAX_BYTES).read_to_end(&mut bytes).ok()?;
        serde_json::from_slice(&bytes).ok().map(Self::new)
    }
}

fn addressed(given: &str, pid: u32, parent: u32) -> Option<i32> {
    let mut parts = given.split(':');
    let expected = match parts.next()? {
        "self" => pid,
        "child" => parent,
        _ => return None,
    };
    (parts.next()?.parse() == Ok(expected)).then_some(())?;
    parts.next()?.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_process_the_keys_are_for_takes_them() {
        assert_eq!(addressed("self:10:7", 10, 9), Some(7));
        assert_eq!(addressed("child:9:7", 10, 9), Some(7));
        for other in ["self:9:7", "child:10:7", "10:7", "self:10:x", ""] {
            assert_eq!(addressed(other, 10, 9), None, "{other}");
        }
    }

    #[test]
    fn a_command_gets_the_keys_through_the_socket_and_never_in_its_environment() {
        let keys = ShellKeys::new(vec![("OPENAI_API_KEY".into(), "sk-shell-123".into())]);
        assert_eq!(format!("{keys:?}"), r#"["OPENAI_API_KEY"]"#);
        let mut command = Command::new("bash");
        command.args([
            "-c",
            r#"env; fd=${BORRIL_SHELL_KEYS_FD##*:}; cat <&$fd >&2"#,
        ]);
        command.env_clear().env("PATH", "/usr/bin:/bin");
        let held = keys.pass_to(&mut command, Receiver::Child);
        let output = command.output().unwrap();
        drop(held);
        let env = String::from_utf8(output.stdout).unwrap();
        let socket = String::from_utf8(output.stderr).unwrap();
        assert!(!env.contains("sk-shell-123"), "{env}");
        assert_eq!(socket, r#"[["OPENAI_API_KEY","sk-shell-123"]]"#);

        let mut bare = Command::new("env");
        assert!(
            ShellKeys::default()
                .pass_to(&mut bare, Receiver::Child)
                .is_none()
        );
        let env = String::from_utf8(bare.output().unwrap().stdout).unwrap();
        assert!(!env.contains(SOCKET_ENV), "{env}");
    }
}
