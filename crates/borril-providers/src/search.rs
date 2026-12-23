//! One-off web searches run by a provider's own search tool.

use crate::http_common::{
    AnthropicUsageFields, OpenAiUsageFields, json_u32, send_post_json_checked,
};
use borril_kernel::TokenUsage;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::time::Duration;

/// A web search for the provider's own search tool to run, outside any conversation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NativeSearchRequest {
    /// The model that runs the search and writes the answer.
    pub model: String,
    /// What to search for.
    pub query: String,
    /// Only use results from these domains, when not empty.
    pub allowed_domains: Vec<String>,
    /// Never use results from these domains.
    pub blocked_domains: Vec<String>,
    /// The most tokens the answer may use.
    pub max_output_tokens: u32,
}

/// A page a search answer draws on.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchSource {
    /// The page's URL.
    pub url: String,
    /// The page's title, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// The text the answer cites from it, when the provider says.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cited_text: Option<String>,
}

/// What a provider's search returned.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct NativeSearchResponse {
    /// The model's answer, written from the results.
    pub answer: String,
    /// The pages the answer cites or the search found, without duplicates.
    pub sources: Vec<SearchSource>,
    /// Tokens the request used.
    pub usage: TokenUsage,
    /// How many searches the provider ran, each billed on top of the tokens.
    pub searches: u32,
}

pub(crate) async fn post_json(
    client: &reqwest::Client,
    url: &str,
    headers: &reqwest::header::HeaderMap,
    body: &Value,
    cancel: &tokio_util::sync::CancellationToken,
    timeout: Duration,
) -> Result<Value, crate::ProviderError> {
    let search = async {
        let resp = send_post_json_checked(client, url, headers, body, cancel, None).await?;
        tokio::select! {
            biased;
            () = cancel.cancelled() => Err(crate::ProviderError::TransientNetwork {
                detail: "cancelled reading the search response".into(),
            }),
            body = resp.json::<Value>() => body.map_err(|e| {
                crate::ProviderError::TransientNetwork {
                    detail: format!("reading the search response: {e}"),
                }
            }),
        }
    };
    tokio::time::timeout(timeout, search)
        .await
        .unwrap_or_else(|_| {
            Err(crate::ProviderError::TransientNetwork {
                detail: format!("no search response after {}ms", timeout.as_millis()),
            })
        })
}

pub(crate) fn search_prompt(query: &str) -> String {
    format!(
        "Search the web for: {query}\n\nAnswer from the search results in a few short \
         paragraphs. Report what the sources say, cite them, and do not add advice."
    )
}

pub(crate) fn anthropic_body(request: &NativeSearchRequest) -> Value {
    let mut tool = json!({"type": "web_search_20250305", "name": "web_search", "max_uses": 3});
    if !request.allowed_domains.is_empty() {
        tool["allowed_domains"] = json!(request.allowed_domains);
    } else if !request.blocked_domains.is_empty() {
        tool["blocked_domains"] = json!(request.blocked_domains);
    }
    json!({
        "model": request.model,
        "max_tokens": request.max_output_tokens,
        "messages": [{"role": "user", "content": search_prompt(&request.query)}],
        "tools": [tool],
    })
}

pub(crate) fn openai_body(request: &NativeSearchRequest) -> Value {
    let mut tool = json!({"type": "web_search"});
    if !request.allowed_domains.is_empty() || !request.blocked_domains.is_empty() {
        let mut filters = json!({});
        if !request.allowed_domains.is_empty() {
            filters["allowed_domains"] = json!(request.allowed_domains);
        }
        if !request.blocked_domains.is_empty() {
            filters["blocked_domains"] = json!(request.blocked_domains);
        }
        tool["filters"] = filters;
    }
    json!({
        "model": request.model,
        "input": search_prompt(&request.query),
        "tools": [tool],
        "include": ["web_search_call.action.sources"],
        "max_output_tokens": request.max_output_tokens,
        "store": false,
    })
}

