use crate::context::ActorContext;
use crate::events::ToolProgress;
use crate::receipt::ReceiptSink;
use crate::schema::{format_validation_error, validate_json_schema};
use crate::tools::ToolHandler;
use async_trait::async_trait;
use borril_kernel::{
    ConcurrencyClass, ContentPart, InstanceId, PendingInteraction, ProfilePatch, Recovery,
    RuleSubject, ScopedRule, ToolDetail, ToolExecutionOutcome, ToolSpec, TrustLevel,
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

pub use borril_kernel::Permission;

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

/// What a typed tool knows about the call it is running for.
#[derive(Clone, Debug)]
pub struct ToolCx {
    /// ID of the tool call, unique within the turn.
    pub call_id: String,
    /// ID of the turn the call belongs to.
    pub turn_id: String,
    /// The instance whose model made the call. For a subagent, its own instance.
    pub instance_id: InstanceId,
    /// The session the call belongs to: the instance a host talks to through
    /// [`BorrilRuntime::session`](crate::BorrilRuntime::session). For a subagent's call, it is
    /// the session that started the subagent, so `session.key` names the user or conversation
    /// whose data a tool should use.
    pub session: InstanceId,
    /// The session's turn the call belongs to. For a subagent's call, the turn of the
    /// session that started the subagent; otherwise the same as `turn_id`.
    pub session_turn_id: String,
    /// Cancelled when the turn is cancelled or the call times out.
    pub cancel: CancellationToken,
    /// Sends progress updates to the host while the tool runs.
    pub progress: ProgressSink,
    /// Sends notices the model reads at its next call, even after this call has returned.
    pub notices: NoticeSink,
    /// Records secret values the call read, for the session's later calls to be checked
    /// against.
    pub secrets: SecretSink,
    /// The permission rules in effect for the session when the call started, in the order
    /// they are tried.
    pub permission_rules: Arc<Vec<ScopedRule>>,
    /// Whether a person, the judge or the host approved this call, either before it ran or
    /// after the tool suspended it with [`ToolError::suspend`]. A tool that suspends to ask
    /// about something it found while running runs again with this set once the answer is
    /// yes; it should remember what it asked about, because an approval given before the
    /// call ran sets this too.
    pub approved: bool,
    /// Whether the call runs in plan mode. A tool declared with
    /// [`FnTool::runs_in_plan_mode`](crate::FnTool::runs_in_plan_mode) must then change
    /// nothing, or suspend to ask a person first.
    pub plan_mode: bool,
    /// Whether a person or the host approved this specific call, rather than only the judge.
    ///
    /// A call that runs under a grant or a permission rule, even one a person added, leaves
    /// this unset, because nobody looked at it. Implies [`approved`](Self::approved).
    pub approved_by_person: bool,
    receipts: ReceiptSink,
    pub(crate) fence: u64,
    known_secrets: Vec<String>,
    notebook: Option<crate::notebook::NotebookHandle>,
}

impl ToolCx {
    /// Records that the call took effect, and returns once the record is durable.
    ///
    /// Call it right after an effect that must not happen twice, such as a payment, with what
    /// the model should know about it. If the call is then cut off, by a restart, a timeout or
    /// a panic, the model gets the receipt as the call's result and the turn goes on, whatever
    /// the tool's [`recovery`](Tool::recovery) says. A call that returns gives its own result
    /// as usual, and a call that fails gives its error with the receipt. A second receipt
    /// replaces the first.
    ///
    /// A crash between the effect and the receipt still leaves the outcome unknown.
    ///
    /// # Errors
    ///
    /// Returns [`ToolError::Model`] when the receipt can't be serialized or stored. The effect
    /// has still happened, so return a result that says so rather than failing the call.
    ///
    /// # Examples
    ///
    /// ```
    /// use borril_runtime::{ToolCx, ToolError};
    /// use serde_json::json;
    ///
    /// async fn refund(order: String, cx: ToolCx) -> Result<String, ToolError> {
    ///     let refund_id = format!("re_{order}");
    ///     cx.receipt(json!({ "refund_id": refund_id })).await?;
    ///     Ok(format!("Refunded {order} as {refund_id}."))
    /// }
    /// ```
    pub async fn receipt(&self, content: impl Serialize) -> Result<(), ToolError> {
        let content = serde_json::to_value(content)?;
        self.receipts
            .record(content)
            .await
            .map_err(ToolError::model)
    }

    /// Applies the session's permission rules to `args` as if the model had called
    /// `tool_name` with them.
    ///
    /// A tool that resolves an argument further than the model wrote it, such as a path
    /// through a symbolic link, calls this with the resolved value so a deny rule on what
    /// the call really touches still applies.
    pub fn rule_verdict(
        &self,
        tool_name: &str,
        args: &Value,
        subject: Option<&RuleSubject>,
    ) -> borril_kernel::RuleVerdict {
        borril_kernel::evaluate_rules(
            &self.permission_rules,
            tool_name,
            args,
            subject,
            crate::permissions::home_dir().as_deref(),
        )
    }

    /// Returns the secret values known when the call started: the credentials from the
    /// host's environment and the values earlier calls recorded with [`secrets`](Self::secrets),
    /// longest first.
    ///
    /// The runtime masks these values in tool results and errors, so a tool that reads its own
    /// output or checks that a write does not put `***` in place of a masked value applies the
    /// same values. Values shorter than
    /// [`MIN_SECRET_CHARS`](borril_kernel::MIN_SECRET_CHARS) are not included.
    pub fn known_secret_values(&self) -> &[String] {
        &self.known_secrets
    }

    /// Returns a handle to the active session's notebook when the agent enables `notebook`, or
    /// `None` when disabled.
    pub fn notebook(&self) -> Option<&crate::notebook::NotebookHandle> {
        self.notebook.as_ref()
    }
}

/// What a tool returns: the content the model reads, and display details it never sees.
#[derive(Clone, Debug, PartialEq)]
pub struct ToolOutput {
    /// The result the model reads.
    pub content: Value,
    /// Display data for user interfaces, or `null` for none. It travels on
    /// [`AgentEvent::ToolCallFinished`](crate::AgentEvent::ToolCallFinished) and the wire's
    /// `tool.finished`, and is kept in the history entry's metadata, but is never sent to the
    /// model. Prefer the [`ToolDetail`] vocabulary; details over
    /// [`MAX_TOOL_DETAILS_BYTES`](borril_kernel::MAX_TOOL_DETAILS_BYTES) are stored as an
    /// artifact and replaced by a [`ToolDetail::Truncated`] that names it.
    pub details: Value,
    /// A change to the session's core profile that the call asks for.
    pub profile_patch: Option<ProfilePatch>,
    /// Multimodal attachments (such as images) sent to the model alongside `content`.
    pub attachments: Vec<ContentPart>,
}

impl ToolOutput {
    /// Returns an output whose content is `text`.
    pub fn text(text: impl Into<String>) -> Self {
        Self {
            content: Value::String(text.into()),
            details: Value::Null,
            profile_patch: None,
            attachments: Vec::new(),
        }
    }

    /// Returns an output whose content is `content`.
    pub fn json(content: Value) -> Self {
        Self {
            content,
            details: Value::Null,
            profile_patch: None,
            attachments: Vec::new(),
        }
    }

    /// Replaces the display details with any JSON value.
    pub fn with_details(mut self, details: Value) -> Self {
        self.details = details;
        self
    }

    /// Adds one detail from the shared vocabulary. A second detail turns the details into an
    /// array.
    ///
    /// # Examples
    ///
    /// ```
    /// use borril_runtime::{ToolDetail, ToolOutput};
    ///
    /// let out = ToolOutput::text("Edited src/main.rs").with_detail(ToolDetail::Diff {
    ///     path: "src/main.rs".into(),
    ///     diff: "@@ -1 +1 @@\n-old\n+new\n".into(),
    /// });
    /// assert_eq!(out.details["type"], "diff");
    /// ```
    pub fn with_detail(mut self, detail: ToolDetail) -> Self {
        let detail = detail.to_value();
        self.details = match std::mem::take(&mut self.details) {
            Value::Null => detail,
            Value::Array(mut items) => {
                items.push(detail);
                Value::Array(items)
            }
            other => Value::Array(vec![other, detail]),
        };
        self
    }

    /// Asks for a change to the session's core profile.
    ///
    /// The change is kept only when the call was reviewed and approved, by the judge in
    /// `auto` or a person in `ask`, or when the session runs in `allow_all`. A tool that
    /// writes the profile is declared mutating and keeps its default permission.
    pub fn with_profile_patch(mut self, patch: ProfilePatch) -> Self {
        self.profile_patch = Some(patch);
        self
    }

    /// Attaches an image (base64 data or URL) alongside the tool's text/JSON content.
    pub fn with_image(
        mut self,
        media_type: impl Into<String>,
        data_or_url: impl Into<String>,
    ) -> Self {
        self.attachments.push(ContentPart::Image {
            media_type: media_type.into(),
            data_or_url: data_or_url.into(),
        });
        self
    }

    /// Attaches a document (such as a PDF, base64 data or URL) alongside the tool's content.
    pub fn with_document(
        mut self,
        media_type: impl Into<String>,
        data_or_url: impl Into<String>,
        filename: Option<String>,
    ) -> Self {
        self.attachments.push(ContentPart::Document {
            media_type: media_type.into(),
            data_or_url: data_or_url.into(),
            filename,
        });
        self
    }

    /// Attaches an audio clip (base64 data or URL) alongside the tool's content.
    pub fn with_audio(
        mut self,
        media_type: impl Into<String>,
        data_or_url: impl Into<String>,
    ) -> Self {
        self.attachments.push(ContentPart::Audio {
            media_type: media_type.into(),
            data_or_url: data_or_url.into(),
        });
        self
    }

    /// Attaches a multimodal content part alongside the tool's text/JSON content.
    pub fn with_attachment(mut self, part: ContentPart) -> Self {
        self.attachments.push(part);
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
    /// Creates an error the model sees as the tool result, so it can correct its call and retry.
    ///
    /// Accepts any displayable value, so `.map_err(ToolError::model)?` works on most errors.
    pub fn model(msg: impl std::fmt::Display) -> Self {
        Self::Model(msg.to_string())
    }

    /// Creates an error that ends the turn instead of being shown to the model.
    pub fn fatal(msg: impl std::fmt::Display) -> Self {
        Self::Fatal(msg.to_string())
    }

    pub fn suspend(interaction: PendingInteraction) -> Self {
        Self::Suspend(interaction)
    }
}

impl From<String> for ToolError {
    fn from(msg: String) -> Self {
        Self::Model(msg)
    }
}

impl From<&str> for ToolError {
    fn from(msg: &str) -> Self {
        Self::Model(msg.to_string())
    }
}

impl From<std::io::Error> for ToolError {
    fn from(error: std::io::Error) -> Self {
        Self::model(error)
    }
}

impl From<serde_json::Error> for ToolError {
    fn from(error: serde_json::Error) -> Self {
        Self::model(error)
    }
}

impl From<Box<dyn std::error::Error + Send + Sync>> for ToolError {
    fn from(error: Box<dyn std::error::Error + Send + Sync>) -> Self {
        match error.downcast::<ToolError>() {
            Ok(tool_error) => *tool_error,
            Err(other) => Self::model(other),
        }
    }
}

/// Converts what a tool returns into the [`ToolOutput`] sent back to the model.
///
/// Any `Serialize` value becomes JSON content, and a `String` becomes text. Return a
/// [`ToolOutput`] directly to attach details or a profile patch.
pub trait IntoToolOutput {
    /// Converts the value, failing with a fatal error if it cannot be serialized.
    ///
    /// # Errors
    ///
    /// Returns [`ToolError::Fatal`] when the value does not serialize to JSON.
    fn into_tool_output(self) -> Result<ToolOutput, ToolError>;
}

impl IntoToolOutput for ToolOutput {
    fn into_tool_output(self) -> Result<ToolOutput, ToolError> {
        Ok(self)
    }
}

impl<T: Serialize> IntoToolOutput for T {
    fn into_tool_output(self) -> Result<ToolOutput, ToolError> {
        serde_json::to_value(self)
            .map(ToolOutput::json)
            .map_err(|e| ToolError::fatal(format!("tool output is not serializable: {e}")))
    }
}

const STRIPPED_INT_FORMATS: &[&str] = &[
    "uint", "uint8", "uint16", "uint32", "uint64", "int", "int8", "int16", "int32", "int64",
];

fn collapse_nullable_property(node: &mut Value) {
    let Some(map) = node.as_object_mut() else {
        return;
    };
    if let Some(Value::Array(types)) = map.get("type") {
        let non_null: Vec<Value> = types
            .iter()
            .filter(|t| t.as_str() != Some("null"))
            .cloned()
            .collect();
        if non_null.len() != types.len() {
            match non_null.as_slice() {
                [single] => {
                    map.insert("type".into(), single.clone());
                }
                many if !many.is_empty() => {
                    map.insert("type".into(), Value::Array(non_null));
                }
                _ => {}
            }
        }
    }
    if let Some(Value::Array(branches)) = map.get("anyOf") {
        let non_null: Vec<Value> = branches
            .iter()
            .filter(|b| {
                !b.as_object().is_some_and(|m| {
                    m.len() == 1 && m.get("type").and_then(Value::as_str) == Some("null")
                })
            })
            .cloned()
            .collect();
        if non_null.len() == 1
            && non_null.len() < branches.len()
            && let Value::Object(branch_map) = non_null.into_iter().next().unwrap()
        {
            map.remove("anyOf");
            for (k, v) in branch_map {
                map.entry(k).or_insert(v);
            }
        }
    }
    if map.get("default").is_some_and(Value::is_null) {
        map.remove("default");
    }
}

fn compact_tool_schema(node: &mut Value) {
    let Some(map) = node.as_object_mut() else {
        return;
    };
    if let Some(fmt) = map.get("format").and_then(Value::as_str)
        && STRIPPED_INT_FORMATS.contains(&fmt)
    {
        map.remove("format");
    }
    let required: std::collections::HashSet<String> = map
        .get("required")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(ToString::to_string)
                .collect()
        })
        .unwrap_or_default();
    if let Some(Value::Object(props)) = map.get_mut("properties") {
        for (name, prop_schema) in props.iter_mut() {
            if !required.contains(name) {
                collapse_nullable_property(prop_schema);
            }
            compact_tool_schema(prop_schema);
        }
    }
    if let Some(items) = map.get_mut("items") {
        compact_tool_schema(items);
    }
    for key in ["$defs", "definitions"] {
        if let Some(Value::Object(defs)) = map.get_mut(key) {
            for def in defs.values_mut() {
                compact_tool_schema(def);
            }
        }
    }
    for key in ["anyOf", "oneOf", "allOf"] {
        if let Some(Value::Array(arr)) = map.get_mut(key) {
            for sub in arr.iter_mut() {
                compact_tool_schema(sub);
            }
        }
    }
}

