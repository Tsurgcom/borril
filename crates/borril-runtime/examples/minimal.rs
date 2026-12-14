//! The smallest Rust embed: one agent with one typed tool, running in your process.
//!
//! `tool_fn` turns an async function into a tool. The doc comments on its argument type and
//! fields are the descriptions the model reads. Both questions go to the same session, so the
//! second one is answered with the first in context.
//!
//! ```sh
//! ANTHROPIC_API_KEY=... cargo run -p borril-runtime --example minimal
//! ```

use borril_runtime::prelude::*;
use serde::{Deserialize, Serialize};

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

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let runtime = BorrilRuntime::builder()
        .providers_from_catalog()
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
        if let TurnOutcome::Failed { detail, .. } = reply.outcome {
            return Err(detail.into());
        }
        println!("{}\n", reply.text);
    }

    runtime.shutdown().await;
    Ok(())
}
