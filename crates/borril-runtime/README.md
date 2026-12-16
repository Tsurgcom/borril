# Borril Rust runtime

`borril-runtime` — Embeddable Tokio Virtual-Actor agent runtime, SQLite WAL + FTS5 store,
schema-validated typed tools, supervised subagents, and session streaming for Borril.

# Quick Start

```rust
use borril_providers::{ProviderEvent, ScriptedProvider};
use borril_runtime::prelude::*;
use std::sync::Arc;

/// Add two integers.
#[derive(serde::Deserialize, JsonSchema)]
struct AddArgs {
    /// First addend.
    a: i64,
    /// Second addend.
    b: i64,
}

async fn add(args: AddArgs, _cx: ToolCx) -> Result<i64, ToolError> {
    Ok(args.a + args.b)
}

# #[tokio::main]
# async fn main() -> Result<(), Box<dyn std::error::Error>> {
let provider = Arc::new(ScriptedProvider::new(
    "mock",
    vec![
        vec![
            ProviderEvent::ToolCallReady {
                index: 0,
                call_id: "call_1".into(),
                name: "add".into(),
                args: json!({ "a": 2, "b": 3 }),
            },
            ProviderEvent::Completed {
                stop_reason: borril_kernel::StopReason::ToolUse,
                usage: TokenUsage::default(),
            },
        ],
        vec![
            ProviderEvent::TextDelta("2 + 3 = 5".into()),
            ProviderEvent::Completed {
                stop_reason: borril_kernel::StopReason::EndTurn,
                usage: TokenUsage::default(),
            },
        ],
    ],
));

let rt = BorrilRuntime::builder()
    .provider(provider)
    .agent(
        AgentDef::new("assistant")
            .model("mock/demo-1")
            .instructions("You are a concise assistant.")
            .with_tool(tool_fn("add", add)),
    )
    .build()
    .await?;

let session = rt.session("assistant", "user-42");
let result = session.run("What is 2 + 3?").await?;
assert_eq!(result.text, "2 + 3 = 5");

rt.shutdown().await;
# Ok(())
# }
```

# Tools

A tool is a name and an async function of its arguments, built with `tool_fn`.

- The arguments type derives `Deserialize` and `JsonSchema`. Its `///` doc comment is the tool
  description and each field's doc comment describes that parameter. `.description(...)`
  replaces the doc comment.
- The function returns `Result<T, ToolError>`. `T` can be any `Serialize` value, a `String`, or
  a `ToolOutput` with details or a profile patch. `Err(ToolError::model(..))`, or `?` on a
  `String`, `io::Error` or `serde_json::Error`, shows the error to the model so it can retry.
  `ToolError::fatal` ends the turn.
- `ToolCx` carries the call id, a cancellation token and a progress sink.
- Tools are read-only, trusted and run without approval by default. Change that with
  `.mutating()`, `.keyed(key)`, `.permission(Permission::Ask)`, `.untrusted()`,
  `.deferred()` or `.speculative_safe()`.

```rust
use borril_runtime::prelude::*;

/// Roll back a service to a previous release.
#[derive(serde::Deserialize, JsonSchema)]
struct RollbackArgs {
    /// Service to roll back, e.g. "checkout-api".
    service: String,
    /// Release tag to restore.
    release: String,
}

async fn rollback(args: RollbackArgs, cx: ToolCx) -> Result<String, ToolError> {
    cx.progress.send_text(format!("rolling back {}", args.service));
    Ok(format!("{} is now on {}", args.service, args.release))
}

let agent = AgentDef::new("on_call")
    .model("anthropic/claude-sonnet-5-5")
    .with_tool(
        tool_fn("rollback", rollback)
            .mutating()
            .permission(Permission::Ask),
    );
```

Which calls need approval is the tool's permission: `AskIfMutating` (the default), `Allow` or
`Ask`. Who approves them is the session's permission mode, which only the host sets:
`PermissionMode::Ask` asks a person, `Auto` (the default) asks the agent's utility model as a
judge and asks a person when it is unsure, and `AllowAll` runs everything. Set it with
`BorrilRuntime::set_template_permission_mode` or `Session::set_permission_mode`. What the
conversation read earlier never changes the decision. Output of an `.untrusted()` tool reaches
the model inside an `untrusted_data` mark and never reaches the judge. A tool that writes memory
must be mutating and keep a permission that reviews it, or its writes are refused outside
`AllowAll`.

`AgentDef::with_tool` registers the tool and enables it for that agent. To share one tool
between agents, register it once with `RuntimeBuilder::tool` and enable it by name with
`AgentDef::tool("rollback")`, or attach clones of the same tool to each agent.

A closure can capture shared state such as an `Arc` of a client. Implement the `Tool` trait
instead when a tool is a type with its own fields, or computes its name, schema or policies at
runtime. Its `description` also defaults to the doc comment on `Args`.
