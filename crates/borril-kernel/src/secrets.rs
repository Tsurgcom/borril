//! Which values are credentials, and text with them masked.

use std::ops::Range;

/// What a masked credential shows as.
pub const MASK: &str = "***";

const PLAIN_WORDS: &[&str] = &[
    "true", "false", "yes", "no", "on", "off", "null", "none", "nil", "set", "unset",
];

const SECRET_WORDS: &[&str] = &[
    "SECRET",
    "SECRETS",
    "PASSWORD",
    "PASSWORDS",
    "PASSWD",
    "PASS",
    "PASSPHRASE",
    "CREDENTIAL",
    "CREDENTIALS",
    "DSN",
    "APIKEY",
    "APIKEYS",
    "TOKEN",
];

const SECRET_SUFFIXES: &[&str] = &["TOKEN", "APIKEY", "SECRET", "PASSWORD", "PASSWD"];

const KEY_QUALIFIERS: &[&str] = &[
    "API",
    "ACCESS",
    "PRIVATE",
    "SESSION",
    "SECRET",
    "ENCRYPTION",
    "SIGNING",
    "MASTER",
    "CLIENT",
];

const POINTER_WORDS: &[&str] = &["PATH", "FILE", "DIR", "SOCK", "SOCKET"];

struct Token {
    prefix: &'static str,
    min: usize,
    max: usize,
    extra: &'static str,
    upper_only: bool,
}

const TOKENS: &[Token] = &[
    Token {
        prefix: "sk-",
        min: 20,
        max: usize::MAX,
        extra: "-_",
        upper_only: false,
    },
    Token {
        prefix: "sk_live_",
        min: 16,
        max: usize::MAX,
        extra: "",
        upper_only: false,
    },
    Token {
        prefix: "rk_live_",
        min: 16,
        max: usize::MAX,
        extra: "",
        upper_only: false,
    },
    Token {
        prefix: "ghp_",
        min: 30,
        max: usize::MAX,
        extra: "",
        upper_only: false,
    },
    Token {
        prefix: "gho_",
        min: 30,
        max: usize::MAX,
        extra: "",
        upper_only: false,
    },
    Token {
        prefix: "ghs_",
        min: 30,
        max: usize::MAX,
        extra: "",
        upper_only: false,
    },
    Token {
        prefix: "ghu_",
        min: 30,
        max: usize::MAX,
        extra: "",
        upper_only: false,
    },
    Token {
        prefix: "ghr_",
        min: 30,
        max: usize::MAX,
        extra: "",
        upper_only: false,
    },
    Token {
        prefix: "github_pat_",
        min: 30,
        max: usize::MAX,
        extra: "_",
        upper_only: false,
    },
    Token {
        prefix: "glpat-",
        min: 20,
        max: usize::MAX,
        extra: "-_",
        upper_only: false,
    },
    Token {
        prefix: "xoxa-",
        min: 10,
        max: usize::MAX,
        extra: "-",
        upper_only: false,
    },
    Token {
        prefix: "xoxb-",
        min: 10,
        max: usize::MAX,
        extra: "-",
        upper_only: false,
    },
    Token {
        prefix: "xoxp-",
        min: 10,
        max: usize::MAX,
        extra: "-",
        upper_only: false,
    },
    Token {
        prefix: "xoxr-",
        min: 10,
        max: usize::MAX,
        extra: "-",
        upper_only: false,
    },
    Token {
        prefix: "AKIA",
        min: 16,
        max: 16,
        extra: "",
        upper_only: true,
    },
    Token {
        prefix: "ASIA",
        min: 16,
        max: 16,
        extra: "",
        upper_only: true,
    },
    Token {
        prefix: "AIza",
        min: 35,
        max: 35,
        extra: "-_",
        upper_only: false,
    },
    Token {
        prefix: "hf_",
        min: 30,
        max: usize::MAX,
        extra: "",
        upper_only: false,
    },
    Token {
        prefix: "npm_",
        min: 36,
        max: usize::MAX,
        extra: "",
        upper_only: false,
    },
];

fn words(name: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut word = String::new();
    let mut prev_lower = false;
    for c in name.chars() {
        if !c.is_ascii_alphanumeric() {
            if !word.is_empty() {
                out.push(std::mem::take(&mut word));
            }
            prev_lower = false;
            continue;
        }
        if c.is_ascii_uppercase() && prev_lower && !word.is_empty() {
            out.push(std::mem::take(&mut word));
        }
        prev_lower = c.is_ascii_lowercase() || c.is_ascii_digit();
        word.push(c.to_ascii_uppercase());
    }
    if !word.is_empty() {
        out.push(word);
    }
    out
}

