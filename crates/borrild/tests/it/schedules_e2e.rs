use crate::peer::{Daemon, says};
use borril_kernel::{StopReason, TokenUsage};
use borril_providers::{ProviderEvent, ScriptedProvider};
use borril_runtime::{BorrilRuntime, OutputHygiene, SqliteStore};
use borrild::wire::{WireFrame, read_frame, write_frame};
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::Duration;
use tokio::net::UnixStream;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

async fn send_rpc(
    writer: &mut tokio::net::unix::OwnedWriteHalf,
    reader: &mut tokio::net::unix::OwnedReadHalf,
    id: u64,
    method: &str,
    params: Value,
) -> Result<Value, borrild::wire::RpcError> {
    write_frame(writer, WireFrame::request(json!(id), method, params))
        .await
        .expect("write_frame");
    loop {
        match read_frame(reader).await.expect("read_frame") {
            WireFrame::Response { id: rid, result } if rid == json!(id) => return result,
            WireFrame::Notification { .. } => {}
            other => panic!("unexpected frame while waiting for rpc id={id}: {other:?}"),
        }
    }
}

#[tokio::test]
async fn schedule_wire_methods_create_list_cancel_and_fire() {
    let store = Arc::new(SqliteStore::open_in_memory().unwrap());
    let provider = Arc::new(ScriptedProvider::new(
        "scripted",
        vec![vec![
            ProviderEvent::TextDelta("followed up".into()),
            ProviderEvent::Completed {
                stop_reason: StopReason::EndTurn,
                usage: TokenUsage::default(),
            },
        ]],
    ));
    let rt = BorrilRuntime::new(store, OutputHygiene::default());
    rt.register_provider(provider.clone()).await;

    let sock = std::env::temp_dir().join(format!("borrild_sched_{}.sock", Uuid::new_v4().simple()));
    let shutdown = CancellationToken::new();
    let daemon = tokio::spawn({
        let sock = sock.clone();
        let shutdown = shutdown.clone();
        async move { borrild::run_daemon(rt, &sock, shutdown).await.unwrap() }
    });
    for _ in 0..80 {
        if sock.exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    let (mut r, mut w) = UnixStream::connect(&sock).await.unwrap().into_split();
    let mut next_id = 0u64;
    let mut call = |method: &'static str, params: Value| {
        next_id += 1;
        (next_id, method, params)
    };

    let (id, m, p) = call(
        "host.hello",
        json!({ "protocol_version": "0.15", "host_id": "sched-host", "role": "host" }),
    );
    let hello = send_rpc(&mut w, &mut r, id, m, p).await.unwrap();
    assert_eq!(hello["protocol_version"], "0.15");
    assert_eq!(hello["capabilities"]["schedules"], true);

    let (id, m, p) = call(
        "template.upsert",
        json!({ "id": "pinger", "model": "scripted/m1", "time": { "scheduling": true } }),
    );
    send_rpc(&mut w, &mut r, id, m, p).await.unwrap();

    let (id, m, p) = call(
        "schedule.create",
        json!({ "template_id": "pinger", "key": "u1", "every_ms": 3_600_000, "message": "hourly" }),
    );
    let hourly = send_rpc(&mut w, &mut r, id, m, p).await.unwrap();
    let hourly_id = hourly["schedule_id"].as_str().unwrap().to_string();
    assert_eq!(hourly["schedule"]["kind"], "every");
    assert_eq!(hourly["schedule"]["created_by"], "host");
    assert_eq!(hourly["schedule"]["port_id"], "chat");
    assert_eq!(
        hourly["schedule"]["message"],
        json!({ "message": "hourly" })
    );

    let (id, m, p) = call(
        "schedule.create",
        json!({ "template_id": "pinger", "key": "u1", "delay_ms": 50, "message": "follow up" }),
    );
    let soon = send_rpc(&mut w, &mut r, id, m, p).await.unwrap();
    assert!(soon["next_fire_at_ms"].as_u64().unwrap() > 0);
    assert_eq!(soon["schedule"]["kind"], "once");

    let (id, m, p) = call(
        "schedule.cancel",
        json!({ "template_id": "pinger", "key": "u1", "schedule_id": hourly_id }),
    );
    let cancelled = send_rpc(&mut w, &mut r, id, m, p).await.unwrap();
    assert_eq!(cancelled["cancelled"], true);
    let (id, m, p) = call(
        "schedule.cancel",
        json!({ "template_id": "pinger", "key": "u1", "schedule_id": hourly_id }),
    );
    let again = send_rpc(&mut w, &mut r, id, m, p).await.unwrap();
    assert_eq!(again["cancelled"], false);

    for bad in [
        json!({ "template_id": "pinger", "key": "u1", "message": "when?" }),
        json!({ "template_id": "pinger", "key": "u1", "at_ms": 1, "delay_ms": 1, "message": "x" }),
        json!({ "template_id": "pinger", "key": "u1", "every_ms": 10, "message": "x" }),
        json!({ "template_id": "missing", "key": "u1", "delay_ms": 10, "message": "x" }),
        json!({ "template_id": "pinger", "key": "u1", "at_ms": u64::MAX, "message": "x" }),
        json!({ "template_id": "pinger", "key": "u1", "delay_ms": u64::MAX, "message": "x" }),
    ] {
        let (id, m, p) = call("schedule.create", bad.clone());
        assert!(send_rpc(&mut w, &mut r, id, m, p).await.is_err(), "{bad}");
    }

    let mut finished = false;
    for _ in 0..100 {
        let (id, m, p) = call(
            "instance.events_since",
            json!({ "instance_id": "pinger:u1", "after_seq": 0 }),
        );
        let events = send_rpc(&mut w, &mut r, id, m, p).await.unwrap();
        if events["events"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["event"].get("TurnFinished").is_some())
        {
            finished = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        finished,
        "the scheduled turn should run within a few sweeps"
    );

    let (id, m, p) = call(
        "schedule.list",
        json!({ "template_id": "pinger", "key": "u1" }),
    );
    let listed = send_rpc(&mut w, &mut r, id, m, p).await.unwrap();
    assert_eq!(listed["schedules"], json!([]));

    let requests = provider.seen_requests();
    assert_eq!(requests.len(), 1);
    let tools: Vec<&str> = requests[0]
        .layer1_direct_tools
        .iter()
        .map(|t| t.name.as_str())
        .collect();
    assert!(tools.contains(&"schedule_wakeup"));
    assert!(tools.contains(&"cancel_schedule"));

    shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(5), daemon).await;
}

