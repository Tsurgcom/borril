CREATE TEXT SEARCH DICTIONARY __SCHEMA__.borril_english_stem (
    TEMPLATE = pg_catalog.snowball,
    language = 'english' );

CREATE TEXT SEARCH CONFIGURATION __SCHEMA__.borril_fts (
    PARSER = pg_catalog."default" );

ALTER TEXT SEARCH CONFIGURATION __SCHEMA__.borril_fts
    ADD MAPPING FOR asciiword WITH __SCHEMA__.borril_english_stem;

ALTER TEXT SEARCH CONFIGURATION __SCHEMA__.borril_fts
    ADD MAPPING FOR word WITH __SCHEMA__.borril_english_stem;

ALTER TEXT SEARCH CONFIGURATION __SCHEMA__.borril_fts
    ADD MAPPING FOR numword WITH simple;

ALTER TEXT SEARCH CONFIGURATION __SCHEMA__.borril_fts
    ADD MAPPING FOR email WITH simple;

ALTER TEXT SEARCH CONFIGURATION __SCHEMA__.borril_fts
    ADD MAPPING FOR url WITH simple;

ALTER TEXT SEARCH CONFIGURATION __SCHEMA__.borril_fts
    ADD MAPPING FOR host WITH simple;

ALTER TEXT SEARCH CONFIGURATION __SCHEMA__.borril_fts
    ADD MAPPING FOR sfloat WITH simple;

ALTER TEXT SEARCH CONFIGURATION __SCHEMA__.borril_fts
    ADD MAPPING FOR version WITH simple;

ALTER TEXT SEARCH CONFIGURATION __SCHEMA__.borril_fts
    ADD MAPPING FOR hword_numpart WITH simple;

ALTER TEXT SEARCH CONFIGURATION __SCHEMA__.borril_fts
    ADD MAPPING FOR hword_part WITH __SCHEMA__.borril_english_stem;

ALTER TEXT SEARCH CONFIGURATION __SCHEMA__.borril_fts
    ADD MAPPING FOR hword_asciipart WITH __SCHEMA__.borril_english_stem;

ALTER TEXT SEARCH CONFIGURATION __SCHEMA__.borril_fts
    ADD MAPPING FOR numhword WITH simple;

ALTER TEXT SEARCH CONFIGURATION __SCHEMA__.borril_fts
    ADD MAPPING FOR asciihword WITH __SCHEMA__.borril_english_stem;

ALTER TEXT SEARCH CONFIGURATION __SCHEMA__.borril_fts
    ADD MAPPING FOR hword WITH __SCHEMA__.borril_english_stem;

ALTER TEXT SEARCH CONFIGURATION __SCHEMA__.borril_fts
    ADD MAPPING FOR url_path WITH simple;

ALTER TEXT SEARCH CONFIGURATION __SCHEMA__.borril_fts
    ADD MAPPING FOR file WITH simple;

ALTER TEXT SEARCH CONFIGURATION __SCHEMA__.borril_fts
    ADD MAPPING FOR "float" WITH simple;

ALTER TEXT SEARCH CONFIGURATION __SCHEMA__.borril_fts
    ADD MAPPING FOR "int" WITH simple;

ALTER TEXT SEARCH CONFIGURATION __SCHEMA__.borril_fts
    ADD MAPPING FOR uint WITH simple;

CREATE TABLE __SCHEMA__.artifacts (
    artifact_id text NOT NULL COLLATE pg_catalog."C",
    instance_id text NOT NULL COLLATE pg_catalog."C",
    turn_id text NOT NULL COLLATE pg_catalog."C",
    bookmark_key text COLLATE pg_catalog."C",
    content_type text NOT NULL,
    byte_len bigint NOT NULL,
    sha256 text NOT NULL,
    content bytea NOT NULL,
    created_at_ms bigint NOT NULL,
    trusted boolean DEFAULT false NOT NULL
);

CREATE TABLE __SCHEMA__.borril_schema (
    version integer NOT NULL
);

CREATE TABLE __SCHEMA__.durable_events (
    cursor bigint NOT NULL,
    instance_id text NOT NULL COLLATE pg_catalog."C",
    event_seq bigint NOT NULL,
    turn_id text NOT NULL COLLATE pg_catalog."C",
    event_json text NOT NULL COLLATE pg_catalog."C",
    created_at_ms bigint NOT NULL
);

CREATE SEQUENCE __SCHEMA__.durable_events_cursor_seq
    START WITH 1
    INCREMENT BY 1
    NO MINVALUE
    NO MAXVALUE
    CACHE 1;

ALTER SEQUENCE __SCHEMA__.durable_events_cursor_seq OWNED BY __SCHEMA__.durable_events.cursor;

CREATE TABLE __SCHEMA__.frame_entries (
    instance_id text NOT NULL COLLATE pg_catalog."C",
    seq bigint NOT NULL,
    turn_id text NOT NULL COLLATE pg_catalog."C",
    kind_json text NOT NULL COLLATE pg_catalog."C",
    metadata_json text DEFAULT '{}'::text NOT NULL,
    created_at_ms bigint NOT NULL
);

CREATE TABLE __SCHEMA__.instances (
    instance_id text NOT NULL COLLATE pg_catalog."C",
    template_id text NOT NULL COLLATE pg_catalog."C",
    lifecycle text NOT NULL COLLATE pg_catalog."C",
    fence bigint DEFAULT 0 NOT NULL,
    owner_boot_id text COLLATE pg_catalog."C",
    lease_expires_at_ms bigint,
    history_version bigint DEFAULT 0 NOT NULL,
    checkpoint_seq bigint DEFAULT 0 NOT NULL,
    compaction_summary text,
    next_frame_seq bigint DEFAULT 1 NOT NULL,
    next_event_seq bigint DEFAULT 1 NOT NULL,
    host_truth_baseline text DEFAULT '{}'::text NOT NULL,
    core_profile_json text DEFAULT '{}'::text NOT NULL,
    core_profile_baseline_json text,
    thinking_floor_seq bigint DEFAULT 0 NOT NULL,
    suspended_state_json text,
    last_active_at_ms bigint NOT NULL,
    idle_compaction_due_at_ms bigint,
    idle_compaction_cache_expires_at_ms bigint,
    idle_compaction_port_id text COLLATE pg_catalog."C",
    idle_compaction_use_fallback bigint DEFAULT 0 NOT NULL,
    timezone text COLLATE pg_catalog."C",
    last_message_at_ms bigint,
    updated_at_ms bigint NOT NULL,
    permission_mode text COLLATE pg_catalog."C",
    model_override text,
    first_event_seq bigint DEFAULT 1 NOT NULL
)
WITH (fillfactor='80');

