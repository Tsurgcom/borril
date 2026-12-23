use crate::shell::{command_views, expand_home, is_interpreter_or_shell, normalize, shell_floor};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::fmt;
use std::str::FromStr;

/// What a permission rule does to the calls it matches.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RuleAction {
    /// Runs the call without asking or judging.
    Allow,
    /// Asks a person, in every permission mode.
    Ask,
    /// Refuses the call. A deny rule wins over every other rule.
    Deny,
}

impl RuleAction {
    /// Returns the action's name as written in a rule.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Allow => "allow",
            Self::Ask => "ask",
            Self::Deny => "deny",
        }
    }
}

impl FromStr for RuleAction {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim() {
            "allow" => Ok(Self::Allow),
            "ask" => Ok(Self::Ask),
            "deny" => Ok(Self::Deny),
            other => Err(format!(
                "unknown rule action '{other}'; expected allow, ask or deny"
            )),
        }
    }
}

/// Where a permission rule comes from. Rules are tried in this order.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RuleScope {
    /// One conversation, until the runtime stops: rules the host adds for it, and "always
    /// allow" answers to its approvals.
    Conversation,
    /// Every conversation in the runtime: the developer's rules, from the active profile's
    /// `[permissions]` table in the config file and from code.
    Developer,
}

impl RuleScope {
    /// Returns the scope's name.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Conversation => "conversation",
            Self::Developer => "developer",
        }
    }
}

impl FromStr for RuleScope {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim() {
            "conversation" => Ok(Self::Conversation),
            "developer" => Ok(Self::Developer),
            other => Err(format!(
                "unknown rule scope '{other}'; expected conversation or developer"
            )),
        }
    }
}

/// An allow, ask or deny rule on a tool and, optionally, its argument.
///
/// Written `TOOL`, `TOOL(PATTERN)`, or either followed by `=allow`, `=ask` or `=deny`, with
/// allow the default: `bash(git status*)`, `edit(src/**)`, `read(~/.ssh/**)=deny`,
/// `mcp__github__*=ask`. `TOOL` is a name in which `*` matches any characters. `PATTERN` is
/// matched against the argument the tool declares as its rule subject: a path, a shell
/// command or a plain value. A rule with a pattern never matches a tool that declares none.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct PermissionRule {
    /// The tool name, where `*` matches any characters.
    pub tool: String,
    /// The pattern on the tool's rule subject, if any.
    pub pattern: Option<String>,
    /// What the rule does.
    pub action: RuleAction,
}

impl PermissionRule {
    /// Creates a rule on every call of a tool.
    pub fn tool(tool: impl Into<String>, action: RuleAction) -> Self {
        Self {
            tool: tool.into(),
            pattern: None,
            action,
        }
    }

    /// Creates a rule on the calls of a tool whose subject matches `pattern`.
    pub fn with_pattern(
        tool: impl Into<String>,
        pattern: impl Into<String>,
        action: RuleAction,
    ) -> Self {
        Self {
            tool: tool.into(),
            pattern: Some(pattern.into()),
            action,
        }
    }

    /// Parses a rule such as `bash(git status*)` or `read(~/.ssh/**)=deny`.
    ///
    /// # Errors
    ///
    /// Returns what is wrong: an empty or invalid tool name, an unclosed or empty pattern, or
    /// an unknown action.
    pub fn parse(text: &str) -> Result<Self, String> {
        text.parse()
    }

    fn matches(&self, tool_name: &str, subject: &Subject<'_>, home: Option<&str>) -> bool {
        if !glob_match(&self.tool, tool_name, false) {
            return false;
        }
        let Some(pattern) = &self.pattern else {
            return true;
        };
        match subject {
            Subject::Bare => false,
            Subject::Text(text) => {
                glob_match(pattern, text, false)
                    || pattern
                        .strip_suffix(" *")
                        .is_some_and(|head| glob_match(head, text, false))
            }
            Subject::Path(path) => path.matches(pattern, home, self.action != RuleAction::Allow),
        }
    }
}

impl FromStr for PermissionRule {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let text = text.trim();
        let (body, action) = match text.rsplit_once('=') {
            Some((body, action))
                if matches!(action.trim(), "allow" | "ask" | "deny")
                    && (body.trim_end().ends_with(')') || !body.contains('(')) =>
            {
                (body.trim(), action.parse()?)
            }
            _ => (text, RuleAction::Allow),
        };
        let (tool, pattern) = match body.split_once('(') {
            Some((tool, rest)) => {
                let Some(pattern) = rest.strip_suffix(')') else {
                    return Err(format!("rule '{text}' has an unclosed '('"));
                };
                if pattern.trim().is_empty() {
                    return Err(format!("rule '{text}' has an empty pattern"));
                }
                (tool.trim(), Some(pattern.trim().to_string()))
            }
            None => (body, None),
        };
        if tool.is_empty()
            || !tool
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | '*' | ':'))
        {
            return Err(format!(
                "rule '{text}' needs a tool name of letters, digits, '_', '-', '.', ':' or '*'"
            ));
        }
        Ok(Self {
            tool: tool.to_string(),
            pattern,
            action,
        })
    }
}

impl fmt::Display for PermissionRule {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.tool)?;
        if let Some(pattern) = &self.pattern {
            write!(f, "({pattern})")?;
        }
        write!(f, "={}", self.action.as_str())
    }
}

impl TryFrom<String> for PermissionRule {
    type Error = String;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        value.parse()
    }
}

impl From<PermissionRule> for String {
    fn from(rule: PermissionRule) -> Self {
        rule.to_string()
    }
}

/// A permission rule together with the scope it comes from.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ScopedRule {
    /// Where the rule comes from.
    pub scope: RuleScope,
    /// The rule.
    pub rule: PermissionRule,
}

