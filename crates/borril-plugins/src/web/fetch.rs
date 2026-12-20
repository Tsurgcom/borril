use super::html;
use super::net::is_private;
use borril_kernel::{
    OnSteerPolicy, PendingInteraction, RuleAction, RuleScope, RuleSubject, RuleVerdict, ScopedRule,
    evaluate_rules, url_host,
};
use borril_providers::HttpTransportConfig;
use borril_providers::http_common::http_client_builder;
use borril_runtime::{ToolCx, ToolError};
use reqwest::Url;
use reqwest::header::{ACCEPT, CONTENT_TYPE, LOCATION, USER_AGENT};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, SocketAddr};
use std::sync::Mutex;
use std::time::Duration;
use tokio::time::{Instant, timeout_at};

pub(crate) const TOOL: &str = "web_fetch";

pub(crate) struct Fetcher {
    pub max_bytes: usize,
    pub max_chars: usize,
    pub timeout: Duration,
    pub max_redirects: usize,
    approvals: Mutex<HashMap<String, HashMap<String, HashSet<IpAddr>>>>,
}

struct Target {
    url: Url,
    host: String,
    addrs: Vec<SocketAddr>,
}

impl Fetcher {
    pub(crate) fn new() -> Self {
        Self {
            max_bytes: 2 * 1024 * 1024,
            max_chars: 100_000,
            timeout: Duration::from_secs(20),
            max_redirects: 5,
            approvals: Mutex::new(HashMap::new()),
        }
    }

    fn approval_key(cx: &ToolCx) -> String {
        format!("{}\u{0}{}", cx.instance_id.canonical(), cx.call_id)
    }

    fn approved(&self, cx: &ToolCx, target: &Target) -> bool {
        cx.approved
            && self
                .approvals
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(&Self::approval_key(cx))
                .and_then(|hosts| hosts.get(&target.host))
                .is_some_and(|ips| target.addrs.iter().all(|a| ips.contains(&a.ip())))
    }

    fn ask(&self, cx: &ToolCx, target: &Target, url: &str, reason: &str) -> ToolError {
        let mut approvals = self.approvals.lock().unwrap_or_else(|e| e.into_inner());
        if approvals.len() >= 1024 {
            approvals.clear();
        }
        let asked = approvals.entry(Self::approval_key(cx)).or_default();
        asked
            .entry(target.host.clone())
            .or_default()
            .extend(target.addrs.iter().map(SocketAddr::ip));
        let addresses: Vec<String> = target.addrs.iter().map(|a| a.ip().to_string()).collect();
        ToolError::suspend(PendingInteraction {
            interaction_id: format!("web_fetch_{}_{}", cx.call_id, asked.len()),
            kind: "tool_approval".into(),
            prompt: format!("Allow web_fetch to reach {}? {reason}", target.host),
            payload: json!({
                "tool_name": TOOL,
                "call_id": cx.call_id,
                "args": {"url": url},
                "host": target.host,
                "addresses": addresses,
                "reason": reason,
            }),
            on_steer: OnSteerPolicy::Keep,
        })
    }