#[tokio::test]
async fn a_client_cannot_take_the_message_key_of_a_firing_to_come() {
    let daemon = Daemon::start(vec![says("ok"), says("ok")]).await;
    let host = daemon.peer("host").await;
    host.call(
        "template.upsert",
        json!({"id": "shop", "model": "scripted/m", "time": {"scheduling": true}}),
    )
    .await;
    let client = daemon.peer("client").await;
    client
        .call(
            "instance.subscribe",
            json!({"instance_id": "shop:ana", "after_seq": 0}),
        )
        .await;
    let schedule = host
        .call(
            "schedule.create",
            json!({"template_id": "shop", "key": "ana", "delay_ms": 500, "message": "remind me"}),
        )
        .await;
    let schedule_id = schedule["schedule_id"].as_str().unwrap();
    let mut answers = Vec::new();
    for key in [
        format!("sched:{schedule_id}:1"),
        "proactive:shop:ana:1".to_string(),
    ] {
        let message = json!({
            "instance_id": "shop:ana", "payload": {"message": "mine"}, "idempotency_key": key,
        });
        answers.push(client.try_call("instance.dispatch", message).await);
    }
    client
        .until("the end of the scheduled turn", |method, params| {
            method == "turn.completed"
                && params["turn_id"]
                    .as_str()
                    .is_some_and(borril_runtime::is_scheduled_turn)
        })
        .await;
    for answer in answers {
        let refused = answer.unwrap_err();
        assert_eq!(refused.code, -32002);
        assert!(refused.message.contains("idempotency_key"), "{refused:?}");
    }
}
