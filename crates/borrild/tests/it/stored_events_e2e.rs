use crate::peer::{Daemon, Peer, calls, says};
use borril_providers::{ProviderError, ProviderEvent};
use serde_json::{Value, json};

const SESSION: &str = "shop:ana";

async fn notebook_host(daemon: &Daemon) -> Peer {
    let host = daemon.peer("host").await;
    host.call(
        "template.upsert",
        json!({"id": "shop", "model": "scripted/m", "notebook": true}),
    )
    .await;
    host
}

fn sends_files(count: usize) -> Vec<Vec<ProviderEvent>> {
    let files: Vec<Value> = (0..count)
        .map(|n| json!({"path": "%/report.md", "caption": n.to_string()}))
        .collect();
    vec![
        calls("write", &[json!({"path": "%/report.md", "content": "hi"})]),
        calls("send_file", &files),
        says("sent"),
    ]
}

fn seqs(events: &[Value]) -> Vec<u64> {
    events
        .iter()
        .map(|event| event["event_seq"].as_u64().unwrap())
        .collect()
}

#[tokio::test]
async fn a_subscriber_gets_a_sent_file_once_as_a_stored_event() {
    let daemon = Daemon::start(sends_files(1)).await;
    let host = notebook_host(&daemon).await;
    let subscriber = daemon.peer("client").await;
    subscriber
        .call("instance.subscribe", json!({"instance_id": SESSION}))
        .await;
    let turn = host
        .dispatch(SESSION, "send it", json!({"stream_id": "mine"}))
        .await;

    for peer in [&subscriber, &host] {
        peer.until_turn("turn.completed", &turn["turn_id"]).await;
        let sent = peer.noted("file.sent");
        assert_eq!(sent.len(), 1, "{sent:?}");
        assert_eq!(sent[0]["durable"], true);
        assert_eq!(sent[0]["filename"], "report.md");
        assert_eq!(sent[0]["turn_id"], turn["turn_id"]);
        let ended = peer.noted("turn.completed");
        assert_eq!(seqs(&[sent[0].clone(), ended[0].clone()]), [1, 2]);
    }
    let stored = host.stored(SESSION).await;
    assert_eq!(stored[0]["type"], "file.sent");
    assert_eq!(
        stored[0]["data"]["artifact_id"],
        subscriber.noted("file.sent")[0]["artifact_id"]
    );
}

#[tokio::test]
async fn an_ending_after_many_sent_files_keeps_its_stored_seq() {
    let daemon = Daemon::start(sends_files(40)).await;
    let host = notebook_host(&daemon).await;
    let turn = host
        .dispatch(SESSION, "send them", json!({"stream_id": "mine"}))
        .await;
    let ended = host.until_turn("turn.completed", &turn["turn_id"]).await;
    assert_eq!(ended["durable"], true);
    assert_eq!(ended["event_seq"], 41);
    assert_eq!(
        seqs(&host.noted("file.sent")),
        (1..=40).collect::<Vec<u64>>()
    );
}

#[tokio::test]
async fn a_subscriber_gets_a_failed_proactive_check_once_as_a_stored_event() {
    let daemon = Daemon::start(vec![
        says("hello"),
        vec![ProviderEvent::Error(ProviderError::AuthFatal {
            detail: "key revoked".into(),
        })],
        says("bye"),
    ])
    .await;
    let host = daemon.peer("host").await;
    host.call(
        "template.upsert",
        json!({
            "id": "shop", "model": "scripted/m",
            "time": {"proactive": {"every_ms": 3_600_000, "instructions": "Check in."}},
        }),
    )
    .await;
    let subscriber = daemon.peer("client").await;
    subscriber
        .call("instance.subscribe", json!({"instance_id": SESSION}))
        .await;
    let first = host.dispatch(SESSION, "hi", json!({})).await;
    subscriber
        .until_turn("turn.completed", &first["turn_id"])
        .await;
    let check = host
        .call(
            "proactive.check",
            json!({"template_id": "shop", "key": "ana", "force": true}),
        )
        .await;
    assert_eq!(check["outcome"], "failed", "{check}");
    let last = host.dispatch(SESSION, "bye", json!({})).await;
    subscriber
        .until_turn("turn.completed", &last["turn_id"])
        .await;

    let failed = subscriber.noted("proactive_check.failed");
    assert_eq!(failed.len(), 1, "{failed:?}");
    assert_eq!(failed[0]["durable"], true);
    assert_eq!(failed[0]["event_seq"], 2);
}

#[tokio::test]
async fn live_events_of_a_turn_that_waits_twice_carry_their_own_seqs() {
    let daemon = Daemon::start(vec![
        calls("pay", &[json!({"n": 1})]),
        calls("pay", &[json!({"n": 2})]),
        says("paid"),
    ])
    .await;
    let host = daemon.host_with_tool("pay", "ask").await;
    let subscriber = daemon.peer("client").await;
    subscriber
        .call("instance.subscribe", json!({"instance_id": SESSION}))
        .await;
    let turn = host.dispatch(SESSION, "pay twice", json!({})).await;
    for waits in 1..=2 {
        let suspended = subscriber
            .until("a suspension", |method, params| {
                method == "turn.suspended" && params["event_seq"] == json!(waits * 2 - 1)
            })
            .await;
        host.call(
            "instance.resume",
            json!({
                "instance_id": SESSION,
                "interaction_id": suspended["interaction"]["interaction_id"],
                "decision": {"kind": "approve"},
            }),
        )
        .await;
        let (tool, _) = host.callback("host.invoke_tool").await;
        host.answer(tool, json!({"kind": "ok", "content": "done"}))
            .await;
    }
    subscriber
        .until_turn("turn.completed", &turn["turn_id"])
        .await;
    let stored: Vec<(String, u64)> = subscriber
        .notes()
        .into_iter()
        .filter(|(_, params)| params["durable"] == true)
        .map(|(method, params)| (method, params["event_seq"].as_u64().unwrap()))
        .collect();
    let expected = [
        ("turn.suspended", 1),
        ("interaction.answered", 2),
        ("turn.suspended", 3),
        ("interaction.answered", 4),
        ("turn.completed", 5),
    ];
    assert_eq!(stored, expected.map(|(m, seq)| (m.to_string(), seq)));
}
