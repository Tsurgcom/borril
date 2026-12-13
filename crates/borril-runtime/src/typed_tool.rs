use crate::context::ActorContext;
use crate::events::ToolProgress;
use crate::schema::{format_validation_error, validate_json_schema};
use crate::tools::ToolHandler;
use async_trait::async_trait;
use borril_kernel::{
    ConcurrencyClass, InstanceId, PendingInteraction, ProfilePatch, ToolExecutionOutcome, ToolSpec,
    TrustLevel,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use std::sync::Arc;
use thiserror::Error;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ToolEffect {
    ReadOnly,
    Mutating,
    Keyed(String),
}

impl From<ToolEffect> for ConcurrencyClass {
    fn from(effect: ToolEffect) -> Self {
        match effect {
            ToolEffect::ReadOnly => ConcurrencyClass::ReadOnlyParallel,
            ToolEffect::Mutating => ConcurrencyClass::Exclusive,
            ToolEffect::Keyed(k) => ConcurrencyClass::ResourceKeyed(k),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalPolicy {
    #[default]
    Never,
    OnRequest,
    Always,
}

#[derive(Clone, Default)]
pub struct ProgressSink {
    tx: Option<mpsc::UnboundedSender<ToolProgress>>,
}

impl std::fmt::Debug for ProgressSink {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProgressSink")
            .field("connected", &self.tx.is_some())
            .finish()
    }
}

impl ProgressSink {
    pub fn new(tx: mpsc::UnboundedSender<ToolProgress>) -> Self {
        Self { tx: Some(tx) }
    }

    pub fn noop() -> Self {
        Self { tx: None }
    }

    pub fn send(&self, progress: ToolProgress) {
        if let Some(ref tx) = self.tx {
            let _ = tx.send(progress);
        }
    }

    pub fn send_text(&self, message: impl Into<String>) {
        self.send(ToolProgress::text(message));
    }

    pub fn send_json(&self, data: Value) {
        self.send(ToolProgress::json(data));
    }
}

#[derive(Clone, Debug)]
pub struct ToolCx {
    pub call_id: String,
    pub instance_id: InstanceId,
    pub cancel: CancellationToken,
    pub progress: ProgressSink,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ToolOutput {
    pub content: Value,
    pub details: Value,
    pub profile_patch: Option<ProfilePatch>,
}

impl ToolOutput {
    pub fn text(text: impl Into<String>) -> Self {
        Self {
            content: Value::String(text.into()),
            details: Value::Null,
            profile_patch: None,
        }
    }

    pub fn json(content: Value) -> Self {
        Self {
            content,
            details: Value::Null,
            profile_patch: None,
        }
    }

    pub fn with_details(mut self, details: Value) -> Self {
        self.details = details;
        self
    }

    pub fn with_profile_patch(mut self, patch: ProfilePatch) -> Self {
        self.profile_patch = Some(patch);
        self
    }
}

impl From<String> for ToolOutput {
    fn from(s: String) -> Self {
        Self::text(s)
    }
}

impl From<&str> for ToolOutput {
    fn from(s: &str) -> Self {
        Self::text(s)
    }
}

impl From<Value> for ToolOutput {
    fn from(v: Value) -> Self {
        Self::json(v)
    }
}

#[derive(Debug, Error)]
pub enum ToolError {
    #[error("{0}")]
    Model(String),
    #[error("fatal tool error: {0}")]
    Fatal(String),
    #[error("tool suspended: {}", .0.prompt)]
    Suspend(PendingInteraction),
}

impl ToolError {
    pub fn model(msg: impl Into<String>) -> Self {
        Self::Model(msg.into())
    }

    pub fn fatal(msg: impl Into<String>) -> Self {
        Self::Fatal(msg.into())
    }

    pub fn suspend(interaction: PendingInteraction) -> Self {
        Self::Suspend(interaction)
    }
}

#[async_trait]
pub trait Tool: Send + Sync + 'static {
    type Args: DeserializeOwned + JsonSchema + Send;

    fn name(&self) -> &str;
    fn description(&self) -> &str;

    fn effect(&self) -> ToolEffect {
        ToolEffect::ReadOnly
    }

    fn trust(&self) -> TrustLevel {
        TrustLevel::Trusted
    }

    fn approval(&self) -> ApprovalPolicy {
        ApprovalPolicy::Never
    }

    fn deferred(&self) -> bool {
        false
    }

    fn speculative_safe(&self) -> bool {
        false
    }

    fn parameters(&self) -> Value {
        let schema = schemars::schema_for!(Self::Args);
        serde_json::to_value(schema).unwrap_or_else(|_| json!({ "type": "object" }))
    }

    async fn call(&self, args: Self::Args, cx: ToolCx) -> Result<ToolOutput, ToolError>;
}

pub fn tool_spec_of<T: Tool>(tool: &T) -> ToolSpec {
    ToolSpec {
        name: tool.name().to_string(),
        description: tool.description().to_string(),
        params_schema: tool.parameters(),
        concurrency: tool.effect().into(),
        trust: tool.trust(),
        deferred: tool.deferred(),
    }
}

pub(crate) const FATAL_TOOL_ERROR_PREFIX: &str = "\u{0000}__BORRIL_FATAL_TOOL_ERROR__:";

pub(crate) fn extract_fatal_tool_error(outcome: &ToolExecutionOutcome) -> Option<&str> {
    match outcome {
        ToolExecutionOutcome::Error { message } => message.strip_prefix(FATAL_TOOL_ERROR_PREFIX),
        _ => None,
    }
}

#[derive(Clone, Debug)]
pub struct ToolRegistrationMeta {
    pub spec: Option<ToolSpec>,
    pub approval: ApprovalPolicy,
    pub speculative_safe: bool,
}

impl Default for ToolRegistrationMeta {
    fn default() -> Self {
        Self {
            spec: None,
            approval: ApprovalPolicy::Never,
            speculative_safe: false,
        }
    }
}

pub type ToolProgressCallback = Arc<dyn Fn(&str, &str, &str, ToolProgress) + Send + Sync>;

pub struct TypedToolAdapter<T: Tool> {
    tool: Arc<T>,
    schema: Value,
    progress_sink: Option<ToolProgressCallback>,
}

impl<T: Tool> TypedToolAdapter<T> {
    pub fn new(tool: T) -> Self {
        let schema = tool.parameters();
        Self {
            tool: Arc::new(tool),
            schema,
            progress_sink: None,
        }
    }

    pub fn with_progress_callback(mut self, cb: ToolProgressCallback) -> Self {
        self.progress_sink = Some(cb);
        self
    }

    pub fn spec(&self) -> ToolSpec {
        tool_spec_of(self.tool.as_ref())
    }

    pub fn meta(&self) -> ToolRegistrationMeta {
        ToolRegistrationMeta {
            spec: Some(self.spec()),
            approval: self.tool.approval(),
            speculative_safe: self.tool.speculative_safe(),
        }
    }
}

#[async_trait]
impl<T: Tool> ToolHandler for TypedToolAdapter<T> {
    async fn execute(
        &self,
        ctx: &ActorContext,
        args: Value,
        _approved: bool,
    ) -> ToolExecutionOutcome {
        if let Err(errors) = validate_json_schema(&self.schema, &args) {
            return ToolExecutionOutcome::Error {
                message: format_validation_error(self.tool.name(), &errors, &args),
            };
        }

        let typed_args: T::Args = match T::Args::deserialize(&args) {
            Ok(parsed) => parsed,
            Err(e) => {
                return ToolExecutionOutcome::Error {
                    message: format_validation_error(self.tool.name(), &[e.to_string()], &args),
                };
            }
        };

        let call_id = ctx.tool_call_id.clone().unwrap_or_default();
        let (progress, forward_handle) = if let Some(ref cb) = self.progress_sink {
            let (tx, mut rx) = mpsc::unbounded_channel::<ToolProgress>();
            let cb = cb.clone();
            let turn_id = ctx.turn_id.clone();
            let cid = call_id.clone();
            let tname = self.tool.name().to_string();
            let h = tokio::spawn(async move {
                while let Some(prog) = rx.recv().await {
                    cb(&turn_id, &cid, &tname, prog);
                }
            });
            (ProgressSink::new(tx), Some(h))
        } else {
            (ProgressSink::noop(), None)
        };

        let cx = ToolCx {
            call_id,
            instance_id: ctx.instance_id.clone(),
            cancel: ctx.cancel.clone(),
            progress,
        };

        let res = self.tool.call(typed_args, cx).await;
        if let Some(h) = forward_handle {
            let _ = h.await;
        }

        match res {
            Ok(out) => {
                let raw_byte_len = serde_json::to_string(&out.content)
                    .map(|s| s.len())
                    .unwrap_or(0);
                ToolExecutionOutcome::Ok {
                    content: out.content,
                    raw_byte_len,
                    profile_patch: out.profile_patch,
                }
            }
            Err(ToolError::Model(msg)) => ToolExecutionOutcome::Error { message: msg },
            Err(ToolError::Fatal(msg)) => ToolExecutionOutcome::Error {
                message: format!("{FATAL_TOOL_ERROR_PREFIX}{msg}"),
            },
            Err(ToolError::Suspend(interaction)) => ToolExecutionOutcome::Suspend { interaction },
        }
    }
}
