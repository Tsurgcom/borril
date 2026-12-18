use super::{
    SCHEDULE_COLUMNS, SUBAGENT_COLUMNS, map_sql_err, parse_schedule_row, parse_subagent_row,
    schedule_from_row, subagent_from_row,
};
use crate::store::{
    ArtifactRecord, DurableEventRecord, ExportedInstanceState, ExportedMessage, ExportedSubagent,
    InstanceDeletion, InstanceExport, Schedule, StoreError, StoredInstanceId, SubagentRecord,
    TraceRecord, VaultEntry,
};
use borril_kernel::{CoreProfile, FrameEntry, HostEvent, InstanceId};
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde_json::Value;
use std::collections::BTreeSet;

const TRACE_COLUMNS: &str = "id, instance_id, turn_id, root_turn_id, step_index, event_type,
     provider, model, tokens_in, tokens_cached, tokens_cache_write, tokens_out,
     tokens_reasoning, cost_microdollars, latency_ms, payload_json, created_at_ms";

const INSTANCE_IDS_WITH_KEY: &str = "SELECT id FROM (
         SELECT instance_id AS id FROM instances
         UNION SELECT instance_id FROM mailbox
         UNION SELECT instance_id FROM schedules
         UNION SELECT instance_id FROM artifacts
         UNION SELECT instance_id FROM durable_events
         UNION SELECT instance_id FROM traces
         UNION SELECT parent_id FROM subagents
         UNION SELECT root_id FROM subagents
         UNION SELECT substr(namespace, 7) FROM vault_entries WHERE namespace LIKE 'vault:%'
     )
     WHERE instr(id, ':') > 1 AND substr(id, instr(id, ':') + 1) = ?1
     ORDER BY id";

const TEMPLATES_WITH_COLON_FOR_KEY: &str = "SELECT template_id FROM instances
     WHERE instr(template_id, ':') > 0 AND instance_id = template_id || ':' || ?1
     ORDER BY template_id";

const INSTANCES_OF_TEMPLATE: &str =
    "SELECT DISTINCT u.id AS id, i.template_id AS template_id FROM (
         SELECT instance_id AS id FROM instances
         UNION SELECT instance_id FROM mailbox
         UNION SELECT instance_id FROM schedules
         UNION SELECT instance_id FROM artifacts
         UNION SELECT instance_id FROM durable_events
         UNION SELECT instance_id FROM traces
         UNION SELECT instance_id FROM frame_entries
         UNION SELECT instance_id FROM pending_steers
         UNION SELECT parent_id FROM subagents
         UNION SELECT root_id FROM subagents
         UNION SELECT substr(namespace, 7) FROM vault_entries WHERE namespace LIKE 'vault:%'
     ) u
     LEFT JOIN instances i ON i.instance_id = u.id
     WHERE length(u.id) > length(?1) + 1
       AND substr(u.id, 1, length(?1) + 1) = ?1 || ':'
       AND u.id NOT IN (SELECT s.instance_id FROM subagents s
                        JOIN instances r ON r.instance_id = s.root_id
                        WHERE r.template_id = ?1)
     ORDER BY u.id";

const KNOWN_TEMPLATES: &str = "SELECT template_id FROM instances
     UNION SELECT template_id FROM subagents";

fn vault_namespace(instance_id: &str) -> String {
    format!("vault:{instance_id}")
}

fn strings(conn: &Connection, sql: &str, arg: &str) -> Result<Vec<String>, StoreError> {
    let mut stmt = conn.prepare_cached(sql).map_err(map_sql_err)?;
    stmt.query_map(params![arg], |r| r.get::<_, String>(0))
        .map_err(map_sql_err)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(map_sql_err)
}

pub(super) fn subagent_tree(
    conn: &Connection,
    instance_id: &str,
) -> Result<Vec<String>, StoreError> {
    let mut seen = BTreeSet::from([instance_id.to_string()]);
    let mut tree = Vec::new();
    let mut frontier = vec![instance_id.to_string()];
    while let Some(parent) = frontier.pop() {
        for child in strings(
            conn,
            "SELECT instance_id FROM subagents WHERE parent_id = ?1 OR root_id = ?1
             ORDER BY created_at_ms ASC, subagent_id ASC",
            &parent,
        )? {
            if seen.insert(child.clone()) {
                tree.push(child.clone());
                frontier.push(child);
            }
        }
    }
    Ok(tree)
}