CREATE TABLE __SCHEMA__.mailbox (
    id bigint NOT NULL,
    instance_id text NOT NULL COLLATE pg_catalog."C",
    turn_id text DEFAULT ''::text NOT NULL COLLATE pg_catalog."C",
    idempotency_key text COLLATE pg_catalog."C",
    envelope_json text NOT NULL,
    status text DEFAULT 'queued'::text NOT NULL COLLATE pg_catalog."C",
    attempts bigint DEFAULT 0 NOT NULL,
    max_attempts bigint DEFAULT 5 NOT NULL,
    tool_intent_recorded bigint DEFAULT 0 NOT NULL,
    turn_started_at_ms bigint,
    created_at_ms bigint NOT NULL
);

ALTER TABLE __SCHEMA__.mailbox ALTER COLUMN id ADD GENERATED BY DEFAULT AS IDENTITY (
    SEQUENCE NAME __SCHEMA__.mailbox_id_seq
    START WITH 1
    INCREMENT BY 1
    NO MINVALUE
    NO MAXVALUE
    CACHE 1
);

CREATE TABLE __SCHEMA__.notebook_files (
    instance_id text NOT NULL COLLATE pg_catalog."C",
    path text NOT NULL COLLATE pg_catalog."C",
    content text NOT NULL,
    byte_len bigint NOT NULL,
    rev text NOT NULL COLLATE pg_catalog."C",
    pinned boolean DEFAULT false NOT NULL,
    last_writer text DEFAULT 'model'::text NOT NULL COLLATE pg_catalog."C",
    created_at_ms bigint NOT NULL,
    updated_at_ms bigint NOT NULL
);

CREATE TABLE __SCHEMA__.pending_steers (
    seq bigint NOT NULL,
    instance_id text NOT NULL COLLATE pg_catalog."C",
    turn_id text NOT NULL COLLATE pg_catalog."C",
    content text NOT NULL,
    timestamp_ms bigint NOT NULL
);

ALTER TABLE __SCHEMA__.pending_steers ALTER COLUMN seq ADD GENERATED BY DEFAULT AS IDENTITY (
    SEQUENCE NAME __SCHEMA__.pending_steers_seq_seq
    START WITH 1
    INCREMENT BY 1
    NO MINVALUE
    NO MAXVALUE
    CACHE 1
);

CREATE TABLE __SCHEMA__.schedules (
    schedule_id text NOT NULL COLLATE pg_catalog."C",
    instance_id text NOT NULL COLLATE pg_catalog."C",
    kind text NOT NULL COLLATE pg_catalog."C",
    next_fire_at_ms bigint,
    interval_ms bigint,
    port_id text NOT NULL COLLATE pg_catalog."C",
    message text NOT NULL,
    created_by text NOT NULL COLLATE pg_catalog."C",
    fire_count bigint DEFAULT 0 NOT NULL,
    last_dispatch_id text COLLATE pg_catalog."C",
    dispatch_pending bigint DEFAULT 0 NOT NULL,
    cancelled_at_ms bigint,
    created_at_ms bigint NOT NULL,
    CONSTRAINT schedules_created_by_check CHECK ((created_by = ANY (ARRAY['host'::text, 'agent'::text]))),
    CONSTRAINT schedules_kind_check CHECK ((kind = ANY (ARRAY['once'::text, 'every'::text])))
);

CREATE TABLE __SCHEMA__.spend_caps (
    key text NOT NULL COLLATE pg_catalog."C",
    daily_cap_microdollars bigint,
    updated_at_ms bigint NOT NULL
);

CREATE TABLE __SCHEMA__.spend_ledger (
    key text NOT NULL COLLATE pg_catalog."C",
    at_ms bigint NOT NULL,
    cost_microdollars bigint NOT NULL
);

CREATE TABLE __SCHEMA__.store_meta (
    key text NOT NULL COLLATE pg_catalog."C",
    value text NOT NULL
);

CREATE TABLE __SCHEMA__.subagents (
    subagent_id text NOT NULL COLLATE pg_catalog."C",
    instance_id text NOT NULL COLLATE pg_catalog."C",
    template_id text NOT NULL COLLATE pg_catalog."C",
    parent_id text NOT NULL COLLATE pg_catalog."C",
    root_id text NOT NULL COLLATE pg_catalog."C",
    parent_turn_id text NOT NULL COLLATE pg_catalog."C",
    parent_call_id text COLLATE pg_catalog."C",
    depth bigint NOT NULL,
    port_id text NOT NULL COLLATE pg_catalog."C",
    task_json text NOT NULL,
    warm_fork bigint DEFAULT 0 NOT NULL,
    allowed_tools_json text,
    max_steps bigint NOT NULL,
    max_depth bigint NOT NULL,
    prompt_cache_key text NOT NULL,
    seed_seq bigint DEFAULT 0 NOT NULL,
    status text NOT NULL COLLATE pg_catalog."C",
    outcome_json text,
    runs bigint DEFAULT 0 NOT NULL,
    created_at_ms bigint NOT NULL,
    updated_at_ms bigint NOT NULL,
    CONSTRAINT subagents_status_check CHECK ((status = ANY (ARRAY['running'::text, 'waiting'::text, 'stopped'::text, 'completed'::text, 'failed'::text])))
);

