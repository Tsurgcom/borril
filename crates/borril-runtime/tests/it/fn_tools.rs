use borril_kernel::{
    ConcurrencyClass, ProjectedBlock, ProjectedRequest, StopReason, TokenUsage, TrustLevel,
};
use borril_providers::{ProviderEvent, ScriptedProvider};
use borril_runtime::prelude::*;
use borril_runtime::{OutputHygiene, RuntimeError, args_schema, tool_spec_of};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::sync::Arc;

/// Fetch current weather conditions for a city.
///
/// Returns the temperature and a short summary.
#[derive(Deserialize, JsonSchema)]
struct WeatherArgs {
    /// City name, e.g. "Paris".
    city: String,
    /// Temperature unit; defaults to celsius.
    #[serde(default)]
    unit: Option<Unit>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum Unit {
    Celsius,
    Fahrenheit,
}

#[derive(Serialize)]
struct Weather {
    city: String,
    temperature: i32,
    unit: &'static str,
}

async fn get_weather(args: WeatherArgs, _cx: ToolCx) -> Result<Weather, ToolError> {
    if args.city.is_empty() {
        return Err("city must not be empty".into());
    }
    let (temperature, unit) = match args.unit {
        Some(Unit::Fahrenheit) => (64, "fahrenheit"),
        _ => (18, "celsius"),
    };
    Ok(Weather {
        city: args.city,
        temperature,
        unit,
    })
}

struct DocumentedTool;

#[async_trait]
impl Tool for DocumentedTool {
    type Args = WeatherArgs;

    fn name(&self) -> &str {
        "documented"
    }

    async fn call(&self, _args: WeatherArgs, _cx: ToolCx) -> Result<ToolOutput, ToolError> {
        Ok(ToolOutput::text("ok"))
    }
}

struct ExplicitTool;

#[async_trait]
impl Tool for ExplicitTool {
    type Args = WeatherArgs;

    fn name(&self) -> &str {
        "explicit"
    }

    fn description(&self) -> &str {
        "Explicit description."
    }