pub(super) fn parse_ids(ids: Vec<String>) -> Vec<InstanceId> {
    ids.into_iter()
        .filter_map(|id| {
            id.split_once(':')
                .map(|(template_id, key)| InstanceId::new(template_id, key))
        })
        .collect()
}

pub(super) fn remove_unrecorded_subagent_rows(conn: &Connection) -> Result<(), StoreError> {
    conn.execute_batch(
        "CREATE TEMP TABLE unrecorded_subagents AS
         SELECT DISTINCT instance_id AS id
         FROM (SELECT instance_id FROM artifacts UNION SELECT instance_id FROM traces)
         WHERE substr(instance_id, instr(instance_id, ':') + 1) LIKE 'sub\\_%' ESCAPE '\\'
           AND instance_id NOT IN (SELECT instance_id FROM instances)
           AND instance_id NOT IN (SELECT instance_id FROM subagents);
         DELETE FROM artifacts WHERE instance_id IN (SELECT id FROM unrecorded_subagents);
         DELETE FROM traces WHERE instance_id IN (SELECT id FROM unrecorded_subagents);
         DROP TABLE unrecorded_subagents;",
    )
    .map_err(map_sql_err)
}

pub(super) fn instance_alive(conn: &Connection, instance_id: &str) -> Result<bool, StoreError> {
    conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM instances
                        WHERE instance_id = ?1 AND lifecycle != 'deleting')",
        params![instance_id],
        |r| r.get::<_, bool>(0),
    )
    .map_err(map_sql_err)
}

pub(super) fn turn_alive(
    conn: &Connection,
    instance_id: &str,
    turn_id: &str,
) -> Result<bool, StoreError> {
    conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM instances
                        WHERE instance_id = ?1 AND lifecycle != 'deleting')
            AND (EXISTS (SELECT 1 FROM mailbox WHERE instance_id = ?1 AND turn_id = ?2)
                 OR EXISTS (SELECT 1 FROM frame_entries WHERE instance_id = ?1 AND turn_id = ?2))",
        params![instance_id, turn_id],
        |r| r.get::<_, bool>(0),
    )
    .map_err(map_sql_err)
}

pub(super) fn begin_deletion(
    tx: &Transaction<'_>,
    instance: &InstanceId,
    owner_boot_id: &str,
    lease_ms: u64,
    now_ms: u64,
    take_over: bool,
) -> Result<Vec<InstanceId>, StoreError> {
    let root = instance.canonical();
    let lease_expires_at_ms = now_ms.saturating_add(lease_ms) as i64;
    let tree = subagent_tree(tx, &root)?;
    let doomed: Vec<&String> = std::iter::once(&root).chain(&tree).collect();
    if !take_over {
        for id in &doomed {
            reject_foreign_lease(tx, id, owner_boot_id, now_ms)?;
        }
    }
    for id in &doomed {
        tx.execute(
            "UPDATE instances
             SET lifecycle = 'deleting', fence = fence + 1, owner_boot_id = ?2,
                 lease_expires_at_ms = ?4, idle_compaction_due_at_ms = NULL,
                 updated_at_ms = ?3
             WHERE instance_id = ?1",
            params![id, owner_boot_id, now_ms as i64, lease_expires_at_ms],
        )
        .map_err(map_sql_err)?;
    }
    tx.execute(
        "INSERT INTO instances
         (instance_id, template_id, lifecycle, owner_boot_id, lease_expires_at_ms,
          last_active_at_ms, updated_at_ms)
         SELECT ?1, ?2, 'deleting', ?3, ?6, ?4, ?4
         WHERE NOT EXISTS (SELECT 1 FROM instances WHERE instance_id = ?1)
           AND (EXISTS (SELECT 1 FROM mailbox WHERE instance_id = ?1)
                OR EXISTS (SELECT 1 FROM schedules WHERE instance_id = ?1)
                OR EXISTS (SELECT 1 FROM artifacts WHERE instance_id = ?1)
                OR EXISTS (SELECT 1 FROM durable_events WHERE instance_id = ?1)
                OR EXISTS (SELECT 1 FROM traces WHERE instance_id = ?1)
                OR EXISTS (SELECT 1 FROM frame_entries WHERE instance_id = ?1)
                OR EXISTS (SELECT 1 FROM vault_entries WHERE namespace = ?5))",
        params![
            root,
            instance.template_id,
            owner_boot_id,
            now_ms as i64,
            vault_namespace(&root),
            lease_expires_at_ms
        ],
    )
    .map_err(map_sql_err)?;
    Ok(parse_ids(tree))
}