CREATE TABLE __SCHEMA__.traces (
    id bigint NOT NULL,
    instance_id text NOT NULL COLLATE pg_catalog."C",
    turn_id text NOT NULL COLLATE pg_catalog."C",
    root_turn_id text NOT NULL COLLATE pg_catalog."C",
    step_index bigint NOT NULL,
    event_type text NOT NULL COLLATE pg_catalog."C",
    provider text COLLATE pg_catalog."C",
    model text COLLATE pg_catalog."C",
    tokens_in bigint DEFAULT 0 NOT NULL,
    tokens_cached bigint DEFAULT 0 NOT NULL,
    tokens_cache_write bigint DEFAULT 0 NOT NULL,
    tokens_out bigint DEFAULT 0 NOT NULL,
    tokens_reasoning bigint DEFAULT 0 NOT NULL,
    cost_microdollars bigint DEFAULT 0 NOT NULL,
    latency_ms bigint DEFAULT 0 NOT NULL,
    payload_json text NOT NULL,
    created_at_ms bigint NOT NULL
);

ALTER TABLE __SCHEMA__.traces ALTER COLUMN id ADD GENERATED BY DEFAULT AS IDENTITY (
    SEQUENCE NAME __SCHEMA__.traces_id_seq
    START WITH 1
    INCREMENT BY 1
    NO MINVALUE
    NO MAXVALUE
    CACHE 1
);

CREATE TABLE __SCHEMA__.vault_entries (
    id text NOT NULL COLLATE pg_catalog."C",
    namespace text NOT NULL COLLATE pg_catalog."C",
    category text NOT NULL,
    content text NOT NULL,
    source_turn_id text NOT NULL COLLATE pg_catalog."C",
    confidence double precision DEFAULT 1.0 NOT NULL,
    citation_count bigint DEFAULT 0 NOT NULL,
    last_cited_at_ms bigint,
    created_at_ms bigint NOT NULL,
    fts tsvector GENERATED ALWAYS AS (to_tsvector('__SCHEMA__.borril_fts'::regconfig, content)) STORED
);

ALTER TABLE ONLY __SCHEMA__.durable_events ALTER COLUMN cursor SET DEFAULT nextval('__SCHEMA__.durable_events_cursor_seq'::regclass);

INSERT INTO __SCHEMA__.borril_schema VALUES (22);

INSERT INTO __SCHEMA__.durable_events VALUES (1, 'assistant:alice', 1, 'turn_346ebaaf1ec149239433922cae78e1c1', '{"TurnFinished":{"turn_id":"turn_346ebaaf1ec149239433922cae78e1c1","outcome":{"Completed":{"output":"first","usage":{"input_tokens":1000,"cached_read_tokens":0,"cache_write_tokens":0,"output_tokens":100,"reasoning_tokens":0}}}}}', 1798107724240);
INSERT INTO __SCHEMA__.durable_events VALUES (2, 'assistant:alice', 2, 'turn_f80b3d35eb17448f8c23cbd518e0bc9b', '{"TurnFinished":{"turn_id":"turn_f80b3d35eb17448f8c23cbd518e0bc9b","outcome":{"Completed":{"output":"second","usage":{"input_tokens":1000,"cached_read_tokens":0,"cache_write_tokens":0,"output_tokens":100,"reasoning_tokens":0}}}}}', 1798107724248);
INSERT INTO __SCHEMA__.durable_events VALUES (3, 'assistant:alice', 3, 'turn_f8bc4781dad348ed9ab0fb983a665f01', '{"TurnSuspended":{"turn_id":"turn_f8bc4781dad348ed9ab0fb983a665f01","interaction":{"interaction_id":"approve_c_spawn","kind":"tool_approval","prompt":"Approve tool ''spawn_subagent''?","payload":{"args":{"brief":"look it up","template_id":"helper"},"call_id":"c_spawn","tool_name":"spawn_subagent"},"on_steer":"Keep"}}}', 1798107724257);
INSERT INTO __SCHEMA__.durable_events VALUES (4, 'assistant:alice', 4, 'turn_f8bc4781dad348ed9ab0fb983a665f01', '{"InteractionAnswered":{"turn_id":"turn_f8bc4781dad348ed9ab0fb983a665f01","interaction_id":"approve_c_spawn","approved":true,"decision":"Approve"}}', 1798107724263);
INSERT INTO __SCHEMA__.durable_events VALUES (6, 'helper:sub_8e8d096e26a111b79eb224592adc41b2', 6, 'sub_8e8d096e26a111b79eb224592adc41b2.1', '{"TurnFinished":{"turn_id":"sub_8e8d096e26a111b79eb224592adc41b2.1","outcome":{"Completed":{"output":"helper done","usage":{"input_tokens":1000,"cached_read_tokens":0,"cache_write_tokens":0,"output_tokens":100,"reasoning_tokens":0}}}}}', 1798107724270);
INSERT INTO __SCHEMA__.durable_events VALUES (7, 'assistant:alice', 5, 'turn_f8bc4781dad348ed9ab0fb983a665f01', '{"TurnFinished":{"turn_id":"turn_f8bc4781dad348ed9ab0fb983a665f01","outcome":{"Completed":{"output":"delegated","usage":{"input_tokens":3000,"cached_read_tokens":0,"cache_write_tokens":0,"output_tokens":300,"reasoning_tokens":0}}}}}', 1798107724274);
INSERT INTO __SCHEMA__.durable_events VALUES (8, 'assistant:alice', 6, 'turn_ac660efc617c46eb8dd72f1350e8be0d', '{"TurnSuspended":{"turn_id":"turn_ac660efc617c46eb8dd72f1350e8be0d","interaction":{"interaction_id":"approve_w1","kind":"tool_approval","prompt":"Approve tool ''write_note''?","payload":{"args":{"text":"remember the milk"},"call_id":"w1","tool_name":"write_note"},"on_steer":"Keep"}}}', 1798107724282);
INSERT INTO __SCHEMA__.durable_events VALUES (12, 'assistant:bob', 12, 'turn_c99ac8207df54db3a94dbbb955616e35', '{"TurnFinished":{"turn_id":"turn_c99ac8207df54db3a94dbbb955616e35","outcome":{"Completed":{"output":"bob two","usage":{"input_tokens":1000,"cached_read_tokens":0,"cache_write_tokens":0,"output_tokens":100,"reasoning_tokens":0}}}}}', 1798107724310);

