use crate::typed_tool::{
    IntoToolOutput, Permission, Tool, ToolCx, ToolEffect, ToolError, ToolOutput,
};
use async_trait::async_trait;
use borril_kernel::{Recovery, RuleSubject, TrustLevel};
use futures::future::BoxFuture;
use schemars::JsonSchema;
use serde::de::DeserializeOwned;
use std::future::Future;
use std::sync::Arc;

type Handler<A> =
    Arc<dyn Fn(A, ToolCx) -> BoxFuture<'static, Result<ToolOutput, ToolError>> + Send + Sync>;

/// A tool built from an async function by [`tool_fn`].
///
/// Register it with [`RuntimeBuilder::tool`](crate::RuntimeBuilder::tool) or attach it to an
/// agent with [`AgentDef::with_tool`](crate::AgentDef::with_tool). The modifiers set the same
/// policies a [`Tool`] implementation would override.
pub struct FnTool<A> {
    name: String,
    description: String,
    effect: ToolEffect,
    trust: TrustLevel,
    permission: Permission,
    deferred: bool,
    speculative_safe: bool,
    runs_in_plan_mode: bool,
    sends_data: bool,
    rule_subject: Option<RuleSubject>,
    recovery: Recovery,
    timeout: Option<std::time::Duration>,
    handler: Handler<A>,
}

impl<A> Clone for FnTool<A> {
    fn clone(&self) -> Self {
        Self {
            name: self.name.clone(),
            description: self.description.clone(),
            effect: self.effect.clone(),
            trust: self.trust,
            permission: self.permission,
            deferred: self.deferred,
            speculative_safe: self.speculative_safe,
            runs_in_plan_mode: self.runs_in_plan_mode,
            sends_data: self.sends_data,
            rule_subject: self.rule_subject.clone(),
            recovery: self.recovery,
            timeout: self.timeout,
            handler: self.handler.clone(),
        }
    }
}

impl<A> std::fmt::Debug for FnTool<A> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FnTool")
            .field("name", &self.name)
            .field("effect", &self.effect)
            .field("trust", &self.trust)
            .field("permission", &self.permission)
            .field("deferred", &self.deferred)
            .finish_non_exhaustive()
    }
}

