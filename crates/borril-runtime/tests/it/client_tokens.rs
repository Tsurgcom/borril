use borril_providers::ScriptedProvider;
use borril_runtime::prelude::*;
use borril_runtime::{
    BorrilStore, ClientDetail, ClientPermission, ClientTokenOptions, DEFAULT_CLIENT_TOKEN_TTL,
    MAX_CLIENT_HOST_TRUTH_BYTES, MAX_CLIENT_TOKEN_TTL, MIN_CLIENT_TOKEN_TTL, SubagentRecord,
    SubagentSeed, SubagentStatus, client_token_id,
};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

struct Database(PathBuf);

impl Database {
    fn new() -> Self {
        Self(std::env::temp_dir().join(format!(
            "borril-client-tokens-{}.db",
            uuid::Uuid::new_v4().simple()
        )))
    }

    fn store(&self) -> Arc<dyn BorrilStore> {
        Arc::new(SqliteStore::open_file(&self.0).unwrap())
    }

    fn holds(&self, text: &str) -> bool {
        ["", "-wal"].iter().any(|suffix| {
            let mut path = self.0.clone().into_os_string();
            path.push(suffix);
            std::fs::read(path).is_ok_and(|bytes| {
                bytes
                    .windows(text.len())
                    .any(|window| window == text.as_bytes())
            })
        })
    }
}

impl Drop for Database {
    fn drop(&mut self) {
        for suffix in ["", "-wal", "-shm"] {
            let mut path = self.0.clone().into_os_string();
            path.push(suffix);
            let _ = std::fs::remove_file(path);
        }
    }
}

async fn runtime(store: Arc<dyn BorrilStore>) -> BorrilRuntime {
    let agent = |name| AgentDef::new(name).model("mock/m1");
    BorrilRuntime::builder()
        .store(store)
        .provider(Arc::new(ScriptedProvider::new("mock", vec![])))
        .agent(agent("support"))
        .agent(agent("billing"))
        .build()
        .await
        .unwrap()
}

async fn in_memory() -> BorrilRuntime {
    runtime(Arc::new(SqliteStore::open_in_memory().unwrap())).await
}

fn id(agent: &str, key: &str) -> InstanceId {
    InstanceId::new(agent, key)
}

#[tokio::test]
async fn a_token_grants_what_it_was_issued_for_until_it_expires() {
    let rt = in_memory().await;
    let ada = id("support", "ada");
    let plain = rt
        .issue_client_token(&ada, ClientTokenOptions::default())
        .await
        .unwrap();
    assert_eq!(plain.grant.instance_id, ada);
    assert_eq!(plain.grant.principal, "ada");
    assert_eq!(
        plain.grant.allow,
        [ClientPermission::Read, ClientPermission::Send].into()
    );
    assert!(plain.grant.show.is_empty());
    assert_eq!(plain.grant.host_truth, None);
    assert_eq!(
        u128::from(plain.grant.expires_at_ms - plain.grant.created_at_ms),
        DEFAULT_CLIENT_TOKEN_TTL.as_millis()
    );
    assert_eq!(
        client_token_id(&plain.token),
        Some(plain.grant.token_id.as_str())
    );

    let full = rt
        .issue_client_token(
            &ada,
            ClientTokenOptions {
                allow: [ClientPermission::Read, ClientPermission::Approve].into(),
                show: [ClientDetail::Tools, ClientDetail::Reasoning].into(),
                ttl: MIN_CLIENT_TOKEN_TTL,
                principal: Some("ada@example.com".into()),
                host_truth: Some(json!({ "plan": "pro" })),
            },
        )
        .await
        .unwrap();
    for issued in [&plain, &full] {
        assert_eq!(
            rt.client_grant(&issued.token).await.unwrap().as_ref(),
            Some(&issued.grant)
        );
    }
    assert_eq!(full.grant.principal, "ada@example.com");
    assert_eq!(full.grant.host_truth, Some(json!({ "plan": "pro" })));

    let last_ms = full.grant.expires_at_ms - 1;
    let at = async |now_ms| rt.client_grant_at(&full.token, now_ms).await.unwrap();
    assert!(at(last_ms).await.is_some());
    assert_eq!(at(last_ms + 1).await, None);
    rt.shutdown().await;
}