/// Returns whether a variable or key called `name` holds a credential, judging by the name
/// alone: an API key, token, password, secret, private or access key, credential or DSN.
///
/// Names are split into words, so `MAX_TOKENS`, `TOKENIZERS_PARALLELISM`, `AUTHOR` and
/// `PASSTHROUGH` are not credentials, and a name ending in `PATH`, `FILE`, `DIR` or `SOCK`
/// points at one rather than holding it.
pub fn secret_name(name: &str) -> bool {
    let words = words(name);
    if words
        .last()
        .is_some_and(|last| POINTER_WORDS.contains(&last.as_str()))
    {
        return false;
    }
    words.iter().enumerate().any(|(i, word)| {
        SECRET_WORDS.contains(&word.as_str())
            || (word.len() > 6
                && SECRET_SUFFIXES
                    .iter()
                    .any(|suffix| word.ends_with(suffix) && !word.ends_with("TOKENS")))
            || (word == "KEY" && i > 0 && KEY_QUALIFIERS.contains(&words[i - 1].as_str()))
            || ((word == "AUTH" || word == "AUTHORIZATION") && i + 1 == words.len())
            || (word == "COOKIE" && words.get(i + 1).is_some_and(|w| w == "SECRET"))
    })
}

fn trivial(value: &str) -> bool {
    let value = value.trim();
    value.is_empty()
        || value == MASK
        || value.starts_with('$')
        || value.contains("${")
        || value.contains("{{")
        || ["env(", "env.", "process.env", "os.environ", "ENV["]
            .iter()
            .any(|p| value.starts_with(p))
        || !value.chars().any(char::is_alphanumeric)
        || PLAIN_WORDS.iter().any(|b| value.eq_ignore_ascii_case(b))
        || (value.len() < 8 && value.chars().all(|c| c.is_ascii_digit()))
}

fn reference(value: &str) -> bool {
    let value = value.trim_end_matches([',', ')']);
    value.starts_with(|c: char| c.is_ascii_uppercase())
        && value.chars().all(|c| c.is_ascii_uppercase() || c == '_')
}

fn pointer(value: &str) -> bool {
    let value = value.trim();
    (value.starts_with('/') || value.starts_with("~/") || value.starts_with("./"))
        && !value.contains(char::is_whitespace)
        && value
            .rsplit('/')
            .next()
            .and_then(|last| last.rsplit_once('.'))
            .is_some_and(|(stem, ext)| {
                !stem.is_empty()
                    && (1..=5).contains(&ext.len())
                    && ext.chars().all(|c| c.is_ascii_alphanumeric())
            })
}

fn url_password(value: &str) -> Option<Range<usize>> {
    let scheme_end = value.find("://")?;
    let scheme = &value[..scheme_end];
    if scheme.is_empty()
        || !scheme
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "+-.".contains(c))
    {
        return None;
    }
    let start = scheme_end + 3;
    let rest = &value[start..];
    let end = rest
        .find(|c: char| c == '/' || c == '?' || c == '#' || c.is_whitespace())
        .unwrap_or(rest.len());
    let authority = &rest[..end];
    let at = authority.rfind('@')?;
    let userinfo = &authority[..at];
    let colon = userinfo.find(':')?;
    let password = &userinfo[colon + 1..];
    if password.is_empty() || password == MASK {
        return None;
    }
    let from = start + colon + 1;
    Some(from..from + password.len())
}

fn token_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '-' || c == '_'
}

fn token_at(text: &str, at: usize) -> Option<usize> {
    let rest = &text[at..];
    for token in TOKENS {
        if !rest.starts_with(token.prefix) {
            continue;
        }
        let body_start = token.prefix.len();
        let body_len = rest[body_start..]
            .chars()
            .take_while(|&c| {
                if token.upper_only {
                    c.is_ascii_uppercase() || c.is_ascii_digit()
                } else {
                    c.is_ascii_alphanumeric() || token.extra.contains(c)
                }
            })
            .count();
        let body = &rest[body_start..body_start + body_len];
        let after = rest[body_start + body_len..].chars().next();
        if body_len >= token.min
            && body_len <= token.max
            && body.chars().any(|c| c.is_ascii_digit())
            && !after.is_some_and(token_char)
        {
            return Some(at + body_start + body_len);
        }
    }
    jwt_at(text, at)
}