INSERT INTO __SCHEMA__.frame_entries VALUES ('assistant:alice', 1, 'turn_346ebaaf1ec149239433922cae78e1c1', '{"UserInput":{"port_id":"ask","payload":{"message":"alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha "},"attachments":[]}}', '{"interrupted":false,"is_gate_feedback":false,"is_steer":false,"timestamp_ms":1798107724226,"stamp":"[2026-12-24 Thu 10:22 +00:00 UTC]","stamp_zone":{"name":"UTC","utc_offset_minutes":0},"sender":"the host"}', 1798107724233);
INSERT INTO __SCHEMA__.frame_entries VALUES ('assistant:alice', 2, 'turn_346ebaaf1ec149239433922cae78e1c1', '{"AssistantText":{"text":"first","reasoning_blocks":[]}}', '{"interrupted":false,"is_gate_feedback":false,"is_steer":false,"timestamp_ms":1798107724239}', 1798107724239);
INSERT INTO __SCHEMA__.frame_entries VALUES ('assistant:alice', 3, 'turn_f80b3d35eb17448f8c23cbd518e0bc9b', '{"UserInput":{"port_id":"ask","payload":{"message":"beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta "},"attachments":[]}}', '{"interrupted":false,"is_gate_feedback":false,"is_steer":false,"timestamp_ms":1798107724241,"stamp":"[10:22]","stamp_zone":{"name":"UTC","utc_offset_minutes":0},"previous_message_at_ms":1798107724226,"sender":"the host"}', 1798107724244);
INSERT INTO __SCHEMA__.frame_entries VALUES ('assistant:alice', 4, 'turn_f80b3d35eb17448f8c23cbd518e0bc9b', '{"AssistantText":{"text":"second","reasoning_blocks":[]}}', '{"interrupted":false,"is_gate_feedback":false,"is_steer":false,"timestamp_ms":1798107724247}', 1798107724247);
INSERT INTO __SCHEMA__.frame_entries VALUES ('assistant:alice', 5, 'turn_f80b3d35eb17448f8c23cbd518e0bc9b', '{"EpochContext":{"checkpoint_seq":2,"text":"Recorded when this part of the conversation began, and not updated since.\nDate: 2026-12-24, a Thursday, in the time zone UTC (UTC+00:00)."}}', '{"interrupted":false,"is_gate_feedback":false,"is_steer":false,"timestamp_ms":1798107724250,"stamp_zone":{"name":"UTC","utc_offset_minutes":0}}', 1798107724251);
INSERT INTO __SCHEMA__.frame_entries VALUES ('assistant:alice', 6, 'turn_f8bc4781dad348ed9ab0fb983a665f01', '{"UserInput":{"port_id":"ask","payload":{"message":"ask the helper"},"attachments":[]}}', '{"interrupted":false,"is_gate_feedback":false,"is_steer":false,"timestamp_ms":1798107724252,"stamp":"[10:22]","stamp_zone":{"name":"UTC","utc_offset_minutes":0},"previous_message_at_ms":1798107724241,"sender":"the host"}', 1798107724254);
INSERT INTO __SCHEMA__.frame_entries VALUES ('assistant:alice', 7, 'turn_f8bc4781dad348ed9ab0fb983a665f01', '{"AssistantToolCalls":{"text":null,"calls":[{"call_id":"c_spawn","tool_name":"spawn_subagent","args":{"brief":"look it up","template_id":"helper"},"approved":false}],"reasoning_blocks":[]}}', '{"interrupted":false,"is_gate_feedback":false,"is_steer":false,"timestamp_ms":null}', 1798107724256);
INSERT INTO __SCHEMA__.frame_entries VALUES ('helper:sub_8e8d096e26a111b79eb224592adc41b2', 1, 'sub_8e8d096e26a111b79eb224592adc41b2.1', '{"EpochContext":{"checkpoint_seq":0,"text":"Recorded when this part of the conversation began, and not updated since.\nDate: 2026-12-24, a Thursday, in the time zone UTC (UTC+00:00)."}}', '{"interrupted":false,"is_gate_feedback":false,"is_steer":false,"timestamp_ms":1798107724267}', 1798107724267);
INSERT INTO __SCHEMA__.frame_entries VALUES ('helper:sub_8e8d096e26a111b79eb224592adc41b2', 2, 'sub_8e8d096e26a111b79eb224592adc41b2.1', '{"UserInput":{"port_id":"ask","payload":"look it up","attachments":[]}}', '{"interrupted":false,"is_gate_feedback":false,"is_steer":false,"timestamp_ms":1798107724267,"origin":"parent","attended":true,"sender":"assistant:alice"}', 1798107724267);
INSERT INTO __SCHEMA__.frame_entries VALUES ('helper:sub_8e8d096e26a111b79eb224592adc41b2', 3, 'sub_8e8d096e26a111b79eb224592adc41b2.1', '{"AssistantText":{"text":"helper done","reasoning_blocks":[]}}', '{"interrupted":false,"is_gate_feedback":false,"is_steer":false,"timestamp_ms":1798107724269}', 1798107724269);
INSERT INTO __SCHEMA__.frame_entries VALUES ('assistant:alice', 8, 'turn_f8bc4781dad348ed9ab0fb983a665f01', '{"ToolResult":{"call_id":"c_spawn","tool_name":"spawn_subagent","content":{"outcome":{"Completed":{"output":"helper done","usage":{"cache_write_tokens":0,"cached_read_tokens":0,"input_tokens":1000,"output_tokens":100,"reasoning_tokens":0}}},"status":"completed","subagent_id":"sub_8e8d096e26a111b79eb224592adc41b2","template_id":"helper"},"is_error":false,"trust":"UntrustedExternal","denial_source":null,"raw_byte_len":264}}', '{"interrupted":false,"is_gate_feedback":false,"is_steer":false,"timestamp_ms":null}', 1798107724272);
INSERT INTO __SCHEMA__.frame_entries VALUES ('assistant:alice', 9, 'turn_f8bc4781dad348ed9ab0fb983a665f01', '{"AssistantText":{"text":"delegated","reasoning_blocks":[]}}', '{"interrupted":false,"is_gate_feedback":false,"is_steer":false,"timestamp_ms":1798107724274}', 1798107724274);
INSERT INTO __SCHEMA__.frame_entries VALUES ('assistant:alice', 10, 'turn_ac660efc617c46eb8dd72f1350e8be0d', '{"UserInput":{"port_id":"ask","payload":{"message":"note the milk"},"attachments":[]}}', '{"interrupted":false,"is_gate_feedback":false,"is_steer":false,"timestamp_ms":1798107724277,"stamp":"[10:22]","stamp_zone":{"name":"UTC","utc_offset_minutes":0},"previous_message_at_ms":1798107724252,"sender":"the host"}', 1798107724279);
INSERT INTO __SCHEMA__.frame_entries VALUES ('assistant:alice', 11, 'turn_ac660efc617c46eb8dd72f1350e8be0d', '{"AssistantToolCalls":{"text":null,"calls":[{"call_id":"w1","tool_name":"write_note","args":{"text":"remember the milk"},"approved":false}],"reasoning_blocks":[]}}', '{"interrupted":false,"is_gate_feedback":false,"is_steer":false,"timestamp_ms":null}', 1798107724281);
INSERT INTO __SCHEMA__.frame_entries VALUES ('assistant:bob', 1, 'turn_c99ac8207df54db3a94dbbb955616e35', '{"UserInput":{"port_id":"ask","payload":{"message":"hello again"},"attachments":[]}}', '{"interrupted":false,"is_gate_feedback":false,"is_steer":false,"timestamp_ms":1798107724305,"stamp":"[2026-12-24 Thu 10:22 +00:00 UTC]","stamp_zone":{"name":"UTC","utc_offset_minutes":0},"sender":"the host"}', 1798107724307);
INSERT INTO __SCHEMA__.frame_entries VALUES ('assistant:bob', 2, 'turn_c99ac8207df54db3a94dbbb955616e35', '{"AssistantText":{"text":"bob two","reasoning_blocks":[]}}', '{"interrupted":false,"is_gate_feedback":false,"is_steer":false,"timestamp_ms":1798107724309}', 1798107724309);
INSERT INTO __SCHEMA__.frame_entries VALUES ('busy:carol', 1, 'turn_234a8b9662f04a70a188fe9ace668762', '{"UserInput":{"port_id":"ask","payload":{"message":"go"},"attachments":[]}}', '{"interrupted":false,"is_gate_feedback":false,"is_steer":false,"timestamp_ms":1798107724699,"stamp":"[2026-12-24 Thu 10:22 +00:00 UTC]","stamp_zone":{"name":"UTC","utc_offset_minutes":0},"sender":"the host"}', 1798107724704);
INSERT INTO __SCHEMA__.frame_entries VALUES ('busy:carol', 2, 'turn_234a8b9662f04a70a188fe9ace668762', '{"AssistantToolCalls":{"text":null,"calls":[{"call_id":"p1","tool_name":"pause","args":{},"approved":false}],"reasoning_blocks":[]}}', '{"interrupted":false,"is_gate_feedback":false,"is_steer":false,"timestamp_ms":null}', 1798107724711);

