use borril_plugin_guest::{Level, PluginDef, log, now_ms};
use schemars::JsonSchema;
use serde::Deserialize;

/// Return the host's current time in milliseconds since the Unix epoch.
#[derive(Deserialize, JsonSchema)]
struct NowArgs {}

/// Write lines to the host log.
#[derive(Deserialize, JsonSchema)]
struct LogArgs {
    /// Text of each line.
    text: String,
    /// One of error, warn, info, debug or trace.
    level: String,
    /// How many lines to write.
    times: u32,
}

/// Panic with a message.
#[derive(Deserialize, JsonSchema)]
struct PanicArgs {
    /// The panic message.
    message: String,
}

fn now(_: NowArgs) -> Result<i64, String> {
    Ok(now_ms())
}

fn write_log(args: LogArgs) -> Result<u32, String> {
    let level = match args.level.as_str() {
        "error" => Level::Error,
        "warn" => Level::Warn,
        "info" => Level::Info,
        "debug" => Level::Debug,
        "trace" => Level::Trace,
        other => return Err(format!("unknown level '{other}'")),
    };
    for i in 0..args.times {
        log!(level, "{} {i}", args.text);
    }
    Ok(args.times)
}

fn panic(args: PanicArgs) -> Result<(), String> {
    panic!("{}", args.message)
}

/// Returns the plugin definition exported to Borril.
pub fn plugin() -> PluginDef {
    PluginDef::new("probe", env!("CARGO_PKG_VERSION"))
        .description("Exercises the host imports and panics, for tests.")
        .tool("now", now)
        .tool("log", write_log)
        .tool("panic", panic)
}

borril_plugin_guest::export!(plugin);
