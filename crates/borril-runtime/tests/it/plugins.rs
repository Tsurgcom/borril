use borril_kernel::{
    InstructionBlock, InstructionSource, ProjectedBlock, ProjectedRequest, SkillSummary,
    StopReason, TokenUsage,
};
use borril_providers::{ProviderEvent, ProviderRequestOverrides, ScriptedProvider};
use borril_runtime::prelude::*;
use borril_runtime::skills::FileSkillCatalog;
use borril_runtime::{
    BeforeProviderRequestInput, BeforeToolDecision, BeforeToolInput, ComposedHooks, RuntimeError,
    ToolHandler,
};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

/// Roll a die.
#[derive(serde::Deserialize, JsonSchema)]
struct RollArgs {
    /// Number of sides.
    sides: u32,
}

async fn roll(args: RollArgs, cx: ToolCx) -> Result<String, ToolError> {
    Ok(format!("{} rolled {}", cx.instance_id.key, args.sides))
}

#[derive(Default)]
struct CountingHooks {
    before_tool: AtomicUsize,
    deny: Option<&'static str>,
}

#[async_trait]
impl HookHandler for CountingHooks {
    async fn before_tool(&self, input: BeforeToolInput) -> BeforeToolDecision {
        self.before_tool.fetch_add(1, Ordering::SeqCst);
        match self.deny {
            Some(name) if input.tool_name == name => BeforeToolDecision::Deny {
                reason: format!("{name} is blocked by the plugin"),
            },
            _ => BeforeToolDecision::Allow,
        }
    }
}

struct Dice {
    hooks: Option<Arc<CountingHooks>>,
}

impl Plugin for Dice {
    fn name(&self) -> &str {
        "dice"
    }

    fn description(&self) -> &str {
        "Random numbers."
    }

    fn register(&self, plugin: &mut PluginRegistrar) {
        plugin
            .tool(tool_fn("roll", roll))
            .skill(SkillSummary {
                id: "fair-play".into(),
                summary: "Rules for fair games.".into(),
                body_md: Some("FAIR-BODY: never reroll.".into()),
            })
            .skill_resources(
                "fair-play",
                [("references/rules.md", "RULES-CONTENT: one roll each.")],
            )
            .instructions("DICE-INSTRUCTIONS: roll when asked.");
        if let Some(hooks) = &self.hooks {
            plugin.hooks(hooks.clone());
        }
    }
}

struct Named(&'static str, &'static str);

impl Plugin for Named {
    fn name(&self) -> &str {
        self.0
    }

