#![cfg(feature = "postgres")]

use crate::pg_support::PgSchema;
use async_trait::async_trait;
use borril_kernel::{
    FrameEntryKind, HostEvent, InstanceId, ProjectedRequest, StopReason, TokenUsage, TurnOutcome,
};
use borril_providers::{
    ModelProvider, ProviderCapabilities, ProviderError, ProviderEvent, ProviderEventStream,
    ProviderRequestOverrides, ProviderSession, ScriptedProvider, SessionConfig,
};
use borril_runtime::prelude::*;
use borril_runtime::store::postgres::terminate_owner_claim;
use borril_runtime::{BorrilStore, PostgresStore};
use serde_json::json;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use tokio::sync::{Notify, Semaphore};
use tokio_util::sync::CancellationToken;

#[derive(serde::Deserialize, JsonSchema)]
struct WorkArgs {
    #[allow(dead_code)]
    step: u32,
}

struct Gated {
    inner: ScriptedProvider,
    entered: Arc<Notify>,
    release: Arc<Semaphore>,
}

struct GatedSession {
    inner: Box<dyn ProviderSession>,
    entered: Arc<Notify>,
    release: Arc<Semaphore>,
}

#[async_trait]
impl ModelProvider for Gated {
    fn id(&self) -> &str {
        self.inner.id()
    }

    fn capabilities(&self, model: &str) -> ProviderCapabilities {
        self.inner.capabilities(model)
    }

    async fn open_session(
        &self,
        cfg: SessionConfig,
    ) -> Result<Box<dyn ProviderSession>, ProviderError> {
        Ok(Box::new(GatedSession {
            inner: self.inner.open_session(cfg).await?,
            entered: self.entered.clone(),
            release: self.release.clone(),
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
        self.stream_with_overrides(request, ProviderRequestOverrides::default(), cancel)
            .await
    }

    async fn stream_with_overrides(
        &mut self,
        request: ProjectedRequest,
        overrides: ProviderRequestOverrides,
        cancel: CancellationToken,
    ) -> Result<ProviderEventStream, ProviderError> {
        self.entered.notify_one();
        self.release
            .acquire()
            .await
            .expect("the gate stays open")
            .forget();
        self.inner
            .stream_with_overrides(request, overrides, cancel)
            .await
    }

    async fn reset_continuation(&mut self, reason: &str) {
        self.inner.reset_continuation(reason).await;
    }
}

fn work_call() -> Vec<ProviderEvent> {
    vec![
        ProviderEvent::ToolCallReady {
            index: 0,
            call_id: "c1".into(),
            name: "work".into(),
            args: json!({ "step": 1 }),
        },
        ProviderEvent::Completed {
            stop_reason: StopReason::ToolUse,
            usage: TokenUsage::default(),
        },
    ]
}

async fn boot(
    store: PostgresStore,
    provider: Arc<dyn ModelProvider>,
    runs: Arc<AtomicUsize>,
) -> BorrilRuntime {
    let work = tool_fn("work", move |_: WorkArgs, _: ToolCx| {
        let runs = runs.clone();
        async move {
            runs.fetch_add(1, Ordering::SeqCst);
            Ok::<_, ToolError>("worked".to_string())
        }
    });
    BorrilRuntime::builder()
        .store(Arc::new(store))
        .provider(provider)
        .exclusive_store(true)
        // Drive takeover explicitly with `reap_and_wake` so `first`'s background
        // recovery sweep cannot reap `second`'s active turn after losing its claim.
        .maintenance(false)
        .agent(
            AgentDef::new("assistant")
                .model("scripted/model")
                .with_tool(work),
        )
        .build()
        .await
        .unwrap()
}

async fn outcomes(store: &PostgresStore, id: &InstanceId) -> Vec<TurnOutcome> {
    store
        .events_since(id, 0, 100)
        .await
        .unwrap()
        .into_iter()
        .filter_map(|rec| match rec.event {
            HostEvent::TurnFinished { outcome, .. } => Some(outcome),
            _ => None,
        })
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_lost_claim_lets_the_next_owner_take_over_without_running_a_tool_twice() {
    let Some(url) = crate::pg_support::url() else {
        return;
    };
    let schema = PgSchema::new(&url);
    let runs = Arc::new(AtomicUsize::new(0));

    let store_a = schema.open().await;
    let claim_a = store_a.lock_exclusive().await.unwrap();
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Semaphore::new(0));
    let first = boot(
        store_a,
        Arc::new(Gated {
            inner: ScriptedProvider::new(
                "scripted",
                vec![
                    work_call(),
                    ScriptedProvider::text("Done by the first owner."),
                ],
            ),
            entered: entered.clone(),
            release: release.clone(),
        }),
        runs.clone(),
    )
    .await;
    let session = first.session("assistant", "ada");
    let id = session.instance_id().clone();
    let _turn = session.send("do the work").await.unwrap();
    tokio::time::timeout(Duration::from_secs(10), entered.notified())
        .await
        .expect("the first owner calls the model");

    assert_eq!(
        terminate_owner_claim(&url, &schema.schema).await.unwrap(),
        1
    );
    tokio::time::timeout(Duration::from_secs(10), claim_a.lost())
        .await
        .expect("the first owner sees its claim go");

    let store_b = schema.open().await;
    let claim_b = store_b.lock_exclusive().await.unwrap();
    let second = boot(
        store_b,
        Arc::new(ScriptedProvider::new(
            "scripted",
            vec![
                work_call(),
                ScriptedProvider::text("Done by the next owner."),
            ],
        )),
        runs.clone(),
    )
    .await;
    second.reap_and_wake().await.unwrap();

    let observer = schema.open().await;
    let mut finished = Vec::new();
    for _ in 0..100 {
        finished = outcomes(&observer, &id).await;
        if !finished.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        matches!(&finished[..], [TurnOutcome::Completed { output, .. }]
            if output.as_str() == Some("Done by the next owner.")),
        "{finished:?}"
    );
    assert_eq!(runs.load(Ordering::SeqCst), 1);

    release.add_permits(2);
    let mut resident = true;
    for _ in 0..200 {
        resident = first.is_resident(&id).await;
        if !resident {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(!resident, "the first owner stops once its commit is fenced");
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
        runs.load(Ordering::SeqCst),
        1,
        "the first owner never runs the tool it could not record"
    );
    assert_eq!(outcomes(&observer, &id).await.len(), 1);
    let history = observer.list_frame_entries(&id, 0, 100).await.unwrap();
    let calls = history
        .iter()
        .filter(|e| matches!(e.kind, FrameEntryKind::AssistantToolCalls { .. }))
        .count();
    assert_eq!(calls, 1, "{history:?}");
    drop(claim_b);
}
