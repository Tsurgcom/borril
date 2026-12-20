use borril_kernel::{ProjectedBlock, ProjectedRequest, ProjectedRole};
use borril_providers::anthropic::build_anthropic_request_body_with_model;
use borril_providers::openai_compat::build_openai_compat_request_body_with_model;
use borril_providers::openai_responses::build_openai_responses_request_body_with_model;
use borril_providers::{
    CacheRetention, ModelCatalog, OpenAiCompatConfig, OpenAiResponsesConfig, SessionConfig,
};
use serde_json::Value;
use std::collections::HashSet;

pub fn validate_wire_request(request: &ProjectedRequest) -> Vec<String> {
    let mut errors = Vec::new();
    let mut pending_tool_calls: Option<HashSet<String>> = None;
    let mut prev_role: Option<ProjectedRole> = None;

    for (idx, msg) in request.layer3_messages.iter().enumerate() {
        if msg.blocks.is_empty() {
            errors.push(format!("msg[{idx}] (seq={}) has empty blocks", msg.seq));
            prev_role = Some(msg.role);
            continue;
        }

        for (b_idx, block) in msg.blocks.iter().enumerate() {
            match block {
                ProjectedBlock::Text { text } => {
                    if text.is_empty() && msg.blocks.len() == 1 {
                        errors.push(format!(
                            "msg[{idx}].blocks[{b_idx}] (seq={}) has empty sole Text block",
                            msg.seq
                        ));
                    }
                    if msg.role == ProjectedRole::Tool {
                        errors.push(format!(
                            "msg[{idx}].blocks[{b_idx}] Tool message cannot contain Text block"
                        ));
                    }
                }
                ProjectedBlock::Image { data_or_url, .. }
                | ProjectedBlock::Document { data_or_url, .. }
                | ProjectedBlock::Audio { data_or_url, .. } => {
                    if data_or_url.is_empty() {
                        errors.push(format!(
                            "msg[{idx}].blocks[{b_idx}] media block has empty data_or_url"
                        ));
                    }
                    if msg.role == ProjectedRole::Tool {
                        errors.push(format!(
                            "msg[{idx}].blocks[{b_idx}] Tool message cannot contain media block"
                        ));
                    }
                }
                ProjectedBlock::Thinking(_) => {
                    if msg.role != ProjectedRole::Assistant {
                        errors.push(format!(
                            "msg[{idx}].blocks[{b_idx}] Thinking block only allowed in Assistant messages, got {:?}",
                            msg.role
                        ));
                    }
                }
                ProjectedBlock::ToolUse {
                    call_id, tool_name, ..
                } => {
                    if call_id.is_empty() || tool_name.is_empty() {
                        errors.push(format!(
                            "msg[{idx}].blocks[{b_idx}] ToolUse has empty call_id or tool_name"
                        ));
                    }
                    if msg.role != ProjectedRole::Assistant {
                        errors.push(format!(
                            "msg[{idx}].blocks[{b_idx}] ToolUse only allowed in Assistant messages, got {:?}",
                            msg.role
                        ));
                    }
                }
                ProjectedBlock::ToolResult {
                    call_id, tool_name, ..
                } => {
                    if call_id.is_empty() || tool_name.is_empty() {
                        errors.push(format!(
                            "msg[{idx}].blocks[{b_idx}] ToolResult has empty call_id or tool_name"
                        ));
                    }
                    if msg.role != ProjectedRole::Tool {
                        errors.push(format!(
                            "msg[{idx}].blocks[{b_idx}] ToolResult only allowed in Tool messages, got {:?}",
                            msg.role
                        ));
                    }
                }
                ProjectedBlock::Fragment(frag) => {
                    if frag.text.is_empty() {
                        errors.push(format!(
                            "msg[{idx}].blocks[{b_idx}] Fragment({:?}) has empty text",
                            frag.kind
                        ));
                    }
                    if msg.role == ProjectedRole::Tool {
                        errors.push(format!(
                            "msg[{idx}].blocks[{b_idx}] Tool message cannot contain Fragment"
                        ));
                    }
                }
            }
        }

        if let Some(pending) = pending_tool_calls.as_mut() {
            if msg.role != ProjectedRole::Tool {
                errors.push(format!(
                    "msg[{idx}] (seq={}) has role {:?} interleaved between Assistant ToolUse and pending ToolResult(s) {:?}",
                    msg.seq, msg.role, pending
                ));
                pending_tool_calls = None;
            } else {
                for block in &msg.blocks {
                    if let ProjectedBlock::ToolResult { call_id, .. } = block
                        && !pending.remove(call_id)
                    {
                        errors.push(format!(
                            "msg[{idx}] (seq={}) unexpected or duplicate ToolResult for call_id '{call_id}'",
                            msg.seq
                        ));
                    }
                }
                if pending.is_empty() {
                    pending_tool_calls = None;
                }
                prev_role = Some(msg.role);
                continue;
            }
        }

        if msg.role == ProjectedRole::Tool {
            errors.push(format!(
                "msg[{idx}] (seq={}) is an orphaned Tool message without a preceding Assistant ToolUse",
                msg.seq
            ));
        }

        if prev_role == Some(ProjectedRole::Assistant) && msg.role == ProjectedRole::Assistant {
            errors.push(format!(
                "msg[{idx}] (seq={}) violates role alternation: consecutive Assistant messages",
                msg.seq
            ));
        }

        if msg.role == ProjectedRole::Assistant {
            let mut batch_ids = HashSet::new();
            for block in &msg.blocks {
                if let ProjectedBlock::ToolUse { call_id, .. } = block
                    && !batch_ids.insert(call_id.clone())
                {
                    errors.push(format!(
                        "msg[{idx}] (seq={}) duplicate ToolUse call_id '{call_id}' in same message",
                        msg.seq
                    ));
                }
            }
            if !batch_ids.is_empty() {
                pending_tool_calls = Some(batch_ids);
            }
        }

        prev_role = Some(msg.role);
    }

    if let Some(pending) = pending_tool_calls {
        errors.push(format!(
            "unpaired trailing ToolUse call(s) without ToolResult: {pending:?}"
        ));
    }

    errors
}