fn resolve_schema_ref<'a>(root: &'a Value, schema: &'a Value) -> &'a Value {
    if let Some(ref_str) = schema.get("$ref").and_then(Value::as_str)
        && let Some(pointer) = ref_str.strip_prefix('#')
        && !pointer.is_empty()
        && let Some(target) = root.pointer(pointer)
    {
        return target;
    }
    schema
}

#[derive(Default)]
struct ObjectShape<'a> {
    properties: std::collections::BTreeMap<&'a str, Vec<&'a Value>>,
    required: std::collections::HashSet<&'a str>,
    items: Vec<&'a Value>,
}

fn collect_object_shape<'a>(
    root: &'a Value,
    schema: &'a Value,
    shape: &mut ObjectShape<'a>,
    depth: usize,
) {
    if depth > 32 {
        return;
    }
    let schema = resolve_schema_ref(root, schema);
    if let Some(props) = schema.get("properties").and_then(Value::as_object) {
        for (name, prop_schema) in props {
            shape
                .properties
                .entry(name.as_str())
                .or_default()
                .push(prop_schema);
        }
    }
    if let Some(required) = schema.get("required").and_then(Value::as_array) {
        shape
            .required
            .extend(required.iter().filter_map(Value::as_str));
    }
    if let Some(items) = schema.get("items") {
        shape.items.push(items);
    }
    if let Some(branches) = schema.get("allOf").and_then(Value::as_array) {
        for branch in branches {
            collect_object_shape(root, branch, shape, depth + 1);
        }
    }
    for key in ["anyOf", "oneOf"] {
        let Some(branches) = schema.get(key).and_then(Value::as_array) else {
            continue;
        };
        let alternatives: Vec<ObjectShape<'a>> = branches
            .iter()
            .map(|branch| {
                let mut alt = ObjectShape::default();
                collect_object_shape(root, branch, &mut alt, depth + 1);
                alt
            })
            .collect();
        for alt in &alternatives {
            for name in &alt.required {
                if alternatives
                    .iter()
                    .filter(|other| other.properties.contains_key(name))
                    .all(|other| other.required.contains(name))
                {
                    shape.required.insert(*name);
                }
            }
        }
        for alt in alternatives {
            for (name, schemas) in alt.properties {
                shape.properties.entry(name).or_default().extend(schemas);
            }
            shape.items.extend(alt.items);
        }
    }
}

