use crate::peer::{Peer, WAIT, calls};
use borril_providers::{ProviderEvent, ScriptedProvider};
use borril_runtime::prelude::*;
use borril_runtime::{BorrilStore, ClientPermission, ClientTokenOptions, SqliteStore};
use borrild::DaemonConfig;
use borrild::client_auth::{ClientAnswer, ClientRefusal, ClientRequest};
use borrild::server::DaemonState;
use borrild::wire::{ROLE_FORBIDDEN_CODE, WireFrame, read_frame, write_frame};
use serde_json::{Value, json};
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::AsyncReadExt;
use tokio_util::sync::{CancellationToken, DropGuard};
use uuid::Uuid;

const NEVER: Duration = Duration::from_secs(3600);

struct Served {
    rt: BorrilRuntime,
    state: Arc<DaemonState>,
    sock: PathBuf,
    _shutdown: DropGuard,
}

impl Served {
    async fn start(script: Vec<Vec<ProviderEvent>>) -> Self {
        let store = Arc::new(SqliteStore::open_in_memory().unwrap());
        Self::on(store, script).await
    }

    async fn on(store: Arc<dyn BorrilStore>, script: Vec<Vec<ProviderEvent>>) -> Self {
        let rt = runtime(store, script).await;
        let sock =
            std::env::temp_dir().join(format!("borrild_tokens_{}.sock", Uuid::new_v4().simple()));
        let shutdown = CancellationToken::new();
        tokio::spawn({
            let (rt, sock, shutdown) = (rt.clone(), sock.clone(), shutdown.clone());
            async move { borrild::run_daemon(rt, &sock, shutdown).await.unwrap() }
        });
        for _ in 0..200 {
            if sock.exists() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let served = Self {
            state: state(&rt, NEVER),
            rt,
            sock,
            _shutdown: shutdown.drop_guard(),
        };
        let host = served.peer("host").await;
        host.call(
            "registry.register_tool",
            json!({
                "name": "refund", "description": "Pays money back.", "concurrency": "exclusive",
                "trust": "trusted", "permission": "ask",
            }),
        )
        .await;
        for agent in [
            json!({"id": "shop", "model": "scripted/m", "tools": ["refund", "ask_user"]}),
            json!({"id": "other", "model": "scripted/m"}),
            json!({
                "id": "planner", "model": "scripted/m", "tools": ["propose_plan"],
                "permission_mode": "plan",
            }),
        ] {
            host.call("template.upsert", agent).await;
        }
        served
    }

    async fn peer(&self, role: &str) -> Peer {
        Peer::connect(&self.sock, role).await
    }

    async fn waiting(&self, agent: &str, key: &str) -> String {
        let id = InstanceId::new(agent, key);
        self.rt
            .dispatch(&id, "chat", json!({"text": "go"}), None, None)
            .await
            .unwrap();
        tokio::time::timeout(WAIT, async {
            loop {
                let session = self.rt.inspect(&id).await.unwrap();
                if let Some(waiting) = session.and_then(|s| s.suspended_interaction) {
                    return waiting.interaction_id;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the session waits")
    }

    async fn token(&self, agent: &str, key: &str, allow: &[ClientPermission]) -> String {
        self.rt
            .issue_client_token(
                &InstanceId::new(agent, key),
                ClientTokenOptions {
                    allow: allow.iter().copied().collect(),
                    ..Default::default()
                },
            )
            .await
            .unwrap()
            .token
    }
}

async fn runtime(store: Arc<dyn BorrilStore>, script: Vec<Vec<ProviderEvent>>) -> BorrilRuntime {
    BorrilRuntime::builder()
        .store(store)
        .provider(Arc::new(ScriptedProvider::new("scripted", script)))
        .build()
        .await
        .unwrap()
}

fn state(rt: &BorrilRuntime, recheck: Duration) -> Arc<DaemonState> {
    let config = DaemonConfig {
        client_recheck_interval: recheck,
        ..Default::default()
    };
    Arc::new(DaemonState::with_config(rt.clone(), vec![], config))
}

fn session(agent: &str, key: &str) -> Value {
    json!({"template_id": agent, "key": key})
}

fn with(mut params: Value, extra: Value) -> Value {
    for (name, value) in extra.as_object().unwrap() {
        params[name] = value.clone();
    }
    params
}

#[tokio::test]
async fn tokens_are_issued_listed_and_revoked_over_the_wire() {
    let served = Served::start(vec![]).await;
    let host = served.peer("host").await;
    let backend = served.peer("client").await;
    let issued = backend
        .call("client_token.issue", session("shop", "ada"))
        .await;
    assert_eq!(issued.as_object().unwrap().len(), 3, "{issued}");
    let token = issued["token"].as_str().unwrap();
    let secret = token.rsplit_once('_').unwrap().1;
    let full = host
        .call(
            "client_token.issue",
            with(
                session("shop", "ada"),
                json!({
                    "allow": ["approve", "read"], "show": ["tools"], "ttl_ms": 60_000,
                    "principal": "ada@example.com", "host_truth": {"plan": "pro"},
                }),
            ),
        )
        .await;
    let grant = served
        .rt
        .client_grant(full["token"].as_str().unwrap())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(grant.instance_id, InstanceId::new("shop", "ada"));
    assert_eq!(grant.host_truth, Some(json!({"plan": "pro"})));
    assert_eq!(grant.expires_at_ms - grant.created_at_ms, 60_000);
    assert_eq!(full["expires_at_ms"], grant.expires_at_ms);

    let listed = backend
        .call("client_token.list", session("shop", "ada"))
        .await;
    let tokens = listed["tokens"].as_array().unwrap();
    assert_eq!(tokens.len(), 2);
    let find = |id: &Value| tokens.iter().find(|t| t["token_id"] == *id).unwrap();
    let plain = find(&issued["token_id"]);
    assert_eq!(plain["principal"], "ada");
    assert_eq!(plain["allow"], json!(["read", "send"]));
    assert_eq!(plain["show"], json!([]));
    assert_eq!(plain["expires_at_ms"], issued["expires_at_ms"]);
    let other = find(&full["token_id"]);
    assert_eq!(other["principal"], "ada@example.com");
    assert_eq!(other["allow"], json!(["read", "approve"]));
    let export = host.call("instance.export", session("shop", "ada")).await;
    for shown in [listed.to_string(), export.to_string()] {
        assert!(shown.contains(issued["token_id"].as_str().unwrap()));
        assert!(!shown.contains(secret), "{shown}");
        assert!(!shown.contains("sha256"), "{shown}");
    }

    let one = with(
        session("shop", "ada"),
        json!({"token_id": issued["token_id"]}),
    );
    for (agent, key) in [("shop", "bob"), ("other", "ada")] {
        let foreign = with(one.clone(), session(agent, key));
        let revoked = backend.call("client_token.revoke", foreign).await;
        assert_eq!(revoked["revoked"], 0);
    }
    let revoked = backend.call("client_token.revoke", one.clone()).await;
    assert_eq!(revoked["revoked"], 1);
    let again = backend.call("client_token.revoke", one).await;
    assert_eq!(again["revoked"], 0);
    assert_eq!(served.rt.client_grant(token).await.unwrap(), None);
    let rest = backend
        .call("client_token.revoke", session("shop", "ada"))
        .await;
    assert_eq!(rest["revoked"], 1);
    let left = host.call("client_token.list", session("shop", "ada")).await;
    assert_eq!(left["tokens"], json!([]));
}

#[tokio::test]
async fn observers_and_malformed_requests_get_no_token() {
    let served = Served::start(vec![]).await;
    let observer = served.peer("observer").await;
    for method in [
        "client_token.issue",
        "client_token.list",
        "client_token.revoke",
    ] {
        let error = observer
            .try_call(method, session("shop", "ada"))
            .await
            .unwrap_err();
        assert_eq!(error.code, ROLE_FORBIDDEN_CODE, "{method}");
    }
    let backend = served.peer("client").await;
    for extra in [
        json!({"allow": []}),
        json!({"allow": ["admin"]}),
        json!({"allow": "read"}),
        json!({"show": ["arguments"]}),
        json!({"ttl_ms": 59_999}),
        json!({"ttl_ms": 86_400_001}),
        json!({"ttl_ms": -1}),
        json!({"principal": ""}),
        json!({"allowed": ["read"]}),
        json!({"key": ""}),
        json!({"template_id": "nobody"}),
        json!({"host_truth": "x".repeat(16 * 1024)}),
    ] {
        let refused = backend
            .try_call(
                "client_token.issue",
                with(session("shop", "ada"), extra.clone()),
            )
            .await;
        assert!(refused.is_err(), "{extra}: {refused:?}");
    }
    let listed = backend
        .call("client_token.list", session("shop", "ada"))
        .await;
    assert_eq!(listed["tokens"], json!([]));
}

#[tokio::test]
async fn a_token_answers_only_for_its_own_session_and_within_its_permissions() {
    use ClientPermission::{Approve, Read, Send};
    let question = json!({
        "title": "Which one?",
        "questions": [{"text": "Which?", "options": [{"label": "A"}, {"label": "B"}]}],
    });
    let served = Served::start(vec![
        calls("refund", &[json!({})]),
        calls("ask_user", &[question]),
        calls("propose_plan", &[json!({"plan": "Do it."})]),
    ])
    .await;
    let approval = served.waiting("shop", "ada").await;
    let asked = served.waiting("shop", "bob").await;
    let plan = served.waiting("planner", "ada").await;

    let all = [Read, Send, Approve];
    let ada = served.token("shop", "ada", &all).await;
    let bob = served.token("shop", "bob", &all).await;
    let planner = served.token("planner", "ada", &all).await;
    let ada_default = served.token("shop", "ada", &[Read, Send]).await;
    let bob_reader = served.token("shop", "bob", &[Read]).await;
    let bob_approver = served.token("shop", "bob", &[Approve]).await;

    let answer = |interaction_id, answer| ClientRequest::Answer {
        interaction_id,
        answer,
    };
    use ClientAnswer::{Approve as Yes, Reject as No, Reply};
    use ClientRefusal::{NotAllowed, NotPending, TokenInvalid};
    for (token, request, refusal) in [
        (&ada, ClientRequest::Read, None),
        (&ada, ClientRequest::Send, None),
        (&ada, answer(&approval, Yes), None),
        (&ada, answer(&approval, No), None),
        (&ada, answer(&approval, Reply), Some(NotAllowed)),
        (&ada, answer(&asked, Reply), Some(NotPending)),
        (&ada, answer(&plan, Yes), Some(NotPending)),
        (&ada, answer("", Yes), Some(NotPending)),
        (&bob, answer(&asked, Reply), None),
        (&bob, answer(&asked, Yes), Some(NotAllowed)),
        (&bob, answer(&approval, Yes), Some(NotPending)),
        (&planner, answer(&plan, Yes), Some(NotAllowed)),
        (&planner, answer(&plan, No), Some(NotAllowed)),
        (&planner, answer(&plan, Reply), Some(NotAllowed)),
        (&planner, answer(&approval, Yes), Some(NotPending)),
        (&ada_default, answer(&approval, Yes), Some(NotAllowed)),
        (&ada_default, answer(&approval, No), Some(NotAllowed)),
        (&bob_reader, ClientRequest::Read, None),
        (&bob_reader, ClientRequest::Send, Some(NotAllowed)),
        (&bob_reader, answer(&asked, Reply), Some(NotAllowed)),
        (&bob_approver, ClientRequest::Read, Some(NotAllowed)),
        (&bob_approver, ClientRequest::Send, Some(NotAllowed)),
        (
            &"bct1_x_y".to_string(),
            ClientRequest::Read,
            Some(TokenInvalid),
        ),
    ] {
        let decided = served.state.authorize_client(token, request).await;
        assert_eq!(decided.as_ref().err(), refusal.as_ref(), "{request:?}");
        if let Ok(grant) = decided {
            let own = if token == &ada {
                "shop:ada"
            } else {
                "shop:bob"
            };
            assert_eq!(grant.instance_id.canonical(), own);
        }
    }
    assert!(matches!(
        served.state.open_client(&bob_approver).await.map(|_| ()),
        Err(NotAllowed)
    ));

    let backend = served.peer("client").await;
    backend
        .call("client_token.revoke", session("shop", "ada"))
        .await;
    for request in [
        ClientRequest::Read,
        ClientRequest::Send,
        answer(&approval, Yes),
    ] {
        let decided = served.state.authorize_client(&ada, request).await;
        assert_eq!(decided.unwrap_err(), TokenInvalid);
    }
}

#[tokio::test]
async fn an_open_connection_ends_when_its_token_is_revoked_or_its_session_deleted() {
    let served = Served::start(vec![]).await;
    let host = served.peer("host").await;
    for (method, params) in [
        ("client_token.revoke", session("shop", "ada")),
        ("instance.delete", session("shop", "ada")),
        ("instance.delete_key", json!({"key": "ada"})),
        ("agent.delete", json!({"agent": "shop"})),
    ] {
        let ada = served.token("shop", "ada", &[ClientPermission::Read]).await;
        let bob = served
            .token("other", "bob", &[ClientPermission::Read])
            .await;
        let first = served.state.open_client(&ada).await.unwrap();
        let second = served.state.open_client(&ada).await.unwrap();
        let bobs = served.state.open_client(&bob).await.unwrap();
        host.call(method, params).await;
        for open in [&first, &second] {
            tokio::time::timeout(WAIT, open.closed())
                .await
                .unwrap_or_else(|_| panic!("{method} leaves a connection open"));
        }
        let still_open = tokio::time::timeout(Duration::from_millis(200), bobs.closed()).await;
        assert!(still_open.is_err(), "{method} closed another user's");
        assert!(matches!(
            served.state.open_client(&ada).await.map(|_| ()),
            Err(ClientRefusal::TokenInvalid)
        ));
    }
}

#[tokio::test]
async fn an_open_connection_ends_when_another_daemon_revokes_or_the_store_fails() {
    let db = std::env::temp_dir().join(format!("borrild-tokens-{}.db", Uuid::new_v4().simple()));
    let served = Served::on(Arc::new(SqliteStore::open_file(&db).unwrap()), vec![]).await;
    let there = runtime(Arc::new(SqliteStore::open_file(&db).unwrap()), vec![]).await;
    let far = state(&there, Duration::from_millis(100));
    let ada = served.token("shop", "ada", &[ClientPermission::Read]).await;
    let bob = served.token("shop", "bob", &[ClientPermission::Read]).await;
    let adas = far.open_client(&ada).await.unwrap();
    let bobs = far.open_client(&bob).await.unwrap();
    served
        .rt
        .revoke_client_tokens(&InstanceId::new("shop", "ada"), None)
        .await
        .unwrap();
    tokio::time::timeout(WAIT, adas.closed()).await.unwrap();
    let still_open = tokio::time::timeout(Duration::from_millis(500), bobs.closed()).await;
    assert!(still_open.is_err());

    rusqlite::Connection::open(&db)
        .unwrap()
        .execute_batch("DROP TABLE client_tokens")
        .unwrap();
    tokio::time::timeout(WAIT, bobs.closed()).await.unwrap();
    assert!(matches!(
        far.open_client(&bob).await.map(|_| ()),
        Err(ClientRefusal::Unavailable)
    ));
    for suffix in ["", "-wal", "-shm"] {
        let mut path = db.clone().into_os_string();
        path.push(suffix);
        let _ = std::fs::remove_file(path);
    }
}

#[tokio::test]
async fn an_open_connection_ends_when_its_token_expires() {
    let store = Arc::new(SqliteStore::open_in_memory().unwrap());
    let served = Served::on(store.clone(), vec![]).await;
    let token = served.token("shop", "ada", &[ClientPermission::Read]).await;
    let grant = served.rt.client_grant(&token).await.unwrap().unwrap();
    let mut stored = store.client_token(&grant.token_id).await.unwrap().unwrap();
    let now = borril_runtime::time::now_epoch_ms();
    store
        .revoke_client_tokens(&grant.instance_id, None, now)
        .await
        .unwrap();
    stored.grant.expires_at_ms = now + 1_500;
    assert!(store.insert_client_token(&stored).await.unwrap());
    let open = served.state.open_client(&token).await.unwrap();
    tokio::time::timeout(WAIT, open.closed()).await.unwrap();
    assert!(borril_runtime::time::now_epoch_ms() >= stored.grant.expires_at_ms);
    assert!(matches!(
        served.state.open_client(&token).await.map(|_| ()),
        Err(ClientRefusal::TokenInvalid)
    ));
}

#[tokio::test]
async fn the_daemon_never_logs_a_token() {
    let mut daemon = tokio::process::Command::new(env!("CARGO_BIN_EXE_borrild"))
        .args(["--stdio", "--db", ":memory:"])
        .env("RUST_LOG", "trace")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut stdin = daemon.stdin.take().unwrap();
    let mut stdout = daemon.stdout.take().unwrap();
    let mut stderr = daemon.stderr.take().unwrap();
    let logged = tokio::spawn(async move {
        let mut logged = String::new();
        stderr.read_to_string(&mut logged).await.unwrap();
        logged
    });
    let mut token = String::new();
    for (id, (method, params)) in [
        (
            "host.hello",
            json!({
                "protocol_version": borrild::wire::PROTOCOL_VERSION,
                "host_id": "logs", "role": "host",
            }),
        ),
        (
            "registry.register_provider",
            json!({"id": "m", "kind": "scripted", "replies": []}),
        ),
        ("template.upsert", json!({"id": "shop", "model": "m/m"})),
        ("client_token.issue", session("shop", "ada")),
        ("client_token.list", session("shop", "ada")),
        ("client_token.revoke", session("shop", "ada")),
    ]
    .into_iter()
    .enumerate()
    {
        write_frame(&mut stdin, WireFrame::request(json!(id), method, params))
            .await
            .unwrap();
        let reply = loop {
            if let WireFrame::Response { result, .. } = read_frame(&mut stdout).await.unwrap() {
                break result.unwrap_or_else(|e| panic!("{method}: {e:?}"));
            }
        };
        if let Some(issued) = reply["token"].as_str() {
            token = issued.to_string();
        }
    }
    drop(stdin);
    let _ = tokio::time::timeout(WAIT, daemon.wait()).await.unwrap();
    let logged = logged.await.unwrap();
    let secret = token.rsplit_once('_').unwrap().1;
    assert!(!logged.is_empty());
    assert!(!logged.contains(secret));
}
