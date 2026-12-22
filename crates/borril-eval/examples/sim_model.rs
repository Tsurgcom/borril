//! Serves a simulated OpenAI Responses API, so any agent harness can be load tested without a
//! real model.
//!
//! Each request waits a lognormal time to first token, then streams reasoning, a tool call or a
//! final answer one token per event at the stream's own speed. It echoes the request's
//! instructions and tools as the real API does, reports cached tokens, follows
//! `previous_response_id` and item references, and injects rate limits, server errors, stalls
//! and dropped streams.
//! A user message `Write 25000 tokens of notes.` gets an answer of that size at once, to build
//! up a long history. `--log` writes one JSON line per request.
//!
//! ```sh
//! cargo run --release -p borril-eval --example sim_model -- --port 8100 --steps 3
//! curl localhost:8100/stats
//! ```

use serde_json::{Value, json};
use std::collections::HashMap;
use std::fs::File;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io;
use std::io::Write;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::{Instant, sleep, sleep_until};

const WORDS: &[&str] = &[
    " the", " file", " and", " check", " result", " of", " build", " then", " a", " value", " in",
    " src", " is", " done", ".", " next", " line", " with", " no", " errors",
];
const COMMANDS: &[&str] = &[
    "mkdir -p src && printf 'todo: one\\ndone: two\\ntodo: three\\n' > src/notes.txt && ls -la src",
    "grep -n todo src/notes.txt; wc -l src/notes.txt; echo 'todo: four' >> src/notes.txt",
    "awk 'BEGIN { for (i = 0; i < 200000; i++) s += i; print s }' && cat src/notes.txt",
];

struct Config {
    steps: u64,
    ttft_ms: f64,
    ttft_sigma: f64,
    tokens_per_s: f64,
    reasoning_tokens: f64,
    text_tokens: f64,
    rate_limited: f64,
    server_error: f64,
    stalled: f64,
    dropped: f64,
}

#[derive(Default)]
struct Stats {
    requests: AtomicU64,
    active: AtomicU64,
    peak_active: AtomicU64,
    connections: AtomicU64,
    completed: AtomicU64,
    final_answers: AtomicU64,
    aborted: AtomicU64,
    rate_limited: AtomicU64,
    server_errors: AtomicU64,
    dropped: AtomicU64,
    stalls: AtomicU64,
    tokens: AtomicU64,
    bytes_in: AtomicU64,
    bytes_out: AtomicU64,
    model_ms: AtomicU64,
}

impl Stats {
    fn json(&self) -> Value {
        json!({
            "requests": self.requests.load(Relaxed),
            "active": self.active.load(Relaxed),
            "peak_active": self.peak_active.load(Relaxed),
            "connections": self.connections.load(Relaxed),
            "completed": self.completed.load(Relaxed),
            "final_answers": self.final_answers.load(Relaxed),
            "aborted": self.aborted.load(Relaxed),
            "rate_limited": self.rate_limited.load(Relaxed),
            "server_errors": self.server_errors.load(Relaxed),
            "dropped": self.dropped.load(Relaxed),
            "stalls": self.stalls.load(Relaxed),
            "tokens": self.tokens.load(Relaxed),
            "bytes_in": self.bytes_in.load(Relaxed),
            "bytes_out": self.bytes_out.load(Relaxed),
            "model_ms": self.model_ms.load(Relaxed),
        })
    }
}

struct ActiveStream<'a>(&'a Stats, Instant);

impl<'a> ActiveStream<'a> {
    fn enter(stats: &'a Stats) -> Self {
        let now = stats.active.fetch_add(1, Relaxed) + 1;
        stats.peak_active.fetch_max(now, Relaxed);
        Self(stats, Instant::now())
    }
}

impl Drop for ActiveStream<'_> {
    fn drop(&mut self) {
        self.0.active.fetch_sub(1, Relaxed);
        let spent = self.1.elapsed().as_millis() as u64;
        self.0.model_ms.fetch_add(spent, Relaxed);
    }
}

struct Rng(u64);

impl Rng {
    fn unit(&mut self) -> f64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        ((z ^ (z >> 31)) >> 11) as f64 / (1u64 << 53) as f64
    }

    fn lognormal(&mut self, median: f64, sigma: f64) -> f64 {
        let radius = (-2.0 * self.unit().max(1e-12).ln()).sqrt();
        let normal = radius * (std::f64::consts::TAU * self.unit()).cos();
        median * (sigma * normal).exp()
    }

    fn chance(&mut self, probability: f64) -> bool {
        self.unit() < probability
    }
}