fn strip_with_schemas(root: &Value, schemas: &[&Value], value: &Value) -> Value {
    match schemas {
        [] => value.clone(),
        [only] => strip_null_optional_fields(root, only, value),
        many => {
            let combined = Value::Object(serde_json::Map::from_iter([(
                "anyOf".to_string(),
                Value::Array(many.iter().map(|s| (*s).clone()).collect()),
            )]));
            strip_null_optional_fields(root, &combined, value)
        }
    }
}

fn strip_null_optional_fields(root: &Value, schema: &Value, value: &Value) -> Value {
    let mut shape = ObjectShape::default();
    collect_object_shape(root, schema, &mut shape, 0);
    match value {
        Value::Object(map) => {
            let mut out = serde_json::Map::with_capacity(map.len());
            for (k, v) in map {
                let prop_schemas = shape.properties.get(k.as_str());
                if v.is_null() && !shape.required.contains(k.as_str()) && prop_schemas.is_some() {
                    continue;
                }
                let next = match prop_schemas {
                    Some(schemas) => strip_with_schemas(root, schemas, v),
                    None => v.clone(),
                };
                out.insert(k.clone(), next);
            }
            Value::Object(out)
        }
        Value::Array(items) => Value::Array(
            items
                .iter()
                .map(|item| strip_with_schemas(root, &shape.items, item))
                .collect(),
        ),
        other => other.clone(),
    }
}