/// The argument of a tool that permission rule patterns match, as the tool declares it.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RuleSubject {
    /// A file system path. Relative paths resolve against `root`, and `~` against the home
    /// directory. Patterns without a leading `/` or `~` match the path relative to `root`,
    /// except that one with a `..` segment resolves against `root` like a path.
    Path {
        /// The argument holding the path. A call without it means `root` itself.
        arg: String,
        /// The directory relative paths resolve against.
        root: String,
        /// Whether the tool changes what the path names. Writes outside `root` always ask
        /// unless a rule allows them or the mode is allow-all.
        #[serde(default)]
        write: bool,
        /// Whether reads outside `root` ask unless a rule allows them.
        #[serde(default)]
        ask_outside_root: bool,
    },
    /// A shell command, matched segment by segment.
    Command {
        /// The argument holding the command.
        arg: String,
        /// How the tool runs commands, which lets known-safe commands run without asking,
        /// makes the fixed floor patterns always ask, and binds the files a command reads to
        /// a file tool's path rules. `None` leaves commands to the rules and the mode.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        shell: Option<crate::ShellPolicy>,
    },
    /// Any other argument, matched as text.
    Value {
        /// The argument holding the value.
        arg: String,
    },
    /// A URL, matched by its host: `web_fetch(docs.rs)` or `web_fetch(*.github.com)`.
    ///
    /// The host is lowercased, without port, brackets or a trailing dot. A URL with user
    /// information (`user@host`) or no host has no subject, so only rules on the bare tool
    /// name match it.
    Url {
        /// The argument holding the URL.
        arg: String,
    },
}

/// Returns the host a URL names, as [`RuleSubject::Url`] matches it: lowercased, without
/// port, IPv6 brackets or a trailing dot.
///
/// Returns `None` for text without `scheme://`, an empty host, or user information before
/// the host.
pub fn url_host(url: &str) -> Option<String> {
    let (scheme, rest) = url.trim().split_once("://")?;
    if scheme.is_empty()
        || !scheme
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"+-.".contains(&b))
    {
        return None;
    }
    let authority = &rest[..rest.find(['/', '?', '#', '\\']).unwrap_or(rest.len())];
    if authority.contains('@') {
        return None;
    }
    let host = if let Some(inner) = authority.strip_prefix('[') {
        &inner[..inner.find(']')?]
    } else {
        &authority[..authority.find(':').unwrap_or(authority.len())]
    };
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    (!host.is_empty()).then_some(host)
}

/// What the rules say about one call.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RuleVerdict {
    /// No rule decides the call.
    None,
    /// A rule allows it.
    Allow,
    /// A rule asks, or a compound command is only partly allowed.
    Ask,
    /// A rule denies it.
    Deny(PermissionRule),
}

/// Applies `rules`, in order, to a call: any matching deny rule wins, else the first
/// matching rule decides.
///
/// A shell command is split into its simple commands at `&&`, `||`, `;`, `|`, `&` and line
/// breaks, and each is matched on its words. The call is allowed only when every part is;
/// when only some are, it asks. A command the parser can't vouch for, such as one with
/// `$(…)`, backticks, redirections, variable expansions or leading assignments, is never
/// allowed by a pattern: deny rules still apply to its parts, and an allow on a part asks.
/// Deny rules also apply to the commands inside substitutions, subshells and braces, behind
/// wrappers such as `env`, `timeout` or `xargs`, inside `sh -c`, `eval` and `find -exec`,
/// and to an absolute program path by its file name.
pub fn evaluate_rules(
    rules: &[ScopedRule],
    tool_name: &str,
    args: &Value,
    subject: Option<&RuleSubject>,
    home: Option<&str>,
) -> RuleVerdict {
    if rules.is_empty() {
        return RuleVerdict::None;
    }
    let first = |subject: &Subject<'_>| -> Option<(RuleAction, &PermissionRule)> {
        let mut found: Option<&PermissionRule> = None;
        for scoped in rules {
            if scoped.rule.matches(tool_name, subject, home) {
                if scoped.rule.action == RuleAction::Deny {
                    return Some((RuleAction::Deny, &scoped.rule));
                }
                found.get_or_insert(&scoped.rule);
            }
        }
        found.map(|rule| (rule.action, rule))
    };
    let single = |subject: Subject<'_>| match first(&subject) {
        Some((RuleAction::Deny, rule)) => RuleVerdict::Deny(rule.clone()),
        Some((RuleAction::Ask, _)) => RuleVerdict::Ask,
        Some((RuleAction::Allow, _)) => RuleVerdict::Allow,
        None => RuleVerdict::None,
    };
    match subject {
        None => single(Subject::Bare),
        Some(RuleSubject::Value { arg }) => match args.get(arg) {
            Some(Value::String(text)) => single(Subject::Text(text)),
            Some(other) => single(Subject::Text(&other.to_string())),
            None => single(Subject::Bare),
        },
        Some(RuleSubject::Url { arg }) => {
            match args.get(arg).and_then(Value::as_str).and_then(url_host) {
                Some(host) => single(Subject::Text(&host)),
                None => single(Subject::Bare),
            }
        }
        Some(RuleSubject::Path { arg, root, .. }) => {
            let raw = args.get(arg).and_then(Value::as_str).unwrap_or(".");
            match NormalPath::resolve(raw, root, home) {
                Some(path) => single(Subject::Path(path)),
                None => single(Subject::Bare),
            }
        }
        Some(RuleSubject::Command { arg, .. }) => {
            let command = args.get(arg).and_then(Value::as_str).unwrap_or("");
            let (parts, vouched) = split_command(command);
            let mut actions = Vec::with_capacity(parts.len());
            for part in &parts {
                match first(&Subject::Text(part)) {
                    Some((RuleAction::Deny, rule)) => return RuleVerdict::Deny(rule.clone()),
                    found => actions.push(found.map(|(action, _)| action)),
                }
            }
            for view in command_views(command) {
                if let Some(scoped) = rules.iter().find(|scoped| {
                    scoped.rule.action == RuleAction::Deny
                        && scoped.rule.matches(tool_name, &Subject::Text(&view), home)
                }) {
                    return RuleVerdict::Deny(scoped.rule.clone());
                }
            }
            if !vouched {
                return match first(&Subject::Bare) {
                    Some((RuleAction::Deny, rule)) => RuleVerdict::Deny(rule.clone()),
                    Some((RuleAction::Allow, _)) => RuleVerdict::Allow,
                    Some((RuleAction::Ask, _)) => RuleVerdict::Ask,
                    None if actions.iter().any(Option::is_some) => RuleVerdict::Ask,
                    None => RuleVerdict::None,
                };
            }
            if actions.contains(&Some(RuleAction::Ask)) {
                RuleVerdict::Ask
            } else if actions.iter().all(|a| *a == Some(RuleAction::Allow)) {
                RuleVerdict::Allow
            } else if actions.iter().any(Option::is_some) {
                RuleVerdict::Ask
            } else {
                RuleVerdict::None
            }
        }
    }
}