pub fn validate_prefix_stability(requests: &[ProjectedRequest]) -> Vec<String> {
    let mut errors = Vec::new();
    for (idx, pair) in requests.windows(2).enumerate() {
        let prev = &pair[0];
        let next = &pair[1];

        let compaction_boundary = prev.compaction_summary != next.compaction_summary
            || match (prev.layer3_messages.first(), next.layer3_messages.first()) {
                (Some(p_first), Some(n_first)) => n_first.seq > p_first.seq,
                _ => false,
            };
        if compaction_boundary {
            continue;
        }

        if next.layer3_messages.len() < prev.layer3_messages.len() {
            errors.push(format!(
                "request[{}] shrunk layer3_messages from {} to {} without compaction",
                idx + 1,
                prev.layer3_messages.len(),
                next.layer3_messages.len()
            ));
            continue;
        }

        for (m_idx, (p_msg, n_msg)) in prev
            .layer3_messages
            .iter()
            .zip(next.layer3_messages.iter())
            .enumerate()
        {
            if p_msg != n_msg {
                errors.push(format!(
                    "request[{}] mutated layer3_messages[{m_idx}] (prev seq={}, next seq={}) without compaction",
                    idx + 1,
                    p_msg.seq,
                    n_msg.seq
                ));
                break;
            }
        }
    }
    errors
}

/// Checks the first request after a head move against the requests sent before it.
///
/// An undo, redo or edit is the only boundary where a request may stop extending the one just
/// before it. The messages it keeps must be an unchanged leading part of the last request, every
/// other message must be newer, and the request must extend one of the `earlier` requests,
/// both as projected and as every adapter renders it, so the provider can serve it from the cache
/// written at that boundary. A head move back to before the first message keeps only the system
/// prompt and tools, so a request that shares no message with any earlier one must instead repeat
/// everything but the conversation of an earlier request.
pub fn validate_prefix_after_rewind(
    earlier: &[ProjectedRequest],
    next: &ProjectedRequest,
) -> Vec<String> {
    if earlier.is_empty() {
        return Vec::new();
    }
    let restarted = earlier.iter().all(|prev| {
        prev.layer3_messages
            .iter()
            .all(|p| next.layer3_messages.iter().all(|n| n.seq != p.seq))
    });
    let mut errors = Vec::new();
    if let Some(latest) = earlier.last() {
        let max_seq = latest
            .layer3_messages
            .iter()
            .map(|m| m.seq)
            .max()
            .unwrap_or(0);
        let kept = next
            .layer3_messages
            .iter()
            .take_while(|m| m.seq <= max_seq)
            .count();
        if next.layer3_messages[kept..]
            .iter()
            .any(|m| m.seq <= max_seq)
        {
            errors.push("request after a head move interleaves old and new messages".into());
        } else if latest.layer3_messages.get(..kept) != Some(&next.layer3_messages[..kept]) {
            errors.push(format!(
                "request after a head move changed the {kept} messages it kept from the last request"
            ));
        }
    }
    let projected_ok = earlier.iter().any(|prev| {
        same_outer_layers(prev, next)
            && (restarted || next.layer3_messages.starts_with(&prev.layer3_messages))
    });
    if !projected_ok {
        errors.push(format!(
            "request after a head move extends none of the {} earlier requests",
            earlier.len()
        ));
    }
    if restarted {
        return errors;
    }
    let rendered_next = render_for_prefix_check(next);
    let rendered_earlier: Vec<RenderedRequest> =
        earlier.iter().map(render_for_prefix_check).collect();
    for (idx, target) in WIRE_TARGETS.iter().enumerate() {
        let next_body = &rendered_next.bodies[idx];
        if !rendered_earlier
            .iter()
            .any(|prev| body_extends(&prev.bodies[idx], next_body, target.messages_key).is_ok())
        {
            errors.push(format!(
                "{}: request after a head move extends no earlier request",
                target.name
            ));
        }
    }
    errors
}

