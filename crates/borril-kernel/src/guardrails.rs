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

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GuardrailState {
    pub config: GuardrailConfig,
    #[serde(default)]
    exact_failure_streaks: BTreeMap<u64, u32>,
    #[serde(default)]
    replay_streak: Option<(u64, u32)>,
    #[serde(default)]
    seen_exact_results: BTreeMap<u64, String>,
    #[serde(default)]
    recent_calls: VecDeque<u64>,
}

impl GuardrailState {
    pub fn with_config(config: GuardrailConfig) -> Self {
        Self {
            config,
            ..Default::default()
        }
    }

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
        PreExecVerdict::Allow
    }

    pub fn record_outcome(&mut self, obs: OutcomeObservation<'_>) -> OutcomeReport {
        let call_hash = hash_tool_call(obs.tool_name, obs.args);

        let mut advisory: Option<String> = None;
        let mut halt_reason: Option<String> = None;
        let mut stub = ResultStubDecision::KeepFull;

        if obs.is_error {
            self.replay_streak = None;
            let entry = self.exact_failure_streaks.entry(call_hash).or_insert(0);
            *entry += 1;
            if *entry == self.config.failure_warn_threshold {
                advisory = Some(format!(
                    "Tool '{}' failed {} times with identical arguments; inspect the error before retrying.",
                    obs.tool_name, *entry
                ));
            }
        } else {
            if obs.is_mutating {
                self.exact_failure_streaks.clear();
            } else {
                self.exact_failure_streaks.remove(&call_hash);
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
