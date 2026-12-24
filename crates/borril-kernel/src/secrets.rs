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

const SECRET_SUFFIXES: &[&str] = &[
    "TOKEN",
    "APIKEY",
    "SECRET",
    "PASSWORD",
    "PASSWD",
    "CREDENTIAL",
    "CREDENTIALS",
];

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
    "AUTH",
    "AUTHORIZATION",
    "REFRESH",
    "APP",
];

const CONNECTION_SECRETS: &[&str] = &[
    "password",
    "pwd",
    "accountkey",
    "sharedaccesskey",
    "sharedaccesssignature",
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
        prefix: "sk_test_",
        min: 16,
        max: usize::MAX,
        extra: "",
        upper_only: false,
    },
    Token {
        prefix: "rk_test_",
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
        prefix: "bct1_",
        min: 40,
        max: usize::MAX,
        extra: "_",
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

fn name_words(name: &str) -> Vec<String> {
    words(name)
        .into_iter()
        .map(|word| {
            let stem = word.trim_end_matches(|c: char| c.is_ascii_digit());
            if stem.is_empty() {
                word
            } else {
                stem.to_string()
            }
        })
        .collect()
}

fn qualified_key_word(word: &str) -> bool {
    ["KEY", "KEYS", "TOKENS"].iter().any(|suffix| {
        word.strip_suffix(suffix)
            .is_some_and(|prefix| !prefix.is_empty() && KEY_QUALIFIERS.contains(&prefix))
    })
}

fn package_like(name: &str) -> bool {
    let lower = name.chars().all(|c| {
        c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '-' | '_' | '.' | '/' | '@')
    });
    lower
        && (name.starts_with('@')
            || name.contains('/')
            || name.contains('-')
            || (!name.contains('_') && !name.contains('.')))
}