fn find_tool<'a>(tools: &'a Value, name: &str) -> Option<&'a Value> {
    tools.as_array()?.iter().find_map(|tool| {
        if tool["name"] == name {
            Some(tool)
        } else {
            find_tool(&tool["tools"], name)
        }
    })
}

fn shell_call(tools: &Value, command: &str) -> Option<(&'static str, Value)> {
    let (name, mut args, tool) = [
        ("bash", json!({ "command": command })),
        ("shell", json!({ "command": command })),
        ("exec_command", json!({ "cmd": command })),
        ("shell_command", json!({ "command": command })),
    ]
    .into_iter()
    .find_map(|(name, args)| Some((name, args, find_tool(tools, name)?)))?;
    if tool["parameters"]["properties"]["command"]["type"] == "array" {
        args["command"] = json!(["sh", "-c", command]);
    }
    if !tool["parameters"]["properties"]["description"].is_null() {
        args["description"] = "Work on the notes file".into();
    }
    Some((name, args))
}

#[derive(Clone, Copy, Default)]
struct Place {
    step: u64,
    context_tokens: u64,
    item_tokens: u64,
    notes_tokens: u64,
}

#[derive(Default)]
struct Record {
    log: Option<Mutex<File>>,
    responses: Mutex<HashMap<String, Place>>,
    items: Mutex<HashMap<String, u64>>,
}

impl Record {
    fn write(&self, line: &Value) {
        if let Some(log) = &self.log {
            let mut log = log.lock().unwrap();
            let _ = log.write_all(format!("{line}\n").as_bytes());
        }
    }
}

fn epoch_ms() -> f64 {
    let since = SystemTime::now().duration_since(UNIX_EPOCH);
    since.map_or(0.0, |since| since.as_secs_f64() * 1000.0)
}

fn notes_asked_for(item: &Value) -> u64 {
    let text = item["content"]
        .as_str()
        .or_else(|| item["content"].as_array()?.last()?["text"].as_str())
        .unwrap_or("")
        .trim()
        .trim_matches('"');
    let last_line = text.lines().last().unwrap_or("");
    last_line
        .strip_prefix("Write ")
        .and_then(|rest| rest.strip_suffix(" tokens of notes."))
        .and_then(|count| count.parse().ok())
        .unwrap_or(0)
}

fn place_in_turn(request: &Value, body_len: usize, record: &Record) -> Place {
    let previous = request["previous_response_id"]
        .as_str()
        .and_then(|id| record.responses.lock().unwrap().get(id).copied())
        .unwrap_or_default();
    let mut step = previous.step;
    let earlier = previous.item_tokens;
    let mut sent = request["input"].to_string().len() as u64 / 4;
    let mut referenced = 0;
    let mut notes_tokens = 0;
    for item in request["input"].as_array().into_iter().flatten() {
        if item["role"] == "user" {
            step = 0;
            notes_tokens = notes_asked_for(item);
        } else if item["type"] == "function_call_output" {
            step += 1;
        } else if item["type"] == "item_reference" {
            let id = item["id"].as_str().unwrap_or("");
            referenced += record.items.lock().unwrap().get(id).unwrap_or(&0);
        }
    }
    sent += referenced;
    Place {
        step,
        context_tokens: earlier + referenced + body_len as u64 / 4,
        item_tokens: earlier + sent,
        notes_tokens,
    }
}

struct Sse<'a> {
    out: &'a mut OwnedWriteHalf,
    stats: &'a Stats,
    sequence: u64,
    buffer: Vec<u8>,
}

impl Sse<'_> {
    async fn send(&mut self, kind: &str, mut event: Value) -> io::Result<()> {
        event["type"] = kind.into();
        event["sequence_number"] = self.sequence.into();
        self.sequence += 1;
        let data = format!("event: {kind}\ndata: {event}\n\n");
        self.buffer.clear();
        self.buffer
            .extend_from_slice(format!("{:x}\r\n", data.len()).as_bytes());
        self.buffer.extend_from_slice(data.as_bytes());
        self.buffer.extend_from_slice(b"\r\n");
        self.stats
            .bytes_out
            .fetch_add(self.buffer.len() as u64, Relaxed);
        self.out.write_all(&self.buffer).await
    }
}

struct Pace {
    next: Instant,
    gap: Duration,
}

impl Pace {
    async fn token(&mut self, rng: &mut Rng) {
        self.next += self.gap.mul_f64(0.4 + 1.2 * rng.unit());
        sleep_until(self.next).await;
    }
}

