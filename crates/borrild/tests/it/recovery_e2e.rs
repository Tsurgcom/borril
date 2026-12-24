use borril_kernel::{Envelope, InstanceId, SenderRef};
use borril_runtime::{BorrilStore, SqliteStore};
use borrild::wire::{RpcError, WireFrame, read_frame, write_frame};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;
use tokio::net::UnixStream;
use uuid::Uuid;

const PATIENCE: Duration = Duration::from_secs(60);

struct Home(PathBuf);

impl Home {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!("borrild_rec_{}", Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn db(&self) -> PathBuf {
        self.0.join("borril.db")
    }

    fn sock(&self) -> PathBuf {
        self.0.join("d.sock")
    }

    async fn start(&self) -> tokio::process::Child {
        let _ = std::fs::remove_file(self.sock());
        let child = tokio::process::Command::new(env!("CARGO_BIN_EXE_borrild"))
            .arg("--socket")
            .arg(self.sock())
            .arg("--db")
            .arg(self.db())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .expect("spawn borrild");
        tokio::time::timeout(PATIENCE, async {
            while UnixStream::connect(self.sock()).await.is_err() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("borrild listens");
        child
    }

    async fn health(&self, flags: &[&str]) -> (Option<i32>, String) {
        let output = tokio::process::Command::new(env!("CARGO_BIN_EXE_borrild"))
            .arg("health")
            .args(flags)
            .arg("--socket")
            .arg(self.sock())
            .output()
            .await
            .unwrap();
        let stderr = String::from_utf8(output.stderr).unwrap();
        (output.status.code(), stderr.trim().to_string())
    }
}

impl Drop for Home {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct Conn {
    stream: UnixStream,
    next_id: u64,
}

impl Conn {
    async fn open(sock: &Path, extra: Value) -> Self {
        let mut conn = Self {
            stream: UnixStream::connect(sock).await.unwrap(),
            next_id: 0,
        };
        let mut hello = json!({
            "protocol_version": borrild::wire::PROTOCOL_VERSION,
            "host_id": "recovery-host",
            "role": "host",
        });
        for (key, value) in extra.as_object().unwrap() {
            hello[key] = value.clone();
        }
        conn.rpc("host.hello", hello).await.unwrap();
        conn
    }

    async fn rpc(&mut self, method: &str, params: Value) -> Result<Value, RpcError> {
        self.next_id += 1;
        let id = json!(self.next_id);
        write_frame(
            &mut self.stream,
            WireFrame::request(id.clone(), method, params),
        )
        .await
        .unwrap();
        loop {
            if let WireFrame::Response { id: rid, result } =
                read_frame(&mut self.stream).await.unwrap()
                && rid == id
            {
                return result;
            }
        }
    }

    async fn until(
        &mut self,
        method: &str,
        params: Value,
        holds: impl Fn(&Value) -> bool,
    ) -> Value {
        let mut last = Value::Null;
        tokio::time::timeout(PATIENCE, async {
            loop {
                last = self.rpc(method, params.clone()).await.unwrap();
                if holds(&last) {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("{method} never got there: {last}"));
        last
    }
}

fn message(turn_id: &str) -> Envelope {
    Envelope {
        turn_id: turn_id.into(),
        port_id: "chat".into(),
        sender: SenderRef::Host,
        payload: json!({"text": "hello"}),
        attachments: Vec::new(),
        host_truth: None,
        timestamp_ms: 1,
        preamble: Vec::new(),
        provenance: Default::default(),
    }
}

#[tokio::test]
async fn a_daemon_is_ready_once_its_agents_are_and_names_the_sessions_that_wait() {
    let home = Home::new();
    let store = SqliteStore::open_file(home.db()).unwrap();
    store
        .enqueue_mailbox(&InstanceId::new("shop", "ada"), &message("t-waiting"), None)
        .await
        .unwrap();
    drop(store);
    let _daemon = home.start().await;

    assert_eq!(home.health(&[]).await, (Some(0), String::new()));
    let mut host = Conn::open(&home.sock(), json!({})).await;
    let stats = host
        .until("daemon.stats", json!({}), |stats| {
            stats["recovery"]["blocked_sessions"] == 1
        })
        .await;
    assert_eq!(stats["ready"], false, "{stats}");
    assert_eq!(stats["not_ready"], "no agent is registered");
    assert_eq!(
        stats["recovery"]["blocked"],
        json!([{
            "agent": "shop",
            "sessions": 1,
            "reason": "agent_not_registered",
            "missing": ["shop"],
            "detail": "agent 'shop' is not registered",
        }])
    );
    assert_eq!(
        home.health(&["--ready"]).await,
        (Some(1), "not ready: no agent is registered".into())
    );
    let waiting = json!({"instance_id": "shop:ada"});
    let inspected = host.rpc("instance.inspect", waiting.clone()).await.unwrap();
    assert_eq!(inspected["found"], false, "{inspected}");
    assert_eq!(inspected["pending_messages"], 1);
    assert_eq!(inspected["blocked"]["reason"], "agent_not_registered");

    let scope = json!({"role": "client", "host_id": "scoped", "scope": {"keys": ["bob"]}});
    let mut scoped = Conn::open(&home.sock(), scope).await;
    let seen = scoped.rpc("daemon.stats", json!({})).await.unwrap();
    assert_eq!(seen["recovery"], Value::Null, "{seen}");
    assert_eq!(seen["ready"], false);

    host.rpc(
        "registry.register_provider",
        json!({"id": "scripted", "kind": "scripted", "replies": [{"text": "hi"}]}),
    )
    .await
    .unwrap();
    host.rpc(
        "template.upsert",
        json!({"id": "shop", "model": "scripted/demo"}),
    )
    .await
    .unwrap();
    let answered = host
        .until("instance.inspect", waiting, |reply| {
            reply["pending_messages"] == 0
        })
        .await;
    assert_eq!(answered["found"], true, "{answered}");
    assert_eq!(answered["blocked"], Value::Null);
    let stats = host
        .until("daemon.stats", json!({}), |stats| {
            stats["recovery"]["blocked_sessions"] == 0
        })
        .await;
    assert_eq!(stats["ready"], true, "{stats}");
    assert_eq!(stats["not_ready"], Value::Null);
    assert_eq!(home.health(&["--ready"]).await, (Some(0), String::new()));
}