    fn register(&self, plugin: &mut PluginRegistrar) {
        plugin.tool(tool_fn(self.1, roll));
    }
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

fn tool_names(request: &ProjectedRequest) -> Vec<String> {
    request
        .layer1_direct_tools
        .iter()
        .map(|t| t.name.clone())
        .collect()
}

async fn build_error(builder: RuntimeBuilder) -> String {
    match builder.build().await {
        Err(RuntimeError::Validation(message)) => message,
        Err(other) => panic!("unexpected error: {other}"),
        Ok(_) => panic!("the runtime must not build"),
    }
}

#[tokio::test]
async fn a_plugin_is_enabled_only_for_agents_that_name_it() {
    let provider = Arc::new(ScriptedProvider::new(
        "mock",
        vec![
            tool_call_turn(&[
                ("call_roll", "roll", json!({"sides": 6})),
                ("call_load", "load_skill", json!({"skill_id": "fair-play"})),
            ]),
            text_turn("rolled"),
            text_turn("plain"),
        ],
    ));
    let rt = BorrilRuntime::builder()
        .provider(provider.clone())
        .plugin(Dice { hooks: None })
        .agent(
            AgentDef::new("gamer")
                .model("mock/demo-1")
                .instructions("Be fun.")
                .plugin("dice"),
        )
        .agent(AgentDef::new("plain").model("mock/demo-1"))
        .build()
        .await
        .expect("runtime builds");

    let plugins = rt.list_plugins().await;
    assert_eq!(plugins.len(), 1);
    assert_eq!(plugins[0].name, "dice");
    assert_eq!(plugins[0].description, "Random numbers.");
    assert_eq!(plugins[0].tools, ["roll"]);
    assert_eq!(plugins[0].skills, ["fair-play"]);
    assert_eq!(
        rt.template_plugins("gamer").await.as_deref(),
        Some(&["dice".to_string()][..])
    );

    let reply = rt.session("gamer", "alice").run("roll").await.unwrap();
    assert_eq!(reply.text, "rolled");
    let reply = rt.session("plain", "bob").run("hi").await.unwrap();
    assert_eq!(reply.text, "plain");

    let requests = provider.seen_requests();
    let gamer = &requests[0];
    assert!(tool_names(gamer).contains(&"roll".to_string()));
    assert!(tool_names(gamer).contains(&"read_skill_resource".to_string()));
    assert_eq!(gamer.layer1_persona, "Be fun.");
    assert_eq!(
        gamer.layer1_prompt.app_instructions,
        [InstructionBlock {
            kind: InstructionSource::Plugin,
            source: "dice".into(),
            text: "DICE-INSTRUCTIONS: roll when asked.".into(),
        }]
    );
    assert!(
        gamer
            .layer1_available_skills
            .iter()
            .any(|s| s.id == "fair-play")
    );

    let (rolled, is_error) = tool_result(&requests, "call_roll");
    assert!(!is_error);
    assert_eq!(rolled, json!("alice rolled 6"));

    let (loaded, is_error) = tool_result(&requests, "call_load");
    assert!(!is_error);
    assert_eq!(loaded["resources"], json!(["references/rules.md"]));
    assert!(loaded.to_string().contains("FAIR-BODY"));
    assert!(!loaded.to_string().contains("RULES-CONTENT"));

    let plain = requests.last().unwrap();
    assert!(!tool_names(plain).contains(&"roll".to_string()));
    assert!(plain.layer1_available_skills.is_empty());
    assert!(plain.layer1_prompt.app_instructions.is_empty());

    rt.shutdown().await;
}

#[tokio::test]
async fn file_skill_resources_are_listed_by_load_skill() {
    let root = std::env::temp_dir().join(format!("borril-plugin-skills-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(root.join("guide/references")).unwrap();
    std::fs::write(
        root.join("guide/SKILL.md"),
        "---\nname: guide\ndescription: A guide.\n---\nGUIDE-BODY\n",
    )
    .unwrap();
    std::fs::write(root.join("guide/references/api.md"), "API-CONTENT").unwrap();
    let catalog = FileSkillCatalog::discover(&root).unwrap();
    std::fs::remove_dir_all(&root).unwrap();

    let provider = Arc::new(ScriptedProvider::new(
        "mock",
        vec![
            tool_call_turn(&[("call_load", "load_skill", json!({"skill_id": "guide"}))]),
            text_turn("done"),
        ],
    ));
    let rt = BorrilRuntime::builder()
        .provider(provider.clone())
        .agent(
            AgentDef::new("reader")
                .model("mock/demo-1")
                .file_skills(&catalog)
                .unwrap(),
        )
        .build()
        .await
        .unwrap();
    rt.session("reader", "u").run("go").await.unwrap();
    let (loaded, _) = tool_result(&provider.seen_requests(), "call_load");
    assert_eq!(loaded["resources"], json!(["references/api.md"]));
    assert!(loaded.to_string().contains("GUIDE-BODY"));
    assert!(!loaded.to_string().contains("API-CONTENT"));
    rt.shutdown().await;
}

#[tokio::test]
async fn plugin_hooks_run_only_for_enabling_templates_beside_host_hooks() {
    let plugin_hooks = Arc::new(CountingHooks {
        before_tool: AtomicUsize::new(0),
        deny: Some("roll"),
    });
    let host_hooks = Arc::new(CountingHooks::default());
    let provider = Arc::new(ScriptedProvider::new(
        "mock",
        vec![
            tool_call_turn(&[("call_a", "roll", json!({"sides": 4}))]),
            text_turn("a"),
            tool_call_turn(&[("call_b", "roll_free", json!({"sides": 4}))]),
            text_turn("b"),
        ],
    ));
    let shared_provider = Arc::new(ScriptedProvider::new(
        "mock",
        vec![
            tool_call_turn(&[("call_shared", "roll", json!({"sides": 4}))]),
            text_turn("shared"),
        ],
    ));
    let rt = BorrilRuntime::builder()
        .provider(shared_provider.clone())
        .plugin(Dice {
            hooks: Some(plugin_hooks.clone()),
        })
        .plugin(Named("plain-roll", "roll"))
        .agent(AgentDef::new("hooked").model("mock/demo-1").plugin("dice"))
        .agent(
            AgentDef::new("free")
                .model("mock/demo-1")
                .plugin("plain-roll"),
        )
        .build()
        .await
        .expect("plugins may share a tool name when no template enables both");
    rt.session("free", "u").run("roll").await.unwrap();
    let (rolled, is_error) = tool_result(&shared_provider.seen_requests(), "call_shared");
    assert!(
        !is_error,
        "the free template runs its own plugin's roll: {rolled}"
    );
    assert_eq!(plugin_hooks.before_tool.load(Ordering::SeqCst), 0);
    rt.shutdown().await;

    let rt = BorrilRuntime::builder()
        .provider(provider.clone())
        .hooks(host_hooks.clone())
        .plugin(Dice {
            hooks: Some(plugin_hooks.clone()),
        })
        .agent(AgentDef::new("hooked").model("mock/demo-1").plugin("dice"))
        .agent(AgentDef::new("free").model("mock/demo-1").tool("roll_free"))
        .tool(tool_fn("roll_free", roll))
        .build()
        .await
        .unwrap();
    rt.session("hooked", "u").run("roll").await.unwrap();
    let (denied, is_error) = tool_result(&provider.seen_requests(), "call_a");
    assert!(is_error);
    assert!(
        denied.to_string().contains("blocked by the plugin"),
        "{denied}"
    );
    assert_eq!(plugin_hooks.before_tool.load(Ordering::SeqCst), 1);
    assert_eq!(host_hooks.before_tool.load(Ordering::SeqCst), 1);

    rt.session("free", "u").run("roll").await.unwrap();
    assert_eq!(plugin_hooks.before_tool.load(Ordering::SeqCst), 1);
    assert_eq!(host_hooks.before_tool.load(Ordering::SeqCst), 2);
    rt.shutdown().await;
}

#[tokio::test]
async fn plugin_names_and_tools_are_validated_at_build() {
    let mock = || Arc::new(ScriptedProvider::new("mock", vec![]));

    let unknown = BorrilRuntime::builder()
        .provider(mock())
        .agent(AgentDef::new("a").model("mock/demo-1").plugin("missing"));
    assert!(
        build_error(unknown)
            .await
            .contains("unknown plugin 'missing'")
    );

    let host_clash = BorrilRuntime::builder()
        .provider(mock())
        .tool(tool_fn("roll", roll))
        .plugin(Dice { hooks: None });
    let message = build_error(host_clash).await;
    assert!(
        message.contains("'roll'") && message.contains("host tool"),
        "{message}"
    );

    let attached_clash = BorrilRuntime::builder()
        .provider(mock())
        .plugin(Dice { hooks: None })
        .agent(
            AgentDef::new("a")
                .model("mock/demo-1")
                .with_tool(tool_fn("roll", roll)),
        );
    assert!(build_error(attached_clash).await.contains("roll"));

    let duplicate = BorrilRuntime::builder()
        .provider(mock())
        .plugin(Named("twice", "a"))
        .plugin(Named("twice", "b"));
    assert!(build_error(duplicate).await.contains("already registered"));

    let reserved = BorrilRuntime::builder()
        .provider(mock())
        .plugin(Named("sneaky", "load_skill"));
    assert!(build_error(reserved).await.contains("built-in tool"));

    let bad_name = BorrilRuntime::builder()
        .provider(mock())
        .plugin(Named("Bad Name", "x"));
    assert!(build_error(bad_name).await.contains("plugin name"));

    struct BadResources;
    impl Plugin for BadResources {
        fn name(&self) -> &str {
            "bad-resources"
        }
        fn register(&self, plugin: &mut PluginRegistrar) {
            plugin
                .skill(SkillSummary {
                    id: "s".into(),
                    summary: "s".into(),
                    body_md: Some("b".into()),
                })
                .skill_resources("s", [("../escape.md", "x")]);
        }
    }
    let bad = BorrilRuntime::builder()
        .provider(mock())
        .plugin(BadResources);
    assert!(build_error(bad).await.contains("not a valid relative path"));
}

#[tokio::test]
async fn templates_enabling_plugins_reject_conflicting_tools_and_skills() {
    let rt = BorrilRuntime::builder()
        .provider(Arc::new(ScriptedProvider::new("mock", vec![])))
        .plugin(Dice { hooks: None })
        .plugin(Named("other", "roll"))
        .agent(AgentDef::new("one").model("mock/demo-1").plugin("other"))
        .build()
        .await;
    assert!(
        rt.is_ok(),
        "plugins may share tool names when no template enables both"
    );
    let rt = BorrilRuntime::builder()
        .provider(Arc::new(ScriptedProvider::new("mock", vec![])))
        .plugin(Dice { hooks: None })
        .plugin(Named("other", "roll"))
        .agent(
            AgentDef::new("both")
                .model("mock/demo-1")
                .plugin("dice")
                .plugin("other"),
        )
        .build()
        .await;
    let err = rt
        .err()
        .expect("a template enabling both fails")
        .to_string();
    assert!(err.contains("both provide tool 'roll'"), "{err}");

    let rt = BorrilRuntime::builder()
        .provider(Arc::new(ScriptedProvider::new("mock", vec![])))
        .plugin(Dice { hooks: None })
        .build()
        .await
        .unwrap();
    rt.register_plugin(Named("other", "roll")).await.unwrap();
    let both = AgentDef::new("both")
        .model("mock/demo-1")
        .into_template_spec(&Default::default(), None)
        .unwrap();
    let err = rt
        .register_template_with_plugins(
            both.clone(),
            &["dice".into(), "other".into()],
            Default::default(),
        )
        .await
        .unwrap_err();
    assert!(
        err.to_string().contains("both provide tool 'roll'"),
        "{err}"
    );

    let mut own_skill = both.clone();
    own_skill.available_skills.push(SkillSummary {
        id: "fair-play".into(),
        summary: "Different.".into(),
        body_md: None,
    });
    let err = rt
        .register_template_with_plugins(own_skill, &["dice".into()], Default::default())
        .await
        .unwrap_err();
    assert!(err.to_string().contains("fair-play"), "{err}");

    rt.register_template_with_plugins(both.clone(), &["dice".into()], Default::default())
        .await
        .unwrap();
    let registered = rt
        .list_templates()
        .await
        .into_iter()
        .find(|t| t.id == "both")
        .unwrap();
    assert_eq!(
        registered
            .prompt
            .app_instructions
            .iter()
            .filter(|block| block.source == "dice")
            .count(),
        1
    );
    rt.shutdown().await;
}

struct EditHook(&'static str);

#[async_trait]
impl HookHandler for EditHook {
    async fn before_tool(&self, mut input: BeforeToolInput) -> BeforeToolDecision {
        input.args["trail"] = json!(format!(
            "{}{}",
            input.args["trail"].as_str().unwrap_or(""),
            self.0
        ));
        BeforeToolDecision::EditArgs { args: input.args }
    }
}

struct DenyHook;

#[async_trait]
impl HookHandler for DenyHook {
    async fn before_tool(&self, _input: BeforeToolInput) -> BeforeToolDecision {
        BeforeToolDecision::Deny {
            reason: "no".into(),
        }
    }
}

struct OutputCap(Option<u32>);

#[async_trait]
impl HookHandler for OutputCap {
    async fn before_provider_request(
        &self,
        _input: BeforeProviderRequestInput,
    ) -> Option<ProviderRequestOverrides> {
        Some(ProviderRequestOverrides {
            max_output_tokens: self.0,
            ..Default::default()
        })
    }
}

#[tokio::test]
async fn composed_hooks_keep_the_last_output_token_limit() {
    let input = BeforeProviderRequestInput {
        instance_id: "t:k".into(),
        turn_id: "turn".into(),
        step_index: 0,
        provider: "scripted".into(),
        model: "test".into(),
    };
    let hooks = ComposedHooks::new(vec![
        Arc::new(OutputCap(Some(500))),
        Arc::new(OutputCap(Some(200))),
        Arc::new(OutputCap(None)),
    ]);
    let overrides = hooks.before_provider_request(input).await.unwrap();
    assert_eq!(overrides.max_output_tokens, Some(200));
}

#[tokio::test]
async fn composed_hooks_chain_edits_and_stop_at_a_denial() {
    let input = BeforeToolInput {
        instance_id: "t:k".into(),
        turn_id: "turn".into(),
        call_id: "c".into(),
        tool_name: "x".into(),
        args: json!({}),
        approved: false,
    };
    let edits = ComposedHooks::new(vec![Arc::new(EditHook("a")), Arc::new(EditHook("b"))]);
    assert_eq!(
        edits.before_tool(input.clone()).await,
        BeforeToolDecision::EditArgs {
            args: json!({"trail": "ab"})
        }
    );
    let counter = Arc::new(CountingHooks::default());
    let denied = ComposedHooks::new(vec![
        Arc::new(EditHook("a")),
        Arc::new(DenyHook),
        counter.clone(),
    ]);
    assert!(matches!(
        denied.before_tool(input).await,
        BeforeToolDecision::Deny { .. }
    ));
    assert_eq!(counter.before_tool.load(Ordering::SeqCst), 0);
}

struct Raw;

#[async_trait]
impl ToolHandler for Raw {
    async fn execute(
        &self,
        _ctx: &borril_runtime::ActorContext,
        args: Value,
        _approved: bool,
    ) -> borril_kernel::ToolExecutionOutcome {
        borril_kernel::ToolExecutionOutcome::Ok {
            details: None,
            raw_byte_len: 2,
            content: json!({"echo": args}),
            profile_patch: None,
            trust: TrustLevel::Trusted,
            attachments: Vec::new(),
        }
    }
}

struct RawPlugin;

impl Plugin for RawPlugin {
    fn name(&self) -> &str {
        "raw"
    }

    fn register(&self, plugin: &mut PluginRegistrar) {
        plugin.raw_tool(
            borril_kernel::ToolSpec {
                name: "echo".into(),
                description: "Echo the arguments.".into(),
                params_schema: json!({
                    "type": "object",
                    "properties": {"text": {"type": "string"}},
                    "required": ["text"]
                }),
                concurrency: borril_kernel::ConcurrencyClass::ReadOnlyParallel,
                trust: borril_kernel::TrustLevel::Trusted,
                deferred: false,
            },
            Arc::new(Raw),
        );
    }
}

#[tokio::test]
async fn raw_plugin_tools_run_with_their_declared_schema() {
    let provider = Arc::new(ScriptedProvider::new(
        "mock",
        vec![
            tool_call_turn(&[
                ("call_ok", "echo", json!({"text": "hi"})),
                ("call_bad", "echo", json!({"words": "hi"})),
            ]),
            text_turn("done"),
        ],
    ));
    let rt = BorrilRuntime::builder()
        .provider(provider.clone())
        .plugin(RawPlugin)
        .agent(AgentDef::new("a").model("mock/demo-1").plugin("raw"))
        .build()
        .await
        .unwrap();
    rt.session("a", "u").run("go").await.unwrap();
    let requests = provider.seen_requests();
    assert_eq!(
        tool_result(&requests, "call_ok"),
        (json!({"echo": {"text": "hi"}}), false)
    );
    assert!(tool_result(&requests, "call_bad").1);
    rt.shutdown().await;
}