fn push_source(
    sources: &mut Vec<SearchSource>,
    url: &str,
    title: Option<&str>,
    cited: Option<&str>,
) {
    if url.is_empty() {
        return;
    }
    if let Some(existing) = sources.iter_mut().find(|s| s.url == url) {
        if existing.title.is_none() {
            existing.title = title.map(String::from);
        }
        if existing.cited_text.is_none() {
            existing.cited_text = cited.map(String::from);
        }
        return;
    }
    sources.push(SearchSource {
        url: url.into(),
        title: title.map(String::from),
        cited_text: cited.map(String::from),
    });
}

pub(crate) fn parse_anthropic(body: &Value) -> NativeSearchResponse {
    let mut out = NativeSearchResponse::default();
    let mut errors = Vec::new();
    for block in body["content"].as_array().into_iter().flatten() {
        match block["type"].as_str() {
            Some("text") => {
                out.answer.push_str(block["text"].as_str().unwrap_or(""));
                for citation in block["citations"].as_array().into_iter().flatten() {
                    push_source(
                        &mut out.sources,
                        citation["url"].as_str().unwrap_or(""),
                        citation["title"].as_str(),
                        citation["cited_text"].as_str(),
                    );
                }
            }
            Some("web_search_tool_result") => match &block["content"] {
                Value::Array(results) => {
                    for result in results {
                        push_source(
                            &mut out.sources,
                            result["url"].as_str().unwrap_or(""),
                            result["title"].as_str(),
                            None,
                        );
                    }
                }
                error => {
                    if let Some(code) = error["error_code"].as_str() {
                        errors.push(code.to_string());
                    }
                }
            },
            _ => {}
        }
    }
    if out.answer.trim().is_empty() && !errors.is_empty() {
        out.answer = format!("The search failed: {}", errors.join(", "));
    }
    out.usage = AnthropicUsageFields::from_json(&body["usage"]).total_input_usage();
    out.searches = json_u32(body, "/usage/server_tool_use/web_search_requests");
    out
}

