# Borril in Rust

A Rust host embeds `borril-runtime` in its own Tokio process: no daemon, no socket. Agents are `AgentDef`s registered on a `RuntimeBuilder`; tools are async functions wrapped with `tool_fn`.

Contents: dependencies · complete host · tools · sessions and turns · suspensions · storage · models · tests · reference.

## Dependencies

```sh
cargo add --git https://github.com/Tsurgcom/borril.git --tag v0.4.1 borril-runtime
cargo add --git https://github.com/Tsurgcom/borril.git --tag v0.4.1 --dev borril-providers   # ScriptedProvider for tests (add as a normal dependency to configure providers in code)
cargo add schemars@1 serde_json
cargo add serde --features derive
cargo add tokio --features full
```

- The crates are not on crates.io. Use the same `tag` for every Borril crate.
- `schemars` must be version 1. `borril_runtime::prelude::*` brings in the builder, `AgentDef`, `Session`, `TurnInput`, `TurnOutcome`, `AgentEvent`, the tool types (`tool_fn`, `ToolCx`, `ToolError`, `ToolOutput`, `Permission`), `PermissionMode`, `ResumeDecision`, `DialogAnswer`, `PendingInteraction`, `SqliteStore`, `RetentionPolicy`, `ModelProvider`, plus `JsonSchema`, `Value`, `json!`, `async_trait` and `StreamExt`. Import `Limit`, `LimitName`, `Profile`, `ReasoningEffort`, `UpgradePolicy`, `PostgresStore` and `PostgresOptions` from `borril_runtime` itself, and `PortSpec` from `borril_kernel`.
- Features on `borril-runtime`: `postgres` (`PostgresStore`), `otel` (OTLP HTTP export), `conformance` (store test suite). All off by default.
- Other crates: `borril-plugins` (coding, sandbox, python, web tools, WASM loader; `PythonPlugin` runs calls in-process with no memory limit unless given `.worker(PythonWorker::new(bin))`, a binary whose `main` calls `borrild::run_python_worker_if_requested()` first), `borril-eval` (recording, replay, grading), `borril-kernel` (types the prelude doesn't re-export, such as `FailureCode`, `BudgetPolicy`).

## A complete host

```rust
use borril_runtime::prelude::*;
use serde::{Deserialize, Serialize};

/// Look up the shipping status of one of the customer's orders.
#[derive(Deserialize, JsonSchema)]
struct OrderArgs {
    /// Order number, such as "A-1042".
    order_id: String,
}

#[derive(Serialize)]
struct OrderStatus {
    order_id: String,
    status: &'static str,
}

/// Refund part or all of an order to the customer's card.
#[derive(Deserialize, JsonSchema)]
struct RefundArgs {
    /// Order number, such as "A-1042".
    order_id: String,
    /// Amount to refund, in euros.
    amount_eur: f64,
}

async fn look_up_order(args: OrderArgs, cx: ToolCx) -> Result<OrderStatus, ToolError> {
    if cx.session.key != "user-42" {
        return Err(ToolError::model(format!("no order '{}' for this customer", args.order_id)));
    }
    Ok(OrderStatus { order_id: args.order_id, status: "shipped" })
}

async fn refund_order(args: RefundArgs, _cx: ToolCx) -> Result<String, ToolError> {
    Ok(format!("Refunded {:.2} EUR on {}.", args.amount_eur, args.order_id))
}

pub fn support_agent() -> AgentDef {
    AgentDef::new("support")
        .model("openai/gpt-6.3-astra")
        .instructions("You are the support assistant of a small online shop.")
        .with_tool(tool_fn("look_up_order", look_up_order))
        .with_tool(
            tool_fn("refund_order", refund_order)
                .mutating()
                .permission(Permission::Ask),
        )
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let runtime = BorrilRuntime::builder()
        .providers_from_catalog()
        .sqlite_file("support.db")
        .agent(support_agent())
        .build()
        .await?;

    let session = runtime.session("support", "user-42");
    let input = TurnInput::text("Where is A-1042? It arrived broken, refund it.")
        .with_host_truth(json!({ "plan": "standard" }));
    let mut stream = session.send(input).await?;
    let mut waiting = None;
    while let Some(event) = stream.next().await {
        match event {
            AgentEvent::MessageDelta { delta, .. } => print!("{delta}"),
            AgentEvent::ToolCallStarted { tool_name, args, .. } => println!("\n-> {tool_name}({args})"),
            AgentEvent::ToolCallFinished { tool_name, is_error, .. } => println!("<- {tool_name} error={is_error}"),
            AgentEvent::Suspended { interaction, .. } => waiting = Some(interaction),
            AgentEvent::TurnFinished { outcome, .. } => println!("\n[{outcome:?}]"),
            _ => {}
        }
    }

    if let Some(interaction) = waiting {
        println!("{} {}", interaction.prompt, interaction.payload["args"]);
        let approved = true;
        let stream = if approved {
            session.approve(interaction.interaction_id).await?
        } else {
            session.reject(interaction.interaction_id, "A person declined the refund.").await?
        };
        let result = stream.collect_result().await?;
        println!("{}", result.text);
    }

    runtime.shutdown().await;
    Ok(())
}
```

- `providers_from_catalog()` registers every catalog provider whose key is set (`OPENAI_API_KEY`, ...). Without the key, `build` fails with `ProviderNotSetUp`, which names the variable to set.
- Without `sqlite_file` (or `store`) state is in memory and lost on exit.
- Opt-in session notebook: `.with_notebook()` or `.notebook(NotebookConfig::default().route_uploads_over_bytes(Some(16 * 1024)).expand_macros(true))` on `AgentDef`; pair with `CodingPlugin` or `SandboxPlugin` for `%/` routing and `copy`/`move`/`send_file` (text `"utf-8"` or binary `"base64"` via `AgentEvent::FileSent` + `runtime.load_artifact`), gate zero-cost proactive wakes with `ProactiveSettings::from_notebook(every, "heartbeat.md")`, and manage documents via `Session::notebook_*` (including optimistic CAS `notebook_put_if_rev`). With `.subagents(..)`, the model can pass `output_path` to `spawn_subagent` and `resume_subagent` to save a long reply there and get back only `path`, `rev`, `bytes` and `preview`.
- Build the runtime once. `BorrilRuntime` and `Session` are cheap to clone: put the runtime in your web framework's shared state and call `runtime.session("support", user_id)` per request. Call `runtime.shutdown().await` on exit so running turns reach a safe point.

## Tools

- The args type derives `Deserialize` and `JsonSchema`. Its `///` comment is the tool description; each field's `///` is the parameter description. `Option<T>` fields are optional. `borril_runtime::args_schema::<Args>()` shows what the model sees. Args must be a struct with named fields: an enum or newtype `Args` is refused at registration because providers need an object schema, so put the enum in a field.
- Return `Result<T, ToolError>` where `T: Serialize` (JSON), `String` (text) or `ToolOutput` (`ToolOutput::text(..).with_details(json!(..))`; details go to people, never the model).
- `ToolError::model(msg)` (or `?` on `String`, `&str`, `io::Error`, `serde_json::Error`): the model reads it and can retry. `ToolError::fatal(msg)`: ends the turn. Arguments that don't deserialize go back to the model without calling the function.
- `ToolCx`: `cx.session.key` (scope data by user), `cx.cancel` (cancellation token), `cx.progress.send_text(..)`, `cx.notices.send(..)`, `cx.approved`, `cx.plan_mode`, and `cx.receipt(value).await?`: call it right after an effect that must not repeat (a payment, an email). It is durable when it returns, and if the call is then cut off by a crash, timeout or cancel, the model gets the receipt as the result instead of `RecoveryRequired` or an error.
- Modifiers on `tool_fn(..)`: `.read_only()` (default), `.mutating()`, `.keyed(key)`, `.permission(Permission::AskIfMutating | Allow | Ask)`, `.recovery(Recovery::Manual | Rerun | Report)` (what a restart does with a call whose result was never stored; `Manual` default ends the turn with `RecoveryRequired`, `Rerun` reruns it with the same `call_id`, `Report` gives the model an "interrupted, may have run" error), `.timeout(Duration)` (default 30 s via `RuntimeBuilder::tool_timeout`, capped by `max_tool_timeout`, 30 min), `.untrusted()`, `.deferred()`, `.speculative_safe()`, `.sends_data()`, `.runs_in_plan_mode()`.
- A mutating tool with the default permission is reviewed per the session's permission mode (`auto` default: judge model; `ask`: person; `allow_all`: runs; `plan`: refused). Not marking a state-changing tool as mutating means it runs unreviewed.
- Closures capture shared state:

```rust
let orders = std::sync::Arc::new(OrderStore::connect().await?);
let lookup = tool_fn("look_up_order", move |args: OrderArgs, _cx: ToolCx| {
    let orders = orders.clone();
    async move { orders.get(&args.order_id).await.map_err(ToolError::model) }
});
```

- `ToolOutput::json(..)`, and `.with_image(..)`, `.with_attachment(borril_kernel::ContentPart)` for multimodal results. `ToolError::suspend(PendingInteraction)` lets a tool stop the turn and wait for a person. `tool_fn(..).description(..)` overrides the doc-comment description.
- Share a tool between agents: `RuntimeBuilder::tool(tool_fn(..))` once, then `AgentDef::tool("look_up_order")` by name. Implement the `Tool` trait (`type Args`, `name`, `effect`, `call`) for tools that are types with fields.
- Built-ins enabled by name: `.tool(ASK_USER_TOOL)` (model asks the user questions), `.tool(PROPOSE_PLAN_TOOL)` (plan mode; `borril_runtime::PROPOSE_PLAN_TOOL`).

## AgentDef essentials

`AgentDef::new(name)` then: `.model("provider/model")`, `.instructions(..)`, `.purpose(..)`, `.surface(..)`, `.fallback_model(..)`, `.utility_model(..)`, `.switchable_models(..)`, `.reasoning_effort(ReasoningEffort::..)`, `.with_tool(..)`, `.tool(name)`, `.plugin(name)`, `.pinned_skill(..)`, `.available_skill(..)`, `.file_skills(&FileSkillCatalog::discover(dir)?)?` (`borril_runtime::skills::FileSkillCatalog`; `.file_skill`/`.pinned_file_skill` add one), `.subagents(..)`, `.max_steps(n)`, `.max_turn_spend_microdollars(n)` (money is micro-dollars: `3_000_000` = $3), `.max_subagent_depth(Limit::..)`, `.max_context_tokens(n)` (400,000 by default), `.compact_at_tokens(n)` (128,000 by default; `None` = only when the window is almost full), `.idle_evict(..)`, `.port(PortSpec { .. })`, `.time(..)`. Limits are `Limit::Unset` (profile decides), `Limit::Unlimited` or a value. The judge model is set with `runtime.set_template_judge_model(agent, model)`; the permission mode with `runtime.set_template_permission_mode(agent, mode)` or `session.set_permission_mode(Some(PermissionMode::Ask))`.

## Sessions and turns

- `session.run(input).await? -> TurnResult` (`text`, `output`, `outcome`, usage). `session.send(input).await? -> TurnStream` (a `futures::Stream<Item = AgentEvent>`; `collect_result()` drains it). Input is `&str`, `String` or `TurnInput::text(..)` with `.with_host_truth(json!(..))`, `.with_attachments(..)`.
- Events: `MessageDelta`, `ReasoningDelta`, `ToolCallArgsDelta`, `ToolCallStarted`, `ToolCallProgress`, `ToolCallFinished`, `ToolJudged`, `Usage`, `Retrying`/`StreamReset` (discard partial text), `Suspended`, `TurnFinished { outcome }`, `Gap`. Use `TurnResult.text` as the final answer.
- `TurnOutcome`: `Completed`, `BudgetExhausted` (hit its spend or step cap and wrapped up), `Suspended { interaction, .. }`, `Failed { code, detail, .. }` (a `FailureCode` such as `Cancelled`, `RecoveryRequired`, `ModelFatal`, `ContentFiltered`), `GateFailed`. `Session::run` returns `Ok` for the first three and `Err(RuntimeError::TurnFailed(result))` for `Failed` and `GateFailed`, besides errors such as `RuntimeError::DailySpendLimitReached`. `send(..).await?.collect_result().await?` returns every outcome as `Ok`.
- `session.send_with_idempotency(input, key)` deduplicates a retried request for the same turn. `TurnInput::json(value)` sends structured input. `session.events()` subscribes to every event of the session's agent, whatever started the work (another tab, a schedule).
- Other session methods: `steer`, `cancel`, `undo`, `redo`, `edit`, `compact`, `schedule_once(Duration | SystemTime, input)`, `schedule_every(Duration, input)`, `schedules`, `cancel_schedule`, `set_timezone`, `set_permission_mode`, `delete`, `export`, `with_port(port)`.
- Runtime-level: `runtime.delete_key(user)` erases a user across agents; `set_daily_spend_cap(user, Some(Limit::At(25_000_000)))`; `switch_model(..)` may return `RuntimeError::ConfirmationRequired`, then retry with `switch_model_confirmed`.

## Suspensions

```rust
let result = session.run("Refund A-1042.").await?;
if let TurnOutcome::Suspended { interaction, .. } = &result.outcome {
    // interaction.kind: "tool_approval", "ask_user" or "plan_approval"
    // store interaction.interaction_id; answer later from any process on the same store
    let done = session
        .approve(interaction.interaction_id.clone())
        .await?
        .collect_result()
        .await?;
    println!("{}", done.text);
}
```

Answer with `approve`, `reject(id, reason)`, `approve_for_session(id)` (grants the pending call's tool once the answer wins), `approve_with_rule(..)` + `suggested_rule(..)`, `answer(id, Vec<DialogAnswer>)` for `ask_user` (use `borril_runtime::interaction_dialog(&interaction)`), or `approve_plan(id, Some(PermissionMode::Ask))`. Each returns a `TurnStream`. A suspended session hibernates; nothing waits in memory.

## Storage

```rust
// SQLite file (WAL). One process owns the file at a time.
BorrilRuntime::builder().sqlite_file("support.db");

// Postgres: add features = ["postgres"] to the borril-runtime dependency
use std::sync::Arc;
use borril_runtime::{BorrilRuntime, PostgresOptions, PostgresStore};

let store = PostgresStore::connect_with_options(
    "postgres://borril@db.internal/borril?sslmode=require",
    PostgresOptions { schema: Some("support_desk".into()), ..PostgresOptions::default() },
)
.await?;
let runtime = BorrilRuntime::builder().store(Arc::new(store)).build().await?;
```

- Schema upgrades: `SqliteOptions::upgrade` / `PostgresOptions::upgrade` take `UpgradePolicy::Automatic` (default) or `UpgradePolicy::Explicit`; `SqliteStore::upgrade_file` / `PostgresStore::upgrade` do what `borrild upgrade` does.
- Retention: `runtime.gc(&RetentionPolicy { .. })`.
- Production: `.profile(Profile::Production)` (the builder never reads `BORRIL_PROFILE`; call `borril_runtime::resolve_profile` for that), `.limit(LimitName::StepsPerTurn, Limit::At(80))?` (it returns a `Result`), `.confirm_allow_all(true)` only when intended.

## Models

- `providers_from_catalog()` for env keys; `.provider(Arc<dyn ModelProvider>)` for one provider (same id replaces the catalog one); `.models_file(path)` merges a catalog file; `.pricing(pattern, ModelPricing)` prices a model so a production spend cap accepts it.
- Model IDs are `provider/model` from the catalog: `openai/gpt-6.3-astra`, `anthropic/claude-opus-5-5`, `anthropic/claude-haiku-4-5`, `gemini/gemini-2.5-pro`, ... Don't invent IDs.

## Tests with ScriptedProvider

Put `support_agent()` in your library so tests reuse the production definition, then swap only the provider.

```rust
use borril_providers::ScriptedProvider;
use borril_runtime::prelude::*;
use my_app::support_agent;
use std::sync::Arc;

async fn runtime_with(model: ScriptedProvider, db: &std::path::Path) -> BorrilRuntime {
    BorrilRuntime::builder()
        .provider(Arc::new(model))
        .sqlite_file(db)
        .agent(support_agent())
        .build()
        .await
        .unwrap()
}

#[tokio::test]
async fn looks_up_the_order_before_answering() {
    let dir = std::env::temp_dir().join(format!("skill-test-a-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let model = ScriptedProvider::new(
        "openai",
        vec![
            ScriptedProvider::tool_calls([("look_up_order", json!({ "order_id": "A-1042" }))]),
            ScriptedProvider::text("Order A-1042 has shipped."),
        ],
    );
    let runtime = runtime_with(model.clone(), &dir.join("t.db")).await;
    let mut turn = runtime.session("support", "user-42").send("Where is A-1042?").await.unwrap();
    let mut calls = Vec::new();
    while let Some(event) = turn.next().await {
        if let AgentEvent::ToolCallFinished { tool_name, result, is_error, .. } = event {
            assert!(!is_error);
            calls.push((tool_name, result));
        }
    }
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].1["status"], "shipped");
    assert_eq!(model.seen_requests().len(), 2);
    runtime.shutdown().await;
}

#[tokio::test]
async fn refund_waits_for_approval_across_restart() {
    let dir = std::env::temp_dir().join(format!("skill-test-b-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let db = dir.join("t.db");

    let first = runtime_with(
        ScriptedProvider::new(
            "openai",
            vec![ScriptedProvider::tool_calls([(
                "refund_order",
                json!({ "order_id": "A-1042", "amount_eur": 25.0 }),
            )])],
        ),
        &db,
    )
    .await;
    let result = first.session("support", "user-42").run("Refund A-1042.").await.unwrap();
    let TurnOutcome::Suspended { interaction, .. } = result.outcome else {
        panic!("expected a suspension, got {:?}", result.outcome);
    };
    assert_eq!(interaction.kind, "tool_approval");
    first.shutdown().await;

    let second = runtime_with(
        ScriptedProvider::new("openai", vec![ScriptedProvider::text("Refund issued.")]),
        &db,
    )
    .await;
    let done = second
        .session("support", "user-42")
        .approve(interaction.interaction_id)
        .await
        .unwrap()
        .collect_result()
        .await
        .unwrap();
    assert_eq!(done.text, "Refund issued.");
    second.shutdown().await;
}
```

- `[dev-dependencies]`: `borril-providers`, `tokio` (`macros`, `rt-multi-thread`), `serde`.
- Script entries: `ScriptedProvider::text(..)` answers; `ScriptedProvider::tool_calls([(name, json!(..)), ..])` calls tools. Use the real provider id. `seen_requests()` returns what the model received (system prompt, tools, history). Also: `with_judge_scripts(..)`, `with_context_window(model, tokens)`, `with_token_delay(d)`. Crash test: `ScriptedProvider::from_turns(id, vec![.., ScriptedProvider::hold()])` never answers that call; wait for `seen_requests()`, `runtime.shutdown().await` (a mid-turn shutdown leaves the turn as a crash would), build a second runtime on the same `sqlite_file` and `send_with_idempotency` the same key to get the recovered outcome.
- For graded CI suites use `borril-eval` (`RecordingProvider`, `EvalExpects`, `grade_record`, `SuiteReport::exit_code()`): https://borril.com/docs/guides/testing.

## Reference

https://borril.com/docs/reference/rust (runtime, agents, tools, stores, providers, plugins).