    fn forget(&self, cx: &ToolCx) {
        self.approvals
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&Self::approval_key(cx));
    }

    async fn vet(
        &self,
        url: &mut Url,
        raw: Option<&str>,
        cx: &ToolCx,
        hop: usize,
    ) -> Result<Target, ToolError> {
        if !matches!(url.scheme(), "http" | "https") {
            return Err(ToolError::model(format!(
                "web_fetch reads only http and https URLs, not {}",
                url.scheme()
            )));
        }
        if !url.username().is_empty() || url.password().is_some() {
            return Err(ToolError::model(
                "web_fetch refuses URLs with a user name or password",
            ));
        }
        let Some(raw_host) = url.host_str() else {
            return Err(ToolError::model("the URL has no host"));
        };
        let literal: Option<IpAddr> = raw_host
            .trim_start_matches('[')
            .trim_end_matches(']')
            .parse()
            .ok();
        let host = match literal {
            Some(ip) => ip.to_string(),
            None => raw_host.trim_end_matches('.').to_ascii_lowercase(),
        };
        if literal.is_none() && raw_host != host {
            url.set_host(Some(&host))
                .map_err(|e| ToolError::model(format!("invalid host: {e}")))?;
        }
        if let Some(raw) = raw
            && url_host(raw).as_deref() != Some(host.as_str())
        {
            return Err(ToolError::model(format!(
                "the URL's host is ambiguous; write it as {host}"
            )));
        }
        let subject = RuleSubject::Url { arg: "url".into() };
        let check = |text: &str| cx.rule_verdict(TOOL, &json!({ "url": text }), Some(&subject));
        let verdict = check(url.as_str());
        if let RuleVerdict::Deny(rule) = &verdict {
            return Err(ToolError::model(format!("denied by the rule {rule}")));
        }
        let port = url.port_or_known_default().unwrap_or(80);
        let addrs: Vec<SocketAddr> = match literal {
            Some(ip) => vec![SocketAddr::new(ip, port)],
            None => tokio::net::lookup_host((host.as_str(), port))
                .await
                .map_err(|e| ToolError::model(format!("could not resolve {host}: {e}")))?
                .collect(),
        };
        if addrs.is_empty() {
            return Err(ToolError::model(format!("{host} has no addresses")));
        }
        for addr in &addrs {
            let ip = addr.ip();
            let text = format!("http://{}/", bracketed(ip));
            if let RuleVerdict::Deny(rule) = check(&text) {
                return Err(ToolError::model(format!(
                    "{host} resolves to {ip}, which the rule {rule} denies"
                )));
            }
        }
        let target = Target {
            url: url.clone(),
            host,
            addrs,
        };
        if self.approved(cx, &target) {
            return Ok(target);
        }
        let private: Vec<IpAddr> = target
            .addrs
            .iter()
            .map(SocketAddr::ip)
            .filter(|ip| is_private(*ip))
            .collect();
        if !private.is_empty()
            && !private
                .iter()
                .all(|ip| developer_allows(&cx.permission_rules, *ip))
        {
            let listed: Vec<String> = private.iter().map(ToString::to_string).collect();
            return Err(self.ask(
                cx,
                &target,
                url.as_str(),
                &format!(
                    "It resolves to {}, a loopback, private or link-local address on this machine's network.",
                    listed.join(", ")
                ),
            ));
        }
        if hop > 0 && verdict == RuleVerdict::Ask {
            return Err(self.ask(
                cx,
                &target,
                url.as_str(),
                "A redirect leads there, and a permission rule asks before reaching it.",
            ));
        }
        Ok(target)
    }

    pub(crate) async fn fetch(
        &self,
        raw_url: &str,
        prompt: Option<&str>,
        cx: &ToolCx,
    ) -> Result<Value, ToolError> {
        let result = self.fetch_once(raw_url, prompt, cx).await;
        if !matches!(result, Err(ToolError::Suspend(_))) {
            self.forget(cx);
        }
        result
    }

    async fn fetch_once(
        &self,
        raw_url: &str,
        prompt: Option<&str>,
        cx: &ToolCx,
    ) -> Result<Value, ToolError> {
        let deadline = Instant::now() + self.timeout;
        let mut url = Url::parse(raw_url.trim())
            .map_err(|e| ToolError::model(format!("invalid URL: {e}")))?;
        url.set_fragment(None);
        let mut redirects = Vec::new();
        let mut hop = 0;
        let response = loop {
            let target = self
                .vet(&mut url, (hop == 0).then_some(raw_url), cx, hop)
                .await?;
            let client = http_client_builder(&HttpTransportConfig::default())
                .redirect(reqwest::redirect::Policy::none())
                .resolve_to_addrs(&target.host, &target.addrs)
                .build()
                .map_err(|e| ToolError::model(format!("HTTP client: {e}")))?;
            let request = client
                .get(target.url.clone())
                .header(USER_AGENT, concat!("borril-web-fetch/", env!("CARGO_PKG_VERSION")))
                .header(
                    ACCEPT,
                    "text/html,application/xhtml+xml,text/plain;q=0.9,text/markdown;q=0.9,application/json;q=0.8,*/*;q=0.1",
                )
                .send();
            let response = tokio::select! {
                biased;
                _ = cx.cancel.cancelled() => return Err(ToolError::model("cancelled")),
                sent = timeout_at(deadline, request) => match sent {
                    Err(_) => return Err(self.timed_out()),
                    Ok(Err(e)) => return Err(ToolError::model(format!("request failed: {}", e.without_url()))),
                    Ok(Ok(response)) => response,
                },
            };
            if !response.status().is_redirection() {
                break response;
            }
            let location = response
                .headers()
                .get(LOCATION)
                .and_then(|v| v.to_str().ok())
                .ok_or_else(|| ToolError::model("redirect without a Location header"))?;
            let next = target
                .url
                .join(location)
                .map_err(|e| ToolError::model(format!("invalid redirect: {e}")))?;
            hop += 1;
            if hop > self.max_redirects {
                return Err(ToolError::model(format!(
                    "more than {} redirects",
                    self.max_redirects
                )));
            }
            redirects.push(next.to_string());
            url = next;
        };
        let status = response.status();
        let content_type = response
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_ascii_lowercase();
        let kind = content_type
            .split(';')
            .next()
            .unwrap_or("")
            .trim()
            .to_string();
        let textual = kind.is_empty()
            || kind.starts_with("text/")
            || kind.ends_with("+xml")
            || kind.ends_with("+json")
            || matches!(
                kind.as_str(),
                "application/json" | "application/xml" | "application/javascript"
            );
        if !textual {
            return Ok(json!({
                "url": url.as_str(),
                "status": status.as_u16(),
                "content_type": kind,
                "error": "web_fetch reads text and HTML pages only; this content type was not read",
            }));
        }
        let (bytes, cut_bytes) = self.read_body(response, deadline, cx).await?;
        let body = String::from_utf8_lossy(&bytes).into_owned();
        drop(bytes);
        let html = kind.contains("html")
            || (kind.is_empty()
                && body.trim_start().get(..15).is_some_and(|s| {
                    s.to_ascii_lowercase().starts_with("<!doctype html")
                        || s.to_ascii_lowercase().starts_with("<html")
                }));
        let base = url.clone();
        let max_chars = self.max_chars;
        let question = prompt.map(str::to_owned);
        let (title, content, cut_chars) = crate::blocking::spawn_blocking(
            move || {
                let (title, text) = if html {
                    let page = html::to_markdown(&body, Some(&base));
                    (page.title, page.text)
                } else {
                    (None, body)
                };
                let (content, cut_chars) = shorten(&text, max_chars, question.as_deref());
                Ok((title, content, cut_chars))
            },
            |e| ToolError::fatal(format!("converting the page failed: {e}")),
        )
        .await?;
        let mut result = json!({
            "url": url.as_str(),
            "status": status.as_u16(),
            "content_type": kind,
            "content": content,
        });
        if let Some(title) = title {
            result["title"] = json!(title);
        }
        if !redirects.is_empty() {
            result["redirects"] = json!(redirects);
        }
        if cut_bytes || cut_chars {
            result["truncated"] = json!(true);
        }
        if let Some(prompt) = prompt.filter(|p| !p.trim().is_empty()) {
            result["prompt"] = json!(prompt);
        }
        Ok(result)
    }

    fn timed_out(&self) -> ToolError {
        ToolError::model(format!(
            "the page did not load within {} seconds",
            self.timeout.as_secs()
        ))
    }

    async fn read_body(
        &self,
        mut response: reqwest::Response,
        deadline: Instant,
        cx: &ToolCx,
    ) -> Result<(Vec<u8>, bool), ToolError> {
        let mut body = Vec::new();
        loop {
            let chunk = tokio::select! {
                biased;
                _ = cx.cancel.cancelled() => return Err(ToolError::model("cancelled")),
                chunk = timeout_at(deadline, response.chunk()) => match chunk {
                    Err(_) => return Err(self.timed_out()),
                    Ok(Err(e)) => return Err(ToolError::model(format!("reading the page failed: {}", e.without_url()))),
                    Ok(Ok(chunk)) => chunk,
                },
            };
            let Some(chunk) = chunk else {
                return Ok((body, false));
            };
            let room = self.max_bytes - body.len();
            if chunk.len() > room {
                body.extend_from_slice(&chunk[..room]);
                return Ok((body, true));
            }
            body.extend_from_slice(&chunk);
        }
    }
}

