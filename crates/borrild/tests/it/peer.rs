use borril_kernel::{StopReason, TokenUsage};
use borril_providers::{ProviderEvent, ScriptedProvider};
use borril_runtime::SqliteStore;
use borril_runtime::prelude::*;
use borrild::DaemonConfig;
use borrild::wire::{RpcError, WireFrame, read_frame, write_frame};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::net::UnixStream;
use tokio::net::unix::OwnedWriteHalf;
use tokio::sync::{Notify, mpsc, oneshot};
use tokio_util::sync::{CancellationToken, DropGuard};
use uuid::Uuid;

pub const WAIT: Duration = Duration::from_secs(20);

pub fn says(text: &str) -> Vec<ProviderEvent> {
    vec![
        ProviderEvent::TextDelta(text.into()),
        ProviderEvent::Completed {
            stop_reason: StopReason::EndTurn,
            usage: TokenUsage::default(),
        },
    ]
}

pub fn calls(tool: &str, args: &[Value]) -> Vec<ProviderEvent> {
    let mut events: Vec<ProviderEvent> = args
        .iter()
        .enumerate()
        .map(|(index, args)| ProviderEvent::ToolCallReady {
            index,
            call_id: format!("{tool}-{index}"),
            name: tool.into(),
            args: args.clone(),
        })
        .collect();
    events.push(ProviderEvent::Completed {
        stop_reason: StopReason::ToolUse,
        usage: TokenUsage::default(),
    });
    events
}

pub struct Daemon {
    pub sock: PathBuf,
    _shutdown: DropGuard,
}

impl Daemon {
    pub async fn start(script: Vec<Vec<ProviderEvent>>) -> Self {
        Self::start_with(script, DaemonConfig::default()).await
    }

    pub async fn start_with(script: Vec<Vec<ProviderEvent>>, config: DaemonConfig) -> Self {
        let rt = BorrilRuntime::builder()
            .store(Arc::new(SqliteStore::open_in_memory().unwrap()))
            .provider(Arc::new(ScriptedProvider::new("scripted", script)))
            .build()
            .await
            .unwrap();
        let sock =
            std::env::temp_dir().join(format!("borrild_peer_{}.sock", Uuid::new_v4().simple()));
        let shutdown = CancellationToken::new();
        tokio::spawn({
            let sock = sock.clone();
            let shutdown = shutdown.clone();
            async move {
                borrild::run_daemon_with_config(rt, &sock, config, shutdown)
                    .await
                    .unwrap()
            }
        });
        for _ in 0..200 {
            if sock.exists() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        Self {
            sock,
            _shutdown: shutdown.drop_guard(),
        }
    }

    pub async fn peer(&self, role: &str) -> Peer {
        Peer::connect(self, role).await
    }

    pub async fn host_with_tool(&self, tool: &str, permission: &str) -> Peer {
        let host = self.peer("host").await;
        host.call(
            "registry.register_tool",
            json!({
                "name": tool, "description": "Moves money.", "concurrency": "exclusive",
                "trust": "trusted", "permission": permission,
            }),
        )
        .await;
        host.call(
            "template.upsert",
            json!({"id": "shop", "model": "scripted/m", "tools": [tool]}),
        )
        .await;
        host
    }
}

type Replies = Arc<Mutex<HashMap<u64, oneshot::Sender<Result<Value, RpcError>>>>>;
type Notes = Arc<Mutex<Vec<(String, Value)>>>;

pub struct Peer {
    writer: Arc<tokio::sync::Mutex<OwnedWriteHalf>>,
    replies: Replies,
    notes: Notes,
    noted: Arc<Notify>,
    callbacks: tokio::sync::Mutex<mpsc::UnboundedReceiver<(Value, String, Value)>>,
    next_id: std::sync::atomic::AtomicU64,
}

impl Peer {
    async fn connect(daemon: &Daemon, role: &str) -> Self {
        let (mut reader, writer) = UnixStream::connect(&daemon.sock)
            .await
            .unwrap()
            .into_split();
        let replies: Replies = Default::default();
        let notes: Notes = Default::default();
        let noted = Arc::new(Notify::new());
        let (callback_tx, callbacks) = mpsc::unbounded_channel();
        tokio::spawn({
            let (replies, notes, noted) = (replies.clone(), notes.clone(), noted.clone());
            async move {
                while let Ok(frame) = read_frame(&mut reader).await {
                    match frame {
                        WireFrame::Response { id, result } => {
                            let waiting = id
                                .as_u64()
                                .and_then(|id| replies.lock().unwrap().remove(&id));
                            if let Some(waiting) = waiting {
                                let _ = waiting.send(result);
                            }
                        }
                        WireFrame::Notification { method, params } => {
                            notes.lock().unwrap().push((method, params));
                            noted.notify_waiters();
                        }
                        WireFrame::Request { id, method, params } => {
                            let _ = callback_tx.send((id, method, params));
                        }
                    }
                }
            }
        });
        let peer = Self {
            writer: Arc::new(tokio::sync::Mutex::new(writer)),
            replies,
            notes,
            noted,
            callbacks: tokio::sync::Mutex::new(callbacks),
            next_id: std::sync::atomic::AtomicU64::new(1),
        };
        peer.call(
            "host.hello",
            json!({
                "protocol_version": borrild::wire::PROTOCOL_VERSION,
                "host_id": format!("t-{}", Uuid::new_v4().simple()),
                "role": role,
            }),
        )
        .await;
        peer
    }

