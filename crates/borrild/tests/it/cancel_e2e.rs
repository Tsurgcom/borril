use crate::peer::{Daemon, calls, says};
use serde_json::json;

const SESSION: &str = "shop:ana";

#[tokio::test]
async fn cancelling_a_queued_turn_leaves_the_running_turns_hook_alone() {
    let daemon = Daemon::start(vec![calls("pay", &[json!({})]), says("paid")]).await;
    let host = daemon.host_with_tool("pay", "allow").await;
    host.call(
        "registry.register_hooks",
        json!({"hooks": ["before_tool"], "timeout_ms": 30_000}),
    )
    .await;
    let running = host
        .dispatch(SESSION, "pay", json!({"stream_id": "one"}))
        .await;
    let (hook, _) = host.callback("host.invoke_hook").await;
    let queued = host.dispatch(SESSION, "again", json!({})).await;

    let reply = host
        .call(
            "instance.cancel",
            json!({"instance_id": SESSION, "turn_id": queued["turn_id"]}),
        )
        .await;
    assert_eq!(reply["cancelled"], true);

    host.answer(hook, json!({"action": "allow"})).await;
    let (tool, _) = host.callback("host.invoke_tool").await;
    host.answer(tool, json!({"kind": "ok", "content": "done"}))
        .await;
    let ended = host.until_turn("turn.completed", &running["turn_id"]).await;
    assert_eq!(ended["output"], "paid");
    assert!(host.noted("host.cancel").is_empty());
}

#[tokio::test]
async fn cancelling_the_running_turn_by_id_cancels_its_hook() {
    let daemon = Daemon::start(vec![calls("pay", &[json!({})]), says("paid")]).await;
    let host = daemon.host_with_tool("pay", "allow").await;
    host.call(
        "registry.register_hooks",
        json!({"hooks": ["before_tool"], "timeout_ms": 30_000}),
    )
    .await;
    let running = host
        .dispatch(SESSION, "pay", json!({"stream_id": "one"}))
        .await;
    host.callback("host.invoke_hook").await;

    let reply = host
        .call(
            "instance.cancel",
            json!({"instance_id": SESSION, "turn_id": running["turn_id"]}),
        )
        .await;
    assert_eq!(reply["cancelled"], true);
    host.until("host.cancel", |method, _| method == "host.cancel")
        .await;
    let ended = host.until_turn("turn.failed", &running["turn_id"]).await;
    assert_eq!(ended["code"], "Cancelled");
}

#[tokio::test]
async fn whoever_follows_a_queued_turn_sees_it_cancelled() {
    let daemon = Daemon::start(vec![
        calls("pay", &[json!({})]),
        says("paid"),
        says("third"),
    ])
    .await;
    let host = daemon.host_with_tool("pay", "allow").await;
    host.dispatch(SESSION, "pay", json!({})).await;
    let (tool, _) = host.callback("host.invoke_tool").await;

    let sender = daemon.peer("client").await;
    let queued = sender
        .dispatch(SESSION, "again", json!({"stream_id": "mine"}))
        .await;
    let subscriber = daemon.peer("client").await;
    subscriber
        .call(
            "instance.subscribe",
            json!({"instance_id": SESSION, "turn_id": queued["turn_id"], "until_terminal": true}),
        )
        .await;

    let reply = host
        .call(
            "instance.cancel",
            json!({"instance_id": SESSION, "turn_id": queued["turn_id"]}),
        )
        .await;
    assert_eq!(reply["cancelled"], true);
    for peer in [&sender, &subscriber] {
        let ended = peer.until_turn("turn.failed", &queued["turn_id"]).await;
        assert_eq!(ended["code"], "Cancelled");
        assert_eq!(ended["durable"], false);
        assert_eq!(ended.get("event_seq"), None);
    }

    let again = host
        .call(
            "instance.cancel",
            json!({"instance_id": SESSION, "turn_id": queued["turn_id"]}),
        )
        .await;
    assert_eq!(again["cancelled"], false);

    let third = sender
        .dispatch(SESSION, "third", json!({"stream_id": "next"}))
        .await;
    host.answer(tool, json!({"kind": "ok", "content": "done"}))
        .await;
    let ended = sender.until_turn("turn.completed", &third["turn_id"]).await;
    assert_eq!(ended["output"], "third");
    assert_eq!(sender.noted("turn.failed").len(), 1);
}