/// Returns the compacted JSON schema of a tool's arguments and the description written on the type.
///
/// The schema is what providers receive as the tool's parameters: `$schema`, `title`, the
/// top-level `description`, redundant integer `format` tags and `"null"` branches on optional
/// properties are removed. The description is the `///` doc comment on the type, and field doc
/// comments stay in the schema as parameter descriptions.
///
/// # Examples
///
/// ```
/// use borril_runtime::prelude::*;
///
/// /// Fetch current weather for a city.
/// #[derive(serde::Deserialize, JsonSchema)]
/// struct WeatherArgs {
///     /// City name, e.g. "Paris".
///     city: String,
/// }
///
/// let (schema, description) = borril_runtime::args_schema::<WeatherArgs>();
/// assert_eq!(description.as_deref(), Some("Fetch current weather for a city."));
/// assert_eq!(schema["properties"]["city"]["description"], "City name, e.g. \"Paris\".");
/// assert!(schema.get("title").is_none());
/// ```
pub fn args_schema<A: JsonSchema>() -> (Value, Option<String>) {
    let mut schema = serde_json::to_value(schemars::schema_for!(A))
        .unwrap_or_else(|_| json!({ "type": "object" }));
    let mut description = None;
    if let Value::Object(map) = &mut schema {
        map.remove("$schema");
        map.remove("title");
        if let Some(Value::String(text)) = map.remove("description") {
            description = Some(text);
        }
    }
    compact_tool_schema(&mut schema);
    if schema == Value::Bool(true) || schema.as_object().is_some_and(serde_json::Map::is_empty) {
        schema = json!({ "type": "object" });
    }
    (schema, description)
}

pub(crate) fn check_object_parameters(spec: &ToolSpec) -> Result<(), String> {
    if spec.params_schema.get("type").and_then(Value::as_str) == Some("object") {
        return Ok(());
    }
    Err(format!(
        "tool '{}' must take a JSON object as its arguments, but its parameter schema has no top-level \"type\": \"object\", which model providers refuse; make its arguments a struct with named fields and put an enum or a single value in one of them",
        spec.name
    ))
}

