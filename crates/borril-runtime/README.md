# Borril Rust runtime

`borril-runtime` — Embeddable Tokio Virtual-Actor agent runtime, SQLite WAL + FTS5 store,
schema-validated typed tools, supervised subagents, and session streaming for Borril.

# Quick Start

```rust
use borril_providers::{ProviderEvent, ScriptedProvider};
use borril_runtime::prelude::*;
use std::sync::Arc;

#[derive(serde::Deserialize, JsonSchema)]
struct AddArgs {
    a: i64,
    b: i64,
}

struct AddTool;

#[async_trait]
impl Tool for AddTool {
    type Args = AddArgs;
    fn name(&self) -> &str { "add" }
    fn description(&self) -> &str { "Add two integers." }
    async fn call(&self, args: AddArgs, _cx: ToolCx) -> Result<ToolOutput, ToolError> {
        Ok(ToolOutput::json(json!({ "sum": args.a + args.b })))
    }
}

# #[tokio::main]
# async fn main() -> Result<(), Box<dyn std::error::Error>> {
let provider = Arc::new(ScriptedProvider::new(
    "mock",
    vec![vec![
        ProviderEvent::TextDelta("Hello from Borril!".into()),
        ProviderEvent::Completed {
            stop_reason: borril_kernel::StopReason::EndTurn,
            usage: TokenUsage::default(),
        },
    ]],
));

let rt = BorrilRuntime::builder()
    .provider(provider)
    .tool(AddTool)
    .agent(
        AgentDef::new("assistant")
            .model("mock/demo-1")
            .instructions("You are a concise assistant.")
            .tools(["add"]),
    )
    .build()
    .await?;

let session = rt.session("assistant", "user-42");
let result = session.run("Say hello").await?;
assert_eq!(result.text, "Hello from Borril!");

rt.shutdown().await;
# Ok(())
# }
```