fn jwt_at(text: &str, at: usize) -> Option<usize> {
    let rest = &text[at..];
    if !rest.starts_with("eyJ") {
        return None;
    }
    let mut end = 0;
    for part in 0..3 {
        let len = rest[end..]
            .chars()
            .take_while(|&c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
            .count();
        if len < 10 {
            return None;
        }
        end += len;
        if part < 2 {
            if !rest[end..].starts_with('.') {
                return None;
            }
            end += 1;
        }
    }
    Some(at + end)
}

fn tokens(text: &str) -> Vec<Range<usize>> {
    let mut out = Vec::new();
    let mut at = 0;
    let mut prev: Option<char> = None;
    while at < text.len() {
        let c = text[at..].chars().next().unwrap_or(' ');
        if !prev.is_some_and(token_char)
            && let Some(end) = token_at(text, at)
        {
            out.push(at..end);
            prev = text[..end].chars().next_back();
            at = end;
            continue;
        }
        prev = Some(c);
        at += c.len_utf8();
    }
    out
}

/// Returns the part of `value` that is a credential, given the name of the variable or key
/// that holds it, if any.
///
/// A value is a credential when it has the shape of a known token, such as an OpenAI,
/// Anthropic, GitHub, GitLab, Slack, AWS, Google, Hugging Face, npm or Stripe key or a JWT,
/// whatever its name; when it is a URL, only its password is; and otherwise when
/// [`secret_name`] says its name holds one. Empty values, booleans, short numbers,
/// references such as `$OTHER` and paths to a file are never credentials.
pub fn secret_span(name: Option<&str>, value: &str) -> Option<Range<usize>> {
    if trivial(value) {
        return None;
    }
    if let Some(found) = tokens(value).into_iter().next() {
        let lead = value.len() - value.trim_start().len();
        let whole = lead..lead + value.trim().len();
        return Some(if name.is_some_and(secret_name) {
            whole
        } else {
            found
        });
    }
    if let Some(password) = url_password(value) {
        return Some(password);
    }
    if name.is_some_and(secret_name) && !pointer(value) && !value.contains("://") {
        let lead = value.len() - value.trim_start().len();
        return Some(lead..lead + value.trim().len());
    }
    if name.is_some_and(|n| words(n).iter().any(|w| w == "DSN")) {
        let lead = value.len() - value.trim_start().len();
        return Some(lead..lead + value.trim().len());
    }
    None
}

/// Returns whether `value`, held by a variable or key called `name` if there is one, is a
/// credential. See [`secret_span`].
pub fn is_secret(name: Option<&str>, value: &str) -> bool {
    secret_span(name, value).is_some()
}

/// Returns `value` with its credential, if any, replaced by [`MASK`].
pub fn mask_value(name: Option<&str>, value: &str) -> String {
    match secret_span(name, value) {
        Some(span) => format!("{}{MASK}{}", &value[..span.start], &value[span.end..]),
        None => value.to_string(),
    }
}

/// Returns the secret part of `value` as [`secret_span`] finds it, for recording.
pub fn secret_part<'a>(name: Option<&str>, value: &'a str) -> Option<&'a str> {
    secret_span(name, value).map(|span| &value[span])
}

fn name_char(c: char) -> bool {
    c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_'
}

fn line_start(before: &str) -> bool {
    let rest = before.trim_start();
    let rest = rest.trim_start_matches(|c: char| c.is_ascii_digit());
    let rest = rest.trim_start_matches(['\t', ' ', ':', '-', '|']);
    let rest = rest.strip_prefix("export ").unwrap_or(rest).trim_start();
    rest.is_empty()
}

fn after_separator(before: &str) -> bool {
    before
        .chars()
        .next_back()
        .is_none_or(|c| c.is_whitespace() || "\"';|&[{".contains(c))
}

fn looks_literal(value: &str) -> bool {
    let chars = value.chars().count();
    chars >= 8
        || value
            .chars()
            .any(|c| c.is_ascii_digit() || !(c.is_alphanumeric() || c == '-' || c == '_'))
}

fn quoted_end(line: &str, from: usize, quote: char) -> usize {
    line[from..]
        .find(quote)
        .map_or(line.trim_end().len().max(from), |at| from + at)
}

fn unquoted_end(line: &str, from: usize) -> usize {
    line[from..]
        .find(|c: char| c.is_whitespace() || "\"'`,;)]}".contains(c))
        .map_or(line.len(), |at| from + at)
}

