# Local MCP tools

Rust embedding applications can connect Borril to a host-configured MCP subprocess. The client negotiates the protocol, reads the tool catalog, and registers the selected tools through Borril’s normal typed tool interface. Each agent declares which registered tools it can call. [MCP lifecycle](https://modelcontextprotocol.io/specification/2025-11-25/basic/lifecycle) · [MCP tools](https://modelcontextprotocol.io/specification/2025-11-25/server/tools)

## Try it without credentials

This runs a scripted model, a local Python fixture, and a real MCP stdio round trip. Python 3 must be available on the host.

```sh
cargo test --manifest-path borril/Cargo.toml -p borril-runtime --test mcp_stdio
```

The tests cover version negotiation, ping, paginated listing, host selection, schema validation, write approval, tool errors, timeout cancellation, late replies, and oversized frames.

## Connect from a Rust embedder

```rust,ignore
use borril_runtime::{AgentDef, BorrilRuntime, McpStdioClient, McpStdioConfig, McpToolPolicy};

let mut config = McpStdioConfig::new("calendar", "/usr/local/bin/calendar-mcp")
    .allow_tool("list_events", McpToolPolicy::read_only())
    .allow_tool("create_event", McpToolPolicy::default());
config.args.push("--stdio".into());

let client = McpStdioClient::connect(config).await?;
let tool_names = client.tool_specs().into_iter().map(|spec| spec.name);
let runtime = client
    .add_to_builder(BorrilRuntime::builder())
    .provider(provider)
    .agent(
        AgentDef::work("assistant")
            .model("provider/model")
            .tools(tool_names),
    )
    .build()
    .await?;
```

An embedder may instead call `register_tools` on an existing runtime, then register its template with the returned tool specifications. Use a distinct namespace per server in a runtime. Borril prefixes the names, for example `mcp__calendar__list_events`, and rejects aliases that would collide inside a server. A name listed in the host policy but missing from the server fails startup.

An empty allowlist grants zero tools. Configured tools default to exclusive execution and explicit approval. A host can declare a tool read-only after checking its behavior. Server annotations cannot relax Borril’s approval or effect policy. All result content retains external trust classification and enters the runtime’s existing taint and validation path.

Give the server an explicit executable and argument list. Borril clears the inherited environment and passes the keys supplied in `config.env`. You can set `config.current_dir` and opt into inherited stderr for server troubleshooting. The child runs with your application’s operating-system privileges. Configure executable trust and sandboxing at the host boundary.

## Lifecycle and operation

The stdio transport uses newline-delimited JSON-RPC 2.0. Discovery is bounded to 32 pages, frames to 1 MiB, and the tool call queue to 16 waiting calls. Each server handles one request at a time. The request timeout includes queue wait, and initialization and catalog discovery share a single startup deadline. An overdue call returns an error and Borril attempts an MCP cancellation notification after dispatch. Cancellation cannot confirm that the server stopped a side effect. The client discards late replies and keeps issuing requests while the protocol connection remains usable. [MCP stdio transport](https://modelcontextprotocol.io/specification/2025-11-25/basic/transports#stdio)

Call `client.close()` to signal an explicit shutdown. Once all copies of the client and its registered runtime handlers are dropped, the server also shuts down. Tool definitions are a snapshot for that connection. Refresh by opening a new client and registering the new specs as part of application setup.

This integration exposes MCP tools to Rust embedders. Streamable HTTP, resource and prompt discovery, and execution of daemon mount metadata remain separate features. Bind a fresh approved client after an unexpected server restart. The integration does not automatically replay calls with unknown outcomes.