/// Returns whether a call's path lies outside the root its tool declares, and whether that
/// should ask: always for writes, and for reads when the tool asks for it.
pub fn outside_root_asks(subject: Option<&RuleSubject>, args: &Value, home: Option<&str>) -> bool {
    let Some(RuleSubject::Path {
        arg,
        root,
        write,
        ask_outside_root,
    }) = subject
    else {
        return false;
    };
    if !*write && !*ask_outside_root {
        return false;
    }
    let raw = args.get(arg).and_then(Value::as_str).unwrap_or(".");
    NormalPath::resolve(raw, root, home).is_none_or(|path| path.relative.is_none())
}

/// Suggests the rule an "always allow" answer would add for a call: the command's first two
/// words followed by ` *` for a shell command, the exact path or value otherwise, or the bare
/// tool name for a tool without a subject.
///
/// Returns `None` for a command the parser can't vouch for or that has several parts, since
/// no single prefix would describe it, and for a path, value or host containing `*`, `?` or
/// `[`, which a pattern would read as a wildcard.
pub fn suggest_rule(
    tool_name: &str,
    args: &Value,
    subject: Option<&RuleSubject>,
    home: Option<&str>,
) -> Option<PermissionRule> {
    let pattern = match subject {
        None => return Some(PermissionRule::tool(tool_name, RuleAction::Allow)),
        Some(RuleSubject::Value { arg }) => match args.get(arg)? {
            Value::String(text) => text.clone(),
            other => other.to_string(),
        },
        Some(RuleSubject::Url { arg }) => url_host(args.get(arg)?.as_str()?)?,
        Some(RuleSubject::Path { arg, root, .. }) => {
            let raw = args.get(arg).and_then(Value::as_str).unwrap_or(".");
            let path = NormalPath::resolve(raw, root, home)?;
            path.relative.unwrap_or(path.absolute)
        }
        Some(RuleSubject::Command { arg, shell }) => {
            let command = args.get(arg).and_then(Value::as_str)?;
            let (parts, vouched) = split_command(command);
            if !vouched || parts.len() != 1 || runs_other_code(&parts[0]) {
                return None;
            }
            if shell_floor(command, shell.as_ref(), home).is_some() {
                return None;
            }
            let words: Vec<&str> = parts[0].split(' ').take(2).collect();
            if words.iter().any(|w| w.contains(['*', '?', '['])) {
                return None;
            }
            return Some(PermissionRule::with_pattern(
                tool_name,
                format!("{} *", words.join(" ")),
                RuleAction::Allow,
            ));
        }
    };
    if pattern.contains(['*', '?', '[']) {
        return None;
    }
    Some(PermissionRule::with_pattern(
        tool_name,
        pattern,
        RuleAction::Allow,
    ))
}

const WRAPPERS: &[&str] = &[
    "env",
    "xargs",
    "sudo",
    "doas",
    "su",
    "pkexec",
    "run0",
    "nohup",
    "timeout",
    "nice",
    "ionice",
    "exec",
    "eval",
    "source",
    ".",
    "command",
    "builtin",
    "time",
    "watch",
    "strace",
    "ltrace",
    "chroot",
    "setsid",
    "stdbuf",
    "unbuffer",
    "flock",
    "parallel",
    "script",
    "ssh",
    "taskset",
    "chrt",
    "unshare",
    "nsenter",
    "systemd-run",
    "runuser",
    "sg",
    "newgrp",
    "fakeroot",
    "uvx",
    "npx",
    "bunx",
    "pnpx",
    "nix-shell",
];

const RUNNER_SUBCOMMANDS: &[(&str, &[&str])] = &[
    ("uv", &["run", "tool"]),
    ("npm", &["exec", "x", "explore"]),
    ("pnpm", &["exec", "dlx"]),
    ("yarn", &["dlx", "exec", "node"]),
    ("bundle", &["exec"]),
    ("bundler", &["exec"]),
    ("poetry", &["run", "shell"]),
    ("pipenv", &["run", "shell"]),
    ("pdm", &["run"]),
    ("hatch", &["run", "shell"]),
    ("pipx", &["run"]),
    ("conda", &["run"]),
    ("mamba", &["run"]),
    ("micromamba", &["run"]),
    ("mise", &["exec", "x", "run", "r"]),
    ("rtx", &["exec", "x", "run", "r"]),
    ("docker", &["exec", "run", "compose"]),
    ("podman", &["exec", "run", "compose"]),
    ("nerdctl", &["exec", "run", "compose"]),
    ("docker-compose", &["exec", "run"]),
    ("kubectl", &["exec", "run", "debug"]),
    ("oc", &["exec", "run", "debug"]),
    ("nix", &["run", "shell", "develop", "eval"]),
];

const CODE_IN_ARGS: &[&str] = &[
    "awk", "gawk", "mawk", "nawk", "sed", "gsed", "find", "fd", "fdfind", "rg", "tar", "vim", "vi",
    "nvim", "emacs", "less", "more", "man", "make", "gdb", "expect",
];

fn runs_other_code(command: &str) -> bool {
    let words: Vec<&str> = command.split(' ').filter(|w| !w.is_empty()).collect();
    let Some(first) = words.first() else {
        return true;
    };
    let program = first.rsplit('/').next().unwrap_or(first);
    if is_interpreter_or_shell(program)
        || WRAPPERS.contains(&program)
        || CODE_IN_ARGS.contains(&program)
    {
        return true;
    }
    if program == "git" {
        return words.get(1).is_none_or(|w| w.starts_with('-'));
    }
    if let Some((_, subcommands)) = RUNNER_SUBCOMMANDS.iter().find(|(name, _)| *name == program) {
        return words
            .get(1)
            .is_none_or(|w| w.starts_with('-') || subcommands.contains(w));
    }
    false
}

enum Subject<'a> {
    Bare,
    Text(&'a str),
    Path(NormalPath),
}

struct NormalPath {
    absolute: String,
    relative: Option<String>,
    root: String,
}

