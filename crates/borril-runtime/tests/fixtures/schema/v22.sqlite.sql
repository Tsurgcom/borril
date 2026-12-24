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
    first_event_seq         INTEGER NOT NULL DEFAULT 1,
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
INSERT INTO instances VALUES('assistant:alice','assistant','suspended',4,NULL,NULL,11,2,'SUMMARY: alice talked about alpha and beta.',12,7,1,'{}','{"slots":{}}','{"slots":{}}',4,'{"turn_id":"turn_d22e94be846b46499f095e4919d8f927","port_id":"ask","interaction":{"interaction_id":"approve_w1","kind":"tool_approval","prompt":"Approve tool ''write_note''?","payload":{"args":{"text":"remember the milk"},"call_id":"w1","tool_name":"write_note"},"on_steer":"Keep"},"resume_point":{"ToolBatch":{"batch_id":2,"interaction_id":"approve_w1","call_id":"w1"}},"batch_slots":[{"AwaitingResume":{"call":{"call_id":"w1","tool_name":"write_note","args":{"text":"remember the milk"},"approved":false},"interaction":{"interaction_id":"approve_w1","kind":"tool_approval","prompt":"Approve tool ''write_note''?","payload":{"args":{"text":"remember the milk"},"call_id":"w1","tool_name":"write_note"},"on_steer":"Keep"}}}],"step_index":1,"usage":{"input_tokens":2000,"cached_read_tokens":0,"cache_write_tokens":0,"output_tokens":200,"reasoning_tokens":0},"sender":"Host","guardrails":{"config":{"failure_warn_threshold":2,"failure_refuse_threshold":4,"replay_warn_threshold":2,"replay_halt_threshold":4,"cycle_window_len":32,"stub_repeat_min_bytes":512},"exact_failure_streaks":{},"replay_streak":null,"seen_exact_results":{},"recent_calls":[]},"using_fallback":false,"pending_profile_patches":[],"pending_advisories":[],"gate_retries":0,"truncation_retries":0,"compactions_this_turn":0,"overflow_pruned_this_turn":false,"overflow_compacted_this_turn":false,"compaction_stalled":false,"stream_gen":1,"pending_steers":[],"time_used_ms":3,"tree_spent_microdollars":9000}',1798107722662,NULL,NULL,NULL,0,NULL,1798107722658,NULL,NULL,1798107722663);
INSERT INTO instances VALUES('helper:sub_dbef1ab00d86e265d01a58b11b226bc4','helper','hibernated',2,NULL,NULL,3,0,NULL,4,7,6,'{}','{"slots":{}}','{"slots":{}}',0,NULL,1798107722652,NULL,NULL,NULL,0,NULL,1798107722650,NULL,NULL,1798107722653);
INSERT INTO instances VALUES('assistant:bob','assistant','hibernated',2,NULL,NULL,2,0,NULL,3,13,12,'{}','{"slots":{}}','{"slots":{}}',0,NULL,1798107722680,NULL,NULL,NULL,0,NULL,1798107722675,NULL,NULL,1798107722982);
INSERT INTO instances VALUES('busy:carol','busy','active',1,'12c97543-34e6-438b-a827-591731c7fe06',1798107723988,2,0,NULL,3,14,14,'{}','{}',NULL,0,NULL,1798107722991,NULL,NULL,NULL,0,NULL,1798107722989,NULL,NULL,1798107722991);
CREATE TABLE frame_entries (
    instance_id          TEXT NOT NULL REFERENCES instances(instance_id) ON DELETE CASCADE,
    seq                  INTEGER NOT NULL,
    turn_id              TEXT NOT NULL,
    kind_json            TEXT NOT NULL,
    metadata_json        TEXT NOT NULL DEFAULT '{}',
    created_at_ms        INTEGER NOT NULL,
    PRIMARY KEY (instance_id, seq)
);
INSERT INTO frame_entries VALUES('assistant:alice',1,'turn_e393b994d378402488c2c89fa10d25a1','{"UserInput":{"port_id":"ask","payload":{"message":"alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha "},"attachments":[]}}','{"interrupted":false,"is_gate_feedback":false,"is_steer":false,"timestamp_ms":1798107722620,"stamp":"[2026-12-24 Thu 10:22 +00:00 UTC]","stamp_zone":{"name":"UTC","utc_offset_minutes":0},"sender":"the host"}',1798107722623);
INSERT INTO frame_entries VALUES('assistant:alice',2,'turn_e393b994d378402488c2c89fa10d25a1','{"AssistantText":{"text":"first","reasoning_blocks":[]}}','{"interrupted":false,"is_gate_feedback":false,"is_steer":false,"timestamp_ms":1798107722626}',1798107722626);
INSERT INTO frame_entries VALUES('assistant:alice',3,'turn_a2c87db9ccdc4a83a10f39ef8ff0c63f','{"UserInput":{"port_id":"ask","payload":{"message":"beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta "},"attachments":[]}}','{"interrupted":false,"is_gate_feedback":false,"is_steer":false,"timestamp_ms":1798107722627,"stamp":"[10:22]","stamp_zone":{"name":"UTC","utc_offset_minutes":0},"previous_message_at_ms":1798107722620,"sender":"the host"}',1798107722630);
INSERT INTO frame_entries VALUES('assistant:alice',4,'turn_a2c87db9ccdc4a83a10f39ef8ff0c63f','{"AssistantText":{"text":"second","reasoning_blocks":[]}}','{"interrupted":false,"is_gate_feedback":false,"is_steer":false,"timestamp_ms":1798107722632}',1798107722632);
INSERT INTO frame_entries VALUES('assistant:alice',5,'turn_a2c87db9ccdc4a83a10f39ef8ff0c63f','{"EpochContext":{"checkpoint_seq":2,"text":"Recorded when this part of the conversation began, and not updated since.\nDate: 2026-12-24, a Thursday, in the time zone UTC (UTC+00:00)."}}','{"interrupted":false,"is_gate_feedback":false,"is_steer":false,"timestamp_ms":1798107722635,"stamp_zone":{"name":"UTC","utc_offset_minutes":0}}',1798107722635);
INSERT INTO frame_entries VALUES('assistant:alice',6,'turn_541503626c7d4665bff3c1764df994a1','{"UserInput":{"port_id":"ask","payload":{"message":"ask the helper"},"attachments":[]}}','{"interrupted":false,"is_gate_feedback":false,"is_steer":false,"timestamp_ms":1798107722636,"stamp":"[10:22]","stamp_zone":{"name":"UTC","utc_offset_minutes":0},"previous_message_at_ms":1798107722627,"sender":"the host"}',1798107722637);
INSERT INTO frame_entries VALUES('assistant:alice',7,'turn_541503626c7d4665bff3c1764df994a1','{"AssistantToolCalls":{"text":null,"calls":[{"call_id":"c_spawn","tool_name":"spawn_subagent","args":{"brief":"look it up","template_id":"helper"},"approved":false}],"reasoning_blocks":[]}}','{"interrupted":false,"is_gate_feedback":false,"is_steer":false,"timestamp_ms":null}',1798107722639);
INSERT INTO frame_entries VALUES('helper:sub_dbef1ab00d86e265d01a58b11b226bc4',1,'sub_dbef1ab00d86e265d01a58b11b226bc4.1','{"EpochContext":{"checkpoint_seq":0,"text":"Recorded when this part of the conversation began, and not updated since.\nDate: 2026-12-24, a Thursday, in the time zone UTC (UTC+00:00)."}}','{"interrupted":false,"is_gate_feedback":false,"is_steer":false,"timestamp_ms":1798107722650}',1798107722650);
INSERT INTO frame_entries VALUES('helper:sub_dbef1ab00d86e265d01a58b11b226bc4',2,'sub_dbef1ab00d86e265d01a58b11b226bc4.1','{"UserInput":{"port_id":"ask","payload":"look it up","attachments":[]}}','{"interrupted":false,"is_gate_feedback":false,"is_steer":false,"timestamp_ms":1798107722650,"origin":"parent","attended":true,"sender":"assistant:alice"}',1798107722650);
INSERT INTO frame_entries VALUES('helper:sub_dbef1ab00d86e265d01a58b11b226bc4',3,'sub_dbef1ab00d86e265d01a58b11b226bc4.1','{"AssistantText":{"text":"helper done","reasoning_blocks":[]}}','{"interrupted":false,"is_gate_feedback":false,"is_steer":false,"timestamp_ms":1798107722651}',1798107722652);
INSERT INTO frame_entries VALUES('assistant:alice',8,'turn_541503626c7d4665bff3c1764df994a1','{"ToolResult":{"call_id":"c_spawn","tool_name":"spawn_subagent","content":{"outcome":{"Completed":{"output":"helper done","usage":{"cache_write_tokens":0,"cached_read_tokens":0,"input_tokens":1000,"output_tokens":100,"reasoning_tokens":0}}},"status":"completed","subagent_id":"sub_dbef1ab00d86e265d01a58b11b226bc4","template_id":"helper"},"is_error":false,"trust":"UntrustedExternal","denial_source":null,"raw_byte_len":264}}','{"interrupted":false,"is_gate_feedback":false,"is_steer":false,"timestamp_ms":null}',1798107722654);
INSERT INTO frame_entries VALUES('assistant:alice',9,'turn_541503626c7d4665bff3c1764df994a1','{"AssistantText":{"text":"delegated","reasoning_blocks":[]}}','{"interrupted":false,"is_gate_feedback":false,"is_steer":false,"timestamp_ms":1798107722656}',1798107722656);
INSERT INTO frame_entries VALUES('assistant:alice',10,'turn_d22e94be846b46499f095e4919d8f927','{"UserInput":{"port_id":"ask","payload":{"message":"note the milk"},"attachments":[]}}','{"interrupted":false,"is_gate_feedback":false,"is_steer":false,"timestamp_ms":1798107722658,"stamp":"[10:22]","stamp_zone":{"name":"UTC","utc_offset_minutes":0},"previous_message_at_ms":1798107722636,"sender":"the host"}',1798107722660);
INSERT INTO frame_entries VALUES('assistant:alice',11,'turn_d22e94be846b46499f095e4919d8f927','{"AssistantToolCalls":{"text":null,"calls":[{"call_id":"w1","tool_name":"write_note","args":{"text":"remember the milk"},"approved":false}],"reasoning_blocks":[]}}','{"interrupted":false,"is_gate_feedback":false,"is_steer":false,"timestamp_ms":null}',1798107722662);
INSERT INTO frame_entries VALUES('assistant:bob',1,'turn_650c192c7da047e9909969d3127edb41','{"UserInput":{"port_id":"ask","payload":{"message":"hello again"},"attachments":[]}}','{"interrupted":false,"is_gate_feedback":false,"is_steer":false,"timestamp_ms":1798107722675,"stamp":"[2026-12-24 Thu 10:22 +00:00 UTC]","stamp_zone":{"name":"UTC","utc_offset_minutes":0},"sender":"the host"}',1798107722677);
INSERT INTO frame_entries VALUES('assistant:bob',2,'turn_650c192c7da047e9909969d3127edb41','{"AssistantText":{"text":"bob two","reasoning_blocks":[]}}','{"interrupted":false,"is_gate_feedback":false,"is_steer":false,"timestamp_ms":1798107722678}',1798107722680);
INSERT INTO frame_entries VALUES('busy:carol',1,'turn_18c04d81df3442c88d8fb6f993093759','{"UserInput":{"port_id":"ask","payload":{"message":"go"},"attachments":[]}}','{"interrupted":false,"is_gate_feedback":false,"is_steer":false,"timestamp_ms":1798107722989,"stamp":"[2026-12-24 Thu 10:22 +00:00 UTC]","stamp_zone":{"name":"UTC","utc_offset_minutes":0},"sender":"the host"}',1798107722989);
INSERT INTO frame_entries VALUES('busy:carol',2,'turn_18c04d81df3442c88d8fb6f993093759','{"AssistantToolCalls":{"text":null,"calls":[{"call_id":"p1","tool_name":"pause","args":{},"approved":false}],"reasoning_blocks":[]}}','{"interrupted":false,"is_gate_feedback":false,"is_steer":false,"timestamp_ms":null}',1798107722991);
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
INSERT INTO mailbox VALUES(1,'assistant:alice','turn_e393b994d378402488c2c89fa10d25a1',NULL,'{"turn_id":"turn_e393b994d378402488c2c89fa10d25a1","port_id":"ask","sender":"Host","payload":{"message":"alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha "},"attachments":[],"host_truth":null,"timestamp_ms":1798107722620,"provenance":{"wake":false}}','done',0,5,0,1798107722621,1798107722620);
INSERT INTO mailbox VALUES(2,'assistant:alice','turn_a2c87db9ccdc4a83a10f39ef8ff0c63f',NULL,'{"turn_id":"turn_a2c87db9ccdc4a83a10f39ef8ff0c63f","port_id":"ask","sender":"Host","payload":{"message":"beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta "},"attachments":[],"host_truth":null,"timestamp_ms":1798107722627,"provenance":{"wake":false}}','done',0,5,0,1798107722629,1798107722627);
INSERT INTO mailbox VALUES(3,'assistant:alice','turn_541503626c7d4665bff3c1764df994a1',NULL,'{"turn_id":"turn_541503626c7d4665bff3c1764df994a1","port_id":"ask","sender":"Host","payload":{"message":"ask the helper"},"attachments":[],"host_truth":null,"timestamp_ms":1798107722636,"provenance":{"wake":false}}','done',0,5,1,1798107722637,1798107722636);
INSERT INTO mailbox VALUES(4,'assistant:alice','turn_d22e94be846b46499f095e4919d8f927',NULL,'{"turn_id":"turn_d22e94be846b46499f095e4919d8f927","port_id":"ask","sender":"Host","payload":{"message":"note the milk"},"attachments":[],"host_truth":null,"timestamp_ms":1798107722658,"provenance":{"wake":false}}','claimed',0,5,1,1798107722659,1798107722658);
INSERT INTO mailbox VALUES(6,'assistant:bob','turn_650c192c7da047e9909969d3127edb41',NULL,'{"turn_id":"turn_650c192c7da047e9909969d3127edb41","port_id":"ask","sender":"Host","payload":{"message":"hello again"},"attachments":[],"host_truth":null,"timestamp_ms":1798107722675,"provenance":{"wake":false}}','done',0,5,0,1798107722676,1798107722675);
INSERT INTO mailbox VALUES(7,'busy:carol','turn_18c04d81df3442c88d8fb6f993093759',NULL,'{"turn_id":"turn_18c04d81df3442c88d8fb6f993093759","port_id":"ask","sender":"Host","payload":{"message":"go"},"attachments":[],"host_truth":null,"timestamp_ms":1798107722989,"provenance":{"wake":false}}','claimed',0,5,1,1798107722989,1798107722989);
INSERT INTO mailbox VALUES(8,'busy:carol','turn_0cf7ee93121e41298a6b7efae75d4897',NULL,'{"turn_id":"turn_0cf7ee93121e41298a6b7efae75d4897","port_id":"ask","sender":"Host","payload":{"message":"queued message"},"attachments":[],"host_truth":null,"timestamp_ms":1798107723492,"provenance":{"wake":false}}','queued',0,5,0,NULL,1798107723492);
CREATE TABLE durable_events (
    cursor        INTEGER PRIMARY KEY AUTOINCREMENT,
    instance_id   TEXT NOT NULL,
    event_seq     INTEGER NOT NULL,
    turn_id       TEXT NOT NULL,
    event_json    TEXT NOT NULL,
    created_at_ms INTEGER NOT NULL,
    UNIQUE (instance_id, event_seq)
);
INSERT INTO durable_events VALUES(1,'assistant:alice',1,'turn_e393b994d378402488c2c89fa10d25a1','{"TurnFinished":{"turn_id":"turn_e393b994d378402488c2c89fa10d25a1","outcome":{"Completed":{"output":"first","usage":{"input_tokens":1000,"cached_read_tokens":0,"cache_write_tokens":0,"output_tokens":100,"reasoning_tokens":0}}}}}',1798107722627);
INSERT INTO durable_events VALUES(2,'assistant:alice',2,'turn_a2c87db9ccdc4a83a10f39ef8ff0c63f','{"TurnFinished":{"turn_id":"turn_a2c87db9ccdc4a83a10f39ef8ff0c63f","outcome":{"Completed":{"output":"second","usage":{"input_tokens":1000,"cached_read_tokens":0,"cache_write_tokens":0,"output_tokens":100,"reasoning_tokens":0}}}}}',1798107722633);
INSERT INTO durable_events VALUES(3,'assistant:alice',3,'turn_541503626c7d4665bff3c1764df994a1','{"TurnSuspended":{"turn_id":"turn_541503626c7d4665bff3c1764df994a1","interaction":{"interaction_id":"approve_c_spawn","kind":"tool_approval","prompt":"Approve tool ''spawn_subagent''?","payload":{"args":{"brief":"look it up","template_id":"helper"},"call_id":"c_spawn","tool_name":"spawn_subagent"},"on_steer":"Keep"}}}',1798107722640);
INSERT INTO durable_events VALUES(4,'assistant:alice',4,'turn_541503626c7d4665bff3c1764df994a1','{"InteractionAnswered":{"turn_id":"turn_541503626c7d4665bff3c1764df994a1","interaction_id":"approve_c_spawn","approved":true,"decision":"Approve"}}',1798107722646);
INSERT INTO durable_events VALUES(6,'helper:sub_dbef1ab00d86e265d01a58b11b226bc4',6,'sub_dbef1ab00d86e265d01a58b11b226bc4.1','{"TurnFinished":{"turn_id":"sub_dbef1ab00d86e265d01a58b11b226bc4.1","outcome":{"Completed":{"output":"helper done","usage":{"input_tokens":1000,"cached_read_tokens":0,"cache_write_tokens":0,"output_tokens":100,"reasoning_tokens":0}}}}}',1798107722652);
INSERT INTO durable_events VALUES(7,'assistant:alice',5,'turn_541503626c7d4665bff3c1764df994a1','{"TurnFinished":{"turn_id":"turn_541503626c7d4665bff3c1764df994a1","outcome":{"Completed":{"output":"delegated","usage":{"input_tokens":3000,"cached_read_tokens":0,"cache_write_tokens":0,"output_tokens":300,"reasoning_tokens":0}}}}}',1798107722657);
INSERT INTO durable_events VALUES(8,'assistant:alice',6,'turn_d22e94be846b46499f095e4919d8f927','{"TurnSuspended":{"turn_id":"turn_d22e94be846b46499f095e4919d8f927","interaction":{"interaction_id":"approve_w1","kind":"tool_approval","prompt":"Approve tool ''write_note''?","payload":{"args":{"text":"remember the milk"},"call_id":"w1","tool_name":"write_note"},"on_steer":"Keep"}}}',1798107722663);
INSERT INTO durable_events VALUES(12,'assistant:bob',12,'turn_650c192c7da047e9909969d3127edb41','{"TurnFinished":{"turn_id":"turn_650c192c7da047e9909969d3127edb41","outcome":{"Completed":{"output":"bob two","usage":{"input_tokens":1000,"cached_read_tokens":0,"cache_write_tokens":0,"output_tokens":100,"reasoning_tokens":0}}}}}',1798107722680);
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
INSERT INTO vault_entries VALUES('v_alice_milk','vault:assistant:alice','fact','alice likes oat milk','turn_541503626c7d4665bff3c1764df994a1',0.9000000000000000222,0,NULL,1798107722658);
CREATE TABLE IF NOT EXISTS 'vault_fts_data'(id INTEGER PRIMARY KEY, block BLOB);
INSERT INTO vault_fts_data VALUES(1,X'0104');
INSERT INTO vault_fts_data VALUES(10,X'000000010101010001010101');
INSERT INTO vault_fts_data VALUES(137438953473,X'000000270530616c696301020201046c696b6501020301046d696c6b01020501036f617401020404090909');
CREATE TABLE IF NOT EXISTS 'vault_fts_idx'(segid, term, pgno, PRIMARY KEY(segid, term)) WITHOUT ROWID;
INSERT INTO vault_fts_idx VALUES(1,X'',2);
CREATE TABLE IF NOT EXISTS 'vault_fts_docsize'(id INTEGER PRIMARY KEY, sz BLOB);
INSERT INTO vault_fts_docsize VALUES(1,X'04');
CREATE TABLE IF NOT EXISTS 'vault_fts_config'(k PRIMARY KEY, v) WITHOUT ROWID;
INSERT INTO vault_fts_config VALUES('secure-delete',1);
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
INSERT INTO traces VALUES(1,'assistant:alice','turn_e393b994d378402488c2c89fa10d25a1','turn_e393b994d378402488c2c89fa10d25a1',1,'model_call','pa','m1',1000,0,0,100,0,4500,0,'{"cache_savings_usd":0.0,"cost_usd":0.0045000000000000005,"depth":0,"pricing_known":true,"stop_reason":"EndTurn","tool_calls":0,"tool_calls_detail":[]}',1798107722625);
INSERT INTO traces VALUES(2,'assistant:alice','turn_a2c87db9ccdc4a83a10f39ef8ff0c63f','turn_a2c87db9ccdc4a83a10f39ef8ff0c63f',1,'model_call','pa','m1',1000,0,0,100,0,4500,0,'{"cache_savings_usd":0.0,"cost_usd":0.0045000000000000005,"depth":0,"pricing_known":true,"stop_reason":"EndTurn","tool_calls":0,"tool_calls_detail":[]}',1798107722631);
INSERT INTO traces VALUES(3,'assistant:alice','','',0,'compaction_call','pa','m1',1000,0,0,100,0,4500,0,'{"cost_usd":0.0045000000000000005,"fallback_digest":false,"pricing_known":true}',1798107722634);
INSERT INTO traces VALUES(4,'assistant:alice','turn_541503626c7d4665bff3c1764df994a1','turn_541503626c7d4665bff3c1764df994a1',1,'model_call','pa','m1',2000,0,0,200,0,9000,0,'{"cache_savings_usd":0.0,"cost_usd":0.009000000000000001,"depth":0,"pricing_known":true,"stop_reason":"ToolUse","tool_calls":1,"tool_calls_detail":[{"args":{"brief":"look it up","template_id":"helper"},"call_id":"c_spawn","tool_name":"spawn_subagent"}]}',1798107722638);
INSERT INTO traces VALUES(5,'helper:sub_dbef1ab00d86e265d01a58b11b226bc4','sub_dbef1ab00d86e265d01a58b11b226bc4.1','turn_541503626c7d4665bff3c1764df994a1',1,'subagent_model_call','ph','m1',1000,0,0,100,0,4500,0,'{"cache_savings_usd":0.0,"cost_usd":0.0045000000000000005,"depth":1,"pricing_known":true,"stop_reason":"EndTurn","tool_calls":0,"tool_calls_detail":[]}',1798107722651);
INSERT INTO traces VALUES(6,'assistant:alice','turn_541503626c7d4665bff3c1764df994a1','turn_541503626c7d4665bff3c1764df994a1',2,'model_call','pa','m1',1000,0,0,100,0,4500,0,'{"cache_savings_usd":0.0,"cost_usd":0.0045000000000000005,"depth":0,"pricing_known":true,"stop_reason":"EndTurn","tool_calls":0,"tool_calls_detail":[]}',1798107722655);
INSERT INTO traces VALUES(7,'assistant:alice','turn_d22e94be846b46499f095e4919d8f927','turn_d22e94be846b46499f095e4919d8f927',1,'model_call','pa','m1',2000,0,0,200,0,9000,0,'{"cache_savings_usd":0.0,"cost_usd":0.009000000000000001,"depth":0,"pricing_known":true,"stop_reason":"ToolUse","tool_calls":1,"tool_calls_detail":[{"args":{"text":"remember the milk"},"call_id":"w1","tool_name":"write_note"}]}',1798107722661);
INSERT INTO traces VALUES(9,'assistant:bob','turn_650c192c7da047e9909969d3127edb41','turn_650c192c7da047e9909969d3127edb41',1,'model_call','pa','m1',1000,0,0,100,0,4500,0,'{"cache_savings_usd":0.0,"cost_usd":0.0045000000000000005,"depth":0,"pricing_known":true,"stop_reason":"EndTurn","tool_calls":0,"tool_calls_detail":[]}',1798107722678);
INSERT INTO traces VALUES(10,'busy:carol','turn_18c04d81df3442c88d8fb6f993093759','turn_18c04d81df3442c88d8fb6f993093759',1,'model_call','pb','m1',2000,0,0,200,0,9000,0,'{"cache_savings_usd":0.0,"cost_usd":0.009000000000000001,"depth":0,"pricing_known":true,"stop_reason":"ToolUse","tool_calls":1,"tool_calls_detail":[{"args":{},"call_id":"p1","tool_name":"pause"}]}',1798107722990);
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
INSERT INTO schedules VALUES('sch_bc71ba63d0124d3fafcd9193f8f8236a','assistant:alice','every',1798111322657,3600000,'ask','{"message":"check in"}','host',0,NULL,0,NULL,1798107722657);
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
INSERT INTO subagents VALUES('sub_dbef1ab00d86e265d01a58b11b226bc4','helper:sub_dbef1ab00d86e265d01a58b11b226bc4','helper','assistant:alice','assistant:alice','turn_541503626c7d4665bff3c1764df994a1','c_spawn',1,'ask','"look it up"',0,NULL,20,3,'helper:sub_dbef1ab00d86e265d01a58b11b226bc4',0,'completed','{"Completed":{"output":"helper done","usage":{"input_tokens":1000,"cached_read_tokens":0,"cache_write_tokens":0,"output_tokens":100,"reasoning_tokens":0}}}',1,1798107722648,1798107722652);
CREATE TABLE store_meta (
                 key   TEXT PRIMARY KEY,
                 value TEXT NOT NULL
             );