/// Returns whether a variable or key called `name` holds a credential, judging by the name
/// alone: an API key, token, password, secret, private or access key, credential or DSN.
///
/// Names are split into words, so `MAX_TOKENS`, `TOKENIZERS_PARALLELISM`, `AUTHOR` and
/// `PASSTHROUGH` are not credentials, and a name ending in `PATH`, `FILE`, `DIR` or `SOCK`
/// points at one rather than holding it. `PWD` counts only as the last word of a compound
/// name, such as `MYSQL_PWD`, so `PWD` and `OLDPWD` are not credentials. Digits that end a
/// word are ignored, so `PASSWORD1`, `TOKEN2` and `API_KEY2` are credentials.
pub fn secret_name(name: &str) -> bool {
    let words = name_words(name);
    if words
        .last()
        .is_some_and(|last| POINTER_WORDS.contains(&last.as_str()))
    {
        return false;
    }
    let package = package_like(name);
    words.iter().enumerate().any(|(i, word)| {
        let qualified_before = i > 0 && KEY_QUALIFIERS.contains(&words[i - 1].as_str());
        let secret_word = SECRET_WORDS.contains(&word.as_str())
            && (!package
                || (i == 0 && words.len() == 1)
                || matches!(
                    word.as_str(),
                    "PASSWORD"
                        | "PASSWORDS"
                        | "PASSWD"
                        | "PASS"
                        | "PASSPHRASE"
                        | "APIKEY"
                        | "APIKEYS"
                        | "DSN"
                ));
        secret_word
            || (!package
                && SECRET_SUFFIXES
                    .iter()
                    .any(|suffix| word.len() > suffix.len() && word.ends_with(suffix))
                && !word.ends_with("TOKENS"))
            || (matches!(word.as_str(), "KEY" | "KEYS" | "TOKENS" | "TOKEN") && qualified_before)
            || qualified_key_word(word)
            || (!package && (word == "AUTH" || word == "AUTHORIZATION") && i + 1 == words.len())
            || (word == "AUTH" && words.get(i + 1).is_some_and(|w| w == "CONFIG"))
            || (word == "PWD" && i > 0 && i + 1 == words.len())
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
            .all(|c| c.is_ascii_alphanumeric() || "+-.:".contains(c))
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

fn url_passwords(line: &str) -> Vec<Range<usize>> {
    let mut ranges = Vec::new();
    let mut at = 0;
    while let Some(found) = line[at..].find("://") {
        let scheme_start = line[..at + found]
            .char_indices()
            .rev()
            .take_while(|(_, c)| c.is_ascii_alphanumeric() || "+-.".contains(*c))
            .last()
            .map_or(at + found, |(i, _)| i);
        if let Some(password) = url_password(&line[scheme_start..]) {
            ranges.push(scheme_start + password.start..scheme_start + password.end);
        }
        at += found + 3;
    }
    ranges
}

const QUERY_SECRETS: &[&str] = &[
    "password",
    "passwd",
    "pwd",
    "pass",
    "secret",
    "client_secret",
    "token",
    "access_token",
    "refresh_token",
    "api_key",
    "apikey",
    "sig",
    "x-amz-signature",
    "x-amz-security-token",
];

fn webhook_token(host: &str, path: &str) -> Option<usize> {
    let segments: Vec<&str> = path.split('/').collect();
    if host == "hooks.slack.com" && segments.len() >= 4 {
        return Some(segments.len() - 1);
    }
    let discord = ["discord.com", "discordapp.com"]
        .iter()
        .any(|base| host == *base || host.ends_with(&format!(".{base}")));
    if discord && segments.first() == Some(&"api") {
        let hook = segments.iter().position(|s| *s == "webhooks")?;
        if hook + 2 < segments.len() {
            return Some(hook + 2);
        }
    }
    None
}

fn url_secrets(text: &str) -> Vec<Range<usize>> {
    let mut out = Vec::new();
    let mut at = 0;
    while let Some(found) = text[at..].find("://") {
        let start = at + found + 3;
        at = start;
        let end = text[start..]
            .find(|c: char| c.is_whitespace() || "\"'`<>".contains(c))
            .map_or(text.len(), |len| start + len);
        let url = &text[start..end];
        let host_end = url.find(['/', '?', '#']).unwrap_or(url.len());
        let host = url[..host_end]
            .rsplit('@')
            .next()
            .unwrap_or("")
            .to_ascii_lowercase();
        let path_end = url.find(['?', '#']).unwrap_or(url.len());
        if host_end < path_end && url[host_end..].starts_with('/') {
            let path = &url[host_end + 1..path_end];
            if let Some(index) = webhook_token(&host, path) {
                let mut from = start + host_end + 1;
                for segment in path.split('/').take(index) {
                    from += segment.len() + 1;
                }
                let segment = path.split('/').nth(index).unwrap_or("");
                if random_body(segment, false) {
                    out.push(from..from + segment.len());
                }
            }
        }
        if url[path_end..].starts_with('?') {
            let query_end = url[path_end..]
                .find('#')
                .map_or(url.len(), |len| path_end + len);
            let mut from = start + path_end + 1;
            for pair in url[path_end + 1..query_end].split(['&', ';']) {
                if let Some((name, value)) = pair.split_once('=') {
                    let value = value.trim_end_matches([')', ',', '.']);
                    let name = name.to_ascii_lowercase();
                    if QUERY_SECRETS.contains(&name.as_str()) && value != MASK && !template(value) {
                        let value_start = from + name.len() + 1;
                        out.push(value_start..value_start + value.len());
                    }
                }
                from += pair.len() + 1;
            }
        }
    }
    out
}

fn template(value: &str) -> bool {
    trivial(value)
        || value.starts_with(['<', '{', '%'])
        || value.ends_with(['>', '}'])
        || value.contains("{{")
}

fn connection_pairs(text: &str) -> Vec<Range<usize>> {
    let lower = text.to_ascii_lowercase();
    let mut out = Vec::new();
    for name in CONNECTION_SECRETS {
        let mut from = 0;
        while let Some(found) = lower[from..].find(name) {
            let at = from + found;
            from = at + name.len();
            if lower[..at]
                .chars()
                .next_back()
                .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_')
            {
                continue;
            }
            let eq = skip_spaces(&lower, at + name.len());
            if !lower[eq..].starts_with('=') || lower[eq + 1..].starts_with('=') {
                continue;
            }
            let start = skip_spaces(&lower, eq + 1);
            let end = lower[start..]
                .find(|c: char| c == ';' || c.is_whitespace() || "\"'`".contains(c))
                .map_or(lower.len(), |len| start + len);
            let joined = lower[..at].trim_end().ends_with(';') || lower[end..].starts_with(';');
            let value = &text[start..end];
            if joined && value != MASK && !template(value) {
                out.push(start..end);
            }
        }
    }
    out
}

fn token_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '-' || c == '_'
}

fn random_body(body: &str, upper_only: bool) -> bool {
    let mut letters = body.chars().filter(char::is_ascii_alphanumeric);
    let Some(first) = letters.next() else {
        return false;
    };
    if letters.all(|c| c.eq_ignore_ascii_case(&first)) {
        return false;
    }
    let digit = body.chars().any(|c| c.is_ascii_digit());
    let mixed = body.chars().any(|c| c.is_ascii_uppercase())
        && body.chars().any(|c| c.is_ascii_lowercase());
    digit || (mixed && !upper_only)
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
            && random_body(body, token.upper_only)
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
/// Anthropic, GitHub, GitLab, Slack, AWS, Google, Hugging Face, npm, Stripe live or test key,
/// or a JWT, whatever its name; when it is a URL, including a `jdbc:` URL, only its
/// password, the value of a query parameter such as `password`, `token` or `sig`, or the
/// token of a Slack or Discord webhook is; and otherwise when
/// [`secret_name`] says its name holds one. In a `;`-separated connection string, the value of
/// a `Password`, `Pwd`, `AccountKey`, `SharedAccessKey` or `SharedAccessSignature` entry, in
/// any case, is a credential. Empty values, booleans, short numbers,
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
    if name.is_some_and(|n| name_words(n).iter().any(|w| w == "DSN")) {
        let lead = value.len() - value.trim_start().len();
        return Some(lead..lead + value.trim().len());
    }
    let mut found = url_secrets(value);
    found.extend(connection_pairs(value));
    found.into_iter().min_by_key(|r| r.start)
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
    let rest = rest.trim_start_matches(['\t', ' ', ':', '|']);
    let rest = rest.strip_prefix('-').unwrap_or(rest);
    let rest = rest.trim_start_matches(['\t', ' ']);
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

fn looks_identifier(value: &str) -> bool {
    value.starts_with(|c: char| c.is_ascii_uppercase())
        && value.chars().any(|c| c.is_ascii_lowercase())
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '/'))
}

fn quoted_end(line: &str, from: usize, quote: char) -> usize {
    quoted_end_at(line, from - quote.len_utf8(), quote)
        .map_or(line.trim_end().len().max(from), |end| {
            end - quote.len_utf8()
        })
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
        if quote.is_none()
            && (reference(value)
                || (colon
                    && (!looks_literal(value) || (name == "PASS" && looks_identifier(value)))))
        {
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MaskMode {
    Text,
    SecretFile,
    ConfigFile,
    SecretConfigFile,
    Pgpass,
}

const DEPENDENCY_SECTIONS: &[&str] = &["dependencies", "dev-dependencies", "build-dependencies"];

const DEPENDENCY_KEYS: &[&str] = &[
    "dependencies",
    "devDependencies",
    "peerDependencies",
    "optionalDependencies",
    "bundleDependencies",
    "bundledDependencies",
    "dev-dependencies",
    "build-dependencies",
];

#[derive(Clone, Debug, Default)]
struct ConfigTracker {
    toml_dependency: bool,
    dependency_depth: isize,
}

fn dependency_key(key: &str) -> bool {
    let key = key.trim_matches(['"', '\'']);
    DEPENDENCY_KEYS
        .iter()
        .any(|candidate| key.eq_ignore_ascii_case(candidate))
}

impl ConfigTracker {
    fn begin_line(&mut self, line: &str) -> bool {
        let trimmed = line.trim_start();
        if trimmed.starts_with('[') && !trimmed.contains('{') {
            let header = trimmed.trim_start_matches('[');
            if let Some(end) = header.find(']') {
                let section = header[..end].trim();
                self.toml_dependency = section.split('.').any(|part| {
                    let part = part.trim().trim_matches(['"', '\'']);
                    DEPENDENCY_SECTIONS.contains(&part)
                });
                self.dependency_depth = 0;
                return true;
            }
        }
        self.toml_dependency
    }
}

fn version_like(value: &str) -> bool {
    let value = value
        .trim()
        .trim_start_matches(['^', '~', '=', '>', '<', ' ', 'v']);
    if value.is_empty() || !value.starts_with(|c: char| c.is_ascii_digit()) {
        return false;
    }
    let mut parts = value.split('.');
    let Some(first) = parts.next() else {
        return false;
    };
    if first.is_empty()
        || !first
            .chars()
            .all(|c| c.is_ascii_digit() || matches!(c, '-' | '+'))
    {
        return false;
    }
    let mut count = 1;
    for part in parts {
        count += 1;
        if part.is_empty()
            || !part
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '+'))
        {
            return false;
        }
    }
    count >= 2
}

fn secret_file_entry(line: &str, ranges: &mut Vec<Range<usize>>) {
    if let Some((key, span)) = entry(line)
        && let Some(found) = secret_span(Some(key), &line[span.clone()])
    {
        ranges.push(span.start + found.start..span.start + found.end);
    }
}

fn skip_spaces(line: &str, mut at: usize) -> usize {
    while at < line.len() {
        let c = line[at..].chars().next().unwrap();
        if c == ' ' || c == '\t' {
            at += c.len_utf8();
        } else {
            break;
        }
    }
    at
}

fn quoted_end_at(line: &str, at: usize, quote: char) -> Option<usize> {
    let mut index = at + quote.len_utf8();
    while index < line.len() {
        let c = line[index..].chars().next().unwrap();
        if c == '\\' && quote != '\'' {
            index += c.len_utf8();
            if index < line.len() {
                index += line[index..].chars().next().unwrap().len_utf8();
            }
        } else if c == quote {
            return Some(index + c.len_utf8());
        } else {
            index += c.len_utf8();
        }
    }
    None
}

fn config_key_at(line: &str, at: usize) -> Option<(&str, usize)> {
    let mut end = at;
    while end < line.len() {
        let c = line[end..].chars().next().unwrap();
        if c == '=' || c == ':' {
            break;
        }
        if c.is_whitespace() || matches!(c, '{' | '}' | '[' | ']' | ',' | '"' | '\'' | '#' | ';') {
            break;
        }
        end += c.len_utf8();
    }
    if end == at {
        return None;
    }
    let key = &line[at..end];
    let sep_at = if line[end..].starts_with(['=', ':']) {
        end
    } else {
        skip_spaces(line, end)
    };
    let sep = line[sep_at..].chars().next()?;
    if sep != '=' && sep != ':' {
        return None;
    }
    if line[sep_at + 1..].starts_with(['=', ':']) {
        return None;
    }
    Some((key, sep_at))
}

fn config_value(
    line: &str,
    start: usize,
    key: &str,
    config: &mut ConfigTracker,
    ranges: &mut Vec<Range<usize>>,
) -> usize {
    if start >= line.len() {
        return start;
    }
    let c = line[start..].chars().next().unwrap();
    let dependency = dependency_key(key);
    if c == '{' {
        if dependency || config.dependency_depth > 0 {
            config.dependency_depth += 1;
        }
        return start + 1;
    }
    if c == '[' {
        return start + 1;
    }
    if matches!(c, '&' | '*' | '|' | '>') {
        return line.len();
    }
    let (value_start, value_end, next) = if matches!(c, '"' | '\'' | '`') {
        if let Some(end) = quoted_end_at(line, start, c) {
            (start + c.len_utf8(), end - c.len_utf8(), end)
        } else {
            (start + c.len_utf8(), line.len(), line.len())
        }
    } else {
        let mut end = start;
        while end < line.len() {
            let ch = line[end..].chars().next().unwrap();
            if matches!(ch, ',' | '}' | ']') {
                break;
            }
            if (ch == '#' || ch == ';')
                && (end == start
                    || line[..end]
                        .chars()
                        .next_back()
                        .is_some_and(char::is_whitespace))
            {
                break;
            }
            end += ch.len_utf8();
        }
        let trimmed = line[start..end].trim_end().len();
        (start, start + trimmed, end)
    };
    let active = config.dependency_depth > 0 || dependency;
    let value = &line[value_start..value_end];
    if !active
        && !version_like(value)
        && let Some(found) = secret_span(Some(key), value).or_else(|| registry_secret(key, value))
    {
        ranges.push(value_start + found.start..value_start + found.end);
    }
    next
}

const REGISTRY_SECRET_KEYS: &[&str] = &["auth", "identitytoken", "registrytoken"];

fn registry_secret(key: &str, value: &str) -> Option<Range<usize>> {
    let key = key.trim_matches(['"', '\'']);
    if trivial(value)
        || !REGISTRY_SECRET_KEYS
            .iter()
            .any(|candidate| key.eq_ignore_ascii_case(candidate))
    {
        return None;
    }
    let lead = value.len() - value.trim_start().len();
    Some(lead..lead + value.trim().len())
}

fn pgpass_file(name: &str) -> bool {
    let normalized = name.replace('\\', "/");
    let base = normalized.rsplit('/').next().unwrap_or(&normalized);
    base.eq_ignore_ascii_case(".pgpass") || base.eq_ignore_ascii_case("pgpass.conf")
}

fn pgpass_password(line: &str, ranges: &mut Vec<Range<usize>>) {
    if line.trim_start().starts_with('#') {
        return;
    }
    let end = line.trim_end_matches(['\r', '\n']).len();
    let mut fields = 0;
    let mut escaped = false;
    for (at, c) in line[..end].char_indices() {
        if escaped {
            escaped = false;
        } else if c == '\\' {
            escaped = true;
        } else if c == ':' {
            fields += 1;
            if fields == 4 {
                if at + 1 < end {
                    ranges.push(at + 1..end);
                }
                return;
            }
        }
    }
}

fn config_entries(line: &str, config: &mut ConfigTracker, ranges: &mut Vec<Range<usize>>) {
    if config.begin_line(line) {
        return;
    }
    let trimmed = line.trim_start();
    if trimmed.starts_with('#')
        || trimmed.starts_with(';')
        || (trimmed.starts_with('/') && !trimmed.starts_with("//"))
    {
        return;
    }
    if trimmed.starts_with("//") {
        if let Some((key, span)) = config_entry(line) {
            let value = &line[span.clone()];
            if !version_like(value)
                && let Some(found) = secret_span(Some(key), value)
            {
                ranges.push(span.start + found.start..span.start + found.end);
            }
        }
        return;
    }
    let mut at = 0;
    while at < line.len() {
        let c = line[at..].chars().next().unwrap();
        match c {
            ' ' | '\t' | '\r' | ',' | '[' | ']' | '=' | ':' => {
                at += c.len_utf8();
            }
            '#' | ';' => break,
            '{' => {
                if config.dependency_depth > 0 {
                    config.dependency_depth += 1;
                }
                at += 1;
            }
            '}' => {
                if config.dependency_depth > 0 {
                    config.dependency_depth -= 1;
                }
                at += 1;
            }
            '"' | '\'' => {
                if let Some(end) = quoted_end_at(line, at, c) {
                    let after = skip_spaces(line, end);
                    if line[after..].starts_with([':', '=']) {
                        let key = &line[at + c.len_utf8()..end - c.len_utf8()];
                        let value_start = skip_spaces(line, after + 1);
                        at = config_value(line, value_start, key, config, ranges);
                    } else {
                        at = end;
                    }
                } else {
                    break;
                }
            }
            _ => {
                if let Some((key, sep_at)) = config_key_at(line, at) {
                    let value_start = skip_spaces(line, sep_at + 1);
                    at = config_value(line, value_start, key, config, ranges);
                } else {
                    let end = line[at..]
                        .char_indices()
                        .skip(1)
                        .find(|(_, ch)| {
                            ch.is_whitespace()
                                || matches!(
                                    ch,
                                    '{' | '}'
                                        | '['
                                        | ']'
                                        | ','
                                        | '"'
                                        | '\''
                                        | '#'
                                        | ';'
                                        | '='
                                        | ':'
                                )
                        })
                        .map_or(line.len(), |(i, _)| at + i);
                    at = end;
                }
            }
        }
    }
}

fn mask_body(line: &str, mode: MaskMode, config: &mut ConfigTracker) -> String {
    let mut ranges = tokens(line);
    ranges.extend(url_passwords(line));
    ranges.extend(url_secrets(line));
    ranges.extend(connection_pairs(line));
    assignments(line, &mut ranges);
    match mode {
        MaskMode::Text => {}
        MaskMode::SecretFile => secret_file_entry(line, &mut ranges),
        MaskMode::ConfigFile => {
            config_entries(line, config, &mut ranges);
            netrc_passwords(line, &mut ranges);
        }
        MaskMode::SecretConfigFile => {
            secret_file_entry(line, &mut ranges);
            config_entries(line, config, &mut ranges);
            netrc_passwords(line, &mut ranges);
        }
        MaskMode::Pgpass => pgpass_password(line, &mut ranges),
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

fn pem_end(line: &str) -> bool {
    if pem_begin(line).is_some() {
        return false;
    }
    let mut from = 0;
    while let Some(found) = line[from..].find("-----END ") {
        let label = from + found + "-----END ".len();
        let len = line[label..]
            .chars()
            .take_while(|c| c.is_ascii_uppercase() || *c == ' ')
            .count();
        if line[label..label + len].ends_with("PRIVATE KEY")
            && line[label + len..].starts_with("-----")
        {
            return true;
        }
        from = label;
    }
    false
}

fn key_body_line(line: &str, last: bool) -> bool {
    let line = line.trim();
    !line.is_empty()
        && line.len() <= 100
        && (last || line.len() >= 40)
        && line
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '/' | '='))
}

fn pem_prefix(before: &str) -> bool {
    if line_start(before) {
        return true;
    }
    let trimmed_start = before.trim_start();
    if trimmed_start.starts_with('#') || trimmed_start.starts_with("//") {
        return false;
    }
    let trimmed = before.trim_end();
    let Some(last) = trimmed.chars().next_back() else {
        return true;
    };
    if last == '"' || last == '\'' {
        let rest = trimmed[..trimmed.len() - last.len_utf8()].trim_end();
        return rest.is_empty() || rest.ends_with(['=', ':']);
    }
    last == '=' || last == ':'
}

fn file_mask_mode(name: &str, secret: bool) -> Option<MaskMode> {
    let normalized = name.replace('\\', "/");
    let base = normalized.rsplit('/').next().unwrap_or(&normalized);
    let lower = base.to_ascii_lowercase();
    let config = config_file(name);
    if pgpass_file(name) {
        Some(MaskMode::Pgpass)
    } else if secret || lower.starts_with(".env") || lower.ends_with(".env") {
        Some(if config {
            MaskMode::SecretConfigFile
        } else {
            MaskMode::SecretFile
        })
    } else if config {
        Some(MaskMode::ConfigFile)
    } else {
        None
    }
}

fn mask_lines(text: &str, mode: MaskMode) -> String {
    LineMasker::new(mode).mask_str(text)
}

/// Masks credentials one line at a time while keeping state across lines, such as whether it
/// is inside a multi-line private key and which dependency section a configuration file is in.
#[derive(Clone, Debug)]
pub struct LineMasker {
    mode: MaskMode,
    in_key: bool,
    config: ConfigTracker,
}

impl LineMasker {
    fn new(mode: MaskMode) -> Self {
        Self {
            mode,
            in_key: false,
            config: ConfigTracker::default(),
        }
    }

    /// Returns a masker for a file called `name`, using the same masking style as [`mask_file`]:
    /// a secret file when `secret` is true or the name is a `.env` file, a configuration file
    /// when [`config_file`] recognises it, and ordinary text otherwise. A secret file that is
    /// also a configuration file is masked in both styles.
    pub fn for_file(name: &str, secret: bool) -> Self {
        Self::new(file_mask_mode(name, secret).unwrap_or(MaskMode::Text))
    }

    /// Returns a masker that masks text as [`mask_text`] does.
    pub fn text() -> Self {
        Self::new(MaskMode::Text)
    }

    /// Returns a masker that masks a secret file as [`mask_secret_file`] does.
    pub fn secret_file() -> Self {
        Self::new(MaskMode::SecretFile)
    }

    /// Returns a masker that masks a configuration file as [`mask_config_file`] does.
    pub fn config_file() -> Self {
        Self::new(MaskMode::ConfigFile)
    }

    /// Masks one line and keeps the state needed for the next line.
    ///
    /// A body line of a multi-line private key becomes [`MASK`], while its `BEGIN` and `END`
    /// lines stay as they are. A trailing `\n` on `line` is preserved.
    pub fn mask_line(&mut self, line: &str) -> String {
        let (body, newline) = match line.strip_suffix('\n') {
            Some(body) => (body, "\n"),
            None => (line, ""),
        };
        let mut out = self.mask_body_line(body);
        out.push_str(newline);
        out
    }

    /// Masks `text` as [`mask_file`] would from this masker's current state, keeping multi-line
    /// private key state for subsequent calls.
    ///
    /// Unlike [`LineMasker::mask_line`], it also masks the body of a private key whose `BEGIN`
    /// line is missing, as in the end of a cut output or `tail` of a key file: the base64
    /// lines just before an `END … PRIVATE KEY` line that no `BEGIN` opened.
    pub fn mask_str(&mut self, text: &str) -> String {
        let mut lines: Vec<(&str, String, &str)> = Vec::new();
        for line in text.split_inclusive('\n') {
            let (body, newline) = match line.strip_suffix('\n') {
                Some(body) => (body, "\n"),
                None => (line, ""),
            };
            let open = self.in_key;
            let masked = self.mask_body_line(body);
            if !open && pem_end(body) {
                for (index, (raw, out, _)) in lines.iter_mut().rev().enumerate() {
                    if !key_body_line(raw, index == 0) {
                        break;
                    }
                    *out = MASK.to_string();
                }
            }
            lines.push((body, masked, newline));
        }
        let mut out = String::with_capacity(text.len());
        for (_, masked, newline) in lines {
            out.push_str(&masked);
            out.push_str(newline);
        }
        out
    }

    fn mask_body_line(&mut self, body: &str) -> String {
        if self.in_key {
            if body.contains("-----END ") {
                self.in_key = false;
                body.to_string()
            } else if body.is_empty() {
                String::new()
            } else {
                MASK.to_string()
            }
        } else if let Some((begin, marker_end)) = pem_begin(body) {
            let rest = &body[marker_end..];
            if let Some(end) = rest.find("-----END ") {
                let mut ranges = Vec::new();
                if !rest[..end].is_empty() && &rest[..end] != MASK {
                    ranges.push(marker_end..marker_end + end);
                }
                mask_ranges(body, ranges)
            } else if pem_prefix(&body[..begin]) {
                self.in_key = true;
                body.to_string()
            } else {
                format!("{}{MASK}", &body[..marker_end])
            }
        } else {
            mask_body(body, self.mode, &mut self.config)
        }
    }
}

/// Returns `text` with every credential it shows replaced by [`MASK`]: private key blocks,
/// values shaped like known tokens, URL passwords, and values assigned to a credential's name
/// written in capitals, as in `printenv`, a `.env` file or `"DB_PASSWORD": "…"`.
///
/// Only literal values are masked, so source code such as `API_KEY = os.environ["API_KEY"]`
/// or `password: String` reads as it is. Masking is idempotent.
pub fn mask_text(text: &str) -> String {
    mask_lines(text, MaskMode::Text)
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
    if start >= end {
        return Some((key, start..end));
    }
    let first = line[start..end].chars().next().unwrap();
    if "\"'`".contains(first) {
        if let Some(close) = quoted_end_at(line, start, first) {
            let inner_start = start + first.len_utf8();
            let inner_end = close - first.len_utf8();
            if inner_end >= inner_start {
                return Some((key, inner_start..inner_end));
            }
        }
    } else {
        for (offset, c) in line[start..end].char_indices() {
            if c == '#'
                && line[..start + offset]
                    .chars()
                    .next_back()
                    .is_some_and(char::is_whitespace)
            {
                end = start + line[start..start + offset].trim_end().len();
                break;
            }
        }
    }
    Some((key, start..end))
}

/// Returns the text of a secret file, such as `.env`, with the value of every entry whose
/// name or value is a credential replaced by [`MASK`], whatever the case of the name, and
/// everything [`mask_text`] masks.
pub fn mask_secret_file(text: &str) -> String {
    mask_lines(text, MaskMode::SecretFile)
}

/// Returns the text of a secret file that is also a configuration file, such as a JSON or
/// YAML file marked secret, masked as both [`mask_secret_file`] and [`mask_config_file`] mask
/// it, so marking a configuration file secret never shows more of it.
pub fn mask_secret_config_file(text: &str) -> String {
    mask_lines(text, MaskMode::SecretConfigFile)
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

const CONFIG_NAMES: &[&str] = &[
    ".npmrc",
    ".netrc",
    "_netrc",
    ".pypirc",
    ".yarnrc",
    ".git-credentials",
    "credentials",
];

/// Returns whether a file called `name` is a configuration file whose entries are masked by
/// name whatever their case: YAML, TOML, INI, properties and JSON files, `.npmrc`, `.netrc`,
/// `.pypirc`, `.yarnrc`, `.git-credentials`, `credentials` and `.kube/config`.
pub fn config_file(name: &str) -> bool {
    let name = name.replace('\\', "/").to_ascii_lowercase();
    if name == ".kube/config" || name.ends_with("/.kube/config") {
        return true;
    }
    let base = name.rsplit('/').next().unwrap_or(&name);
    CONFIG_NAMES.contains(&base)
        || base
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
/// `$VAR` or `env("X")` stays as written. Dependency entries in Cargo.toml and package.json
/// stay visible.
pub fn mask_config_file(text: &str) -> String {
    mask_lines(text, MaskMode::ConfigFile)
}

/// Returns the text of a file called `name` masked for the model: a `.env` file as
/// [`mask_secret_file`] masks it, a configuration file as [`mask_config_file`] does, a
/// `.pgpass` or `pgpass.conf` file with the password field of each line masked, and any
/// other file, such as source code, as [`mask_text`] does. In a configuration file, the
/// values of docker's `auth`, `identitytoken` and `registrytoken` keys are masked too.
pub fn mask_file(name: &str, text: &str) -> String {
    let mode = file_mask_mode(name, false).unwrap_or(MaskMode::Text);
    mask_lines(text, mode)
}

/// Returns the credentials in the text of a secret file, each with the name of its entry
/// if it has one: what [`mask_secret_file`] would hide, for recording. When [`config_file`]
/// recognises `name`, the entries [`mask_config_file`] would hide are recorded too.
pub fn secret_file_values(name: &str, text: &str) -> Vec<(Option<String>, String)> {
    let config = config_file(name);
    let pgpass = pgpass_file(name);
    let mut tracker = ConfigTracker::default();
    let mut out = Vec::new();
    let lines: Vec<&str> = text.lines().collect();
    let mut index = 0;
    while index < lines.len() {
        let line = lines[index];
        if let Some((begin, marker_end)) = pem_begin(line)
            && !line[marker_end..].contains("-----END ")
            && pem_prefix(&line[..begin])
        {
            let key = entry(line).map(|(key, _)| key.to_string());
            let mut body = Vec::new();
            let rest = line[marker_end..].trim();
            if !rest.is_empty() && rest != "\"" && rest != "'" {
                body.push(rest.to_string());
            }
            index += 1;
            while index < lines.len() {
                let current = lines[index];
                index += 1;
                if let Some(end) = current.find("-----END ") {
                    let before = current[..end].trim();
                    if !before.is_empty() {
                        body.push(before.to_string());
                    }
                    break;
                }
                body.push(current.to_string());
            }
            if !body.is_empty() {
                out.push((key, body.join("\n")));
            }
            continue;
        }
        let mut config_ranges = Vec::new();
        if config {
            config_entries(line, &mut tracker, &mut config_ranges);
            netrc_passwords(line, &mut config_ranges);
        }
        if pgpass {
            pgpass_password(line, &mut config_ranges);
        }
        let mut recorded = false;
        if let Some((key, span)) = entry(line)
            && let Some(part) = secret_part(Some(key), &line[span])
        {
            out.push((Some(key.to_string()), part.to_string()));
            recorded = true;
        }
        if !recorded && !line.trim_start().starts_with('#') {
            let mut ranges = config_ranges;
            ranges.extend(tokens(line));
            ranges.extend(url_passwords(line));
            ranges.extend(url_secrets(line));
            ranges.extend(connection_pairs(line));
            ranges.sort_by_key(|r| (r.start, std::cmp::Reverse(r.end)));
            let mut merged: Vec<Range<usize>> = Vec::new();
            for range in ranges {
                if let Some(last) = merged.last_mut()
                    && range.start < last.end
                {
                    last.end = last.end.max(range.end);
                } else {
                    merged.push(range);
                }
            }
            for range in merged {
                out.push((None, line[range].to_string()));
            }
        }
        index += 1;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_url_after_any_character_is_masked_without_a_panic() {
        for before in [
            "",
            " ",
            "\u{ff08}",
            "\u{201c}",
            "\u{2192}",
            "\u{1f600}",
            "\u{e9}",
        ] {
            let ranges = |url: &str| url_passwords(&format!("{before}{url}"));
            assert!(ranges("https://example.com").is_empty());
            assert!(ranges("://example.com").is_empty());
            let start = before.len() + "https://me:".len();
            assert_eq!(
                ranges("https://me:hunter22@example.com"),
                vec![Range {
                    start,
                    end: start + "hunter22".len()
                }]
            );
        }
    }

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
            "MYSQL_PWD",
            "mysqlPwd",
            "PGPASSWORD",
            "DOCKER_AUTH_CONFIG",
            "AUTH_CONFIG",
            "SECRETKEY",
            "SECRETKEYS",
            "MYCREDENTIAL",
            "MYCREDENTIALS",
            "XTOKEN",
            "API_KEYS",
            "AUTH_KEY",
            "API_TOKENS",
            "AUTH_TOKENS",
            "SECRETTOKENS",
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
            "password",
            "api-key",
            "auth-token",
            "db-password",
        ] {
            assert!(secret_name(name), "{name}");
        }
        for name in [
            "MAX_TOKENS",
            "MAXTOKENS",
            "TOKENIZERS_PARALLELISM",
            "NODE_ENV",
            "PORT",
            "DATABASE_HOST",
            "AUTHOR",
            "GIT_AUTHOR_NAME",
            "PASSTHROUGH",
            "BYPASS_CACHE",
            "PUBLIC_KEY",
            "PUBLICKEY",
            "SORT_KEY",
            "SORTKEY",
            "PWD",
            "OLDPWD",
            "PWD_PATH",
            "PWD_HOME",
            "SSH_AUTH_SOCK",
            "PASSWORD_FILE",
            "GOOGLE_APPLICATION_CREDENTIALS_PATH",
            "AUTH_URL",
            "AUTH_ENABLED",
            "KEYBOARD",
            "MONKEY_ISLAND",
            "jsonwebtoken",
            "csrf-token",
            "secret-service",
            "@aws-sdk/credential-providers",
            "token-store",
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
            ("FOO", "sk_live_4eC39HqLyjWDarjtT1zdp7dc", "***"),
            ("FOO", "rk_live_4eC39HqLyjWDarjtT1zdp7dc", "***"),
            ("FOO", "sk_test_4eC39HqLyjWDarjtT1zdp7dc", "***"),
            ("FOO", "rk_test_4eC39HqLyjWDarjtT1zdp7dc", "***"),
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
            "a\n-----BEGIN OPENSSH PRIVATE KEY-----\n***\n***\n-----END OPENSSH PRIVATE KEY-----\nz\n"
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
    fn quoted_private_keys_mask_their_body_and_end_quote() {
        let env = "OTHER=1\nPRIVATE_KEY=\"-----BEGIN RSA PRIVATE KEY-----\n\
                   MIIEowIBAAKCAQEA1234\nAAAA5678BBBB\n-----END RSA PRIVATE KEY-----\"\n\
                   API_KEY=abc12345\n";
        let masked = "OTHER=1\nPRIVATE_KEY=\"-----BEGIN RSA PRIVATE KEY-----\n***\n***\n\
                      -----END RSA PRIVATE KEY-----\"\nAPI_KEY=***\n";
        assert_eq!(mask_text(env), masked);
        assert_eq!(mask_secret_file(env), masked);
        assert_eq!(mask_file(".env", env), masked);
        assert_eq!(mask_text(masked), masked);
        assert_eq!(mask_secret_file(masked), masked);
        assert_eq!(mask_file(".env", masked), masked);
        let single = "KEY='-----BEGIN PRIVATE KEY-----\nMIIEv\n-----END PRIVATE KEY-----'\n";
        assert_eq!(
            mask_text(single),
            "KEY='-----BEGIN PRIVATE KEY-----\n***\n-----END PRIVATE KEY-----'\n"
        );
        let unquoted = "KEY=-----BEGIN PRIVATE KEY-----\nMIIEv\n-----END PRIVATE KEY-----\n";
        assert_eq!(
            mask_text(unquoted),
            "KEY=-----BEGIN PRIVATE KEY-----\n***\n-----END PRIVATE KEY-----\n"
        );
        assert_eq!(
            mask_text("PRIVATE_KEY=\"-----BEGIN PRIVATE KEY-----\nMIIEv\n"),
            "PRIVATE_KEY=\"-----BEGIN PRIVATE KEY-----\n***\n"
        );
        assert_eq!(
            mask_secret_file("PRIVATE_KEY=\"-----BEGIN PRIVATE KEY-----\nMIIEv\n"),
            "PRIVATE_KEY=\"-----BEGIN PRIVATE KEY-----\n***\n"
        );
    }

    #[test]
    fn go_test_status_lines_stay_visible() {
        for line in [
            "--- PASS: TestParseConfig (0.00s)",
            "--- PASS: TestParseConfig/subtest (0.00s)",
            "PASS: TestParseConfig (0.00s)",
            "    --- PASS: TestParseConfig (0.00s)",
            "--- FAIL: TestParseConfig (0.00s)",
        ] {
            assert_eq!(mask_text(line), line, "{line}");
        }
        assert_eq!(mask_text("PASS=hunter2"), "PASS=***");
        assert_eq!(mask_text("DB_PASS: hunter2"), "DB_PASS: ***");
        assert_eq!(mask_text("PASS: s3cretpass"), "PASS: ***");
        assert_eq!(
            mask_text("--- PASS: TestParseConfig (0.00s)\nDB_PASSWORD: hunter2\n"),
            "--- PASS: TestParseConfig (0.00s)\nDB_PASSWORD: ***\n"
        );
    }

    #[test]
    fn pgpass_passwords_and_docker_registry_credentials_are_masked() {
        assert_eq!(
            mask_file(
                "/home/me/.pgpass",
                "# local\ndb.example.com:5432:prod:admin:S3cretPgPass\n*:*:*:app\\:ro:pa\\:ss:word\r\nhost:5432:db:user:\n",
            ),
            "# local\ndb.example.com:5432:prod:admin:***\n*:*:*:app\\:ro:***\r\nhost:5432:db:user:\n",
        );
        assert_eq!(
            LineMasker::for_file("pgpass.conf", true).mask_str("h:1:d:u:hunter2\n"),
            "h:1:d:u:***\n"
        );
        assert_eq!(
            secret_file_values(".pgpass", "h:1:d:u:hunter2\n"),
            vec![(None, "hunter2".to_string())]
        );
        let docker = "{\n  \"auths\": {\n    \"https://index.docker.io/v1/\": {\n      \"auth\": \"Ym9iOmh1bnRlcjJwYXNz\"\n    },\n    \"ghcr.io\": {\"identitytoken\": \"abcdef123\", \"registrytoken\": \"ghi456\"}\n  },\n  \"credsStore\": \"desktop\"\n}\n";
        let masked = mask_file("/home/me/.docker/config.json", docker);
        for hidden in ["Ym9iOmh1bnRlcjJwYXNz", "abcdef123", "ghi456"] {
            assert!(!masked.contains(hidden), "{masked}");
        }
        assert!(
            masked.contains("\"auth\": \"***\"") && masked.contains("\"credsStore\": \"desktop\""),
            "{masked}"
        );
        let recorded = secret_file_values("config.json", docker);
        assert!(
            recorded
                .iter()
                .any(|(_, value)| value == "Ym9iOmh1bnRlcjJwYXNz"),
            "{recorded:?}"
        );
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
            secret_file_values(".env", env),
            vec![
                (Some("API_KEY".into()), "sk-test/0123456789+abcdef".into()),
                (Some("db_password".into()), "abc".into()),
                (Some("auth_token".into()), "xyz".into()),
            ]
        );
    }

    #[test]
    fn config_dependencies_stay_visible_but_secrets_are_masked() {
        let package = "{\n  \"name\": \"app\",\n  \"dependencies\": {\n    \"jsonwebtoken\": \"^9.0.0\",\n    \"@aws-sdk/credential-providers\": \"^3.0.0\",\n    \"secret-service\": \"^4.0.0\",\n    \"csrf-token\": \"^1.0.0\",\n    \"token-store\": \"latest\"\n  },\n  \"password\": \"hunter2\"\n}\n";
        assert_eq!(
            mask_file("package.json", package),
            "{\n  \"name\": \"app\",\n  \"dependencies\": {\n    \"jsonwebtoken\": \"^9.0.0\",\n    \"@aws-sdk/credential-providers\": \"^3.0.0\",\n    \"secret-service\": \"^4.0.0\",\n    \"csrf-token\": \"^1.0.0\",\n    \"token-store\": \"latest\"\n  },\n  \"password\": \"***\"\n}\n"
        );
        let cargo = "[package]\nname = \"app\"\nversion = \"0.1.0\"\n\n[dependencies]\njsonwebtoken = \"9.3\"\nsecret-service = \"4.0.0\"\nserde = \"1.0\"\n\n[db]\npassword = \"hunter2\"\n";
        assert_eq!(
            mask_file("Cargo.toml", cargo),
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\n\n[dependencies]\njsonwebtoken = \"9.3\"\nsecret-service = \"4.0.0\"\nserde = \"1.0\"\n\n[db]\npassword = \"***\"\n"
        );
        for (name, value) in [
            ("jsonwebtoken", "^9.0.0"),
            ("secret-service", "4.0.0"),
            ("csrf-token", "^1.0.0"),
            ("@aws-sdk/credential-providers", "^3.0.0"),
        ] {
            let line = format!("\"{name}\": \"{value}\"");
            assert_eq!(mask_config_file(&line), line, "{line}");
        }
        assert_eq!(
            mask_config_file("jsonwebtoken = \"9.3\""),
            "jsonwebtoken = \"9.3\""
        );
        assert_eq!(
            mask_config_file("password: hunter2\napi_key: \"abc\"\n"),
            "password: ***\napi_key: \"***\"\n"
        );
        for (input, expected) in [
            ("jsonwebtoken = \"9.3\"", "jsonwebtoken = \"9.3\""),
            ("password = \"hunter2\"", "password = \"***\""),
            ("token = \"1.2.3\"", "token = \"1.2.3\""),
            ("secret = \"hunter2\"", "secret = \"***\""),
        ] {
            assert_eq!(mask_config_file(input), expected, "{input}");
        }
    }

    #[test]
    fn secret_file_values_record_private_key_bodies() {
        let env = "OTHER=1\nPRIVATE_KEY=\"-----BEGIN RSA PRIVATE KEY-----\n\
                   MIIEowIBAAKCAQEA1234\nAAAA5678BBBB\n-----END RSA PRIVATE KEY-----\"\n\
                   API_KEY=abc12345\n";
        assert_eq!(
            secret_file_values(".env", env),
            vec![
                (
                    Some("PRIVATE_KEY".into()),
                    "MIIEowIBAAKCAQEA1234\nAAAA5678BBBB".into()
                ),
                (Some("API_KEY".into()), "abc12345".into()),
            ]
        );
        let pem = "-----BEGIN OPENSSH PRIVATE KEY-----\nb3BlbnNzaC1rZXk\nAAAA\n-----END OPENSSH PRIVATE KEY-----\n";
        assert_eq!(
            secret_file_values("id_rsa", pem),
            vec![(None, "b3BlbnNzaC1rZXk\nAAAA".into())]
        );
    }

    #[test]
    fn line_masker_matches_file_masking_and_keeps_key_state() {
        let env = "PRIVATE_KEY=\"-----BEGIN RSA PRIVATE KEY-----\n\
                   MIIEowIBAAKCAQEA1234\nAAAA5678BBBB\n-----END RSA PRIVATE KEY-----\"\n\
                   API_KEY=abc12345\n";
        let mut masker = LineMasker::for_file(".env", false);
        let lines: Vec<String> = env.lines().map(|line| masker.mask_line(line)).collect();
        assert_eq!(
            lines,
            vec![
                "PRIVATE_KEY=\"-----BEGIN RSA PRIVATE KEY-----",
                "***",
                "***",
                "-----END RSA PRIVATE KEY-----\"",
                "API_KEY=***",
            ]
        );
        let mut whole = LineMasker::for_file(".env", false);
        assert_eq!(whole.mask_str(env), mask_file(".env", env));
        let mut seed = LineMasker::secret_file();
        assert_eq!(
            seed.mask_line("PRIVATE_KEY=\"-----BEGIN RSA PRIVATE KEY-----"),
            "PRIVATE_KEY=\"-----BEGIN RSA PRIVATE KEY-----"
        );
        assert_eq!(seed.mask_line("MIIEowIBAAKCAQEA1234"), "***");
        assert_eq!(
            seed.mask_line("-----END RSA PRIVATE KEY-----\""),
            "-----END RSA PRIVATE KEY-----\""
        );
        assert_eq!(seed.mask_line("API_KEY=abc12345"), "API_KEY=***");
        let cargo = "[dependencies]\njsonwebtoken = \"9.3\"\n[db]\npassword = \"hunter2\"\n";
        let mut config = LineMasker::for_file("Cargo.toml", false);
        assert_eq!(config.mask_str(cargo), mask_file("Cargo.toml", cargo));
        let mut config_lines = LineMasker::for_file("Cargo.toml", false);
        let masked_lines: Vec<String> = cargo.lines().map(|l| config_lines.mask_line(l)).collect();
        assert_eq!(
            masked_lines,
            vec![
                "[dependencies]",
                "jsonwebtoken = \"9.3\"",
                "[db]",
                "password = \"***\"",
            ]
        );
        let mut text = LineMasker::text();
        assert_eq!(
            text.mask_line("--- PASS: TestParseConfig (0.00s)"),
            "--- PASS: TestParseConfig (0.00s)"
        );
        assert_eq!(text.mask_line("DB_PASSWORD=hunter2"), "DB_PASSWORD=***");
    }

    #[test]
    fn config_lines_mask_multiple_entries_and_inline_tables() {
        assert_eq!(
            mask_config_file(
                "{\"username\":\"app\",\"password\":\"hunter2\",\"nested\":{\"api_key\":\"abc\"}}"
            ),
            "{\"username\":\"app\",\"password\":\"***\",\"nested\":{\"api_key\":\"***\"}}"
        );
        assert_eq!(
            mask_config_file("db = { host = \"localhost\", password = \"hunter2\" }"),
            "db = { host = \"localhost\", password = \"***\" }"
        );
        assert_eq!(
            mask_config_file("servers = [{ password = \"hunter2\" }, { token = \"abc\" }]"),
            "servers = [{ password = \"***\" }, { token = \"***\" }]"
        );
        let minified = "{\"dependencies\":{\"jsonwebtoken\":\"latest\",\"secret-service\":\"latest\"},\"password\":\"hunter2\"}";
        assert_eq!(
            mask_config_file(minified),
            "{\"dependencies\":{\"jsonwebtoken\":\"latest\",\"secret-service\":\"latest\"},\"password\":\"***\"}"
        );
        let closing = "{\n  \"dependencies\": {\n    \"jsonwebtoken\": \"latest\" }, \"password\": \"hunter2\"\n}\n";
        assert_eq!(
            mask_config_file(closing),
            "{\n  \"dependencies\": {\n    \"jsonwebtoken\": \"latest\" }, \"password\": \"***\"\n}\n"
        );
        assert_eq!(
            mask_config_file("{\"password\": \"hunter2\", \"version\": \"1.2.3\"}"),
            "{\"password\": \"***\", \"version\": \"1.2.3\"}"
        );
        assert_eq!(
            mask_config_file(
                "dependencies = { jsonwebtoken = \"latest\", serde = \"1.0\" }\npassword = \"hunter2\"\n"
            ),
            "dependencies = { jsonwebtoken = \"latest\", serde = \"1.0\" }\npassword = \"***\"\n"
        );
    }

    #[test]
    fn common_credential_files_use_the_right_masking_style() {
        for name in [
            "credentials",
            "~/.aws/credentials",
            "/home/me/.aws/credentials",
            ".git-credentials",
            ".kube/config",
            "~/.kube/config",
            "/home/me/.kube/config",
        ] {
            assert!(config_file(name), "{name}");
        }
        assert!(!config_file("config"));
        assert!(!config_file("/home/me/config"));
        let aws = "[default]\naws_access_key_id = AKIAIOSFODNN7EXAMPLE\naws_secret_access_key = wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY\n";
        assert_eq!(
            mask_file("~/.aws/credentials", aws),
            "[default]\naws_access_key_id = ***\naws_secret_access_key = ***\n"
        );
        assert_eq!(
            mask_file(".git-credentials", "https://me:token12345@github.com\n"),
            "https://me:***@github.com\n"
        );
        assert_eq!(mask_file("prof.env", "api_key=abc12345\n"), "api_key=***\n");
        assert_eq!(
            mask_file("prod.env", "API_KEY=abc12345 # prod\n"),
            "API_KEY=*** # prod\n"
        );
        assert_eq!(
            mask_file("/home/me/.kube/config", "token: abc12345\n"),
            "token: ***\n"
        );
        let mut env = LineMasker::for_file("prod.env", false);
        assert_eq!(env.mask_line("api_key=abc12345"), "api_key=***");
        let mut aws = LineMasker::for_file("/home/me/.aws/credentials", false);
        assert_eq!(
            aws.mask_line("aws_secret_access_key = wJalrXUtnFEMI"),
            "aws_secret_access_key = ***"
        );
        let mut kube = LineMasker::for_file("/home/me/.kube/config", false);
        assert_eq!(kube.mask_line("token: abc12345"), "token: ***");
        let mut plain = LineMasker::for_file("config", false);
        assert_eq!(plain.mask_line("password = hunter2"), "password = hunter2");
    }

    #[test]
    fn secret_files_parse_comments_and_keyless_url_passwords() {
        let env =
            "API_KEY=supersecret123 # prod\nDB_PASSWORD=\"hunter2\" # local\nPORT=3000 # web\n";
        assert_eq!(
            mask_secret_file(env),
            "API_KEY=*** # prod\nDB_PASSWORD=\"***\" # local\nPORT=3000 # web\n"
        );
        assert_eq!(
            secret_file_values(".env", env),
            vec![
                (Some("API_KEY".into()), "supersecret123".into()),
                (Some("DB_PASSWORD".into()), "hunter2".into()),
            ]
        );
        let url = "postgres://app:s3cret@db/app\n";
        assert_eq!(mask_secret_file(url), "postgres://app:***@db/app\n");
        assert_eq!(
            secret_file_values(".env", url),
            vec![(None, "s3cret".into())]
        );
        let both = "postgres://u:pw12345@h https://u:token12345@h\n";
        assert_eq!(
            secret_file_values(".env", both),
            vec![(None, "pw12345".into()), (None, "token12345".into())]
        );
        assert_eq!(
            mask_secret_file(both),
            "postgres://u:***@h https://u:***@h\n"
        );
        let commented = "API_KEY=supersecret123\n# local note\n";
        assert_eq!(mask_secret_file(commented), "API_KEY=***\n# local note\n");
        assert_eq!(
            secret_file_values(".env", commented),
            vec![(Some("API_KEY".into()), "supersecret123".into())]
        );
    }

    #[test]
    fn compound_credential_names_are_scrubbed_from_child_env() {
        for name in [
            "SECRETKEY",
            "MYCREDENTIAL",
            "XTOKEN",
            "API_KEYS",
            "AUTH_KEY",
            "MYCREDENTIALS",
            "API_TOKENS",
        ] {
            assert!(secret_name(name), "{name}");
            assert!(is_secret(Some(name), "value123"), "{name}");
        }
        for name in [
            "MAX_TOKENS",
            "TOKENIZERS_PARALLELISM",
            "PUBLIC_KEY",
            "SORT_KEY",
            "AUTHOR",
            "PASSTHROUGH",
            "PATH",
            "jsonwebtoken",
            "csrf-token",
        ] {
            assert!(!secret_name(name), "{name}");
            assert!(!is_secret(Some(name), "value123"), "{name}");
        }
    }

    #[test]
    fn numbered_credential_names_are_masked() {
        for name in [
            "PASSWORD1",
            "TOKEN2",
            "SECRET2",
            "API_KEY2",
            "DB_PASSWORD2",
            "DB_PASSWORD_2",
            "GITHUB_TOKEN_V2",
            "STRIPE_SECRET2",
            "apiKey2",
        ] {
            assert!(secret_name(name), "{name}");
        }
        for name in [
            "MAX_TOKENS2",
            "OAUTH2_CLIENT_ID",
            "AUTH0_DOMAIN",
            "SHA256",
            "PWD2",
            "PASSWORD_FILE2",
        ] {
            assert!(!secret_name(name), "{name}");
        }
        assert_eq!(
            mask_text("TOKEN2=plainvalue12345\nDB_PASSWORD2=plainvalue12345\nPORT2=8080\n"),
            "TOKEN2=***\nDB_PASSWORD2=***\nPORT2=8080\n"
        );
        assert_eq!(
            mask_secret_file("TOKEN2 = spaced-value-123\n"),
            "TOKEN2 = ***\n"
        );
        assert_eq!(
            mask_value(Some("SENTRY_DSN2"), "https://abc123@o1.ingest.sentry.io/1"),
            "***"
        );
    }

    #[test]
    fn connection_string_secrets_and_app_keys_are_masked() {
        let env = "ConnectionStrings__Default=Server=db;Database=app;User Id=sa;Password=Sql5erverPw!;\n\
                   DATABASE_CONNECTION=Host=db;Username=app;Password=npgsqlPw1234\n\
                   AZURE_STORAGE_CONNECTION_STRING=DefaultEndpointsProtocol=https;AccountName=acct;AccountKey=bG9uZ2Jhc2U2NGtleXZhbHVlaGVyZQ==;EndpointSuffix=core.windows.net\n\
                   SERVICEBUS=Endpoint=sb://ns.servicebus.windows.net/;SharedAccessKeyName=Root;SharedAccessKey=c2hhcmVkYWNjZXNza2V5dmFsdWU=\n\
                   APP_KEY=base64:Zm9vYmFyYmF6cXV4MTIzNDU2Nzg5MDEyMzQ1Njc4OTA=\n";
        let masked = "ConnectionStrings__Default=Server=db;Database=app;User Id=sa;Password=***;\n\
                      DATABASE_CONNECTION=Host=db;Username=app;Password=***\n\
                      AZURE_STORAGE_CONNECTION_STRING=DefaultEndpointsProtocol=https;AccountName=acct;AccountKey=***;EndpointSuffix=core.windows.net\n\
                      SERVICEBUS=Endpoint=sb://ns.servicebus.windows.net/;SharedAccessKeyName=Root;SharedAccessKey=***\n\
                      APP_KEY=***\n";
        assert_eq!(mask_text(env), masked);
        assert_eq!(mask_text(masked), masked);
        assert!(is_secret(
            Some("AZURE_STORAGE_CONNECTION_STRING"),
            "DefaultEndpointsProtocol=https;AccountName=acct;AccountKey=abc123==;EndpointSuffix=x"
        ));
        assert!(is_secret(
            Some("DATABASE_CONNECTION"),
            "Host=db;Username=app;Password=npgsqlPw1234"
        ));
        for name in ["APP_KEY", "APP_KEYS", "APPKEY"] {
            assert!(secret_name(name), "{name}");
        }
        for name in [
            "APP_NAME",
            "APP_URL",
            "APP_ENV",
            "APP_DEBUG",
            "APP_KEY_PATH",
        ] {
            assert!(!secret_name(name), "{name}");
        }
        for line in [
            "Password=hunter2",
            "Enter Password=",
            "Server=db;Password={password};",
            "Server=db;Password=%s;",
            "Server=db;Password=${DB_PASSWORD};",
            "Endpoint=sb://ns/;SharedAccessKeyName=Root;",
            "APP_NAME=Laravel\nAPP_URL=http://localhost\n",
        ] {
            assert_eq!(mask_text(line), line, "{line}");
        }
    }

    #[test]
    fn secret_config_files_are_masked_at_least_as_much_as_unmarked_ones() {
        let json = "{\n  \"db\": {\n    \"password\": \"jsonpw12345\",\n    \"user\": \"x\"\n  },\n  \"api\": {\"token\": \"tok-abcdef123456\"}\n}\n";
        let masked = "{\n  \"db\": {\n    \"password\": \"***\",\n    \"user\": \"x\"\n  },\n  \"api\": {\"token\": \"***\"}\n}\n";
        assert_eq!(mask_file("secrets/creds.json", json), masked);
        assert_eq!(mask_secret_config_file(json), masked);
        assert_eq!(
            LineMasker::for_file("secrets/creds.json", true).mask_str(json),
            masked
        );
        assert_eq!(
            secret_file_values("secrets/creds.json", json),
            vec![
                (None, "jsonpw12345".into()),
                (None, "tok-abcdef123456".into()),
            ]
        );
        assert!(secret_file_values("secrets/creds.txt", json).is_empty());
        let env = "API_KEY=supersecret123\nPORT=3000\n";
        assert_eq!(
            LineMasker::for_file(".env", true).mask_str(env),
            "API_KEY=***\nPORT=3000\n"
        );
    }

    #[test]
    fn tokens_without_a_digit_are_masked_but_placeholders_are_not() {
        for (text, masked) in [
            ("glpat-AbCdEfGhIjKlMnOpQrSt", "***"),
            ("token glpat-AbCdEfGhIjKlMnOpQrStUv", "token ***"),
            ("sk_live_AbCdEfGhIjKlMnOpQrStUvWx", "***"),
            ("rk_test_AbCdEfGhIjKlMnOpQrStUvWx", "***"),
            ("sk_live_51HqLyjWDarjtT1zdp7dcAbCdEf", "***"),
            ("key sk_live_4eC39HqLyjWDarjtT1zdp7dc", "key ***"),
            (
                "use bct1_0123456789abcdef0123456789abcdef_fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210.",
                "use ***.",
            ),
        ] {
            assert_eq!(mask_text(text), masked, "{text}");
        }
        for text in [
            "glpat-xxxxxxxxxxxxxxxxxxxx",
            "glpat-XXXXXXXXXXXXXXXXXXXX",
            "glpat-xXxXxXxXxXxXxXxXxXxX",
            "sk_live_0000000000000000",
            "ghp_xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx",
            "sk-learn-is-a-python-library-name",
            "bct1_0123456789abcdef0123456789abcdef",
            "AKIAABCDEFGHIJKLMNOP",
        ] {
            assert_eq!(mask_text(text), text, "{text}");
        }
    }

    #[test]
    fn query_string_passwords_and_webhook_tokens_are_masked() {
        let out = "JDBC=jdbc:mysql://h/db?user=u&password=Jd8cPw9xQ2zL\n\
                   DSN=mysql://h/db?password=qpw123\n\
                   SLACK=https://hooks.slack.com/services/T000/B000/q8ZkT3vLw9RbN2xYp4HcJ7mA\n\
                   DISCORD=https://discord.com/api/webhooks/123456789/abcdefABCDEF0123456789abcdef\n\
                   see https://example.com/cb?code=1&access_token=AbC123xyz#top\n";
        let masked = "JDBC=jdbc:mysql://h/db?user=u&password=***\n\
                      DSN=***\n\
                      SLACK=https://hooks.slack.com/services/T000/B000/***\n\
                      DISCORD=https://discord.com/api/webhooks/123456789/***\n\
                      see https://example.com/cb?code=1&access_token=***#top\n";
        assert_eq!(mask_text(out), masked);
        assert_eq!(mask_text(masked), masked);
        for (name, value) in [
            ("JDBC_URL", "jdbc:mysql://h/db?user=u&password=Jd8cPw9xQ2zL"),
            (
                "SLACK_WEBHOOK_URL",
                "https://hooks.slack.com/services/T000/B000/q8ZkT3vLw9RbN2xYp4HcJ7mA",
            ),
            ("JDBC_URL", "jdbc:postgresql://app:s3cret@db/app"),
        ] {
            assert!(is_secret(Some(name), value), "{name}={value}");
        }
        for (name, value) in [
            ("API_URL", "https://example.com/search?q=token&page=2"),
            ("CALLBACK", "https://example.com/cb?token={token}"),
            ("CALLBACK", "https://example.com/cb?password=<pw>"),
            (
                "SLACK_WEBHOOK_URL",
                "https://hooks.slack.com/services/T00000000/B00000000/XXXXXXXXXXXXXXXXXXXXXXXX",
            ),
            ("DB_URL", "jdbc:postgresql://db/app"),
        ] {
            assert!(!is_secret(Some(name), value), "{name}={value}");
        }
        for line in [
            "key=value&token=abc123",
            "curl 'https://api.example.com/items?key=abc&page=2'",
        ] {
            assert_eq!(mask_text(line), line, "{line}");
        }
    }

    #[test]
    fn a_key_body_before_an_orphan_end_line_is_masked() {
        let body = "MIIEowIBAAKCAQEAv7Nq9Yb2W8pZJ0rT4mQx1LkHsV3cDfGa6eUi5oRtYwPnBzCj\n\
                    Qx1LkHsV3cDfGa6eUi5oRtYwPnBzCjMIIEowIBAAKCAQEAv7Nq9Yb2W8pZJ0rT4m\n\
                    AbC9xYz==\n";
        let tail = format!("app started\n{body}-----END RSA PRIVATE KEY-----\nlog line\n");
        let masked = mask_text(&tail);
        assert_eq!(
            masked,
            "app started\n***\n***\n***\n-----END RSA PRIVATE KEY-----\nlog line\n"
        );
        assert_eq!(mask_text(&masked), masked);
        let separated =
            format!("short line\n\n{body}-----END PRIVATE KEY-----\n").replace("AbC9xYz==\n", "");
        assert_eq!(
            mask_text(&separated),
            "short line\n\n***\n***\n-----END PRIVATE KEY-----\n"
        );
        let cert = format!("{body}-----END CERTIFICATE-----\n");
        assert_eq!(mask_text(&cert), cert);
        let whole =
            format!("-----BEGIN RSA PRIVATE KEY-----\n{body}-----END RSA PRIVATE KEY-----\n");
        assert_eq!(
            mask_text(&whole),
            "-----BEGIN RSA PRIVATE KEY-----\n***\n***\n***\n-----END RSA PRIVATE KEY-----\n"
        );
        let mut lines = LineMasker::text();
        assert_eq!(lines.mask_str(&tail), masked);
    }

    #[test]
    fn escaped_quotes_do_not_end_a_masked_value() {
        let line = r#"SECRET_KEY="part1\"part2xyz""#;
        assert_eq!(mask_text(line), r#"SECRET_KEY="***""#);
        assert_eq!(mask_secret_file(line), r#"SECRET_KEY="***""#);
        assert_eq!(mask_text(r#"SECRET_KEY='a\'"#), r#"SECRET_KEY='***'"#);
    }
}
