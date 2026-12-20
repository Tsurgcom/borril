use borril_runtime::{Plugin, PluginRegistrar, ToolCx, ToolError, tool_fn};
use monty::MontyRun;
use monty_types::{
    CompileOptions, ExcType, MontyException, OsPolicy, PrintWriter, PrintWriterCallback,
    ResourceLimits, ResourceTracker, SleepMode,
};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};
use std::borrow::Cow;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Semaphore;

const DEFAULT_TIMEOUT: Duration = Duration::from_secs(5);
const DEFAULT_RECURSION_DEPTH: usize = 200;
const DEFAULT_MAX_CODE_BYTES: usize = 64 * 1024;
const DEFAULT_MAX_OUTPUT_BYTES: usize = 32 * 1024;
const DEFAULT_MAX_CONCURRENCY: usize = 4;
const MAX_RECURSION_DEPTH: usize = 1000;
const MIN_TIMEOUT: Duration = Duration::from_millis(100);
const MAX_TIMEOUT: Duration = Duration::from_secs(600);
const MAX_CODE_BYTES: usize = 1024 * 1024;
const MAX_OUTPUT_BYTES: usize = 8 * 1024 * 1024;
const MAX_CONCURRENCY: usize = 256;
const TIMEOUT_GRACE: Duration = Duration::from_millis(250);

/// Resource limits for calls to the `python` tool.
///
/// Every call runs in a fresh interpreter with no filesystem, environment or network access.
/// The defaults are five seconds, recursion depth 200, 64 KiB of code, 32 KiB of output and
/// four calls running at once.
///
/// The time limit is checked between interpreter steps, so one long built-in operation can
/// overrun it; such a call keeps its concurrency slot until the interpreter returns. There is
/// no memory limit: the interpreter allocates from the host process, so cap the process's
/// memory where calls are untrusted.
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
}

impl Default for PythonLimits {
    fn default() -> Self {
        Self {
            timeout: DEFAULT_TIMEOUT,
            recursion_depth: DEFAULT_RECURSION_DEPTH,
            max_code_bytes: DEFAULT_MAX_CODE_BYTES,
            max_output_bytes: DEFAULT_MAX_OUTPUT_BYTES,
            max_concurrency: DEFAULT_MAX_CONCURRENCY,
        }
    }
}

impl PythonLimits {
    /// Checks that every limit is within the bounds `borrild` accepts.
    ///
    /// The bounds are: a timeout from 100 ms to 10 minutes, a recursion depth from 1 to 1000,
    /// code from 1 byte to 1 MiB, output from 1 byte to 8 MiB, and 1 to 256 concurrent calls.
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
}

impl PythonPlugin {
    /// Creates the plugin with the default [`PythonLimits`].
    pub fn new() -> Self {
        Self::default()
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
        let limits = self.limits.clone();
        let code = args.code;
        run_bounded(
            &self.semaphore,
            self.limits.timeout,
            cx.cancel.cancelled(),
            move || execute(&code, &limits),
        )
        .await
    }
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

fn execute(code: &str, limits: &PythonLimits) -> Result<Value, ToolError> {
    let mut runner = MontyRun::new(
        code.to_owned(),
        "main.py",
        Vec::new(),
        CompileOptions::default(),
    )
    .map_err(|err| ToolError::model(format!("python could not parse the code:\n{err}")))?;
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
            Err(ToolError::model(text))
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
