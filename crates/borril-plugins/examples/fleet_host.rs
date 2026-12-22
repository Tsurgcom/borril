//! One process serving a fleet of sandboxed agents against `sim_model`, for capacity tests.
//!
//! Every simulated user owns a session with its own bubblewrap workspace, sends a message, waits
//! for the answer, thinks, and sends the next one. Prints one JSON line of results.
//! `--fill-turns` first builds up a history of `--fill-tokens` per turn, `--window` raises the
//! context window so that it is not compacted, and `--resend-history 1` sends all of it with
//! every model call.
//!
//! ```sh
//! cargo run --release -p borril-plugins --example fleet_host -- \
//!     --agents 1000 --seconds 60 --think-s 0 --dir ./fleet --base-url http://127.0.0.1:8100/v1
//! ```

use borril_kernel::BudgetPolicy;
use borril_plugins::SandboxPlugin;
use borril_providers::{OpenAiResponsesConfig, OpenAiResponsesProvider};
use borril_runtime::prelude::*;
use serde_json::json;
use std::collections::{BTreeMap, HashMap};
use std::fs::File;
use std::io::Write;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const INSTRUCTIONS: &str = "You are a careful software engineer working in a private workspace. \
    Use the shell to inspect and change files, then answer briefly.";
const MESSAGE: &str = "Add the notes file, list the open todos in it and check the total.";

struct Plan {
    seconds: f64,
    think_s: f64,
    fill_turns: u64,
    fill_message: String,
    turns_log: Option<Mutex<File>>,
}

fn epoch_ms() -> f64 {
    let since = SystemTime::now().duration_since(UNIX_EPOCH);
    since.map_or(0.0, |since| since.as_secs_f64() * 1000.0)
}

#[derive(Default)]
struct Tally {
    latencies_ms: Vec<f64>,
    tool_calls: u64,
    failures: BTreeMap<String, u64>,
}

fn exponential(mean: f64, seed: u64) -> Duration {
    let mut z = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15);
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z ^= z >> 27;
    let unit = (z >> 11) as f64 / (1u64 << 53) as f64;
    Duration::from_secs_f64(-mean * (1.0 - unit).max(1e-9).ln())
}

fn percentile(sorted: &[f64], share: f64) -> f64 {
    let index = (sorted.len() as f64 * share) as usize;
    sorted
        .get(index.min(sorted.len().saturating_sub(1)))
        .copied()
        .unwrap_or(0.0)
        .round()
}

