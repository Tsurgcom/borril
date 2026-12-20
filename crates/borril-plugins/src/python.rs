use borril_runtime::{Plugin, PluginRegistrar, ToolCx, ToolError, tool_fn};
use monty::MontyRun;
use monty_types::{
    CompileOptions, ExcType, MontyException, OsPolicy, PrintWriter, PrintWriterCallback,
    ResourceLimits, ResourceTracker, SleepMode,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::borrow::Cow;
use std::ffi::OsString;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::Child;
use tokio::sync::{Semaphore, oneshot};

const DEFAULT_TIMEOUT: Duration = Duration::from_secs(5);
const DEFAULT_RECURSION_DEPTH: usize = 200;
const DEFAULT_MAX_CODE_BYTES: usize = 64 * 1024;
const DEFAULT_MAX_OUTPUT_BYTES: usize = 32 * 1024;
const DEFAULT_MAX_CONCURRENCY: usize = 4;
const DEFAULT_MAX_MEMORY_BYTES: u64 = 512 * MIB;
const MAX_RECURSION_DEPTH: usize = 1000;
const MIN_TIMEOUT: Duration = Duration::from_millis(100);
const MAX_TIMEOUT: Duration = Duration::from_secs(600);
const MAX_CODE_BYTES: usize = 1024 * 1024;
const MAX_OUTPUT_BYTES: usize = 8 * 1024 * 1024;
const MAX_CONCURRENCY: usize = 256;
const MIN_MEMORY_BYTES: u64 = 16 * MIB;
const MAX_MEMORY_BYTES: u64 = 1024 * 1024 * MIB;
const MIB: u64 = 1024 * 1024;
const TIMEOUT_GRACE: Duration = Duration::from_millis(250);
const WORKER_START_GRACE: Duration = Duration::from_secs(2);
const WORKER_REQUEST_LIMIT: u64 = 6 * MAX_CODE_BYTES as u64 + 4096;

/// The environment variable that tells a host binary to run as a `python` worker.
///
/// [`PythonPlugin::worker`] starts its worker command with this variable set to the call's
/// memory limit in bytes and nothing else in the environment. The binary checks it first
/// in `main`, limits its own memory to that many bytes above what it already uses, and
/// then calls [`serve_python_worker`] on its standard input and output.
pub const PYTHON_WORKER_ENV: &str = "BORRIL_PYTHON_WORKER";

/// Resource limits for calls to the `python` tool.
///
/// Every call runs in a fresh interpreter with no filesystem, environment or network access.
/// The defaults are five seconds, recursion depth 200, 64 KiB of code, 32 KiB of output,
/// four calls running at once and 512 MiB of memory.
///
/// With a [`PythonWorker`], each call runs in its own process: the memory limit caps it, and
/// a call over its time limit is killed. Without one, the call runs in the host process, the
/// memory limit is not applied, and one long built-in operation can overrun the time limit,
/// keeping its concurrency slot until the interpreter returns.
///
/// # Examples
///
/// ```
/// use borril_plugins::{PythonLimits, PythonPlugin};
/// use std::time::Duration;
///
/// let plugin = PythonPlugin::new().limits(PythonLimits {
///     timeout: Duration::from_secs(2),
///     ..PythonLimits::default()
/// });
/// ```
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PythonLimits {
    /// Longest a call may execute in the interpreter.
    pub timeout: Duration,
    /// Deepest function call stack the code may use.
    pub recursion_depth: usize,
    /// Largest code argument accepted, in bytes.
    pub max_code_bytes: usize,
    /// Largest printed output or final expression result returned, in bytes.
    pub max_output_bytes: usize,
    /// Most calls of one plugin that may execute at once; further calls wait. A call that timed
    /// out or was cancelled holds its slot until its interpreter stops.
    pub max_concurrency: usize,
    /// Most memory one call may allocate, in bytes. Applied only when calls run in a
    /// [`PythonWorker`]; a call over it fails with a memory error.
    pub max_memory_bytes: u64,
}

impl Default for PythonLimits {
    fn default() -> Self {
        Self {
            timeout: DEFAULT_TIMEOUT,
            recursion_depth: DEFAULT_RECURSION_DEPTH,
            max_code_bytes: DEFAULT_MAX_CODE_BYTES,
            max_output_bytes: DEFAULT_MAX_OUTPUT_BYTES,
            max_concurrency: DEFAULT_MAX_CONCURRENCY,
            max_memory_bytes: DEFAULT_MAX_MEMORY_BYTES,
        }
    }
}

impl PythonLimits {
    /// Checks that every limit is within the bounds `borrild` accepts.
    ///
    /// The bounds are: a timeout from 100 ms to 10 minutes, a recursion depth from 1 to 1000,
    /// code from 1 byte to 1 MiB, output from 1 byte to 8 MiB, 1 to 256 concurrent calls,
    /// and memory from 16 MiB to 1 TiB.
    ///
    /// # Errors
    ///
    /// Returns a message naming the first limit out of bounds.
    ///
    /// # Examples
    ///
    /// ```
    /// use borril_plugins::PythonLimits;
    ///
    /// assert!(PythonLimits::default().validate().is_ok());
    /// let bad = PythonLimits {
    ///     recursion_depth: 0,
    ///     ..PythonLimits::default()
    /// };
    /// assert!(bad.validate().unwrap_err().contains("recursion"));
    /// ```
    pub fn validate(&self) -> Result<(), String> {
        if self.timeout < MIN_TIMEOUT || self.timeout > MAX_TIMEOUT {
            return Err(format!(
                "timeout must be between {} ms and {} seconds",
                MIN_TIMEOUT.as_millis(),
                MAX_TIMEOUT.as_secs()
            ));
        }
        if !(1..=MAX_RECURSION_DEPTH).contains(&self.recursion_depth) {
            return Err(format!(
                "recursion depth must be between 1 and {MAX_RECURSION_DEPTH}"
            ));
        }
        if self.max_code_bytes == 0 || self.max_code_bytes > MAX_CODE_BYTES {
            return Err(format!(
                "max code bytes must be between 1 and {MAX_CODE_BYTES}"
            ));
        }
        if self.max_output_bytes == 0 || self.max_output_bytes > MAX_OUTPUT_BYTES {
            return Err(format!(
                "max output bytes must be between 1 and {MAX_OUTPUT_BYTES}"
            ));
        }
        if !(1..=MAX_CONCURRENCY).contains(&self.max_concurrency) {
            return Err(format!(
                "max concurrency must be between 1 and {MAX_CONCURRENCY}"
            ));
        }
        if !(MIN_MEMORY_BYTES..=MAX_MEMORY_BYTES).contains(&self.max_memory_bytes) {
            return Err(format!(
                "max memory must be between {} MiB and {} MiB",
                MIN_MEMORY_BYTES / MIB,
                MAX_MEMORY_BYTES / MIB
            ));
        }
        Ok(())
    }
}

/// Runs Python code in a lightweight sandboxed interpreter with no host access.
///
/// Registers as the plugin `python`, with the tool `python`. The tool runs pure Python in a
/// fresh [Monty](https://github.com/pydantic/monty) bytecode interpreter on every call: it
/// has no filesystem, environment or network access, and state does not carry over between
/// calls. `print` output and the value of the final expression are returned as `output` and
/// `result`, with the result `null` when the expression evaluates to `None`.
///
/// Each call is bounded by [`PythonLimits`] and its output is trusted, since it depends only
/// on the code argument and the clock.
///
/// # Examples
///
/// ```
/// use borril_plugins::PythonPlugin;
/// use borril_runtime::prelude::*;
///
/// let builder = BorrilRuntime::builder()
///     .plugin(PythonPlugin::new())
///     .agent(
///         AgentDef::new("analyst")
///             .model("anthropic/claude-sonnet-5-5")
///             .plugin("python"),
///     );
/// ```
#[derive(Clone, Debug, Default)]
pub struct PythonPlugin {
    limits: PythonLimits,
    worker: Option<PythonWorker>,
}

/// The command that starts a process to run one `python` call.
///
/// The command must run a binary that checks [`PYTHON_WORKER_ENV`] first in `main`, as
/// `borrild` and `borril` do. The plugin starts it once per call with only that variable in
/// the environment, writes the call to its standard input and reads the reply from its
/// standard output; standard error is discarded.
///
/// # Examples
///
/// ```
/// use borril_plugins::{PythonPlugin, PythonWorker};
///
/// let plugin = PythonPlugin::new().worker(PythonWorker::new("/usr/local/bin/borrild"));
/// ```
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PythonWorker {
    program: PathBuf,
    args: Vec<OsString>,
}

impl PythonWorker {
    /// Runs `program` with no arguments.
    pub fn new(program: impl Into<PathBuf>) -> Self {
        Self {
            program: program.into(),
            args: Vec::new(),
        }
    }

    /// Adds an argument to the command.
    pub fn arg(mut self, arg: impl Into<OsString>) -> Self {
        self.args.push(arg.into());
        self
    }

    /// Returns the program the command runs.
    pub fn program(&self) -> &Path {
        &self.program
    }
}

impl PythonPlugin {
    /// Creates the plugin with the default [`PythonLimits`], running calls in the host
    /// process.
    pub fn new() -> Self {
        Self::default()
    }

    /// Runs every call in its own process started by `worker`, which enforces
    /// [`PythonLimits::max_memory_bytes`] and kills a call over its time limit.
    pub fn worker(mut self, worker: PythonWorker) -> Self {
        self.worker = Some(worker);
        self
    }

    /// Returns the worker command calls run in, if any.
    pub fn get_worker(&self) -> Option<&PythonWorker> {
        self.worker.as_ref()
    }

    /// Sets the resource limits applied to every call.
    ///
    /// Invalid limits make registering the plugin fail with a validation error.
    pub fn limits(mut self, limits: PythonLimits) -> Self {
        self.limits = limits;
        self
    }

    /// Returns the resource limits applied to every call.
    pub fn get_limits(&self) -> &PythonLimits {
        &self.limits
    }
}

impl Plugin for PythonPlugin {
    fn name(&self) -> &str {
        "python"
    }

    fn description(&self) -> &str {
        "A sandboxed Python interpreter for calculations and short scripts, without files, network or host access."
    }

    fn register(&self, plugin: &mut PluginRegistrar) {
        let limits = self.limits.clone();
        if let Err(err) = limits.validate() {
            plugin.error(format!("invalid python plugin limits: {err}"));
            return;
        }
        let python = Arc::new(Python {
            semaphore: Arc::new(Semaphore::new(limits.max_concurrency)),
            limits,
            worker: self.worker.clone(),
        });
        let p = python.clone();
        plugin.tool(tool_fn("python", move |args: PythonArgs, cx: ToolCx| {
            let p = p.clone();
            async move { p.run(args, cx).await }
        }));
        plugin.instructions(python.instructions());
    }
}

/// Execute Python code in a sandboxed interpreter. The final expression's value is returned in `result` and `print` output in `output`.
#[derive(Deserialize, JsonSchema)]
struct PythonArgs {
    /// Python code to execute. It has no filesystem, environment or network access, and does not keep state between calls.
    code: String,
}

struct Python {
    limits: PythonLimits,
    semaphore: Arc<Semaphore>,
    worker: Option<PythonWorker>,
}

impl Python {
    fn instructions(&self) -> String {
        format!(
            "Use `python` for arithmetic, data processing and short scripts. It runs a fresh \
             Python interpreter per call with no filesystem, environment or network access; no \
             state persists between calls. `print` output and the value of the final expression \
             are returned. Sleep calls return immediately. The standard library includes math, \
             statistics, decimal, json, re, datetime, collections, itertools and functools. \
             Code is limited to {} bytes, executes for at most {:.1} seconds, may recurse {} \
             levels deep, and output is limited to {} bytes.",
            self.limits.max_code_bytes,
            self.limits.timeout.as_secs_f64(),
            self.limits.recursion_depth,
            self.limits.max_output_bytes
        )
    }

    async fn run(&self, args: PythonArgs, cx: ToolCx) -> Result<Value, ToolError> {
        if args.code.len() > self.limits.max_code_bytes {
            return Err(ToolError::model(format!(
                "python code is {} bytes, over the {} byte limit",
                args.code.len(),
                self.limits.max_code_bytes
            )));
        }
        if let Some(worker) = &self.worker {
            let request = WorkerRequest {
                code: args.code,
                timeout_ms: u64::try_from(self.limits.timeout.as_millis()).unwrap_or(u64::MAX),
                recursion_depth: self.limits.recursion_depth,
                max_output_bytes: self.limits.max_output_bytes,
            };
            return run_in_worker(
                &self.semaphore,
                worker,
                &self.limits,
                request,
                cx.cancel.cancelled(),
            )
            .await;
        }
        let limits = self.limits.clone();
        let code = args.code;
        run_bounded(
            &self.semaphore,
            self.limits.timeout,
            cx.cancel.cancelled(),
            move || execute(&code, &limits).map_err(ToolError::model),
        )
        .await
    }
}

#[derive(Serialize, Deserialize)]
struct WorkerRequest {
    code: String,
    timeout_ms: u64,
    recursion_depth: usize,
    max_output_bytes: usize,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum WorkerReply {
    Ok(Value),
    Error(String),
}

/// Runs one `python` call read from `input` and writes its reply to `output`.
///
/// This is the body of a worker process started by a [`PythonWorker`]. Call it after
/// limiting the process's memory, with standard input and output. It reads the whole call,
/// runs it with the limits the call carries and writes one reply.
///
/// # Errors
///
/// Returns an error when the call can't be read or parsed, or the reply can't be written.
pub fn serve_python_worker(input: impl Read, mut output: impl Write) -> std::io::Result<()> {
    let mut raw = Vec::new();
    input.take(WORKER_REQUEST_LIMIT).read_to_end(&mut raw)?;
    let request: WorkerRequest = serde_json::from_slice(&raw)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    let limits = PythonLimits {
        timeout: Duration::from_millis(request.timeout_ms),
        recursion_depth: request.recursion_depth,
        max_output_bytes: request.max_output_bytes,
        ..PythonLimits::default()
    };
    let reply = match execute(&request.code, &limits) {
        Ok(value) => WorkerReply::Ok(value),
        Err(text) => WorkerReply::Error(text),
    };
    serde_json::to_writer(&mut output, &reply)?;
    output.flush()
}

async fn run_in_worker(
    semaphore: &Arc<Semaphore>,
    worker: &PythonWorker,
    limits: &PythonLimits,
    request: WorkerRequest,
    cancelled: impl Future<Output = ()>,
) -> Result<Value, ToolError> {
    tokio::pin!(cancelled);
    let permit = tokio::select! {
        permit = semaphore.clone().acquire_owned() => permit
            .map_err(|_| ToolError::fatal("python concurrency limit is closed"))?,
        () = &mut cancelled => {
            return Err(ToolError::model("python execution was cancelled"));
        }
    };
    let request = serde_json::to_vec(&request)
        .map_err(|e| ToolError::fatal(format!("python call could not be encoded: {e}")))?;
    let mut child = tokio::process::Command::new(&worker.program)
        .args(&worker.args)
        .env_clear()
        .env(PYTHON_WORKER_ENV, limits.max_memory_bytes.to_string())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| {
            ToolError::fatal(format!(
                "python worker {} could not start: {e}",
                worker.program.display()
            ))
        })?;
    let reply_limit = u64::try_from(limits.max_output_bytes)
        .unwrap_or(u64::MAX)
        .saturating_mul(16)
        .saturating_add(64 * 1024);
    let (stop, stopped) = oneshot::channel::<()>();
    let task = tokio::spawn(async move {
        let reply = tokio::select! {
            reply = exchange(&mut child, request, reply_limit) => Some(reply),
            _ = stopped => None,
        };
        let _ = child.kill().await;
        drop(permit);
        reply
    });
    let deadline = limits
        .timeout
        .saturating_add(TIMEOUT_GRACE)
        .saturating_add(WORKER_START_GRACE);
    let outcome = tokio::select! {
        joined = task => joined
            .map_err(|e| ToolError::fatal(format!("python task failed: {e}")))?,
        () = &mut cancelled => return Err(ToolError::model("python execution was cancelled")),
        () = tokio::time::sleep(deadline) => return Err(ToolError::model(format!(
            "python execution exceeded its {:.1} second time limit",
            limits.timeout.as_secs_f64()
        ))),
    };
    drop(stop);
    match outcome.and_then(|raw| serde_json::from_slice::<WorkerReply>(&raw).ok()) {
        Some(WorkerReply::Ok(value)) => Ok(value),
        Some(WorkerReply::Error(text)) => Err(ToolError::model(text)),
        None => Err(ToolError::model(format!(
            "MemoryError: python execution stopped, most likely by going over its {} MiB \
             memory limit",
            limits.max_memory_bytes / MIB
        ))),
    }
}

async fn exchange(child: &mut Child, request: Vec<u8>, reply_limit: u64) -> Vec<u8> {
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(&request).await;
        drop(stdin);
    }
    let mut reply = Vec::new();
    if let Some(stdout) = child.stdout.take() {
        let _ = stdout.take(reply_limit).read_to_end(&mut reply).await;
    }
    reply
}

