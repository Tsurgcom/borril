# borril-plugin-guest

Write Borril plugins in Rust and compile them to WebAssembly. The crate implements the plugin
ABI described in `borril-plugins`, so a plugin is a few plain functions:

```rust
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

`Cargo.toml`:

```toml
[lib]
crate-type = ["cdylib"]

[dependencies]
borril-plugin-guest = { path = "path/to/borril/crates/borril-plugin-guest" }
schemars = "1"
serde = { version = "1", features = ["derive"] }
```

Build with `cargo build --release --target wasm32-unknown-unknown` and enable the `.wasm`
file from Rust with `WasmPlugin::from_file`, from `borrild` with `--plugin`, or from Python
with `Agent(plugins=["./words.wasm"])`.

- The doc comment on the argument type is the tool description, and field doc comments
  describe the parameters.
- A tool returns any `Serialize` value, or an error whose text the model sees.
- Tools are read-only unless built with `Tool::new(name, f).mutating()`. A mutating tool's
  calls do not run in parallel and plan mode refuses them, but they are not sent for
  approval review: a guest cannot reach host files or the network, so its tools run
  without review.
- `log!("...")` and `log!(Level::Warn, "...")` emit a `tracing` event in the host, which
  the model never sees. A Rust host's subscriber records it, `borrild` writes it to stderr
  and the Python SDK logs it to `borril.daemon`. `now_ms()` returns the host's clock in
  milliseconds since the Unix epoch.
- A panic becomes a tool error that carries the panic message and its source location.
- Each call runs in a fresh instance, so a plugin keeps no state between calls, and it has
  no file or network access.
- The crate implements plugin ABI version 2, so its plugins need a Borril that loads
  version 2.
