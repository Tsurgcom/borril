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
- WebAssembly plugins ([`WasmPlugin`], cargo feature `wasm`, on by default): tools written in
  any language that compiles to WebAssembly, loaded from a `.wasm` file. See below.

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

## WebAssembly plugins

A WebAssembly plugin is one `.wasm` file holding a manifest and tools. It runs in
[wasmi](https://github.com/wasmi-labs/wasmi), a pure-Rust interpreter, with no imports: no
WASI, files, network or clock. That makes it a good fit for pure computation such as
conversions, parsers, validators and scoring.

### Writing one in Rust

The [`borril-plugin-guest`](../borril-plugin-guest) crate provides the plumbing. Write the
tools as plain functions over `serde` argument types, then export a `PluginDef`:

```rust,ignore
use borril_plugin_guest::PluginDef;
use schemars::JsonSchema;
use serde::Deserialize;

/// Count the words in a text.
#[derive(Deserialize, JsonSchema)]
struct CountArgs {
    /// The text to count.
    text: String,
}

fn count_words(args: CountArgs) -> Result<usize, String> {
    Ok(args.text.split_whitespace().count())
}

fn plugin() -> PluginDef {
    PluginDef::new("words", "0.1.0")
        .description("Text statistics.")
        .tool("count_words", count_words)
}

borril_plugin_guest::export!(plugin);
```

with `crate-type = ["cdylib"]` and dependencies on `borril-plugin-guest`, `serde` (with
`derive`) and `schemars`. As with Rust tools, the doc comment on the argument type is the
tool description and field doc comments describe the parameters. Build it with:

```sh
cargo build --release --target wasm32-unknown-unknown
```

`examples/wasm-plugins/unit-convert` is a complete plugin; from the repository root,
`cargo build --release --target wasm32-unknown-unknown -p unit-convert` builds it.

### Enabling one

```rust,no_run
use borril_plugins::WasmPlugin;
use borril_runtime::prelude::*;

# fn main() -> Result<(), Box<dyn std::error::Error>> {
let builder = BorrilRuntime::builder()
    .plugin(WasmPlugin::from_file("plugins/unit_convert.wasm")?)
    .agent(
        AgentDef::new("helper")
            .model("anthropic/claude-sonnet-5-5")
            .plugin("unit-convert"),
    );
# Ok(())
# }
```

`borrild --plugin plugins/unit_convert.wasm` loads one at startup, the `registry.load_wasm_plugin`
method loads one at run time, and in Python `Agent(plugins=["./plugins/unit_convert.wasm"])`
loads it through the daemon. Agents enable it by the name in its manifest.

### Memory and limits

The module is compiled once when it loads, and every agent that enables the plugin shares
that compiled code. Each tool call creates a fresh instance, runs on a blocking thread and
then drops the instance, so calls never share guest state and an idle plugin holds no
instance memory. [`WasmLimits`] bounds each call: fuel (about one unit per instruction,
1e9 by default), linear memory (64 MiB), wall time (10 s) and result size (1 MiB). At most
`max_concurrent_calls` (4) calls of one plugin run at once. Cancelling the turn stops a
running call. A trap, an exhausted limit or a guest error becomes a tool error the model
sees, never a failed turn.

Tools are trusted, since their output depends only on the arguments. A tool's `effect`
decides whether its calls may run in parallel.

### ABI, version 1

Any language can implement the ABI. A module exports a memory named `memory` and these
functions. Pointers and lengths are byte offsets into that memory. A *result* is an `i64`
packing a pointer in the high 32 bits and a length in the low 32 bits.

| Export | Signature | Does |
| --- | --- | --- |
| `borril_abi_version` | `() -> i32` | Returns `1`. Other versions are rejected when the module loads. |
| `borril_alloc` | `(len: i32) -> i32` | Returns a buffer of `len` bytes for the host to write into. |
| `borril_free` | `(ptr: i32, len: i32)` | Releases a buffer from `borril_alloc` or a result. The host may skip it, since it drops the instance after each call. |
| `borril_manifest` | `() -> i64` | Returns the manifest as UTF-8 JSON. |
| `borril_call` | `(name_ptr, name_len, args_ptr, args_len: i32) -> i64` | Runs the named tool on JSON arguments and returns its reply as UTF-8 JSON. |

To call a tool the host allocates two buffers with `borril_alloc`, writes the tool name and
the JSON arguments into them, and calls `borril_call`. The reply is `{"ok": <any JSON>}`,
whose value the model receives, or `{"error": "<message>"}`, which the model receives as a
tool error.

The manifest:

```json
{
  "name": "unit-convert",
  "version": "0.1.0",
  "description": "Converts units.",
  "instructions": "Optional text appended to the agent's instructions.",
  "tools": [
    {
      "name": "convert",
      "description": "Convert a quantity from one unit to another.",
      "parameters": {"type": "object", "properties": {"value": {"type": "number"}}},
      "effect": "read_only"
    }
  ]
}
```

`name` follows the plugin name rules. `effect` is `read_only` (the default) or `mutating`.
`parameters` is a JSON schema of type object and defaults to one with no properties.
Unknown fields are rejected, so later ABI versions can add fields safely.

### Regenerating the test fixture

`tests/fixtures/unit_convert.wasm` is the example plugin, built with:

```sh
cargo build --release --target wasm32-unknown-unknown -p unit-convert
cp "${CARGO_TARGET_DIR:-target}/wasm32-unknown-unknown/release/unit_convert.wasm" \
  crates/borril-plugins/tests/fixtures/
```