INSERT INTO __SCHEMA__.instances VALUES ('assistant:bob', 'assistant', 'hibernated', 2, NULL, NULL, 2, 0, NULL, 3, 13, '{}', '{"slots":{}}', '{"slots":{}}', 0, NULL, 1798107724310, NULL, NULL, NULL, 0, NULL, 1798107724305, 1798107724612, NULL, NULL, 12);
INSERT INTO __SCHEMA__.instances VALUES ('helper:sub_8e8d096e26a111b79eb224592adc41b2', 'helper', 'hibernated', 2, NULL, NULL, 3, 0, NULL, 4, 7, '{}', '{"slots":{}}', '{"slots":{}}', 0, NULL, 1798107724270, NULL, NULL, NULL, 0, NULL, 1798107724267, 1798107724271, NULL, NULL, 6);
INSERT INTO __SCHEMA__.instances VALUES ('busy:carol', 'busy', 'active', 1, 'ff8dc1b4-10b0-4ff5-a79a-828fe172dfa4', 1798107725659, 2, 0, NULL, 3, 14, '{}', '{}', NULL, 0, NULL, 1798107724711, NULL, NULL, NULL, 0, NULL, 1798107724699, 1798107724711, NULL, NULL, 14);
INSERT INTO __SCHEMA__.instances VALUES ('assistant:alice', 'assistant', 'suspended', 4, NULL, NULL, 11, 2, 'SUMMARY: alice talked about alpha and beta.', 12, 7, '{}', '{"slots":{}}', '{"slots":{}}', 4, '{"turn_id":"turn_ac660efc617c46eb8dd72f1350e8be0d","port_id":"ask","interaction":{"interaction_id":"approve_w1","kind":"tool_approval","prompt":"Approve tool ''write_note''?","payload":{"args":{"text":"remember the milk"},"call_id":"w1","tool_name":"write_note"},"on_steer":"Keep"},"resume_point":{"ToolBatch":{"batch_id":2,"interaction_id":"approve_w1","call_id":"w1"}},"batch_slots":[{"AwaitingResume":{"call":{"call_id":"w1","tool_name":"write_note","args":{"text":"remember the milk"},"approved":false},"interaction":{"interaction_id":"approve_w1","kind":"tool_approval","prompt":"Approve tool ''write_note''?","payload":{"args":{"text":"remember the milk"},"call_id":"w1","tool_name":"write_note"},"on_steer":"Keep"}}}],"step_index":1,"usage":{"input_tokens":2000,"cached_read_tokens":0,"cache_write_tokens":0,"output_tokens":200,"reasoning_tokens":0},"sender":"Host","guardrails":{"config":{"failure_warn_threshold":2,"failure_refuse_threshold":4,"replay_warn_threshold":2,"replay_halt_threshold":4,"cycle_window_len":32,"stub_repeat_min_bytes":512},"exact_failure_streaks":{},"replay_streak":null,"seen_exact_results":{},"recent_calls":[]},"using_fallback":false,"pending_profile_patches":[],"pending_advisories":[],"gate_retries":0,"truncation_retries":0,"compactions_this_turn":0,"overflow_pruned_this_turn":false,"overflow_compacted_this_turn":false,"compaction_stalled":false,"stream_gen":1,"pending_steers":[],"time_used_ms":2,"tree_spent_microdollars":9000}', 1798107724281, NULL, NULL, NULL, 0, NULL, 1798107724277, 1798107724282, NULL, NULL, 1);

