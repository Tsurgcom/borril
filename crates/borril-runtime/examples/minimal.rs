//! The smallest Rust embed: one agent with one typed tool, running in your process.
//!
//! `tool_fn` turns an async function into a tool. The doc comments on its argument type and
//! fields are the descriptions the model reads. Both questions go to the same session, so the
//! second one is answered with the first in context.
//!
//! ```sh
//! cargo run -p borril-runtime --example minimal
//! ```
//!
//! Without `ANTHROPIC_API_KEY` it runs offline: a `ScriptedProvider` plays Claude's part, and
//! everything else is real. Set the key to talk to Claude.

use borril_providers::ScriptedProvider;
use borril_runtime::prelude::*;
use serde::{Deserialize, Serialize};
use std::sync::Arc;

/// Get the weekend weather forecast for a city.
#[derive(Deserialize, JsonSchema)]
struct ForecastArgs {
    /// City name, such as "Paris".
    city: String,
}

#[derive(Serialize)]
struct Forecast {
    city: String,
    temperature_c: i32,
    condition: &'static str,
    rain: &'static str,
}

async fn get_weather(args: ForecastArgs, _cx: ToolCx) -> Result<Forecast, ToolError> {
    let (temperature_c, condition, rain) = match args.city.to_lowercase().as_str() {
        "paris" => (18, "partly cloudy", "40%"),
        "tokyo" => (22, "sunny", "10%"),
        _ => (20, "mild", "20%"),
    };
    Ok(Forecast {
        city: args.city,
        temperature_c,
        condition,
        rain,
    })
}

fn offline_model() -> ScriptedProvider {
    ScriptedProvider::new(
        "anthropic",
        vec![
            ScriptedProvider::tool_calls([
                ("get_weather", json!({"city": "Paris"})),
                ("get_weather", json!({"city": "Tokyo"})),
            ]),
            ScriptedProvider::text(
                "Tokyo: sunny, 22 °C and only a 10% chance of rain. Paris is cloudier.",
            ),
            ScriptedProvider::text("Light layers and sunglasses; Tokyo will be warm and bright."),
        ],
    )
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let builder = if std::env::var_os("ANTHROPIC_API_KEY").is_some() {
        BorrilRuntime::builder().providers_from_catalog()
    } else {
        eprintln!(
            "[offline: a scripted model plays Claude; set ANTHROPIC_API_KEY for the real one]"
        );
        BorrilRuntime::builder().provider(Arc::new(offline_model()))
    };
    plan_a_picnic(builder, |reply| println!("{reply}\n")).await
}

async fn plan_a_picnic(
    builder: RuntimeBuilder,
    mut on_reply: impl FnMut(&str),
) -> Result<(), Box<dyn std::error::Error>> {
    let runtime = builder
        .agent(
            AgentDef::new("picnic")
                .model("anthropic/claude-sonnet-5-5")
                .instructions(
                    "Use get_weather to check the weather before answering. \
                     Recommend the city with the better weather for a picnic.",
                )
                .with_tool(tool_fn("get_weather", get_weather)),
        )
        .build()
        .await?;

    let session = runtime.session("picnic", "me");
    for question in [
        "Paris or Tokyo for a picnic this weekend?",
        "What should I wear there?",
    ] {
        let reply = session.run(question).await?;
        on_reply(&reply.text);
    }

    runtime.shutdown().await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn runs_offline() {
        let mut replies = Vec::new();
        let builder = BorrilRuntime::builder().provider(Arc::new(offline_model()));
        plan_a_picnic(builder, |reply| replies.push(reply.to_string()))
            .await
            .unwrap();
        assert_eq!(replies.len(), 2);
        assert!(replies[0].starts_with("Tokyo"), "{replies:?}");
    }
}
