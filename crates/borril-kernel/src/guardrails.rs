use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, VecDeque};

struct Fnv1a64(u64);

impl Fnv1a64 {
    const OFFSET: u64 = 0xcbf29ce484222325;
    const PRIME: u64 = 0x100000001b3;

    fn new() -> Self {
        Self(Self::OFFSET)
    }

    fn write_bytes(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.0 ^= b as u64;
            self.0 = self.0.wrapping_mul(Self::PRIME);
        }
    }

    fn write_u8(&mut self, b: u8) {
        self.write_bytes(&[b]);
    }

    fn write_len(&mut self, len: usize) {
        self.write_bytes(&(len as u64).to_le_bytes());
    }

    fn finish(self) -> u64 {
        self.0
    }
}

const VOLATILE_REPLAY_KEYS: &[&str] = &[
    "id",
    "uuid",
    "request_id",
    "call_id",
    "timestamp",
    "created_at",
    "updated_at",
    "url",
];

fn hash_json_into(hasher: &mut Fnv1a64, val: &Value, strip_volatile: bool) {
    match val {
        Value::Null => hasher.write_u8(0),
        Value::Bool(b) => {
            hasher.write_u8(1);
            hasher.write_u8(u8::from(*b));
        }
        Value::Number(n) => {
            hasher.write_u8(2);
            let s = n.to_string();
            hasher.write_len(s.len());
            hasher.write_bytes(s.as_bytes());
        }
        Value::String(s) => {
            hasher.write_u8(3);
            hasher.write_len(s.len());
            hasher.write_bytes(s.as_bytes());
        }
        Value::Array(arr) => {
            hasher.write_u8(4);
            hasher.write_len(arr.len());
            for item in arr {
                hash_json_into(hasher, item, strip_volatile);
            }
        }
        Value::Object(map) => {
            hasher.write_u8(5);
            let mut keys: Vec<(&String, &Value)> = map
                .iter()
                .filter(|(k, _)| !strip_volatile || !VOLATILE_REPLAY_KEYS.contains(&k.as_str()))
                .collect();
            keys.sort_unstable_by_key(|(a, _)| *a);
            hasher.write_len(keys.len());
            for (k, v) in keys {
                hasher.write_len(k.len());
                hasher.write_bytes(k.as_bytes());
                hash_json_into(hasher, v, strip_volatile);
            }
        }
    }
}

pub fn hash_tool_call(tool_name: &str, args: &Value) -> u64 {
    let mut h = Fnv1a64::new();
    h.write_len(tool_name.len());
    h.write_bytes(tool_name.as_bytes());
    hash_json_into(&mut h, args, false);
    h.finish()
}