/// A tool the model can call, with typed, schema-validated arguments.
///
/// Most tools are simpler to write with [`tool_fn`]. Implement this trait when a tool carries
/// its own state or needs to compute its name, schema or policies.
///
/// The tool description defaults to the `///` doc comment on `Args`, and each field's doc
/// comment becomes that parameter's description.
///
/// # Examples
///
/// ```
/// use borril_runtime::prelude::*;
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
/// struct Add;
///
/// #[async_trait]
/// impl Tool for Add {
///     type Args = AddArgs;
///
///     fn name(&self) -> &str {
///         "add"
///     }
///
///     async fn call(&self, args: AddArgs, _cx: ToolCx) -> Result<ToolOutput, ToolError> {
///         Ok(ToolOutput::json(json!({ "sum": args.a + args.b })))
///     }
/// }
///
/// let spec = borril_runtime::tool_spec_of(&Add);
/// assert_eq!(spec.description, "Add two integers.");
/// ```
#[async_trait]
pub trait Tool: Send + Sync + 'static {
    type Args: DeserializeOwned + JsonSchema + Send;

    /// Returns the name the model calls the tool by.
    fn name(&self) -> &str;

    /// Returns the tool description shown to the model.
    ///
    /// Defaults to empty, which makes [`tool_spec_of`] use the doc comment on `Args`.
    fn description(&self) -> &str {
        ""
    }

    fn effect(&self) -> ToolEffect {
        ToolEffect::ReadOnly
    }

    fn trust(&self) -> TrustLevel {
        TrustLevel::Trusted
    }

    /// Returns when a call must wait for approval. Defaults to [`Permission::AskIfMutating`].
    fn permission(&self) -> Permission {
        Permission::default()
    }

    fn deferred(&self) -> bool {
        false
    }

    fn speculative_safe(&self) -> bool {
        false
    }

    /// Returns whether the tool keeps plan mode's promise itself: with
    /// [`ToolCx::plan_mode`] set it changes nothing, or suspends to ask a person first. Plan
    /// mode refuses the calls of mutating tools that return `false`.
    fn runs_in_plan_mode(&self) -> bool {
        false
    }

    /// Returns whether a call can send data off the machine, such as a fetch, a search or a
    /// call to a remote service. A call that carries a secret value the conversation read asks
    /// a person first.
    fn sends_data(&self) -> bool {
        false
    }

    /// Returns the argument that permission rule patterns match, or `None` when rules on the
    /// tool can only name the tool.
    fn rule_subject(&self) -> Option<RuleSubject> {
        None
    }

    /// Returns what a restart does with a call that was interrupted before its result was
    /// stored. Defaults to [`Recovery::Manual`]: the turn ends with `RecoveryRequired`.
    fn recovery(&self) -> Recovery {
        Recovery::Manual
    }

    /// Returns the longest a call may run, or `None` to use the runtime's
    /// [`tool_timeout`](crate::RuntimeBuilder::tool_timeout).
    ///
    /// The runtime caps the declared time at its
    /// [`max_tool_timeout`](crate::RuntimeBuilder::max_tool_timeout).
    fn timeout(&self) -> Option<std::time::Duration> {
        None
    }

    /// Returns the JSON schema of the arguments, as built by [`args_schema`].
    fn parameters(&self) -> Value {
        args_schema::<Self::Args>().0
    }

    async fn call(&self, args: Self::Args, cx: ToolCx) -> Result<ToolOutput, ToolError>;
}

#[async_trait]
impl<T: Tool> Tool for Arc<T> {
    type Args = T::Args;

    fn name(&self) -> &str {
        self.as_ref().name()
    }

    fn description(&self) -> &str {
        self.as_ref().description()
    }

    fn effect(&self) -> ToolEffect {
        self.as_ref().effect()
    }

    fn trust(&self) -> TrustLevel {
        self.as_ref().trust()
    }

    fn permission(&self) -> Permission {
        self.as_ref().permission()
    }

    fn deferred(&self) -> bool {
        self.as_ref().deferred()
    }

    fn speculative_safe(&self) -> bool {
        self.as_ref().speculative_safe()
    }

    fn runs_in_plan_mode(&self) -> bool {
        self.as_ref().runs_in_plan_mode()
    }

    fn sends_data(&self) -> bool {
        self.as_ref().sends_data()
    }

    fn rule_subject(&self) -> Option<RuleSubject> {
        self.as_ref().rule_subject()
    }

    fn recovery(&self) -> Recovery {
        self.as_ref().recovery()
    }

    fn timeout(&self) -> Option<std::time::Duration> {
        self.as_ref().timeout()
    }

    fn parameters(&self) -> Value {
        self.as_ref().parameters()
    }

    async fn call(&self, args: Self::Args, cx: ToolCx) -> Result<ToolOutput, ToolError> {
        self.as_ref().call(args, cx).await
    }
}