/// Defines a tool from a name and an async function of its arguments.
///
/// The arguments type derives `Deserialize` and `JsonSchema`. Its `///` doc comment becomes
/// the tool description and its field doc comments become the parameter descriptions. The
/// function returns `Result<T, ToolError>`, where `T` is any `Serialize` value, a `String`, or
/// a [`ToolOutput`]. `?` converts `String`, `&str`, `std::io::Error` and `serde_json::Error`
/// into errors the model sees; use `.map_err(ToolError::model)` for other error types.
///
/// The tool is read-only, trusted and needs no approval until a modifier says otherwise.
///
/// # Examples
///
/// ```
/// use borril_providers::{ProviderEvent, ScriptedProvider};
/// use borril_runtime::prelude::*;
/// use std::sync::Arc;
///
/// /// Add two integers.
/// #[derive(serde::Deserialize, JsonSchema)]
/// struct AddArgs {
///     /// First addend.
///     a: i64,
///     /// Second addend.
///     b: i64,
/// }
///
/// async fn add(args: AddArgs, _cx: ToolCx) -> Result<i64, ToolError> {
///     args.a.checked_add(args.b).ok_or_else(|| "sum overflows".into())
/// }
///
/// # #[tokio::main]
/// # async fn main() -> Result<(), Box<dyn std::error::Error>> {
/// let provider = Arc::new(ScriptedProvider::new(
///     "mock",
///     vec![
///         vec![
///             ProviderEvent::ToolCallReady {
///                 index: 0,
///                 call_id: "call_1".into(),
///                 name: "add".into(),
///                 args: json!({ "a": 2, "b": 3 }),
///             },
///             ProviderEvent::Completed {
///                 stop_reason: borril_kernel::StopReason::ToolUse,
///                 usage: TokenUsage::default(),
///             },
///         ],
///         vec![
///             ProviderEvent::TextDelta("2 + 3 = 5".into()),
///             ProviderEvent::Completed {
///                 stop_reason: borril_kernel::StopReason::EndTurn,
///                 usage: TokenUsage::default(),
///             },
///         ],
///     ],
/// ));
///
/// let rt = BorrilRuntime::builder()
///     .provider(provider)
///     .agent(
///         AgentDef::new("calculator")
///             .model("mock/demo-1")
///             .with_tool(tool_fn("add", add)),
///     )
///     .build()
///     .await?;
///
/// let result = rt.session("calculator", "user-1").run("What is 2 + 3?").await?;
/// assert_eq!(result.text, "2 + 3 = 5");
/// rt.shutdown().await;
/// # Ok(())
/// # }
/// ```
///
/// Closures work too:
///
/// ```
/// use borril_runtime::prelude::*;
///
/// /// Look up an order by id.
/// #[derive(serde::Deserialize, JsonSchema)]
/// struct OrderArgs {
///     /// Order id, e.g. "A-1001".
///     id: String,
/// }
///
/// let lookup = tool_fn("lookup_order", |args: OrderArgs, _cx| async move {
///     Ok(json!({ "id": args.id, "status": "shipped" }))
/// });
/// let cancel = tool_fn("cancel_order", |args: OrderArgs, _cx| async move {
///     Ok(format!("cancelled {}", args.id))
/// })
/// .description("Cancel an order that has not shipped.")
/// .mutating()
/// .permission(Permission::Ask);
/// # let _ = (lookup, cancel);
/// ```
pub fn tool_fn<A, F, Fut, R>(name: impl Into<String>, handler: F) -> FnTool<A>
where
    A: DeserializeOwned + JsonSchema + Send + 'static,
    F: Fn(A, ToolCx) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<R, ToolError>> + Send + 'static,
    R: IntoToolOutput,
{
    let handler: Handler<A> = Arc::new(move |args, cx| {
        let fut = handler(args, cx);
        Box::pin(async move { fut.await?.into_tool_output() })
    });
    FnTool {
        name: name.into(),
        description: String::new(),
        effect: ToolEffect::ReadOnly,
        trust: TrustLevel::Trusted,
        permission: Permission::default(),
        deferred: false,
        speculative_safe: false,
        runs_in_plan_mode: false,
        sends_data: false,
        rule_subject: None,
        recovery: Recovery::Manual,
        timeout: None,
        handler,
    }
}

impl<A> FnTool<A> {
    /// Sets the tool description, replacing the doc comment on the arguments type.
    pub fn description(mut self, description: impl Into<String>) -> Self {
        self.description = description.into();
        self
    }

    /// Sets how the tool's calls may run alongside others in one batch.
    pub fn effect(mut self, effect: ToolEffect) -> Self {
        self.effect = effect;
        self
    }

    /// Marks the tool as side-effect free, so its calls may run in parallel. This is the default.
    pub fn read_only(self) -> Self {
        self.effect(ToolEffect::ReadOnly)
    }

    /// Marks the tool as changing state, so its calls run one at a time and, unless the tool's
    /// permission is [`Permission::Allow`], need approval.
    pub fn mutating(self) -> Self {
        self.effect(ToolEffect::Mutating)
    }

    /// Serializes the tool's calls with other calls that share `key`.
    pub fn keyed(self, key: impl Into<String>) -> Self {
        self.effect(ToolEffect::Keyed(key.into()))
    }

    /// Sets when a call must wait for approval before it runs.
    ///
    /// Defaults to [`Permission::AskIfMutating`]: a mutating call is reviewed by the judge,
    /// a person or nobody, as the permission mode says. [`Permission::Allow`] runs every call
    /// without review.
    pub fn permission(mut self, permission: Permission) -> Self {
        self.permission = permission;
        self
    }

    /// Sets how far the tool's output is trusted.
    pub fn trust(mut self, trust: TrustLevel) -> Self {
        self.trust = trust;
        self
    }

    /// Marks the tool's output as untrusted external content, which the model sees marked as
    /// data and the permission judge is never shown.
    pub fn untrusted(self) -> Self {
        self.trust(TrustLevel::UntrustedExternal)
    }

    /// Lists the tool by name only; the model finds it with `search_tools` and runs it with
    /// `call_tool`.
    pub fn deferred(mut self) -> Self {
        self.deferred = true;
        self
    }

