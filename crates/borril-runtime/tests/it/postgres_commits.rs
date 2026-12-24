use crate::pg_support::PgSchema;
use borril_kernel::{FrameEntryKind, HostEvent, TurnOutcome};
use borril_providers::ScriptedProvider;
use borril_runtime::prelude::*;
use borril_runtime::{BorrilStore, PostgresOptions, PostgresStore};
use serde_json::json;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

/// A connection to PostgreSQL that breaks after the server ran a chosen `COMMIT`, before its
/// answer arrives.
#[derive(Default)]
struct Cut {
    commits_left: AtomicUsize,
}

impl Cut {
    fn after(&self, commits: usize) {
        self.commits_left.store(commits, Ordering::SeqCst);
    }

    fn pending(&self) -> bool {
        self.commits_left.load(Ordering::SeqCst) > 0
    }

    fn at_commit(&self) -> bool {
        self.commits_left
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |left| {
                left.checked_sub(1)
            })
            == Ok(1)
    }
}

async fn proxy(server: String) -> (String, Arc<Cut>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap().to_string();
    let cut = Arc::new(Cut::default());
    let shared = cut.clone();
    tokio::spawn(async move {
        while let Ok((client, _)) = listener.accept().await {
            let server = TcpStream::connect(&server).await.unwrap();
            client.set_nodelay(true).unwrap();
            server.set_nodelay(true).unwrap();
            tokio::spawn(relay(client, server, shared.clone()));
        }
    });
    (address, cut)
}

async fn relay(client: TcpStream, server: TcpStream, cut: Arc<Cut>) {
    let (mut from_client, mut to_client) = client.into_split();
    let (mut from_server, mut to_server) = server.into_split();
    let breaking = Arc::new(AtomicBool::new(false));
    let requests = {
        let breaking = breaking.clone();
        async move {
            let mut pending = Vec::new();
            let mut started = false;
            while from_client.read_buf(&mut pending).await.unwrap_or(0) > 0 {
                while let Some(message) = next_message(&mut pending, started) {
                    started = true;
                    if message.first() == Some(&b'Q')
                        && message.ends_with(b"COMMIT\0")
                        && cut.at_commit()
                    {
                        breaking.store(true, Ordering::SeqCst);
                    }
                    if to_server.write_all(&message).await.is_err() {
                        return;
                    }
                }
            }
        }
    };
    let answers = async move {
        let mut chunk = vec![0; 16 * 1024];
        loop {
            let read = from_server.read(&mut chunk).await.unwrap_or(0);
            if read == 0 || breaking.load(Ordering::SeqCst) {
                return;
            }
            if to_client.write_all(&chunk[..read]).await.is_err() {
                return;
            }
        }
    };
    tokio::select! {
        () = requests => {}
        () = answers => {}
    }
}

fn next_message(pending: &mut Vec<u8>, started: bool) -> Option<Vec<u8>> {
    let at = usize::from(started);
    let length = pending.get(at..at + 4)?;
    let length = at + u32::from_be_bytes(length.try_into().unwrap()) as usize;
    (pending.len() >= length).then(|| pending.drain(..length).collect())
}

async fn run_with_a_lost_commit(store: Arc<dyn BorrilStore>, cut: &Cut, commits: usize) {
    let note = tool_fn("write_note", |_: NoArgs, _: ToolCx| async move {
        Ok::<_, ToolError>("wrote it")
    })
    .permission(borril_kernel::Permission::Ask);
    let runtime = BorrilRuntime::builder()
        .store(store.clone())
        .provider(Arc::new(ScriptedProvider::new(
            "scripted",
            vec![
                ScriptedProvider::tool_calls([("write_note", json!({}))]),
                ScriptedProvider::text("noted"),
            ],
        )))
        .agent(
            AgentDef::new("assistant")
                .model("scripted/model")
                .with_tool(note),
        )
        .build()
        .await
        .unwrap();
    let session = runtime.session("assistant", format!("cut-{commits}"));
    cut.after(commits);
    let suspended = session.run("note it").await.unwrap();
    let TurnOutcome::Suspended { interaction, .. } = suspended.outcome else {
        panic!("commit {commits}: {:?}", suspended.outcome);
    };
    let done = session
        .approve(interaction.interaction_id)
        .await
        .unwrap()
        .collect_result()
        .await
        .unwrap();
    assert!(
        matches!(done.outcome, TurnOutcome::Completed { .. }),
        "commit {commits}: {:?}",
        done.outcome
    );
    assert_eq!(done.text, "noted", "commit {commits}");

    let id = session.instance_id();
    let events = runtime.events_since(id, 0, 200).await.unwrap();
    let count = |wanted: fn(&HostEvent) -> bool| {
        events.iter().filter(|record| wanted(&record.event)).count()
    };
    let seen = (
        count(|event| matches!(event, HostEvent::TurnSuspended { .. })),
        count(|event| matches!(event, HostEvent::InteractionAnswered { .. })),
        count(|event| matches!(event, HostEvent::TurnFinished { .. })),
    );
    assert_eq!(seen, (1, 1, 1), "commit {commits}: {events:?}");
    let entries = store.list_frame_entries(id, 0, 100).await.unwrap();
    let messages = entries
        .iter()
        .filter(|entry| matches!(entry.kind, FrameEntryKind::UserInput { .. }))
        .count();
    assert_eq!(messages, 1, "commit {commits}: {entries:?}");
    runtime.shutdown().await;
}

#[derive(serde::Deserialize, JsonSchema)]
struct NoArgs {}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_commit_whose_answer_was_lost_is_applied_once() {
    let Some(url) = crate::pg_support::url() else {
        return;
    };
    let schema = PgSchema::new(&url);
    drop(schema.open().await);
    let (credentials, rest) = url.split_once('@').unwrap();
    let (server, database) = rest.split_once('/').unwrap();
    let (address, cut) = proxy(server.to_string()).await;
    let through_proxy = format!("{credentials}@{address}/{database}?sslmode=disable");

    let mut lost = 0;
    for commits in 1..=60 {
        let store = PostgresStore::connect_with_options(
            &through_proxy,
            PostgresOptions {
                schema: Some(schema.schema.clone()),
                max_connections: 4,
                ..PostgresOptions::default()
            },
        )
        .await
        .unwrap();
        tokio::time::timeout(
            Duration::from_secs(20),
            run_with_a_lost_commit(Arc::new(store), &cut, commits),
        )
        .await
        .unwrap_or_else(|_| panic!("the turn hung after losing commit {commits}"));
        if cut.pending() {
            break;
        }
        lost += 1;
    }
    cut.after(0);
    assert!(lost >= 8, "only {lost} commits were cut");
}