fn assignments(line: &str, out: &mut Vec<Range<usize>>) {
    let bytes = line.as_bytes();
    let mut at = 0;
    while at < line.len() {
        let c = bytes[at] as char;
        let boundary = at == 0 || !(bytes[at - 1] as char).is_ascii_alphanumeric();
        let boundary = boundary && bytes.get(at.wrapping_sub(1)) != Some(&b'_');
        if !(boundary && (c.is_ascii_uppercase() || c == '_')) {
            at += line[at..].chars().next().map_or(1, char::len_utf8);
            continue;
        }
        let name_len = line[at..].chars().take_while(|&c| name_char(c)).count();
        let name_end = at + name_len;
        let name = &line[at..name_end];
        let next = line[name_end..].chars().next();
        if next.is_some_and(|c| c.is_ascii_lowercase())
            || !name.chars().any(|c| c.is_ascii_uppercase())
        {
            at = name_end.max(at + 1);
            continue;
        }
        let quoted_name = at > 0 && bytes[at - 1] == b'"' && next == Some('"');
        let mut cursor = name_end + usize::from(quoted_name);
        let spaced = line[cursor..].starts_with(' ');
        let after_spaces =
            cursor + (line[cursor..].len() - line[cursor..].trim_start_matches(' ').len());
        let sep = line[after_spaces..].chars().next();
        let at_start = line_start(&line[..at]);
        let (equals, colon) = (sep == Some('='), sep == Some(':'));
        if !(equals || colon)
            || line[after_spaces + 1..].starts_with('=')
            || line[after_spaces + 1..].starts_with(':')
        {
            at = name_end.max(at + 1);
            continue;
        }
        cursor = after_spaces + 1;
        let value_start =
            cursor + (line[cursor..].len() - line[cursor..].trim_start_matches(' ').len());
        let first = line[value_start..].chars().next();
        let quote = first.filter(|c| "\"'`".contains(*c));
        let (start, end) = match quote {
            Some(q) => (value_start + 1, quoted_end(line, value_start + 1, q)),
            None if colon && !(at_start || quoted_name) => {
                at = name_end.max(at + 1);
                continue;
            }
            None if equals && spaced => {
                at = name_end.max(at + 1);
                continue;
            }
            None if !(at_start || quoted_name || after_separator(&line[..at])) => {
                at = name_end.max(at + 1);
                continue;
            }
            None => (value_start, unquoted_end(line, value_start)),
        };
        let value = &line[start..end];
        if quote.is_none() && (reference(value) || (colon && !looks_literal(value))) {
            at = end.max(at + 1);
            continue;
        }
        if let Some(span) = secret_span(Some(name), value) {
            out.push(start + span.start..start + span.end);
        }
        at = end.max(name_end).max(at + 1);
    }
}

fn mask_ranges(line: &str, mut ranges: Vec<Range<usize>>) -> String {
    if ranges.is_empty() {
        return line.to_string();
    }
    ranges.sort_by_key(|r| (r.start, std::cmp::Reverse(r.end)));
    let mut out = String::with_capacity(line.len());
    let mut at = 0;
    for range in ranges {
        if range.start < at {
            if range.end > at {
                at = range.end;
            }
            continue;
        }
        out.push_str(&line[at..range.start]);
        out.push_str(MASK);
        at = range.end;
    }
    out.push_str(&line[at..]);
    out
}

type EntryFinder<'a> = &'a dyn Fn(&str, &mut Vec<Range<usize>>);

fn mask_line(line: &str, entry: Option<EntryFinder<'_>>) -> String {
    let mut ranges = tokens(line);
    let mut at = 0;
    while let Some(found) = line[at..].find("://") {
        let scheme_start = line[..at + found]
            .rfind(|c: char| !(c.is_ascii_alphanumeric() || "+-.".contains(c)))
            .map_or(0, |i| i + 1);
        if let Some(password) = url_password(&line[scheme_start..]) {
            ranges.push(scheme_start + password.start..scheme_start + password.end);
        }
        at += found + 3;
    }
    assignments(line, &mut ranges);
    if let Some(entry) = entry {
        entry(line, &mut ranges);
    }
    mask_ranges(line, ranges)
}

fn pem_begin(line: &str) -> Option<(usize, usize)> {
    let mut from = 0;
    while let Some(found) = line[from..].find("-----BEGIN ") {
        let begin = from + found;
        let label = begin + "-----BEGIN ".len();
        let len = line[label..]
            .chars()
            .take_while(|c| c.is_ascii_uppercase() || *c == ' ')
            .count();
        let name = &line[label..label + len];
        if name.ends_with("PRIVATE KEY") && line[label + len..].starts_with("-----") {
            return Some((begin, label + len + 5));
        }
        from = label;
    }
    None
}

fn mask_lines(text: &str, entry: Option<EntryFinder<'_>>) -> String {
    let mut out = String::with_capacity(text.len());
    let mut in_key = false;
    for line in text.split_inclusive('\n') {
        let (body, newline) = match line.strip_suffix('\n') {
            Some(body) => (body, "\n"),
            None => (line, ""),
        };
        if in_key {
            if body.contains("-----END ") {
                in_key = false;
                out.push_str(line);
            }
            continue;
        }
        if let Some((begin, marker_end)) = pem_begin(body) {
            let rest = &body[marker_end..];
            if let Some(end) = rest.find("-----END ") {
                let mut ranges = Vec::new();
                if !rest[..end].is_empty() && &rest[..end] != MASK {
                    ranges.push(marker_end..marker_end + end);
                }
                let masked = mask_ranges(body, ranges);
                out.push_str(&masked);
                out.push_str(newline);
                continue;
            }
            if line_start(&body[..begin]) {
                in_key = true;
                out.push_str(body);
                out.push('\n');
                out.push_str(MASK);
                out.push_str(newline);
                if newline.is_empty() {
                    break;
                }
                continue;
            }
            out.push_str(&body[..marker_end]);
            out.push_str(MASK);
            out.push_str(newline);
            continue;
        }
        out.push_str(&mask_line(body, entry));
        out.push_str(newline);
    }
    out
}