async fn stream_response(
    out: &mut OwnedWriteHalf,
    request: &Value,
    place: Place,
    config: &Config,
    stats: &Stats,
    record: &Record,
    rng: &mut Rng,
) -> io::Result<bool> {
    let _active = ActiveStream::enter(stats);
    let id = format!(
        "resp_{:x}{:x}",
        (rng.unit() * 1e15) as u64,
        (rng.unit() * 1e15) as u64
    );
    let thinking = if place.notes_tokens > 0 {
        100.0
    } else {
        rng.lognormal(config.ttft_ms, config.ttft_sigma) + place.context_tokens as f64 / 200.0
    };
    let respond_after = Instant::now() + Duration::from_micros((thinking * 1000.0) as u64);
    sleep(Duration::from_millis(60)).await;
    out.write_all(
        format!(
            "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream; charset=utf-8\r\n\
             transfer-encoding: chunked\r\nx-request-id: {id}\r\n\r\n"
        )
        .as_bytes(),
    )
    .await?;
    let mut sse = Sse {
        out,
        stats,
        sequence: 0,
        buffer: Vec::with_capacity(512),
    };
    let created_at = epoch_ms() as u64 / 1000;
    let echo = |status: &str| {
        json!({ "response": {
            "id": id, "object": "response", "created_at": created_at, "status": status, "model": request["model"],
            "instructions": request["instructions"], "tools": request["tools"],
            "output": [], "parallel_tool_calls": true, "store": request["store"],
            "temperature": 1.0, "top_p": 1.0, "truncation": "disabled", "usage": null,
        }})
    };
    sse.send("response.created", echo("in_progress")).await?;
    sse.send("response.in_progress", echo("in_progress"))
        .await?;
    sleep_until(respond_after).await;

    let speed = rng.lognormal(config.tokens_per_s, 0.3).clamp(10.0, 400.0);
    let mut pace = Pace {
        next: Instant::now(),
        gap: Duration::from_secs_f64(1.0 / speed),
    };
    let mut tokens = 0u64;
    let reasoning_id = format!("rs_{id}");
    let writes_notes = place.notes_tokens > 0;
    let reasoning = if writes_notes {
        0
    } else {
        rng.lognormal(config.reasoning_tokens, 0.6) as u64
    };
    sse.send(
        "response.output_item.added",
        json!({ "output_index": 0, "item": { "id": reasoning_id, "type": "reasoning", "summary": [] } }),
    )
    .await?;
    let mut summary = String::new();
    for n in 0..reasoning {
        pace.token(rng).await;
        tokens += 1;
        if n % 4 == 0 {
            let word = WORDS[(rng.unit() * WORDS.len() as f64) as usize];
            summary.push_str(word);
            sse.send(
                "response.reasoning_summary_text.delta",
                json!({ "item_id": reasoning_id, "output_index": 0, "summary_index": 0, "delta": word }),
            )
            .await?;
        }
    }
    let encrypted = "gAAAAAB".repeat(20 + reasoning as usize / 2);
    let reasoning_item = json!({
        "id": reasoning_id, "type": "reasoning", "encrypted_content": encrypted,
        "summary": [{ "type": "summary_text", "text": summary }],
    });
    sse.send(
        "response.output_item.done",
        json!({ "output_index": 0, "item": reasoning_item }),
    )
    .await?;

    if !writes_notes && rng.chance(config.stalled) {
        stats.stalls.fetch_add(1, Relaxed);
        sleep(Duration::from_secs_f64(2.0 + 4.0 * rng.unit())).await;
        pace.next = Instant::now();
    }
    let drop_here = !writes_notes && rng.chance(config.dropped);
    let command = COMMANDS[place.step as usize % COMMANDS.len()];
    let call = (!writes_notes && place.step < config.steps)
        .then(|| shell_call(&request["tools"], command))
        .flatten();
    let output = if let Some((name, args)) = &call {
        let item_id = format!("fc_{id}");
        let call_id = format!("call_{:x}", (rng.unit() * 1e15) as u64);
        let arguments = args.to_string();
        let item = |status: &str, arguments: &str| {
            json!({ "id": item_id, "type": "function_call", "status": status,
                    "call_id": call_id, "name": name, "arguments": arguments })
        };
        sse.send(
            "response.output_item.added",
            json!({ "output_index": 1, "item": item("in_progress", "") }),
        )
        .await?;
        for piece in arguments.as_bytes().chunks(4) {
            pace.token(rng).await;
            tokens += 1;
            sse.send(
                "response.function_call_arguments.delta",
                json!({ "item_id": item_id, "output_index": 1,
                        "delta": String::from_utf8_lossy(piece), "obfuscation": "x8Fq2" }),
            )
            .await?;
        }
        sse.send(
            "response.function_call_arguments.done",
            json!({ "item_id": item_id, "output_index": 1, "arguments": arguments }),
        )
        .await?;
        item("completed", &arguments)
    } else {
        let item_id = format!("msg_{id}");
        sse.send(
            "response.output_item.added",
            json!({ "output_index": 1, "item": { "id": item_id, "type": "message",
                    "status": "in_progress", "role": "assistant", "content": [] } }),
        )
        .await?;
        let mut text = String::new();
        while (text.len() as u64) < place.notes_tokens * 4 {
            let mut piece = String::new();
            while piece.len() < 400 {
                piece.push_str(WORDS[(rng.unit() * WORDS.len() as f64) as usize]);
            }
            sse.send(
                "response.output_text.delta",
                json!({ "item_id": item_id, "output_index": 1, "content_index": 0,
                        "delta": piece, "logprobs": [], "obfuscation": "kQ3vT9" }),
            )
            .await?;
            text.push_str(&piece);
        }
        tokens += text.len() as u64 / 4;
        let count = if writes_notes {
            0
        } else {
            (rng.lognormal(config.text_tokens, 0.5) as u64).max(1)
        };
        for n in 0..count {
            pace.token(rng).await;
            tokens += 1;
            let word = WORDS[(rng.unit() * WORDS.len() as f64) as usize];
            text.push_str(word);
            sse.send(
                "response.output_text.delta",
                json!({ "item_id": item_id, "output_index": 1, "content_index": 0,
                        "delta": word, "logprobs": [], "obfuscation": "kQ3vT9" }),
            )
            .await?;
            if drop_here && n == count / 2 {
                stats.dropped.fetch_add(1, Relaxed);
                return Ok(false);
            }
        }
        json!({ "id": item_id, "type": "message", "status": "completed", "role": "assistant",
                "content": [{ "type": "output_text", "text": text, "annotations": [] }] })
    };
    sse.send(
        "response.output_item.done",
        json!({ "output_index": 1, "item": output }),
    )
    .await?;
    let output_id = output["id"].as_str().unwrap_or("").to_owned();
    let mut done = echo("completed");
    done["response"]["output"] = json!([reasoning_item, output]);
    done["response"]["usage"] = json!({
        "input_tokens": place.context_tokens,
        "input_tokens_details": { "cached_tokens": place.context_tokens * 9 / 10 / 128 * 128 },
        "output_tokens": tokens,
        "output_tokens_details": { "reasoning_tokens": reasoning },
        "total_tokens": place.context_tokens + tokens,
    });
    let answered = Place {
        item_tokens: place.item_tokens + tokens,
        ..place
    };
    if request["store"] != false {
        record
            .items
            .lock()
            .unwrap()
            .insert(output_id, tokens - reasoning);
        let mut responses = record.responses.lock().unwrap();
        responses.insert(id, answered);
    }
    sse.send("response.completed", done).await?;
    out.write_all(b"0\r\n\r\n").await?;
    stats.tokens.fetch_add(tokens, Relaxed);
    stats.completed.fetch_add(1, Relaxed);
    if call.is_none() {
        stats.final_answers.fetch_add(1, Relaxed);
    }
    Ok(true)
}

