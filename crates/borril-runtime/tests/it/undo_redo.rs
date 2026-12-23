use borril_kernel::{
    ContentPart, FrameEntry, FrameEntryKind, HeadMoveRefusal, HostEvent, InstanceId,
};
use borril_providers::ScriptedProvider;
use borril_runtime::prelude::*;
use borril_runtime::{
    DEFAULT_PORT_ID, InstanceEvents, Origin, OutputHygiene, RuntimeError, SqliteStore, VaultEntry,
};
use serde_json::Value;
use std::path::Path;
use std::sync::Arc;

async fn runtime_on(db: &Path, provider: Arc<ScriptedProvider>) -> BorrilRuntime {
    BorrilRuntime::builder()
        .store(Arc::new(SqliteStore::open_file(db).unwrap()))
        .provider(provider)
        .agent(AgentDef::new("assistant").model("scripted/model"))
        .build()
        .await
        .unwrap()
}

fn scripted(texts: &[&str]) -> Arc<ScriptedProvider> {
    Arc::new(ScriptedProvider::new(
        "scripted",
        texts.iter().map(|t| ScriptedProvider::text(*t)).collect(),
    ))
}

async fn visible_turns(rt: &BorrilRuntime, id: &InstanceId) -> Vec<String> {
    let mut turns: Vec<String> = Vec::new();
    for entry in rt.list_frame_entries(id, 0, 1_000).await.unwrap() {
        assert!(!entry.kind.is_head_move());
        if turns.last() != Some(&entry.turn_id) {
            turns.push(entry.turn_id);
        }
    }
    turns
}

fn user_texts(entries: &[FrameEntry]) -> Vec<String> {
    entries
        .iter()
        .filter_map(|e| match &e.kind {
            FrameEntryKind::UserInput { payload, .. } => Some(payload.to_string()),
            _ => None,
        })
        .collect()
}

fn last_request_text(provider: &ScriptedProvider) -> String {
    let requests = provider.seen_requests();
    serde_json::to_string(&requests.last().unwrap().layer3_messages).unwrap()
}