impl NormalPath {
    fn resolve(raw: &str, root: &str, home: Option<&str>) -> Option<Self> {
        let root = normalize(root)?;
        let expanded = expand_home(raw.trim(), home);
        let joined = if expanded.starts_with('/') {
            expanded
        } else {
            format!("{root}/{expanded}")
        };
        let absolute = normalize(&joined)?;
        let relative = if absolute == root {
            Some(".".to_string())
        } else if root == "/" {
            Some(absolute[1..].to_string())
        } else {
            absolute
                .strip_prefix(&root)
                .and_then(|rest| rest.strip_prefix('/'))
                .map(str::to_string)
        };
        Some(Self {
            absolute,
            relative,
            root,
        })
    }

    fn matches(&self, pattern: &str, home: Option<&str>, loose: bool) -> bool {
        let glob = |pattern: &str, path: &str| {
            if loose {
                path_overlaps(pattern, path)
            } else {
                path_glob(pattern, path)
            }
        };
        let mut pattern = expand_home(pattern, home);
        if !pattern.starts_with('/') && pattern.split('/').any(|segment| segment == "..") {
            pattern = format!("{}/{pattern}", self.root);
        }
        if pattern.starts_with('/') {
            return normalize(&pattern).is_some_and(|p| glob(&p, &self.absolute))
                || glob(&pattern, &self.absolute);
        }
        let pattern = pattern.strip_prefix("./").unwrap_or(&pattern);
        self.relative
            .as_deref()
            .is_some_and(|relative| glob(pattern, relative))
    }
}

fn path_glob(pattern: &str, path: &str) -> bool {
    if let Some(dir) = pattern.strip_suffix("/**")
        && glob_match(dir, path, true)
    {
        return true;
    }
    glob_match(pattern, path, true)
}

fn path_overlaps(pattern: &str, path: &str) -> bool {
    if !path.contains(['*', '?', '[']) {
        return path_glob(pattern, path);
    }
    if let Some(dir) = pattern.strip_suffix("/**")
        && glob_overlap(dir, path)
    {
        return true;
    }
    glob_overlap(pattern, path)
}

const MAX_GLOB_PATH: usize = 4096;

/// A path longer than any file system takes counts as overlapping, so deny and ask rules hold.
fn glob_overlap(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    if t.len() > MAX_GLOB_PATH {
        return true;
    }
    let mut memo = vec![vec![[None; 2]; t.len() + 1]; p.len() + 1];
    overlap_at(&p, &t, 0, 0, false, &mut memo)
}

fn text_unit(t: &[char], ti: usize) -> usize {
    if t[ti] == '['
        && let Some(close) = t[ti + 1..].iter().skip(1).position(|c| *c == ']')
    {
        return close + 3;
    }
    1
}

fn overlap_at(
    p: &[char],
    t: &[char],
    pi: usize,
    ti: usize,
    taken: bool,
    memo: &mut Vec<Vec<[Option<bool>; 2]>>,
) -> bool {
    if let Some(known) = memo[pi][ti][usize::from(taken)] {
        return known;
    }
    let hides_dot = ti < t.len() && (ti == 0 || t[ti - 1] == '/') && !taken;
    let result = if pi == p.len() && ti == t.len() {
        true
    } else if pi < p.len() && p[pi] == '*' {
        let double = p.get(pi + 1) == Some(&'*');
        let next = if double { pi + 2 } else { pi + 1 };
        (double && p.get(next) == Some(&'/') && overlap_at(p, t, next + 1, ti, false, memo))
            || overlap_at(p, t, next, ti, taken, memo)
            || (ti < t.len()
                && (double || t[ti] != '/')
                && overlap_at(p, t, pi, ti + text_unit(t, ti), false, memo))
    } else if ti < t.len() && t[ti] == '*' {
        overlap_at(p, t, pi, ti + 1, false, memo)
            || (pi < p.len()
                && p[pi] != '/'
                && !(hides_dot && p[pi] == '.')
                && overlap_at(p, t, pi + 1, ti, true, memo))
    } else if pi < p.len() && ti < t.len() {
        let unit = text_unit(t, ti);
        let fits = if unit > 1 || t[ti] == '?' {
            p[pi] != '/' && !(hides_dot && p[pi] == '.')
        } else {
            p[pi] == t[ti] || (p[pi] == '?' && t[ti] != '/')
        };
        fits && overlap_at(p, t, pi + 1, ti + unit, false, memo)
    } else {
        false
    };
    memo[pi][ti][usize::from(taken)] = Some(result);
    result
}

/// Matches `text` against a glob where `*` matches any run of characters, `?` one, and,
/// with `paths`, `*` and `?` stop at `/` while `**` crosses it.
pub fn glob_match(pattern: &str, text: &str, paths: bool) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let mut memo = vec![vec![None; t.len() + 1]; p.len() + 1];
    glob_at(&p, &t, 0, 0, paths, &mut memo)
}

fn glob_at(
    p: &[char],
    t: &[char],
    pi: usize,
    ti: usize,
    paths: bool,
    memo: &mut Vec<Vec<Option<bool>>>,
) -> bool {
    if let Some(known) = memo[pi][ti] {
        return known;
    }
    let result = if pi == p.len() {
        ti == t.len()
    } else if p[pi] == '*' {
        let double = paths && p.get(pi + 1) == Some(&'*');
        if double {
            let mut next = pi + 2;
            if p.get(next) == Some(&'/') {
                next += 1;
                if glob_at(p, t, next, ti, paths, memo) {
                    memo[pi][ti] = Some(true);
                    return true;
                }
                next -= 1;
            }
            (ti..=t.len()).any(|k| glob_at(p, t, next, k, paths, memo))
        } else {
            let mut k = ti;
            loop {
                if glob_at(p, t, pi + 1, k, paths, memo) {
                    break true;
                }
                if k == t.len() || (paths && t[k] == '/') {
                    break false;
                }
                k += 1;
            }
        }
    } else if ti < t.len() && (p[pi] == t[ti] || (p[pi] == '?' && !(paths && t[ti] == '/'))) {
        glob_at(p, t, pi + 1, ti + 1, paths, memo)
    } else {
        false
    };
    memo[pi][ti] = Some(result);
    result
}

pub(crate) const SAFE_REDIRECTS: &[&str] = &[
    ">/dev/null",
    "2>/dev/null",
    "2>&1",
    "1>&2",
    ">&2",
    "&>/dev/null",
];