/// Builds the spec the kernel and providers see for a tool.
///
/// An empty [`Tool::description`] is replaced by the doc comment on the tool's `Args` type.
pub fn tool_spec_of<T: Tool>(tool: &T) -> ToolSpec {
    let description = match tool.description() {
        "" => args_schema::<T::Args>().1.unwrap_or_default(),
        text => text.to_string(),
    };
    ToolSpec {
        name: tool.name().to_string(),
        description,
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

pub(crate) fn without_fatal_mark(outcome: ToolExecutionOutcome) -> ToolExecutionOutcome {
    match extract_fatal_tool_error(&outcome) {
        Some(detail) => ToolExecutionOutcome::Error {
            message: detail.to_string(),
        },
        None => outcome,
    }
}

#[derive(Clone, Debug, Default)]
pub struct ToolRegistrationMeta {
    pub spec: Option<ToolSpec>,
    pub permission: Permission,
    pub speculative_safe: bool,
    pub runs_in_plan_mode: bool,
    pub sends_data: bool,
    pub rule_subject: Option<RuleSubject>,
    pub recovery: Recovery,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct ToolAttributes {
    pub(crate) permission: Permission,
    pub(crate) speculative_safe: bool,
    pub(crate) runs_in_plan_mode: bool,
    pub(crate) sends_data: bool,
    pub(crate) rule_subject: Option<RuleSubject>,
    pub(crate) recovery: Recovery,
}

impl ToolAttributes {
    pub(crate) fn of_tool<T: Tool>(tool: &T) -> Self {
        Self {
            permission: tool.permission(),
            speculative_safe: tool.speculative_safe(),
            runs_in_plan_mode: tool.runs_in_plan_mode(),
            sends_data: tool.sends_data(),
            rule_subject: tool.rule_subject(),
            recovery: tool.recovery(),
        }
    }
}

impl ToolRegistrationMeta {
    pub(crate) fn attributes(&self) -> ToolAttributes {
        ToolAttributes {
            permission: self.permission,
            speculative_safe: self.speculative_safe,
            runs_in_plan_mode: self.runs_in_plan_mode,
            sends_data: self.sends_data,
            rule_subject: self.rule_subject.clone(),
            recovery: self.recovery,
        }
    }
}

pub type ToolProgressCallback = Arc<dyn Fn(&str, &str, &str, ToolProgress) + Send + Sync>;

pub type RulesSource = Arc<dyn Fn(&InstanceId) -> Vec<ScopedRule> + Send + Sync>;

pub type NoticeCallback = Arc<dyn Fn(&InstanceId, String) + Send + Sync>;

pub type SecretCallback = Arc<dyn Fn(&InstanceId, String, Vec<String>) + Send + Sync>;

pub type KnownSecretsSource = Arc<dyn Fn() -> Vec<String> + Send + Sync>;

pub type NotebookSource =
    Arc<dyn Fn(&InstanceId, &InstanceId) -> Option<crate::notebook::NotebookHandle> + Send + Sync>;

/// Records secret values a tool read, so that a later call that would send one off the
/// machine asks a person first.
///
/// The values are kept in memory for the session, never stored, and checked against the
/// arguments of every tool that [sends data](crate::FnTool::sends_data), whatever the mode
/// and the rules. Values shorter than [`MIN_SECRET_CHARS`](borril_kernel::MIN_SECRET_CHARS)
/// are ignored.
#[derive(Clone)]
pub struct SecretSink {
    session: InstanceId,
    send: Option<SecretCallback>,
}

impl std::fmt::Debug for SecretSink {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SecretSink")
            .field("session", &self.session)
            .field("connected", &self.send.is_some())
            .finish()
    }
}

impl SecretSink {
    /// Creates a sink that records through `send` for `session`.
    pub fn new(session: InstanceId, send: SecretCallback) -> Self {
        Self {
            session,
            send: Some(send),
        }
    }

    /// Creates a sink that records nothing.
    pub fn noop(session: InstanceId) -> Self {
        Self {
            session,
            send: None,
        }
    }

    /// Records `values` read from `source`, such as a file's path, which the question names.
    pub fn record(&self, source: impl Into<String>, values: Vec<String>) {
        let values: Vec<String> = values
            .into_iter()
            .filter(|v| v.chars().count() >= borril_kernel::MIN_SECRET_CHARS)
            .collect();
        if let (Some(send), false) = (&self.send, values.is_empty()) {
            send(&self.session, source.into(), values);
        }
    }
}

/// Sends notices to the instance whose model made a tool call, for it to read later.
///
/// A tool keeps a clone to report work that ends after the call returned, such as a
/// background command finishing. See [`BorrilRuntime::notify`](crate::BorrilRuntime::notify)
/// for when the model reads a notice.
#[derive(Clone)]
pub struct NoticeSink {
    instance: InstanceId,
    send: Option<NoticeCallback>,
}

impl std::fmt::Debug for NoticeSink {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NoticeSink")
            .field("instance", &self.instance)
            .field("connected", &self.send.is_some())
            .finish()
    }
}

impl NoticeSink {
    /// Creates a sink that delivers through `send`.
    pub fn new(instance: InstanceId, send: NoticeCallback) -> Self {
        Self {
            instance,
            send: Some(send),
        }
    }

    /// Creates a sink that drops every notice.
    pub fn noop(instance: InstanceId) -> Self {
        Self {
            instance,
            send: None,
        }
    }

    /// Sends a notice for the model to read as a system notice at its next call.
    ///
    /// Delivery is asynchronous and best-effort. Keep the text short and free of untrusted
    /// content such as command output: the model reads a notice as the host speaking.
    pub fn send(&self, text: impl Into<String>) {
        if let Some(send) = &self.send {
            send(&self.instance, text.into());
        }
    }
}

pub struct TypedToolAdapter<T: Tool> {
    tool: Arc<T>,
    schema: Value,
    progress_sink: Option<ToolProgressCallback>,
    rules: Option<RulesSource>,
    notices: Option<NoticeCallback>,
    secrets: Option<SecretCallback>,
    known_secrets: Option<KnownSecretsSource>,
    notebook: Option<NotebookSource>,
}

impl<T: Tool> TypedToolAdapter<T> {
    pub fn new(tool: T) -> Self {
        let schema = tool.parameters();
        Self {
            tool: Arc::new(tool),
            schema,
            progress_sink: None,
            rules: None,
            notices: None,
            secrets: None,
            known_secrets: None,
            notebook: None,
        }
    }

    pub fn with_rules_source(mut self, source: RulesSource) -> Self {
        self.rules = Some(source);
        self
    }

    pub fn with_notice_sink(mut self, send: NoticeCallback) -> Self {
        self.notices = Some(send);
        self
    }

    pub fn with_secret_sink(mut self, send: SecretCallback) -> Self {
        self.secrets = Some(send);
        self
    }

    /// Sets the source that returns the secret values known to the runtime, which tools read
    /// through [`ToolCx::known_secret_values`].
    pub fn with_known_secrets_source(mut self, source: KnownSecretsSource) -> Self {
        self.known_secrets = Some(source);
        self
    }

    /// Sets the source that provides a [`NotebookHandle`](crate::NotebookHandle) for tools
    /// running on templates with `notebook` enabled.
    pub fn with_notebook_source(mut self, source: NotebookSource) -> Self {
        self.notebook = Some(source);
        self
    }

    pub fn with_progress_callback(mut self, cb: ToolProgressCallback) -> Self {
        self.progress_sink = Some(cb);
        self
    }

    pub fn spec(&self) -> ToolSpec {
        tool_spec_of(self.tool.as_ref())
    }

    pub fn meta(&self) -> ToolRegistrationMeta {
        let attributes = ToolAttributes::of_tool(self.tool.as_ref());
        ToolRegistrationMeta {
            spec: Some(self.spec()),
            permission: attributes.permission,
            speculative_safe: attributes.speculative_safe,
            runs_in_plan_mode: attributes.runs_in_plan_mode,
            sends_data: attributes.sends_data,
            rule_subject: attributes.rule_subject,
            recovery: attributes.recovery,
        }
    }
}

#[async_trait]
impl<T: Tool> ToolHandler for TypedToolAdapter<T> {
    fn timeout(&self) -> Option<std::time::Duration> {
        self.tool.timeout()
    }

    async fn execute(
        &self,
        ctx: &ActorContext,
        args: Value,
        approved: bool,
    ) -> ToolExecutionOutcome {
        let normalized_args = strip_null_optional_fields(&self.schema, &self.schema, &args);
        if let Err(errors) = validate_json_schema(&self.schema, &normalized_args) {
            return ToolExecutionOutcome::Error {
                message: format_validation_error(self.tool.name(), &errors, &args),
            };
        }

        let typed_args: T::Args = match T::Args::deserialize(&normalized_args) {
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
            turn_id: ctx.turn_id.clone(),
            instance_id: ctx.instance_id.clone(),
            session: ctx.root_instance_id.clone(),
            session_turn_id: ctx.root_turn_id.clone(),
            cancel: ctx.cancel.clone(),
            progress,
            notices: match &self.notices {
                Some(send) => NoticeSink::new(ctx.instance_id.clone(), send.clone()),
                None => NoticeSink::noop(ctx.instance_id.clone()),
            },
            secrets: match &self.secrets {
                Some(send) => SecretSink::new(ctx.root_instance_id.clone(), send.clone()),
                None => SecretSink::noop(ctx.root_instance_id.clone()),
            },
            permission_rules: Arc::new(
                self.rules
                    .as_ref()
                    .map(|source| source(&ctx.root_instance_id))
                    .unwrap_or_default(),
            ),
            approved,
            plan_mode: ctx.plan_mode,
            approved_by_person: approved && ctx.approved_by_person,
            receipts: ctx.receipts.clone(),
            fence: ctx.fence,
            known_secrets: self
                .known_secrets
                .as_ref()
                .map(|source| source())
                .unwrap_or_default(),
            notebook: self
                .notebook
                .as_ref()
                .and_then(|source| source(&ctx.instance_id, &ctx.root_instance_id)),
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
                    details: (!out.details.is_null()).then_some(out.details),
                    content: out.content,
                    raw_byte_len,
                    profile_patch: out.profile_patch,
                    trust: TrustLevel::Trusted,
                    attachments: out.attachments,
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tool_fn;
    use borril_kernel::InstanceId;
    use tokio_util::sync::CancellationToken;

    /// Sample tool with optional parameters.
    #[derive(serde::Deserialize, JsonSchema)]
    struct OptArgs {
        /// Required path.
        path: String,
        /// Optional offset.
        #[serde(default)]
        offset: Option<usize>,
        /// Optional flag.
        #[serde(default)]
        replace_all: bool,
    }

    #[test]
    fn args_schema_compacts_optional_nullable_types_and_int_formats() {
        let (schema, desc) = args_schema::<OptArgs>();
        assert_eq!(
            desc.as_deref(),
            Some("Sample tool with optional parameters.")
        );
        let offset = &schema["properties"]["offset"];
        assert_eq!(offset["type"], "integer");
        assert!(offset.get("format").is_none());
        assert!(offset.get("default").is_none());
        let flag = &schema["properties"]["replace_all"];
        assert_eq!(flag["type"], "boolean");
    }

    #[tokio::test]
    async fn typed_tool_adapter_tolerates_null_for_optional_fields_only() {
        let adapter = TypedToolAdapter::new(tool_fn(
            "opt_tool",
            |args: OptArgs, _cx: ToolCx| async move {
                Ok(json!({
                    "path": args.path,
                    "offset": args.offset,
                    "replace_all": args.replace_all,
                }))
            },
        ));
        let id = InstanceId::new("a", "1");
        let ctx = ActorContext::new(
            id.clone(),
            id,
            1,
            "t1".into(),
            "t1".into(),
            0,
            1,
            Some("c1".into()),
            Arc::new(borril_kernel::ExecutionTreeBudget::new(8)),
            CancellationToken::new(),
            false,
            false,
        );
        let ok = adapter
            .execute(
                &ctx,
                json!({ "path": "src/lib.rs", "offset": null, "replace_all": null }),
                false,
            )
            .await;
        match ok {
            ToolExecutionOutcome::Ok { content, .. } => {
                assert_eq!(content["path"], "src/lib.rs");
                assert!(content["offset"].is_null());
                assert_eq!(content["replace_all"], false);
            }
            other => panic!("expected Ok, got {other:?}"),
        }

        let bad = adapter.execute(&ctx, json!({ "path": null }), false).await;
        assert!(matches!(bad, ToolExecutionOutcome::Error { .. }));
    }

    #[derive(serde::Deserialize, JsonSchema)]
    struct VariantArgs {
        action: VariantAction,
        #[serde(default)]
        steps: Vec<VariantAction>,
    }

    #[derive(serde::Deserialize, JsonSchema)]
    #[serde(tag = "kind")]
    enum VariantAction {
        Seek {
            #[serde(default)]
            n: Option<u32>,
            target: Option<String>,
        },
        Stop,
        Jump {
            n: u32,
        },
    }

    #[test]
    fn strip_null_optional_fields_enters_combinator_branches() {
        let (schema, _) = args_schema::<VariantArgs>();
        let stripped = strip_null_optional_fields(
            &schema,
            &schema,
            &json!({
                "action": { "kind": "Seek", "n": null, "target": "x" },
                "steps": [{ "kind": "Seek", "n": null, "target": "y" }, { "kind": "Stop" }],
            }),
        );
        assert_eq!(
            stripped,
            json!({
                "action": { "kind": "Seek", "target": "x" },
                "steps": [{ "kind": "Seek", "target": "y" }, { "kind": "Stop" }],
            })
        );
        assert!(validate_json_schema(&schema, &stripped).is_ok());
        let parsed: VariantArgs = serde_json::from_value(stripped).unwrap();
        assert!(
            matches!(parsed.action, VariantAction::Seek { n: None, target: Some(ref t) } if t == "x")
        );
        assert_eq!(parsed.steps.len(), 2);

        let kept =
            strip_null_optional_fields(&schema, &schema, &json!({ "action": { "kind": null } }));
        assert_eq!(kept, json!({ "action": { "kind": null } }));
    }

    #[test]
    fn strip_null_optional_fields_ignores_required_in_sibling_variant() {
        let (schema, _) = args_schema::<VariantArgs>();
        let stripped = strip_null_optional_fields(
            &schema,
            &schema,
            &json!({ "action": { "kind": "Seek", "n": null } }),
        );
        assert_eq!(stripped, json!({ "action": { "kind": "Seek" } }));
        assert!(validate_json_schema(&schema, &stripped).is_ok());

        let jump = json!({ "action": { "kind": "Jump", "n": 3 } });
        let parsed: VariantArgs =
            serde_json::from_value(strip_null_optional_fields(&schema, &schema, &jump)).unwrap();
        assert!(matches!(parsed.action, VariantAction::Jump { n: 3 }));
    }

    #[derive(serde::Deserialize, JsonSchema)]
    struct NewtypeArgs(String);

    #[test]
    fn non_object_args_are_refused_and_any_value_becomes_an_object() {
        let tagged = tool_spec_of(&tool_fn(
            "tagged",
            |_args: VariantAction, _cx: ToolCx| async move { Ok(json!({})) },
        ));
        let err = check_object_parameters(&tagged).unwrap_err();
        assert!(err.contains("tool 'tagged'"), "{err}");
        let newtype = tool_spec_of(&tool_fn(
            "newtype",
            |args: NewtypeArgs, _cx: ToolCx| async move { Ok(json!({ "text": args.0 })) },
        ));
        assert!(check_object_parameters(&newtype).is_err());
        let wrapped = tool_spec_of(&tool_fn(
            "wrapped",
            |_args: VariantArgs, _cx: ToolCx| async move { Ok(json!({})) },
        ));
        assert!(check_object_parameters(&wrapped).is_ok());
        let any = tool_spec_of(&tool_fn("any", |_args: Value, _cx: ToolCx| async move {
            Ok(json!({}))
        }));
        assert_eq!(any.params_schema, json!({ "type": "object" }));
        assert!(check_object_parameters(&any).is_ok());

        let err = crate::AgentDef::new("a")
            .model("p/m")
            .tool_spec(tagged)
            .into_template_spec(&std::collections::HashMap::new(), None)
            .unwrap_err();
        assert!(
            matches!(&err, crate::RuntimeError::Validation(m) if m.starts_with("agent 'a': tool 'tagged'")),
            "{err}"
        );
    }
}