#[tokio::test]
async fn a_forged_or_foreign_token_grants_nothing() {
    let rt = in_memory().await;
    let mut issued = Vec::new();
    for key in ["ada", "bob"] {
        issued.push(
            rt.issue_client_token(&id("support", key), ClientTokenOptions::default())
                .await
                .unwrap(),
        );
    }
    let [ada, bob] = &issued[..] else {
        panic!("two tokens");
    };
    let secret_of = |token: &str| token.rsplit_once('_').unwrap().1.to_string();
    let last = ada.token.chars().last().unwrap();
    let other_digit = if last == '0' { '1' } else { '0' };
    for forged in [
        String::new(),
        ada.grant.token_id.clone(),
        format!("bct1_{}", ada.grant.token_id),
        format!("bct1_{}_{}", ada.grant.token_id, secret_of(&bob.token)),
        format!("bct1_{}_{}", bob.grant.token_id, secret_of(&ada.token)),
        format!("bct1_{}_{}", "0".repeat(32), secret_of(&ada.token)),
        format!("{}{other_digit}", &ada.token[..ada.token.len() - 1]),
        ada.token.to_uppercase(),
        format!("{} ", ada.token),
    ] {
        assert_eq!(rt.client_grant(&forged).await.unwrap(), None, "{forged}");
    }
    rt.shutdown().await;
}

#[tokio::test]
async fn a_revoked_token_stays_revoked_and_a_kept_one_outlives_a_restart() {
    let db = Database::new();
    let rt = runtime(db.store()).await;
    let ada = id("support", "ada");
    let mut tokens = Vec::new();
    for (agent, key) in [
        ("support", "ada"),
        ("support", "ada"),
        ("support", "ada"),
        ("support", "bob"),
        ("billing", "ada"),
    ] {
        tokens.push(
            rt.issue_client_token(&id(agent, key), ClientTokenOptions::default())
                .await
                .unwrap(),
        );
    }
    let one = tokens[0].grant.token_id.clone();
    let bobs = tokens[3].grant.token_id.clone();
    assert_eq!(rt.client_tokens(&ada).await.unwrap().len(), 3);
    assert_eq!(rt.revoke_client_tokens(&ada, Some(&bobs)).await.unwrap(), 0);
    assert_eq!(rt.revoke_client_tokens(&ada, Some(&one)).await.unwrap(), 1);
    assert_eq!(rt.revoke_client_tokens(&ada, Some(&one)).await.unwrap(), 0);
    let valid = async |rt: &BorrilRuntime| {
        let mut valid = Vec::new();
        for issued in &tokens {
            valid.push(rt.client_grant(&issued.token).await.unwrap().is_some());
        }
        valid
    };
    assert_eq!(valid(&rt).await, [false, true, true, true, true]);
    rt.shutdown().await;

    let rt = runtime(db.store()).await;
    assert_eq!(valid(&rt).await, [false, true, true, true, true]);
    assert_eq!(rt.revoke_client_tokens(&ada, None).await.unwrap(), 2);
    assert_eq!(valid(&rt).await, [false, false, false, true, true]);
    rt.shutdown().await;
}

#[tokio::test]
async fn the_secret_is_nowhere_but_in_the_issued_token() {
    let db = Database::new();
    let rt = runtime(db.store()).await;
    let ada = id("support", "ada");
    let issued = rt
        .issue_client_token(&ada, ClientTokenOptions::default())
        .await
        .unwrap();
    let secret = issued.token.rsplit_once('_').unwrap().1;
    let listed = rt.client_tokens(&ada).await.unwrap();
    let export = rt.export_instance(&ada).await.unwrap().unwrap();
    assert_eq!(export.client_tokens, listed);
    let stored = db
        .store()
        .client_token(&issued.grant.token_id)
        .await
        .unwrap()
        .unwrap();
    for shown in [
        format!("{issued:?}"),
        format!("{listed:?}"),
        format!("{stored:?}"),
        serde_json::to_string(&listed).unwrap(),
        serde_json::to_string(&export).unwrap(),
    ] {
        assert!(shown.contains(&issued.grant.token_id), "{shown}");
        assert!(!shown.contains(secret), "{shown}");
        assert!(!shown.contains(&stored.secret_sha256), "{shown}");
    }
    assert!(db.holds(&issued.grant.token_id));
    assert!(!db.holds(secret));
    rt.shutdown().await;
}

