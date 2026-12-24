use super::{
    SCHEDULE_COLUMNS, SUBAGENT_COLUMNS, TRACE_COLUMNS, artifact_from_row, decode_first,
    decode_rows, frame_from_row, map_sql_err, schedule_from_row, subagent_from_row, trace_from_row,
    vault_from_row,
};
pub(super) use crate::store::shared::parse_instance_ids as parse_ids;
use crate::store::shared::{
    ARTIFACT_COLUMNS, CLIENT_TOKEN_COLUMNS, EXPORT_EVENT_COLUMNS, EXPORT_MESSAGE_COLUMNS,
    EXPORT_STATE_COLUMNS, EXPORT_STEER_COLUMNS, FRAME_COLUMNS, NOTEBOOK_DOC_COLUMNS,
    RECEIPT_COLUMNS, VAULT_COLUMNS, client_grant_from_row, export_event_from_row,
    export_message_from_row, export_state_from_row, export_steer_from_row, hidden_history_seqs,
    non_empty_export, notebook_doc_from_row, receipt_from_row, vault_namespace,
};
use crate::store::{ExportedSubagent, InstanceDeletion, InstanceExport, NotebookDoc, StoreError};
use borril_kernel::InstanceId;
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use std::collections::BTreeSet;

const INSTANCE_IDS_WITH_KEY: &str = "SELECT id FROM (
         SELECT instance_id AS id FROM instances
         UNION SELECT instance_id FROM mailbox
         UNION SELECT instance_id FROM schedules
         UNION SELECT instance_id FROM artifacts
         UNION SELECT instance_id FROM notebook_files
         UNION SELECT instance_id FROM client_tokens
         UNION SELECT instance_id FROM durable_events
         UNION SELECT instance_id FROM traces
         UNION SELECT parent_id FROM subagents
         UNION SELECT root_id FROM subagents
         UNION SELECT substr(namespace, 7) FROM vault_entries WHERE namespace LIKE 'vault:%'
     )
     WHERE instr(id, ':') > 1 AND substr(id, instr(id, ':') + 1) = ?1
     ORDER BY id";

const INSTANCES_OF_TEMPLATE: &str = "SELECT DISTINCT u.id AS id FROM (
         SELECT instance_id AS id FROM instances
         UNION SELECT instance_id FROM mailbox
         UNION SELECT instance_id FROM schedules
         UNION SELECT instance_id FROM artifacts
         UNION SELECT instance_id FROM notebook_files
         UNION SELECT instance_id FROM client_tokens
         UNION SELECT instance_id FROM durable_events
         UNION SELECT instance_id FROM traces
         UNION SELECT instance_id FROM frame_entries
         UNION SELECT instance_id FROM pending_steers
         UNION SELECT parent_id FROM subagents
         UNION SELECT root_id FROM subagents
         UNION SELECT substr(namespace, 7) FROM vault_entries WHERE namespace LIKE 'vault:%'
     ) u
     WHERE length(u.id) > length(?1) + 1
       AND substr(u.id, 1, length(?1) + 1) = ?1 || ':'
       AND u.id NOT IN (SELECT s.instance_id FROM subagents s
                        JOIN instances r ON r.instance_id = s.root_id
                        WHERE r.template_id = ?1)
     ORDER BY u.id";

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

pub(super) fn check_notebook_write(conn: &Connection, doc: &NotebookDoc) -> Result<(), StoreError> {
    let lifecycle: Option<String> = conn
        .query_row(
            "SELECT lifecycle FROM instances WHERE instance_id = ?1",
            params![doc.instance_id],
            |r| r.get(0),
        )
        .optional()
        .map_err(map_sql_err)?;
    doc.refuse_unless_writable(lifecycle.as_deref())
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
                OR EXISTS (SELECT 1 FROM notebook_files WHERE instance_id = ?1)
                OR EXISTS (SELECT 1 FROM client_tokens WHERE instance_id = ?1)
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
    for id in &doomed {
        tx.execute(
            "DELETE FROM client_tokens WHERE instance_id = ?1",
            params![id],
        )
        .map_err(map_sql_err)?;
    }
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
    Ok(parse_ids(strings(conn, INSTANCE_IDS_WITH_KEY, key)?))
}

pub(super) fn instances_with_template(
    conn: &Connection,
    template_id: &str,
) -> Result<Vec<InstanceId>, StoreError> {
    Ok(parse_ids(strings(
        conn,
        INSTANCES_OF_TEMPLATE,
        template_id,
    )?))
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
        rows += delete("DELETE FROM tool_receipts WHERE instance_id = ?1", id)?;
        rows += delete("DELETE FROM client_tokens WHERE instance_id = ?1", id)?;
        deletion.events += delete("DELETE FROM durable_events WHERE instance_id = ?1", id)?;
        deletion.artifacts += delete("DELETE FROM artifacts WHERE instance_id = ?1", id)?;
        deletion.notebook_documents +=
            delete("DELETE FROM notebook_files WHERE instance_id = ?1", id)?;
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
            + deletion.notebook_documents
            + deletion.traces
            + deletion.schedules
            + deletion.vault_entries
            > 0;
    deletion.subagents = subagents;
    Ok(deletion)
}