pub(super) fn pending_deletions(
    conn: &mut Connection,
    owner_boot_id: &str,
    now_ms: u64,
    take_over: bool,
) -> Result<Vec<InstanceId>, StoreError> {
    let mut stmt = conn
        .prepare(
            "SELECT instance_id FROM instances
             WHERE lifecycle = 'deleting'
               AND (lease_expires_at_ms IS NULL OR lease_expires_at_ms < ?1
                    OR (?3 AND (owner_boot_id IS NULL OR owner_boot_id != ?2)))
               AND instance_id NOT IN (
                   SELECT s.instance_id FROM subagents s
                   JOIN instances p ON p.instance_id = s.parent_id
                   WHERE p.lifecycle = 'deleting')
             ORDER BY instance_id",
        )
        .map_err(map_sql_err)?;
    let ids = stmt
        .query_map(params![now_ms as i64, owner_boot_id, take_over], |r| {
            r.get::<_, String>(0)
        })
        .map_err(map_sql_err)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(map_sql_err)?;
    Ok(parse_ids(ids))
}

pub(super) fn instances_with_key(
    conn: &Connection,
    key: &str,
) -> Result<Vec<InstanceId>, StoreError> {
    let mut ids = parse_ids(strings(conn, INSTANCE_IDS_WITH_KEY, key)?);
    for template_id in strings(conn, TEMPLATES_WITH_COLON_FOR_KEY, key)? {
        let id = InstanceId::new(template_id, key);
        if !ids.contains(&id) {
            ids.push(id);
        }
    }
    Ok(ids)
}

pub(super) fn instances_with_template(
    conn: &Connection,
    template_id: &str,
) -> Result<Vec<StoredInstanceId>, StoreError> {
    let mut stmt = conn
        .prepare_cached(INSTANCES_OF_TEMPLATE)
        .map_err(map_sql_err)?;
    stmt.query_map(params![template_id], |r| {
        Ok(StoredInstanceId {
            instance_id: r.get(0)?,
            template_id: r.get(1)?,
        })
    })
    .map_err(map_sql_err)?
    .collect::<Result<Vec<_>, _>>()
    .map_err(map_sql_err)
}

pub(super) fn known_templates(conn: &Connection) -> Result<Vec<String>, StoreError> {
    let mut stmt = conn.prepare_cached(KNOWN_TEMPLATES).map_err(map_sql_err)?;
    stmt.query_map([], |r| r.get::<_, String>(0))
        .map_err(map_sql_err)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(map_sql_err)
}

pub(super) fn instance_exists(conn: &Connection, instance_id: &str) -> Result<bool, StoreError> {
    conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM instances WHERE instance_id = ?1)
             OR EXISTS (SELECT 1 FROM mailbox WHERE instance_id = ?1 AND status = 'queued')",
        params![instance_id],
        |r| r.get::<_, bool>(0),
    )
    .map_err(map_sql_err)
}