INSERT INTO __SCHEMA__.mailbox VALUES (1, 'assistant:alice', 'turn_346ebaaf1ec149239433922cae78e1c1', NULL, '{"turn_id":"turn_346ebaaf1ec149239433922cae78e1c1","port_id":"ask","sender":"Host","payload":{"message":"alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha "},"attachments":[],"host_truth":null,"timestamp_ms":1798107724226,"provenance":{"wake":false}}', 'done', 0, 5, 0, 1798107724230, 1798107724226);
INSERT INTO __SCHEMA__.mailbox VALUES (2, 'assistant:alice', 'turn_f80b3d35eb17448f8c23cbd518e0bc9b', NULL, '{"turn_id":"turn_f80b3d35eb17448f8c23cbd518e0bc9b","port_id":"ask","sender":"Host","payload":{"message":"beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta beta "},"attachments":[],"host_truth":null,"timestamp_ms":1798107724241,"provenance":{"wake":false}}', 'done', 0, 5, 0, 1798107724244, 1798107724241);
INSERT INTO __SCHEMA__.mailbox VALUES (3, 'assistant:alice', 'turn_f8bc4781dad348ed9ab0fb983a665f01', NULL, '{"turn_id":"turn_f8bc4781dad348ed9ab0fb983a665f01","port_id":"ask","sender":"Host","payload":{"message":"ask the helper"},"attachments":[],"host_truth":null,"timestamp_ms":1798107724252,"provenance":{"wake":false}}', 'done', 0, 5, 1, 1798107724253, 1798107724252);
INSERT INTO __SCHEMA__.mailbox VALUES (4, 'assistant:alice', 'turn_ac660efc617c46eb8dd72f1350e8be0d', NULL, '{"turn_id":"turn_ac660efc617c46eb8dd72f1350e8be0d","port_id":"ask","sender":"Host","payload":{"message":"note the milk"},"attachments":[],"host_truth":null,"timestamp_ms":1798107724277,"provenance":{"wake":false}}', 'claimed', 0, 5, 1, 1798107724278, 1798107724277);
INSERT INTO __SCHEMA__.mailbox VALUES (6, 'assistant:bob', 'turn_c99ac8207df54db3a94dbbb955616e35', NULL, '{"turn_id":"turn_c99ac8207df54db3a94dbbb955616e35","port_id":"ask","sender":"Host","payload":{"message":"hello again"},"attachments":[],"host_truth":null,"timestamp_ms":1798107724305,"provenance":{"wake":false}}', 'done', 0, 5, 0, 1798107724306, 1798107724305);
INSERT INTO __SCHEMA__.mailbox VALUES (7, 'busy:carol', 'turn_234a8b9662f04a70a188fe9ace668762', NULL, '{"turn_id":"turn_234a8b9662f04a70a188fe9ace668762","port_id":"ask","sender":"Host","payload":{"message":"go"},"attachments":[],"host_truth":null,"timestamp_ms":1798107724699,"provenance":{"wake":false}}', 'claimed', 0, 5, 1, 1798107724702, 1798107724699);
INSERT INTO __SCHEMA__.mailbox VALUES (8, 'busy:carol', 'turn_784baa1d1b4d4b6598fe2a335d601678', NULL, '{"turn_id":"turn_784baa1d1b4d4b6598fe2a335d601678","port_id":"ask","sender":"Host","payload":{"message":"queued message"},"attachments":[],"host_truth":null,"timestamp_ms":1798107725207,"provenance":{"wake":false}}', 'queued', 0, 5, 0, NULL, 1798107725207);

INSERT INTO __SCHEMA__.pending_steers VALUES (1, 'busy:carol', 'turn_234a8b9662f04a70a188fe9ace668762', 'keep it short', 1798107725204);

INSERT INTO __SCHEMA__.schedules VALUES ('sch_07426d5a253948c3af74765aebbf4a9f', 'assistant:alice', 'every', 1798111324275, 3600000, 'ask', '{"message":"check in"}', 'host', 0, NULL, 0, NULL, 1798107724275);

INSERT INTO __SCHEMA__.spend_ledger VALUES ('alice', 1798107724236, 4500);
INSERT INTO __SCHEMA__.spend_ledger VALUES ('alice', 1798107724246, 4500);
INSERT INTO __SCHEMA__.spend_ledger VALUES ('alice', 1798107724250, 4500);
INSERT INTO __SCHEMA__.spend_ledger VALUES ('alice', 1798107724255, 9000);
INSERT INTO __SCHEMA__.spend_ledger VALUES ('alice', 1798107724268, 4500);
INSERT INTO __SCHEMA__.spend_ledger VALUES ('alice', 1798107724273, 4500);
INSERT INTO __SCHEMA__.spend_ledger VALUES ('alice', 1798107724280, 9000);
INSERT INTO __SCHEMA__.spend_ledger VALUES ('bob', 1798107724308, 4500);
INSERT INTO __SCHEMA__.spend_ledger VALUES ('carol', 1798107724707, 9000);

INSERT INTO __SCHEMA__.store_meta VALUES ('event_log_id', 'ab8ebd069f4f4202b150842f542f6b04');

INSERT INTO __SCHEMA__.subagents VALUES ('sub_8e8d096e26a111b79eb224592adc41b2', 'helper:sub_8e8d096e26a111b79eb224592adc41b2', 'helper', 'assistant:alice', 'assistant:alice', 'turn_f8bc4781dad348ed9ab0fb983a665f01', 'c_spawn', 1, 'ask', '"look it up"', 0, NULL, 20, 3, 'helper:sub_8e8d096e26a111b79eb224592adc41b2', 0, 'completed', '{"Completed":{"output":"helper done","usage":{"input_tokens":1000,"cached_read_tokens":0,"cache_write_tokens":0,"output_tokens":100,"reasoning_tokens":0}}}', 1, 1798107724264, 1798107724270);

