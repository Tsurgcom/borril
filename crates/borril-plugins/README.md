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
  [bubblewrap](https://github.com/containers/bubblewrap) under resource limits. Needs `bwrap`
  installed and unprivileged user namespaces. See [The sandbox](#the-sandbox).
- WebAssembly plugins ([`WasmPlugin`], cargo feature `wasm`, on by default): tools written in
  any language that compiles to WebAssembly, loaded from a `.wasm` file. See below.

## The sandbox

### Resource limits

Every `bash` command runs under [`SandboxLimits`]. The sandbox sets them with `ulimit` inside
bubblewrap before the command starts, lowered to the daemon's own hard limits where those are
stricter. If they can't be applied, the command doesn't run.

| Limit | Default | Enforced as | When it's hit |
| --- | --- | --- | --- |
| `cpu_time` | 60 s | `RLIMIT_CPU`, per process | `SIGXCPU` (exit code 152), `SIGKILL` a second later |
| `memory` | 1 GiB | `RLIMIT_DATA`, per process; size of `/tmp` and `/dev/shm` | allocations fail (`MemoryError`, `Cannot allocate memory`) |
| `processes` | 256 | `RLIMIT_NPROC`, per sandbox user namespace | `fork` fails |
| `file_size` | 100 MiB | `RLIMIT_FSIZE` | `SIGXFSZ` (exit code 153) or "File too large" |
| `open_files` | 1024 | `RLIMIT_NOFILE`, per process | "Too many open files" |

The wall-clock timeout, 25 s by default, applies on top of these. When a result looks like
a limit was hit, it carries a `limits` list such as
`[{"limit": "cpu_time", "message": "..."}]`, and the same message is appended to the output
the model reads. A diagnosis from an exit code or the output says "likely", since a script
can print the same text or exit with the same code.

Resource limits apply to each process separately: a command that starts many processes can
use the CPU and memory limit once per process. `RLIMIT_DATA` also doesn't count shared memory
mappings, so a process can map more shared memory than the limit. A daemon running as real
root may not be held to the process limit at all. For limits on the command as a whole, give
the sandbox a delegated cgroup v2 directory with `SandboxPlugin::cgroup` (`--sandbox-cgroup`
in `borrild`). Each command then runs in its own child cgroup with `memory.max`,
`memory.swap.max = 0` and `pids.max`. A command over its memory, shared memory included, is
killed as a whole and reported for certain, and everything in the cgroup is killed when the
command times out. The directory must be writable by the daemon's user, hold no processes
itself, and list `memory` and `pids` in its `cgroup.subtree_control`; a systemd service with
`Delegate=yes` can create one. If it can't be used, `bash` fails with an error saying what to
fix.

`/dev` is read-only inside the sandbox, apart from `/dev/shm`. Capping `/tmp` and `/dev/shm`
needs a bubblewrap with the `--size` option; with an older one they run without the cap.

### Workspace quota

A workspace holds at most 1 GiB by default (`SandboxPlugin::workspace_quota`,
`--sandbox-quota-mib`). Files count by the larger of their size and the disk space they take
up. `write_file` and `edit_file` refuse a write that would go over, with an error the model
sees. `bash` can't be stopped partway through a write, so the workspace is measured after
each command, and a result over the quota carries `"workspace": {"over_quota": true, ...}`
and a message asking the model to delete files. Until it does, the file tools refuse writes.
Within one command, the file size limit bounds each file but not their total. For a hard
limit, put the sandbox root on a file system with project quotas or a fixed size.

### Expiry and cleanup

Workspaces are kept between turns and across restarts. A workspace left unused for 7 days
(`SandboxPlugin::expire_after`, `--sandbox-expire-days`) is removed by
`SandboxPlugin::sweep_expired_workspaces`. `borrild` runs it hourly and stops when the
runtime shuts down; a Rust host calls it on its own schedule.

A sweep never removes a workspace in use. Each workspace `<root>/<hash>` has a lease file
`<root>/<hash>.lock` beside it, out of reach of the sandbox. Every tool call takes a shared
`flock` on it for its whole duration and records the time as the last use when it takes and
releases the lease. The sweep takes the lock exclusively without waiting, skips the workspace if
that fails, checks the last use again while holding the lock, and then removes the directory and
the lease file. A workspace from before lease files existed gets one when a sweep first sees it,
and its clock starts then. A call that opened the lease file just before the sweep removed it
notices after locking that the file is no longer the one at that path, and starts again with a
new one. Hosts that touch workspace files themselves can hold a [`WorkspaceLease`] from
`SandboxPlugin::lease_workspace`.

`SandboxPlugin::remove_workspace` deletes one instance's workspace, waiting for calls that
are using it. The runtime has no instance deletion yet, so nothing calls it automatically;
hosts that delete a user's data call it themselves.

### Network per template

The network is off unless enabled. To let only some agents use it, register a networked
variant under another name with `SandboxPlugin::named`, and enable one or the other per
agent. Variants that share a root share workspaces and leases. `borrild` registers `sandbox`,
with the network off unless started with `--sandbox-network`, and `sandbox-net`, with it on,
so a Python host chooses with `Agent(plugins=["sandbox-net"])`. With the network on, `bash`
results are marked untrusted.

### `borrild` flags

| Flag | Sets |
| --- | --- |
| `--sandbox-root DIR` | where workspaces live, `<db>.sandbox` by default |
| `--sandbox-network` | network for `sandbox` as well as `sandbox-net` |
| `--sandbox-bwrap PATH` | the `bwrap` executable |
| `--sandbox-cgroup DIR` | a delegated cgroup v2 directory for per-command cgroups |
| `--sandbox-cpu-secs N` | CPU time per process |
| `--sandbox-memory-mib N` | memory |
| `--sandbox-max-procs N` | processes and threads |
| `--sandbox-max-file-mib N` | largest file |
| `--sandbox-max-open-files N` | open files per process |
| `--sandbox-quota-mib N` | workspace quota |
| `--sandbox-expire-days N` | days unused before a workspace is removed |

`0` turns a numeric limit off.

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
