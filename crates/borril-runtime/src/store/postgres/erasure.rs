use std::collections::BTreeSet;
use std::future::Future;
use std::pin::Pin;

use borril_kernel::{CoreProfile, FrameEntry, HiddenRanges, InstanceId};
use tokio_postgres::{GenericClient, Transaction};

use super::conn::map_pg_err;
use super::{
    SCHEDULE_COLUMNS, SUBAGENT_COLUMNS, TRACE_COLUMNS, artifact_from_row, frame_from_row,
    lock_instances, schedule_from_row, subagent_from_row, trace_from_row, u64_of, vault_from_row,
};
use crate::store::{
    DurableEventRecord, ExportedInstanceState, ExportedMessage, ExportedSubagent, InstanceDeletion,
    InstanceExport, StoreError, StoredInstanceId, SubagentRecord,
};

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
     ) ids
     WHERE strpos(id, ':') > 1 AND substr(id, strpos(id, ':') + 1) = $1
     ORDER BY id COLLATE \"C\"";

const TEMPLATES_WITH_COLON_FOR_KEY: &str = "SELECT template_id FROM instances
     WHERE strpos(template_id, ':') > 0 AND instance_id = template_id || ':' || $1
     ORDER BY template_id";

const INSTANCES_OF_TEMPLATE: &str =
    "SELECT id, template_id FROM (SELECT DISTINCT u.id AS id, i.template_id AS template_id FROM (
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
     WHERE length(u.id) > length($1::text) + 1
       AND substr(u.id, 1, length($1::text) + 1) = $1::text || ':'
       AND u.id NOT IN (SELECT s.instance_id FROM subagents s
                        JOIN instances r ON r.instance_id = s.root_id
                        WHERE r.template_id = $1::text)
     ) c
     ORDER BY id COLLATE \"C\"";

const KNOWN_TEMPLATES: &str = "SELECT template_id FROM instances
     UNION SELECT template_id FROM subagents";

fn vault_namespace(instance_id: &str) -> String {
    format!("vault:{instance_id}")
}

async fn strings<C: GenericClient>(
    client: &C,
    sql: &str,
    arg: &str,
) -> Result<Vec<String>, StoreError> {
    Ok(client
        .query(sql, &[&arg])
        .await
        .map_err(map_pg_err)?
        .iter()
        .map(|row| row.get(0))
        .collect())
}

pub(super) async fn subagent_tree<C: GenericClient>(
    client: &C,
    instance_id: &str,
) -> Result<Vec<String>, StoreError> {
    let mut seen = BTreeSet::from([instance_id.to_string()]);
    let mut tree = Vec::new();
    let mut frontier = vec![instance_id.to_string()];
    while let Some(parent) = frontier.pop() {
        for child in strings(
            client,
            "SELECT instance_id FROM subagents WHERE parent_id = $1 OR root_id = $1
             ORDER BY created_at_ms ASC, subagent_id ASC",
            &parent,
        )
        .await?
        {
            if seen.insert(child.clone()) {
                tree.push(child.clone());
                frontier.push(child);
            }
        }
    }
    Ok(tree)
}

async fn lock_tree(tx: &Transaction<'_>, root: &str) -> Result<Vec<String>, StoreError> {
    let mut locked: Option<Vec<String>> = None;
    loop {
        let tree = subagent_tree(tx, root).await?;
        if locked.as_ref() == Some(&tree) {
            return Ok(tree);
        }
        let mut ids = tree.clone();
        ids.push(root.to_string());
        lock_instances(tx, &ids).await?;
        locked = Some(tree);
    }
}

pub(super) fn parse_ids(ids: Vec<String>) -> Vec<InstanceId> {
    ids.into_iter()
        .filter_map(|id| {
            id.split_once(':')
                .map(|(template_id, key)| InstanceId::new(template_id, key))
        })
        .collect()
}

