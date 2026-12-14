use borril_kernel::{StopReason, TokenUsage};
use borril_providers::{AnthropicMessagesProvider, ModelProvider, ProviderEvent, ScriptedProvider};
use borril_runtime::prelude::*;
use serde::{Deserialize, Serialize};
use std::sync::Arc;

/// Fetch current weather conditions for a city.
#[derive(Deserialize, JsonSchema)]
struct WeatherArgs {
    /// City name, e.g. "Paris" or "Tokyo".
    city: String,
    /// Temperature unit; defaults to celsius.
    #[serde(default)]
    unit: Unit,
}

#[derive(Clone, Copy, Default, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum Unit {
    #[default]
    Celsius,
    Fahrenheit,
}

#[derive(Serialize)]
struct Weather {
    city: String,
    temperature: i32,
    unit: Unit,
    condition: &'static str,
}

async fn get_weather(args: WeatherArgs, cx: ToolCx) -> Result<Weather, ToolError> {
    cx.progress
        .send_text(format!("Looking up weather for {}...", args.city));
    let (celsius, condition) = match args.city.to_lowercase().as_str() {
        "paris" => (18, "partly cloudy"),
        "berlin" => (15, "crisp breeze"),
        "tokyo" => (22, "clear skies"),
        _ => (20, "mild"),
    };
    let temperature = match args.unit {
        Unit::Celsius => celsius,
        Unit::Fahrenheit => celsius * 9 / 5 + 32,
    };
    Ok(Weather {
        city: args.city,
        temperature,
        unit: args.unit,
        condition,
    })
}

fn demo_provider() -> Arc<dyn ModelProvider> {
    Arc::new(ScriptedProvider::new(
        "demo",
        vec![
            vec![
                ProviderEvent::ToolCallReady {
                    index: 0,
                    call_id: "call_weather_1".into(),
                    name: "get_weather".into(),
                    args: json!({"city": "Paris", "unit": "celsius"}),
                },
                ProviderEvent::Completed {
                    stop_reason: StopReason::ToolUse,
                    usage: TokenUsage {
                        input_tokens: 140,
                        output_tokens: 24,
                        ..Default::default()
                    },
                },
            ],
            vec![
                ProviderEvent::TextDelta("It is currently ".into()),
                ProviderEvent::TextDelta("18°C and partly cloudy in Paris.".into()),
                ProviderEvent::Completed {
                    stop_reason: StopReason::EndTurn,
                    usage: TokenUsage {
                        input_tokens: 210,
                        output_tokens: 18,
                        cached_read_tokens: 120,
                        ..Default::default()
                    },
                },
            ],
        ],
    ))
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let demo_mode =
        std::env::args().any(|a| a == "--demo") || std::env::var("ANTHROPIC_API_KEY").is_err();

    let (provider, model): (Arc<dyn ModelProvider>, &str) = if demo_mode {
        eprintln!(
            "[demo mode] Running with offline ScriptedProvider (set ANTHROPIC_API_KEY for live calls)"
        );
        (demo_provider(), "demo/weather-sim")
    } else {
        (
            Arc::new(AnthropicMessagesProvider::from_env()?),
            "anthropic/claude-sonnet-5-5",
        )
    };

    let rt = BorrilRuntime::builder()
        .provider(provider)
        .agent(
            AgentDef::new("assistant")
                .model(model)
                .with_tool(tool_fn("get_weather", get_weather))
                .instructions("Always call get_weather before answering weather questions."),
        )
        .build()
        .await?;

    let session = rt.session("assistant", "user-1");

    let mut stream = session.send("What is the weather in Paris?").await?;
    while let Some(ev) = stream.next().await {
        match ev {
            AgentEvent::ToolCallStarted {
                tool_name, args, ..
            } => {
                eprintln!("[tool] {tool_name}({args})");
            }
            AgentEvent::ToolCallProgress { progress, .. } => {
                eprintln!("[progress] {}", progress.message.unwrap_or_default());
            }
            AgentEvent::ToolCallFinished {
                tool_name,
                is_error,
                duration_ms,
                ..
            } => {
                eprintln!("[tool done] {tool_name} error={is_error} ({duration_ms}ms)");
            }
            AgentEvent::MessageDelta { delta, .. } => {
                print!("{delta}");
            }
            AgentEvent::TurnFinished { outcome, .. } => {
                println!("\n\n[finished] {outcome:?}");
            }
            _ => {}
        }
    }

    rt.shutdown().await;
    Ok(())
}
