use std::fmt::Write;

pub(crate) struct Page {
    pub title: Option<String>,
    pub text: String,
}

const RAW_TEXT: &[&str] = &["script", "style", "textarea", "xmp"];
const SKIPPED: &[&str] = &[
    "noscript", "template", "svg", "iframe", "object", "canvas", "select", "button",
];
const BLOCKS: &[&str] = &[
    "p",
    "div",
    "section",
    "article",
    "main",
    "header",
    "footer",
    "nav",
    "aside",
    "ul",
    "ol",
    "table",
    "tr",
    "blockquote",
    "figure",
    "figcaption",
    "dl",
    "dt",
    "dd",
    "details",
    "summary",
    "address",
    "body",
    "html",
];

pub(crate) fn to_markdown(html: &str, base: Option<&reqwest::Url>) -> Page {
    let mut out = String::new();
    let mut title = None;
    let mut skip: Vec<String> = Vec::new();
    let mut in_title = false;
    let mut title_text = String::new();
    let mut pre = 0usize;
    let mut links: Vec<Option<String>> = Vec::new();
    let mut rest = html;
    while !rest.is_empty() {
        let Some(open) = rest.find('<') else {
            text(rest, &mut out, &skip, pre, in_title, &mut title_text);
            break;
        };
        text(
            &rest[..open],
            &mut out,
            &skip,
            pre,
            in_title,
            &mut title_text,
        );
        rest = &rest[open..];
        if let Some(after) = rest.strip_prefix("<!--") {
            rest = after.find("-->").map_or("", |end| &after[end + 3..]);
            continue;
        }
        if rest.starts_with("<!") || rest.starts_with("<?") {
            rest = rest.find('>').map_or("", |end| &rest[end + 1..]);
            continue;
        }
        if !rest[1..].starts_with(|c: char| c.is_ascii_alphabetic() || c == '/') {
            text("<", &mut out, &skip, pre, in_title, &mut title_text);
            rest = &rest[1..];
            continue;
        }
        let Some(close) = tag_end(rest) else {
            text(rest, &mut out, &skip, pre, in_title, &mut title_text);
            break;
        };
        let raw = &rest[1..close];
        rest = &rest[close + 1..];
        let closing = raw.starts_with('/');
        let body = raw.trim_start_matches('/');
        let name_end = body
            .find(|c: char| c.is_whitespace() || c == '/' || c == '>')
            .unwrap_or(body.len());
        let name = body[..name_end].to_ascii_lowercase();
        if name.is_empty() || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') {
            text(
                &format!("<{raw}>"),
                &mut out,
                &skip,
                pre,
                in_title,
                &mut title_text,
            );
            continue;
        }
        let self_closing = raw.ends_with('/');
        if !closing && RAW_TEXT.contains(&name.as_str()) {
            let end = closing_tag(rest, &name);
            if name == "textarea" && skip.is_empty() {
                text(
                    &rest[..end],
                    &mut out,
                    &skip,
                    pre,
                    in_title,
                    &mut title_text,
                );
            }
            rest = &rest[end..];
            rest = rest.find('>').map_or("", |close| &rest[close + 1..]);
            continue;
        }
        if name == "title" && skip.is_empty() {
            in_title = !closing;
            if closing && title.is_none() {
                let collapsed = collapse(&decode(&title_text));
                if !collapsed.is_empty() {
                    title = Some(collapsed);
                }
            }
            continue;
        }
        if SKIPPED.contains(&name.as_str()) {
            if closing {
                if let Some(pos) = skip.iter().rposition(|s| *s == name) {
                    skip.truncate(pos);
                }
            } else if !self_closing {
                skip.push(name);
            }
            continue;
        }
        if !skip.is_empty() {
            continue;
        }
        let attrs = &body[name_end..];
        match name.as_str() {
            "br" => out.push('\n'),
            "hr" => out.push_str("\n\n---\n\n"),
            "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => {
                if closing {
                    out.push_str("\n\n");
                } else {
                    let level = name.as_bytes()[1] - b'0';
                    out.push_str("\n\n");
                    out.push_str(&"#".repeat(usize::from(level)));
                    out.push(' ');
                }
            }
            "li" if !closing => out.push_str("\n- "),
            "pre" => {
                if closing {
                    pre = pre.saturating_sub(1);
                    out.push_str("\n```\n\n");
                } else {
                    pre += 1;
                    out.push_str("\n\n```\n");
                }
            }
            "code" if pre == 0 => out.push('`'),
            "td" | "th" if !closing => out.push_str(" | "),
            "a" => {
                if closing {
                    if let Some(Some(href)) = links.pop() {
                        let _ = write!(out, "]({href})");
                    }
                } else {
                    let href = attribute(attrs, "href")
                        .map(|h| decode(&h))
                        .filter(|h| {
                            !h.trim_start()
                                .to_ascii_lowercase()
                                .starts_with("javascript:")
                        })
                        .and_then(|h| match base {
                            Some(base) => base.join(h.trim()).ok().map(|u| u.to_string()),
                            None => Some(h),
                        })
                        .filter(|h| h.starts_with("http://") || h.starts_with("https://"));
                    if href.is_some() {
                        out.push('[');
                    }
                    links.push(href);
                }
            }
            "img" => {
                if let Some(alt) = attribute(attrs, "alt").filter(|a| !a.trim().is_empty()) {
                    let _ = write!(out, "[image: {}]", collapse(&decode(&alt)));
                }
            }
            other if BLOCKS.contains(&other) => out.push_str("\n\n"),
            _ => {}
        }
    }
    Page {
        title,
        text: tidy(&out),
    }
}