fn load<T>(
    conn: &Connection,
    sql: &str,
    key: &str,
    decode: impl Fn(&rusqlite::Row<'_>) -> Result<T, StoreError>,
) -> Result<Vec<T>, StoreError> {
    let mut stmt = conn.prepare_cached(sql).map_err(map_sql_err)?;
    let rows = stmt.query(params![key]).map_err(map_sql_err)?;
    decode_rows(rows, decode)
}

fn export_one(
    conn: &Connection,
    instance: &InstanceId,
    now_ms: u64,
    seen: &mut BTreeSet<String>,
) -> Result<InstanceExport, StoreError> {
    let instance_id = instance.canonical();
    let id = instance_id.as_str();
    let mut subagents = Vec::new();
    let children = load(
        conn,
        &format!(
            "SELECT {SUBAGENT_COLUMNS} FROM subagents
             WHERE parent_id = ?1 ORDER BY created_at_ms ASC, subagent_id ASC"
        ),
        id,
        |r| subagent_from_row(r),
    )?;
    for record in children {
        let child = record.instance_id();
        if seen.insert(child.canonical()) {
            let export = export_one(conn, &child, now_ms, seen)?;
            subagents.push(ExportedSubagent { record, export });
        }
    }
    let history = load(
        conn,
        &format!(
            "SELECT {FRAME_COLUMNS} FROM frame_entries WHERE instance_id = ?1 ORDER BY seq ASC"
        ),
        id,
        |r| frame_from_row(r),
    )?;
    let state = {
        let mut stmt = conn
            .prepare_cached(&format!(
                "SELECT {EXPORT_STATE_COLUMNS} FROM instances WHERE instance_id = ?1"
            ))
            .map_err(map_sql_err)?;
        let rows = stmt.query(params![id]).map_err(map_sql_err)?;
        decode_first(rows, |r| export_state_from_row(r))?
    };
    Ok(InstanceExport {
        template_id: instance.template_id.clone(),
        key: instance.key.clone(),
        exported_at_ms: now_ms,
        state,
        hidden_history_seqs: hidden_history_seqs(&history),
        history,
        messages: load(
            conn,
            &format!(
                "SELECT {EXPORT_MESSAGE_COLUMNS} FROM mailbox WHERE instance_id = ?1 ORDER BY id ASC"
            ),
            id,
            |r| export_message_from_row(r),
        )?,
        pending_steers: load(
            conn,
            &format!(
                "SELECT {EXPORT_STEER_COLUMNS} FROM pending_steers
                 WHERE instance_id = ?1 ORDER BY seq ASC"
            ),
            id,
            |r| export_steer_from_row(r),
        )?,
        client_tokens: load(
            conn,
            &format!(
                "SELECT {CLIENT_TOKEN_COLUMNS} FROM client_tokens
                 WHERE instance_id = ?1 ORDER BY created_at_ms ASC, token_id ASC"
            ),
            id,
            |r| client_grant_from_row(r),
        )?,
        tool_receipts: load(
            conn,
            &format!(
                "SELECT {RECEIPT_COLUMNS} FROM tool_receipts
                 WHERE instance_id = ?1 ORDER BY created_at_ms ASC, call_id ASC"
            ),
            id,
            |r| receipt_from_row(r),
        )?,
        events: load(
            conn,
            &format!(
                "SELECT {EXPORT_EVENT_COLUMNS} FROM durable_events
                 WHERE instance_id = ?1 ORDER BY event_seq ASC"
            ),
            id,
            |r| export_event_from_row(r, id),
        )?,
        vault: load(
            conn,
            &format!(
                "SELECT {VAULT_COLUMNS} FROM vault_entries
                 WHERE namespace = ?1 ORDER BY created_at_ms ASC, id ASC"
            ),
            &vault_namespace(id),
            |r| vault_from_row(r),
        )?,
        notebook: load(
            conn,
            &format!(
                "SELECT {NOTEBOOK_DOC_COLUMNS} FROM notebook_files
                 WHERE instance_id = ?1 ORDER BY path ASC"
            ),
            id,
            |r| notebook_doc_from_row(r),
        )?,
        schedules: load(
            conn,
            &format!(
                "SELECT {SCHEDULE_COLUMNS} FROM schedules WHERE instance_id = ?1
                 ORDER BY created_at_ms ASC, schedule_id ASC"
            ),
            id,
            |r| schedule_from_row(r),
        )?,
        artifacts: load(
            conn,
            &format!(
                "SELECT {ARTIFACT_COLUMNS} FROM artifacts
                 WHERE instance_id = ?1 ORDER BY created_at_ms ASC, artifact_id ASC"
            ),
            id,
            |r| artifact_from_row(r),
        )?,
        traces: load(
            conn,
            &format!("SELECT {TRACE_COLUMNS} FROM traces WHERE instance_id = ?1 ORDER BY id ASC"),
            id,
            |r| trace_from_row(r),
        )?,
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
    Ok(non_empty_export(export_one(
        conn, instance, now_ms, &mut seen,
    )?))
}
