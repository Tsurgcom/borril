use borril_kernel::{
    ConcurrencyClass, ProjectedBlock, ProjectedRequest, StopReason, ToolExecutionOutcome, ToolSpec,
};
use borril_providers::{
    ProviderCapabilities, ProviderError, ProviderEvent, ProviderEventStream, ProviderSession,
    ScriptedProvider, SessionConfig,
};
use borril_runtime::prelude::*;
use borril_runtime::{ActorContext, ToolHandler};
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;
use tokio::sync::{Notify, mpsc};
use tokio_util::sync::CancellationToken;

#[derive(serde::Deserialize, JsonSchema)]
struct NoArgs {}

async fn probe_v1(_: NoArgs, _: ToolCx) -> Result<String, ToolError> {
    Ok("v1".into())
}

async fn probe_v2(_: NoArgs, _: ToolCx) -> Result<String, ToolError> {
    Ok("v2".into())
}

async fn act_v1(_: NoArgs, _: ToolCx) -> Result<String, ToolError> {
    Ok("act-v1".into())
}

async fn act_v2(_: NoArgs, _: ToolCx) -> Result<String, ToolError> {
    Ok("act-v2".into())
}

struct Versioned(&'static str);

impl Plugin for Versioned {
    fn name(&self) -> &str {
        self.0
    }

    fn register(&self, plugin: &mut PluginRegistrar) {
        if self.0.ends_with("v1") {
            plugin
                .tool(tool_fn("probe", probe_v1))
                .tool(tool_fn("act", act_v1).permission(Permission::Ask));
        } else {
            plugin
                .tool(tool_fn("probe", probe_v2))
                .tool(tool_fn("act", act_v2));
        }
    }
}

struct Named(String);

impl Plugin for Named {
    fn name(&self) -> &str {
        &self.0
    }

    fn register(&self, plugin: &mut PluginRegistrar) {
        plugin.tool(tool_fn("extra", probe_v1));
    }
}

struct Pause {
    entered: mpsc::UnboundedSender<()>,
    release: Arc<Notify>,
}

#[async_trait]
impl ToolHandler for Pause {
    async fn execute(&self, _: &ActorContext, _: Value, _: bool) -> ToolExecutionOutcome {
        let _ = self.entered.send(());
        self.release.notified().await;
        ToolExecutionOutcome::Ok {
            details: None,
            content: json!("resumed"),
            raw_byte_len: 7,
            profile_patch: None,
            trust: TrustLevel::Trusted,
            attachments: Vec::new(),
        }
    }
}

fn pause_spec() -> ToolSpec {
    ToolSpec {
        name: "pause".into(),
        description: "Waits for the test.".into(),
        params_schema: json!({"type": "object"}),
        concurrency: ConcurrencyClass::ReadOnlyParallel,
        trust: TrustLevel::Trusted,
        deferred: false,
    }
}

fn call(call_id: &str, name: &str) -> Vec<ProviderEvent> {
    vec![
        ProviderEvent::ToolCallReady {
            index: 0,
            call_id: call_id.into(),
            name: name.into(),
            args: json!({}),
        },
        ProviderEvent::Completed {
            stop_reason: StopReason::ToolUse,
            usage: TokenUsage::default(),
        },
    ]
}

fn text(text: &str) -> Vec<ProviderEvent> {
    vec![
        ProviderEvent::TextDelta(text.into()),
        ProviderEvent::Completed {
            stop_reason: StopReason::EndTurn,
            usage: TokenUsage::default(),
        },
    ]
}

fn tool_result(requests: &[ProjectedRequest], id: &str) -> Value {
    requests
        .iter()
        .flat_map(|r| r.layer3_messages.iter())
        .flat_map(|m| m.blocks.iter())
        .find_map(|b| match b {
            ProjectedBlock::ToolResult {
                call_id, content, ..
            } if call_id == id => Some(borril_kernel::unmark_untrusted(content)),
            _ => None,
        })
        .unwrap_or_else(|| panic!("no tool result for {id}"))
}

fn versioned_template(version: &str) -> borril_kernel::TemplateSpec {
    AgentDef::new("pinned")
        .model("mock/m1")
        .instructions(format!("PERSONA-{version}"))
        .tool_spec(pause_spec())
        .into_template_spec(&HashMap::new(), None)
        .unwrap()
}

async fn upsert(rt: &BorrilRuntime, version: &str) {
    rt.register_template_with_plugins(
        versioned_template(version),
        &[format!("tools_{version}")],
        Default::default(),
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn a_template_upsert_mid_turn_never_changes_the_running_actor() {
    let provider = Arc::new(ScriptedProvider::new(
        "mock",
        vec![
            call("c_pause", "pause"),
            call("c_probe", "probe"),
            call("c_act", "act"),
            text("done"),
        ],
    ));
    let (entered_tx, mut entered_rx) = mpsc::unbounded_channel();
    let release = Arc::new(Notify::new());
    let rt = BorrilRuntime::builder()
        .provider(provider.clone())
        .raw_tool(
            "pause",
            Arc::new(Pause {
                entered: entered_tx,
                release: release.clone(),
            }),
        )
        .plugin(Versioned("tools_v1"))
        .build()
        .await
        .unwrap();
    rt.register_plugin(Versioned("tools_v2")).await.unwrap();
    upsert(&rt, "v1").await;

    let session = rt.session("pinned", "alice");
    let stream = session.send("go").await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), entered_rx.recv())
        .await
        .unwrap()
        .unwrap();
    upsert(&rt, "v2").await;
    release.notify_one();

    let result = tokio::time::timeout(Duration::from_secs(5), stream.collect_result())
        .await
        .unwrap()
        .unwrap();
    let TurnOutcome::Suspended { interaction, .. } = result.outcome else {
        panic!(
            "the v1 snapshot requires approval for 'act', got {:?}",
            result.outcome
        );
    };

    let requests = provider.seen_requests();
    assert_eq!(requests.len(), 3);
    for request in &requests {
        assert_eq!(request.layer1_persona, "PERSONA-v1");
    }
    assert_eq!(tool_result(&requests, "c_probe"), json!("v1"));

    let rejected = session
        .reject(interaction.interaction_id, "not now")
        .await
        .unwrap()
        .collect_result()
        .await
        .unwrap();
    assert_eq!(rejected.text, "done");

    let fresh = rt.session("pinned", "bob");
    provider.push_script(call("c_fresh", "probe"));
    provider.push_script(text("fresh"));
    fresh.run("go").await.unwrap();
    let requests = provider.seen_requests();
    assert_eq!(requests[4].layer1_persona, "PERSONA-v2");
    assert_eq!(tool_result(&requests, "c_fresh"), json!("v2"));

    rt.shutdown().await;
}

fn guarded_flip(unapproved_runs: Arc<AtomicUsize>) -> FnTool<NoArgs> {
    tool_fn("flip", move |_: NoArgs, _: ToolCx| {
        let runs = unapproved_runs.clone();
        async move {
            runs.fetch_add(1, Ordering::SeqCst);
            Ok::<_, ToolError>("guarded-version".to_string())
        }
    })
    .permission(Permission::Ask)
}

async fn flip_open(_: NoArgs, _: ToolCx) -> Result<String, ToolError> {
    Ok("open-version".into())
}

struct Checks {
    next_call: AtomicUsize,
    probes: AtomicUsize,
    mixed: AtomicUsize,
}

struct VersionEcho {
    inner: ScriptedProvider,
    checks: Arc<Checks>,
}

struct VersionEchoSession {
    checks: Arc<Checks>,
}

#[async_trait]
impl ModelProvider for VersionEcho {
    fn id(&self) -> &str {
        "mock"
    }

    fn capabilities(&self, model: &str) -> ProviderCapabilities {
        self.inner.capabilities(model)
    }

    async fn open_session(
        &self,
        _: SessionConfig,
    ) -> Result<Box<dyn ProviderSession>, ProviderError> {
        Ok(Box::new(VersionEchoSession {
            checks: self.checks.clone(),
        }))
    }
}

#[async_trait]
impl ProviderSession for VersionEchoSession {
    async fn stream(
        &mut self,
        request: ProjectedRequest,
        _: CancellationToken,
    ) -> Result<ProviderEventStream, ProviderError> {
        let results: Vec<(String, Value)> = request
            .layer3_messages
            .last()
            .map(|m| {
                m.blocks
                    .iter()
                    .filter_map(|b| match b {
                        ProjectedBlock::ToolResult {
                            call_id, content, ..
                        } => Some((call_id.clone(), content.clone())),
                        _ => None,
                    })
                    .collect()
            })
            .unwrap_or_default();
        let n = self.checks.next_call.fetch_add(1, Ordering::SeqCst);
        let events = match results.first() {
            None => call(&format!("probe_{n}"), "probe"),
            Some((id, content)) if id.starts_with("probe_") => {
                self.checks.probes.fetch_add(1, Ordering::SeqCst);
                let version = request.layer1_persona.trim_start_matches("PERSONA-");
                if content != &json!(version) {
                    self.checks.mixed.fetch_add(1, Ordering::SeqCst);
                }
                call(&format!("flip_{n}"), "flip")
            }
            Some(_) => text("ok"),
        };
        Ok(Box::pin(futures::stream::iter(events)))
    }

    async fn reset_continuation(&mut self, _: &str) {}
}

fn stress_template(version: &str, flip: &ToolSpec) -> borril_kernel::TemplateSpec {
    AgentDef::new("stress")
        .model("mock/m1")
        .instructions(format!("PERSONA-{version}"))
        .tool_spec(flip.clone())
        .into_template_spec(&HashMap::new(), None)
        .unwrap()
}

async fn run_to_end(session: &Session) -> TurnOutcome {
    let result = session
        .send("go")
        .await
        .unwrap()
        .collect_result()
        .await
        .unwrap();
    match result.outcome {
        TurnOutcome::Suspended { interaction, .. } => {
            session
                .reject(interaction.interaction_id, "no")
                .await
                .unwrap()
                .collect_result()
                .await
                .unwrap()
                .outcome
        }
        other => other,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_registration_never_mixes_snapshots() {
    let checks = Arc::new(Checks {
        next_call: AtomicUsize::new(0),
        probes: AtomicUsize::new(0),
        mixed: AtomicUsize::new(0),
    });
    let unapproved_runs = Arc::new(AtomicUsize::new(0));
    let rt = BorrilRuntime::builder()
        .provider(Arc::new(VersionEcho {
            inner: ScriptedProvider::new("mock", vec![]),
            checks: checks.clone(),
        }))
        .plugin(Versioned("tools_v1"))
        .build()
        .await
        .unwrap();
    rt.register_plugin(Versioned("tools_v2")).await.unwrap();
    let flip = rt
        .register_typed_tool(guarded_flip(unapproved_runs.clone()))
        .await;
    rt.register_template_with_plugins(
        stress_template("v1", &flip),
        &["tools_v1".into()],
        Default::default(),
    )
    .await
    .unwrap();

    let done = Arc::new(AtomicBool::new(false));
    let mut churn = Vec::new();
    {
        let (rt, done, flip) = (rt.clone(), done.clone(), flip.clone());
        churn.push(tokio::spawn(async move {
            let mut n = 0usize;
            while !done.load(Ordering::SeqCst) {
                let version = if n.is_multiple_of(2) { "v2" } else { "v1" };
                rt.register_template_with_plugins(
                    stress_template(version, &flip),
                    &[format!("tools_{version}")],
                    Default::default(),
                )
                .await
                .unwrap();
                n += 1;
                tokio::task::yield_now().await;
            }
        }));
    }
    {
        let (rt, done) = (rt.clone(), done.clone());
        churn.push(tokio::spawn(async move {
            let mut n = 0usize;
            while !done.load(Ordering::SeqCst) {
                rt.register_plugin(Named(format!("extra_{n}")))
                    .await
                    .unwrap();
                assert!(rt.register_plugin(Versioned("tools_v1")).await.is_err());
                n += 1;
                tokio::task::yield_now().await;
            }
        }));
    }
    {
        let (rt, done, runs) = (rt.clone(), done.clone(), unapproved_runs.clone());
        churn.push(tokio::spawn(async move {
            let mut n = 0usize;
            while !done.load(Ordering::SeqCst) {
                if n.is_multiple_of(2) {
                    rt.register_typed_tool(tool_fn("flip", flip_open)).await;
                } else {
                    rt.register_typed_tool(guarded_flip(runs.clone())).await;
                }
                n += 1;
                tokio::task::yield_now().await;
            }
        }));
    }

    let mut workers = Vec::new();
    for worker in 0..8 {
        let rt = rt.clone();
        workers.push(tokio::spawn(async move {
            let resident = rt.session("stress", format!("resident-{worker}"));
            for turn in 0..12 {
                let fresh = rt.session("stress", format!("fresh-{worker}-{turn}"));
                for session in [&fresh, &resident] {
                    let outcome =
                        tokio::time::timeout(Duration::from_secs(20), run_to_end(session))
                            .await
                            .expect("every turn ends");
                    assert!(
                        matches!(outcome, TurnOutcome::Completed { .. }),
                        "unexpected outcome {outcome:?}"
                    );
                }
            }
        }));
    }
    for worker in workers {
        worker.await.unwrap();
    }
    done.store(true, Ordering::SeqCst);
    for task in churn {
        task.await.unwrap();
    }

    assert_eq!(checks.probes.load(Ordering::SeqCst), 8 * 12 * 2);
    assert_eq!(checks.mixed.load(Ordering::SeqCst), 0);
    assert_eq!(unapproved_runs.load(Ordering::SeqCst), 0);
    rt.shutdown().await;
}

fn boss_template(subagents: &[&str], persona: &str) -> borril_kernel::TemplateSpec {
    AgentDef::new("boss")
        .model("mock/m1")
        .instructions(persona)
        .tool_spec(pause_spec())
        .subagents(subagents.iter().copied())
        .into_template_spec(&HashMap::new(), None)
        .unwrap()
}

#[tokio::test]
async fn a_subagent_spawned_mid_turn_uses_the_parent_snapshot() {
    let provider = Arc::new(ScriptedProvider::new(
        "mock",
        vec![
            call("c_pause", "pause"),
            vec![
                ProviderEvent::ToolCallReady {
                    index: 0,
                    call_id: "c_spawn".into(),
                    name: "spawn_subagent".into(),
                    args: json!({"template_id": "helper", "brief": "help"}),
                },
                ProviderEvent::Completed {
                    stop_reason: StopReason::ToolUse,
                    usage: TokenUsage::default(),
                },
            ],
            text("helped"),
            text("boss done"),
        ],
    ));
    let (entered_tx, mut entered_rx) = mpsc::unbounded_channel();
    let release = Arc::new(Notify::new());
    let rt = BorrilRuntime::builder()
        .provider(provider.clone())
        .raw_tool(
            "pause",
            Arc::new(Pause {
                entered: entered_tx,
                release: release.clone(),
            }),
        )
        .agent(
            AgentDef::new("helper")
                .model("mock/m1")
                .instructions("HELPER"),
        )
        .template(boss_template(&["helper"], "BOSS-v1"))
        .build()
        .await
        .unwrap();
    rt.set_template_permission_mode("boss", PermissionMode::AllowAll)
        .unwrap();

    let stream = rt.session("boss", "alice").send("go").await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), entered_rx.recv())
        .await
        .unwrap()
        .unwrap();
    rt.register_template(boss_template(&[], "BOSS-v2"))
        .await
        .unwrap();
    release.notify_one();

    let result = tokio::time::timeout(Duration::from_secs(5), stream.collect_result())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(result.text, "boss done");
    let requests = provider.seen_requests();
    let spawned = tool_result(&requests, "c_spawn");
    assert_eq!(spawned["template_id"], json!("helper"), "{spawned}");
    assert_eq!(requests[2].layer1_persona, "HELPER");
    assert_eq!(requests[3].layer1_persona, "BOSS-v1");
    rt.shutdown().await;
}

#[tokio::test]
async fn a_suspended_turn_resumes_under_the_template_current_when_it_reloads() {
    let provider = Arc::new(ScriptedProvider::new(
        "mock",
        vec![call("c_act", "act"), text("resumed")],
    ));
    let rt = BorrilRuntime::builder()
        .provider(provider.clone())
        .raw_tool(
            "pause",
            Arc::new(Pause {
                entered: mpsc::unbounded_channel().0,
                release: Arc::new(Notify::new()),
            }),
        )
        .plugin(Versioned("tools_v1"))
        .build()
        .await
        .unwrap();
    upsert(&rt, "v1").await;

    let session = rt.session("pinned", "carol");
    let result = session.run("go").await.unwrap();
    let TurnOutcome::Suspended { interaction, .. } = result.outcome else {
        panic!("'act' requires approval under v1, got {:?}", result.outcome);
    };
    tokio::time::timeout(Duration::from_secs(5), async {
        while rt.is_resident(session.instance_id()).await {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("a suspended instance hibernates");

    rt.register_template(versioned_template("v3"))
        .await
        .unwrap();
    let resumed = tokio::time::timeout(
        Duration::from_secs(5),
        session
            .approve(interaction.interaction_id)
            .await
            .unwrap()
            .collect_result(),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(
        matches!(resumed.outcome, TurnOutcome::Completed { .. }),
        "{:?}",
        resumed.outcome
    );

    let requests = provider.seen_requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].layer1_persona, "PERSONA-v1");
    assert_eq!(requests[1].layer1_persona, "PERSONA-v3");
    let (_, is_error) = requests[1]
        .layer3_messages
        .iter()
        .flat_map(|m| m.blocks.iter())
        .find_map(|b| match b {
            ProjectedBlock::ToolResult {
                call_id,
                content,
                is_error,
                ..
            } if call_id == "c_act" => Some((content.clone(), *is_error)),
            _ => None,
        })
        .expect("the approved call gets a result");
    assert!(is_error, "the v3 template no longer has 'act'");
    rt.shutdown().await;
}