#[tokio::test]
async fn issuing_refuses_unknown_agents_subagents_and_options_out_of_range() {
    let store: Arc<dyn BorrilStore> = Arc::new(SqliteStore::open_in_memory().unwrap());
    let rt = runtime(store.clone()).await;
    let ada = id("support", "ada");
    assert!(matches!(
        rt.issue_client_token(&id("nobody", "ada"), ClientTokenOptions::default())
            .await,
        Err(RuntimeError::UnknownTemplate(name)) if name == "nobody"
    ));

    let day = MAX_CLIENT_TOKEN_TTL;
    let tick = Duration::from_millis(1);
    let too_much = "x".repeat(MAX_CLIENT_HOST_TRUTH_BYTES - 1);
    let options = ClientTokenOptions::default;
    for (refused, reason) in [
        (
            ClientTokenOptions {
                allow: [].into(),
                ..options()
            },
            "at least one",
        ),
        (
            ClientTokenOptions {
                ttl: MIN_CLIENT_TOKEN_TTL - tick,
                ..options()
            },
            "between 60000 and 86400000 ms",
        ),
        (
            ClientTokenOptions {
                ttl: day + tick,
                ..options()
            },
            "between 60000 and 86400000 ms",
        ),
        (
            ClientTokenOptions {
                principal: Some(String::new()),
                ..options()
            },
            "principal",
        ),
        (
            ClientTokenOptions {
                principal: Some("a\nb".into()),
                ..options()
            },
            "principal",
        ),
        (
            ClientTokenOptions {
                principal: Some("x".repeat(257)),
                ..options()
            },
            "principal",
        ),
        (
            ClientTokenOptions {
                host_truth: Some(json!(too_much)),
                ..options()
            },
            "host_truth",
        ),
    ] {
        let error = rt.issue_client_token(&ada, refused).await.unwrap_err();
        assert!(
            matches!(&error, RuntimeError::Validation(message) if message.contains(reason)),
            "{error}"
        );
    }
    for accepted in [
        ClientTokenOptions {
            ttl: day,
            ..options()
        },
        ClientTokenOptions {
            host_truth: Some(json!(too_much[1..])),
            ..options()
        },
        ClientTokenOptions {
            host_truth: Some(Value::Null),
            ..options()
        },
    ] {
        rt.issue_client_token(&ada, accepted).await.unwrap();
    }

    store
        .claim_and_hydrate(&ada, "boot", 60_000, 1)
        .await
        .unwrap();
    store
        .create_subagent(&subagent("sub_1", &ada), &SubagentSeed::default())
        .await
        .unwrap();
    let error = rt
        .issue_client_token(&id("billing", "sub_1"), options())
        .await
        .unwrap_err();
    assert!(
        matches!(&error, RuntimeError::Validation(message) if message.contains("subagent")),
        "{error}"
    );
    rt.shutdown().await;
}

#[tokio::test]
async fn deleting_a_session_a_user_or_an_agent_takes_its_tokens_even_if_it_never_ran() {
    let rt = in_memory().await;
    let issue = async |agent, key| {
        rt.issue_client_token(&id(agent, key), ClientTokenOptions::default())
            .await
            .unwrap()
            .token
    };
    let ada = issue("support", "ada").await;
    let bob = issue("support", "bob").await;
    let bobs_bill = issue("billing", "bob").await;
    let eve = issue("support", "eve").await;
    let eves_bill = issue("billing", "eve").await;
    let valid = async |tokens: &[&String]| {
        let mut valid = Vec::new();
        for token in tokens {
            valid.push(rt.client_grant(token).await.unwrap().is_some());
        }
        valid
    };
    let all = [&ada, &bob, &bobs_bill, &eve, &eves_bill];
    assert_eq!(valid(&all).await, [true; 5]);

    assert!(
        rt.delete_instance(&id("support", "ada"))
            .await
            .unwrap()
            .existed
    );
    assert_eq!(valid(&all).await, [false, true, true, true, true]);
    assert_eq!(rt.delete_key("bob").await.unwrap().len(), 2);
    assert_eq!(valid(&all).await, [false, false, false, true, true]);
    assert_eq!(rt.delete_agent("support").await.unwrap().len(), 1);
    assert_eq!(valid(&all).await, [false, false, false, false, true]);
    rt.shutdown().await;
}

fn subagent(subagent_id: &str, parent: &InstanceId) -> SubagentRecord {
    SubagentRecord {
        subagent_id: subagent_id.into(),
        template_id: "billing".into(),
        parent_id: parent.canonical(),
        root_id: parent.canonical(),
        parent_turn_id: "t1".into(),
        parent_call_id: None,
        depth: 1,
        port_id: "chat".into(),
        task: json!("dig"),
        warm_fork: false,
        allowed_tools: None,
        max_steps: 4,
        max_depth: 3,
        prompt_cache_key: format!("billing:{subagent_id}"),
        seed_seq: 0,
        status: SubagentStatus::Stopped,
        outcome: None,
        runs: 0,
        created_at_ms: 10,
        updated_at_ms: 10,
    }
}