    /// Lets the runtime start a read-only call as soon as the model emits it, before the model
    /// response finishes.
    pub fn speculative_safe(mut self) -> Self {
        self.speculative_safe = true;
        self
    }

    /// Declares that the tool keeps plan mode's promise itself, so plan mode runs its calls
    /// instead of refusing them.
    ///
    /// When [`ToolCx::plan_mode`](crate::ToolCx::plan_mode) is set, the tool must change
    /// nothing, or suspend with [`ToolError::suspend`](crate::ToolError::suspend) to ask a
    /// person first. In plan mode, allow rules and session grants never approve its calls, so
    /// [`ToolCx::approved`](crate::ToolCx::approved) is set only by a person's or the host's
    /// answer. Only mutating tools need it: read-only tools run in plan mode anyway.
    pub fn runs_in_plan_mode(mut self) -> Self {
        self.runs_in_plan_mode = true;
        self
    }

    /// Declares that a call can send data off the machine, such as a fetch, a search or a
    /// call to a remote service.
    ///
    /// A call that carries a secret value the conversation read asks a person first, in every
    /// permission mode, so text injected into the context can't send a secret off the machine.
    pub fn sends_data(mut self) -> Self {
        self.sends_data = true;
        self
    }

    /// Declares the argument that permission rule patterns match, such as the path in
    /// `edit(src/**)` or the command in `bash(git status*)`.
    pub fn rule_subject(mut self, subject: RuleSubject) -> Self {
        self.rule_subject = Some(subject);
        self
    }

    /// Declares the longest a call may run, in place of the runtime's
    /// [`tool_timeout`](crate::RuntimeBuilder::tool_timeout) and capped at its
    /// [`max_tool_timeout`](crate::RuntimeBuilder::max_tool_timeout).
    pub fn timeout(mut self, timeout: std::time::Duration) -> Self {
        self.timeout = Some(timeout);
        self
    }

    /// Declares what a restart does with a call that was interrupted before its result was
    /// stored. Defaults to [`Recovery::Manual`], which ends the turn with `RecoveryRequired`.
    ///
    /// [`Recovery::Rerun`] runs the call again with the same
    /// [`ToolCx::call_id`](crate::ToolCx::call_id), so declare it only for a tool whose repeated
    /// calls have no further effect. [`Recovery::Report`] tells the model the call may have run
    /// and lets the turn go on.
    ///
    /// # Examples
    ///
    /// ```
    /// use borril_runtime::{Recovery, tool_fn};
    ///
    /// #[derive(serde::Deserialize, schemars::JsonSchema)]
    /// struct Lookup {
    ///     /// Order to look up.
    ///     order_id: String,
    /// }
    ///
    /// let tool = tool_fn("order_status", |args: Lookup, _cx| async move {
    ///     Ok(format!("{} has shipped", args.order_id))
    /// })
    /// .recovery(Recovery::Rerun);
    /// ```
    pub fn recovery(mut self, recovery: Recovery) -> Self {
        self.recovery = recovery;
        self
    }
}

#[async_trait]
impl<A> Tool for FnTool<A>
where
    A: DeserializeOwned + JsonSchema + Send + 'static,
{
    type Args = A;

    fn name(&self) -> &str {
        &self.name
    }

    fn description(&self) -> &str {
        &self.description
    }

    fn effect(&self) -> ToolEffect {
        self.effect.clone()
    }

    fn trust(&self) -> TrustLevel {
        self.trust
    }

    fn permission(&self) -> Permission {
        self.permission
    }

    fn deferred(&self) -> bool {
        self.deferred
    }

    fn speculative_safe(&self) -> bool {
        self.speculative_safe
    }

    fn runs_in_plan_mode(&self) -> bool {
        self.runs_in_plan_mode
    }

    fn sends_data(&self) -> bool {
        self.sends_data
    }

    fn rule_subject(&self) -> Option<RuleSubject> {
        self.rule_subject.clone()
    }

    fn recovery(&self) -> Recovery {
        self.recovery
    }

    fn timeout(&self) -> Option<std::time::Duration> {
        self.timeout
    }

    async fn call(&self, args: A, cx: ToolCx) -> Result<ToolOutput, ToolError> {
        (self.handler)(args, cx).await
    }
}