/// Returns `text` with every credential it shows replaced by [`MASK`]: private key blocks,
/// values shaped like known tokens, URL passwords, and values assigned to a credential's name
/// written in capitals, as in `printenv`, a `.env` file or `"DB_PASSWORD": "…"`.
///
/// Only literal values are masked, so source code such as `API_KEY = os.environ["API_KEY"]`
/// or `password: String` reads as it is. Masking is idempotent.
pub fn mask_text(text: &str) -> String {
    mask_lines(text, None)
}

fn entry(line: &str) -> Option<(&str, Range<usize>)> {
    let lead = line.len() - line.trim_start().len();
    let trimmed = line.trim_start();
    let (lead, trimmed) = match trimmed.strip_prefix("export ") {
        Some(rest) => (
            lead + 7 + (rest.len() - rest.trim_start().len()),
            rest.trim_start(),
        ),
        None => (lead, trimmed),
    };
    if trimmed.starts_with('#') {
        return None;
    }
    let sep = trimmed.find(['=', ':'])?;
    let key = trimmed[..sep].trim();
    if key.is_empty()
        || !key
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "_.-".contains(c))
    {
        return None;
    }
    let mut start = lead + sep + 1;
    start += line[start..].len() - line[start..].trim_start().len();
    let mut end = line.trim_end().len().max(start);
    let value = &line[start..end];
    if let Some(q) = value.chars().next().filter(|c| "\"'`".contains(*c))
        && value.len() >= 2
        && value.ends_with(q)
    {
        start += 1;
        end -= 1;
    }
    Some((key, start..end))
}

/// Returns the text of a secret file, such as `.env`, with the value of every entry whose
/// name or value is a credential replaced by [`MASK`], whatever the case of the name, and
/// everything [`mask_text`] masks.
pub fn mask_secret_file(text: &str) -> String {
    mask_lines(
        text,
        Some(&|line: &str, ranges: &mut Vec<Range<usize>>| {
            if let Some((key, span)) = entry(line)
                && let Some(found) = secret_span(Some(key), &line[span.clone()])
            {
                ranges.push(span.start + found.start..span.start + found.end);
            }
        }),
    )
}

const CONFIG_EXTENSIONS: &[&str] = &[
    "yml",
    "yaml",
    "toml",
    "ini",
    "cfg",
    "conf",
    "properties",
    "json",
    "jsonc",
    "json5",
];

const CONFIG_NAMES: &[&str] = &[".npmrc", ".netrc", "_netrc", ".pypirc", ".yarnrc"];

/// Returns whether a file called `name` is a configuration file whose entries are masked by
/// name whatever their case: YAML, TOML, INI, properties and JSON files, `.npmrc`, `.netrc`,
/// `.pypirc` and `.yarnrc`.
pub fn config_file(name: &str) -> bool {
    let name = name.rsplit('/').next().unwrap_or(name).to_ascii_lowercase();
    CONFIG_NAMES.contains(&name.as_str())
        || name
            .rsplit_once('.')
            .is_some_and(|(stem, ext)| !stem.is_empty() && CONFIG_EXTENSIONS.contains(&ext))
}

fn config_entry(line: &str) -> Option<(&str, Range<usize>)> {
    let lead = line.len() - line.trim_start().len();
    let mut start = lead;
    for prefix in ["- ", "export "] {
        if line[start..].starts_with(prefix) {
            start += prefix.len();
        }
    }
    let body = &line[start..];
    if body.starts_with(['#', ';', '[', '/']) && !body.starts_with("//") {
        return None;
    }
    let sep = match (body.find('='), body.find(':')) {
        (Some(eq), Some(colon)) if colon < eq && !body[..colon].contains("//") => colon,
        (Some(eq), _) => eq,
        (None, Some(colon)) => colon,
        (None, None) => return None,
    };
    let key = body[..sep].trim().trim_matches(['"', '\'']);
    if key.is_empty() || key.contains(char::is_whitespace) {
        return None;
    }
    let mut from = start + sep + 1;
    from += line[from..].len() - line[from..].trim_start().len();
    let mut end = line.trim_end().len().max(from);
    if line[from..end].ends_with(',') {
        end -= 1;
    }
    let value = &line[from..end];
    if value.starts_with(['{', '[', '&', '*', '|', '>']) {
        return None;
    }
    if let Some(q) = value.chars().next().filter(|c| "\"'`".contains(*c))
        && value.len() >= 2
        && value.ends_with(q)
    {
        from += 1;
        end -= 1;
    }
    Some((key, from..end))
}