fn reject_foreign_lease(
    tx: &Transaction<'_>,
    instance_id: &str,
    owner_boot_id: &str,
    now_ms: u64,
) -> Result<(), StoreError> {
    let lease: Option<(String, Option<String>, Option<i64>)> = tx
        .query_row(
            "SELECT lifecycle, owner_boot_id, lease_expires_at_ms
             FROM instances WHERE instance_id = ?1",
            params![instance_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()
        .map_err(map_sql_err)?;
    if let Some((lifecycle, owner, expires_at_ms)) = &lease
        && (lifecycle == "active" || lifecycle == "deleting")
        && owner.as_deref() != Some(owner_boot_id)
        && expires_at_ms.is_some_and(|at| at >= now_ms as i64)
    {
        return Err(StoreError::AlreadyLeased {
            instance_id: instance_id.to_string(),
        });
    }
    Ok(())
}

pub(super) fn delete_instance(
    tx: &Transaction<'_>,
    instance_id: &str,
    owner_boot_id: &str,
    now_ms: u64,
) -> Result<InstanceDeletion, StoreError> {
    let subagents = subagent_tree(tx, instance_id)?;
    let mut doomed = vec![instance_id.to_string()];
    doomed.extend(subagents.iter().cloned());
    for id in &doomed {
        reject_foreign_lease(tx, id, owner_boot_id, now_ms)?;
    }
    let mut deletion = InstanceDeletion {
        instance_id: instance_id.to_string(),
        ..InstanceDeletion::default()
    };
    let delete = |sql: &str, arg: &str| -> Result<u64, StoreError> {
        Ok(tx.execute(sql, params![arg]).map_err(map_sql_err)? as u64)
    };
    let mut rows = 0;
    for id in &doomed {
        deletion.history_entries += delete("DELETE FROM frame_entries WHERE instance_id = ?1", id)?;
        deletion.messages += delete("DELETE FROM mailbox WHERE instance_id = ?1", id)?;
        deletion.messages += delete("DELETE FROM pending_steers WHERE instance_id = ?1", id)?;
        deletion.events += delete("DELETE FROM durable_events WHERE instance_id = ?1", id)?;
        deletion.artifacts += delete("DELETE FROM artifacts WHERE instance_id = ?1", id)?;
        deletion.traces += delete("DELETE FROM traces WHERE instance_id = ?1", id)?;
        deletion.schedules += delete("DELETE FROM schedules WHERE instance_id = ?1", id)?;
        deletion.vault_entries += delete(
            "DELETE FROM vault_entries WHERE namespace = ?1",
            &vault_namespace(id),
        )?;
        rows += delete("DELETE FROM subagents WHERE instance_id = ?1", id)?;
        rows += delete("DELETE FROM instances WHERE instance_id = ?1", id)?;
    }
    deletion.existed = rows > 0
        || deletion.history_entries
            + deletion.messages
            + deletion.events
            + deletion.artifacts
            + deletion.traces
            + deletion.schedules
            + deletion.vault_entries
            > 0;
    deletion.subagents = subagents;
    Ok(deletion)
}

fn instance_state(
    conn: &Connection,
    instance_id: &str,
) -> Result<Option<ExportedInstanceState>, StoreError> {
    type Row = (
        String,
        String,
        Option<String>,
        String,
        Option<String>,
        Option<String>,
        i64,
        Option<i64>,
        i64,
    );
    let row: Option<Row> = conn
        .query_row(
            "SELECT lifecycle, core_profile_json, compaction_summary, host_truth_baseline,
                    suspended_state_json, timezone, last_active_at_ms, last_message_at_ms,
                    updated_at_ms
             FROM instances WHERE instance_id = ?1",
            params![instance_id],
            |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                    r.get(6)?,
                    r.get(7)?,
                    r.get(8)?,
                ))
            },
        )
        .optional()
        .map_err(map_sql_err)?;
    let Some((
        lifecycle,
        core_profile,
        compaction_summary,
        host_truth,
        suspended,
        timezone,
        last_active_at_ms,
        last_message_at_ms,
        updated_at_ms,
    )) = row
    else {
        return Ok(None);
    };
    Ok(Some(ExportedInstanceState {
        lifecycle,
        core_profile: serde_json::from_str::<CoreProfile>(&core_profile)?,
        compaction_summary,
        host_truth: serde_json::from_str(&host_truth)?,
        suspended: suspended.as_deref().map(serde_json::from_str).transpose()?,
        timezone,
        last_active_at_ms: last_active_at_ms.max(0) as u64,
        last_message_at_ms: last_message_at_ms.map(|v| v.max(0) as u64),
        updated_at_ms: updated_at_ms.max(0) as u64,
    }))
}

fn trace_from_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<(TraceRecord, String)> {
    Ok((
        TraceRecord {
            id: r.get(0)?,
            instance_id: r.get(1)?,
            turn_id: r.get(2)?,
            root_turn_id: r.get(3)?,
            step_index: r.get::<_, i64>(4)? as u32,
            event_type: r.get(5)?,
            provider: r.get(6)?,
            model: r.get(7)?,
            tokens_in: r.get::<_, i64>(8)? as u32,
            tokens_cached: r.get::<_, i64>(9)? as u32,
            tokens_cache_write: r.get::<_, i64>(10)? as u32,
            tokens_out: r.get::<_, i64>(11)? as u32,
            tokens_reasoning: r.get::<_, i64>(12)? as u32,
            cost_microdollars: r.get(13)?,
            latency_ms: r.get::<_, i64>(14)? as u64,
            payload: Value::Null,
            created_at_ms: r.get::<_, i64>(16)? as u64,
        },
        r.get(15)?,
    ))
}