INSERT INTO __SCHEMA__.traces VALUES (1, 'assistant:alice', 'turn_346ebaaf1ec149239433922cae78e1c1', 'turn_346ebaaf1ec149239433922cae78e1c1', 1, 'model_call', 'pa', 'm1', 1000, 0, 0, 100, 0, 4500, 0, '{"cache_savings_usd":0.0,"cost_usd":0.0045000000000000005,"depth":0,"pricing_known":true,"stop_reason":"EndTurn","tool_calls":0,"tool_calls_detail":[]}', 1798107724236);
INSERT INTO __SCHEMA__.traces VALUES (2, 'assistant:alice', 'turn_f80b3d35eb17448f8c23cbd518e0bc9b', 'turn_f80b3d35eb17448f8c23cbd518e0bc9b', 1, 'model_call', 'pa', 'm1', 1000, 0, 0, 100, 0, 4500, 0, '{"cache_savings_usd":0.0,"cost_usd":0.0045000000000000005,"depth":0,"pricing_known":true,"stop_reason":"EndTurn","tool_calls":0,"tool_calls_detail":[]}', 1798107724246);
INSERT INTO __SCHEMA__.traces VALUES (3, 'assistant:alice', '', '', 0, 'compaction_call', 'pa', 'm1', 1000, 0, 0, 100, 0, 4500, 0, '{"cost_usd":0.0045000000000000005,"fallback_digest":false,"pricing_known":true}', 1798107724250);
INSERT INTO __SCHEMA__.traces VALUES (4, 'assistant:alice', 'turn_f8bc4781dad348ed9ab0fb983a665f01', 'turn_f8bc4781dad348ed9ab0fb983a665f01', 1, 'model_call', 'pa', 'm1', 2000, 0, 0, 200, 0, 9000, 0, '{"cache_savings_usd":0.0,"cost_usd":0.009000000000000001,"depth":0,"pricing_known":true,"stop_reason":"ToolUse","tool_calls":1,"tool_calls_detail":[{"args":{"brief":"look it up","template_id":"helper"},"call_id":"c_spawn","tool_name":"spawn_subagent"}]}', 1798107724255);
INSERT INTO __SCHEMA__.traces VALUES (5, 'helper:sub_8e8d096e26a111b79eb224592adc41b2', 'sub_8e8d096e26a111b79eb224592adc41b2.1', 'turn_f8bc4781dad348ed9ab0fb983a665f01', 1, 'subagent_model_call', 'ph', 'm1', 1000, 0, 0, 100, 0, 4500, 0, '{"cache_savings_usd":0.0,"cost_usd":0.0045000000000000005,"depth":1,"pricing_known":true,"stop_reason":"EndTurn","tool_calls":0,"tool_calls_detail":[]}', 1798107724268);
INSERT INTO __SCHEMA__.traces VALUES (6, 'assistant:alice', 'turn_f8bc4781dad348ed9ab0fb983a665f01', 'turn_f8bc4781dad348ed9ab0fb983a665f01', 2, 'model_call', 'pa', 'm1', 1000, 0, 0, 100, 0, 4500, 0, '{"cache_savings_usd":0.0,"cost_usd":0.0045000000000000005,"depth":0,"pricing_known":true,"stop_reason":"EndTurn","tool_calls":0,"tool_calls_detail":[]}', 1798107724273);
INSERT INTO __SCHEMA__.traces VALUES (7, 'assistant:alice', 'turn_ac660efc617c46eb8dd72f1350e8be0d', 'turn_ac660efc617c46eb8dd72f1350e8be0d', 1, 'model_call', 'pa', 'm1', 2000, 0, 0, 200, 0, 9000, 0, '{"cache_savings_usd":0.0,"cost_usd":0.009000000000000001,"depth":0,"pricing_known":true,"stop_reason":"ToolUse","tool_calls":1,"tool_calls_detail":[{"args":{"text":"remember the milk"},"call_id":"w1","tool_name":"write_note"}]}', 1798107724280);
INSERT INTO __SCHEMA__.traces VALUES (9, 'assistant:bob', 'turn_c99ac8207df54db3a94dbbb955616e35', 'turn_c99ac8207df54db3a94dbbb955616e35', 1, 'model_call', 'pa', 'm1', 1000, 0, 0, 100, 0, 4500, 0, '{"cache_savings_usd":0.0,"cost_usd":0.0045000000000000005,"depth":0,"pricing_known":true,"stop_reason":"EndTurn","tool_calls":0,"tool_calls_detail":[]}', 1798107724308);
INSERT INTO __SCHEMA__.traces VALUES (10, 'busy:carol', 'turn_234a8b9662f04a70a188fe9ace668762', 'turn_234a8b9662f04a70a188fe9ace668762', 1, 'model_call', 'pb', 'm1', 2000, 0, 0, 200, 0, 9000, 0, '{"cache_savings_usd":0.0,"cost_usd":0.009000000000000001,"depth":0,"pricing_known":true,"stop_reason":"ToolUse","tool_calls":1,"tool_calls_detail":[{"args":{},"call_id":"p1","tool_name":"pause"}]}', 1798107724707);

INSERT INTO __SCHEMA__.vault_entries VALUES ('v_alice_milk', 'vault:assistant:alice', 'fact', 'alice likes oat milk', 'turn_f8bc4781dad348ed9ab0fb983a665f01', 0.9, 0, NULL, 1798107724276, DEFAULT);

SELECT pg_catalog.setval('__SCHEMA__.durable_events_cursor_seq', 13, true);

SELECT pg_catalog.setval('__SCHEMA__.mailbox_id_seq', 8, true);

SELECT pg_catalog.setval('__SCHEMA__.pending_steers_seq_seq', 1, true);

SELECT pg_catalog.setval('__SCHEMA__.traces_id_seq', 10, true);

ALTER TABLE ONLY __SCHEMA__.artifacts
    ADD CONSTRAINT artifacts_pkey PRIMARY KEY (artifact_id);