fn netrc_passwords(line: &str, ranges: &mut Vec<Range<usize>>) {
    let mut words = line
        .split_whitespace()
        .map(|w| (w.as_ptr() as usize - line.as_ptr() as usize, w));
    while let Some((_, word)) = words.next() {
        if (word == "password" || word == "passwd")
            && let Some((at, value)) = words.next()
            && !trivial(value)
        {
            ranges.push(at..at + value.len());
        }
    }
}

/// Returns the text of a configuration file, as [`config_file`] recognises one, with the
/// literal value of every entry whose name, in any case, or value is a credential replaced by
/// [`MASK`], and everything [`mask_text`] masks. A reference such as `${DB_PASSWORD}`,
/// `$VAR` or `env("X")` stays as written.
pub fn mask_config_file(text: &str) -> String {
    mask_lines(
        text,
        Some(&|line: &str, ranges: &mut Vec<Range<usize>>| {
            if let Some((key, span)) = config_entry(line)
                && let Some(found) = secret_span(Some(key), &line[span.clone()])
            {
                ranges.push(span.start + found.start..span.start + found.end);
            }
            netrc_passwords(line, ranges);
        }),
    )
}

/// Returns the text of a file called `name` masked for the model: a `.env` file as
/// [`mask_secret_file`] masks it, a configuration file as [`mask_config_file`] does, and any
/// other file, such as source code, as [`mask_text`] does.
pub fn mask_file(name: &str, text: &str) -> String {
    let base = name.rsplit('/').next().unwrap_or(name);
    if base.starts_with(".env") {
        mask_secret_file(text)
    } else if config_file(base) {
        mask_config_file(text)
    } else {
        mask_text(text)
    }
}