async fn lifecycle_for_write(tx: &Transaction<'_>, instance_id: &str) -> Result<bool, StoreError> {
    let row = tx
        .query_opt(
            "SELECT lifecycle FROM instances WHERE instance_id = $1 FOR SHARE",
            &[&instance_id],
        )
        .await
        .map_err(map_pg_err)?;
    Ok(row.is_some_and(|row| row.get::<_, &str>(0) != "deleting"))
}

pub(super) async fn instance_alive(
    tx: &Transaction<'_>,
    instance_id: &str,
) -> Result<bool, StoreError> {
    lifecycle_for_write(tx, instance_id).await
}

pub(super) async fn turn_alive(
    tx: &Transaction<'_>,
    instance_id: &str,
    turn_id: &str,
) -> Result<bool, StoreError> {
    if !lifecycle_for_write(tx, instance_id).await? {
        return Ok(false);
    }
    Ok(tx
        .query_one(
            "SELECT EXISTS (SELECT 1 FROM mailbox WHERE instance_id = $1 AND turn_id = $2)
                 OR EXISTS (SELECT 1 FROM frame_entries WHERE instance_id = $1 AND turn_id = $2)",
            &[&instance_id, &turn_id],
        )
        .await
        .map_err(map_pg_err)?
        .get(0))
}

pub(super) async fn begin_deletion(
    tx: &Transaction<'_>,
    instance: &InstanceId,
    owner_boot_id: &str,
    lease_ms: u64,
    now_ms: u64,
    take_over: bool,
) -> Result<Vec<InstanceId>, StoreError> {
    let root = instance.canonical();
    let lease_expires_at_ms = now_ms.saturating_add(lease_ms) as i64;
    let tree = lock_tree(tx, &root).await?;
    let doomed: Vec<&String> = std::iter::once(&root).chain(&tree).collect();
    if !take_over {
        for id in &doomed {
            reject_foreign_lease(tx, id, owner_boot_id, now_ms).await?;
        }
    }
    let ids: Vec<String> = doomed.iter().map(|id| id.to_string()).collect();
    tx.execute(
        "UPDATE instances
         SET lifecycle = 'deleting', fence = fence + 1, owner_boot_id = $2,
             lease_expires_at_ms = $4, idle_compaction_due_at_ms = NULL, updated_at_ms = $3
         WHERE instance_id = ANY($1)",
        &[&ids, &owner_boot_id, &(now_ms as i64), &lease_expires_at_ms],
    )
    .await
    .map_err(map_pg_err)?;
    tx.execute(
        "INSERT INTO instances
         (instance_id, template_id, lifecycle, owner_boot_id, lease_expires_at_ms,
          last_active_at_ms, updated_at_ms)
         SELECT $1, $2, 'deleting', $3, $6, $4, $4
         WHERE NOT EXISTS (SELECT 1 FROM instances WHERE instance_id = $1)
           AND (EXISTS (SELECT 1 FROM mailbox WHERE instance_id = $1)
                OR EXISTS (SELECT 1 FROM schedules WHERE instance_id = $1)
                OR EXISTS (SELECT 1 FROM artifacts WHERE instance_id = $1)
                OR EXISTS (SELECT 1 FROM durable_events WHERE instance_id = $1)
                OR EXISTS (SELECT 1 FROM traces WHERE instance_id = $1)
                OR EXISTS (SELECT 1 FROM frame_entries WHERE instance_id = $1)
                OR EXISTS (SELECT 1 FROM vault_entries WHERE namespace = $5))
         ON CONFLICT (instance_id) DO NOTHING",
        &[
            &root,
            &instance.template_id,
            &owner_boot_id,
            &(now_ms as i64),
            &vault_namespace(&root),
            &lease_expires_at_ms,
        ],
    )
    .await
    .map_err(map_pg_err)?;
    Ok(parse_ids(tree))
}