fn tag_end(rest: &str) -> Option<usize> {
    let mut quote = None;
    for (i, c) in rest.char_indices().skip(1) {
        match (quote, c) {
            (Some(q), c) if c == q => quote = None,
            (None, '"' | '\'') => quote = Some(c),
            (None, '>') => return Some(i),
            _ => {}
        }
    }
    None
}

fn text(
    raw: &str,
    out: &mut String,
    skip: &[String],
    pre: usize,
    in_title: bool,
    title: &mut String,
) {
    if in_title {
        title.push_str(raw);
        return;
    }
    if !skip.is_empty() || raw.is_empty() {
        return;
    }
    let decoded = decode(raw);
    if pre > 0 {
        out.push_str(&decoded);
        return;
    }
    let mut last_space = out.ends_with([' ', '\n']) || out.is_empty();
    for c in decoded.chars() {
        if c.is_whitespace() {
            if !last_space {
                out.push(' ');
                last_space = true;
            }
        } else {
            out.push(c);
            last_space = false;
        }
    }
}

fn attribute(attrs: &str, wanted: &str) -> Option<String> {
    let mut rest = attrs;
    loop {
        rest = rest.trim_start_matches(|c: char| c.is_whitespace() || c == '/');
        if rest.is_empty() {
            return None;
        }
        let name_end = rest
            .find(|c: char| c.is_whitespace() || c == '=' || c == '/')
            .unwrap_or(rest.len());
        let name = rest[..name_end].to_ascii_lowercase();
        rest = rest[name_end..].trim_start();
        let value = if let Some(after) = rest.strip_prefix('=') {
            let after = after.trim_start();
            if let Some(q) = after.chars().next().filter(|c| *c == '"' || *c == '\'') {
                let inner = &after[1..];
                let end = inner.find(q).unwrap_or(inner.len());
                rest = inner.get(end + 1..).unwrap_or("");
                inner[..end].to_string()
            } else {
                let end = after.find(char::is_whitespace).unwrap_or(after.len());
                rest = &after[end..];
                after[..end].to_string()
            }
        } else {
            String::new()
        };
        if name == wanted {
            return Some(value);
        }
        if name_end == 0 {
            return None;
        }
    }
}