async fn reply(
    out: &mut OwnedWriteHalf,
    status: &str,
    headers: &str,
    body: &Value,
) -> io::Result<()> {
    let body = body.to_string();
    let head = format!(
        "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\n{headers}\r\n",
        body.len()
    );
    out.write_all(format!("{head}{body}").as_bytes()).await
}

struct Request {
    line: String,
    body: Vec<u8>,
}

async fn read_request(input: &mut BufReader<OwnedReadHalf>) -> io::Result<Option<Request>> {
    let mut line = String::new();
    if input.read_line(&mut line).await? == 0 {
        return Ok(None);
    }
    let mut length = 0;
    loop {
        let mut header = String::new();
        input.read_line(&mut header).await?;
        let header = header.trim();
        if header.is_empty() {
            break;
        }
        if let Some((name, value)) = header.split_once(':')
            && name.eq_ignore_ascii_case("content-length")
        {
            length = value.trim().parse().unwrap_or(0);
        }
    }
    let mut body = vec![0; length];
    input.read_exact(&mut body).await?;
    Ok(Some(Request { line, body }))
}

async fn serve(
    stream: TcpStream,
    config: Arc<Config>,
    stats: Arc<Stats>,
    record: Arc<Record>,
) -> io::Result<()> {
    stream.set_nodelay(true)?;
    let (input, mut out) = stream.into_split();
    let mut input = BufReader::new(input);
    while let Some(Request { line, body }) = read_request(&mut input).await? {
        if line.starts_with("GET /stats") {
            reply(&mut out, "200 OK", "", &stats.json()).await?;
            continue;
        }
        if !line.starts_with("POST") || !line.contains("/responses") {
            let missing = json!({ "error": { "message": "not found" } });
            reply(&mut out, "404 Not Found", "", &missing).await?;
            continue;
        }
        stats.requests.fetch_add(1, Relaxed);
        stats.bytes_in.fetch_add(body.len() as u64, Relaxed);
        let Ok(request) = serde_json::from_slice::<Value>(&body) else {
            let bad = json!({ "error": { "message": "the body is not JSON" } });
            reply(&mut out, "400 Bad Request", "", &bad).await?;
            continue;
        };
        let mut hasher = DefaultHasher::new();
        body.hash(&mut hasher);
        stats.requests.load(Relaxed).hash(&mut hasher);
        let mut rng = Rng(hasher.finish());
        let place = place_in_turn(&request, body.len(), &record);
        let bytes_in = body.len();
        drop(body);
        let received = epoch_ms();
        let log = |outcome: &str| {
            record.write(&json!({
                "received_ms": received, "finished_ms": epoch_ms(), "outcome": outcome,
                "bytes_in": bytes_in, "context_tokens": place.context_tokens, "step": place.step,
                "notes_tokens": place.notes_tokens,
                "continues": request["previous_response_id"].is_string(),
                "tools": request["tools"].as_array().map_or(0, Vec::len),
            }));
        };
        if rng.chance(config.rate_limited) {
            log("rate_limited");
            stats.rate_limited.fetch_add(1, Relaxed);
            let limited = json!({ "error": { "message": "Rate limit reached",
                "type": "requests", "code": "rate_limit_exceeded" } });
            reply(
                &mut out,
                "429 Too Many Requests",
                "retry-after: 1\r\n",
                &limited,
            )
            .await?;
            continue;
        }
        if rng.chance(config.server_error) {
            log("server_error");
            stats.server_errors.fetch_add(1, Relaxed);
            let failed = json!({ "error": { "message": "The server had an error",
                "type": "server_error" } });
            reply(&mut out, "503 Service Unavailable", "", &failed).await?;
            continue;
        }
        match stream_response(
            &mut out, &request, place, &config, &stats, &record, &mut rng,
        )
        .await
        {
            Ok(true) => log("completed"),
            Ok(false) => {
                log("dropped");
                return Ok(());
            }
            Err(error) => {
                log("aborted");
                stats.aborted.fetch_add(1, Relaxed);
                return Err(error);
            }
        }
    }
    Ok(())
}

