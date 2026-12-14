# borril-plugins

Built-in plugins for Borril agents. A plugin bundles tools, skills, hooks and an instruction
fragment under one name. The runtime loads it once per process, and each agent turns it on
with one line:

```rust
use borril_plugins::SandboxPlugin;
use borril_runtime::prelude::*;

let builder = BorrilRuntime::builder()
    .plugin(SandboxPlugin::new("/var/lib/my-app/sandbox"))
    .agent(
        AgentDef::new("coder")
            .model("anthropic/claude-sonnet-5-5")
            .plugin("sandbox"),
    );
```

`borrild` registers every plugin in this crate, and hosts in other languages enable them by
name, for example `Agent(plugins=["sandbox"])` in Python.

## Plugins

- `sandbox` ([`SandboxPlugin`]): a private workspace per agent instance, with `read_file`,
  `write_file`, `edit_file`, `list_files`, and `bash` running inside
  [bubblewrap](https://github.com/containers/bubblewrap). Needs `bwrap` installed and
  unprivileged user namespaces.

## Writing a plugin in Rust

Implement [`Plugin`](borril_runtime::Plugin): give it a name, and add what it provides in
`register`. Tools are ordinary [`tool_fn`](borril_runtime::tool_fn) or
[`Tool`](borril_runtime::Tool) values, so their argument doc comments become the
descriptions the model sees.

```rust
use borril_runtime::prelude::*;
use std::sync::Arc;

/// Look up a word in the team glossary.
#[derive(serde::Deserialize, JsonSchema)]
struct LookupArgs {
    /// The word to look up.
    word: String,
}

struct Glossary {
    entries: Arc<std::collections::HashMap<String, String>>,
}

impl Plugin for Glossary {
    fn name(&self) -> &str {
        "glossary"
    }

    fn description(&self) -> &str {
        "Team vocabulary."
    }

    fn register(&self, plugin: &mut PluginRegistrar) {
        let entries = self.entries.clone();
        plugin
            .tool(tool_fn("lookup", move |args: LookupArgs, _cx: ToolCx| {
                let entries = entries.clone();
                async move {
                    entries
                        .get(&args.word)
                        .cloned()
                        .ok_or_else(|| ToolError::model("not in the glossary"))
                }
            }))
            .instructions("Check the glossary before explaining internal terms.");
    }
}

let builder = BorrilRuntime::builder()
    .plugin(Glossary { entries: Arc::default() })
    .agent(AgentDef::new("helper").model("anthropic/claude-sonnet-5-5").plugin("glossary"));
```

What a registrar takes:

- `tool(t)` for typed tools, and `raw_tool(spec, handler)` for tools whose JSON schema is only
  known when the plugin loads.
- `skill`, `pinned_skill`, `skill_resources` and `file_skills` for skills, including `SKILL.md`
  directories with reference files.
- `instructions(text)`, appended to the instructions of every agent that enables the plugin.
- `hooks(handler)`, which run only for instances whose agent enables the plugin.

Keep plugins free of per-instance state. Everything the runtime collects is shared by all
agents that enable the plugin, so memory doesn't grow with the number of instances. A tool
that needs per-instance data derives it on each call from `cx.instance_id`, the way the
sandbox names its workspace directories.

The set of plugins an agent enables is fixed for its version: tools, skills and instructions
are part of the agent's cached prompt prefix and don't change during a conversation.
