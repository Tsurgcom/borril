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

`borrild` registers every plugin in this crate (`coding` only when started with
`--coding-root DIR`), and hosts in other languages enable them by
name, for example `Agent(plugins=["sandbox"])` in Python.

## Plugins

- `coding` ([`CodingPlugin`]): project tools for a coding agent on the host's own files:
  `read`, `view_image`, `write`, `edit`, `edit_lines`, `multi_edit`, `multi_edit_lines`, `glob`, `grep` and `list`, which respect
  `.gitignore`, and `bash` with timeouts, process-group kill and background commands
  (`bash_output`, `bash_stop`). Bound to a project root the host chooses. Each tool declares
  its path or command so permission rules such as `edit(src/**)` or `bash(cargo test*)` match
  it, writes outside the root ask, paths through symbolic links are refused, and file and
  command output is untrusted. [`OsSandbox`] optionally runs `bash` in bubblewrap with the
  project writable, as a second layer behind the permission rules.
- `python` ([`PythonPlugin`]): a lightweight sandboxed Python interpreter for calculations,
  data processing and short scripts, with no filesystem, network or host access. See
  [The Python interpreter](#the-python-interpreter).
- `sandbox` ([`SandboxPlugin`]): a private workspace per agent instance, with `read_file`,
  `write_file`, `edit_file`, `list_files`, and `bash` running inside
  [bubblewrap](https://github.com/containers/bubblewrap) under resource limits. Needs `bwrap`
  installed and unprivileged user namespaces. See [The sandbox](#the-sandbox).
- `web` ([`WebPlugin`]): `web_fetch` reads an http or https page as readable text, turning
  HTML into markdown and cutting long pages. Its rule subject is the URL's host, so rules such
  as `web_fetch(docs.rs)` match. A request to a loopback, private, link-local or otherwise
  internal address asks a person first, in every permission mode, after DNS resolution and
  again on every redirect; the direct connection goes to the checked address. Only a
  developer rule with no wildcard that names the address itself, such as
  `web_fetch(127.0.0.1)`, skips the question. Through a proxy, the proxy resolves the name, so
  the check sees this machine's DNS answer. Fetched content is untrusted, so the model sees
  it inside an `untrusted_data` mark and the judge never sees it.
- WebAssembly plugins ([`WasmPlugin`], cargo feature `wasm`, on by default): tools written in
  any language that compiles to WebAssembly, loaded from a `.wasm` file. See below.

## The Python interpreter

`python` ([`PythonPlugin`]) runs code on every call in a fresh
[Monty](https://github.com/pydantic/monty) bytecode interpreter, written in Rust and linked into
the host. It needs no CPython, native library, container or bubblewrap, and starts in
microseconds. Each call has no filesystem, environment or network access; imports of modules
outside the built-in standard library subset fail, filesystem and environment functions raise
`NotImplementedError`, and nothing persists between calls. The subset includes `math`,
`statistics`, `decimal`, `json`, `re`, `datetime`, `collections`, `itertools`, `functools`,
`hashlib`, `base64`, `csv`, `tomllib`, `copy`, `bisect`, `random`, `time`, `unicodedata`,
`typing` and `dataclasses`. Sleeps return immediately.

The tool takes `code` and returns `{"result": ..., "output": ...}`. `output` is everything
`print` wrote, in order, and `result` is the value of the final expression converted with
Python's `str()` rules, or `null` when it is `None`. Python exceptions and resource-limit
violations come back as tool errors with the traceback and any output produced before the
error. Output is trusted, since it depends only on the code and the clock.

### Python limits

[`PythonLimits`] bounds every call. `borrild` applies its defaults to the built-in `python`
plugin, and the `--python-*` flags below configure them for the whole daemon.

| Limit | Default | Flag | When it's hit |
| --- | --- | --- | --- |
| `timeout` | 5 s | `--python-timeout-secs N` | `TimeoutError: feed time limit exceeded` |
| `recursion_depth` | 200 | `--python-max-recursion N` | `RecursionError: maximum recursion depth exceeded` |
| `max_code_bytes` | 64 KiB | `--python-max-code-bytes N` | Rejected before parsing |
| `max_output_bytes` | 32 KiB | `--python-max-output-bytes N` | `MemoryError: python output limit exceeded`; larger results are truncated |
| `max_concurrency` | 4 | `--python-max-concurrency N` | Further calls wait for a permit |
| `max_memory_bytes` | 512 MiB | `--python-max-memory-mib N` | `MemoryError`; applied only with a [`PythonWorker`], on Linux |

The time limit uses Monty's execution clock. A hard wall-clock backstop also returns after
the timeout plus 250 ms, and cancellation stops the wait. Sleeping is disabled, so code cannot
hold a call open by sleeping. The limits are bounded: timeout from 100 ms to 10 minutes,
recursion depth from 1 to 1000, code from 1 byte to 1 MiB, output from 1 byte to 8 MiB,
concurrency from 1 to 256, and memory from 16 MiB to 1 TiB.

By default calls run in the host process, with no memory limit. Give the plugin a
[`PythonWorker`] to run each call in a new process instead: the worker caps its own data
memory with `RLIMIT_DATA` and is killed when the call overruns its time limit or is
cancelled, so neither takes the host down. The worker binary's `main` must check
[`PYTHON_WORKER_ENV`] first and then call [`serve_python_worker`]; `borrild` and `borril` do,
and run their built-in `python` plugin this way. The `sandbox` plugin is the choice when code
needs files or packages.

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
are using it. When an instance is deleted with
[`BorrilRuntime::delete_instance`](borril_runtime::BorrilRuntime::delete_instance),
[`BorrilRuntime::delete_key`](borril_runtime::BorrilRuntime::delete_key) or
[`Session::delete`](borril_runtime::Session::delete), the runtime calls it through
`Plugin::on_instance_deleted`; hosts that remove data themselves can call it directly.

### Network per template

The network is off unless enabled. To let only some agents use it, register a networked
variant under another name with `SandboxPlugin::named`, and enable one or the other per
agent. Variants that share a root share workspaces and leases. With the network on, `bash`
results are marked untrusted. `read_file` results always are.

`borrild` registers `sandbox` by default, which never has the network; `--no-sandbox` or
`[daemon] sandbox = false` in its config turns it off. Only the operator who starts the
daemon decides whether agents may have the network: with `--sandbox-network` it also
registers `sandbox-net`, with the network on. Without the flag, a template that enables
`sandbox-net` is rejected with an error naming the flag, and no host can register a plugin
of that name. A Python host that starts its own daemon passes the flag with
`Sandbox(network=True)`, and each agent then chooses:

```python
from borril import Agent, Sandbox

Agent(
    model="anthropic/claude-sonnet-5-5",
    plugins=["sandbox-net"],
    sandbox=Sandbox(network=True, cpu_secs=30, memory_mib=512),
)
```

`Sandbox` sets the other flags below as well; its fields are named after them.

### `borrild` flags

`borrild --help` lists the `--sandbox-*`, `--python-*` and `--wasm-*` flags; their single
definition and parsing live in [`launch.rs`](../borrild/src/launch.rs) (usage line and
`BuiltinPlugins::apply_flag`) and [`lib.rs`](../borrild/src/lib.rs). `0` turns a sandbox
numeric limit off; Python limits must be positive.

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
[wasmi](https://github.com/wasmi-labs/wasmi), a pure-Rust interpreter, with no WASI, files
or network. Its only imports write a log line and read the clock. That makes it a good fit
for pure computation such as conversions, parsers, validators and scoring.

### Writing one in Rust

The [`borril-plugin-guest`](../borril-plugin-guest) crate provides the plumbing. Write the
tools as plain functions over `serde` argument types, then export a `PluginDef`:

```rust,no_run
use borril_plugin_guest::{log, PluginDef};
use schemars::JsonSchema;
use serde::Deserialize;

/// Count the words in a text.
#[derive(Deserialize, JsonSchema)]
struct CountArgs {
    /// The text to count.
    text: String,
}

fn count_words(args: CountArgs) -> Result<usize, String> {
    let words = args.text.split_whitespace().count();
    log!("counted {words} words");
    Ok(words)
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
tool description and field doc comments describe the parameters. `log!` emits a `tracing`
event in the host, with target `borril_plugins::wasm` and the plugin and tool as fields,
and `now_ms()` reads the host's clock. A Rust host sees the events through its own
`tracing` subscriber. `borrild` writes them to stderr, as described under
[Logs](#logs). A tool that panics fails with the panic message and its source location,
which the model sees as the tool error. Build it with:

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
instance memory. [`WasmLimits`] bounds each call:

| Limit | Default | Accepted by `borrild` | `borrild` flag | Python `WasmPlugin` | `limits` field on the wire |
| --- | --- | --- | --- | --- | --- |
| Fuel, about one unit per instruction | 10^9 | 1 to 10^12 | `--wasm-fuel N` | `fuel=` | `fuel` |
| Linear memory | 64 MiB | 64 KiB to 4 GiB | `--wasm-memory-mb N` | `memory_mb=` | `memory_bytes` |
| Wall time | 10 s | 1 ms to 10 min | `--wasm-timeout-ms N` | `timeout=`, seconds or `timedelta` | `timeout_ms` |
| Result size, in bytes of JSON | 1 MiB | 1 B to 8 MiB | `--wasm-max-output-bytes N` | `max_output_bytes=` | `max_output_bytes` |
| Calls of the plugin running at once | 4 | 1 to 256 | `--wasm-max-concurrency N` | `max_concurrency=` | `max_concurrent_calls` |

The flags set the daemon's defaults; `borrild --help` and
[`launch.rs`](../borrild/src/launch.rs) list them. `registry.load_wasm_plugin {path, limits}`
overrides any of them for one plugin, and its reply reports the plugin's `name`, `digest`,
`abi_version`, the `limits` in effect and whether the load `changed` anything:

```python
convert = WasmPlugin("./plugins/convert.wasm", fuel=50_000_000, timeout=2, memory_mb=16)
agent = Agent(model=..., plugins=[convert])
```

`borrild` rejects limits outside those bounds with [`WasmLimits::validate`]; Rust hosts can
set any limits with [`WasmPlugin::from_bytes_with_limits`] or [`WasmPlugin::limits`].
Loading reads the manifest under the plugin's own limits, so a module that can't start
within them fails to load instead of failing every call.

### Versions

A loaded plugin is immutable, so a changed one is a new version. When `borrild` loads a
module, at startup with `--plugin` or with `registry.load_wasm_plugin`, it compares the
module's SHA-256 and its effective limits with the current version of the plugin its
manifest names:

- The same module with the same limits, from any path, changes nothing, and the reply has
  `"changed": false`.
- A different module, or the same one with other limits, becomes the new current version
  through [`BorrilRuntime::replace_plugin`](borril_runtime::BorrilRuntime::replace_plugin),
  and the reply has `"changed": true`. Templates registered afterwards enable the new
  version. Templates registered before, and the instances loaded from them, keep theirs, so
  a running turn never changes plugin version midway. An old version is freed when the
  last template and instance using it let go.
- A name that belongs to a built-in plugin, such as `sandbox`, or to a host plugin is an
  error: a module only replaces an earlier WebAssembly version of its plugin.

The Python SDK sends the module again whenever an agent starts or
`BorrilClient.load_wasm_plugin` is called, so rebuilding a `.wasm` file and starting an
agent picks up the new version.

The limits cover the whole call, including the module's start function, which runs at the
beginning of every call. Cancelling the turn stops a running call. A trap, a panic, an
exhausted limit or a guest error becomes a tool error the model sees, never a failed turn.

Tools are trusted, since their output depends only on the arguments and the clock. A
tool's `effect` decides only whether its calls may run in parallel and whether plan mode
refuses them. It does not ask for approval: a `mutating` WebAssembly tool runs without
review in every permission mode, because a guest cannot reach host files or the network.
Deny and ask rules still apply to it.

### Logs

`borrild` writes its log to stderr, never to stdout, which carries the protocol in
`--stdio` mode. By default it logs warnings and errors, its own info lines, and plugin
lines at info and above. `--log-level` takes a level such as `debug`, or a filter such as
`warn,borril_plugins::wasm=debug`, and replaces that default; without it, a valid
`RUST_LOG` does. `--log-format json` writes one JSON object per line instead of text, with
`level`, `target` and `fields`, the message in `fields.message`.

The Python SDK starts its daemon with `--log-format json` and passes each line to the
`borril.daemon` logger at the line's level, with the target and fields in the record's
`borril_target` and `borril_fields` attributes. Lines that aren't JSON, such as a panic,
log as warnings. Python shows only warnings until it is configured, so
`logging.basicConfig(level=logging.INFO)` shows a plugin's info lines.

### ABI, version 2

Any language can implement the ABI. A module exports a memory named `memory` and these
functions. Pointers and lengths are byte offsets into that memory. A *result* is an `i64`
packing a pointer in the high 32 bits and a length in the low 32 bits.

| Export | Signature | Does |
| --- | --- | --- |
| `borril_abi_version` | `() -> i32` | Returns `2`. Versions 1 and 2 load; others are rejected. |
| `borril_alloc` | `(len: i32) -> i32` | Returns a buffer of `len` bytes for the host to write into. |
| `borril_free` | `(ptr: i32, len: i32)` | Releases a buffer from `borril_alloc` or a result. The host may skip it, since it drops the instance after each call. |
| `borril_manifest` | `() -> i64` | Returns the manifest as UTF-8 JSON. |
| `borril_call` | `(name_ptr, name_len, args_ptr, args_len: i32) -> i64` | Runs the named tool on JSON arguments and returns its reply as UTF-8 JSON. |
| `borril_panic_message` | `() -> i64` | Optional. Returns the UTF-8 message of the panic that made the call trap, or `0` for none. The host reads at most 4 KiB. |

To call a tool the host allocates two buffers with `borril_alloc`, writes the tool name and
the JSON arguments into them, and calls `borril_call`. The reply is `{"ok": <any JSON>}`,
whose value the model receives, or `{"error": "<message>"}`, which the model receives as a
tool error. If the call traps on `unreachable` instead, which is how a Rust panic ends, the
host calls `borril_panic_message` on the same instance and reports `panicked: <message>`.

A module may import these functions from the module `borril`, and nothing else:

| Import | Signature | Does |
| --- | --- | --- |
| `borril_log` | `(level: i32, ptr: i32, len: i32)` | Emits the UTF-8 text at `ptr` as a `tracing` event, with the plugin and tool as fields. Levels are 1 error, 2 warn, 3 info, 4 debug and 5 trace; lower values log as errors and higher ones as trace. The host keeps at most 1 KiB of a line, 100 lines per call and 100 lines per second for the plugin, replaces control characters with spaces, and drops the rest, and text outside the memory, with one warning per call. |
| `borril_now_ms` | `() -> i64` | Returns the wall-clock time in milliseconds since the Unix epoch. |

A start function runs at the beginning of every call, under that call's limits. The host
moves it to the reserved export `borril:start` when the module loads, so a module must not
export that name itself.

Version 1 is version 2 without the imports and `borril_panic_message`, and a module that
reports version 1 may not import anything. Modules built for version 1 load unchanged.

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

`name` follows the plugin name rules. `effect` is `read_only` (the default) or `mutating`;
it controls parallel calls and plan-mode refusal, not approval review.
`parameters` is a JSON schema of type object and defaults to one with no properties.
Unknown fields are rejected, so later ABI versions can add fields safely.

### Regenerating the test fixtures

`tests/fixtures/unit_convert.wasm` is the example plugin. `tests/fixtures/probe.wasm` is
built from `tests/fixtures/probe`, a plugin whose tools log, read the clock and panic.
Rebuild both whenever `borril-plugin-guest`, the example or the probe changes:

```sh
cargo build --release --target wasm32-unknown-unknown -p unit-convert -p borril-plugin-probe
out="${CARGO_TARGET_DIR:-target}/wasm32-unknown-unknown/release"
cp "$out/unit_convert.wasm" crates/borril-plugins/tests/fixtures/
cp "$out/borril_plugin_probe.wasm" crates/borril-plugins/tests/fixtures/probe.wasm
```
