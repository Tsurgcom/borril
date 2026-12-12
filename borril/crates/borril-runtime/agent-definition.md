# Agent definitions

Fluent builder for defining an agent blueprint ([`TemplateSpec`]).

```rust
use borril_runtime::AgentDef;

let tutor = AgentDef::new("tutor")
    .model("anthropic/claude-sonnet-5")
    .instructions("You are a concise physics tutor.")
    .tools(["calculator"]);
```

Use `AgentDef::personal` for a continuing assistant with instance-local vault recall, or `AgentDef::work` for task-scoped instructions. Both presets use the same builder and allow a custom prompt, tools and budgets.

```rust
use borril_runtime::AgentDef;

let tutor = AgentDef::personal("tutor").model("anthropic/claude-sonnet-5");
let worker = AgentDef::work("worker").model("anthropic/claude-sonnet-5");
```

Personal continuity depends on a persistent runtime store and a stable `session` key assigned by the host. The work preset uses whichever session key and retention the host chooses. See the [developer preset roadmap](../../../docs/borril/agent-profiles.md).

Discover file-based skills with `skills::FileSkillCatalog::discover`, then enable them with `file_skill`, `pinned_file_skill`, or `file_skills`. The runtime builder registers on-demand instructions and scoped resource reads for the selected agent. [File-based skills](../../../docs/borril/file-skills.md)