fn history(conn: &Connection, instance_id: &str) -> Result<Vec<FrameEntry>, StoreError> {
    let mut stmt = conn
        .prepare_cached(
            "SELECT seq, turn_id, kind_json, metadata_json FROM frame_entries
             WHERE instance_id = ?1 ORDER BY seq ASC",
        )
        .map_err(map_sql_err)?;
    let rows = stmt
        .query_map(params![instance_id], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
            ))
        })
        .map_err(map_sql_err)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(map_sql_err)?;
    rows.into_iter()
        .map(|(seq, turn_id, kind, metadata)| {
            Ok(FrameEntry {
                seq: seq.max(0) as u64,
                turn_id,
                kind: serde_json::from_str(&kind)?,
                metadata: serde_json::from_str(&metadata)?,
            })
        })
        .collect()
}

fn messages(conn: &Connection, instance_id: &str) -> Result<Vec<ExportedMessage>, StoreError> {
    let mut stmt = conn
        .prepare_cached(
            "SELECT status, attempts, envelope_json, created_at_ms FROM mailbox
             WHERE instance_id = ?1 ORDER BY id ASC",
        )
        .map_err(map_sql_err)?;
    let rows = stmt
        .query_map(params![instance_id], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, i64>(3)?,
            ))
        })
        .map_err(map_sql_err)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(map_sql_err)?;
    rows.into_iter()
        .map(|(status, attempts, envelope, created_at_ms)| {
            Ok(ExportedMessage {
                status,
                attempts: attempts.max(0) as u32,
                envelope: serde_json::from_str(&envelope)?,
                created_at_ms: created_at_ms.max(0) as u64,
            })
        })
        .collect()
}

fn events(conn: &Connection, instance_id: &str) -> Result<Vec<DurableEventRecord>, StoreError> {
    let mut stmt = conn
        .prepare_cached(
            "SELECT event_seq, turn_id, event_json, created_at_ms FROM durable_events
             WHERE instance_id = ?1 ORDER BY event_seq ASC",
        )
        .map_err(map_sql_err)?;
    let rows = stmt
        .query_map(params![instance_id], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, i64>(3)?,
            ))
        })
        .map_err(map_sql_err)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(map_sql_err)?;
    rows.into_iter()
        .map(|(event_seq, turn_id, event, created_at_ms)| {
            Ok(DurableEventRecord {
                instance_id: instance_id.to_string(),
                event_seq: event_seq.max(0) as u64,
                turn_id,
                event: serde_json::from_str::<HostEvent>(&event)?,
                created_at_ms: created_at_ms.max(0) as u64,
            })
        })
        .collect()
}

fn vault(conn: &Connection, instance_id: &str) -> Result<Vec<VaultEntry>, StoreError> {
    let mut stmt = conn
        .prepare_cached(
            "SELECT id, namespace, category, content, source_turn_id, confidence,
                    citation_count, last_cited_at_ms, created_at_ms
             FROM vault_entries WHERE namespace = ?1 ORDER BY created_at_ms ASC, id ASC",
        )
        .map_err(map_sql_err)?;
    stmt.query_map(params![vault_namespace(instance_id)], |r| {
        Ok(VaultEntry {
            id: r.get(0)?,
            namespace: r.get(1)?,
            category: r.get(2)?,
            content: r.get(3)?,
            source_turn_id: r.get(4)?,
            confidence: r.get(5)?,
            citation_count: r.get::<_, i64>(6)?.max(0) as u64,
            last_cited_at_ms: r.get::<_, Option<i64>>(7)?.map(|v| v.max(0) as u64),
            created_at_ms: r.get::<_, i64>(8)?.max(0) as u64,
        })
    })
    .map_err(map_sql_err)?
    .collect::<Result<Vec<_>, _>>()
    .map_err(map_sql_err)
}

fn schedules(conn: &Connection, instance_id: &str) -> Result<Vec<Schedule>, StoreError> {
    let mut stmt = conn
        .prepare_cached(&format!(
            "SELECT {SCHEDULE_COLUMNS} FROM schedules WHERE instance_id = ?1
             ORDER BY created_at_ms ASC, schedule_id ASC"
        ))
        .map_err(map_sql_err)?;
    let rows = stmt
        .query_map(params![instance_id], schedule_from_row)
        .map_err(map_sql_err)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(map_sql_err)?;
    rows.into_iter().map(parse_schedule_row).collect()
}

