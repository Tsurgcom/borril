use borril_kernel::{BudgetPolicy, InstanceId, StopReason, TokenUsage, TurnOutcome};
use borril_providers::{ProviderEvent, ScriptedProvider};
use borril_runtime::{AgentDef, AgentEvent, BorrilRuntime, SqliteSynchronous, tool_fn};
use futures::{StreamExt, stream};
use serde_json::{Value, json};
use std::error::Error;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use std::{env, fs};

type Res<T> = Result<T, Box<dyn Error>>;

const RSS_SOFT_LIMIT_KB: u64 = 2_500 * 1024;
const RSS_HARD_LIMIT_KB: u64 = 2_800 * 1024;
const MIN_AVAILABLE_MB: u64 = 2_000;
const MIN_DISK_FREE_MB: u64 = 3_000;
const TOKEN: &str = "word ";
const INPUT: &str = "Run the scripted scale probe and report back.";

static ABORT: AtomicBool = AtomicBool::new(false);
static PEAK_RSS_KB: AtomicU64 = AtomicU64::new(0);
static SCRATCH_ROOT: OnceLock<PathBuf> = OnceLock::new();
static START: OnceLock<Instant> = OnceLock::new();
static CLK_TCK: OnceLock<f64> = OnceLock::new();

struct Scratch(PathBuf);