async fn user(
    runtime: BorrilRuntime,
    n: u64,
    start_after: Duration,
    mut until: Instant,
    plan: Arc<Plan>,
    tally: Arc<Mutex<Tally>>,
) {
    let session = runtime.session("coder", format!("user-{n}"));
    tokio::time::sleep(start_after).await;
    let mut round = 0;
    while round < plan.fill_turns || Instant::now() < until {
        let fill = round < plan.fill_turns;
        let sent = Instant::now();
        let sent_ms = epoch_ms();
        let mut failure = None;
        let mut calls = 0;
        match session
            .send(if fill { &plan.fill_message } else { MESSAGE })
            .await
        {
            Ok(mut turn) => {
                while let Some(event) = turn.next().await {
                    match event {
                        AgentEvent::ToolCallStarted { .. } => calls += 1,
                        AgentEvent::TurnFinished { outcome, .. } => {
                            if !matches!(outcome, TurnOutcome::Completed { .. }) {
                                failure = Some(format!("{outcome:?}"));
                            }
                            break;
                        }
                        _ => {}
                    }
                }
            }
            Err(error) => failure = Some(error.to_string()),
        }
        if let Some(log) = &plan.turns_log {
            let line = json!({
                "agent": n, "turn": round, "fill": fill, "sent_ms": sent_ms,
                "ended_ms": epoch_ms(), "tool_calls": calls, "failure": failure,
            });
            let _ = log
                .lock()
                .unwrap()
                .write_all(format!("{line}\n").as_bytes());
        }
        {
            let mut tally = tally.lock().unwrap();
            tally.tool_calls += calls;
            match failure {
                Some(why) => {
                    let why = why.chars().take(160).collect();
                    *tally.failures.entry(why).or_default() += 1;
                }
                None if fill => {}
                None => tally
                    .latencies_ms
                    .push(sent.elapsed().as_secs_f64() * 1000.0),
            }
        }
        round += 1;
        if round == plan.fill_turns {
            until = Instant::now() + Duration::from_secs_f64(plan.seconds);
        }
        if !fill && plan.think_s > 0.0 {
            let pause = exponential(plan.think_s, n * 1_000_003 + round);
            tokio::time::sleep(pause.min(until.saturating_duration_since(Instant::now()))).await;
        }
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let options: HashMap<&str, &str> = args
        .chunks(2)
        .filter_map(|pair| Some((pair[0].trim_start_matches("--"), pair.get(1)?.as_str())))
        .collect();
    let number = |name: &str, default: f64| {
        options
            .get(name)
            .map_or(default, |value| value.parse().expect("a number"))
    };
    let agents = number("agents", 100.0) as u64;
    let seconds = number("seconds", 60.0);
    let think_s = number("think-s", 0.0);
    let ramp_s = number("ramp-s", 5.0);
    let idle_evict = Duration::from_secs_f64(number("idle-evict-s", 30.0));
    let dir = PathBuf::from(options.get("dir").copied().unwrap_or("./fleet"));
    std::fs::create_dir_all(&dir)?;
    let dir = dir.canonicalize()?;

    let mut model = OpenAiResponsesConfig::new("sk-simulated");
    model.stateful_continuation = number("resend-history", 0.0) == 0.0;
    model.base_url = options
        .get("base-url")
        .copied()
        .unwrap_or("http://127.0.0.1:8100/v1")
        .to_string();
    let window = number("window", 0.0) as u32;
    let mut budget = BudgetPolicy {
        idle_evict_ms: idle_evict.as_millis() as u64,
        ..BudgetPolicy::default()
    };
    if window > 0 {
        budget.max_context_tokens = window;
        budget.compact_at_tokens = None;
    }
    let runtime = BorrilRuntime::builder()
        .sqlite_file(dir.join("fleet.db"))
        .provider(Arc::new(OpenAiResponsesProvider::new(model)))
        .plugin(SandboxPlugin::new(dir.join("workspaces")))
        .agent(
            AgentDef::new("coder")
                .model("openai/gpt-5.5")
                .instructions(INSTRUCTIONS)
                .plugin("sandbox")
                .budget_policy(budget),
        )
        .build()
        .await?;

    runtime.set_template_permission_mode("coder", PermissionMode::AllowAll)?;

    let plan = Arc::new(Plan {
        seconds,
        think_s,
        fill_turns: number("fill-turns", 0.0) as u64,
        fill_message: format!(
            "Write {} tokens of notes.",
            number("fill-tokens", 25_000.0) as u64
        ),
        turns_log: options
            .get("turns-log")
            .map(|path| File::create(path).map(Mutex::new))
            .transpose()?,
    });
    let tally = Arc::new(Mutex::new(Tally::default()));
    let started = Instant::now();
    let until = started + Duration::from_secs_f64(seconds);
    let users: Vec<_> = (0..agents)
        .map(|n| {
            let start_after = Duration::from_secs_f64(ramp_s * n as f64 / agents as f64);
            tokio::spawn(user(
                runtime.clone(),
                n,
                start_after,
                until,
                plan.clone(),
                tally.clone(),
            ))
        })
        .collect();
    let mut most_resident = 0;
    let mut waiting = Box::pin(futures::future::join_all(users));
    loop {
        tokio::select! {
            _ = &mut waiting => break,
            () = tokio::time::sleep(Duration::from_millis(500)) => {
                most_resident = most_resident.max(runtime.resident_count().await);
            }
        }
    }
    let elapsed = started.elapsed().as_secs_f64();
    let mut tally = std::mem::take(&mut *tally.lock().unwrap());
    tally.latencies_ms.sort_by(f64::total_cmp);
    println!(
        "{}",
        json!({
            "agents": agents,
            "think_s": think_s,
            "elapsed_s": elapsed.round(),
            "turns": tally.latencies_ms.len(),
            "turns_per_s": (tally.latencies_ms.len() as f64 / elapsed * 10.0).round() / 10.0,
            "tool_calls": tally.tool_calls,
            "failures": tally.failures,
            "turn_ms": {
                "p50": percentile(&tally.latencies_ms, 0.50),
                "p95": percentile(&tally.latencies_ms, 0.95),
                "p99": percentile(&tally.latencies_ms, 0.99),
            },
            "most_resident": most_resident,
        })
    );
    runtime.shutdown().await;
    Ok(())
}
