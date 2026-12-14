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
- Tools are read-only unless built with `Tool::new(name, f).mutating()`.
- Each call runs in a fresh instance with no imports, so a plugin keeps no state between
  calls and has no file, network or clock access. A panic becomes a tool error.
