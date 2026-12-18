/* WARNING: Script requires that SQLITE_DBCONFIG_DEFENSIVE be disabled */
PRAGMA foreign_keys=OFF;
BEGIN TRANSACTION;
CREATE TABLE instances (
    instance_id             TEXT PRIMARY KEY,
    template_id             TEXT NOT NULL,
    lifecycle               TEXT NOT NULL,
    fence                   INTEGER NOT NULL DEFAULT 0,
    owner_boot_id           TEXT,
    lease_expires_at_ms     INTEGER,
    history_version         INTEGER NOT NULL DEFAULT 0,
    checkpoint_seq          INTEGER NOT NULL DEFAULT 0,
    compaction_summary      TEXT,
    next_frame_seq          INTEGER NOT NULL DEFAULT 1,
    next_event_seq          INTEGER NOT NULL DEFAULT 1,
    host_truth_baseline     TEXT NOT NULL DEFAULT '{}',
    core_profile_json       TEXT NOT NULL DEFAULT '{}',
    core_profile_baseline_json TEXT,
    thinking_floor_seq      INTEGER NOT NULL DEFAULT 0,
    suspended_state_json    TEXT,
    last_active_at_ms       INTEGER NOT NULL,
    idle_compaction_due_at_ms     INTEGER,
    idle_compaction_cache_expires_at_ms INTEGER,
    idle_compaction_port_id       TEXT,
    idle_compaction_use_fallback  INTEGER NOT NULL DEFAULT 0,
    timezone                TEXT,
    last_message_at_ms      INTEGER,
    permission_mode         TEXT,
    model_override          TEXT,
    updated_at_ms           INTEGER NOT NULL
);
INSERT INTO instances VALUES('assistant:alice','assistant','suspended',4,NULL,NULL,10,2,'SUMMARY: alice talked about alpha and beta.',11,6,'{}','{"slots":{}}','{"slots":{}}',4,'{"turn_id":"turn_1616fba9faa04efcb00562f2a5be89d5","port_id":"ask","interaction":{"interaction_id":"approve_w1","kind":"tool_approval","prompt":"Approve tool ''write_note''?","payload":{"args":{"text":"remember the milk"},"call_id":"w1","tool_name":"write_note"},"on_steer":"Keep"},"resume_point":{"ToolBatch":{"batch_id":2,"interaction_id":"approve_w1","call_id":"w1"}},"batch_slots":[{"AwaitingResume":{"call":{"call_id":"w1","tool_name":"write_note","args":{"text":"remember the milk"},"approved":false},"interaction":{"interaction_id":"approve_w1","kind":"tool_approval","prompt":"Approve tool ''write_note''?","payload":{"args":{"text":"remember the milk"},"call_id":"w1","tool_name":"write_note"},"on_steer":"Keep"}}}],"step_index":1,"usage":{"input_tokens":2000,"cached_read_tokens":0,"cache_write_tokens":0,"output_tokens":200,"reasoning_tokens":0},"sender":"Host","guardrails":{"config":{"failure_warn_threshold":2,"failure_refuse_threshold":4,"replay_warn_threshold":2,"replay_halt_threshold":4,"cycle_window_len":32,"stub_repeat_min_bytes":512},"exact_failure_streaks":{},"replay_streak":null,"seen_exact_results":{},"recent_calls":[]},"using_fallback":false,"pending_profile_patches":[],"pending_advisories":[],"gate_retries":0,"truncation_retries":0,"compactions_this_turn":0,"overflow_compacted_this_turn":false,"compaction_stalled":false,"stream_gen":1,"pending_steers":[],"time_used_ms":1,"tree_spent_microdollars":9000}',1797604016821,NULL,NULL,NULL,0,NULL,1797604016820,NULL,NULL,1797604016821);
INSERT INTO instances VALUES('helper:sub_bdec759f611c70c3c256d0142dddecc0','helper','hibernated',2,NULL,NULL,3,0,NULL,4,2,'{}','{"slots":{}}','{"slots":{}}',0,NULL,1797604016818,NULL,NULL,NULL,0,NULL,1797604016817,NULL,NULL,1797604016818);
INSERT INTO instances VALUES('assistant:bob','assistant','hibernated',2,NULL,NULL,2,0,NULL,3,2,'{}','{"slots":{}}','{"slots":{}}',0,NULL,1797604016829,NULL,NULL,NULL,0,NULL,1797604016827,NULL,NULL,1797604017131);
INSERT INTO instances VALUES('busy:carol','busy','active',1,'e072cc80-3f7b-4364-b716-785c484a714d',1797604018136,2,0,NULL,3,1,'{}','{}',NULL,0,NULL,1797604017138,NULL,NULL,NULL,0,NULL,1797604017136,NULL,NULL,1797604017138);
CREATE TABLE frame_entries (
    instance_id          TEXT NOT NULL REFERENCES instances(instance_id) ON DELETE CASCADE,
    seq                  INTEGER NOT NULL,
    turn_id              TEXT NOT NULL,
    kind_json            TEXT NOT NULL,
    metadata_json        TEXT NOT NULL DEFAULT '{}',
    created_at_ms        INTEGER NOT NULL,
    PRIMARY KEY (instance_id, seq)
);
INSERT INTO frame_entries VALUES('assistant:alice',1,'turn_44d1181f15ef48f2bb4055fffb8ee65b','{"UserInput":{"port_id":"ask","payload":{"message":"alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha "},"attachments":[]}}','{"interrupted":false,"is_gate_feedback":false,"is_steer":false,"timestamp_ms":1797604016805,"stamp":"[2026-12-18 Fri 14:26 +00:00 UTC]"}',1797604016807);
INSERT INTO frame_entries VALUES('assistant:alice',2,'turn_44d1181f15ef48f2bb4055fffb8ee65b','{"AssistantText":{"text":"first","reasoning_blocks":[]}}','{"interrupted":false,"is_gate_feedback":false,"is_steer":false,"timestamp_ms":null}',1797604016808);
INSERT INTO frame_entries VALUES('assistant:alice',3,'turn_92a31cc49ad24a9aaa25ce6d03113142','{"UserInput":{"port_id":"ask","payload":{"message":"beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta "},"attachments":[]}}','{"interrupted":false,"is_gate_feedback":false,"is_steer":false,"timestamp_ms":1797604016809,"stamp":"[2026-12-18 Fri 14:26 +00:00 UTC]","previous_message_at_ms":1797604016805}',1797604016810);
INSERT INTO frame_entries VALUES('assistant:alice',4,'turn_92a31cc49ad24a9aaa25ce6d03113142','{"AssistantText":{"text":"second","reasoning_blocks":[]}}','{"interrupted":false,"is_gate_feedback":false,"is_steer":false,"timestamp_ms":null}',1797604016810);
INSERT INTO frame_entries VALUES('assistant:alice',5,'turn_f88b97f712ff474f839a54372c5ad818','{"UserInput":{"port_id":"ask","payload":{"message":"ask the helper"},"attachments":[]}}','{"interrupted":false,"is_gate_feedback":false,"is_steer":false,"timestamp_ms":1797604016811,"stamp":"[2026-12-18 Fri 14:26 +00:00 UTC]","previous_message_at_ms":1797604016809}',1797604016812);
INSERT INTO frame_entries VALUES('assistant:alice',6,'turn_f88b97f712ff474f839a54372c5ad818','{"AssistantToolCalls":{"text":null,"calls":[{"call_id":"c_spawn","tool_name":"spawn_subagent","args":{"brief":"look it up","template_id":"helper"},"approved":false}],"reasoning_blocks":[]}}','{"interrupted":false,"is_gate_feedback":false,"is_steer":false,"timestamp_ms":null}',1797604016813);
INSERT INTO frame_entries VALUES('helper:sub_bdec759f611c70c3c256d0142dddecc0',1,'sub_bdec759f611c70c3c256d0142dddecc0.1','{"EpochContext":{"checkpoint_seq":0,"text":"Recorded when this part of the conversation began, and not updated since.\nDate: 2026-12-18, a Friday, in the time zone UTC (UTC+00:00)."}}','{"interrupted":false,"is_gate_feedback":false,"is_steer":false,"timestamp_ms":1797604016817}',1797604016817);
INSERT INTO frame_entries VALUES('helper:sub_bdec759f611c70c3c256d0142dddecc0',2,'sub_bdec759f611c70c3c256d0142dddecc0.1','{"UserInput":{"port_id":"ask","payload":"look it up","attachments":[]}}','{"interrupted":false,"is_gate_feedback":false,"is_steer":false,"timestamp_ms":1797604016817,"origin":"parent"}',1797604016817);
INSERT INTO frame_entries VALUES('helper:sub_bdec759f611c70c3c256d0142dddecc0',3,'sub_bdec759f611c70c3c256d0142dddecc0.1','{"AssistantText":{"text":"helper done","reasoning_blocks":[]}}','{"interrupted":false,"is_gate_feedback":false,"is_steer":false,"timestamp_ms":null}',1797604016818);
INSERT INTO frame_entries VALUES('assistant:alice',7,'turn_f88b97f712ff474f839a54372c5ad818','{"ToolResult":{"call_id":"c_spawn","tool_name":"spawn_subagent","content":{"outcome":{"Completed":{"output":"helper done","usage":{"cache_write_tokens":0,"cached_read_tokens":0,"input_tokens":1000,"output_tokens":100,"reasoning_tokens":0}}},"status":"completed","subagent_id":"sub_bdec759f611c70c3c256d0142dddecc0","template_id":"helper"},"is_error":false,"trust":"UntrustedExternal","denial_source":null,"raw_byte_len":264}}','{"interrupted":false,"is_gate_feedback":false,"is_steer":false,"timestamp_ms":null}',1797604016819);
INSERT INTO frame_entries VALUES('assistant:alice',8,'turn_f88b97f712ff474f839a54372c5ad818','{"AssistantText":{"text":"delegated","reasoning_blocks":[]}}','{"interrupted":false,"is_gate_feedback":false,"is_steer":false,"timestamp_ms":null}',1797604016819);
INSERT INTO frame_entries VALUES('assistant:alice',9,'turn_1616fba9faa04efcb00562f2a5be89d5','{"UserInput":{"port_id":"ask","payload":{"message":"note the milk"},"attachments":[]}}','{"interrupted":false,"is_gate_feedback":false,"is_steer":false,"timestamp_ms":1797604016820,"stamp":"[2026-12-18 Fri 14:26 +00:00 UTC]","previous_message_at_ms":1797604016811}',1797604016821);
INSERT INTO frame_entries VALUES('assistant:alice',10,'turn_1616fba9faa04efcb00562f2a5be89d5','{"AssistantToolCalls":{"text":null,"calls":[{"call_id":"w1","tool_name":"write_note","args":{"text":"remember the milk"},"approved":false}],"reasoning_blocks":[]}}','{"interrupted":false,"is_gate_feedback":false,"is_steer":false,"timestamp_ms":null}',1797604016821);
INSERT INTO frame_entries VALUES('assistant:bob',1,'turn_fda7ed630c854aa08f25eae05257d01f','{"UserInput":{"port_id":"ask","payload":{"message":"hello again"},"attachments":[]}}','{"interrupted":false,"is_gate_feedback":false,"is_steer":false,"timestamp_ms":1797604016827,"stamp":"[2026-12-18 Fri 14:26 +00:00 UTC]"}',1797604016827);
INSERT INTO frame_entries VALUES('assistant:bob',2,'turn_fda7ed630c854aa08f25eae05257d01f','{"AssistantText":{"text":"bob two","reasoning_blocks":[]}}','{"interrupted":false,"is_gate_feedback":false,"is_steer":false,"timestamp_ms":null}',1797604016829);
INSERT INTO frame_entries VALUES('busy:carol',1,'turn_00b6d34752c44f3a9bae6b9c492d5d2e','{"UserInput":{"port_id":"ask","payload":{"message":"go"},"attachments":[]}}','{"interrupted":false,"is_gate_feedback":false,"is_steer":false,"timestamp_ms":1797604017136,"stamp":"[2026-12-18 Fri 14:26 +00:00 UTC]"}',1797604017137);
INSERT INTO frame_entries VALUES('busy:carol',2,'turn_00b6d34752c44f3a9bae6b9c492d5d2e','{"AssistantToolCalls":{"text":null,"calls":[{"call_id":"p1","tool_name":"pause","args":{},"approved":false}],"reasoning_blocks":[]}}','{"interrupted":false,"is_gate_feedback":false,"is_steer":false,"timestamp_ms":null}',1797604017138);
CREATE TABLE mailbox (
    id              INTEGER PRIMARY KEY AUTOINCREMENT,
    instance_id     TEXT NOT NULL,
    turn_id         TEXT NOT NULL DEFAULT '',
    idempotency_key TEXT,
    envelope_json   TEXT NOT NULL,
    status          TEXT NOT NULL DEFAULT 'queued',
    attempts        INTEGER NOT NULL DEFAULT 0,
    max_attempts    INTEGER NOT NULL DEFAULT 5,
    tool_intent_recorded INTEGER NOT NULL DEFAULT 0,
    turn_started_at_ms INTEGER,
    created_at_ms   INTEGER NOT NULL
);
INSERT INTO mailbox VALUES(1,'assistant:alice','turn_44d1181f15ef48f2bb4055fffb8ee65b',NULL,'{"turn_id":"turn_44d1181f15ef48f2bb4055fffb8ee65b","port_id":"ask","sender":"Host","payload":{"message":"alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha "},"attachments":[],"host_truth":null,"timestamp_ms":1797604016805,"provenance":{"wake":false}}','done',0,5,0,1797604016807,1797604016805);
INSERT INTO mailbox VALUES(2,'assistant:alice','turn_92a31cc49ad24a9aaa25ce6d03113142',NULL,'{"turn_id":"turn_92a31cc49ad24a9aaa25ce6d03113142","port_id":"ask","sender":"Host","payload":{"message":"beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta "},"attachments":[],"host_truth":null,"timestamp_ms":1797604016809,"provenance":{"wake":false}}','done',0,5,0,1797604016809,1797604016809);
INSERT INTO mailbox VALUES(3,'assistant:alice','turn_f88b97f712ff474f839a54372c5ad818',NULL,'{"turn_id":"turn_f88b97f712ff474f839a54372c5ad818","port_id":"ask","sender":"Host","payload":{"message":"ask the helper"},"attachments":[],"host_truth":null,"timestamp_ms":1797604016811,"provenance":{"wake":false}}','done',0,5,1,1797604016812,1797604016811);
INSERT INTO mailbox VALUES(4,'assistant:alice','turn_1616fba9faa04efcb00562f2a5be89d5',NULL,'{"turn_id":"turn_1616fba9faa04efcb00562f2a5be89d5","port_id":"ask","sender":"Host","payload":{"message":"note the milk"},"attachments":[],"host_truth":null,"timestamp_ms":1797604016820,"provenance":{"wake":false}}','claimed',0,5,1,1797604016820,1797604016820);
INSERT INTO mailbox VALUES(6,'assistant:bob','turn_fda7ed630c854aa08f25eae05257d01f',NULL,'{"turn_id":"turn_fda7ed630c854aa08f25eae05257d01f","port_id":"ask","sender":"Host","payload":{"message":"hello again"},"attachments":[],"host_truth":null,"timestamp_ms":1797604016827,"provenance":{"wake":false}}','done',0,5,0,1797604016827,1797604016827);
INSERT INTO mailbox VALUES(7,'busy:carol','turn_00b6d34752c44f3a9bae6b9c492d5d2e',NULL,'{"turn_id":"turn_00b6d34752c44f3a9bae6b9c492d5d2e","port_id":"ask","sender":"Host","payload":{"message":"go"},"attachments":[],"host_truth":null,"timestamp_ms":1797604017136,"provenance":{"wake":false}}','claimed',0,5,1,1797604017136,1797604017136);
INSERT INTO mailbox VALUES(8,'busy:carol','turn_c453580be5384a60b347a1274c55f36e',NULL,'{"turn_id":"turn_c453580be5384a60b347a1274c55f36e","port_id":"ask","sender":"Host","payload":{"message":"queued message"},"attachments":[],"host_truth":null,"timestamp_ms":1797604017639,"provenance":{"wake":false}}','queued',0,5,0,NULL,1797604017639);
CREATE TABLE durable_events (
    cursor        INTEGER PRIMARY KEY AUTOINCREMENT,
    instance_id   TEXT NOT NULL,
    event_seq     INTEGER NOT NULL,
    turn_id       TEXT NOT NULL,
    event_json    TEXT NOT NULL,
    created_at_ms INTEGER NOT NULL,
    UNIQUE (instance_id, event_seq)
);
INSERT INTO durable_events VALUES(1,'assistant:alice',1,'turn_44d1181f15ef48f2bb4055fffb8ee65b','{"TurnFinished":{"turn_id":"turn_44d1181f15ef48f2bb4055fffb8ee65b","outcome":{"Completed":{"output":"first","usage":{"input_tokens":1000,"cached_read_tokens":0,"cache_write_tokens":0,"output_tokens":100,"reasoning_tokens":0}}}}}',1797604016809);
INSERT INTO durable_events VALUES(2,'assistant:alice',2,'turn_92a31cc49ad24a9aaa25ce6d03113142','{"TurnFinished":{"turn_id":"turn_92a31cc49ad24a9aaa25ce6d03113142","outcome":{"Completed":{"output":"second","usage":{"input_tokens":1000,"cached_read_tokens":0,"cache_write_tokens":0,"output_tokens":100,"reasoning_tokens":0}}}}}',1797604016811);
INSERT INTO durable_events VALUES(3,'assistant:alice',3,'turn_f88b97f712ff474f839a54372c5ad818','{"TurnSuspended":{"turn_id":"turn_f88b97f712ff474f839a54372c5ad818","interaction":{"interaction_id":"approve_c_spawn","kind":"tool_approval","prompt":"Approve tool ''spawn_subagent''?","payload":{"args":{"brief":"look it up","template_id":"helper"},"call_id":"c_spawn","tool_name":"spawn_subagent"},"on_steer":"Keep"}}}',1797604016813);
INSERT INTO durable_events VALUES(4,'helper:sub_bdec759f611c70c3c256d0142dddecc0',1,'sub_bdec759f611c70c3c256d0142dddecc0.1','{"TurnFinished":{"turn_id":"sub_bdec759f611c70c3c256d0142dddecc0.1","outcome":{"Completed":{"output":"helper done","usage":{"input_tokens":1000,"cached_read_tokens":0,"cache_write_tokens":0,"output_tokens":100,"reasoning_tokens":0}}}}}',1797604016818);
INSERT INTO durable_events VALUES(5,'assistant:alice',4,'turn_f88b97f712ff474f839a54372c5ad818','{"TurnFinished":{"turn_id":"turn_f88b97f712ff474f839a54372c5ad818","outcome":{"Completed":{"output":"delegated","usage":{"input_tokens":3000,"cached_read_tokens":0,"cache_write_tokens":0,"output_tokens":300,"reasoning_tokens":0}}}}}',1797604016820);
INSERT INTO durable_events VALUES(6,'assistant:alice',5,'turn_1616fba9faa04efcb00562f2a5be89d5','{"TurnSuspended":{"turn_id":"turn_1616fba9faa04efcb00562f2a5be89d5","interaction":{"interaction_id":"approve_w1","kind":"tool_approval","prompt":"Approve tool ''write_note''?","payload":{"args":{"text":"remember the milk"},"call_id":"w1","tool_name":"write_note"},"on_steer":"Keep"}}}',1797604016821);
INSERT INTO durable_events VALUES(8,'assistant:bob',1,'turn_fda7ed630c854aa08f25eae05257d01f','{"TurnFinished":{"turn_id":"turn_fda7ed630c854aa08f25eae05257d01f","outcome":{"Completed":{"output":"bob two","usage":{"input_tokens":1000,"cached_read_tokens":0,"cache_write_tokens":0,"output_tokens":100,"reasoning_tokens":0}}}}}',1797604016829);
CREATE TABLE vault_entries (
    id               TEXT PRIMARY KEY,
    namespace        TEXT NOT NULL,
    category         TEXT NOT NULL,
    content          TEXT NOT NULL,
    source_turn_id   TEXT NOT NULL,
    confidence       REAL NOT NULL DEFAULT 1.0,
    citation_count   INTEGER NOT NULL DEFAULT 0,
    last_cited_at_ms INTEGER,
    created_at_ms    INTEGER NOT NULL
);
INSERT INTO vault_entries VALUES('v_alice_milk','vault:assistant:alice','fact','alice likes oat milk','turn_f88b97f712ff474f839a54372c5ad818',0.9,0,NULL,1797604016820);
PRAGMA writable_schema=ON;
INSERT INTO sqlite_schema(type,name,tbl_name,rootpage,sql)VALUES('table','vault_fts','vault_fts',0,'CREATE VIRTUAL TABLE vault_fts USING fts5(
    content,
    content=''vault_entries'',
    content_rowid=''rowid'',
    tokenize=''porter unicode61''
)');
CREATE TABLE IF NOT EXISTS 'vault_fts_data'(id INTEGER PRIMARY KEY, block BLOB);
INSERT INTO vault_fts_data VALUES(1,x'0104');
INSERT INTO vault_fts_data VALUES(10,x'000000000101010001010101');
INSERT INTO vault_fts_data VALUES(137438953473,x'000000270530616c696301020201046c696b6501020301046d696c6b01020501036f617401020404090909');
CREATE TABLE IF NOT EXISTS 'vault_fts_idx'(segid, term, pgno, PRIMARY KEY(segid, term)) WITHOUT ROWID;
INSERT INTO vault_fts_idx VALUES(1,x'',2);
CREATE TABLE IF NOT EXISTS 'vault_fts_docsize'(id INTEGER PRIMARY KEY, sz BLOB);
INSERT INTO vault_fts_docsize VALUES(1,x'04');
CREATE TABLE IF NOT EXISTS 'vault_fts_config'(k PRIMARY KEY, v) WITHOUT ROWID;
INSERT INTO vault_fts_config VALUES('version',4);
CREATE TABLE artifacts (
    artifact_id   TEXT PRIMARY KEY,
    instance_id   TEXT NOT NULL,
    turn_id       TEXT NOT NULL,
    bookmark_key  TEXT,
    content_type  TEXT NOT NULL,
    byte_len      INTEGER NOT NULL,
    sha256        TEXT NOT NULL,
    content       TEXT NOT NULL,
    created_at_ms INTEGER NOT NULL,
    trusted       INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE traces (
    id                 INTEGER PRIMARY KEY AUTOINCREMENT,
    instance_id        TEXT NOT NULL,
    turn_id            TEXT NOT NULL,
    root_turn_id       TEXT NOT NULL,
    step_index         INTEGER NOT NULL,
    event_type         TEXT NOT NULL,
    provider           TEXT,
    model              TEXT,
    tokens_in          INTEGER NOT NULL DEFAULT 0,
    tokens_cached      INTEGER NOT NULL DEFAULT 0,
    tokens_cache_write INTEGER NOT NULL DEFAULT 0,
    tokens_out         INTEGER NOT NULL DEFAULT 0,
    tokens_reasoning   INTEGER NOT NULL DEFAULT 0,
    cost_microdollars  INTEGER NOT NULL DEFAULT 0,
    latency_ms         INTEGER NOT NULL DEFAULT 0,
    payload_json       TEXT NOT NULL,
    created_at_ms      INTEGER NOT NULL
);
INSERT INTO traces VALUES(1,'assistant:alice','turn_44d1181f15ef48f2bb4055fffb8ee65b','turn_44d1181f15ef48f2bb4055fffb8ee65b',1,'model_call','pa','m1',1000,0,0,100,0,4500,0,'{"cache_savings_usd":0.0,"cost_usd":0.0045000000000000005,"depth":0,"pricing_known":true,"stop_reason":"EndTurn","tool_calls":0,"tool_calls_detail":[]}',1797604016808);
INSERT INTO traces VALUES(2,'assistant:alice','turn_92a31cc49ad24a9aaa25ce6d03113142','turn_92a31cc49ad24a9aaa25ce6d03113142',1,'model_call','pa','m1',1000,0,0,100,0,4500,0,'{"cache_savings_usd":0.0,"cost_usd":0.0045000000000000005,"depth":0,"pricing_known":true,"stop_reason":"EndTurn","tool_calls":0,"tool_calls_detail":[]}',1797604016810);
INSERT INTO traces VALUES(3,'assistant:alice','','',0,'compaction_call','pa','m1',1000,0,0,100,0,4500,0,'{"cost_usd":0.0045000000000000005,"fallback_digest":false,"pricing_known":true}',1797604016811);
INSERT INTO traces VALUES(4,'assistant:alice','turn_f88b97f712ff474f839a54372c5ad818','turn_f88b97f712ff474f839a54372c5ad818',1,'model_call','pa','m1',2000,0,0,200,0,9000,0,'{"cache_savings_usd":0.0,"cost_usd":0.009000000000000001,"depth":0,"pricing_known":true,"stop_reason":"ToolUse","tool_calls":1,"tool_calls_detail":[{"args":{"brief":"look it up","template_id":"helper"},"call_id":"c_spawn","tool_name":"spawn_subagent"}]}',1797604016812);
INSERT INTO traces VALUES(5,'helper:sub_bdec759f611c70c3c256d0142dddecc0','sub_bdec759f611c70c3c256d0142dddecc0.1','turn_f88b97f712ff474f839a54372c5ad818',1,'subagent_model_call','ph','m1',1000,0,0,100,0,4500,0,'{"cache_savings_usd":0.0,"cost_usd":0.0045000000000000005,"depth":1,"pricing_known":true,"stop_reason":"EndTurn","tool_calls":0,"tool_calls_detail":[]}',1797604016818);
INSERT INTO traces VALUES(6,'assistant:alice','turn_f88b97f712ff474f839a54372c5ad818','turn_f88b97f712ff474f839a54372c5ad818',2,'model_call','pa','m1',1000,0,0,100,0,4500,0,'{"cache_savings_usd":0.0,"cost_usd":0.0045000000000000005,"depth":0,"pricing_known":true,"stop_reason":"EndTurn","tool_calls":0,"tool_calls_detail":[]}',1797604016819);
INSERT INTO traces VALUES(7,'assistant:alice','turn_1616fba9faa04efcb00562f2a5be89d5','turn_1616fba9faa04efcb00562f2a5be89d5',1,'model_call','pa','m1',2000,0,0,200,0,9000,0,'{"cache_savings_usd":0.0,"cost_usd":0.009000000000000001,"depth":0,"pricing_known":true,"stop_reason":"ToolUse","tool_calls":1,"tool_calls_detail":[{"args":{"text":"remember the milk"},"call_id":"w1","tool_name":"write_note"}]}',1797604016821);
INSERT INTO traces VALUES(9,'assistant:bob','turn_fda7ed630c854aa08f25eae05257d01f','turn_fda7ed630c854aa08f25eae05257d01f',1,'model_call','pa','m1',1000,0,0,100,0,4500,0,'{"cache_savings_usd":0.0,"cost_usd":0.0045000000000000005,"depth":0,"pricing_known":true,"stop_reason":"EndTurn","tool_calls":0,"tool_calls_detail":[]}',1797604016828);
INSERT INTO traces VALUES(10,'busy:carol','turn_00b6d34752c44f3a9bae6b9c492d5d2e','turn_00b6d34752c44f3a9bae6b9c492d5d2e',1,'model_call','pb','m1',2000,0,0,200,0,9000,0,'{"cache_savings_usd":0.0,"cost_usd":0.009000000000000001,"depth":0,"pricing_known":true,"stop_reason":"ToolUse","tool_calls":1,"tool_calls_detail":[{"args":{},"call_id":"p1","tool_name":"pause"}]}',1797604017137);
CREATE TABLE schedules (
    schedule_id       TEXT PRIMARY KEY,
    instance_id       TEXT NOT NULL,
    kind              TEXT NOT NULL CHECK (kind IN ('once', 'every')),
    next_fire_at_ms   INTEGER,
    interval_ms       INTEGER,
    port_id           TEXT NOT NULL,
    message           TEXT NOT NULL,
    created_by        TEXT NOT NULL CHECK (created_by IN ('host', 'agent')),
    fire_count        INTEGER NOT NULL DEFAULT 0,
    last_dispatch_id  TEXT,
    dispatch_pending  INTEGER NOT NULL DEFAULT 0,
    cancelled_at_ms   INTEGER,
    created_at_ms     INTEGER NOT NULL
);
INSERT INTO schedules VALUES('sch_83901f4692764a51974e32072ea74c6a','assistant:alice','every',1797607616820,3600000,'ask','{"message":"check in"}','host',0,NULL,0,NULL,1797604016820);
CREATE TABLE subagents (
    subagent_id        TEXT PRIMARY KEY,
    instance_id        TEXT NOT NULL UNIQUE,
    template_id        TEXT NOT NULL,
    parent_id          TEXT NOT NULL,
    root_id            TEXT NOT NULL,
    parent_turn_id     TEXT NOT NULL,
    parent_call_id     TEXT,
    depth              INTEGER NOT NULL,
    port_id            TEXT NOT NULL,
    task_json          TEXT NOT NULL,
    warm_fork          INTEGER NOT NULL DEFAULT 0,
    allowed_tools_json TEXT,
    max_steps          INTEGER NOT NULL,
    max_depth          INTEGER NOT NULL,
    prompt_cache_key   TEXT NOT NULL,
    seed_seq           INTEGER NOT NULL DEFAULT 0,
    status             TEXT NOT NULL CHECK (status IN ('running', 'waiting', 'stopped', 'completed', 'failed')),
    outcome_json       TEXT,
    runs               INTEGER NOT NULL DEFAULT 0,
    created_at_ms      INTEGER NOT NULL,
    updated_at_ms      INTEGER NOT NULL
);
INSERT INTO subagents VALUES('sub_bdec759f611c70c3c256d0142dddecc0','helper:sub_bdec759f611c70c3c256d0142dddecc0','helper','assistant:alice','assistant:alice','turn_f88b97f712ff474f839a54372c5ad818','c_spawn',1,'ask','"look it up"',0,NULL,20,3,'helper:sub_bdec759f611c70c3c256d0142dddecc0',0,'completed','{"Completed":{"output":"helper done","usage":{"input_tokens":1000,"cached_read_tokens":0,"cache_write_tokens":0,"output_tokens":100,"reasoning_tokens":0}}}',1,1797604016816,1797604016818);
CREATE TABLE store_meta (
                 key   TEXT PRIMARY KEY,
                 value TEXT NOT NULL
             );
INSERT INTO store_meta VALUES('event_log_id','4422c26388d8d4bcfadba57affba056d');
CREATE TABLE pending_steers (
    seq           INTEGER PRIMARY KEY AUTOINCREMENT,
    instance_id   TEXT NOT NULL,
    turn_id       TEXT NOT NULL,
    content       TEXT NOT NULL,
    timestamp_ms  INTEGER NOT NULL
);
INSERT INTO pending_steers VALUES(1,'busy:carol','turn_00b6d34752c44f3a9bae6b9c492d5d2e','keep it short',1797604017638);
CREATE TABLE spend_caps (
                 key                    TEXT PRIMARY KEY,
                 daily_cap_microdollars INTEGER,
                 updated_at_ms          INTEGER NOT NULL
             );
CREATE TABLE IF NOT EXISTS sqlite_sequence(name,seq);
DELETE FROM sqlite_sequence;
INSERT INTO sqlite_sequence VALUES('mailbox',8);
INSERT INTO sqlite_sequence VALUES('traces',10);
INSERT INTO sqlite_sequence VALUES('durable_events',8);
INSERT INTO sqlite_sequence VALUES('pending_steers',1);
CREATE TRIGGER vault_entries_ai AFTER INSERT ON vault_entries BEGIN
    INSERT INTO vault_fts(rowid, content) VALUES (new.rowid, new.content);
END;
CREATE TRIGGER vault_entries_ad AFTER DELETE ON vault_entries BEGIN
    INSERT INTO vault_fts(vault_fts, rowid, content) VALUES('delete', old.rowid, old.content);
END;
CREATE INDEX idx_instances_idle_compaction ON instances (idle_compaction_due_at_ms) WHERE idle_compaction_due_at_ms IS NOT NULL;
CREATE INDEX idx_frame_turn ON frame_entries (instance_id, turn_id);
CREATE INDEX idx_mailbox_fifo ON mailbox (instance_id, status, id);
CREATE UNIQUE INDEX idx_mailbox_idemp ON mailbox (instance_id, idempotency_key) WHERE idempotency_key IS NOT NULL;
CREATE INDEX idx_vault_ns ON vault_entries (namespace);
CREATE INDEX idx_artifacts_inst ON artifacts (instance_id, created_at_ms DESC);
CREATE UNIQUE INDEX idx_artifacts_bookmark ON artifacts (instance_id, bookmark_key) WHERE bookmark_key IS NOT NULL;
CREATE INDEX idx_traces_instance ON traces (instance_id, id);
CREATE INDEX idx_traces_root     ON traces (root_turn_id);
CREATE INDEX idx_schedules_due ON schedules (next_fire_at_ms) WHERE next_fire_at_ms IS NOT NULL;
CREATE INDEX idx_schedules_pending ON schedules (schedule_id) WHERE dispatch_pending = 1;
CREATE INDEX idx_schedules_instance ON schedules (instance_id);
CREATE INDEX idx_mailbox_turn ON mailbox (instance_id, turn_id);
CREATE INDEX idx_mailbox_recovery ON mailbox (instance_id)
             WHERE status = 'queued';
CREATE INDEX idx_instances_lease ON instances (lease_expires_at_ms)
                 WHERE lifecycle = 'active';
CREATE INDEX idx_subagents_parent ON subagents (parent_id, created_at_ms);
CREATE INDEX idx_pending_steers_instance ON pending_steers (instance_id, seq);
CREATE INDEX idx_traces_spend ON traces (instance_id, created_at_ms);
CREATE INDEX idx_subagents_root ON subagents (root_id);
CREATE INDEX idx_instances_key
                 ON instances (substr(instance_id, length(template_id) + 2));
PRAGMA writable_schema=OFF;
COMMIT;
PRAGMA user_version=19;
