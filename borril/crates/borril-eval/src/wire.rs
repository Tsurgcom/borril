use borril_kernel::{ProjectedBlock, ProjectedRequest, ProjectedRole};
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
                | ProjectedBlock::Document { data_or_url, .. } => {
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