/// Splits a shell command into its simple commands, each as its words joined by one space,
/// and says whether the split can be trusted.
///
/// The split is not trusted when the command uses substitutions, expansions, redirections
/// other than to `/dev/null` or between output streams, subshells, braces, here-documents,
/// leading variable assignments, or has an unclosed quote.
pub fn split_command(command: &str) -> (Vec<String>, bool) {
    let mut parts: Vec<String> = Vec::new();
    let mut words: Vec<String> = Vec::new();
    let mut word = String::new();
    let mut in_word = false;
    let mut vouched = true;
    let mut chars = command.chars().peekable();
    let finish_word = |word: &mut String, in_word: &mut bool, words: &mut Vec<String>| {
        if *in_word {
            words.push(std::mem::take(word));
            *in_word = false;
        }
    };
    let finish_part = |words: &mut Vec<String>, parts: &mut Vec<String>, vouched: &mut bool| {
        if words.is_empty() {
            return;
        }
        let mut kept: Vec<String> = Vec::with_capacity(words.len());
        for w in words.drain(..) {
            if SAFE_REDIRECTS.contains(&w.as_str()) {
                continue;
            }
            kept.push(w);
        }
        if let Some(first) = kept.first()
            && first.contains('=')
            && !first.starts_with('=')
        {
            *vouched = false;
        }
        if !kept.is_empty() {
            parts.push(kept.join(" "));
        }
    };
    while let Some(c) = chars.next() {
        match c {
            '\'' => {
                in_word = true;
                let mut closed = false;
                for d in chars.by_ref() {
                    if d == '\'' {
                        closed = true;
                        break;
                    }
                    word.push(d);
                }
                if !closed {
                    vouched = false;
                }
            }
            '"' => {
                in_word = true;
                let mut closed = false;
                while let Some(d) = chars.next() {
                    match d {
                        '"' => {
                            closed = true;
                            break;
                        }
                        '$' | '`' => {
                            vouched = false;
                            word.push(d);
                        }
                        '\\' => {
                            if let Some(e) = chars.next()
                                && e != '\n'
                            {
                                word.push(e);
                            }
                        }
                        _ => word.push(d),
                    }
                }
                if !closed {
                    vouched = false;
                }
            }
            '\\' => match chars.next() {
                Some('\n') => {}
                None => in_word = true,
                Some(e) => {
                    in_word = true;
                    word.push(e);
                }
            },
            '$' | '`' | '(' | ')' | '{' | '}' | '<' => {
                vouched = false;
                in_word = true;
                word.push(c);
            }
            '>' => {
                in_word = true;
                word.push(c);
                while let Some(&d) = chars.peek() {
                    if d == '>' || d == '&' || d.is_ascii_digit() {
                        word.push(d);
                        chars.next();
                    } else {
                        break;
                    }
                }
                if word.ends_with('>') || word.ends_with(">>") {
                    while chars.peek().is_some_and(|d| *d == ' ' || *d == '\t') {
                        chars.next();
                    }
                }
                let mut target = String::new();
                while let Some(&d) = chars.peek() {
                    if matches!(d, ' ' | '\t' | '\n' | ';' | '&' | '|') {
                        break;
                    }
                    target.push(d);
                    chars.next();
                }
                word.push_str(&target);
                if !SAFE_REDIRECTS.contains(&word.as_str()) {
                    vouched = false;
                }
            }
            ';' | '\n' => {
                finish_word(&mut word, &mut in_word, &mut words);
                finish_part(&mut words, &mut parts, &mut vouched);
            }
            '&' => {
                if word.ends_with('>')
                    || word.ends_with(|d: char| d.is_ascii_digit()) && word.contains('>')
                {
                    word.push(c);
                    continue;
                }
                if chars.peek() == Some(&'>') {
                    in_word = true;
                    word.push(c);
                    continue;
                }
                if chars.peek() == Some(&'&') {
                    chars.next();
                }
                finish_word(&mut word, &mut in_word, &mut words);
                finish_part(&mut words, &mut parts, &mut vouched);
            }
            '|' => {
                if chars.peek() == Some(&'|') || chars.peek() == Some(&'&') {
                    chars.next();
                }
                finish_word(&mut word, &mut in_word, &mut words);
                finish_part(&mut words, &mut parts, &mut vouched);
            }
            ' ' | '\t' => finish_word(&mut word, &mut in_word, &mut words),
            '#' if !in_word => {
                for d in chars.by_ref() {
                    if d == '\n' {
                        break;
                    }
                }
                finish_word(&mut word, &mut in_word, &mut words);
                finish_part(&mut words, &mut parts, &mut vouched);
            }
            _ => {
                in_word = true;
                word.push(c);
            }
        }
    }
    finish_word(&mut word, &mut in_word, &mut words);
    finish_part(&mut words, &mut parts, &mut vouched);
    if parts.is_empty() {
        parts.push(String::new());
    }
    (parts, vouched)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn rules(list: &[&str]) -> Vec<ScopedRule> {
        list.iter()
            .map(|r| ScopedRule {
                scope: RuleScope::Developer,
                rule: r.parse().unwrap(),
            })
            .collect()
    }

    #[test]
    fn url_subjects_match_the_host() {
        assert_eq!(
            url_host("https://Docs.RS./std?x").as_deref(),
            Some("docs.rs")
        );
        assert_eq!(url_host("http://[::1]:8080/").as_deref(), Some("::1"));
        assert_eq!(
            url_host("http://127.0.0.1:9/a").as_deref(),
            Some("127.0.0.1")
        );
        assert_eq!(url_host("https://docs.rs@evil.com/"), None);
        assert_eq!(url_host("docs.rs/std"), None);
        assert_eq!(url_host("https:///path"), None);
        let subject = RuleSubject::Url { arg: "url".into() };
        let rules = rules(&[
            "web_fetch(*.github.com)",
            "web_fetch(docs.rs)",
            "web_fetch(evil.com)=deny",
        ]);
        let verdict = |url: &str| {
            evaluate_rules(
                &rules,
                "web_fetch",
                &json!({ "url": url }),
                Some(&subject),
                None,
            )
        };
        assert_eq!(verdict("https://docs.rs/serde"), RuleVerdict::Allow);
        assert_eq!(verdict("https://api.github.com/x"), RuleVerdict::Allow);
        assert_eq!(verdict("https://docs.rs.evil.net/"), RuleVerdict::None);
        assert_eq!(verdict("https://docs.rs@evil.com/"), RuleVerdict::None);
        assert!(matches!(
            verdict("http://EVIL.com:80/"),
            RuleVerdict::Deny(_)
        ));
        assert_eq!(
            suggest_rule(
                "web_fetch",
                &json!({"url": "https://docs.rs/a"}),
                Some(&subject),
                None
            ),
            Some(PermissionRule::with_pattern(
                "web_fetch",
                "docs.rs",
                RuleAction::Allow
            ))
        );
    }

    fn bash() -> RuleSubject {
        RuleSubject::Command {
            arg: "command".into(),
            shell: None,
        }
    }

    fn edit() -> RuleSubject {
        RuleSubject::Path {
            arg: "path".into(),
            root: "/proj".into(),
            write: true,
            ask_outside_root: true,
        }
    }

    fn on_bash(list: &[&str], command: &str) -> RuleVerdict {
        evaluate_rules(
            &rules(list),
            "bash",
            &json!({ "command": command }),
            Some(&bash()),
            None,
        )
    }

    fn on_edit(list: &[&str], path: &str) -> RuleVerdict {
        evaluate_rules(
            &rules(list),
            "edit",
            &json!({ "path": path }),
            Some(&edit()),
            Some("/home/me"),
        )
    }

    #[test]
    fn an_endless_wildcard_path_is_denied_without_recursing() {
        let long = format!("/proj/{}*", "a".repeat(200_000));
        assert!(matches!(
            on_edit(&["edit(secret/**)=deny"], &long),
            RuleVerdict::Deny(_)
        ));
    }

    #[test]
    fn deny_rules_see_past_assignments_and_keywords() {
        for command in [
            "X=1 git push",
            "if true; then git push; fi",
            "true && \\\n git push",
        ] {
            assert!(
                matches!(
                    on_bash(&["bash(git push*)=deny", "bash"], command),
                    RuleVerdict::Deny(_)
                ),
                "{command}"
            );
        }
    }

    #[test]
    fn rules_parse_and_print_canonically() {
        let cases = [
            ("bash(git status*)", "bash(git status*)=allow"),
            ("read(~/.ssh/**)=deny", "read(~/.ssh/**)=deny"),
            ("mcp__github__*=ask", "mcp__github__*=ask"),
            (" edit ( src/** ) = allow ", "edit(src/**)=allow"),
            ("bash(echo a=b)", "bash(echo a=b)=allow"),
            ("bash(f (x))=deny", "bash(f (x))=deny"),
        ];
        for (input, canonical) in cases {
            let rule = PermissionRule::parse(input).unwrap();
            assert_eq!(rule.to_string(), canonical, "{input}");
            assert_eq!(PermissionRule::parse(canonical).unwrap(), rule);
        }
        for bad in ["", "bash(", "bash()", "ba sh", "bash(x)=maybe", "(x)"] {
            assert!(PermissionRule::parse(bad).is_err(), "{bad}");
        }
        let rule: PermissionRule = serde_json::from_value(json!("edit(src/**)=ask")).unwrap();
        assert_eq!(
            serde_json::to_value(&rule).unwrap(),
            json!("edit(src/**)=ask")
        );
    }

    #[test]
    fn globs_respect_path_separators_only_for_paths() {
        assert!(glob_match("src/*.rs", "src/a.rs", true));
        assert!(!glob_match("src/*.rs", "src/x/a.rs", true));
        assert!(glob_match("src/**", "src/x/a.rs", true));
        assert!(glob_match("src/**/a.rs", "src/a.rs", true));
        assert!(glob_match("src/**/a.rs", "src/x/y/a.rs", true));
        assert!(glob_match("git status*", "git status --short", false));
        assert!(glob_match(
            "mcp__github__*",
            "mcp__github__create_issue",
            false
        ));
        assert!(!glob_match("mcp__github__*", "mcp__gitlab__x", false));
        assert!(path_glob("src/**", "src"));
    }

    #[test]
    fn mcp_rules_name_a_whole_server_or_one_of_its_tools() {
        let list = rules(&[
            "mcp__github__list_*",
            "mcp__github__*=ask",
            "mcp__shell__*=deny",
        ]);
        let verdict = |tool: &str| evaluate_rules(&list, tool, &json!({}), None, None);
        assert_eq!(verdict("mcp__github__list_issues"), RuleVerdict::Allow);
        assert_eq!(verdict("mcp__github__create_issue"), RuleVerdict::Ask);
        assert_eq!(
            verdict("mcp__shell__run"),
            RuleVerdict::Deny("mcp__shell__*=deny".parse().unwrap())
        );
        assert_eq!(verdict("mcp__gitlab__list_issues"), RuleVerdict::None);
    }

    #[test]
    fn interpreters_and_wrappers_get_no_always_allow_suggestion() {
        let suggest = |command: &str| {
            suggest_rule("bash", &json!({ "command": command }), Some(&bash()), None)
                .map(|r| r.to_string())
        };
        assert_eq!(
            suggest("git status --short").as_deref(),
            Some("bash(git status *)=allow")
        );
        assert_eq!(
            suggest("cargo test -p x").as_deref(),
            Some("bash(cargo test *)=allow")
        );
        assert_eq!(
            suggest("cargo test --lib").as_deref(),
            Some("bash(cargo test *)=allow")
        );
        assert_eq!(
            suggest("git status").as_deref(),
            Some("bash(git status *)=allow")
        );
        assert_eq!(suggest("uv sync").as_deref(), Some("bash(uv sync *)=allow"));
        assert_eq!(
            suggest("docker ps").as_deref(),
            Some("bash(docker ps *)=allow")
        );
        assert_eq!(
            suggest("kubectl get pods").as_deref(),
            Some("bash(kubectl get *)=allow")
        );
        assert_eq!(
            suggest("npm test").as_deref(),
            Some("bash(npm test *)=allow")
        );
        for command in [
            "python -c 'import os'",
            "python3 script.py",
            "python3.12 -c 'print(1)'",
            "python3.13t -c 'print(1)'",
            "/usr/bin/python3 -m http.server",
            "/usr/bin/python3.12 script.py",
            "perl5.38 -e '1'",
            "ruby3.3 -e '1'",
            "php8.3 -r '1'",
            "lua5.4 -e '1'",
            "node20 -e '1'",
            "node -e 1",
            "ruby -e 1",
            "perl -e 1",
            "bash -c ls",
            "sh run.sh",
            "zsh -c ls",
            "ash -c 'echo hi'",
            "mksh -c 'echo'",
            "/bin/ash -c 'echo hi'",
            "env FOO=1 ls",
            "xargs rm",
            "sudo ls",
            "nohup ls",
            "timeout 5 ls",
            "nice ls",
            "exec ls",
            "eval ls",
            "source env.sh",
            ". env.sh",
            "git -c core.pager=x log",
            "git --exec-path=/tmp log",
            "git",
            "find . -exec rm {} +",
            "find . -execdir rm {} +",
            "find . -ok rm {} +",
            "find . -name x",
            "awk 1 file",
            "sed -e s/a/b/ file",
            "sed -n w/tmp/x file",
            "uv run scripts/gen.py",
            "uv tool run ruff",
            "uv --offline run scripts/gen.py",
            "uv",
            "npx -y cowsay hi",
            "bundle exec rake test",
            "poetry run pytest",
            "pipx run black .",
            "npm exec eslint",
            "npm x eslint",
            "pnpm exec vite",
            "pnpm dlx create-x",
            "pnpx create-x",
            "yarn dlx create-x",
            "yarn exec vite",
            "bunx foo",
            "uvx ruff",
            "pipenv run pytest",
            "pdm run test",
            "hatch run test",
            "conda run python",
            "mamba run python",
            "micromamba run python",
            "mise exec -- node x.js",
            "mise x -- node x.js",
            "docker exec web ls",
            "docker run alpine ls",
            "docker --context prod exec web ls",
            "podman exec web ls",
            "podman run alpine ls",
            "kubectl exec pod -- ls",
            "kubectl run pod --image=alpine",
            "kubectl -n prod exec pod -- ls",
            "nix run nixpkgs#hello",
            "nix shell nixpkgs#hello",
            "nix develop",
            "nix-shell -p hello",
        ] {
            assert_eq!(suggest(command), None, "{command}");
        }
    }

    #[test]
    fn deny_wins_over_an_earlier_allow_and_the_first_match_decides_the_rest() {
        assert_eq!(
            on_bash(&["bash(git*)", "bash(git push*)=deny"], "git push"),
            RuleVerdict::Deny("bash(git push*)=deny".parse().unwrap())
        );
        assert_eq!(
            on_bash(&["bash(git*)", "bash(git push*)=ask"], "git push"),
            RuleVerdict::Allow
        );
        assert_eq!(
            on_bash(&["bash(git push*)=ask", "bash(git*)"], "git push"),
            RuleVerdict::Ask
        );
        assert_eq!(
            on_bash(&["bash(cargo test*)"], "git push"),
            RuleVerdict::None
        );
        assert_eq!(
            on_bash(&["bash=deny", "bash(ls*)"], "ls"),
            RuleVerdict::Deny("bash=deny".parse().unwrap())
        );
    }

    #[test]
    fn deny_rules_reach_commands_inside_substitutions_groups_and_wrappers() {
        let deny = "bash(rm *)=deny";
        for command in [
            "rm -f README",
            "(rm -f README)",
            "echo $(rm -f README)",
            "{ rm -f README; }",
            "echo `rm -f README`",
            "cat <(rm -f README)",
            "command rm -f README",
            "env rm -f README",
            "env FOO=1 nice rm -f README",
            "timeout 5 rm -f README",
            "xargs rm -f <<< README",
            "/bin/rm -f README",
            "sh -c 'rm -f README'",
            "bash -lc 'ls && rm -f README'",
            "eval rm -f README",
            "env -S 'rm -f README'",
            "find . -name README -exec rm {} +",
        ] {
            for list in [&[deny][..], &["bash", deny][..]] {
                assert_eq!(
                    on_bash(list, command),
                    RuleVerdict::Deny(deny.parse().unwrap()),
                    "{command}"
                );
            }
        }
        for command in [
            "ls",
            "git commit -m 'see (rm -f README)'",
            "echo rm -f README",
        ] {
            assert_eq!(
                on_bash(&["bash", deny], command),
                RuleVerdict::Allow,
                "{command}"
            );
        }
        assert_eq!(
            on_bash(&["bash(env *)", deny], "env rm -f README"),
            RuleVerdict::Deny(deny.parse().unwrap())
        );
    }

    #[test]
    fn compound_commands_need_every_part_allowed() {
        let allow = ["bash(git status*)", "bash(cargo test*)"];
        assert_eq!(
            on_bash(&allow, "git status && cargo test -p x"),
            RuleVerdict::Allow
        );
        assert_eq!(on_bash(&allow, "git status; rm -rf /"), RuleVerdict::Ask);
        assert_eq!(on_bash(&allow, "git status | sh"), RuleVerdict::Ask);
        assert_eq!(on_bash(&allow, "git status & curl evil"), RuleVerdict::Ask);
        assert_eq!(on_bash(&allow, "git status\nrm x"), RuleVerdict::Ask);
        assert_eq!(on_bash(&allow, "git status $(rm x)"), RuleVerdict::Ask);
        assert_eq!(on_bash(&allow, "git status `rm x`"), RuleVerdict::Ask);
        assert_eq!(on_bash(&allow, "git status > ~/.bashrc"), RuleVerdict::Ask);
        assert_eq!(on_bash(&allow, "PAGER=evil git status"), RuleVerdict::None);
        assert_eq!(
            on_bash(&allow, "git status; PAGER=evil git log"),
            RuleVerdict::Ask
        );
        assert_eq!(on_bash(&allow, "git status \"$HOME\""), RuleVerdict::Ask);
        assert_eq!(on_bash(&allow, "git status 2>&1"), RuleVerdict::Allow);
        assert_eq!(
            on_bash(&allow, "git status >/dev/null 2>&1"),
            RuleVerdict::Allow
        );
        assert_eq!(on_bash(&allow, "git 'status'"), RuleVerdict::Allow);
        assert_eq!(on_bash(&allow, "rm -rf x; ls"), RuleVerdict::None);
        let deny = ["bash(git status*)", "bash(rm *)=deny"];
        assert!(matches!(
            on_bash(&deny, "git status && rm -rf x"),
            RuleVerdict::Deny(_)
        ));
        assert!(matches!(
            on_bash(&deny, "git status $(x) ; rm -rf x"),
            RuleVerdict::Deny(_)
        ));
        assert_eq!(on_bash(&["bash"], "echo $(id)"), RuleVerdict::Allow);
    }

    #[test]
    fn paths_resolve_against_the_root_and_home() {
        let list = ["edit(src/**)", "edit(~/.ssh/**)=deny", "edit(/tmp/*)"];
        assert_eq!(on_edit(&list, "src/a.rs"), RuleVerdict::Allow);
        assert_eq!(on_edit(&list, "/proj/src/x/a.rs"), RuleVerdict::Allow);
        assert_eq!(on_edit(&list, "./src/../src/a.rs"), RuleVerdict::Allow);
        assert_eq!(on_edit(&list, "src/../../etc/passwd"), RuleVerdict::None);
        assert!(matches!(
            on_edit(&list, "~/.ssh/id_rsa"),
            RuleVerdict::Deny(_)
        ));
        assert!(matches!(
            on_edit(&list, "/home/me/.ssh/config"),
            RuleVerdict::Deny(_)
        ));
        assert!(matches!(
            on_edit(&list, "../home/me/.ssh/config"),
            RuleVerdict::Deny(_)
        ));
        assert!(matches!(
            on_edit(&list, "../../home/me/.ssh/config"),
            RuleVerdict::Deny(_)
        ));
        assert_eq!(on_edit(&list, "/tmp/x"), RuleVerdict::Allow);
        assert_eq!(on_edit(&list, "README.md"), RuleVerdict::None);
        let args = |p: &str| json!({ "path": p });
        assert!(!outside_root_asks(Some(&edit()), &args("src/a"), None));
        assert!(outside_root_asks(Some(&edit()), &args("../a"), None));
        assert!(outside_root_asks(Some(&edit()), &args("/etc/x"), None));
        assert!(!outside_root_asks(Some(&edit()), &json!({}), None));
    }

    #[test]
    fn a_glob_in_a_path_meets_every_deny_or_ask_rule_it_could_expand_into() {
        let deny = ["edit(**/.env*)=deny", "edit(secrets/**)=deny"];
        for path in [
            ".en?",
            ".e*",
            "*",
            "config/.en[vx]",
            "secret?/prod.conf",
            "s*/prod.conf",
            "*/prod.conf",
            "secrets/*",
            "**/x",
        ] {
            assert!(
                matches!(on_edit(&deny, path), RuleVerdict::Deny(_)),
                "{path}"
            );
        }
        for path in ["src/*.rs", "?.md", "docs/[ab].md", ".github/*"] {
            assert_eq!(on_edit(&deny, path), RuleVerdict::None, "{path}");
        }
        assert_eq!(
            on_edit(&["edit(secrets/**)=ask"], "s?crets/a"),
            RuleVerdict::Ask
        );
        assert_eq!(on_edit(&["edit(*.md)"], "*"), RuleVerdict::None);
        assert_eq!(on_edit(&["edit(*.md)"], "a.md"), RuleVerdict::Allow);
    }

    #[test]
    fn patterns_never_match_tools_without_a_subject() {
        let list = rules(&["note(x*)=deny", "note=ask"]);
        assert_eq!(
            evaluate_rules(&list, "note", &json!({ "text": "xyz" }), None, None),
            RuleVerdict::Ask
        );
    }

    #[test]
    fn suggestions_take_the_command_prefix_or_the_exact_path() {
        let args = json!({ "command": "git status --short" });
        assert_eq!(
            suggest_rule("bash", &args, Some(&bash()), None)
                .unwrap()
                .to_string(),
            "bash(git status *)=allow"
        );
        assert!(
            suggest_rule("bash", &json!({ "command": "a && b" }), Some(&bash()), None).is_none()
        );
        assert!(
            suggest_rule("bash", &json!({ "command": "a $(b)" }), Some(&bash()), None).is_none()
        );
        assert_eq!(
            suggest_rule(
                "edit",
                &json!({ "path": "/proj/src/a.rs" }),
                Some(&edit()),
                None
            )
            .unwrap()
            .to_string(),
            "edit(src/a.rs)=allow"
        );
        assert_eq!(
            suggest_rule("note", &json!({}), None, None)
                .unwrap()
                .to_string(),
            "note=allow"
        );
    }

    #[test]
    fn suggested_command_rules_stop_at_a_word_boundary() {
        for (approved, allowed, refused) in [
            ("ps", ["ps", "ps aux"], "psql -c 'DROP TABLE users'"),
            (
                "go version",
                ["go version", "go version -m x"],
                "gofmt -w x",
            ),
            ("docker rm x", ["docker rm", "docker rm y"], "docker rmi y"),
        ] {
            let rule = suggest_rule("bash", &json!({ "command": approved }), Some(&bash()), None)
                .unwrap()
                .to_string();
            for command in allowed {
                assert_eq!(
                    on_bash(&[rule.as_str()], command),
                    RuleVerdict::Allow,
                    "{rule} {command}"
                );
            }
            assert_eq!(
                on_bash(&[rule.as_str()], refused),
                RuleVerdict::None,
                "{rule} {refused}"
            );
        }
    }

    #[test]
    fn relative_patterns_that_climb_out_of_the_root_resolve_against_it() {
        let deny = RuleVerdict::Deny("edit(../shared/**)=deny".parse().unwrap());
        assert_eq!(on_edit(&["edit(../shared/**)=deny"], "../shared/x"), deny);
        assert_eq!(on_edit(&["edit(../shared/**)=deny"], "/shared/x"), deny);
        assert_eq!(
            on_edit(&["edit(../shared/**)=deny"], "shared/x"),
            RuleVerdict::None
        );
        assert_eq!(
            on_edit(&["edit(src/../docs/*)"], "docs/a.md"),
            RuleVerdict::Allow
        );
    }

    #[test]
    fn glob_characters_in_an_argument_get_no_suggestion() {
        for path in ["**", "src/*.rs", "a?.rs", "[ab].rs"] {
            assert_eq!(
                suggest_rule("edit", &json!({ "path": path }), Some(&edit()), None),
                None,
                "{path}"
            );
        }
        let value = RuleSubject::Value { arg: "id".into() };
        assert_eq!(
            suggest_rule("lookup", &json!({ "id": "*" }), Some(&value), None),
            None
        );
        let url = RuleSubject::Url { arg: "url".into() };
        assert_eq!(
            suggest_rule(
                "web_fetch",
                &json!({ "url": "https://*.example.com/x" }),
                Some(&url),
                None
            ),
            None
        );
    }
}