pub(crate) fn decode(text: &str) -> String {
    if !text.contains('&') {
        return text.to_string();
    }
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        rest = &rest[amp..];
        let end = rest[1..]
            .find(|c: char| c == ';' || c == '&' || c.is_whitespace())
            .map(|i| i + 1);
        let (entity, consumed) = match end {
            Some(end) if rest.as_bytes()[end] == b';' => (&rest[1..end], end + 1),
            _ => ("", 0),
        };
        let decoded = match entity {
            "amp" => Some('&'),
            "lt" => Some('<'),
            "gt" => Some('>'),
            "quot" => Some('"'),
            "apos" => Some('\''),
            "nbsp" => Some(' '),
            "mdash" => Some('—'),
            "ndash" => Some('–'),
            "hellip" => Some('…'),
            "copy" => Some('©'),
            e if e.starts_with("#x") || e.starts_with("#X") => u32::from_str_radix(&e[2..], 16)
                .ok()
                .and_then(char::from_u32),
            e if e.starts_with('#') => e[1..].parse().ok().and_then(char::from_u32),
            _ => None,
        };
        match decoded {
            Some(c) if consumed > 0 => {
                out.push(c);
                rest = &rest[consumed..];
            }
            _ => {
                out.push('&');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

fn collapse(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn tidy(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut blank = 0;
    let mut fenced = false;
    for line in text.lines() {
        let line = if fenced { line.trim_end() } else { line.trim() };
        if line.starts_with("```") {
            fenced = !fenced;
        }
        if line.is_empty() {
            blank += 1;
            if blank > 1 {
                continue;
            }
        } else {
            blank = 0;
        }
        out.push_str(line);
        out.push('\n');
    }
    out.trim().to_string()
}

fn closing_tag(rest: &str, name: &str) -> usize {
    let bytes = rest.as_bytes();
    let mut from = 0;
    while let Some(offset) = rest[from..].find("</") {
        let start = from + offset;
        let after = start + 2;
        if bytes
            .get(after..after + name.len())
            .is_some_and(|candidate| candidate.eq_ignore_ascii_case(name.as_bytes()))
        {
            return start;
        }
        from = after;
    }
    rest.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converts_many_raw_text_elements_in_linear_time() {
        let mut html = String::from("<html><body><p>hi</p>");
        for _ in 0..50_000 {
            html.push_str("<script></script><STYLE>x</Style>");
        }
        html.push_str("<p>bye</p></body></html>");
        let started = std::time::Instant::now();
        let page = to_markdown(&html, None);
        assert!(
            started.elapsed() < std::time::Duration::from_secs(5),
            "{:?}",
            started.elapsed()
        );
        assert!(page.text.starts_with("hi"), "{}", page.text);
        assert!(page.text.ends_with("bye"), "{}", page.text);
        assert!(!page.text.contains('x'), "{}", page.text);
    }

    #[test]
    fn finds_closing_tags_case_insensitively() {
        assert_eq!(closing_tag("a</b</SCRIPT>", "script"), 4);
        assert_eq!(closing_tag("a</scrip", "script"), 8);
        assert_eq!(closing_tag("é</Style>", "style"), 2);
    }

    #[test]
    fn converts_structure_links_and_entities() {
        let base = reqwest::Url::parse("https://example.com/docs/").unwrap();
        let page = to_markdown(
            r#"<!doctype html><html><head><title> The &amp; Title </title>
            <style>body { color: red }</style><script>alert("x")</script></head>
            <body><h1>Heading</h1><p>Some <b>bold</b> text &lt;tag&gt; &#169; &#x263A;
            and <a href="page.html">a link</a>, <a href="javascript:evil()">bad</a>.</p>
            <ul><li>one</li><li>two</li></ul>
            <pre>fn main() {
    println!("hi");
}</pre><!-- hidden --><img src="x.png" alt="A cat"></body></html>"#,
            Some(&base),
        );
        assert_eq!(page.title.as_deref(), Some("The & Title"));
        assert!(page.text.contains("# Heading"), "{}", page.text);
        assert!(
            page.text.contains("Some bold text <tag> © ☺"),
            "{}",
            page.text
        );
        assert!(
            page.text
                .contains("[a link](https://example.com/docs/page.html)"),
            "{}",
            page.text
        );
        assert!(page.text.contains(", bad."), "{}", page.text);
        assert!(page.text.contains("- one\n- two"), "{}", page.text);
        assert!(
            page.text
                .contains("```\nfn main() {\n    println!(\"hi\");\n}\n```"),
            "{}",
            page.text
        );
        assert!(page.text.contains("[image: A cat]"));
        assert!(!page.text.contains("alert"));
        assert!(!page.text.contains("color"));
        assert!(!page.text.contains("hidden"));
    }

    #[test]
    fn keeps_text_around_scripts_comparisons_and_forms() {
        let page = to_markdown(
            r#"<html><head><title>T</title><meta charset="utf-8">
            <script>for (i=0;i<n;i++) { if (a</b) x = "</div>"; }</script>
            <body><form action="/s"><p>Inside the form: 3 < 4 and more.</p>
            <svg><title>icon</title></svg><textarea>typed</textarea></form></body>"#,
            None,
        );
        assert_eq!(page.title.as_deref(), Some("T"));
        assert!(
            page.text.contains("Inside the form: 3 < 4 and more."),
            "{}",
            page.text
        );
        assert!(page.text.contains("typed"), "{}", page.text);
        assert!(!page.text.contains("for (i"), "{}", page.text);
        assert!(!page.text.contains("icon"), "{}", page.text);
    }
}
