use crate::peer::{Daemon, Peer, calls, says};
use serde_json::{Value, json};

const SESSION: &str = "shop:ana";

struct Resumed {
    _daemon: Daemon,
    host: Peer,
    turn_id: Value,
    tool: Value,
    client: Peer,
}

async fn resumed_turn() -> Resumed {
    let daemon = Daemon::start(vec![calls("pay", &[json!({})]), says("paid")]).await;
    let host = daemon.host_with_tool("pay", "ask").await;
    let turn = host
        .dispatch(
            SESSION,
            "pay",
            json!({"stream_id": "first", "idempotency_key": "K"}),
        )
        .await;
    let suspended = host.until_turn("turn.suspended", &turn["turn_id"]).await;
    let client = daemon.peer("client").await;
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
    Resumed {
        _daemon: daemon,
        host,
        turn_id: turn["turn_id"].clone(),
        tool,
        client,
    }
}

impl Resumed {
    async fn finish(self) -> Peer {
        self.host
            .answer(self.tool, json!({"kind": "ok", "content": "done"}))
            .await;
        let ended = self
            .client
            .until_turn("turn.completed", &self.turn_id)
            .await;
        assert_eq!(ended["output"], "paid");
        assert_eq!(ended["event_seq"], 3);
        self.client
    }
}

fn stored_types(peer: &Peer) -> Vec<String> {
    peer.notes()
        .into_iter()
        .filter(|(_, params)| params["durable"] == true)
        .map(|(method, _)| method)
        .collect()
}

#[tokio::test]
async fn a_subscription_to_an_answered_turn_goes_on_to_its_end() {
    let turn = resumed_turn().await;
    let subscription = turn
        .client
        .call(
            "instance.subscribe",
            json!({"instance_id": SESSION, "turn_id": turn.turn_id}),
        )
        .await;
    let client = turn.finish().await;
    assert_eq!(
        stored_types(&client),
        ["turn.suspended", "interaction.answered", "turn.completed"]
    );
    let gone = client
        .call(
            "instance.unsubscribe",
            json!({"subscription_id": subscription["subscription_id"]}),
        )
        .await;
    assert_eq!(gone["removed"], true);
}

#[tokio::test]
async fn a_subscription_until_the_end_skips_an_answered_suspension() {
    let turn = resumed_turn().await;
    turn.client
        .call(
            "instance.subscribe",
            json!({"instance_id": SESSION, "turn_id": turn.turn_id, "until_terminal": true}),
        )
        .await;
    let client = turn.finish().await;
    assert_eq!(
        stored_types(&client),
        ["interaction.answered", "turn.completed"]
    );
}

#[tokio::test]
async fn a_subscription_until_the_end_stops_at_an_unanswered_suspension() {
    let daemon = Daemon::start(vec![calls("pay", &[json!({})]), says("paid")]).await;
    let host = daemon.host_with_tool("pay", "ask").await;
    let turn = host
        .dispatch(SESSION, "pay", json!({"stream_id": "first"}))
        .await;
    let suspended = host.until_turn("turn.suspended", &turn["turn_id"]).await;
    let client = daemon.peer("client").await;
    for (stream_id, until_terminal) in [("short", true), ("whole", false)] {
        client
            .call(
                "instance.subscribe",
                json!({
                    "instance_id": SESSION, "turn_id": turn["turn_id"],
                    "stream_id": stream_id, "until_terminal": until_terminal,
                }),
            )
            .await;
        client
            .until("a suspension", |method, params| {
                method == "turn.suspended" && params["stream_id"] == stream_id
            })
            .await;
    }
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
    client.until_turn("turn.completed", &turn["turn_id"]).await;
    let short: Vec<String> = client
        .notes()
        .into_iter()
        .filter(|(_, params)| params["stream_id"] == "short")
        .map(|(method, _)| method)
        .collect();
    assert_eq!(short, ["turn.suspended"]);
}

#[tokio::test]
async fn a_repeated_dispatch_of_an_answered_turn_goes_on_to_its_end() {
    let turn = resumed_turn().await;
    let again = turn
        .client
        .dispatch(
            SESSION,
            "pay",
            json!({"stream_id": "again", "idempotency_key": "K"}),
        )
        .await;
    assert_eq!(again["deduplicated"], true);
    assert_eq!(again["turn_id"], turn.turn_id);
    let client = turn.finish().await;
    assert_eq!(stored_types(&client), ["turn.completed"]);
}
