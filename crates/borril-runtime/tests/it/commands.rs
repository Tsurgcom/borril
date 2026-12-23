use borril_kernel::{
    BudgetPolicy, FrameEntry, HeadMoveRefusal, InstanceId, ProactiveSettings, SkillSummary,
    TimeSettings,
};
use borril_providers::{ProviderEvent, ScriptedProvider};
use borril_runtime::prelude::*;
use borril_runtime::{
    BorrilStore, Command, CommandKind, CommandSource, CompactionStatus, ScheduleAt, SessionInput,
    VaultEntry,
};
use std::sync::Arc;
use std::time::Duration;

const GUIDE: &str = "GUIDE-BODY-MARKER";
const STYLE: &str = "STYLE-BODY-MARKER";

fn skill(id: &str, body: &str) -> SkillSummary {
    SkillSummary {
        id: id.into(),
        summary: format!("The {id} skill."),
        body_md: Some(body.into()),
    }
}

#[derive(serde::Deserialize, JsonSchema)]
struct EchoArgs {
    /// What to echo.
    text: String,
}

async fn echo(args: EchoArgs, _cx: ToolCx) -> Result<String, ToolError> {
    Ok(format!("echo: {}", args.text))
}

struct Shortcuts;

impl Plugin for Shortcuts {
    fn name(&self) -> &str {
        "shortcuts"
    }

    fn register(&self, plugin: &mut PluginRegistrar) {
        plugin
            .command(Command::prompt("tldr", "Summarize", "Answer in one line."))
            .command(Command::prompt("model", "Plugin model", "Plugin override."));
    }
}

fn agent() -> AgentDef {
    AgentDef::new("assistant")
        .model("mock/m")
        .available_skill(skill("guide", GUIDE))
        .available_skill(skill("style", STYLE))
        .budget_policy(BudgetPolicy {
            compact_keep_recent_tokens: 50,
            compact_ahead_percent: 0,
            idle_evict_ms: 60_000,
            ..BudgetPolicy::default()
        })
        .plugin("shortcuts")
        .with_tool(tool_fn("shout", echo))
        .command(Command::handler(tool_fn("echo", echo)))
        .command(Command::prompt(
            "review",
            "Review code",
            "Review this for bugs.",
        ))
        .command(Command::template(
            "git:commit",
            "Commit the work",
            "Commit with message $1 then say $ARGUMENTS.",
        ))
        .command(Command::template("plain", "No placeholders", "Tidy up."))
        .command(Command::template(
            "positions",
            "Positional words",
            "[$1][$2][$10][$12][$100][$0] $ARGUMENTS",
        ))
        .disable_command("fork")
        .time(TimeSettings {
            proactive: Some(ProactiveSettings::on_demand("Watch for events.")),
            ..TimeSettings::default()
        })
}

async fn runtime(
    store: Arc<dyn BorrilStore>,
    scripts: Vec<Vec<ProviderEvent>>,
) -> (BorrilRuntime, Arc<ScriptedProvider>) {
    let provider = Arc::new(ScriptedProvider::new("mock", scripts));
    let rt = BorrilRuntime::builder()
        .store(store)
        .provider(provider.clone())
        .plugin(Shortcuts)
        .schedule_sweep_interval(Duration::from_secs(3600))
        .agent(agent())
        .build()
        .await
        .unwrap();
    (rt, provider)
}

fn memory() -> Arc<dyn BorrilStore> {
    Arc::new(SqliteStore::open_in_memory().unwrap())
}

fn text(t: &str) -> Vec<ProviderEvent> {
    ScriptedProvider::text(t)
}

fn conversation(request: &borril_kernel::ProjectedRequest) -> String {
    format!(
        "{:?} {:?}",
        request.compaction_summary, request.layer3_messages
    )
}

fn request(provider: &ScriptedProvider, index: usize) -> String {
    conversation(&provider.seen_requests()[index])
}

async fn frame(rt: &BorrilRuntime, key: &str) -> Vec<FrameEntry> {
    rt.list_frame_entries(&InstanceId::new("assistant", key), 0, 1000)
        .await
        .unwrap()
}

