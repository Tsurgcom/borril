use borril_kernel::{
    FrameEntry, InstanceId, ProjectedBlock, ProjectedRequest, SkillSummary, StopReason,
};
use borril_providers::{
    ProviderCapabilities, ProviderError, ProviderEvent, ProviderEventStream, ProviderSession,
    ScriptedProvider, SessionConfig,
};
use borril_runtime::prelude::*;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

struct Notes(&'static str, Arc<AtomicUsize>);

impl Drop for Notes {
    fn drop(&mut self) {
        self.1.fetch_add(1, Ordering::SeqCst);
    }
}

impl Plugin for Notes {
    fn name(&self) -> &str {
        "notes"
    }

    fn register(&self, plugin: &mut PluginRegistrar) {
        let v = self.0;
        plugin
            .pinned_skill(SkillSummary {
                id: "style".into(),
                summary: "House style.".into(),
                body_md: Some(format!("STYLE-{v}")),
            })
            .skill(SkillSummary {
                id: "guide".into(),
                summary: "How to write a guide.".into(),
                body_md: Some(format!("GUIDE-{v}")),
            })
            .skill_resources("guide", [("references/r.md", format!("RES-{v}"))])
            .instructions(format!("NOTES-{v}"));
    }
}

#[derive(Default)]
struct Gate {
    armed: AtomicBool,
    entered: Notify,
    release: Notify,
}

struct Gated {
    inner: Arc<ScriptedProvider>,
    gate: Arc<Gate>,
}

struct GatedSession {
    inner: Box<dyn ProviderSession>,
    gate: Arc<Gate>,
}

#[async_trait]
impl ModelProvider for Gated {
    fn id(&self) -> &str {
        "mock"
    }

    fn capabilities(&self, model: &str) -> ProviderCapabilities {
        self.inner.capabilities(model)
    }

    async fn open_session(
        &self,
        config: SessionConfig,
    ) -> Result<Box<dyn ProviderSession>, ProviderError> {
        Ok(Box::new(GatedSession {
            inner: self.inner.open_session(config).await?,
            gate: self.gate.clone(),
        }))
    }
}

#[async_trait]
impl ProviderSession for GatedSession {
    async fn stream(
        &mut self,
        request: ProjectedRequest,
        cancel: CancellationToken,
    ) -> Result<ProviderEventStream, ProviderError> {
        if self.gate.armed.swap(false, Ordering::SeqCst) {
            self.gate.entered.notify_one();
            self.gate.release.notified().await;
        }
        self.inner.stream(request, cancel).await
    }

    async fn reset_continuation(&mut self, reason: &str) {
        self.inner.reset_continuation(reason).await;
    }
}

fn call(call_id: &str, name: &str, args: Value) -> Vec<ProviderEvent> {
    vec![
        ProviderEvent::ToolCallReady {
            index: 0,
            call_id: call_id.into(),
            name: name.into(),
            args,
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

fn tool_result(request: &ProjectedRequest, id: &str) -> Value {
    request
        .layer3_messages
        .iter()
        .flat_map(|m| m.blocks.iter())
        .find_map(|b| match b {
            ProjectedBlock::ToolResult {
                call_id, content, ..
            } if call_id == id => Some(borril_kernel::unmark_untrusted(content)),
            _ => None,
        })
        .unwrap_or_else(|| panic!("no tool result for {id}"))
}

fn loaded(request: &ProjectedRequest, id: &str) -> String {
    let result = tool_result(request, id);
    let body = result["body_md"].as_str().unwrap();
    body.split("\n\n").next().unwrap().to_owned()
}

fn pinned(request: &ProjectedRequest) -> String {
    request.layer1_pinned_skills[0]
        .body_md
        .clone()
        .unwrap_or_default()
}

fn writer_template() -> borril_kernel::TemplateSpec {
    AgentDef::new("writer")
        .model("mock/m1")
        .instructions("Write.")
        .idle_evict(Duration::from_millis(300))
        .into_template_spec(&HashMap::new(), None)
        .unwrap()
}

async fn register_writer(rt: &BorrilRuntime) {
    rt.register_template_with_plugins(writer_template(), &["notes".into()], Default::default())
        .await
        .unwrap();
}

async fn history(rt: &BorrilRuntime, id: &InstanceId) -> Vec<String> {
    rt.list_frame_entries(id, 0, 10_000)
        .await
        .unwrap()
        .iter()
        .map(|entry: &FrameEntry| serde_json::to_string(entry).unwrap())
        .collect()
}

#[tokio::test]
async fn a_new_plugin_version_reaches_new_snapshots_and_never_rewrites_history() {
    let scripted = Arc::new(ScriptedProvider::new(
        "mock",
        vec![
            call("c1", "load_skill", json!({"skill_id": "guide"})),
            text("one"),
        ],
    ));
    let gate = Arc::new(Gate::default());
    let v1_drops = Arc::new(AtomicUsize::new(0));
    let rt = BorrilRuntime::builder()
        .provider(Arc::new(Gated {
            inner: scripted.clone(),
            gate: gate.clone(),
        }))
        .plugin(Notes("v1", v1_drops.clone()))
        .build()
        .await
        .unwrap();
    register_writer(&rt).await;
    assert!(
        rt.register_plugin(Notes("v2", Arc::default()))
            .await
            .is_err()
    );

    let alice = rt.session("writer", "alice");
    assert_eq!(alice.run("go").await.unwrap().text, "one");
    let requests = scripted.seen_requests();
    assert_eq!(loaded(&requests[1], "c1"), "GUIDE-v1");
    let first_history = history(&rt, alice.instance_id()).await;

    let info = rt
        .replace_plugin(Notes("v2", Arc::default()))
        .await
        .unwrap();
    assert_eq!(info.instructions, "NOTES-v2");
    assert_eq!(v1_drops.load(Ordering::SeqCst), 0);
    scripted.push_script(text("bob"));
    rt.session("writer", "bob").run("go").await.unwrap();
    let bob = scripted.seen_requests().pop().unwrap();
    assert_eq!(
        pinned(&bob),
        "STYLE-v1",
        "a template keeps the plugin version it was registered with"
    );

    scripted.push_script(call("c2", "load_skill", json!({"skill_id": "guide"})));
    scripted.push_script(call(
        "c3",
        "read_skill_resource",
        json!({"skill_id": "guide", "path": "references/r.md"}),
    ));
    scripted.push_script(text("two"));
    gate.armed.store(true, Ordering::SeqCst);
    let running = alice.send("again").await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), gate.entered.notified())
        .await
        .unwrap();
    register_writer(&rt).await;
    assert_eq!(
        v1_drops.load(Ordering::SeqCst),
        0,
        "a running instance keeps its version loaded"
    );
    gate.release.notify_one();
    let second = tokio::time::timeout(Duration::from_secs(5), running.collect_result())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(second.text, "two");
    let requests = scripted.seen_requests();
    let second_turn = &requests[requests.len() - 3..];
    for request in second_turn {
        assert_eq!(pinned(request), "STYLE-v1");
        assert!(borril_providers::http_common::render_layer1_system(request).contains("NOTES-v1"));
    }
    let last_running = second_turn[2].clone();
    assert_eq!(loaded(&last_running, "c2"), "GUIDE-v1");
    assert_eq!(tool_result(&last_running, "c3")["content"], "RES-v1");
    let second_history = history(&rt, alice.instance_id()).await;
    assert_eq!(second_history[..first_history.len()], first_history[..]);

    scripted.push_script(text("carol"));
    rt.session("writer", "carol").run("go").await.unwrap();
    let carol = scripted.seen_requests().pop().unwrap();
    assert_eq!(pinned(&carol), "STYLE-v2");
    assert!(borril_providers::http_common::render_layer1_system(&carol).contains("NOTES-v2"));

    tokio::time::timeout(Duration::from_secs(5), async {
        while rt.is_resident(alice.instance_id()).await {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("alice hibernates");

    scripted.push_script(call("c4", "load_skill", json!({"skill_id": "guide"})));
    scripted.push_script(text("three"));
    assert_eq!(alice.run("later").await.unwrap().text, "three");
    let requests = scripted.seen_requests();
    let reloaded = &requests[requests.len() - 2];
    assert_eq!(pinned(reloaded), "STYLE-v2");
    assert!(borril_providers::http_common::render_layer1_system(reloaded).contains("NOTES-v2"));
    assert!(
        reloaded
            .layer3_messages
            .starts_with(&last_running.layer3_messages),
        "the reloaded request extends the history the old version produced"
    );
    assert_eq!(loaded(reloaded, "c1"), "GUIDE-v1");
    assert_eq!(loaded(reloaded, "c2"), "GUIDE-v1");
    assert_eq!(loaded(&requests[requests.len() - 1], "c4"), "GUIDE-v2");
    let third_history = history(&rt, alice.instance_id()).await;
    assert_eq!(third_history[..second_history.len()], second_history[..]);

    tokio::time::timeout(Duration::from_secs(5), async {
        while v1_drops.load(Ordering::SeqCst) == 0 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the old version is dropped once no template or instance uses it");
    rt.shutdown().await;
}

#[tokio::test]
async fn reloading_makes_an_idle_instance_use_the_new_registration_with_its_next_message() {
    let scripted = Arc::new(ScriptedProvider::new(
        "mock",
        vec![text("one"), text("two")],
    ));
    let rt = BorrilRuntime::builder()
        .provider(scripted.clone())
        .plugin(Notes("v1", Arc::default()))
        .build()
        .await
        .unwrap();
    let register = async || {
        let mut template = writer_template();
        template.budget_policy.idle_evict_ms = 3_600_000;
        rt.register_template_with_plugins(template, &["notes".into()], Default::default())
            .await
            .unwrap();
    };
    register().await;
    let alice = rt.session("writer", "alice");
    alice.run("go").await.unwrap();
    rt.replace_plugin(Notes("v2", Arc::default()))
        .await
        .unwrap();
    register().await;
    assert!(rt.is_resident(alice.instance_id()).await);

    rt.reload_instances("another").await;
    tokio::time::sleep(Duration::from_millis(700)).await;
    assert!(rt.is_resident(alice.instance_id()).await);

    rt.reload_instances("writer").await;
    tokio::time::timeout(Duration::from_secs(5), async {
        while rt.is_resident(alice.instance_id()).await {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the idle instance hibernates");
    assert_eq!(alice.run("again").await.unwrap().text, "two");
    assert_eq!(pinned(&scripted.seen_requests()[1]), "STYLE-v2");
}