async fn run_bounded(
    semaphore: &Arc<Semaphore>,
    timeout: Duration,
    cancelled: impl Future<Output = ()>,
    work: impl FnOnce() -> Result<Value, ToolError> + Send + 'static,
) -> Result<Value, ToolError> {
    tokio::pin!(cancelled);
    let permit = tokio::select! {
        permit = semaphore.clone().acquire_owned() => permit
            .map_err(|_| ToolError::fatal("python concurrency limit is closed"))?,
        () = &mut cancelled => {
            return Err(ToolError::model("python execution was cancelled"));
        }
    };
    let task = tokio::task::spawn_blocking(move || {
        let outcome = work();
        drop(permit);
        outcome
    });
    let deadline = timeout.saturating_add(TIMEOUT_GRACE);
    tokio::select! {
        joined = task => joined
            .map_err(|e| ToolError::fatal(format!("python task failed: {e}")))?,
        () = &mut cancelled => Err(ToolError::model("python execution was cancelled")),
        () = tokio::time::sleep(deadline) => Err(ToolError::model(format!(
            "python execution exceeded its {:.1} second time limit",
            timeout.as_secs_f64()
        ))),
    }
}

fn execute(code: &str, limits: &PythonLimits) -> Result<Value, String> {
    let mut runner = MontyRun::new(
        code.to_owned(),
        "main.py",
        Vec::new(),
        CompileOptions::default(),
    )
    .map_err(|err| format!("python could not parse the code:\n{err}"))?;
    runner = runner.with_os_policy(OsPolicy {
        sleep: SleepMode::Zero,
        ..OsPolicy::default()
    });
    let tracker = ResourceTracker::new(ResourceLimits {
        max_feed_duration: Some(limits.timeout),
        max_recursion_depth: limits.recursion_depth,
        ..ResourceLimits::default()
    });
    let mut output = OutputCollector::new(limits.max_output_bytes);
    let result = runner.run(Vec::new(), tracker, PrintWriter::Callback(&mut output));
    let output_text = output.into_text();
    match result {
        Ok(value) => {
            let result = if value.as_ref().type_name() == "NoneType" {
                Value::Null
            } else {
                Value::String(cap_text(value.to_string(), limits.max_output_bytes))
            };
            Ok(json!({ "result": result, "output": output_text }))
        }
        Err(err) => {
            let mut text = String::new();
            if !output_text.is_empty() {
                text.push_str(&output_text);
                if !output_text.ends_with('\n') {
                    text.push('\n');
                }
            }
            text.push_str(&err.to_string());
            Err(text)
        }
    }
}