#[tokio::main]
async fn main() -> io::Result<()> {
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
    let config = Arc::new(Config {
        steps: number("steps", 3.0) as u64,
        ttft_ms: number("ttft-ms", 900.0),
        ttft_sigma: number("ttft-sigma", 0.45),
        tokens_per_s: number("tokens-per-s", 60.0),
        reasoning_tokens: number("reasoning-tokens", 60.0),
        text_tokens: number("text-tokens", 200.0),
        rate_limited: number("rate-limited", 0.01),
        server_error: number("server-error", 0.003),
        stalled: number("stalled", 0.005),
        dropped: number("dropped", 0.002),
    });
    let stats = Arc::new(Stats::default());
    let record = Arc::new(Record {
        log: options
            .get("log")
            .map(|path| File::create(path).map(Mutex::new))
            .transpose()?,
        ..Record::default()
    });
    let port = number("port", 8100.0) as u16;
    let host = options.get("host").copied().unwrap_or("127.0.0.1");
    let listener = TcpListener::bind((host, port)).await?;
    println!("listening on {}", listener.local_addr()?);
    loop {
        let (stream, _) = listener.accept().await?;
        stats.connections.fetch_add(1, Relaxed);
        let (config, stats, record) = (config.clone(), stats.clone(), record.clone());
        tokio::spawn(async move {
            let _ = serve(stream, config, stats, record).await;
        });
    }
}