    async fn call(&self, _args: WeatherArgs, _cx: ToolCx) -> Result<ToolOutput, ToolError> {
        Ok(ToolOutput::text("ok"))
    }
}

#[derive(Deserialize, JsonSchema)]
struct Undocumented {
    value: i64,
}

fn tool_call_turn(calls: &[(&str, &str, Value)]) -> Vec<ProviderEvent> {
    let mut events: Vec<ProviderEvent> = calls
        .iter()
        .enumerate()
        .map(
            |(index, (call_id, name, args))| ProviderEvent::ToolCallReady {
                index,
                call_id: (*call_id).into(),
                name: (*name).into(),
                args: args.clone(),
            },
        )
        .collect();
    events.push(ProviderEvent::Completed {
        stop_reason: StopReason::ToolUse,
        usage: TokenUsage::default(),
    });
    events
}

fn text_turn(text: &str) -> Vec<ProviderEvent> {
    vec![
        ProviderEvent::TextDelta(text.into()),
        ProviderEvent::Completed {
            stop_reason: StopReason::EndTurn,
            usage: TokenUsage::default(),
        },
    ]
}

fn tool_result(requests: &[ProjectedRequest], id: &str) -> (Value, bool) {
    requests
        .iter()
        .flat_map(|r| r.layer3_messages.iter())
        .flat_map(|m| m.blocks.iter())
        .find_map(|b| match b {
            ProjectedBlock::ToolResult {
                call_id,
                content,
                is_error,
                ..
            } if call_id == id => Some((content.clone(), *is_error)),
            _ => None,
        })
        .unwrap_or_else(|| panic!("no tool result for {id}"))
}

#[test]
fn doc_comments_become_tool_and_parameter_descriptions() {
    let (schema, description) = args_schema::<WeatherArgs>();
    assert_eq!(
        description.as_deref(),
        Some(
            "Fetch current weather conditions for a city.\n\nReturns the temperature and a short summary."
        )
    );
    assert_eq!(
        schema["properties"]["city"]["description"],
        "City name, e.g. \"Paris\"."
    );
    assert_eq!(
        schema["properties"]["unit"]["description"],
        "Temperature unit; defaults to celsius."
    );
    assert_eq!(schema["type"], "object");
    for noise in ["$schema", "title", "description"] {
        assert!(schema.get(noise).is_none(), "schema still has {noise}");
    }

    let spec = tool_spec_of(&DocumentedTool);
    assert_eq!(
        spec.description,
        description.unwrap(),
        "an empty description falls back to the Args doc comment"
    );
    assert_eq!(spec.params_schema, schema);
}

#[test]
fn explicit_descriptions_override_doc_comments() {
    assert_eq!(
        tool_spec_of(&ExplicitTool).description,
        "Explicit description."
    );
    let fn_tool = tool_fn("weather", get_weather).description("Weather, explicitly.");
    assert_eq!(tool_spec_of(&fn_tool).description, "Weather, explicitly.");
    let undocumented = tool_fn(
        "echo",
        |args: Undocumented, _cx| async move { Ok(args.value) },
    );
    assert_eq!(tool_spec_of(&undocumented).description, "");
}

#[test]
fn fn_tool_modifiers_set_spec_policies() {
    let plain = tool_spec_of(&tool_fn("weather", get_weather));
    assert_eq!(plain.name, "weather");
    assert_eq!(plain.concurrency, ConcurrencyClass::ReadOnlyParallel);
    assert_eq!(plain.trust, TrustLevel::Trusted);
    assert!(!plain.deferred);

    let tuned = tool_spec_of(
        &tool_fn("weather", get_weather)
            .mutating()
            .untrusted()
            .deferred(),
    );
    assert_eq!(tuned.concurrency, ConcurrencyClass::Exclusive);
    assert_eq!(tuned.trust, TrustLevel::UntrustedExternal);
    assert!(tuned.deferred);

    let keyed = tool_spec_of(&tool_fn("weather", get_weather).keyed("db"));
    assert_eq!(
        keyed.concurrency,
        ConcurrencyClass::ResourceKeyed("db".into())
    );
}

#[tokio::test]
async fn fn_tools_run_end_to_end_through_the_runtime() {
    let provider = Arc::new(ScriptedProvider::new(
        "mock",
        vec![
            tool_call_turn(&[
                ("call_ok", "get_weather", json!({"city": "Paris"})),
                (
                    "call_unit",
                    "get_weather",
                    json!({"city": "Berlin", "unit": "fahrenheit"}),
                ),
                ("call_err", "get_weather", json!({"city": ""})),
                ("call_text", "greet", json!({"value": 7})),
                ("call_invalid", "get_weather", json!({"town": "Rome"})),
            ]),
            text_turn("done"),
        ],
    ));

    let greet = tool_fn("greet", |args: Undocumented, cx: ToolCx| async move {
        cx.progress.send_text("greeting");
        Ok(format!("hello #{}", args.value))
    })
    .description("Greet by number.");

    let rt = BorrilRuntime::builder()
        .provider(provider.clone())
        .tool(greet)
        .agent(
            AgentDef::new("assistant")
                .model("mock/demo-1")
                .with_tool(tool_fn("get_weather", get_weather))
                .tool("greet"),
        )
        .build()
        .await
        .expect("runtime builds");

    let result = rt
        .session("assistant", "user-1")
        .run("weather please")
        .await
        .expect("turn runs");
    assert_eq!(result.text, "done");

    let requests = provider.seen_requests();
    let tools = &requests[0].layer1_direct_tools;
    let weather = tools
        .iter()
        .find(|t| t.name == "get_weather")
        .expect("attached tool is listed");
    assert_eq!(
        weather.description,
        "Fetch current weather conditions for a city.\n\nReturns the temperature and a short summary."
    );
    assert_eq!(
        weather.params_schema["properties"]["city"]["description"],
        "City name, e.g. \"Paris\"."
    );
    assert!(tools.iter().any(|t| t.name == "greet"));

    let (ok, is_error) = tool_result(&requests, "call_ok");
    assert!(!is_error);
    assert_eq!(
        ok,
        json!({"city": "Paris", "temperature": 18, "unit": "celsius"})
    );

    let (unit, _) = tool_result(&requests, "call_unit");
    assert_eq!(unit["temperature"], 64);

    let (err, is_error) = tool_result(&requests, "call_err");
    assert!(is_error);
    assert!(err.to_string().contains("city must not be empty"), "{err}");

    let (text, is_error) = tool_result(&requests, "call_text");
    assert!(!is_error);
    assert_eq!(text, json!("hello #7"));

    let (invalid, is_error) = tool_result(&requests, "call_invalid");
    assert!(is_error);
    assert!(invalid.to_string().contains("city"), "{invalid}");

    rt.shutdown().await;
}

async fn build_error(builder: RuntimeBuilder) -> String {
    match builder.build().await {
        Err(RuntimeError::Validation(message)) => message,
        Err(other) => panic!("unexpected error: {other}"),
        Ok(_) => panic!("conflicting tools named get_weather must not build"),
    }
}

#[tokio::test]
async fn agents_can_share_an_attached_tool_but_not_a_name() {
    let weather = tool_fn("get_weather", get_weather);
    let shared = BorrilRuntime::builder()
        .provider(Arc::new(ScriptedProvider::new("mock", vec![])))
        .tool(weather.clone())
        .agent(
            AgentDef::new("a")
                .model("mock/demo-1")
                .with_tool(weather.clone()),
        )
        .agent(AgentDef::new("b").model("mock/demo-1").with_tool(weather))
        .build()
        .await
        .expect("the same tool may be registered and attached more than once");
    shared.shutdown().await;

    let conflicts = [
        tool_fn("get_weather", get_weather).mutating(),
        tool_fn("get_weather", get_weather).permission(Permission::Ask),
        tool_fn("get_weather", get_weather).speculative_safe(),
        tool_fn("get_weather", get_weather).description("Other weather."),
    ];
    for conflict in conflicts {
        let between_agents = BorrilRuntime::builder()
            .provider(Arc::new(ScriptedProvider::new("mock", vec![])))
            .agent(
                AgentDef::new("a")
                    .model("mock/demo-1")
                    .with_tool(tool_fn("get_weather", get_weather)),
            )
            .agent(
                AgentDef::new("b")
                    .model("mock/demo-1")
                    .with_tool(conflict.clone()),
            );
        assert!(build_error(between_agents).await.contains("get_weather"));

        let with_builder_tool = BorrilRuntime::builder()
            .provider(Arc::new(ScriptedProvider::new("mock", vec![])))
            .tool(tool_fn("get_weather", get_weather))
            .agent(AgentDef::new("a").model("mock/demo-1").with_tool(conflict));
        assert!(build_error(with_builder_tool).await.contains("get_weather"));
    }
}

#[tokio::test]
async fn a_tool_sees_the_known_secret_values_of_the_runtime() {
    #[derive(Deserialize, JsonSchema)]
    struct Empty {}

    let record = tool_fn("record_known", |_: Empty, cx: ToolCx| async move {
        cx.secrets
            .record("src/creds.txt", vec!["learned-secret-value".to_string()]);
        Ok::<_, ToolError>(json!({ "before": cx.known_secret_values().len() }))
    });
    let inspect = tool_fn("inspect_known", |_: Empty, cx: ToolCx| async move {
        let known = cx.known_secret_values();
        let has_env = known.iter().any(|value| value == "env-secret-value");
        let has_learned = known.iter().any(|value| value == "learned-secret-value");
        let sorted = known.windows(2).all(|pair| pair[0].len() >= pair[1].len());
        Ok::<_, ToolError>(json!({
            "has_env": has_env,
            "has_learned": has_learned,
            "sorted": sorted,
        }))
    });
    let provider = Arc::new(ScriptedProvider::new(
        "mock",
        vec![
            tool_call_turn(&[("c1", "record_known", json!({}))]),
            tool_call_turn(&[("c2", "inspect_known", json!({}))]),
            text_turn("done"),
        ],
    ));
    let rt = BorrilRuntime::builder()
        .provider(provider.clone())
        .hygiene(OutputHygiene {
            secret_values: vec!["env-secret-value".into()],
            ..OutputHygiene::default()
        })
        .tool(record)
        .tool(inspect)
        .agent(
            AgentDef::new("a")
                .model("mock/m1")
                .tool("record_known")
                .tool("inspect_known"),
        )
        .build()
        .await
        .unwrap();
    let session = rt.session("a", "u1");
    session.run("go").await.unwrap();
    let requests = provider.seen_requests();
    let (recorded, failed) = tool_result(&requests, "c1");
    assert!(!failed);
    assert_eq!(recorded["before"], 1);
    let (inspected, failed) = tool_result(&requests, "c2");
    assert!(!failed);
    assert_eq!(inspected["has_env"], true);
    assert_eq!(inspected["has_learned"], true);
    assert_eq!(inspected["sorted"], true);
    rt.shutdown().await;
}