async fn loaded_skills(rt: &BorrilRuntime, key: &str) -> Vec<String> {
    frame(rt, key)
        .await
        .into_iter()
        .filter_map(|e| e.metadata.loaded_skill)
        .collect()
}

async fn turn(session: &Session, line: &str) -> String {
    match session.submit(line).await.unwrap() {
        SessionInput::Turn(t) => t.collect_result().await.unwrap().text,
        SessionInput::Command(c) => panic!("expected a turn, got {c:?}"),
    }
}

#[tokio::test]
async fn the_registry_merges_sources_by_precedence_and_honours_disabled_names() {
    let (rt, _) = runtime(memory(), vec![]).await;
    let commands = rt.commands("assistant").await.unwrap();
    let find = |name: &str| commands.iter().find(|c| c.name == name);
    assert_eq!(find("guide").unwrap().kind, CommandKind::Skill);
    assert_eq!(find("guide").unwrap().source, CommandSource::Skill);
    assert_eq!(find("compact").unwrap().source, CommandSource::Builtin);
    assert_eq!(
        find("compact").unwrap().arg_hint.as_deref(),
        Some("[instructions]")
    );
    assert_eq!(find("exit").unwrap().kind, CommandKind::Ui);
    assert_eq!(find("tldr").unwrap().source, CommandSource::Plugin);
    assert_eq!(find("tldr").unwrap().plugin.as_deref(), Some("shortcuts"));
    assert_eq!(find("model").unwrap().source, CommandSource::Plugin);
    assert_eq!(find("model").unwrap().kind, CommandKind::Prompt);
    assert_eq!(find("echo").unwrap().kind, CommandKind::Handler);
    assert_eq!(
        find("echo").unwrap().args_schema["properties"]["text"]["type"],
        "string"
    );
    assert_eq!(find("review").unwrap().source, CommandSource::Host);
    assert!(find("fork").is_none());
    rt.shutdown().await;
}

#[tokio::test]
async fn prompt_and_skill_commands_chain_and_session_commands_stand_alone() {
    let (rt, provider) = runtime(memory(), vec![text("one"), text("two"), text("path")]).await;
    let session = rt.session("assistant", "chain");
    assert_eq!(
        turn(&session, "/review /guide /style check this").await,
        "one"
    );
    let first = request(&provider, 0);
    assert!(first.contains("Review this for bugs."));
    assert!(first.contains(GUIDE) && first.contains(STYLE));
    assert!(first.contains("check this"));
    assert!(!first.contains("/review"));
    assert_eq!(loaded_skills(&rt, "chain").await, ["guide", "style"]);

    assert_eq!(turn(&session, "/guide again").await, "two");
    let second = request(&provider, 1);
    assert_eq!(second.matches(GUIDE).count(), 1);
    assert_eq!(loaded_skills(&rt, "chain").await, ["guide", "style"]);

    for bad in ["/guide /compact now", "/nope", "/review /echo hi"] {
        let err = session.submit(bad).await.err().expect(bad);
        assert!(matches!(err, RuntimeError::Validation(_)), "{bad}: {err}");
    }
    assert_eq!(provider.seen_requests().len(), 2);
    assert_eq!(turn(&session, "/etc/hosts is a path").await, "path");
    assert!(request(&provider, 2).contains("/etc/hosts is a path"));
    rt.shutdown().await;
}

#[tokio::test]
async fn template_commands_fill_in_the_rest_of_the_line_as_the_message() {
    let (rt, provider) = runtime(memory(), vec![text("one"), text("two"), text("three")]).await;
    let commands = rt.commands("assistant").await.unwrap();
    let commit = commands.iter().find(|c| c.name == "git:commit").unwrap();
    assert_eq!(commit.kind, CommandKind::Prompt);
    assert!(borril_runtime::builtin_command_names().contains(&"compact".to_string()));
    let session = rt.session("assistant", "templates");
    assert_eq!(
        turn(&session, "/git:commit \"fix the bug\" now").await,
        "one"
    );
    let first = request(&provider, 0);
    assert!(
        first.contains("Commit with message fix the bug then say \\\"fix the bug\\\" now."),
        "{first}"
    );
    assert!(!first.contains("git:commit"));
    assert_eq!(turn(&session, "/review /plain carefully").await, "two");
    let second = request(&provider, 1);
    assert!(second.contains("Review this for bugs."));
    assert!(
        second.contains("Tidy up.\\n\\nARGUMENTS: carefully"),
        "{second}"
    );
    assert_eq!(turn(&session, "/plain").await, "three");
    assert_eq!(request(&provider, 2).matches("ARGUMENTS").count(), 1);
    rt.shutdown().await;
}