    pub async fn try_call(&self, method: &str, params: Value) -> Result<Value, RpcError> {
        let id = self
            .next_id
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        self.replies.lock().unwrap().insert(id, tx);
        self.write(WireFrame::Request {
            id: json!(id),
            method: method.into(),
            params,
        })
        .await;
        tokio::time::timeout(WAIT, rx)
            .await
            .unwrap_or_else(|_| panic!("no reply to {method}"))
            .unwrap()
    }

    pub async fn call(&self, method: &str, params: Value) -> Value {
        self.try_call(method, params)
            .await
            .unwrap_or_else(|e| panic!("{method}: {e:?}"))
    }

    async fn write(&self, frame: WireFrame) {
        write_frame(&mut *self.writer.lock().await, frame)
            .await
            .unwrap();
    }

    pub async fn dispatch(&self, instance: &str, text: &str, extra: Value) -> Value {
        let mut params = json!({"instance_id": instance, "payload": {"message": text}});
        for (key, value) in extra.as_object().unwrap() {
            params[key] = value.clone();
        }
        self.call("instance.dispatch", params).await
    }

    pub async fn callback(&self, method: &str) -> (Value, Value) {
        let mut callbacks = self.callbacks.lock().await;
        tokio::time::timeout(WAIT, async {
            loop {
                let (id, called, params) = callbacks.recv().await.unwrap();
                if called == method {
                    return (id, params);
                }
            }
        })
        .await
        .unwrap_or_else(|_| panic!("the daemon never called {method}"))
    }

    pub async fn answer(&self, id: Value, result: Value) {
        self.write(WireFrame::ok_response(id, result)).await;
    }

    pub fn notes(&self) -> Vec<(String, Value)> {
        self.notes.lock().unwrap().clone()
    }

    pub fn noted(&self, method: &str) -> Vec<Value> {
        self.notes()
            .into_iter()
            .filter(|(m, _)| m == method)
            .map(|(_, params)| params)
            .collect()
    }

    pub async fn until(&self, what: &str, found: impl Fn(&str, &Value) -> bool) -> Value {
        let search = async {
            loop {
                let arrived = self.noted.notified();
                tokio::pin!(arrived);
                arrived.as_mut().enable();
                if let Some((_, params)) = self.notes().into_iter().find(|(m, p)| found(m, p)) {
                    return params;
                }
                arrived.await;
            }
        };
        tokio::time::timeout(WAIT, search)
            .await
            .unwrap_or_else(|_| panic!("never got {what}; got {:?}", self.notes()))
    }

    pub async fn until_turn(&self, method: &str, turn_id: &Value) -> Value {
        self.until(method, |m, p| m == method && p["turn_id"] == *turn_id)
            .await
    }

    pub async fn stored(&self, instance: &str) -> Vec<Value> {
        self.call(
            "instance.events_since",
            json!({"instance_id": instance, "limit": 500}),
        )
        .await["events"]
            .as_array()
            .unwrap()
            .clone()
    }
}