fn cap_text(mut text: String, limit: usize) -> String {
    if text.len() <= limit {
        return text;
    }
    let mut end = limit;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text.truncate(end);
    text.push_str("... [truncated]");
    text
}

struct OutputCollector {
    text: String,
    limit: usize,
}

impl OutputCollector {
    fn new(limit: usize) -> Self {
        Self {
            text: String::new(),
            limit,
        }
    }

    fn append(&mut self, chunk: &str) -> Result<(), MontyException> {
        let used = self.text.len().saturating_add(chunk.len());
        if used > self.limit {
            return Err(MontyException::new(
                ExcType::MemoryError,
                Some(format!(
                    "python output limit exceeded: {used} bytes > {} bytes",
                    self.limit
                )),
            ));
        }
        self.text.push_str(chunk);
        Ok(())
    }

    fn into_text(self) -> String {
        self.text
    }
}

impl PrintWriterCallback for OutputCollector {
    fn stdout_write(&mut self, output: Cow<'_, str>) -> Result<(), MontyException> {
        self.append(&output)
    }

    fn stdout_push(&mut self, end: char) -> Result<(), MontyException> {
        let mut buffer = [0u8; 4];
        self.append(end.encode_utf8(&mut buffer))
    }

    fn stderr_write(&mut self, output: Cow<'_, str>) -> Result<(), MontyException> {
        self.append(&output)
    }