ALTER TABLE ONLY __SCHEMA__.durable_events
    ADD CONSTRAINT durable_events_instance_id_event_seq_key UNIQUE (instance_id, event_seq);

ALTER TABLE ONLY __SCHEMA__.durable_events
    ADD CONSTRAINT durable_events_pkey PRIMARY KEY (cursor);

ALTER TABLE ONLY __SCHEMA__.frame_entries
    ADD CONSTRAINT frame_entries_pkey PRIMARY KEY (instance_id, seq);

ALTER TABLE ONLY __SCHEMA__.instances
    ADD CONSTRAINT instances_pkey PRIMARY KEY (instance_id);

ALTER TABLE ONLY __SCHEMA__.mailbox
    ADD CONSTRAINT mailbox_pkey PRIMARY KEY (id);

ALTER TABLE ONLY __SCHEMA__.notebook_files
    ADD CONSTRAINT notebook_files_pkey PRIMARY KEY (instance_id, path);

ALTER TABLE ONLY __SCHEMA__.pending_steers
    ADD CONSTRAINT pending_steers_pkey PRIMARY KEY (seq);

ALTER TABLE ONLY __SCHEMA__.schedules
    ADD CONSTRAINT schedules_pkey PRIMARY KEY (schedule_id);

ALTER TABLE ONLY __SCHEMA__.spend_caps
    ADD CONSTRAINT spend_caps_pkey PRIMARY KEY (key);

ALTER TABLE ONLY __SCHEMA__.spend_ledger
    ADD CONSTRAINT spend_ledger_pkey PRIMARY KEY (key, at_ms);

ALTER TABLE ONLY __SCHEMA__.store_meta
    ADD CONSTRAINT store_meta_pkey PRIMARY KEY (key);

ALTER TABLE ONLY __SCHEMA__.subagents
    ADD CONSTRAINT subagents_instance_id_key UNIQUE (instance_id);

ALTER TABLE ONLY __SCHEMA__.subagents
    ADD CONSTRAINT subagents_pkey PRIMARY KEY (subagent_id);

ALTER TABLE ONLY __SCHEMA__.traces
    ADD CONSTRAINT traces_pkey PRIMARY KEY (id);

ALTER TABLE ONLY __SCHEMA__.vault_entries
    ADD CONSTRAINT vault_entries_pkey PRIMARY KEY (id);

CREATE UNIQUE INDEX idx_artifacts_bookmark ON __SCHEMA__.artifacts USING btree (instance_id, bookmark_key) WHERE (bookmark_key IS NOT NULL);

CREATE INDEX idx_artifacts_inst ON __SCHEMA__.artifacts USING btree (instance_id, created_at_ms DESC);

CREATE INDEX idx_events_answered ON __SCHEMA__.durable_events USING btree (instance_id, (((event_json)::jsonb #>> '{InteractionAnswered,interaction_id}'::text[]))) WHERE (substr(event_json, 1, 23) = '{"InteractionAnswered":'::text);

CREATE INDEX idx_frame_markers ON __SCHEMA__.frame_entries USING btree (instance_id, seq) WHERE ((kind_json ~~ '{"Rewind":%'::text) OR (kind_json ~~ '{"Redo":%'::text));

CREATE INDEX idx_frame_turn ON __SCHEMA__.frame_entries USING btree (instance_id, turn_id);

CREATE INDEX idx_instances_idle_compaction ON __SCHEMA__.instances USING btree (idle_compaction_due_at_ms) WHERE (idle_compaction_due_at_ms IS NOT NULL);

CREATE INDEX idx_instances_key ON __SCHEMA__.instances USING btree (substr(instance_id, (length(template_id) + 2)));

CREATE INDEX idx_instances_lease ON __SCHEMA__.instances USING btree (lease_expires_at_ms) WHERE (lifecycle = 'active'::text);

CREATE INDEX idx_mailbox_fifo ON __SCHEMA__.mailbox USING btree (instance_id, status, id);

CREATE UNIQUE INDEX idx_mailbox_idemp ON __SCHEMA__.mailbox USING btree (instance_id, idempotency_key) WHERE (idempotency_key IS NOT NULL);

CREATE INDEX idx_mailbox_recovery ON __SCHEMA__.mailbox USING btree (instance_id) WHERE (status = 'queued'::text);

CREATE INDEX idx_mailbox_turn ON __SCHEMA__.mailbox USING btree (instance_id, turn_id);

CREATE INDEX idx_notebook_pinned ON __SCHEMA__.notebook_files USING btree (instance_id) WHERE pinned;

CREATE INDEX idx_pending_steers_instance ON __SCHEMA__.pending_steers USING btree (instance_id, seq);

CREATE INDEX idx_schedules_due ON __SCHEMA__.schedules USING btree (next_fire_at_ms) WHERE (next_fire_at_ms IS NOT NULL);

CREATE INDEX idx_schedules_instance ON __SCHEMA__.schedules USING btree (instance_id);

CREATE INDEX idx_schedules_pending ON __SCHEMA__.schedules USING btree (schedule_id) WHERE (dispatch_pending = 1);

CREATE INDEX idx_subagents_parent ON __SCHEMA__.subagents USING btree (parent_id, created_at_ms);

CREATE INDEX idx_subagents_root ON __SCHEMA__.subagents USING btree (root_id);

CREATE INDEX idx_traces_instance ON __SCHEMA__.traces USING btree (instance_id, id);

CREATE INDEX idx_traces_root ON __SCHEMA__.traces USING btree (root_turn_id);

CREATE INDEX idx_traces_spend ON __SCHEMA__.traces USING btree (instance_id, created_at_ms);

CREATE INDEX idx_vault_fts ON __SCHEMA__.vault_entries USING gin (fts);

CREATE INDEX idx_vault_ns ON __SCHEMA__.vault_entries USING btree (namespace);

ALTER TABLE ONLY __SCHEMA__.frame_entries
    ADD CONSTRAINT frame_entries_instance_id_fkey FOREIGN KEY (instance_id) REFERENCES __SCHEMA__.instances(instance_id) ON DELETE CASCADE;
