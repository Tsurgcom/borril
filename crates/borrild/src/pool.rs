use crate::wire::RpcError;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::{Arc, Mutex as StdMutex};

const MAX_NAMED_DIFFERENCES: usize = 8;

/// One definition a host pool member registers, compared across the pool's members.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum PoolItem {
    Tool(String),
    Template(String),
    Hooks,
}

impl PoolItem {
    pub(crate) fn label(&self) -> String {
        match self {
            Self::Tool(name) => format!("tool '{name}'"),
            Self::Template(id) => format!("agent '{id}'"),
            Self::Hooks => "hooks".to_string(),
        }
    }

    fn key(&self) -> String {
        match self {
            Self::Tool(name) => format!("tool:{name}"),
            Self::Template(id) => format!("template:{id}"),
            Self::Hooks => "hooks".to_string(),
        }
    }
}

struct Definition {
    digest: String,
    value: Value,
}

struct Member {
    pool: String,
    takeover: bool,
    refused: bool,
    ready: bool,
    items: BTreeMap<PoolItem, Arc<Definition>>,
}

/// The daemon's host pools: which connection belongs to which pool, what each member
/// registered, which definitions are the pool's, and how many calls each member holds.
///
/// A member gets calls once it has registered an agent template, so that one still
/// registering, or refused for its template, holds none.
#[derive(Default)]
pub struct HostPools {
    members: BTreeMap<u64, Member>,
    definitions: HashMap<String, BTreeMap<PoolItem, Arc<Definition>>>,
    in_flight: HashMap<u64, usize>,
    turns: BTreeMap<(String, Vec<PoolItem>), usize>,
}