/// Returns the credentials in the text of a secret file, each with the name of its entry
/// if it has one: what [`mask_secret_file`] would hide, for recording.
pub fn secret_file_values(text: &str) -> Vec<(Option<String>, String)> {
    let mut out = Vec::new();
    for line in text.lines() {
        match entry(line) {
            Some((key, span)) => {
                if let Some(part) = secret_part(Some(key), &line[span]) {
                    out.push((Some(key.to_string()), part.to_string()));
                }
            }
            None if !line.trim_start().starts_with('#') => {
                for range in tokens(line) {
                    out.push((None, line[range].to_string()));
                }
            }
            None => {}
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_that_hold_credentials() {
        for name in [
            "OPENAI_API_KEY",
            "ANTHROPIC_APIKEY",
            "GITHUB_TOKEN",
            "AUTH_TOKEN",
            "HF_TOKEN",
            "DB_PASSWORD",
            "MYSQL_PASS",
            "PGPASSWORD",
            "JWT_SECRET",
            "COOKIE_SECRET",
            "AWS_SECRET_ACCESS_KEY",
            "AWS_ACCESS_KEY_ID",
            "SSH_PRIVATE_KEY",
            "SESSION_KEY",
            "GOOGLE_CREDENTIALS",
            "SENTRY_DSN",
            "BASIC_AUTH",
            "AUTH",
            "apiKey",
            "accessToken",
            "client_secret",
        ] {
            assert!(secret_name(name), "{name}");
        }
        for name in [
            "MAX_TOKENS",
            "TOKENIZERS_PARALLELISM",
            "NODE_ENV",
            "PORT",
            "DATABASE_HOST",
            "AUTHOR",
            "GIT_AUTHOR_NAME",
            "PASSTHROUGH",
            "BYPASS_CACHE",
            "PUBLIC_KEY",
            "SORT_KEY",
            "PWD",
            "SSH_AUTH_SOCK",
            "PASSWORD_FILE",
            "GOOGLE_APPLICATION_CREDENTIALS_PATH",
            "AUTH_URL",
            "KEYBOARD",
            "MONKEY_ISLAND",
        ] {
            assert!(!secret_name(name), "{name}");
        }
    }

    #[test]
    fn values_stay_visible_unless_they_are_credentials() {
        for (name, value) in [
            ("MAX_TOKENS", "4096"),
            ("TOKENIZERS_PARALLELISM", "false"),
            ("NODE_ENV", "development"),
            ("PORT", "3000"),
            ("DATABASE_HOST", "db-prod-01.internal.example.com"),
            ("API_URL", "http://localhost:3000"),
            ("GITHUB_TOKEN", ""),
            ("AUTH_ENABLED", "true"),
            ("DB_PASSWORD", "$DB_PASSWORD"),
            ("GOOGLE_CREDENTIALS", "/home/me/key.json"),
            ("SECRET_COUNT", "12"),
        ] {
            assert!(!is_secret(Some(name), value), "{name}={value}");
        }
    }

    #[test]
    fn credentials_are_masked_whole_or_in_part() {
        for (name, value, masked) in [
            ("OPENAI_API_KEY", "sk-proj-abc123def456ghi789jkl", "***"),
            (
                "GITHUB_TOKEN",
                "ghp_0123456789abcdefghijABCDEFGHIJ012345",
                "***",
            ),
            ("DB_PASSWORD", "hunter2hunter2", "***"),
            ("DB_PASSWORD", "abc", "***"),
            (
                "DATABASE_URL",
                "postgres://app:s3cret@host/db",
                "postgres://app:***@host/db",
            ),
            ("FOO", "sk-ant-api03-AbCdEf0123456789xyzXYZ", "***"),
            ("JWT_SECRET", "x9fj3kq8", "***"),
            ("BAR", "AKIAIOSFODNN7EXAMPLE", "***"),
            (
                "SESSION",
                "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.dozjgNryP4J3jVmNHl0w5N_XgL0n3I9PlFUP0THsR8U",
                "***",
            ),
            ("SENTRY_DSN", "https://abc123@o1.ingest.sentry.io/1", "***"),
        ] {
            assert_eq!(mask_value(Some(name), value), masked, "{name}={value}");
        }
        assert_eq!(
            mask_value(None, "Bearer sk-ant-api03-AbCdEf0123456789xyzXYZ"),
            "Bearer ***"
        );
        assert!(!is_secret(None, "sk-learn-is-a-python-library-name"));
        assert!(!is_secret(None, "task-0123456789-abcdefghijk"));
    }

    #[test]
    fn printenv_output_shows_only_ordinary_values() {
        let out = mask_text(
            "MAX_TOKENS=4096\nTOKENIZERS_PARALLELISM=false\nNODE_ENV=development\nPORT=3000\n\
             DATABASE_HOST=db-prod-01.internal.example.com\n\
             OPENAI_API_KEY=sk-proj-abc123def456ghi789jkl\nDB_PASSWORD=hunter2hunter2\n\
             DATABASE_URL=postgres://app:s3cret@host/db\nSSH_AUTH_SOCK=/run/user/1000/ssh\n",
        );
        assert_eq!(
            out,
            "MAX_TOKENS=4096\nTOKENIZERS_PARALLELISM=false\nNODE_ENV=development\nPORT=3000\n\
             DATABASE_HOST=db-prod-01.internal.example.com\nOPENAI_API_KEY=***\nDB_PASSWORD=***\n\
             DATABASE_URL=postgres://app:***@host/db\nSSH_AUTH_SOCK=/run/user/1000/ssh\n"
        );
        assert_eq!(mask_text(&out), out);
    }

    #[test]
    fn structured_and_numbered_output_is_masked() {
        assert_eq!(
            mask_text(r#"  "Env": ["DB_PASSWORD=hunter2", "PORT=80"],"#),
            r#"  "Env": ["DB_PASSWORD=***", "PORT=80"],"#
        );
        assert_eq!(
            mask_text(r#"{"GITHUB_TOKEN": "abc", "PORT": "80"}"#),
            r#"{"GITHUB_TOKEN": "***", "PORT": "80"}"#
        );
        assert_eq!(
            mask_text("     2\tAPI_KEY=\"sk-test/0123456789+abcdef\"\n"),
            "     2\tAPI_KEY=\"***\"\n"
        );
        assert_eq!(
            mask_text("db:\n  DB_PASSWORD: hunter2\n  POSTGRES_USER: app\n"),
            "db:\n  DB_PASSWORD: ***\n  POSTGRES_USER: app\n"
        );
        assert_eq!(
            mask_text("export GITHUB_TOKEN='x1y2z3'; env FOO_TOKEN=abc12 cmd\n"),
            "export GITHUB_TOKEN='***'; env FOO_TOKEN=*** cmd\n"
        );
        assert_eq!(
            mask_text("origin\thttps://me:ghx0123token@github.com/me/repo (fetch)"),
            "origin\thttps://me:***@github.com/me/repo (fetch)"
        );
    }

    #[test]
    fn source_code_reads_as_it_is() {
        for code in [
            "API_KEY = os.environ[\"API_KEY\"]",
            "    password: String,",
            "let token = lexer.next();",
            "\"max_tokens\": 4096,",
            "TOKEN: str",
            "if API_TOKEN == expected:",
            "const SECRET_NAME: &str = \"JWT_SECRET\";",
            "fn secret_name(name: &str) -> bool {",
            "DB_PASSWORD = get_password()",
            "ANTHROPIC_API_KEY=... uv run app.py",
            "self.install(GH_TOKEN=TOKEN, GITHUB_TOKEN=FAKE_KEY)",
            "    ANTHROPIC_API_KEY=FAKE_KEY,",
            "ANTHROPIC_API_KEY=set OPENAI_API_KEY=unset",
        ] {
            assert_eq!(mask_text(code), code);
        }
        assert_eq!(
            mask_text("API_KEY = \"sk-proj-abc123def456ghi789jkl\""),
            "API_KEY = \"***\""
        );
    }

    #[test]
    fn private_keys_are_masked_to_their_end() {
        let pem = "a\n-----BEGIN OPENSSH PRIVATE KEY-----\nb3BlbnNzaC1rZXk\nAAAA\n-----END OPENSSH PRIVATE KEY-----\nz\n";
        assert_eq!(
            mask_text(pem),
            "a\n-----BEGIN OPENSSH PRIVATE KEY-----\n***\n-----END OPENSSH PRIVATE KEY-----\nz\n"
        );
        assert_eq!(
            mask_text("-----BEGIN RSA PRIVATE KEY-----\nMIIE\n"),
            "-----BEGIN RSA PRIVATE KEY-----\n***\n"
        );
        assert_eq!(mask_text(&mask_text(pem)), mask_text(pem));
        let inline =
            r#"{"private_key": "-----BEGIN PRIVATE KEY-----\nMIIEv\n-----END PRIVATE KEY-----\n"}"#;
        assert_eq!(
            mask_text(inline),
            r#"{"private_key": "-----BEGIN PRIVATE KEY-----***-----END PRIVATE KEY-----\n"}"#
        );
        assert_eq!(mask_text(&mask_text(inline)), mask_text(inline));
        let code = "if line.contains(\"-----BEGIN \") && line.contains(\"PRIVATE KEY\") {";
        assert_eq!(mask_text(code), code);
    }

    #[test]
    fn config_files_mask_entries_of_any_case_but_not_references() {
        let cases = [
            (
                "application.yml",
                "spring:\n  datasource:\n    url: jdbc:postgresql://db/app\n    password: hunter2\n    username: app\n    secret: ${DB_SECRET}\n",
                "spring:\n  datasource:\n    url: jdbc:postgresql://db/app\n    password: ***\n    username: app\n    secret: ${DB_SECRET}\n",
            ),
            (
                "docker-compose.yml",
                "    environment:\n      - db_password=s3cret\n      api_key: \"abc\"\n",
                "    environment:\n      - db_password=***\n      api_key: \"***\"\n",
            ),
            (
                "config.toml",
                "[db]\nhost = \"localhost\"\npassword = \"hunter2\"\ntoken = env(\"TOKEN\")\n",
                "[db]\nhost = \"localhost\"\npassword = \"***\"\ntoken = env(\"TOKEN\")\n",
            ),
            (
                "settings.ini",
                "; db\n[db]\npassword=hunter2\nport=5432\nsecret=$VAR\n",
                "; db\n[db]\npassword=***\nport=5432\nsecret=$VAR\n",
            ),
            (
                "app.properties",
                "spring.datasource.password=hunter2\nserver.port=8080\n",
                "spring.datasource.password=***\nserver.port=8080\n",
            ),
            (
                ".npmrc",
                "//registry.npmjs.org/:_authToken=abc123def\nregistry=https://registry.npmjs.org/\n",
                "//registry.npmjs.org/:_authToken=***\nregistry=https://registry.npmjs.org/\n",
            ),
            (
                ".netrc",
                "machine github.com login me password hunter2\n",
                "machine github.com login me password ***\n",
            ),
            (
                "config.json",
                "{\n  \"password\": \"hunter2\",\n  \"max_tokens\": 4096,\n  \"name\": \"app\"\n}\n",
                "{\n  \"password\": \"***\",\n  \"max_tokens\": 4096,\n  \"name\": \"app\"\n}\n",
            ),
        ];
        for (name, text, masked) in cases {
            assert!(config_file(name), "{name}");
            assert_eq!(mask_file(name, text), masked, "{name}");
            assert_eq!(mask_file(name, masked), masked, "{name}");
        }
        for (name, code) in [
            ("main.rs", "struct Login {\n    password: String,\n}\n"),
            (
                "app.py",
                "api_key = os.environ[\"API_KEY\"]\npassword = \"hunter2\"\n",
            ),
        ] {
            assert!(!config_file(name), "{name}");
            assert_eq!(mask_file(name, code), code, "{name}");
        }
    }

    #[test]
    fn secret_files_mask_entries_of_any_case() {
        let env = "# local\nAPI_URL=http://localhost:3000\nAPI_KEY=\"sk-test/0123456789+abcdef\"\n\
                   db_password=abc\nDEBUG=1\nexport auth_token = xyz\n";
        assert_eq!(
            mask_secret_file(env),
            "# local\nAPI_URL=http://localhost:3000\nAPI_KEY=\"***\"\ndb_password=***\nDEBUG=1\n\
             export auth_token = ***\n"
        );
        assert_eq!(
            secret_file_values(env),
            vec![
                (Some("API_KEY".into()), "sk-test/0123456789+abcdef".into()),
                (Some("db_password".into()), "abc".into()),
                (Some("auth_token".into()), "xyz".into()),
            ]
        );
    }
}