#[tokio::test]
async fn a_prompt_command_sends_its_attachments_and_a_command_refuses_them() {
    let (rt, provider) = runtime(memory(), vec![text("seen")]).await;
    let session = rt.session("assistant", "attached");
    let note = borril_kernel::ContentPart::Text {
        text: "ATTACHED-NOTE-MARKER".into(),
    };
    let SessionInput::Turn(turn) = session
        .submit_with_attachments("/review this", vec![note.clone()])
        .await
        .unwrap()
    else {
        panic!("/review is a prompt command");
    };
    assert_eq!(turn.collect_result().await.unwrap().text, "seen");
    let first = request(&provider, 0);
    assert!(first.contains("Review this for bugs."), "{first}");
    assert!(first.contains("ATTACHED-NOTE-MARKER"), "{first}");
    assert!(
        session
            .submit_with_attachments("/echo hi", vec![note])
            .await
            .is_err()
    );
    rt.shutdown().await;
}

#[tokio::test]
async fn template_positional_words_past_nine_expand() {
    let (rt, _) = runtime(memory(), vec![]).await;
    let line = "/positions one \"two words\" three four five six seven eight nine ten eleven \"twelve words\"";
    let borril_runtime::ParsedInput::Message { text, .. } =
        rt.parse_input("assistant", line).await.unwrap()
    else {
        panic!("{line} is a template command");
    };
    assert_eq!(
        text,
        "[one][two words][ten][twelve words][][$0] one \"two words\" three four five six seven eight nine ten eleven \"twelve words\""
    );
    rt.shutdown().await;
}

#[tokio::test]
async fn session_and_handler_commands_run_without_a_turn() {
    let (rt, provider) = runtime(memory(), vec![text("hello")]).await;
    let session = rt.session("assistant", "actions");
    assert_eq!(turn(&session, "hi").await, "hello");

    let SessionInput::Command(echoed) = session.submit("/echo round trip").await.unwrap() else {
        panic!("/echo is a handler command");
    };
    assert_eq!(echoed.result, "echo: round trip");
    assert!(!echoed.is_error);

    let SessionInput::Command(compacted) = session.submit("/compact keep names").await.unwrap()
    else {
        panic!("/compact is a session command");
    };
    assert_eq!(compacted.result["status"], "nothing_to_compact");

    let SessionInput::Command(new) = session.submit("/new").await.unwrap() else {
        panic!("/new is a session command");
    };
    let fresh = new.switch_to.unwrap();
    assert!(fresh.starts_with("actions-") && fresh.len() == "actions-".len() + 8);

    let SessionInput::Command(ui) = session.submit("/exit").await.unwrap() else {
        panic!("/exit is a ui command");
    };
    assert_eq!(ui.kind, CommandKind::Ui);

    assert!(session.submit("/delete").await.is_err());
    let deleted = session
        .invoke_command("delete", json!({ "confirm": true }))
        .await
        .unwrap();
    assert!(deleted.switch_to.is_some());
    assert!(rt.inspect(session.instance_id()).await.unwrap().is_none());
    assert_eq!(provider.seen_requests().len(), 1);
    rt.shutdown().await;
}