fn temp_db(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("borril-{name}-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    dir.join("borril.db")
}

#[tokio::test]
async fn undo_redo_and_edit_move_the_head_of_a_session() {
    let db = temp_db("undo");
    let provider = scripted(&["one", "two", "three", "four", "edited reply"]);
    let rt = runtime_on(&db, provider.clone()).await;
    let session = rt.session("assistant", "user-1");
    let id = session.instance_id().clone();
    let t1 = session.run("first message").await.unwrap().turn_id;
    let t2 = session.run("second message").await.unwrap().turn_id;
    let t3 = session.run("third message").await.unwrap().turn_id;
    for (turn, fact) in [(&t1, "alpha fact"), (&t3, "gamma fact")] {
        rt.vault_insert(&VaultEntry {
            id: format!("v-{turn}"),
            namespace: format!("vault:{}", id.canonical()),
            category: "fact".into(),
            content: fact.into(),
            source_turn_id: turn.clone(),
            confidence: 1.0,
            citation_count: 0,
            last_cited_at_ms: None,
            created_at_ms: 1,
        })
        .await
        .unwrap();
    }

    let undone = session.undo(2).await.unwrap();
    assert_eq!(undone.turn_ids, vec![t2.clone(), t3.clone()]);
    assert_eq!(visible_turns(&rt, &id).await, vec![t1.clone()]);
    assert!(rt.vault_recall(&id, "gamma", 5).await.unwrap().is_empty());
    assert_eq!(rt.vault_recall(&id, "alpha", 5).await.unwrap().len(), 1);
    let export = session.export().await.unwrap().unwrap();
    let hidden: Vec<&FrameEntry> = export
        .history
        .iter()
        .filter(|e| export.hidden_history_seqs.contains(&e.seq))
        .collect();
    assert!(hidden.iter().any(|e| e.turn_id == t3));
    assert!(hidden.iter().any(|e| e.kind.is_head_move()));
    assert!(hidden.iter().all(|e| e.turn_id != t1));

    let redone = session.redo().await.unwrap();
    assert_eq!(redone.turn_ids, undone.turn_ids);
    assert_eq!(
        visible_turns(&rt, &id).await,
        vec![t1.clone(), t2.clone(), t3.clone()]
    );
    assert_eq!(rt.vault_recall(&id, "gamma", 5).await.unwrap().len(), 1);

    session.undo(1).await.unwrap();
    let t4 = session.run("fourth message").await.unwrap().turn_id;
    let request = last_request_text(&provider);
    assert!(request.contains("second message"), "{request}");
    assert!(!request.contains("third message"), "{request}");
    assert!(matches!(
        session.redo().await,
        Err(RuntimeError::HeadMoveRefused(
            HeadMoveRefusal::NothingToRedo
        ))
    ));

    let (replaced, stream) = session.edit(&t2, "second, edited").await.unwrap();
    assert_eq!(replaced.turn_ids, vec![t2.clone(), t4.clone()]);
    let edited = stream.collect_result().await.unwrap();
    assert_eq!(edited.text, "edited reply");
    let request = last_request_text(&provider);
    assert!(request.contains("second, edited"), "{request}");
    assert!(!request.contains("second message"), "{request}");
    assert!(!request.contains("fourth message"), "{request}");
    assert_eq!(
        visible_turns(&rt, &id).await,
        vec![t1.clone(), edited.turn_id.clone()]
    );
    assert!(matches!(
        session.redo().await,
        Err(RuntimeError::HeadMoveRefused(
            HeadMoveRefusal::NothingToRedo
        ))
    ));

    let kinds: Vec<&str> = rt
        .events_since(&id, 0, 1_000)
        .await
        .unwrap()
        .iter()
        .filter_map(|r| match r.event {
            HostEvent::TurnsUndone(_) => Some("undone"),
            HostEvent::TurnsRedone(_) => Some("redone"),
            _ => None,
        })
        .collect();
    assert_eq!(kinds, vec!["undone", "redone", "undone", "undone"]);

    session.delete().await.unwrap();
    assert!(session.export().await.unwrap().is_none());
}

#[tokio::test]
async fn an_edited_message_names_who_sent_it() {
    let db = temp_db("edit-origin");
    let rt = runtime_on(&db, scripted(&["one", "two", "three"])).await;
    let session = rt
        .session("assistant", "user-edit-origin")
        .with_label("terminal A");
    let t1 = session.run("first message").await.unwrap().turn_id;
    let mut events = session.events();
    let (_, stream) = session.edit(&t1, "from the terminal").await.unwrap();
    let t2 = stream.collect_result().await.unwrap().turn_id;
    assert_eq!(
        next_message_source(&mut events).await,
        MessageSource::Host {
            by: Some("terminal A".into()),
            principal: None,
        }
    );
    rt.edit_from(
        session.instance_id(),
        &t2,
        DEFAULT_PORT_ID,
        serde_json::json!({"text": "from ada"}),
        Vec::new(),
        None,
        Origin {
            by: Some("gateway".into()),
            principal: Some("ada".into()),
            client: true,
        },
    )
    .await
    .unwrap();
    assert_eq!(
        next_message_source(&mut events).await,
        MessageSource::Client {
            by: Some("gateway".into()),
            principal: Some("ada".into()),
        }
    );
    rt.shutdown().await;
}

async fn next_message_source(events: &mut InstanceEvents) -> MessageSource {
    tokio::time::timeout(std::time::Duration::from_secs(20), async {
        loop {
            if let Some(AgentEvent::UserMessage { source, .. }) = events.recv().await {
                return source;
            }
        }
    })
    .await
    .expect("the message is announced")
}

#[tokio::test]
async fn an_edit_masks_credentials_before_storing_and_sending() {
    const SECRET: &str = "opaque-edit-secret-123";
    const TOKEN: &str = "ghp_0123456789abcdefghijABCDEFGHIJ012345";
    let provider = scripted(&["one", "edited reply"]);
    let rt = BorrilRuntime::builder()
        .store(Arc::new(SqliteStore::open_in_memory().unwrap()))
        .provider(provider.clone())
        .hygiene(OutputHygiene {
            secret_values: vec![SECRET.into()],
            ..Default::default()
        })
        .agent(AgentDef::new("assistant").model("scripted/model"))
        .build()
        .await
        .unwrap();
    let session = rt.session("assistant", "user-edit-mask");
    let id = session.instance_id().clone();
    let t1 = session.run("first message").await.unwrap().turn_id;
    let input =
        TurnInput::text(format!("replacement {SECRET} and {TOKEN}")).with_attachments(vec![
            ContentPart::Text {
                text: format!("attachment {SECRET}"),
            },
        ]);
    let (_, stream) = session.edit(&t1, input).await.unwrap();
    let edited = stream.collect_result().await.unwrap();
    assert_eq!(edited.text, "edited reply");
    let history =
        serde_json::to_string(&rt.list_frame_entries(&id, 0, 1_000).await.unwrap()).unwrap();
    assert!(!history.contains(SECRET), "{history}");
    assert!(!history.contains(TOKEN), "{history}");
    assert!(history.contains("***"), "{history}");
    let request = last_request_text(&provider);
    assert!(!request.contains(SECRET), "{request}");
    assert!(!request.contains(TOKEN), "{request}");
    assert!(request.contains("***"), "{request}");
    rt.shutdown().await;
}

#[tokio::test]
async fn a_head_move_survives_a_restart_and_answers_for_an_unloaded_instance() {
    let db = temp_db("undo-restart");
    let first = scripted(&["one", "two"]);
    let rt = runtime_on(&db, first).await;
    let session = rt.session("assistant", "user-2");
    let id = session.instance_id().clone();
    let t1 = session.run("first message").await.unwrap().turn_id;
    let t2 = session.run("second message").await.unwrap().turn_id;
    session.undo(1).await.unwrap();
    rt.shutdown().await;
    drop(rt);

    let provider = scripted(&["three"]);
    let rt = runtime_on(&db, provider.clone()).await;
    assert!(!rt.is_resident(&id).await);
    assert_eq!(visible_turns(&rt, &id).await, vec![t1.clone()]);
    let session = rt.session("assistant", "user-2");
    let redone = session.redo().await.unwrap();
    assert_eq!(redone.turn_ids, vec![t2.clone()]);
    session.undo(1).await.unwrap();
    session.run("third message").await.unwrap();
    let request = last_request_text(&provider);
    assert!(request.contains("first message"), "{request}");
    assert!(!request.contains("second message"), "{request}");
    let history = rt.list_frame_entries(&id, 0, 1_000).await.unwrap();
    let texts: Vec<Value> = user_texts(&history)
        .into_iter()
        .map(|t| serde_json::from_str(&t).unwrap())
        .collect();
    assert_eq!(texts.len(), 2);
    assert!(matches!(
        session.undo(5).await,
        Err(RuntimeError::HeadMoveRefused(
            HeadMoveRefusal::NotEnoughTurns {
                requested: 5,
                available: 2
            }
        ))
    ));
    rt.shutdown().await;
}

#[derive(Default)]
struct HeadMoves {
    moves: std::sync::Mutex<Vec<borril_runtime::HeadMoveInput>>,
    turns: std::sync::Mutex<Vec<String>>,
}

#[async_trait]
impl HookHandler for HeadMoves {
    async fn after_head_move(&self, input: borril_runtime::HeadMoveInput) {
        self.moves.lock().unwrap().push(input);
    }

    async fn after_turn(&self, input: borril_runtime::AfterTurnInput) {
        self.turns.lock().unwrap().push(input.turn_id);
    }
}

struct Watcher(Arc<HeadMoves>);

impl Plugin for Watcher {
    fn name(&self) -> &str {
        "watcher"
    }

    fn register(&self, plugin: &mut PluginRegistrar) {
        plugin.hooks(self.0.clone());
    }
}

#[tokio::test]
async fn head_move_and_turn_end_hooks_reach_host_and_plugin_hooks() {
    use borril_runtime::{HeadMoveInput, HeadMoveKind};
    let host = Arc::new(HeadMoves::default());
    let plugin = Arc::new(HeadMoves::default());
    let rt = BorrilRuntime::builder()
        .provider(scripted(&["one", "two", "three", "edited"]))
        .hooks(host.clone())
        .plugin(Watcher(plugin.clone()))
        .agent(
            AgentDef::new("assistant")
                .model("scripted/model")
                .plugin("watcher"),
        )
        .build()
        .await
        .unwrap();
    let session = rt.session("assistant", "user-1");
    let id = session.instance_id().canonical();
    let t1 = session.run("first").await.unwrap().turn_id;
    let t2 = session.run("second").await.unwrap().turn_id;
    let t3 = session.run("third").await.unwrap().turn_id;
    assert!(session.redo().await.is_err());

    session.undo(1).await.unwrap();
    session.redo().await.unwrap();
    let (_, stream) = session.edit(&t2, "second, edited").await.unwrap();
    let t4 = stream.collect_result().await.unwrap().turn_id;

    let expected = vec![
        HeadMoveInput {
            instance_id: id.clone(),
            kind: HeadMoveKind::Undo,
            turn_ids: vec![t3.clone()],
            head_turn_id: Some(t2.clone()),
            new_turn_id: None,
        },
        HeadMoveInput {
            instance_id: id.clone(),
            kind: HeadMoveKind::Redo,
            turn_ids: vec![t3.clone()],
            head_turn_id: Some(t3.clone()),
            new_turn_id: None,
        },
        HeadMoveInput {
            instance_id: id.clone(),
            kind: HeadMoveKind::Edit,
            turn_ids: vec![t2.clone(), t3.clone()],
            head_turn_id: Some(t1.clone()),
            new_turn_id: Some(t4.clone()),
        },
    ];
    for hooks in [&host, &plugin] {
        assert_eq!(*hooks.moves.lock().unwrap(), expected);
        assert_eq!(
            *hooks.turns.lock().unwrap(),
            vec![t1.clone(), t2.clone(), t3.clone(), t4.clone()]
        );
    }
    rt.shutdown().await;
}