pub(super) async fn pending_deletions<C: GenericClient>(
    client: &C,
    owner_boot_id: &str,
    now_ms: u64,
    take_over: bool,
) -> Result<Vec<InstanceId>, StoreError> {
    let rows = client
        .query(
            "SELECT instance_id FROM instances
             WHERE lifecycle = 'deleting'
               AND (lease_expires_at_ms IS NULL OR lease_expires_at_ms < $1
                    OR ($3 AND (owner_boot_id IS NULL OR owner_boot_id <> $2)))
               AND instance_id NOT IN (
                   SELECT s.instance_id FROM subagents s
                   JOIN instances p ON p.instance_id = s.parent_id
                   WHERE p.lifecycle = 'deleting')
             ORDER BY instance_id",
            &[&(now_ms as i64), &owner_boot_id, &take_over],
        )
        .await
        .map_err(map_pg_err)?;
    Ok(parse_ids(rows.iter().map(|row| row.get(0)).collect()))
}

pub(super) async fn instances_with_key<C: GenericClient>(
    client: &C,
    key: &str,
) -> Result<Vec<InstanceId>, StoreError> {
    let mut ids = parse_ids(strings(client, INSTANCE_IDS_WITH_KEY, key).await?);
    for template_id in strings(client, TEMPLATES_WITH_COLON_FOR_KEY, key).await? {
        let id = InstanceId::new(template_id, key);
        if !ids.contains(&id) {
            ids.push(id);
        }
    }
    Ok(ids)
}

pub(super) async fn instances_with_template<C: GenericClient>(
    client: &C,
    template_id: &str,
) -> Result<Vec<StoredInstanceId>, StoreError> {
    Ok(client
        .query(INSTANCES_OF_TEMPLATE, &[&template_id])
        .await
        .map_err(map_pg_err)?
        .iter()
        .map(|row| StoredInstanceId {
            instance_id: row.get(0),
            template_id: row.get(1),
        })
        .collect())
}

pub(super) async fn known_templates<C: GenericClient>(
    client: &C,
) -> Result<Vec<String>, StoreError> {
    Ok(client
        .query(KNOWN_TEMPLATES, &[])
        .await
        .map_err(map_pg_err)?
        .iter()
        .map(|row| row.get(0))
        .collect())
}

pub(super) async fn instance_exists<C: GenericClient>(
    client: &C,
    instance_id: &str,
) -> Result<bool, StoreError> {
    Ok(client
        .query_one(
            "SELECT EXISTS (SELECT 1 FROM instances WHERE instance_id = $1)
                 OR EXISTS (SELECT 1 FROM mailbox WHERE instance_id = $1 AND status = 'queued')",
            &[&instance_id],
        )
        .await
        .map_err(map_pg_err)?
        .get(0))
}

async fn reject_foreign_lease(
    tx: &Transaction<'_>,
    instance_id: &str,
    owner_boot_id: &str,
    now_ms: u64,
) -> Result<(), StoreError> {
    let row = tx
        .query_opt(
            "SELECT lifecycle, owner_boot_id, lease_expires_at_ms
             FROM instances WHERE instance_id = $1",
            &[&instance_id],
        )
        .await
        .map_err(map_pg_err)?;
    if let Some(row) = row {
        let lifecycle: &str = row.get(0);
        let owner: Option<&str> = row.get(1);
        let expires: Option<i64> = row.get(2);
        if (lifecycle == "active" || lifecycle == "deleting")
            && owner != Some(owner_boot_id)
            && expires.is_some_and(|at| at >= now_ms as i64)
        {
            return Err(StoreError::AlreadyLeased {
                instance_id: instance_id.to_string(),
            });
        }
    }
    Ok(())
}

