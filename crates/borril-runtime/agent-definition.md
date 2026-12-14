# Agent definitions

Fluent builder for defining an agent blueprint ([`TemplateSpec`]).

```rust
use borril_runtime::AgentDef;

let tutor = AgentDef::new("tutor")
    .model("anthropic/claude-sonnet-5-5")
    .instructions("You are a concise physics tutor.")
    .tools(["calculator"]);
```

`tools` and `tool` enable tools registered on the runtime builder by name. `with_tool` takes a tool value, such as one built with `tool_fn`, and registers and enables it in one step:

```rust
use borril_runtime::prelude::*;

/// Multiply two numbers.
#[derive(serde::Deserialize, JsonSchema)]
struct MulArgs {
    /// First factor.
    a: f64,
    /// Second factor.
    b: f64,
}

let tutor = AgentDef::new("tutor")
    .model("anthropic/claude-sonnet-5-5")
    .with_tool(tool_fn("multiply", |args: MulArgs, _cx| async move {
        Ok(args.a * args.b)
    }));
```

Use `AgentDef::personal` for a continuing assistant with instance-local vault recall, or `AgentDef::work` for task-scoped instructions. Both presets use the same builder and allow a custom prompt, tools and budgets.

```rust
use borril_runtime::AgentDef;

let tutor = AgentDef::personal("tutor").model("anthropic/claude-sonnet-5-5");
let worker = AgentDef::work("worker").model("anthropic/claude-sonnet-5-5");
```

Personal continuity depends on a persistent runtime store and a stable `session` key assigned by the host. The work preset uses whichever session key and retention the host chooses.

Discover file-based skills with `skills::FileSkillCatalog::discover`, then enable them with `file_skill`, `pinned_file_skill`, or `file_skills`. The runtime builder registers on-demand instructions and scoped resource reads for the selected agent.