pub fn hash_tool_result(result: &Value, strip_volatile: bool) -> u64 {
    let mut h = Fnv1a64::new();
    hash_json_into(&mut h, result, strip_volatile);
    h.finish()
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GuardrailConfig {
    pub failure_warn_threshold: u32,
    pub failure_refuse_threshold: u32,
    pub replay_warn_threshold: u32,
    pub replay_halt_threshold: u32,
    pub cycle_window_len: usize,
    pub stub_repeat_min_bytes: usize,
}

impl Default for GuardrailConfig {
    fn default() -> Self {
        Self {
            failure_warn_threshold: 2,
            failure_refuse_threshold: 4,
            replay_warn_threshold: 2,
            replay_halt_threshold: 4,
            cycle_window_len: 32,
            stub_repeat_min_bytes: 512,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PreExecVerdict {
    Allow,
    RefuseAndSteer(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ResultStubDecision {
    KeepFull,
    StubWithReference { prior_call_id: String },
}

#[derive(Clone, Debug)]
pub struct OutcomeObservation<'a> {
    pub call_id: &'a str,
    pub tool_name: &'a str,
    pub args: &'a Value,
    pub is_mutating: bool,
    pub is_error: bool,
    pub result_value: &'a Value,
    pub raw_byte_len: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OutcomeReport {
    pub stub: ResultStubDecision,
    pub advisory: Option<String>,
    pub halt_reason: Option<String>,
}

fn combine_hashes(a: u64, b: u64) -> u64 {
    let mut h = Fnv1a64::new();
    h.write_bytes(&a.to_le_bytes());
    h.write_bytes(&b.to_le_bytes());
    h.finish()
}

fn extract_target(args: &Value) -> Option<String> {
    let map = args.as_object()?;
    for key in ["path", "file", "url", "background_id", "artifact_id"] {
        if let Some(val) = map.get(key).and_then(Value::as_str) {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.chars().take(120).collect());
            }
        }
    }
    None
}

fn extract_error_text(result: &Value) -> String {
    match result {
        Value::String(s) => s.clone(),
        Value::Object(map) => map
            .get("error")
            .and_then(Value::as_str)
            .map(ToString::to_string)
            .unwrap_or_else(|| result.to_string()),
        other => other.to_string(),
    }
}

fn error_snippet(raw: &str) -> String {
    let line = raw
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or(raw.trim());
    let mut out: String = line.chars().take(120).collect();
    if line.chars().count() > 120 {
        out.push_str("...");
    }
    out
}

fn normalize_error_signature(raw: &str) -> String {
    let line = raw
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or(raw.trim());
    let mut out = String::with_capacity(line.len().min(160));
    let mut in_quote: Option<char> = None;
    let mut prev_digit = false;
    let mut prev_space = false;
    for ch in line.chars().take(200) {
        if let Some(q) = in_quote {
            if ch == q {
                in_quote = None;
            }
            continue;
        }
        if ch == '"' || ch == '\'' {
            in_quote = Some(ch);
            out.push_str("\"\"");
            prev_digit = false;
            prev_space = false;
            continue;
        }
        if ch.is_ascii_digit() {
            if !prev_digit {
                out.push('#');
                prev_digit = true;
                prev_space = false;
            }
            continue;
        }
        prev_digit = false;
        if ch.is_whitespace() {
            if !prev_space && !out.is_empty() {
                out.push(' ');
                prev_space = true;
            }
            continue;
        }
        prev_space = false;
        for lc in ch.to_lowercase() {
            out.push(lc);
        }
        if out.len() >= 160 {
            break;
        }
    }
    out.trim_end().to_string()
}

fn hash_str(s: &str) -> u64 {
    let mut h = Fnv1a64::new();
    h.write_len(s.len());
    h.write_bytes(s.as_bytes());
    h.finish()
}

fn hash_tool_target(tool_name: &str, target: Option<&str>) -> u64 {
    let mut h = Fnv1a64::new();
    h.write_len(tool_name.len());
    h.write_bytes(tool_name.as_bytes());
    if let Some(t) = target {
        h.write_u8(1);
        h.write_len(t.len());
        h.write_bytes(t.as_bytes());
    } else {
        h.write_u8(0);
    }
    h.finish()
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct SemanticStreak {
    error_sig_hash: u64,
    count: u32,
    snippet: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    target: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GuardrailState {
    pub config: GuardrailConfig,
    #[serde(default)]
    exact_failure_streaks: BTreeMap<u64, u32>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    semantic_failure_streaks: BTreeMap<u64, SemanticStreak>,
    #[serde(default)]
    replay_streak: Option<(u64, u32)>,
    #[serde(default)]
    seen_exact_results: BTreeMap<u64, String>,
    #[serde(default)]
    recent_calls: VecDeque<u64>,
}

impl GuardrailState {
    pub fn check_pre_exec(&self, tool_name: &str, args: &Value) -> PreExecVerdict {
        let call_hash = hash_tool_call(tool_name, args);
        let streak = self
            .exact_failure_streaks
            .get(&call_hash)
            .copied()
            .unwrap_or(0);
        if streak >= self.config.failure_refuse_threshold {
            return PreExecVerdict::RefuseAndSteer(format!(
                "Guardrail refused repeated failing call to '{tool_name}' ({streak} identical failures). Try different arguments or a different strategy."
            ));
        }
        let target = extract_target(args);
        let target_key = hash_tool_target(tool_name, target.as_deref());
        if let Some(semantic) = self.semantic_failure_streaks.get(&target_key)
            && semantic.count >= self.config.failure_refuse_threshold
        {
            let target_desc = match target.as_deref() {
                Some(t) => format!(" on '{t}'"),
                None => String::new(),
            };
            return PreExecVerdict::RefuseAndSteer(format!(
                "Guardrail refused repeated failing call to '{tool_name}'{target_desc} ({} consecutive failures with the same error: {}). Re-read the target or switch to a different tool or strategy before retrying.",
                semantic.count, semantic.snippet
            ));
        }
        PreExecVerdict::Allow
    }

    pub fn record_outcome(&mut self, obs: OutcomeObservation<'_>) -> OutcomeReport {
        let call_hash = hash_tool_call(obs.tool_name, obs.args);
        let target = extract_target(obs.args);
        let target_key = hash_tool_target(obs.tool_name, target.as_deref());

        let mut advisory: Option<String> = None;
        let mut halt_reason: Option<String> = None;
        let mut stub = ResultStubDecision::KeepFull;

        if obs.is_error {
            self.replay_streak = None;
            let entry = self.exact_failure_streaks.entry(call_hash).or_insert(0);
            *entry += 1;
            let exact_count = *entry;

            let err_raw = extract_error_text(obs.result_value);
            let sig = normalize_error_signature(&err_raw);
            let sig_hash = hash_str(&sig);
            let snippet = error_snippet(&err_raw);

            let semantic_count = match self.semantic_failure_streaks.get_mut(&target_key) {
                Some(streak) if streak.error_sig_hash == sig_hash => {
                    streak.count += 1;
                    streak.snippet = snippet.clone();
                    streak.count
                }
                _ => {
                    self.semantic_failure_streaks.insert(
                        target_key,
                        SemanticStreak {
                            error_sig_hash: sig_hash,
                            count: 1,
                            snippet: snippet.clone(),
                            target: target.clone(),
                        },
                    );
                    1
                }
            };

            let target_desc = match target.as_deref() {
                Some(t) => format!(" on '{t}'"),
                None => String::new(),
            };
            if exact_count == self.config.failure_warn_threshold {
                advisory = Some(format!(
                    "Tool '{}' failed {} times with identical arguments; inspect the error before retrying.",
                    obs.tool_name, exact_count
                ));
            } else if semantic_count == self.config.failure_warn_threshold {
                advisory = Some(format!(
                    "Tool '{}' failed {} times{} with the same error ({}); tweaking argument values will not resolve this—inspect the error and change approach.",
                    obs.tool_name, semantic_count, target_desc, snippet
                ));
            } else if semantic_count >= self.config.failure_refuse_threshold.saturating_sub(1) {
                advisory = Some(format!(
                    "Repeated semantic failure: '{}' has failed {} times{} with the same error ({}). Stop retrying minor variations; re-read the target or switch to a different tool or strategy.",
                    obs.tool_name, semantic_count, target_desc, snippet
                ));
            }
        } else {
            if obs.is_mutating {
                self.exact_failure_streaks.clear();
                self.semantic_failure_streaks.clear();
            } else {
                self.exact_failure_streaks.remove(&call_hash);
                self.semantic_failure_streaks.remove(&target_key);
                if let Some(ref t) = target {
                    self.semantic_failure_streaks
                        .retain(|_, s| s.target.as_deref() != Some(t.as_str()));
                }
            }

            let exact_res_hash = hash_tool_result(obs.result_value, false);
            if obs.raw_byte_len >= self.config.stub_repeat_min_bytes {
                let key = combine_hashes(call_hash, exact_res_hash);
                if let Some(prior_id) = self.seen_exact_results.get(&key) {
                    stub = ResultStubDecision::StubWithReference {
                        prior_call_id: prior_id.clone(),
                    };
                } else {
                    self.seen_exact_results.insert(key, obs.call_id.to_string());
                }
            }

            if obs.is_mutating {
                let key = combine_hashes(call_hash, hash_tool_result(obs.result_value, true));
                let count = match self.replay_streak {
                    Some((prev, n)) if prev == key => n + 1,
                    _ => 1,
                };
                self.replay_streak = Some((key, count));
                if count >= self.config.replay_halt_threshold {
                    halt_reason = Some(format!(
                        "Detected {count} consecutive identical outcomes for mutating tool '{}' (volatile IDs stripped); halting loop.",
                        obs.tool_name
                    ));
                } else if count == self.config.replay_warn_threshold {
                    advisory = Some(format!(
                        "Tool '{}' produced the same effective result {count} times in a row; avoid redundant replays.",
                        obs.tool_name
                    ));
                }
            }
        }

        OutcomeReport {
            stub,
            advisory,
            halt_reason,
        }
    }

    pub fn record_batch_calls<'a>(
        &mut self,
        calls: impl IntoIterator<Item = (&'a str, &'a Value)>,
    ) {
        for (name, args) in calls {
            let h = hash_tool_call(name, args);
            if self.recent_calls.len() >= self.config.cycle_window_len.max(1) {
                self.recent_calls.pop_front();
            }
            self.recent_calls.push_back(h);
        }
    }

    pub fn evaluate_cycles(&self) -> Option<String> {
        let len = self.recent_calls.len();
        for period in 2..=4 {
            let needed = period * 3;
            if len < needed {
                continue;
            }
            let start = len - needed;
            if (1..period).all(|i| self.recent_calls[start + i] == self.recent_calls[start]) {
                continue;
            }
            let mut matches = true;
            for i in 0..period {
                let base = self.recent_calls[start + i];
                if self.recent_calls[start + period + i] != base
                    || self.recent_calls[start + 2 * period + i] != base
                {
                    matches = false;
                    break;
                }
            }
            if matches {
                return Some(format!(
                    "Detected repeating period-{period} tool call cycle (3 consecutive iterations); halting loop."
                ));
            }
        }
        None
    }
}