pub(super) async fn delete_instance(
    tx: &Transaction<'_>,
    instance_id: &str,
    owner_boot_id: &str,
    now_ms: u64,
) -> Result<InstanceDeletion, StoreError> {
    let subagents = lock_tree(tx, instance_id).await?;
    let mut doomed = vec![instance_id.to_string()];
    doomed.extend(subagents.iter().cloned());
    for id in &doomed {
        reject_foreign_lease(tx, id, owner_boot_id, now_ms).await?;
    }
    let mut deletion = InstanceDeletion {
        instance_id: instance_id.to_string(),
        ..InstanceDeletion::default()
    };
    let delete = async |sql: &str, arg: &str| -> Result<u64, StoreError> {
        tx.execute(sql, &[&arg]).await.map_err(map_pg_err)
    };
    let mut rows = 0;
    for id in &doomed {
        deletion.history_entries +=
            delete("DELETE FROM frame_entries WHERE instance_id = $1", id).await?;
        deletion.messages += delete("DELETE FROM mailbox WHERE instance_id = $1", id).await?;
        deletion.messages +=
            delete("DELETE FROM pending_steers WHERE instance_id = $1", id).await?;
        deletion.events += delete("DELETE FROM durable_events WHERE instance_id = $1", id).await?;
        deletion.artifacts += delete("DELETE FROM artifacts WHERE instance_id = $1", id).await?;
        deletion.traces += delete("DELETE FROM traces WHERE instance_id = $1", id).await?;
        deletion.schedules += delete("DELETE FROM schedules WHERE instance_id = $1", id).await?;
        deletion.vault_entries += delete(
            "DELETE FROM vault_entries WHERE namespace = $1",
            &vault_namespace(id),
        )
        .await?;
        rows += delete("DELETE FROM subagents WHERE instance_id = $1", id).await?;
        rows += delete("DELETE FROM instances WHERE instance_id = $1", id).await?;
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

async fn instance_state<C: GenericClient>(
    client: &C,
    instance_id: &str,
) -> Result<Option<ExportedInstanceState>, StoreError> {
    let Some(row) = client
        .query_opt(
            "SELECT lifecycle, core_profile_json, compaction_summary, host_truth_baseline,
                    suspended_state_json, timezone, last_active_at_ms, last_message_at_ms,
                    updated_at_ms
             FROM instances WHERE instance_id = $1",
            &[&instance_id],
        )
        .await
        .map_err(map_pg_err)?
    else {
        return Ok(None);
    };
    Ok(Some(ExportedInstanceState {
        lifecycle: row.get(0),
        core_profile: serde_json::from_str::<CoreProfile>(row.get(1))?,
        compaction_summary: row.get(2),
        host_truth: serde_json::from_str(row.get(3))?,
        suspended: row
            .get::<_, Option<&str>>(4)
            .map(serde_json::from_str)
            .transpose()?,
        timezone: row.get(5),
        last_active_at_ms: u64_of(row.get(6)),
        last_message_at_ms: row.get::<_, Option<i64>>(7).map(u64_of),
        updated_at_ms: u64_of(row.get(8)),
    }))
}

pub(super) async fn child_records<C: GenericClient>(
    client: &C,
    parent_id: &str,
) -> Result<Vec<SubagentRecord>, StoreError> {
    client
        .query(
            &format!(
                "SELECT {SUBAGENT_COLUMNS} FROM subagents
                 WHERE parent_id = $1 ORDER BY created_at_ms ASC, subagent_id ASC"
            ),
            &[&parent_id],
        )
        .await
        .map_err(map_pg_err)?
        .iter()
        .map(subagent_from_row)
        .collect()
}

fn export_one<'a, C: GenericClient + Sync>(
    client: &'a C,
    instance: &'a InstanceId,
    now_ms: u64,
    seen: &'a mut BTreeSet<String>,
) -> Pin<Box<dyn Future<Output = Result<InstanceExport, StoreError>> + Send + 'a>> {
    Box::pin(async move {
        let instance_id = instance.canonical();
        let mut subagents = Vec::new();
        for record in child_records(client, &instance_id).await? {
            let child = record.instance_id();
            if seen.insert(child.canonical()) {
                let export = export_one(client, &child, now_ms, seen).await?;
                subagents.push(ExportedSubagent { record, export });
            }
        }
        let id = instance_id.as_str();
        let history = client
            .query(
                "SELECT seq, turn_id, kind_json, metadata_json FROM frame_entries
                 WHERE instance_id = $1 ORDER BY seq ASC",
                &[&id],
            )
            .await
            .map_err(map_pg_err)?
            .iter()
            .map(frame_from_row)
            .collect::<Result<Vec<FrameEntry>, _>>()?;
        let ranges = HiddenRanges::from_markers(&history);
        let hidden_history_seqs = history
            .iter()
            .filter(|e| ranges.hides(e))
            .map(|e| e.seq)
            .collect();
        let messages = client
            .query(
                "SELECT status, attempts, envelope_json, created_at_ms FROM mailbox
                 WHERE instance_id = $1 ORDER BY id ASC",
                &[&id],
            )
            .await
            .map_err(map_pg_err)?
            .iter()
            .map(|row| {
                Ok(ExportedMessage {
                    status: row.get(0),
                    attempts: u64_of(row.get(1)) as u32,
                    envelope: serde_json::from_str(row.get(2))?,
                    created_at_ms: u64_of(row.get(3)),
                })
            })
            .collect::<Result<Vec<_>, StoreError>>()?;
        let events = client
            .query(
                "SELECT event_seq, turn_id, event_json, created_at_ms FROM durable_events
                 WHERE instance_id = $1 ORDER BY event_seq ASC",
                &[&id],
            )
            .await
            .map_err(map_pg_err)?
            .iter()
            .map(|row| {
                Ok(DurableEventRecord {
                    instance_id: instance_id.clone(),
                    event_seq: u64_of(row.get(0)),
                    turn_id: row.get(1),
                    event: serde_json::from_str(row.get(2))?,
                    created_at_ms: u64_of(row.get(3)),
                })
            })
            .collect::<Result<Vec<_>, StoreError>>()?;
        let vault = client
            .query(
                "SELECT id, namespace, category, content, source_turn_id, confidence,
                        citation_count, last_cited_at_ms, created_at_ms
                 FROM vault_entries WHERE namespace = $1 ORDER BY created_at_ms ASC, id ASC",
                &[&vault_namespace(id)],
            )
            .await
            .map_err(map_pg_err)?
            .iter()
            .map(vault_from_row)
            .collect();
        let schedules = client
            .query(
                &format!(
                    "SELECT {SCHEDULE_COLUMNS} FROM schedules WHERE instance_id = $1
                     ORDER BY created_at_ms ASC, schedule_id ASC"
                ),
                &[&id],
            )
            .await
            .map_err(map_pg_err)?
            .iter()
            .map(schedule_from_row)
            .collect::<Result<Vec<_>, _>>()?;
        let artifacts = client
            .query(
                "SELECT artifact_id, instance_id, turn_id, bookmark_key, content_type, byte_len,
                        sha256, content, created_at_ms, trusted
                 FROM artifacts WHERE instance_id = $1 ORDER BY created_at_ms ASC, artifact_id ASC",
                &[&id],
            )
            .await
            .map_err(map_pg_err)?
            .iter()
            .map(artifact_from_row)
            .collect::<Result<Vec<_>, _>>()?;
        let traces = client
            .query(
                &format!(
                    "SELECT {TRACE_COLUMNS} FROM traces WHERE instance_id = $1 ORDER BY id ASC"
                ),
                &[&id],
            )
            .await
            .map_err(map_pg_err)?
            .iter()
            .map(trace_from_row)
            .collect::<Result<Vec<_>, _>>()?;
        Ok(InstanceExport {
            template_id: instance.template_id.clone(),
            key: instance.key.clone(),
            exported_at_ms: now_ms,
            state: instance_state(client, id).await?,
            history,
            hidden_history_seqs,
            messages,
            events,
            vault,
            schedules,
            artifacts,
            traces,
            subagents,
            instance_id,
        })
    })
}

pub(super) async fn export_instance<C: GenericClient + Sync>(
    client: &C,
    instance: &InstanceId,
    now_ms: u64,
) -> Result<Option<InstanceExport>, StoreError> {
    let mut seen = BTreeSet::from([instance.canonical()]);
    let export = export_one(client, instance, now_ms, &mut seen).await?;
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