#[tokio::test]
async fn undo_and_redo_are_session_commands_that_report_what_stays_done() {
    let (rt, provider) = runtime(
        memory(),
        vec![
            ScriptedProvider::tool_calls([("shout", json!({ "text": "loud" }))]),
            text("shouted"),
            text("second"),
            text("after undo"),
        ],
    )
    .await;
    let session = rt.session("assistant", "rewind");
    assert_eq!(turn(&session, "shout please").await, "shouted");
    assert_eq!(turn(&session, "again").await, "second");

    let command = |line: &'static str| {
        let session = session.clone();
        async move {
            match session.submit(line).await {
                Ok(SessionInput::Command(outcome)) => Ok(outcome),
                Ok(SessionInput::Turn(_)) => panic!("{line} is a session command"),
                Err(e) => Err(e),
            }
        }
    };
    let undone = command("/undo 2").await.unwrap();
    assert_eq!(undone.kind, CommandKind::Session);
    assert_eq!(undone.result["turn_ids"].as_array().unwrap().len(), 2);
    let effects = undone.result["side_effects"].as_array().unwrap();
    assert_eq!(effects.len(), 1);
    assert_eq!(effects[0]["kind"], "tool_call");
    assert_eq!(effects[0]["tool_name"], "shout");

    let redone = command("/redo").await.unwrap();
    assert_eq!(redone.result["turn_ids"].as_array().unwrap().len(), 2);
    assert!(matches!(
        command("/redo").await,
        Err(RuntimeError::HeadMoveRefused(
            HeadMoveRefusal::NothingToRedo
        ))
    ));
    assert!(matches!(
        command("/undo 9").await,
        Err(RuntimeError::HeadMoveRefused(
            HeadMoveRefusal::NotEnoughTurns { requested: 9, .. }
        ))
    ));
    assert!(matches!(
        command("/undo two").await,
        Err(RuntimeError::Validation(_))
    ));
    assert!(matches!(
        command("/undo 0").await,
        Err(RuntimeError::Validation(_))
    ));

    command("/undo").await.unwrap();
    assert_eq!(turn(&session, "fresh").await, "after undo");
    let last = conversation(provider.seen_requests().last().unwrap());
    assert!(
        last.contains("shout please") && !last.contains("again"),
        "{last}"
    );
    rt.shutdown().await;
}

#[tokio::test]
async fn clear_starts_a_new_chat_and_keeps_memory_across_a_restart() {
    let path = temp_db();
    let id = InstanceId::new("assistant", "fresh");
    let cleared = |outcome: SessionInput| match outcome {
        SessionInput::Command(outcome) => outcome.result["cleared"].as_bool().unwrap(),
        SessionInput::Turn(_) => panic!("/clear is a session command"),
    };
    {
        let store: Arc<dyn BorrilStore> = Arc::new(SqliteStore::open_file(&path).unwrap());
        let (rt, provider) = runtime(store, vec![text("first"), text("second")]).await;
        let session = rt.session("assistant", "fresh");
        assert!(!cleared(session.submit("/clear").await.unwrap()));
        rt.vault_insert(&VaultEntry {
            id: "mem_clear".into(),
            namespace: format!("vault:{}", id.canonical()),
            category: "fact".into(),
            content: "likes pineapple".into(),
            source_turn_id: "t0".into(),
            confidence: 1.0,
            citation_count: 0,
            last_cited_at_ms: None,
            created_at_ms: 1,
        })
        .await
        .unwrap();
        assert_eq!(turn(&session, "OLD-CHAT-MARKER").await, "first");
        let old = rt.inspect(&id).await.unwrap().unwrap();
        assert_eq!(old.chat_usage.total_calls, 1);
        assert!(old.last_turn_id.is_some());
        assert!(cleared(session.submit("/clear").await.unwrap()));
        let empty = rt.inspect(&id).await.unwrap().unwrap();
        assert_eq!(empty.chat_usage.total_calls, 0);
        assert_eq!(empty.usage_summary.total_calls, 1);
        assert!(!cleared(session.submit("/clear").await.unwrap()));
        assert!(matches!(
            session.submit("/undo").await,
            Err(RuntimeError::HeadMoveRefused(_))
        ));
        assert_eq!(turn(&session, "new chat").await, "second");
        let new = rt.inspect(&id).await.unwrap().unwrap();
        assert_eq!(new.chat_usage.total_calls, 1);
        assert_eq!(new.usage_summary.total_calls, 2);
        assert_ne!(new.last_turn_id, old.last_turn_id);
        assert!(!request(&provider, 1).contains("OLD-CHAT-MARKER"));
        assert!(format!("{:?}", frame(&rt, "fresh").await).contains("OLD-CHAT-MARKER"));
        assert_eq!(rt.vault_recall(&id, "pineapple", 5).await.unwrap().len(), 1);
        rt.shutdown().await;
    }
    let store: Arc<dyn BorrilStore> = Arc::new(SqliteStore::open_file(&path).unwrap());
    let (rt, provider) = runtime(store, vec![text("third")]).await;
    assert_eq!(
        turn(&rt.session("assistant", "fresh"), "back").await,
        "third"
    );
    let seen = request(&provider, 0);
    assert!(
        seen.contains("new chat") && !seen.contains("OLD-CHAT-MARKER"),
        "{seen}"
    );
    rt.shutdown().await;
}