    fn stderr_push(&mut self, end: char) -> Result<(), MontyException> {
        let mut buffer = [0u8; 4];
        self.append(end.encode_utf8(&mut buffer))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};

    async fn assert_slot_held_until_work_ends(cancelled: impl Future<Output = ()>, message: &str) {
        let semaphore = Arc::new(Semaphore::new(1));
        let finished = Arc::new(AtomicBool::new(false));
        let (release, wait) = std::sync::mpsc::channel::<()>();
        let done = finished.clone();
        let err = run_bounded(
            &semaphore,
            Duration::from_millis(100),
            cancelled,
            move || {
                let _ = wait.recv();
                done.store(true, Ordering::SeqCst);
                Ok(Value::Null)
            },
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains(message), "{err}");
        assert_eq!(semaphore.available_permits(), 0);
        assert!(!finished.load(Ordering::SeqCst));
        release.send(()).unwrap();
        let _permit = semaphore.acquire().await.unwrap();
        assert!(finished.load(Ordering::SeqCst));
    }

    fn serve(code: &str) -> Value {
        let request = serde_json::to_vec(&WorkerRequest {
            code: code.into(),
            timeout_ms: 1000,
            recursion_depth: 50,
            max_output_bytes: 1024,
        })
        .unwrap();
        let mut reply = Vec::new();
        serve_python_worker(request.as_slice(), &mut reply).unwrap();
        serde_json::from_slice(&reply).unwrap()
    }

    #[test]
    fn a_worker_replies_with_the_result_or_the_error() {
        assert_eq!(
            serve("print('hi')\n6 * 7"),
            json!({"ok": {"result": "42", "output": "hi\n"}})
        );
        let failed = serve("1 / 0");
        assert!(
            failed["error"]
                .as_str()
                .unwrap()
                .contains("ZeroDivisionError"),
            "{failed}"
        );
    }

    #[tokio::test]
    async fn a_timed_out_call_keeps_its_slot_until_the_interpreter_returns() {
        assert_slot_held_until_work_ends(std::future::pending(), "time limit").await;
    }

    #[tokio::test]
    async fn a_cancelled_call_keeps_its_slot_until_the_interpreter_returns() {
        assert_slot_held_until_work_ends(
            tokio::time::sleep(Duration::from_millis(20)),
            "cancelled",
        )
        .await;
    }
}