fn same_outer_layers(a: &ProjectedRequest, b: &ProjectedRequest) -> bool {
    let strip = |r: &ProjectedRequest| ProjectedRequest {
        layer3_messages: Vec::new(),
        stream_gen: 0,
        estimated_input_tokens: 0,
        ..r.clone()
    };
    strip(a) == strip(b)
}

struct WireTarget {
    name: &'static str,
    messages_key: &'static str,
    render: fn(&ProjectedRequest) -> Value,
}

fn render_anthropic(model: &str, req: &ProjectedRequest) -> Value {
    let info = ModelCatalog::builtin_shared().resolve_model(Some("anthropic"), model);
    build_anthropic_request_body_with_model(
        model,
        8_192,
        CacheRetention::Standard,
        req,
        &info,
        None,
        None,
        false,
    )
}

fn render_openai_responses(req: &ProjectedRequest) -> Value {
    let config = OpenAiResponsesConfig::new("test-key");
    let session = SessionConfig {
        model: "gpt-5.5".into(),
        prompt_cache_key: Some("instance".into()),
        cache_retention: CacheRetention::Standard,
    };
    let info = ModelCatalog::builtin_shared().resolve_model(Some("openai"), &session.model);
    build_openai_responses_request_body_with_model(
        &config, &session, req, &info, None, 0, None, None, None,
    )
}

fn render_openai_compat(req: &ProjectedRequest) -> Value {
    let catalog = ModelCatalog::builtin_shared();
    let Some(provider) = catalog.provider("deepseek") else {
        return Value::Null;
    };
    let config = OpenAiCompatConfig::from_provider_info(&provider, Some("test-key".into()));
    let session = SessionConfig {
        model: "deepseek-v4-pro".into(),
        prompt_cache_key: Some("instance".into()),
        cache_retention: CacheRetention::Standard,
    };
    let info = catalog.resolve_model(Some("deepseek"), &session.model);
    build_openai_compat_request_body_with_model(&config, &session, req, &info, None)
}

const WIRE_TARGETS: &[WireTarget] = &[
    WireTarget {
        name: "anthropic/claude-sonnet-4-5",
        messages_key: "messages",
        render: |req| render_anthropic("claude-sonnet-4-5", req),
    },
    WireTarget {
        name: "anthropic/claude-opus-5-5",
        messages_key: "messages",
        render: |req| render_anthropic("claude-opus-5-5", req),
    },
    WireTarget {
        name: "openai/gpt-5.5",
        messages_key: "input",
        render: render_openai_responses,
    },
    WireTarget {
        name: "deepseek/deepseek-v4-pro",
        messages_key: "messages",
        render: render_openai_compat,
    },
];

/// One projected request rendered into each adapter's request body, with cache markers removed.
#[derive(Clone, Debug)]
pub struct RenderedRequest {
    compaction_summary: Option<String>,
    bodies: Vec<Value>,
}

/// Renders a projected request through every provider adapter for [`validate_wire_prefix`].
pub fn render_for_prefix_check(request: &ProjectedRequest) -> RenderedRequest {
    RenderedRequest {
        compaction_summary: request.compaction_summary.clone(),
        bodies: WIRE_TARGETS
            .iter()
            .map(|target| {
                let mut body = (target.render)(request);
                strip_cache_markers(&mut body);
                body
            })
            .collect(),
    }
}