fn large_turns() -> Vec<Vec<ProviderEvent>> {
    vec![
        text("first"),
        text("second"),
        text("SUMMARY"),
        text("third"),
    ]
}

async fn reopen_and_check(path: &std::path::Path, key: &str, needle: &str) {
    let store: Arc<dyn BorrilStore> = Arc::new(SqliteStore::open_file(path).unwrap());
    let (rt, provider) = runtime(store, vec![text("after restart")]).await;
    let session = rt.session("assistant", key);
    assert_eq!(
        session.run("still there?").await.unwrap().text,
        "after restart"
    );
    let last = request(&provider, 0);
    assert_eq!(last.matches(needle).count(), 1, "{last}");
    assert!(last.contains("SUMMARY"));
    rt.shutdown().await;
}

fn temp_db() -> std::path::PathBuf {
    std::env::temp_dir().join(format!("borril-commands-{}.db", uuid_like()))
}

fn uuid_like() -> String {
    format!(
        "{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    )
}

#[tokio::test]
async fn a_loaded_skill_survives_compaction_and_a_restart() {
    let path = temp_db();
    {
        let store: Arc<dyn BorrilStore> = Arc::new(SqliteStore::open_file(&path).unwrap());
        let (rt, _) = runtime(store, large_turns()).await;
        let session = rt.session("assistant", "kept");
        turn(&session, &format!("/guide {}", "alpha ".repeat(300))).await;
        session.run("beta ".repeat(300)).await.unwrap();
        let report = session.compact(None).await.unwrap();
        assert_eq!(report.status, CompactionStatus::Compacted);
        let entries = frame(&rt, "kept").await;
        let carried = entries
            .iter()
            .filter(|e| e.metadata.loaded_skill.as_deref() == Some("guide"))
            .collect::<Vec<_>>();
        assert_eq!(carried.len(), 2);
        assert!(carried[1].seq > report.checkpoint_seq);
        rt.shutdown().await;
    }
    reopen_and_check(&path, "kept", GUIDE).await;
    let _ = std::fs::remove_file(&path);
}

#[tokio::test]
async fn a_skill_the_model_loaded_survives_compaction_and_a_restart() {
    let path = temp_db();
    {
        let store: Arc<dyn BorrilStore> = Arc::new(SqliteStore::open_file(&path).unwrap());
        let (rt, _) = runtime(
            store,
            vec![
                ScriptedProvider::tool_calls([("load_skill", json!({ "skill_id": "style" }))]),
                text("first"),
                text("second"),
                text("SUMMARY"),
            ],
        )
        .await;
        let session = rt.session("assistant", "model");
        session.run("alpha ".repeat(300)).await.unwrap();
        session.run("beta ".repeat(300)).await.unwrap();
        let report = session.compact(None).await.unwrap();
        assert_eq!(report.status, CompactionStatus::Compacted);
        assert_eq!(loaded_skills(&rt, "model").await, ["style"]);
        rt.shutdown().await;
    }
    reopen_and_check(&path, "model", STYLE).await;
    let _ = std::fs::remove_file(&path);
}

async fn assert_not_a_command(rt: &BorrilRuntime, provider: &ScriptedProvider, key: &str) {
    assert!(loaded_skills(rt, key).await.is_empty());
    let info = rt
        .inspect(&InstanceId::new("assistant", key))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(info.checkpoint_seq, 0);
    for r in provider.seen_requests() {
        let r = conversation(&r);
        assert!(!r.contains(GUIDE), "{r}");
    }
}

#[tokio::test]
async fn commands_are_plain_text_outside_an_explicit_submit() {
    let (rt, provider) = runtime(
        memory(),
        vec![
            text("/compact"),
            ScriptedProvider::tool_calls([("shout", json!({ "text": "/guide /compact" }))]),
            text("ok"),
            text("scheduled"),
            text("bus"),
            text(r#"{"act": true, "message": "/guide /compact now"}"#),
            text("acted"),
        ],
    )
    .await;
    let session = rt.session("assistant", "plain");
    assert_eq!(
        session.run("/guide /compact").await.unwrap().text,
        "/compact"
    );
    assert!(request(&provider, 0).contains("/guide /compact"));

    let due = 4_000_000_000_000;
    session
        .schedule_once(ScheduleAt::EpochMs(due), "/guide wake up")
        .await
        .unwrap();
    session.run("/style use the tool").await.unwrap();
    assert_eq!(rt.sweep_schedules_at(due).await, 1);
    for _ in 0..100 {
        if provider.seen_requests().len() >= 4 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(request(&provider, 3).contains("/guide wake up"));

    let other = InstanceId::new("assistant", "sender");
    rt.send_bus_message(
        &other,
        session.instance_id(),
        borril_runtime::DEFAULT_PORT_ID,
        json!({ "message": "/guide /compact from a peer" }),
    )
    .await
    .unwrap();
    for _ in 0..100 {
        if provider.seen_requests().len() >= 5 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(request(&provider, 4).contains("/guide /compact from a peer"));

    let outcome = session
        .check_proactive_with("/guide /compact", true)
        .await
        .unwrap();
    assert!(
        matches!(outcome, borril_runtime::ProactiveOutcome::Acted { .. }),
        "{outcome:?}"
    );
    for _ in 0..100 {
        if provider.seen_requests().len() >= 7 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(request(&provider, 6).contains("/guide /compact now"));
    assert_not_a_command(&rt, &provider, "plain").await;
    rt.shutdown().await;
}

#[tokio::test]
async fn recalled_memory_is_plain_text() {
    let store = memory();
    let provider = Arc::new(ScriptedProvider::new("mock", vec![text("noted")]));
    let rt = BorrilRuntime::builder()
        .store(store)
        .provider(provider.clone())
        .plugin(Shortcuts)
        .schedule_sweep_interval(Duration::from_secs(3600))
        .agent(agent().auto_recall_vault(true))
        .build()
        .await
        .unwrap();
    let id = InstanceId::new("assistant", "recall");
    rt.vault_insert(&VaultEntry {
        id: "mem_cmd".into(),
        namespace: format!("vault:{}", id.canonical()),
        category: "fact".into(),
        content: "/guide /compact pineapple".into(),
        source_turn_id: "t0".into(),
        confidence: 1.0,
        citation_count: 0,
        last_cited_at_ms: None,
        created_at_ms: 1,
    })
    .await
    .unwrap();
    let session = rt.session("assistant", "recall");
    assert_eq!(turn(&session, "pineapple").await, "noted");
    let seen = format!("{:?}", provider.seen_requests()[0]);
    assert!(seen.contains("/guide /compact pineapple"), "{seen}");
    assert_not_a_command(&rt, &provider, "recall").await;
    rt.shutdown().await;
}

#[tokio::test]
async fn a_subagent_reply_is_plain_text() {
    let provider = Arc::new(ScriptedProvider::new(
        "mock",
        vec![
            ScriptedProvider::tool_calls([(
                "spawn_subagent",
                json!({ "template_id": "helper", "brief": "look around" }),
            )]),
            text("/guide /compact"),
            text("done"),
        ],
    ));
    let rt = BorrilRuntime::builder()
        .store(memory())
        .provider(provider.clone())
        .plugin(Shortcuts)
        .schedule_sweep_interval(Duration::from_secs(3600))
        .agent(agent().subagents(["helper"]))
        .agent(
            AgentDef::new("helper")
                .model("mock/m")
                .instructions("HELPER"),
        )
        .build()
        .await
        .unwrap();
    rt.set_template_permission_mode("assistant", PermissionMode::AllowAll)
        .unwrap();
    let session = rt.session("assistant", "parent");
    assert_eq!(session.run("delegate").await.unwrap().text, "done");
    assert_eq!(provider.seen_requests().len(), 3);
    assert!(request(&provider, 2).contains("/guide /compact"));
    assert_not_a_command(&rt, &provider, "parent").await;
    rt.shutdown().await;
}