fn bracketed(ip: IpAddr) -> String {
    match ip {
        IpAddr::V4(v4) => v4.to_string(),
        IpAddr::V6(v6) => format!("[{v6}]"),
    }
}

fn developer_allows(rules: &[ScopedRule], ip: IpAddr) -> bool {
    let developer: Vec<ScopedRule> = rules
        .iter()
        .filter(|r| {
            r.scope == RuleScope::Developer
                && r.rule.action == RuleAction::Allow
                && r.rule
                    .pattern
                    .as_deref()
                    .is_some_and(|p| !p.contains(['*', '?']))
        })
        .cloned()
        .collect();
    let subject = RuleSubject::Url { arg: "url".into() };
    evaluate_rules(
        &developer,
        TOOL,
        &json!({ "url": format!("http://{}/", bracketed(ip)) }),
        Some(&subject),
        None,
    ) == RuleVerdict::Allow
}

fn shorten(text: &str, max_chars: usize, prompt: Option<&str>) -> (String, bool) {
    if text.chars().count() <= max_chars {
        return (text.to_string(), false);
    }
    let words: Vec<String> = prompt
        .unwrap_or("")
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| w.chars().count() > 2)
        .map(str::to_lowercase)
        .collect();
    if words.is_empty() {
        return (text.chars().take(max_chars).collect(), true);
    }
    let paragraphs: Vec<&str> = text.split("\n\n").collect();
    let lengths: Vec<usize> = paragraphs.iter().map(|p| p.chars().count()).collect();
    let relevant: Vec<bool> = paragraphs
        .iter()
        .map(|paragraph| {
            let lower = paragraph.to_lowercase();
            paragraph.starts_with('#') || words.iter().any(|w| lower.contains(w.as_str()))
        })
        .collect();
    let mut keep: Vec<Option<usize>> = vec![None; paragraphs.len()];
    let mut used = 0;
    for i in 0..paragraphs.len() {
        let len = lengths[i] + 2;
        if relevant[i] && used + len <= max_chars {
            keep[i] = Some(lengths[i]);
            used += len;
        }
    }
    for i in 0..paragraphs.len() {
        let len = lengths[i] + 2;
        if keep[i].is_none() && used + len <= max_chars {
            keep[i] = Some(lengths[i]);
            used += len;
        }
    }
    let room = max_chars.saturating_sub(used + 2);
    if room > 0 {
        let unkept = |i: &usize| keep[*i].is_none();
        let partial = (0..paragraphs.len())
            .filter(unkept)
            .find(|i| relevant[*i])
            .or_else(|| (0..paragraphs.len()).find(unkept));
        if let Some(i) = partial {
            keep[i] = Some(room);
        }
    }
    let mut out = String::new();
    let mut skipped = false;
    for (i, paragraph) in paragraphs.iter().enumerate() {
        if let Some(chars) = keep[i] {
            if skipped {
                out.push_str("[…]\n\n");
                skipped = false;
            }
            if chars < lengths[i] {
                out.extend(paragraph.chars().take(chars));
                skipped = true;
            } else {
                out.push_str(paragraph);
            }
            out.push_str("\n\n");
        } else {
            skipped = true;
        }
    }
    if skipped {
        out.push_str("[…]");
    }
    (out.trim_end().to_string(), true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_prompt_keeps_the_start_of_a_page_without_blank_lines() {
        let text = "a".repeat(2000);
        let (out, cut) = shorten(&text, 1000, Some("find aaa"));
        assert!(cut);
        assert!(out.starts_with(&"a".repeat(990)), "{out}");
        assert!(out.ends_with("[…]"), "{out}");
    }

    #[test]
    fn a_prompt_keeps_part_of_an_oversized_relevant_paragraph() {
        let text = format!(
            "intro\n\n{}version 1.2.3\n\nfiller {}",
            "x".repeat(10),
            "y".repeat(2000)
        );
        let (out, cut) = shorten(&text, 1000, Some("which version"));
        assert!(cut);
        assert!(out.contains("version 1.2.3"), "{out}");
        assert!(out.contains("intro"), "{out}");
        assert!(out.contains("filler yyy"), "{out}");
        assert!(out.chars().count() < 1100, "{out}");
    }
}