fn artifacts(conn: &Connection, instance_id: &str) -> Result<Vec<ArtifactRecord>, StoreError> {
    let mut stmt = conn
        .prepare_cached(
            "SELECT artifact_id, instance_id, turn_id, bookmark_key, content_type, byte_len,
                    sha256, content, created_at_ms, trusted
             FROM artifacts WHERE instance_id = ?1 ORDER BY created_at_ms ASC, artifact_id ASC",
        )
        .map_err(map_sql_err)?;
    stmt.query_map(params![instance_id], |r| {
        Ok(ArtifactRecord {
            artifact_id: r.get(0)?,
            instance_id: r.get(1)?,
            turn_id: r.get(2)?,
            bookmark_key: r.get(3)?,
            content_type: r.get(4)?,
            byte_len: r.get::<_, i64>(5)?.max(0) as usize,
            sha256: r.get(6)?,
            content: r.get(7)?,
            created_at_ms: r.get::<_, i64>(8)?.max(0) as u64,
            trusted: r.get(9)?,
        })
    })
    .map_err(map_sql_err)?
    .collect::<Result<Vec<_>, _>>()
    .map_err(map_sql_err)
}

fn traces(conn: &Connection, instance_id: &str) -> Result<Vec<TraceRecord>, StoreError> {
    let mut stmt = conn
        .prepare_cached(&format!(
            "SELECT {TRACE_COLUMNS} FROM traces WHERE instance_id = ?1 ORDER BY id ASC"
        ))
        .map_err(map_sql_err)?;
    let rows = stmt
        .query_map(params![instance_id], trace_from_row)
        .map_err(map_sql_err)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(map_sql_err)?;
    rows.into_iter()
        .map(|(mut trace, payload)| {
            trace.payload = serde_json::from_str(&payload)?;
            Ok(trace)
        })
        .collect()
}

fn child_records(conn: &Connection, parent_id: &str) -> Result<Vec<SubagentRecord>, StoreError> {
    let mut stmt = conn
        .prepare_cached(&format!(
            "SELECT {SUBAGENT_COLUMNS} FROM subagents
             WHERE parent_id = ?1 ORDER BY created_at_ms ASC, subagent_id ASC"
        ))
        .map_err(map_sql_err)?;
    let rows = stmt
        .query_map(params![parent_id], subagent_from_row)
        .map_err(map_sql_err)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(map_sql_err)?;
    rows.into_iter().map(parse_subagent_row).collect()
}

fn export_one(
    conn: &Connection,
    instance: &InstanceId,
    now_ms: u64,
    seen: &mut BTreeSet<String>,
) -> Result<InstanceExport, StoreError> {
    let instance_id = instance.canonical();
    let mut subagents = Vec::new();
    for record in child_records(conn, &instance_id)? {
        let child = record.instance_id();
        if seen.insert(child.canonical()) {
            let export = export_one(conn, &child, now_ms, seen)?;
            subagents.push(ExportedSubagent { record, export });
        }
    }
    let history = history(conn, &instance_id)?;
    let ranges = borril_kernel::HiddenRanges::from_markers(&history);
    let hidden_history_seqs = history
        .iter()
        .filter(|e| ranges.hides(e))
        .map(|e| e.seq)
        .collect();
    Ok(InstanceExport {
        template_id: instance.template_id.clone(),
        key: instance.key.clone(),
        exported_at_ms: now_ms,
        state: instance_state(conn, &instance_id)?,
        history,
        hidden_history_seqs,
        messages: messages(conn, &instance_id)?,
        events: events(conn, &instance_id)?,
        vault: vault(conn, &instance_id)?,
        schedules: schedules(conn, &instance_id)?,
        artifacts: artifacts(conn, &instance_id)?,
        traces: traces(conn, &instance_id)?,
        subagents,
        instance_id,
    })
}

pub(super) fn export_instance(
    conn: &Connection,
    instance: &InstanceId,
    now_ms: u64,
) -> Result<Option<InstanceExport>, StoreError> {
    let mut seen = BTreeSet::from([instance.canonical()]);
    let export = export_one(conn, instance, now_ms, &mut seen)?;
    let empty = export.state.is_none()
        && export.history.is_empty()
        && export.messages.is_empty()
        && export.events.is_empty()
        && export.vault.is_empty()
        && export.schedules.is_empty()
        && export.artifacts.is_empty()
        && export.traces.is_empty()
        && export.subagents.is_empty();
    Ok((!empty).then_some(export))
}