pub(crate) fn parse_openai(body: &Value) -> NativeSearchResponse {
    let mut out = NativeSearchResponse::default();
    let mut found = Vec::new();
    for item in body["output"].as_array().into_iter().flatten() {
        match item["type"].as_str() {
            Some("web_search_call") => {
                out.searches += 1;
                for source in item
                    .pointer("/action/sources")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                {
                    if let Some(url) = source["url"].as_str() {
                        found.push((url.to_string(), source["title"].as_str().map(String::from)));
                    }
                }
            }
            Some("message") => {
                for part in item["content"].as_array().into_iter().flatten() {
                    if part["type"] != "output_text" {
                        continue;
                    }
                    out.answer.push_str(part["text"].as_str().unwrap_or(""));
                    for note in part["annotations"].as_array().into_iter().flatten() {
                        if note["type"] == "url_citation" {
                            push_source(
                                &mut out.sources,
                                note["url"].as_str().unwrap_or(""),
                                note["title"].as_str(),
                                None,
                            );
                        }
                    }
                }
            }
            _ => {}
        }
    }
    for (url, title) in found {
        push_source(&mut out.sources, &url, title.as_deref(), None);
    }
    out.usage = OpenAiUsageFields::from_responses_usage(&body["usage"]).total_input_usage();
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request() -> NativeSearchRequest {
        NativeSearchRequest {
            model: "m".into(),
            query: "rust 2027 edition".into(),
            allowed_domains: vec!["rust-lang.org".into()],
            blocked_domains: vec![],
            max_output_tokens: 800,
        }
    }

    #[test]
    fn anthropic_search_round_trip() {
        let body = anthropic_body(&request());
        assert_eq!(body["tools"][0]["type"], "web_search_20250305");
        assert_eq!(body["tools"][0]["allowed_domains"][0], "rust-lang.org");
        let parsed = parse_anthropic(&json!({
            "content": [
                {"type": "server_tool_use", "id": "s1", "name": "web_search", "input": {"query": "q"}},
                {"type": "web_search_tool_result", "tool_use_id": "s1", "content": [
                    {"type": "web_search_result", "url": "https://blog.rust-lang.org/a", "title": "A", "encrypted_content": "x"},
                    {"type": "web_search_result", "url": "https://rust-lang.org/b", "title": "B", "encrypted_content": "y"}
                ]},
                {"type": "text", "text": "The edition ships in 2027.", "citations": [
                    {"type": "web_search_result_location", "url": "https://blog.rust-lang.org/a", "title": "A", "cited_text": "ships in 2027"}
                ]}
            ],
            "usage": {"input_tokens": 100, "output_tokens": 20, "server_tool_use": {"web_search_requests": 1}}
        }));
        assert_eq!(parsed.answer, "The edition ships in 2027.");
        assert_eq!(parsed.sources.len(), 2);
        assert_eq!(
            parsed.sources[0].cited_text.as_deref(),
            Some("ships in 2027")
        );
        assert_eq!(parsed.searches, 1);
        assert_eq!(parsed.usage.input_tokens, 100);
        let failed = parse_anthropic(&json!({"content": [
            {"type": "web_search_tool_result", "tool_use_id": "s1", "content": {"type": "web_search_tool_result_error", "error_code": "too_many_requests"}}
        ]}));
        assert!(failed.answer.contains("too_many_requests"));
    }

    #[test]
    fn search_usage_uses_total_input_with_cache_and_reasoning_tokens() {
        let anthropic = parse_anthropic(&json!({
            "content": [{"type": "text", "text": "ok"}],
            "usage": {
                "input_tokens": 100,
                "cache_read_input_tokens": 10,
                "cache_creation_input_tokens": 5,
                "output_tokens": 20,
                "output_tokens_details": {"thinking_tokens": 7}
            }
        }));
        assert_eq!(anthropic.usage.input_tokens, 115);
        assert_eq!(anthropic.usage.cached_read_tokens, 10);
        assert_eq!(anthropic.usage.cache_write_tokens, 5);
        assert_eq!(anthropic.usage.reasoning_tokens, 7);

        let openai = parse_openai(&json!({
            "output": [],
            "usage": {
                "input_tokens": 50,
                "output_tokens": 10,
                "input_tokens_details": {"cached_tokens": 5},
                "output_tokens_details": {"reasoning_tokens": 3}
            }
        }));
        assert_eq!(openai.usage.input_tokens, 50);
        assert_eq!(openai.usage.cached_read_tokens, 5);
        assert_eq!(openai.usage.reasoning_tokens, 3);
    }

    #[test]
    fn openai_search_round_trip() {
        let body = openai_body(&request());
        assert_eq!(body["tools"][0]["type"], "web_search");
        assert_eq!(
            body["tools"][0]["filters"]["allowed_domains"][0],
            "rust-lang.org"
        );
        let parsed = parse_openai(&json!({
            "output": [
                {"type": "web_search_call", "id": "ws", "status": "completed", "action": {"type": "search", "query": "q",
                    "sources": [{"type": "url", "url": "https://rust-lang.org/b"}]}},
                {"type": "message", "role": "assistant", "content": [
                    {"type": "output_text", "text": "It ships in 2027.", "annotations": [
                        {"type": "url_citation", "start_index": 0, "end_index": 5, "url": "https://blog.rust-lang.org/a", "title": "A"}
                    ]}
                ]}
            ],
            "usage": {"input_tokens": 50, "output_tokens": 10, "input_tokens_details": {"cached_tokens": 5}}
        }));
        assert_eq!(parsed.answer, "It ships in 2027.");
        assert_eq!(parsed.sources[0].url, "https://blog.rust-lang.org/a");
        assert_eq!(parsed.sources[1].url, "https://rust-lang.org/b");
        assert_eq!(parsed.searches, 1);
        assert_eq!(parsed.usage.input_tokens, 50);
        assert_eq!(parsed.usage.cached_read_tokens, 5);
    }
}