fn digest_of(value: &Value) -> String {
    let bytes = Sha256::digest(value.to_string().as_bytes());
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

impl HostPools {
    pub fn pool_of(&self, conn_id: u64) -> Option<&str> {
        self.members.get(&conn_id).map(|m| m.pool.as_str())
    }

    pub fn is_live_pool(&self, pool: &str) -> bool {
        self.members.values().any(|m| m.pool == pool)
    }

    pub fn join(&mut self, conn_id: u64, pool: String, takeover: bool) {
        self.members.insert(
            conn_id,
            Member {
                pool,
                takeover,
                refused: false,
                ready: false,
                items: BTreeMap::new(),
            },
        );
    }

    pub fn leave(&mut self, conn_id: u64) {
        let Some(gone) = self.members.remove(&conn_id) else {
            return;
        };
        let pool = gone.pool;
        if !self.members.values().any(|m| m.pool == pool) {
            self.definitions.remove(&pool);
            self.turns.retain(|(name, _), _| *name != pool);
            return;
        }
        let remaining: Vec<&Member> = self
            .members
            .values()
            .filter(|m| m.pool == pool && !m.refused)
            .collect();
        if remaining.is_empty() {
            self.definitions.remove(&pool);
            return;
        }
        let Some(definitions) = self.definitions.get_mut(&pool) else {
            return;
        };
        let items: Vec<PoolItem> = definitions.keys().cloned().collect();
        for item in items {
            let current = definitions[&item].digest.clone();
            let held: Vec<&Arc<Definition>> = remaining
                .iter()
                .filter_map(|m| m.items.get(&item))
                .collect();
            if held.iter().any(|d| d.digest == current) {
                continue;
            }
            let mut counts: BTreeMap<&str, (usize, &Arc<Definition>)> = BTreeMap::new();
            for def in &held {
                counts.entry(def.digest.as_str()).or_insert((0, def)).0 += 1;
            }
            match counts.values().max_by_key(|(n, _)| *n) {
                Some((_, def)) => {
                    definitions.insert(item, Arc::clone(def));
                }
                None if matches!(item, PoolItem::Tool(_)) => {}
                None => {
                    definitions.remove(&item);
                }
            }
        }
    }

    fn held_by_another(&self, conn_id: u64, pool: &str, item: &PoolItem, digest: &str) -> bool {
        self.members.iter().any(|(&cid, m)| {
            cid != conn_id
                && m.pool == pool
                && !m.refused
                && m.items.get(item).is_some_and(|d| d.digest == digest)
        })
    }

    /// Refuses a definition that differs from the one the pool's other members hold,
    /// unless the member joined with `takeover`. A refused member gets no more calls.
    pub fn check(&mut self, conn_id: u64, item: &PoolItem, value: &Value) -> Result<(), RpcError> {
        let refused = self.refusal(conn_id, item, value);
        if refused.is_err()
            && let Some(member) = self.members.get_mut(&conn_id)
        {
            member.refused = true;
        }
        refused
    }

    fn refusal(&self, conn_id: u64, item: &PoolItem, value: &Value) -> Result<(), RpcError> {
        let Some(member) = self.members.get(&conn_id) else {
            return Ok(());
        };
        if member.refused {
            return Err(RpcError::conflict(format!(
                "host pool '{}' refused this connection's definitions and sends it no calls; \
                 reconnect running the same release as the pool",
                member.pool
            )));
        }
        if member.takeover {
            return Ok(());
        }
        let Some(current) = self
            .definitions
            .get(&member.pool)
            .and_then(|defs| defs.get(item))
        else {
            return Ok(());
        };
        if current.digest == digest_of(value)
            || !self.held_by_another(conn_id, &member.pool, item, &current.digest)
        {
            return Ok(());
        }
        let mut differences = Vec::new();
        differences_between("", &current.value, value, &mut differences);
        if differences.is_empty() {
            differences.push("its definition".to_string());
        }
        let shown = differences
            .iter()
            .take(MAX_NAMED_DIFFERENCES)
            .cloned()
            .collect::<Vec<_>>()
            .join("; ");
        let more = differences.len().saturating_sub(MAX_NAMED_DIFFERENCES);
        let more = if more > 0 {
            format!("; and {more} more")
        } else {
            String::new()
        };
        Err(RpcError {
            code: -32005,
            message: format!(
                "this host's {} differs from the one host pool '{}' runs: {shown}{more}. Run the \
                 same release in every member, or join with takeover: true to replace the pool's \
                 definitions in a rolling deploy",
                item.label(),
                member.pool
            ),
            data: Some(json!({
                "pool": member.pool,
                "definition": item.key(),
                "differences": differences,
            })),
        })
    }

    pub fn record(&mut self, conn_id: u64, item: PoolItem, value: Value) {
        let Some(member) = self.members.get(&conn_id) else {
            return;
        };
        let pool = member.pool.clone();
        let takeover = member.takeover;
        let was_ready = member.ready;
        let def = Arc::new(Definition {
            digest: digest_of(&value),
            value,
        });
        let replaces = match self.definitions.get(&pool).and_then(|d| d.get(&item)) {
            None => true,
            Some(current) => {
                (takeover && was_ready)
                    || current.digest == def.digest
                    || !self.held_by_another(conn_id, &pool, &item, &current.digest)
            }
        };
        if replaces {
            self.definitions
                .entry(pool.clone())
                .or_default()
                .insert(item.clone(), Arc::clone(&def));
        }
        let readies = matches!(item, PoolItem::Template(_));
        let Some(member) = self.members.get_mut(&conn_id) else {
            return;
        };
        member.items.insert(item, def);
        if readies && !was_ready {
            member.ready = true;
            if takeover {
                let held = member.items.clone();
                self.definitions.entry(pool).or_default().extend(held);
            }
        }
    }

    pub fn has_definition(&self, pool: &str, item: &PoolItem) -> bool {
        self.definitions
            .get(pool)
            .is_some_and(|defs| defs.contains_key(item))
    }

    fn serves(&self, member: &Member, needs: &[PoolItem]) -> bool {
        let definitions = self.definitions.get(&member.pool);
        needs
            .iter()
            .all(|need| match definitions.and_then(|defs| defs.get(need)) {
                Some(current) => member
                    .items
                    .get(need)
                    .is_some_and(|d| d.digest == current.digest),
                None => true,
            })
    }

    /// Picks the live member of `pool` that serves `needs` with the fewest calls in
    /// flight, taking turns among ties, and counts the new call against it.
    pub fn choose(&mut self, pool: &str, live: &BTreeSet<u64>, needs: &[PoolItem]) -> Option<u64> {
        let candidates: Vec<(u64, usize)> = self
            .members
            .iter()
            .filter(|(cid, m)| {
                m.pool == pool
                    && m.ready
                    && !m.refused
                    && live.contains(cid)
                    && self.serves(m, needs)
            })
            .map(|(&cid, _)| (cid, self.in_flight.get(&cid).copied().unwrap_or(0)))
            .collect();
        let fewest = candidates.iter().map(|(_, n)| *n).min()?;
        let tied: Vec<u64> = candidates
            .iter()
            .filter(|(_, n)| *n == fewest)
            .map(|(cid, _)| *cid)
            .collect();
        let turn = self
            .turns
            .entry((pool.to_string(), needs.to_vec()))
            .or_insert(0);
        let chosen = tied[*turn % tied.len()];
        *turn = turn.wrapping_add(1);
        *self.in_flight.entry(chosen).or_insert(0) += 1;
        Some(chosen)
    }

    /// Whether a member of `pool` that is among `live` takes calls at all.
    pub fn is_serving(&self, pool: &str, live: &BTreeSet<u64>) -> bool {
        self.members
            .iter()
            .any(|(cid, m)| m.pool == pool && m.ready && !m.refused && live.contains(cid))
    }

    fn release(&mut self, conn_id: u64) {
        if let Some(n) = self.in_flight.get_mut(&conn_id) {
            *n = n.saturating_sub(1);
            if *n == 0 {
                self.in_flight.remove(&conn_id);
            }
        }
    }

    pub fn stats(&self) -> Value {
        let mut pools: BTreeMap<&str, Vec<Value>> = BTreeMap::new();
        for (&conn_id, member) in &self.members {
            let mut hasher = Sha256::new();
            for (item, def) in &member.items {
                hasher.update(item.key().as_bytes());
                hasher.update(b"=");
                hasher.update(def.digest.as_bytes());
                hasher.update(b"\n");
            }
            let digest: String = hasher
                .finalize()
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect();
            let stale: Vec<String> = member
                .items
                .iter()
                .filter(|(item, def)| {
                    self.definitions
                        .get(&member.pool)
                        .and_then(|defs| defs.get(*item))
                        .is_some_and(|current| current.digest != def.digest)
                })
                .map(|(item, _)| item.key())
                .collect();
            pools.entry(member.pool.as_str()).or_default().push(json!({
                "conn_id": conn_id,
                "takeover": member.takeover,
                "refused": member.refused,
                "ready": member.ready,
                "registration_digest": digest,
                "stale_definitions": stale,
                "calls_in_flight": self.in_flight.get(&conn_id).copied().unwrap_or(0),
            }));
        }
        Value::Array(
            pools
                .into_iter()
                .map(|(name, members)| json!({"name": name, "members": members}))
                .collect(),
        )
    }
}

/// A call counted against the pool member it was sent to, until it is dropped.
pub struct PoolLoad {
    pools: Arc<StdMutex<HostPools>>,
    conn_id: u64,
}

impl PoolLoad {
    pub fn new(pools: Arc<StdMutex<HostPools>>, conn_id: u64) -> Self {
        Self { pools, conn_id }
    }
}

impl Drop for PoolLoad {
    fn drop(&mut self) {
        self.pools
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .release(self.conn_id);
    }
}

fn differences_between(path: &str, pool: &Value, mine: &Value, out: &mut Vec<String>) {
    if pool == mine {
        return;
    }
    let at = |key: &str| {
        if path.is_empty() {
            key.to_string()
        } else {
            format!("{path}.{key}")
        }
    };
    match (pool, mine) {
        (Value::Object(theirs), Value::Object(ours)) => {
            let keys: BTreeSet<&String> = theirs.keys().chain(ours.keys()).collect();
            for key in keys {
                let theirs = theirs.get(key).unwrap_or(&Value::Null);
                let ours = ours.get(key).unwrap_or(&Value::Null);
                differences_between(&at(key), theirs, ours, out);
            }
        }
        (Value::Array(theirs), Value::Array(ours))
            if theirs.iter().chain(ours.iter()).all(Value::is_string) =>
        {
            let theirs: BTreeSet<&str> = theirs.iter().filter_map(Value::as_str).collect();
            let ours: BTreeSet<&str> = ours.iter().filter_map(Value::as_str).collect();
            let mut changes: Vec<String> = ours
                .difference(&theirs)
                .map(|name| format!("+{name}"))
                .collect();
            changes.extend(theirs.difference(&ours).map(|name| format!("-{name}")));
            let label = if path.is_empty() { "list" } else { path };
            if changes.is_empty() {
                out.push(format!("{label} (order)"));
            } else {
                out.push(format!("{label}: {}", changes.join(", ")));
            }
        }
        _ => out.push(if path.is_empty() {
            "its definition".to_string()
        } else {
            path.to_string()
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn live(ids: &[u64]) -> BTreeSet<u64> {
        ids.iter().copied().collect()
    }

    #[test]
    fn a_different_tool_list_is_named_and_a_takeover_replaces_it() {
        let mut pools = HostPools::default();
        pools.join(1, "web".into(), false);
        pools.join(2, "web".into(), false);
        let item = PoolItem::Template("support".into());
        let old = json!({"id": "support", "tools": ["lookup", "refund"]});
        pools.check(1, &item, &old).unwrap();
        pools.record(1, item.clone(), old.clone());

        let new = json!({"id": "support", "tools": ["lookup", "escalate"]});
        let refused = pools.check(2, &item, &new).unwrap_err();
        assert_eq!(refused.code, -32005);
        assert!(
            refused.message.contains("tools: +escalate, -refund"),
            "{}",
            refused.message
        );
        assert!(
            refused.message.contains("agent 'support'"),
            "{}",
            refused.message
        );

        pools.join(3, "web".into(), true);
        pools.check(3, &item, &new).unwrap();
        pools.record(3, item.clone(), new.clone());
        assert_eq!(
            pools.choose("web", &live(&[1, 3]), std::slice::from_ref(&item)),
            Some(3)
        );
        pools.leave(3);
        assert_eq!(
            pools.choose("web", &live(&[1]), std::slice::from_ref(&item)),
            Some(1)
        );
        assert!(
            pools.check(2, &item, &old).is_err(),
            "a refused member stays refused"
        );
        assert_eq!(pools.choose("web", &live(&[1, 2]), &[]), Some(1));
        pools.join(4, "web".into(), false);
        pools.check(4, &item, &old).unwrap();
    }

    #[test]
    fn the_last_member_leaving_forgets_the_pool() {
        let mut pools = HostPools::default();
        pools.join(1, "web".into(), false);
        pools.record(1, PoolItem::Hooks, json!({"hooks": ["before_tool"]}));
        pools.leave(1);
        assert!(!pools.is_live_pool("web"));
        pools.join(2, "web".into(), false);
        pools
            .check(2, &PoolItem::Hooks, &json!({"hooks": []}))
            .unwrap();
    }

    #[test]
    fn a_member_alone_with_a_definition_may_change_it() {
        let mut pools = HostPools::default();
        pools.join(1, "web".into(), false);
        pools.join(2, "web".into(), false);
        let item = PoolItem::Tool("lookup".into());
        pools.record(1, item.clone(), json!({"timeout_ms": 1}));
        pools.check(1, &item, &json!({"timeout_ms": 2})).unwrap();
        pools.record(1, item.clone(), json!({"timeout_ms": 2}));
        let refused = pools
            .check(2, &item, &json!({"timeout_ms": 3}))
            .unwrap_err();
        assert!(
            refused.message.contains("timeout_ms"),
            "{}",
            refused.message
        );
    }

    #[test]
    fn calls_go_to_the_fewest_in_flight_and_take_turns_among_ties() {
        let pools = Arc::new(StdMutex::new(HostPools::default()));
        let mut guard = pools.lock().unwrap();
        for cid in 1..=4 {
            joined(&mut guard, cid);
        }
        let all = live(&[1, 2, 3, 4]);
        let picks: Vec<u64> = (0..8)
            .map(|_| guard.choose("web", &all, &[]).unwrap())
            .collect();
        let mut counts: BTreeMap<u64, usize> = BTreeMap::new();
        for p in &picks {
            *counts.entry(*p).or_default() += 1;
        }
        assert!(counts.values().all(|&n| n == 2), "{picks:?}");
        guard.release(2);
        guard.release(2);
        assert_eq!(guard.choose("web", &all, &[]), Some(2));
        drop(guard);
        drop(PoolLoad::new(Arc::clone(&pools), 2));
        assert_eq!(pools.lock().unwrap().in_flight.get(&2), None);
    }

    #[test]
    fn a_member_without_a_definition_the_pool_has_is_not_chosen_for_it() {
        let mut pools = HostPools::default();
        joined(&mut pools, 1);
        joined(&mut pools, 2);
        let item = PoolItem::Tool("lookup".into());
        pools.record(1, item.clone(), json!({}));
        for _ in 0..3 {
            assert_eq!(
                pools.choose("web", &live(&[1, 2]), std::slice::from_ref(&item)),
                Some(1)
            );
        }
        assert_eq!(pools.choose("web", &live(&[2]), &[item]), None);
    }

    #[test]
    fn a_member_still_registering_gets_no_calls() {
        let mut pools = HostPools::default();
        joined(&mut pools, 1);
        pools.join(2, "web".into(), false);
        let tool = PoolItem::Tool("lookup".into());
        pools.record(1, tool.clone(), json!({}));
        pools.record(2, tool.clone(), json!({}));
        for _ in 0..4 {
            let picked = pools.choose("web", &live(&[1, 2]), std::slice::from_ref(&tool));
            assert_eq!(picked, Some(1));
            pools.release(1);
        }
    }

    #[test]
    fn a_takeover_replaces_the_pool_only_once_its_agent_is_registered() {
        let mut pools = HostPools::default();
        joined(&mut pools, 1);
        let tool = PoolItem::Tool("lookup".into());
        pools.record(1, tool.clone(), json!({"timeout_ms": 1}));
        pools.join(2, "web".into(), true);
        pools.record(2, tool.clone(), json!({"timeout_ms": 2}));
        let needs = std::slice::from_ref(&tool);
        assert_eq!(pools.choose("web", &live(&[1, 2]), needs), Some(1));
        pools.record(2, PoolItem::Template("shop".into()), json!({"v": 2}));
        assert_eq!(pools.choose("web", &live(&[1, 2]), needs), Some(2));
        assert_eq!(pools.choose("web", &live(&[1]), needs), None);
    }

    #[test]
    fn interleaved_hook_and_tool_calls_each_take_turns_across_members() {
        let mut pools = HostPools::default();
        for cid in 1..=4 {
            joined(&mut pools, cid);
        }
        let all = live(&[1, 2, 3, 4]);
        let tool = [PoolItem::Tool("work".into())];
        let mut tools: BTreeMap<u64, usize> = BTreeMap::new();
        for _ in 0..40 {
            let hook = pools.choose("web", &all, &[PoolItem::Hooks]).unwrap();
            pools.release(hook);
            let picked = pools.choose("web", &all, &tool).unwrap();
            pools.release(picked);
            *tools.entry(picked).or_default() += 1;
        }
        assert!(tools.values().all(|&n| n == 10), "{tools:?}");
    }

    fn joined(pools: &mut HostPools, cid: u64) {
        pools.join(cid, "web".into(), false);
        pools.record(cid, PoolItem::Template("shop".into()), json!({}));
    }
}