INSERT INTO store_meta VALUES('event_log_id','6782d72f53bdcd8b2a678e821d076f8b');
CREATE TABLE pending_steers (
    seq           INTEGER PRIMARY KEY AUTOINCREMENT,
    instance_id   TEXT NOT NULL,
    turn_id       TEXT NOT NULL,
    content       TEXT NOT NULL,
    timestamp_ms  INTEGER NOT NULL
);
INSERT INTO pending_steers VALUES(1,'busy:carol','turn_18c04d81df3442c88d8fb6f993093759','keep it short',1798107723491);
CREATE TABLE spend_caps (
                 key                    TEXT PRIMARY KEY,
                 daily_cap_microdollars INTEGER,
                 updated_at_ms          INTEGER NOT NULL
             );
CREATE TABLE spend_ledger (
                 key               TEXT NOT NULL,
                 at_ms             INTEGER NOT NULL,
                 cost_microdollars INTEGER NOT NULL,
                 PRIMARY KEY (key, at_ms)
             ) WITHOUT ROWID;
INSERT INTO spend_ledger VALUES('alice',1798107722625,4500);
INSERT INTO spend_ledger VALUES('alice',1798107722631,4500);
INSERT INTO spend_ledger VALUES('alice',1798107722634,4500);
INSERT INTO spend_ledger VALUES('alice',1798107722638,9000);
INSERT INTO spend_ledger VALUES('alice',1798107722651,4500);
INSERT INTO spend_ledger VALUES('alice',1798107722655,4500);
INSERT INTO spend_ledger VALUES('alice',1798107722661,9000);
INSERT INTO spend_ledger VALUES('bob',1798107722678,4500);
INSERT INTO spend_ledger VALUES('carol',1798107722990,9000);
CREATE TABLE notebook_files (
                 instance_id   TEXT NOT NULL,
                 path          TEXT NOT NULL,
                 content       TEXT NOT NULL,
                 byte_len      INTEGER NOT NULL,
                 rev           TEXT NOT NULL,
                 pinned        INTEGER NOT NULL DEFAULT 0,
                 last_writer   TEXT NOT NULL DEFAULT 'model',
                 created_at_ms INTEGER NOT NULL,
                 updated_at_ms INTEGER NOT NULL,
                 PRIMARY KEY (instance_id, path)
             ) WITHOUT ROWID;
PRAGMA writable_schema=ON;
INSERT INTO sqlite_schema(type,name,tbl_name,rootpage,sql)VALUES('table','vault_fts','vault_fts',0,'CREATE VIRTUAL TABLE vault_fts USING fts5(
    content,
    content=''vault_entries'',
    content_rowid=''rowid'',
    tokenize=''porter unicode61''
)');
INSERT INTO sqlite_sequence VALUES('mailbox',8);
INSERT INTO sqlite_sequence VALUES('traces',10);
INSERT INTO sqlite_sequence VALUES('durable_events',13);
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
CREATE INDEX idx_events_answered
     ON durable_events (instance_id, json_extract(event_json, '$.InteractionAnswered.interaction_id'))
     WHERE substr(event_json, 1, 23) = '{"InteractionAnswered":';
CREATE INDEX idx_notebook_pinned
                 ON notebook_files (instance_id) WHERE pinned = 1;
PRAGMA writable_schema=OFF;
COMMIT;
PRAGMA user_version=22;
