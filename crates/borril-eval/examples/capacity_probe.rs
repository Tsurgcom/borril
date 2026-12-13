use borril_kernel::{InstanceId, StopReason, TokenUsage, TurnOutcome};
use borril_providers::{ProviderEvent, ScriptedProvider};
use borril_runtime::{AgentDef, BorrilRuntime};
use futures::{StreamExt, stream};
use serde_json::json;
use std::{env, error::Error, fs, path::PathBuf, sync::Arc, time::Instant};

const TEMPLATE: &str = "capacity-probe";
const REPLY: &str = "probe completed";

#[tokio::main]
async fn main() -> Result<(), Box<dyn Error>> {
    let args: Vec<_> = env::args_os().skip(1).collect();
    let [turns, width, directory] = args.as_slice() else {
        return Err("usage: capacity_probe TURNS CONCURRENCY NEW_OUTPUT_DIRECTORY".into());
    };
    let turns: usize = turns.to_str().ok_or("invalid turn count")?.parse()?;
    let width: usize = width.to_str().ok_or("invalid concurrency")?.parse()?;
    if turns == 0 || width == 0 || width > turns {
        return Err("expected 1 <= CONCURRENCY <= TURNS".into());
    }
    let directory = PathBuf::from(directory);
    fs::create_dir(&directory)?;
    let db = directory.join("capacity.sqlite3");
    let script = vec![
        ProviderEvent::TextDelta(REPLY.into()),
        ProviderEvent::Completed {
            stop_reason: StopReason::EndTurn,
            usage: TokenUsage::default(),
        },
    ];
    let runtime = BorrilRuntime::builder()
        .sqlite_file(&db)
        .provider(Arc::new(ScriptedProvider::new(
            "probe",
            vec![script; turns],
        )))
        .agent(AgentDef::new(TEMPLATE).model("probe/scripted"))
        .build()
        .await?;

    let started = Instant::now();
    let results = stream::iter(0..turns)
        .map(|index| {
            let session = runtime.session(TEMPLATE, index.to_string());
            async move {
                let started = Instant::now();
                let result = session.run("Run the scripted capacity probe.").await?;
                if !matches!(result.outcome, TurnOutcome::Completed { .. }) || result.text != REPLY
                {
                    return Err(
                        format!("unexpected result for instance {index}: {result:?}").into(),
                    );
                }
                Ok::<_, Box<dyn Error>>(started.elapsed())
            }
        })
        .buffer_unordered(width)
        .collect::<Vec<_>>()
        .await;
    let elapsed = started.elapsed();
    runtime.shutdown().await;
    drop(runtime);

    let mut latencies = results.into_iter().collect::<Result<Vec<_>, _>>()?;
    latencies.sort_unstable();
    let percentile_ms = |numerator: usize| {
        let index = ((latencies.len() as u128 * numerator as u128).div_ceil(100) - 1) as usize;
        latencies[index].as_secs_f64() * 1_000.0
    };

    let recheck_started = Instant::now();
    let reopened = BorrilRuntime::builder().sqlite_file(&db).build().await?;
    for index in 0..turns {
        let id = InstanceId::new(TEMPLATE, index.to_string());
        let info = reopened
            .inspect(&id)
            .await?
            .ok_or_else(|| format!("missing instance {id:?}"))?;
        if info.latest_event_seq == 0 || info.mailbox_claimed != 0 || info.mailbox_queued != 0 {
            return Err(format!("unexpected persisted state for {id:?}: {info:?}").into());
        }
    }
    let recheck_elapsed = recheck_started.elapsed();
    reopened.shutdown().await;

    println!(
        "{}",
        serde_json::to_string_pretty(&json!({
            "workload": "scripted_no_tool_turn_per_new_instance",
            "concurrency": width,
            "verified_turns": turns,
            "elapsed_ms": elapsed.as_secs_f64() * 1_000.0,
            "turns_per_second": turns as f64 / elapsed.as_secs_f64(),
            "turn_latency_p50_ms": percentile_ms(50),
            "turn_latency_p95_ms": percentile_ms(95),
            "turn_latency_p99_ms": percentile_ms(99),
            "reopened_instances_verified": turns,
            "reopen_and_verify_ms": recheck_elapsed.as_secs_f64() * 1_000.0,
        }))?
    );
    Ok(())
}
