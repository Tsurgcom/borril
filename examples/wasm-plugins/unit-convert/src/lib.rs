//! A WebAssembly plugin that converts units, so the model calls a tool instead of doing the
//! arithmetic itself.
//!
//! Tools are plain functions over `serde` argument types; the doc comments on those types and
//! their fields are what the model reads. Build it and load the module into any agent:
//!
//! ```sh
//! cargo build --release --target wasm32-unknown-unknown -p unit-convert
//! ```
//!
//! In Python, `Agent(plugins=["target/wasm32-unknown-unknown/release/unit_convert.wasm"])`;
//! in Rust, `WasmPlugin::from_file(...)` from `borril-plugins`.

use borril_plugin_guest::PluginDef;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

const UNITS: &[(&str, &str, f64)] = &[
    ("length", "mm", 0.001),
    ("length", "cm", 0.01),
    ("length", "m", 1.0),
    ("length", "km", 1000.0),
    ("length", "in", 0.0254),
    ("length", "ft", 0.3048),
    ("length", "yd", 0.9144),
    ("length", "mi", 1609.344),
    ("mass", "mg", 0.000_001),
    ("mass", "g", 0.001),
    ("mass", "kg", 1.0),
    ("mass", "t", 1000.0),
    ("mass", "oz", 0.028_349_523_125),
    ("mass", "lb", 0.453_592_37),
    ("volume", "ml", 0.001),
    ("volume", "l", 1.0),
    ("volume", "tsp", 0.004_928_921_593_75),
    ("volume", "tbsp", 0.014_786_764_781_25),
    ("volume", "cup", 0.236_588_236_5),
    ("volume", "gal", 3.785_411_784),
    ("time", "s", 1.0),
    ("time", "min", 60.0),
    ("time", "h", 3600.0),
    ("time", "day", 86_400.0),
    ("time", "week", 604_800.0),
    ("data", "B", 1.0),
    ("data", "KB", 1e3),
    ("data", "MB", 1e6),
    ("data", "GB", 1e9),
    ("data", "KiB", 1024.0),
    ("data", "MiB", 1_048_576.0),
    ("data", "GiB", 1_073_741_824.0),
    ("temperature", "C", 1.0),
    ("temperature", "F", 1.0),
    ("temperature", "K", 1.0),
];

/// Convert a quantity from one unit to another, for example 5 km to mi or 72 F to C.
#[derive(Deserialize, JsonSchema)]
struct ConvertArgs {
    /// The amount to convert.
    value: f64,
    /// Unit of `value`, as listed by `list_units`, for example "km" or "F".
    from: String,
    /// Unit to convert to, in the same category as `from`.
    to: String,
}

#[derive(Serialize)]
struct Converted {
    value: f64,
    unit: String,
    category: &'static str,
}

/// List the units `convert` understands, grouped by category.
#[derive(Deserialize, JsonSchema)]
struct ListUnitsArgs {}

fn lookup(unit: &str) -> Result<(&'static str, f64), String> {
    UNITS
        .iter()
        .find(|(_, name, _)| *name == unit)
        .map(|(category, _, factor)| (*category, *factor))
        .ok_or_else(|| format!("unknown unit '{unit}'; call list_units for the supported units"))
}

fn to_kelvin(value: f64, unit: &str) -> f64 {
    match unit {
        "C" => value + 273.15,
        "F" => (value - 32.0) * 5.0 / 9.0 + 273.15,
        _ => value,
    }
}

fn from_kelvin(value: f64, unit: &str) -> f64 {
    match unit {
        "C" => value - 273.15,
        "F" => (value - 273.15) * 9.0 / 5.0 + 32.0,
        _ => value,
    }
}

fn convert(args: ConvertArgs) -> Result<Converted, String> {
    let (from_category, from_factor) = lookup(&args.from)?;
    let (to_category, to_factor) = lookup(&args.to)?;
    if from_category != to_category {
        return Err(format!(
            "cannot convert {from_category} ({}) to {to_category} ({})",
            args.from, args.to
        ));
    }
    if !args.value.is_finite() {
        return Err(format!("{} is not a finite number", args.value));
    }
    let value = if from_category == "temperature" {
        from_kelvin(to_kelvin(args.value, &args.from), &args.to)
    } else {
        args.value * from_factor / to_factor
    };
    if !value.is_finite() {
        return Err(format!(
            "{} {} in {} is too large to represent",
            args.value, args.from, args.to
        ));
    }
    Ok(Converted {
        value: significant(value),
        unit: args.to,
        category: from_category,
    })
}

fn significant(value: f64) -> f64 {
    format!("{value:.11e}").parse().unwrap_or(value)
}

fn list_units(_: ListUnitsArgs) -> Result<BTreeMap<&'static str, Vec<&'static str>>, String> {
    let mut out: BTreeMap<&'static str, Vec<&'static str>> = BTreeMap::new();
    for (category, unit, _) in UNITS {
        out.entry(category).or_default().push(unit);
    }
    Ok(out)
}

/// Returns the plugin definition exported to Borril.
pub fn plugin() -> PluginDef {
    PluginDef::new("unit-convert", env!("CARGO_PKG_VERSION"))
        .description("Converts lengths, masses, volumes, durations, data sizes and temperatures.")
        .instructions(
            "Use the convert tool for unit conversions instead of doing the arithmetic yourself.",
        )
        .tool("convert", convert)
        .tool("list_units", list_units)
}

borril_plugin_guest::export!(plugin);

#[cfg(test)]
mod tests {
    use super::*;

    fn value(amount: f64, from: &str, to: &str) -> Result<f64, String> {
        convert(ConvertArgs {
            value: amount,
            from: from.into(),
            to: to.into(),
        })
        .map(|converted| converted.value)
    }

    #[test]
    fn keeps_relative_precision_for_small_and_large_results() {
        assert_eq!(value(0.4, "mg", "t"), Ok(4e-10));
        assert_eq!(value(1.0, "B", "GiB"), Ok(9.31322574615e-10));
        assert_eq!(value(1e300, "km", "m"), Ok(1e303));
        assert_eq!(value(212.0, "F", "C"), Ok(100.0));
        assert_eq!(value(5.0, "km", "m"), Ok(5000.0));
    }

    #[test]
    fn refuses_results_that_are_not_finite() {
        assert!(value(1e308, "km", "mm").is_err());
        assert!(value(f64::NAN, "km", "m").is_err());
    }
}