fn strip_cache_markers(value: &mut Value) {
    match value {
        Value::Object(map) => {
            map.remove("cache_control");
            for v in map.values_mut() {
                strip_cache_markers(v);
            }
        }
        Value::Array(items) => {
            for v in items {
                strip_cache_markers(v);
            }
        }
        _ => {}
    }
}

/// Checks that `next` can be served from the provider prompt cache written by earlier requests.
///
/// `history` holds the earlier requests of the same conversation, oldest first. Outside a
/// compaction, every adapter's body for `next` must repeat some earlier body byte for byte, with
/// only new messages appended (or new blocks appended to its last message). Across a compaction,
/// the tool definitions must stay identical.
pub fn validate_wire_prefix(history: &[RenderedRequest], next: &RenderedRequest) -> Vec<String> {
    let Some(latest) = history.last() else {
        return Vec::new();
    };
    let mut errors = Vec::new();
    let compaction_boundary = next.compaction_summary != latest.compaction_summary;
    for (idx, target) in WIRE_TARGETS.iter().enumerate() {
        let next_body = &next.bodies[idx];
        if compaction_boundary {
            if latest.bodies[idx].get("tools") != next_body.get("tools") {
                errors.push(format!(
                    "{}: tool definitions changed across compaction",
                    target.name
                ));
            }
            continue;
        }
        let extends_earlier = history
            .iter()
            .rev()
            .any(|prev| body_extends(&prev.bodies[idx], next_body, target.messages_key).is_ok());
        if !extends_earlier
            && let Err(divergence) =
                body_extends(&latest.bodies[idx], next_body, target.messages_key)
        {
            errors.push(format!(
                "{}: request does not extend the previous one: {divergence}",
                target.name
            ));
        }
    }
    errors
}

fn body_extends(prev: &Value, next: &Value, messages_key: &str) -> Result<(), String> {
    let (Some(prev_map), Some(next_map)) = (prev.as_object(), next.as_object()) else {
        return if prev == next {
            Ok(())
        } else {
            Err("bodies are not objects".into())
        };
    };
    let mut keys: Vec<&String> = prev_map.keys().chain(next_map.keys()).collect();
    keys.sort();
    keys.dedup();
    for key in keys {
        if key == messages_key {
            continue;
        }
        let (a, b) = (prev_map.get(key), next_map.get(key));
        if a != b {
            return Err(format!(
                "field `{key}` changed: {}",
                first_difference(
                    &a.map(Value::to_string).unwrap_or_default(),
                    &b.map(Value::to_string).unwrap_or_default()
                )
            ));
        }
    }
    let empty = Vec::new();
    let prev_msgs = prev_map
        .get(messages_key)
        .and_then(Value::as_array)
        .unwrap_or(&empty);
    let next_msgs = next_map
        .get(messages_key)
        .and_then(Value::as_array)
        .unwrap_or(&empty);
    if next_msgs.len() < prev_msgs.len() {
        return Err(format!(
            "{messages_key} shrank from {} to {}",
            prev_msgs.len(),
            next_msgs.len()
        ));
    }
    for (i, (a, b)) in prev_msgs.iter().zip(next_msgs.iter()).enumerate() {
        if a == b {
            continue;
        }
        if i + 1 == prev_msgs.len() && message_extends(a, b) {
            continue;
        }
        return Err(format!(
            "{messages_key}[{i}] changed: {}",
            first_difference(&a.to_string(), &b.to_string())
        ));
    }
    Ok(())
}

fn message_extends(prev: &Value, next: &Value) -> bool {
    let (Some(a), Some(b)) = (prev.as_object(), next.as_object()) else {
        return false;
    };
    if a.len() != b.len() || a.iter().any(|(k, v)| k != "content" && b.get(k) != Some(v)) {
        return false;
    }
    match (
        a.get("content").and_then(Value::as_array),
        b.get("content").and_then(Value::as_array),
    ) {
        (Some(pa), Some(pb)) => pb.len() >= pa.len() && pa.iter().zip(pb).all(|(x, y)| x == y),
        _ => false,
    }
}

fn first_difference(a: &str, b: &str) -> String {
    let at = a
        .char_indices()
        .zip(b.chars())
        .find(|((_, ca), cb)| ca != cb)
        .map(|((i, _), _)| i)
        .unwrap_or_else(|| a.len().min(b.len()));
    let start = a[..at]
        .char_indices()
        .rev()
        .nth(40)
        .map(|(i, _)| i)
        .unwrap_or(0);
    let snippet = |s: &str| -> String { s.get(start..).unwrap_or("").chars().take(100).collect() };
    format!("was `{}`, now `{}`", snippet(a), snippet(b))
}