impl Scratch {
    fn new(name: &str) -> Res<Self> {
        let dir = SCRATCH_ROOT.get().ok_or("scratch root unset")?.join(name);
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir)?;
        Ok(Self(dir))
    }

    fn db(&self) -> PathBuf {
        self.0.join("borril.sqlite3")
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[derive(Clone, Copy, Debug, Default)]
struct Snap {
    wchar: u64,
    write_bytes: u64,
    cpu_ms: f64,
    rss_kb: u64,
    secs: f64,
}

impl Snap {
    fn take() -> Self {
        let io = fs::read_to_string("/proc/self/io").unwrap_or_default();
        let field = |name: &str| {
            io.lines()
                .find_map(|l| l.strip_prefix(name))
                .and_then(|v| v.trim().parse::<u64>().ok())
                .unwrap_or(0)
        };
        Self {
            wchar: field("wchar:"),
            write_bytes: field("write_bytes:"),
            cpu_ms: proc_cpu_ms("/proc/self/stat"),
            rss_kb: status_kb("VmRSS:"),
            secs: START.get_or_init(Instant::now).elapsed().as_secs_f64(),
        }
    }
}

fn round(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

fn mb(kb: u64) -> f64 {
    round(kb as f64 / 1024.0)
}

fn status_kb(key: &str) -> u64 {
    fs::read_to_string("/proc/self/status")
        .unwrap_or_default()
        .lines()
        .find_map(|l| l.strip_prefix(key))
        .and_then(|v| v.trim().trim_end_matches("kB").trim().parse().ok())
        .unwrap_or(0)
}

fn proc_cpu_ms(path: &str) -> f64 {
    let stat = fs::read_to_string(path).unwrap_or_default();
    let after = stat.rsplit_once(')').map(|(_, r)| r).unwrap_or("");
    let fields: Vec<&str> = after.split_whitespace().collect();
    let ticks = |i: usize| {
        fields
            .get(i)
            .and_then(|v| v.parse::<f64>().ok())
            .unwrap_or(0.0)
    };
    let hz = *CLK_TCK.get_or_init(|| {
        Command::new("getconf")
            .arg("CLK_TCK")
            .output()
            .ok()
            .and_then(|o| String::from_utf8(o.stdout).ok())
            .and_then(|s| s.trim().parse().ok())
            .unwrap_or(100.0)
    });
    (ticks(11) + ticks(12)) * 1000.0 / hz
}

fn mem_available_mb() -> u64 {
    fs::read_to_string("/proc/meminfo")
        .unwrap_or_default()
        .lines()
        .find_map(|l| l.strip_prefix("MemAvailable:"))
        .and_then(|v| v.trim().trim_end_matches("kB").trim().parse::<u64>().ok())
        .map(|kb| kb / 1024)
        .unwrap_or(0)
}

fn disk_free_mb(path: &Path) -> u64 {
    Command::new("df")
        .args(["-BM", "--output=avail"])
        .arg(path)
        .output()
        .ok()
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .and_then(|s| {
            s.lines()
                .last()
                .map(|l| l.trim().trim_end_matches('M').to_string())
        })
        .and_then(|s| s.parse().ok())
        .unwrap_or(0)
}

fn file_len(path: &Path) -> u64 {
    fs::metadata(path).map(|m| m.len()).unwrap_or(0)
}

fn store_files(db: &Path) -> Value {
    let wal = PathBuf::from(format!("{}-wal", db.display()));
    json!({ "db_bytes": file_len(db), "wal_bytes": file_len(&wal) })
}

fn preflight(tier: &str, estimated_mb: u64) -> Option<String> {
    let root = SCRATCH_ROOT.get()?;
    let available = mem_available_mb();
    let free = disk_free_mb(root);
    if available < MIN_AVAILABLE_MB {
        return Some(format!("{tier}: skipped, {available} MB RAM available"));
    }
    if free < MIN_DISK_FREE_MB + estimated_mb {
        return Some(format!(
            "{tier}: skipped, {free} MB disk free for an estimated {estimated_mb} MB"
        ));
    }
    None
}

fn reset_peak_rss() {
    let _ = fs::write("/proc/self/clear_refs", "5");
    PEAK_RSS_KB.store(status_kb("VmRSS:"), Ordering::SeqCst);
}

fn start_watchdog() {
    std::thread::spawn(|| {
        loop {
            let rss = status_kb("VmRSS:");
            PEAK_RSS_KB.fetch_max(rss, Ordering::SeqCst);
            if rss > RSS_SOFT_LIMIT_KB {
                ABORT.store(true, Ordering::SeqCst);
            }
            if rss > RSS_HARD_LIMIT_KB {
                if let Some(root) = SCRATCH_ROOT.get() {
                    let _ = fs::remove_dir_all(root);
                }
                eprintln!("scale_sweep: RSS {} MB over the hard limit", rss / 1024);
                std::process::exit(3);
            }
            std::thread::sleep(Duration::from_millis(250));
        }
    });
}

fn reply(tokens: usize) -> Vec<ProviderEvent> {
    let mut events: Vec<ProviderEvent> = (0..tokens)
        .map(|_| ProviderEvent::TextDelta(TOKEN.into()))
        .collect();
    events.push(ProviderEvent::Completed {
        stop_reason: StopReason::EndTurn,
        usage: TokenUsage {
            output_tokens: tokens as u32,
            ..Default::default()
        },
    });
    events
}

fn work_call(bytes: usize, ticks: usize) -> Vec<ProviderEvent> {
    ScriptedProvider::tool_calls([("work", json!({ "bytes": bytes, "ticks": ticks }))])
}

fn work_tool() -> impl borril_runtime::Tool {
    tool_fn(
        "work",
        |args: Value, cx: borril_runtime::ToolCx| async move {
            let bytes = args["bytes"].as_u64().unwrap_or(0) as usize;
            let ticks = args["ticks"].as_u64().unwrap_or(0);
            for tick in 0..ticks {
                cx.progress.send_text(format!("tick {tick}"));
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
            Ok("x".repeat(bytes))
        },
    )
}

fn percentile(sorted: &[f64], p: usize) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let index = (sorted.len() * p).div_ceil(100).clamp(1, sorted.len()) - 1;
    round(sorted[index])
}

struct TurnTiming {
    queue_ms: f64,
    total_ms: f64,
}

async fn drive_turn(rt: &BorrilRuntime, template: &str, key: String) -> Res<TurnTiming> {
    let sent = Instant::now();
    let mut turn = rt.session(template, key.clone()).send(INPUT).await?;
    let mut queue_ms = None;
    let mut completed = false;
    while let Some(event) = turn.next().await {
        if matches!(event, AgentEvent::TurnStarted { .. }) && queue_ms.is_none() {
            queue_ms = Some(sent.elapsed().as_secs_f64() * 1000.0);
        }
        if let AgentEvent::TurnFinished { outcome, .. } = &event {
            completed = matches!(outcome, TurnOutcome::Completed { .. });
            break;
        }
    }
    if !completed {
        return Err(format!("turn for {template}:{key} did not complete").into());
    }
    let total_ms = sent.elapsed().as_secs_f64() * 1000.0;
    Ok(TurnTiming {
        queue_ms: queue_ms.unwrap_or(total_ms),
        total_ms,
    })
}

async fn runtime(
    db: &Path,
    provider: ScriptedProvider,
    agent: AgentDef,
    lease: Duration,
    sync: SqliteSynchronous,
) -> Res<BorrilRuntime> {
    Ok(BorrilRuntime::builder()
        .sqlite_file(db)
        .sqlite_synchronous(sync)
        .lease_duration(lease)
        .idle_compaction_sweep_interval(Duration::from_secs(1))
        .schedule_sweep_interval(Duration::from_secs(1))
        .provider(Arc::new(provider))
        .agent(agent)
        .build()
        .await?)
}

fn calibrate() -> Res<Value> {
    let scratch = Scratch::new("calibrate")?;
    let path = scratch.0.join("probe.bin");
    let before = Snap::take();
    {
        use std::io::Write;
        let mut file = fs::File::create(&path)?;
        file.write_all(&vec![7u8; 1 << 20])?;
        file.sync_all()?;
    }
    let after = Snap::take();
    let disk = after.write_bytes - before.write_bytes;
    Ok(json!({
        "wrote_bytes": 1u64 << 20,
        "wchar_delta": after.wchar - before.wchar,
        "disk_write_delta": disk,
        "disk_counter_usable": disk >= (1 << 20),
    }))
}

struct WritesTier {
    instances: usize,
    lease: Duration,
    idle_window: Duration,
    waves: usize,
}

fn wave_fit(waves: &[Value], small: &str, large: &str) -> Value {
    let pick = |shape: &str| {
        waves
            .iter()
            .rfind(|w| w["shape"] == shape)
            .map(|w| {
                (
                    w["payload_bytes_per_turn"].as_f64().unwrap_or(0.0),
                    w["wchar_per_turn"].as_f64().unwrap_or(0.0),
                )
            })
            .unwrap_or_default()
    };
    let (pa, wa) = pick(small);
    let (pb, wb) = pick(large);
    let marginal = (wb - wa) / (pb - pa);
    json!({
        "marginal_bytes_per_payload_byte": round(marginal),
        "fixed_bytes_per_turn": round(wa - marginal * pa),
    })
}

async fn writes_tier(cfg: WritesTier) -> Res<Value> {
    let scratch = Scratch::new("writes")?;
    let db = scratch.db();
    let provider = ScriptedProvider::new("probe", vec![])
        .with_token_delay(Duration::from_micros(200))
        .without_recording();
    let agent = AgentDef::new("resident")
        .model("probe/scripted")
        .idle_evict(Duration::from_secs(3600))
        .with_tool(work_tool());
    let rt = runtime(
        &db,
        provider.clone(),
        agent,
        cfg.lease,
        SqliteSynchronous::default(),
    )
    .await?;
    let n = cfg.instances;
    let shapes = [
        ("small", 256usize, 40usize),
        ("large_inline", 16_000, 1_000),
        ("artifact", 40_000, 200),
    ];
    let mut waves = Vec::new();
    for (shape, result_bytes, tokens) in shapes {
        for wave in 0..cfg.waves {
            if ABORT.load(Ordering::SeqCst) {
                return Ok(json!({ "aborted": "rss limit", "waves": waves }));
            }
            for _ in 0..n {
                provider.push_script(work_call(result_bytes, 8));
                provider.push_script(reply(tokens));
            }
            let payload_per_turn = INPUT.len() + 40 + result_bytes + tokens * TOKEN.len();
            let before = Snap::take();
            let files_before = store_files(&db);
            let results = stream::iter(0..n)
                .map(|i| drive_turn(&rt, "resident", format!("r{i}")))
                .buffer_unordered(n)
                .collect::<Vec<_>>()
                .await;
            for r in results {
                r?;
            }
            let after = Snap::take();
            let wchar = after.wchar - before.wchar;
            waves.push(json!({
                "shape": shape,
                "wave": wave,
                "turns": n,
                "payload_bytes_per_turn": payload_per_turn,
                "wchar_per_turn": wchar / n as u64,
                "disk_write_per_turn": (after.write_bytes - before.write_bytes) / n as u64,
                "amplification": round(wchar as f64 / (payload_per_turn * n) as f64),
                "cpu_ms_per_turn": round((after.cpu_ms - before.cpu_ms) / n as f64),
                "files_before": files_before,
                "files_after": store_files(&db),
            }));
        }
    }
    let fit = wave_fit(&waves, "small", "large_inline");

    tokio::time::sleep(Duration::from_secs(2)).await;
    let before = Snap::take();
    let files_before = store_files(&db);
    let mut wal_series = Vec::new();
    let started = Instant::now();
    while started.elapsed() < cfg.idle_window {
        tokio::time::sleep(Duration::from_secs(5).min(cfg.idle_window)).await;
        wal_series.push(store_files(&db)["wal_bytes"].clone());
    }
    let after = Snap::take();
    let secs = after.secs - before.secs;
    let idle = json!({
        "resident_instances": n,
        "window_s": round(secs),
        "lease_s": cfg.lease.as_secs(),
        "wchar_per_s": round((after.wchar - before.wchar) as f64 / secs),
        "wchar_per_instance_per_minute": round(
            (after.wchar - before.wchar) as f64 / secs * 60.0 / n as f64
        ),
        "disk_write_per_s": round((after.write_bytes - before.write_bytes) as f64 / secs),
        "cpu_percent": round((after.cpu_ms - before.cpu_ms) / (secs * 10.0)),
        "files_before": files_before,
        "wal_bytes_every_5s": wal_series,
    });
    rt.shutdown().await;
    Ok(json!({
        "instances": n,
        "waves": waves,
        "fit_small_vs_large": fit,
        "resident_idle": idle,
        "files_after_shutdown": store_files(&db),
    }))
}

async fn seed_idle(db: &Path, ids: usize) -> Res<Value> {
    let provider = ScriptedProvider::new("probe", vec![]).without_recording();
    let agent = AgentDef::new("idle")
        .model("probe/scripted")
        .idle_evict(Duration::from_millis(200));
    let rt = runtime(
        db,
        provider.clone(),
        agent,
        Duration::from_secs(60),
        SqliteSynchronous::Normal,
    )
    .await?;
    let started = Instant::now();
    let chunk = 1_000;
    for base in (0..ids).step_by(chunk) {
        if ABORT.load(Ordering::SeqCst) {
            return Err("rss limit while seeding".into());
        }
        let end = (base + chunk).min(ids);
        for _ in base..end {
            provider.push_script(reply(8));
        }
        let results = stream::iter(base..end)
            .map(|i| drive_turn(&rt, "idle", format!("i{i}")))
            .buffer_unordered(64)
            .collect::<Vec<_>>()
            .await;
        for r in results {
            r?;
        }
    }
    for i in (0..ids).step_by(100) {
        rt.session("idle", format!("i{i}"))
            .schedule_every(Duration::from_secs(86_400), "daily check")
            .await?;
    }
    let seeded_s = started.elapsed().as_secs_f64();
    rt.shutdown().await;
    Ok(json!({
        "ids": ids,
        "seed_s": round(seeded_s),
        "schedules": ids.div_ceil(100),
        "files": store_files(db),
    }))
}

fn idle_probe_subprocess(db: &Path, window_s: u64) -> Res<Value> {
    let out = Command::new(env::current_exe()?)
        .arg("idle-probe")
        .arg(db)
        .arg(window_s.to_string())
        .output()?;
    if !out.status.success() {
        return Err(format!(
            "idle probe failed: {}",
            String::from_utf8_lossy(&out.stderr)
        )
        .into());
    }
    Ok(serde_json::from_slice(&out.stdout)?)
}

async fn idle_probe(db: PathBuf, window_s: u64) -> Res<Value> {
    let baseline = Snap::take();
    let opened = Instant::now();
    let agent = AgentDef::new("idle")
        .model("probe/scripted")
        .idle_evict(Duration::from_millis(200));
    let rt = runtime(
        &db,
        ScriptedProvider::new("probe", vec![]).without_recording(),
        agent,
        Duration::from_secs(60),
        SqliteSynchronous::default(),
    )
    .await?;
    let reopen_ms = opened.elapsed().as_secs_f64() * 1000.0;
    tokio::time::sleep(Duration::from_secs(2)).await;
    let before = Snap::take();
    tokio::time::sleep(Duration::from_secs(window_s)).await;
    let after = Snap::take();
    let secs = after.secs - before.secs;
    let found = rt.inspect(&InstanceId::new("idle", "i0")).await?.is_some();
    rt.shutdown().await;
    Ok(json!({
        "reopen_ms": round(reopen_ms),
        "rss_before_open_mb": mb(baseline.rss_kb),
        "rss_idle_mb": mb(after.rss_kb),
        "idle_window_s": round(secs),
        "idle_cpu_percent": round((after.cpu_ms - before.cpu_ms) / (secs * 10.0)),
        "idle_wchar_per_s": round((after.wchar - before.wchar) as f64 / secs),
        "idle_disk_write_per_s": round((after.write_bytes - before.write_bytes) as f64 / secs),
        "seeded_instance_found": found,
    }))
}

async fn idle_fleet(tiers: &[usize], window_s: u64) -> Res<Value> {
    let empty = Scratch::new("idle-empty")?;
    let empty_probe = idle_probe_subprocess(&empty.db(), window_s)?;
    drop(empty);
    let base = empty_probe["rss_idle_mb"].as_f64().unwrap_or(0.0);
    let mut out = vec![json!({ "ids": 0, "probe": empty_probe })];
    let mut bytes_per_id = 20_000.0f64;
    for &ids in tiers {
        let estimate_mb = (bytes_per_id * ids as f64 * 1.5 / 1_048_576.0) as u64;
        if let Some(reason) = preflight(&format!("idle fleet {ids}"), estimate_mb) {
            out.push(json!({ "ids": ids, "skipped": reason }));
            break;
        }
        let scratch = Scratch::new(&format!("idle-{ids}"))?;
        let seeded = seed_idle(&scratch.db(), ids).await?;
        let files = &seeded["files"];
        let total =
            files["db_bytes"].as_f64().unwrap_or(0.0) + files["wal_bytes"].as_f64().unwrap_or(0.0);
        bytes_per_id = total / ids as f64;
        let probe = idle_probe_subprocess(&scratch.db(), window_s)?;
        let rss = probe["rss_idle_mb"].as_f64().unwrap_or(0.0);
        out.push(json!({
            "ids": ids,
            "seed": seeded,
            "store_bytes_per_id": round(bytes_per_id),
            "probe": probe,
            "rss_kb_per_idle_id": round((rss - base) * 1024.0 / ids as f64),
        }));
    }
    Ok(Value::Array(out))
}

struct ActiveTier {
    turns: usize,
    width: usize,
    tokens: usize,
    token_delay: Duration,
    waves: usize,
    sync: SqliteSynchronous,
}

async fn active_tier(cfg: ActiveTier) -> Res<Value> {
    let scratch = Scratch::new(&format!("active-{}-{}", cfg.turns, cfg.width))?;
    let db = scratch.db();
    let provider = ScriptedProvider::new("probe", vec![])
        .with_token_delay(cfg.token_delay)
        .without_recording();
    let evict = Duration::from_millis(500);
    let agent = AgentDef::new("active")
        .model("probe/scripted")
        .idle_evict(evict);
    let rt = runtime(
        &db,
        provider.clone(),
        agent,
        Duration::from_secs(60),
        cfg.sync,
    )
    .await?;
    tokio::time::sleep(Duration::from_millis(500)).await;
    reset_peak_rss();
    let base = Snap::take();
    let samples: Arc<Mutex<Vec<u64>>> = Arc::default();
    let sampling = Arc::new(AtomicBool::new(true));
    let sampler = {
        let samples = samples.clone();
        let sampling = sampling.clone();
        tokio::spawn(async move {
            while sampling.load(Ordering::SeqCst) {
                samples.lock().unwrap().push(status_kb("VmRSS:"));
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        })
    };
    let per_wave = cfg.turns.div_ceil(cfg.waves);
    let mut timings = Vec::new();
    let mut after_eviction = Vec::new();
    let mut aborted = None;
    let (mut busy_s, mut busy_cpu, mut busy_write) = (0.0, 0.0, 0u64);
    for wave in 0..cfg.waves {
        if ABORT.load(Ordering::SeqCst) {
            aborted = Some("rss limit");
            break;
        }
        for _ in 0..per_wave {
            provider.push_script(reply(cfg.tokens));
        }
        let before = Snap::take();
        let results = stream::iter(0..per_wave)
            .map(|i| drive_turn(&rt, "active", format!("a{wave}-{i}")))
            .buffer_unordered(cfg.width)
            .collect::<Vec<_>>()
            .await;
        let after = Snap::take();
        busy_s += after.secs - before.secs;
        busy_cpu += after.cpu_ms - before.cpu_ms;
        busy_write += after.wchar - before.wchar;
        for r in results {
            timings.push(r?);
        }
        tokio::time::sleep(evict + Duration::from_millis(1_500)).await;
        after_eviction.push(mb(status_kb("VmRSS:")));
    }
    sampling.store(false, Ordering::SeqCst);
    let _ = sampler.await;
    let done = timings.len().max(1);
    let provider_ms = cfg.tokens as f64 * cfg.token_delay.as_secs_f64() * 1000.0;
    let mut queue: Vec<f64> = timings.iter().map(|t| t.queue_ms).collect();
    let mut overhead: Vec<f64> = timings
        .iter()
        .map(|t| (t.total_ms - provider_ms).max(0.0))
        .collect();
    queue.sort_by(f64::total_cmp);
    overhead.sort_by(f64::total_cmp);
    let samples = samples.lock().unwrap().clone();
    let steady = samples.iter().sum::<u64>() / samples.len().max(1) as u64;
    let peak = PEAK_RSS_KB.load(Ordering::SeqCst).max(status_kb("VmHWM:"));
    rt.shutdown().await;
    let growth = match (after_eviction.get(1), after_eviction.last()) {
        (Some(second), Some(last)) if after_eviction.len() > 2 => round(last - second),
        _ => 0.0,
    };
    Ok(json!({
        "turns": timings.len(),
        "width": cfg.width,
        "synchronous": cfg.sync.as_pragma_str(),
        "tokens_per_turn": cfg.tokens,
        "simulated_provider_ms_per_turn": round(provider_ms),
        "aborted": aborted,
        "throughput_turns_per_s": round(timings.len() as f64 / busy_s.max(0.001)),
        "queue_delay_ms": { "p50": percentile(&queue, 50), "p99": percentile(&queue, 99) },
        "runtime_overhead_ms": { "p50": percentile(&overhead, 50), "p99": percentile(&overhead, 99) },
        "rss_mb": {
            "baseline": mb(base.rss_kb),
            "peak": mb(peak),
            "steady": mb(steady),
            "per_resident_instance_kb": round(peak.saturating_sub(base.rss_kb) as f64 / cfg.width as f64),
            "after_eviction_by_wave": after_eviction,
            "growth_wave2_to_last_mb": growth,
        },
        "cpu_ms_per_turn": round(busy_cpu / done as f64),
        "cpu_us_per_token": round(busy_cpu * 1000.0 / (done * cfg.tokens) as f64),
        "wchar_per_turn": busy_write / done as u64,
        "files": store_files(&db),
    }))
}

async fn long_conversation(turns: usize) -> Res<Value> {
    let scratch = Scratch::new("long")?;
    let db = scratch.db();
    let provider = ScriptedProvider::new("probe", vec![]).without_recording();
    let policy = BudgetPolicy {
        max_context_tokens: 12_000,
        compact_reserve_tokens: 2_000,
        compact_keep_recent_tokens: 3_000,
        idle_compaction_min_tokens: None,
        ..BudgetPolicy::default()
    };
    let agent = AgentDef::new("long")
        .model("probe/scripted")
        .budget_policy(policy)
        .idle_evict(Duration::from_secs(3600));
    let rt = runtime(
        &db,
        provider.clone(),
        agent,
        Duration::from_secs(60),
        SqliteSynchronous::default(),
    )
    .await?;
    let id = InstanceId::new("long", "one");
    let mut per_turn: Vec<(f64, u64, u64)> = Vec::new();
    let mut compactions = 0;
    let mut last_checkpoint = 0;
    for _ in 0..turns {
        if ABORT.load(Ordering::SeqCst) {
            break;
        }
        provider.push_script(reply(300));
        provider.push_script(reply(300));
        let before = Snap::take();
        drive_turn(&rt, "long", "one".into()).await?;
        let after = Snap::take();
        let info = rt.inspect(&id).await?.ok_or("long instance missing")?;
        if info.checkpoint_seq != last_checkpoint {
            compactions += 1;
            last_checkpoint = info.checkpoint_seq;
        }
        per_turn.push((
            after.cpu_ms - before.cpu_ms,
            after.wchar - before.wchar,
            after.rss_kb,
        ));
    }
    let info = rt.inspect(&id).await?.ok_or("long instance missing")?;
    rt.shutdown().await;
    let fifth = (per_turn.len() / 5).max(1).min(per_turn.len());
    let avg = |slice: &[(f64, u64, u64)]| {
        let n = slice.len().max(1) as f64;
        (
            round(slice.iter().map(|t| t.0).sum::<f64>() / n),
            round(slice.iter().map(|t| t.1 as f64).sum::<f64>() / n),
            mb(slice.iter().map(|t| t.2).max().unwrap_or(0)),
        )
    };
    let first = avg(&per_turn[..fifth]);
    let last = avg(&per_turn[per_turn.len() - fifth..]);
    let fifths: Vec<Value> = per_turn
        .chunks(fifth)
        .map(|chunk| {
            let (cpu, wchar, rss) = avg(chunk);
            json!({ "cpu_ms_per_turn": cpu, "wchar_per_turn": wchar, "max_rss_mb": rss })
        })
        .collect();
    Ok(json!({
        "turns": per_turn.len(),
        "compactions": compactions,
        "frame_entries": info.frame_entry_count,
        "by_fifth": fifths,
        "cpu_growth_ratio": round(last.0 / first.0.max(0.01)),
        "wchar_growth_ratio": round(last.1 / first.1.max(1.0)),
        "files": store_files(&db),
    }))
}

#[derive(Default)]
struct WireState {
    responses: std::collections::HashMap<u64, Value>,
    started: std::collections::HashMap<String, Instant>,
    finished: std::collections::HashMap<String, (Instant, bool)>,
    closed: bool,
}

struct WireHost {
    stdin: Mutex<std::process::ChildStdin>,
    state: Mutex<WireState>,
    changed: std::sync::Condvar,
    next_id: AtomicU64,
}

impl WireHost {
    fn send(&self, method: &str, params: Value) -> Res<u64> {
        use std::io::Write;
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let body = serde_json::to_vec(
            &json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }),
        )?;
        let mut stdin = self.stdin.lock().unwrap();
        stdin.write_all(&(body.len() as u32).to_be_bytes())?;
        stdin.write_all(&body)?;
        stdin.flush()?;
        Ok(id)
    }

    fn call(&self, method: &str, params: Value) -> Res<Value> {
        let id = self.send(method, params)?;
        let mut state = self.state.lock().unwrap();
        loop {
            if let Some(reply) = state.responses.remove(&id) {
                return match reply.get("error") {
                    Some(error) => Err(format!("{method}: {error}").into()),
                    None => Ok(reply["result"].clone()),
                };
            }
            if state.closed {
                return Err(format!("{method}: daemon closed the connection").into());
            }
            state = self
                .changed
                .wait_timeout(state, Duration::from_secs(1))
                .unwrap()
                .0;
        }
    }

    fn wait_turn(&self, turn_id: &str) -> Res<(Option<Instant>, Instant)> {
        let mut state = self.state.lock().unwrap();
        loop {
            if let Some((done, ok)) = state.finished.remove(turn_id) {
                if !ok {
                    return Err(format!("turn {turn_id} did not complete").into());
                }
                return Ok((state.started.remove(turn_id), done));
            }
            if state.closed {
                return Err("daemon closed the connection".into());
            }
            state = self
                .changed
                .wait_timeout(state, Duration::from_secs(1))
                .unwrap()
                .0;
        }
    }

    fn read_loop(&self, mut stdout: std::process::ChildStdout) {
        use std::io::Read;
        loop {
            let mut len = [0u8; 4];
            if stdout.read_exact(&mut len).is_err() {
                break;
            }
            let mut body = vec![0u8; u32::from_be_bytes(len) as usize];
            if stdout.read_exact(&mut body).is_err() {
                break;
            }
            let Ok(msg) = serde_json::from_slice::<Value>(&body) else {
                continue;
            };
            let now = Instant::now();
            let mut state = self.state.lock().unwrap();
            if let Some(id) = msg.get("id").and_then(Value::as_u64) {
                state.responses.insert(id, msg);
            } else if let Some(method) = msg.get("method").and_then(Value::as_str) {
                let turn_id = msg["params"]["turn_id"].as_str().unwrap_or("").to_string();
                match method {
                    "turn.started" => {
                        state.started.insert(turn_id, now);
                    }
                    "turn.completed" => {
                        state.finished.insert(turn_id, (now, true));
                    }
                    "turn.failed" | "turn.gate_failed" | "turn.suspended" => {
                        state.finished.insert(turn_id, (now, false));
                    }
                    _ => continue,
                }
            }
            drop(state);
            self.changed.notify_all();
        }
        self.state.lock().unwrap().closed = true;
        self.changed.notify_all();
    }
}

fn proc_status_kb(pid: u32, key: &str) -> u64 {
    fs::read_to_string(format!("/proc/{pid}/status"))
        .unwrap_or_default()
        .lines()
        .find_map(|l| l.strip_prefix(key))
        .and_then(|v| v.trim().trim_end_matches("kB").trim().parse().ok())
        .unwrap_or(0)
}

fn proc_wchar(pid: u32) -> u64 {
    fs::read_to_string(format!("/proc/{pid}/io"))
        .unwrap_or_default()
        .lines()
        .find_map(|l| l.strip_prefix("wchar:"))
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(0)
}

fn borrild_path() -> Res<PathBuf> {
    if let Some(path) = env::var_os("BORRILD") {
        return Ok(PathBuf::from(path));
    }
    let exe = env::current_exe()?;
    let path = exe
        .parent()
        .and_then(Path::parent)
        .map(|dir| dir.join("borrild"))
        .ok_or("cannot locate borrild")?;
    if !path.exists() {
        return Err(format!("{} is missing; build it or set BORRILD", path.display()).into());
    }
    Ok(path)
}

fn latency_summary(mut queue: Vec<f64>, mut total: Vec<f64>, elapsed: f64) -> Value {
    queue.sort_by(f64::total_cmp);
    total.sort_by(f64::total_cmp);
    json!({
        "turns": total.len(),
        "throughput_turns_per_s": round(total.len() as f64 / elapsed),
        "queue_delay_ms": { "p50": percentile(&queue, 50), "p99": percentile(&queue, 99) },
        "turn_ms": { "p50": percentile(&total, 50), "p99": percentile(&total, 99) },
    })
}

fn daemon_run(db: &Path, turns: usize, width: usize) -> Res<Value> {
    let mut child = Command::new(borrild_path()?)
        .arg("--stdio")
        .arg("--db")
        .arg(db)
        .arg("--log-level")
        .arg("error")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()?;
    let pid = child.id();
    let host = Arc::new(WireHost {
        stdin: Mutex::new(child.stdin.take().ok_or("no stdin")?),
        state: Mutex::new(WireState::default()),
        changed: std::sync::Condvar::new(),
        next_id: AtomicU64::new(1),
    });
    let stdout = child.stdout.take().ok_or("no stdout")?;
    let reader = {
        let host = host.clone();
        std::thread::spawn(move || host.read_loop(stdout))
    };
    let result = (|| -> Res<Value> {
        host.call(
            "host.hello",
            json!({
                "protocol_version": "0.15",
                "min_protocol_version": "0.15",
                "max_protocol_version": "0.15",
                "host_id": "scale-sweep",
                "role": "host",
            }),
        )?;
        host.call(
            "registry.register_provider",
            json!({
                "id": "probe",
                "kind": "scripted",
                "replies": vec![json!({ "text": REPLY_TEXT }); turns],
            }),
        )?;
        host.call(
            "registry.register_template",
            json!({
                "id": "wire",
                "version": "1",
                "persona": "probe",
                "model_policy": { "primary": { "provider": "probe", "model": "scripted" } },
                "budget_policy": {
                    "max_steps_per_turn": 20,
                    "max_model_retries": 3,
                    "max_context_tokens": 128_000,
                    "idle_evict_ms": 500,
                },
                "ports": [{
                    "id": "main",
                    "output_schema": null,
                    "stream_mode": "LiveText",
                    "has_verifier_gate": false,
                    "max_gate_retries": 0,
                }],
            }),
        )?;
        let cpu_before = proc_cpu_ms(&format!("/proc/{pid}/stat"));
        let host_cpu_before = proc_cpu_ms("/proc/self/stat");
        let wchar_before = proc_wchar(pid);
        let next = Arc::new(AtomicU64::new(0));
        let timings: Arc<Mutex<Vec<(f64, f64)>>> = Arc::default();
        let failure: Arc<Mutex<Option<String>>> = Arc::default();
        let started = Instant::now();
        std::thread::scope(|scope| {
            for _ in 0..width {
                let (host, next, timings, failure) = (&host, &next, &timings, &failure);
                scope.spawn(move || {
                    loop {
                        let index = next.fetch_add(1, Ordering::SeqCst) as usize;
                        if index >= turns {
                            break;
                        }
                        let sent = Instant::now();
                        let run = host
                            .call(
                                "instance.dispatch",
                                json!({
                                    "instance_id": format!("wire:w{index}"),
                                    "port_id": "main",
                                    "payload": { "message": INPUT },
                                }),
                            )
                            .and_then(|reply| {
                                let turn_id = reply["turn_id"].as_str().unwrap_or("").to_string();
                                host.wait_turn(&turn_id)
                            });
                        match run {
                            Ok((first, done)) => {
                                let total = (done - sent).as_secs_f64() * 1000.0;
                                let queue = first.map(|f| (f - sent).as_secs_f64() * 1000.0);
                                timings
                                    .lock()
                                    .unwrap()
                                    .push((queue.unwrap_or(total), total));
                            }
                            Err(e) => {
                                *failure.lock().unwrap() = Some(e.to_string());
                                break;
                            }
                        }
                    }
                });
            }
        });
        if let Some(error) = failure.lock().unwrap().take() {
            return Err(error.into());
        }
        let elapsed = started.elapsed().as_secs_f64();
        let timings = timings.lock().unwrap().clone();
        let done = timings.len().max(1) as f64;
        let mut summary = latency_summary(
            timings.iter().map(|t| t.0).collect(),
            timings.iter().map(|t| t.1).collect(),
            elapsed,
        );
        summary["daemon_cpu_ms_per_turn"] = json!(round(
            (proc_cpu_ms(&format!("/proc/{pid}/stat")) - cpu_before) / done
        ));
        summary["host_cpu_ms_per_turn"] = json!(round(
            (proc_cpu_ms("/proc/self/stat") - host_cpu_before) / done
        ));
        summary["daemon_wchar_per_turn"] = json!((proc_wchar(pid) - wchar_before) / done as u64);
        summary["daemon_rss_mb"] = json!(mb(proc_status_kb(pid, "VmRSS:")));
        summary["daemon_peak_rss_mb"] = json!(mb(proc_status_kb(pid, "VmHWM:")));
        Ok(summary)
    })();
    let _ = child.kill();
    let _ = child.wait();
    let _ = reader.join();
    result
}

const REPLY_TEXT: &str = "probe completed";

async fn embedded_run(db: &Path, turns: usize, width: usize) -> Res<Value> {
    let provider = ScriptedProvider::new("probe", vec![ScriptedProvider::text(REPLY_TEXT); turns])
        .without_recording();
    let agent = AgentDef::new("wire")
        .model("probe/scripted")
        .idle_evict(Duration::from_millis(500));
    let rt = runtime(
        db,
        provider,
        agent,
        Duration::from_secs(60),
        SqliteSynchronous::default(),
    )
    .await?;
    let before = Snap::take();
    let started = Instant::now();
    let results = stream::iter(0..turns)
        .map(|i| drive_turn(&rt, "wire", format!("w{i}")))
        .buffer_unordered(width)
        .collect::<Vec<_>>()
        .await;
    let elapsed = started.elapsed().as_secs_f64();
    let after = Snap::take();
    rt.shutdown().await;
    let mut queue = Vec::new();
    let mut total = Vec::new();
    for r in results {
        let t = r?;
        queue.push(t.queue_ms);
        total.push(t.total_ms);
    }
    let mut summary = latency_summary(queue, total, elapsed);
    summary["cpu_ms_per_turn"] = json!(round((after.cpu_ms - before.cpu_ms) / turns as f64));
    summary["wchar_per_turn"] = json!((after.wchar - before.wchar) / turns as u64);
    Ok(summary)
}

async fn daemon_tier(turns: usize, width: usize) -> Res<Value> {
    let embedded = {
        let scratch = Scratch::new("embedded")?;
        embedded_run(&scratch.db(), turns, width).await?
    };
    let scratch = Scratch::new("daemon")?;
    let db = scratch.db();
    let daemon = tokio::task::spawn_blocking(move || {
        daemon_run(&db, turns, width).map_err(|e| e.to_string())
    })
    .await??;
    Ok(json!({ "width": width, "embedded": embedded, "daemon_stdio": daemon }))
}

fn outcome(result: Res<Value>) -> Value {
    result.unwrap_or_else(|e| json!({ "error": e.to_string() }))
}

async fn run_sweep(full: bool, tiers: &str) -> Res<Value> {
    let on = |tier: &str| tiers == "all" || tiers.split(',').any(|t| t == tier);
    let mut report = serde_json::Map::new();
    report.insert("mode".into(), json!(if full { "full" } else { "smoke" }));
    report.insert("calibration".into(), calibrate()?);
    let mut skipped = Vec::new();

    if on("writes") {
        let writes = WritesTier {
            instances: if full { 200 } else { 20 },
            lease: Duration::from_secs(if full { 60 } else { 3 }),
            idle_window: Duration::from_secs(if full { 65 } else { 10 }),
            waves: 2,
        };
        match preflight("writes", 200) {
            Some(reason) => skipped.push(reason),
            None => {
                report.insert("writes".into(), outcome(writes_tier(writes).await));
            }
        }
    }

    if on("idle") {
        let idle_tiers: &[usize] = if full {
            &[1_000, 10_000, 100_000]
        } else {
            &[1_000]
        };
        report.insert(
            "idle_fleet".into(),
            outcome(idle_fleet(idle_tiers, if full { 30 } else { 5 }).await),
        );
    }

    if on("daemon") {
        report.insert(
            "daemon".into(),
            outcome(daemon_tier(if full { 1_000 } else { 100 }, 16).await),
        );
    }

    let active: Vec<(usize, usize, SqliteSynchronous)> = if !on("active") {
        Vec::new()
    } else if full {
        vec![
            (100, 16, SqliteSynchronous::Full),
            (1_000, 16, SqliteSynchronous::Full),
            (1_000, 64, SqliteSynchronous::Full),
            (1_000, 256, SqliteSynchronous::Full),
            (1_000, 256, SqliteSynchronous::Normal),
            (10_000, 256, SqliteSynchronous::Full),
        ]
    } else {
        vec![
            (100, 8, SqliteSynchronous::Full),
            (100, 32, SqliteSynchronous::Full),
            (100, 32, SqliteSynchronous::Normal),
        ]
    };
    let mut active_out = Vec::new();
    for (turns, width, sync) in active {
        if let Some(reason) = preflight(&format!("active {turns}x{width}"), 500) {
            skipped.push(reason);
            break;
        }
        if ABORT.load(Ordering::SeqCst) {
            skipped.push(format!("active {turns}x{width}: rss limit"));
            break;
        }
        active_out.push(outcome(
            active_tier(ActiveTier {
                turns,
                width,
                tokens: 100,
                token_delay: Duration::from_millis(5),
                waves: 4,
                sync,
            })
            .await,
        ));
    }
    report.insert("active".into(), Value::Array(active_out));

    if on("long") {
        match preflight("long conversation", 200) {
            Some(reason) => skipped.push(reason),
            None => {
                report.insert(
                    "long_conversation".into(),
                    outcome(long_conversation(if full { 300 } else { 40 }).await),
                );
            }
        }
    }
    report.insert("skipped".into(), json!(skipped));
    report.insert(
        "peak_rss_mb".into(),
        json!(mb(
            status_kb("VmHWM:").max(PEAK_RSS_KB.load(Ordering::SeqCst))
        )),
    );
    Ok(Value::Object(report))
}

fn main() -> Res<()> {
    START.get_or_init(Instant::now);
    let args: Vec<String> = env::args().skip(1).collect();
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()?;
    if let [cmd, db, window] = args.as_slice()
        && cmd == "idle-probe"
    {
        let report = rt.block_on(idle_probe(PathBuf::from(db), window.parse()?))?;
        println!("{}", serde_json::to_string(&report)?);
        return Ok(());
    }
    let (mode, scratch, tiers) = match args.as_slice() {
        [mode, scratch] => (mode, scratch, "all"),
        [mode, scratch, tiers] => (mode, scratch, tiers.as_str()),
        _ => {
            return Err(
                "usage: scale_sweep smoke|full SCRATCH_DIR [writes,idle,daemon,active,long]".into(),
            );
        }
    };
    let full = match mode.as_str() {
        "smoke" => false,
        "full" => true,
        _ => return Err("mode must be smoke or full".into()),
    };
    let scratch = PathBuf::from(scratch);
    fs::create_dir_all(&scratch)?;
    SCRATCH_ROOT
        .set(scratch.clone())
        .map_err(|_| "scratch root set twice")?;
    start_watchdog();
    let result = rt.block_on(run_sweep(full, tiers));
    let _ = fs::remove_dir_all(&scratch);
    println!("{}", serde_json::to_string_pretty(&result?)?);
    Ok(())
}
