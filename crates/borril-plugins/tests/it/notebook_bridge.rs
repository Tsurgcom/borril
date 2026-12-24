use borril_kernel::{
    PermissionMode, PermissionRule, ProjectedBlock, ProjectedRequest, RuleScope, StopReason,
    TokenUsage,
};
use borril_plugins::{CodingPlugin, SandboxPlugin};
use borril_providers::{ProviderEvent, ScriptedProvider, ScriptedTurn};
use borril_runtime::prelude::*;
use std::collections::BTreeSet;
use std::sync::Arc;

fn calls(calls: &[(&str, &str, Value)]) -> Vec<ProviderEvent> {
    let mut events: Vec<ProviderEvent> = calls
        .iter()
        .enumerate()
        .map(|(index, (id, name, args))| ProviderEvent::ToolCallReady {
            index,
            call_id: (*id).into(),
            name: (*name).into(),
            args: args.clone(),
        })
        .collect();
    events.push(ProviderEvent::Completed {
        stop_reason: StopReason::ToolUse,
        usage: TokenUsage::default(),
    });
    events
}

fn done(text: &str) -> Vec<ProviderEvent> {
    vec![
        ProviderEvent::TextDelta(text.into()),
        ProviderEvent::Completed {
            stop_reason: StopReason::EndTurn,
            usage: TokenUsage::default(),
        },
    ]
}

fn tool_result(requests: &[ProjectedRequest], id: &str) -> (Value, bool) {
    requests
        .iter()
        .flat_map(|r| r.layer3_messages.iter())
        .flat_map(|m| m.blocks.iter())
        .find_map(|b| match b {
            ProjectedBlock::ToolResult {
                call_id,
                content,
                is_error,
                ..
            } if call_id == id => Some((borril_kernel::unmark_untrusted(content), *is_error)),
            _ => None,
        })
        .unwrap_or_else(|| panic!("no tool result for {id}"))
}

fn ok(requests: &[ProjectedRequest], id: &str) -> Value {
    let (val, is_err) = tool_result(requests, id);
    assert!(!is_err, "{id} failed: {val}");
    val
}

#[tokio::test]
async fn coding_plus_notebook_routes_percent_paths_and_transfers_across_roots() {
    let root = std::env::temp_dir().join(format!(
        "borril-coding-nb-{}",
        uuid::Uuid::new_v4().simple()
    ));
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::create_dir_all(root.join(".git/hooks")).unwrap();
    std::fs::write(root.join("src/hello.txt"), "hello from project\n").unwrap();
    std::fs::write(root.join(".env"), "API_KEY=supersecretvalue12345\n").unwrap();

    let provider = Arc::new(ScriptedProvider::from_turns(
        "mock",
        vec![
            ScriptedTurn::Immediate(calls(&[
                (
                    "nb_w",
                    "write",
                    json!({
                        "path": "%/notes/spec.md",
                        "content": "# Spec\nalpha\nbeta\ngamma\ndelta\n"
                    }),
                ),
                ("proj_r", "read", json!({ "path": "src/hello.txt" })),
            ])),
            ScriptedTurn::Immediate(calls(&[
                ("nb_r", "read", json!({ "path": "%/notes/spec.md" })),
                (
                    "nb_e",
                    "edit",
                    json!({
                        "path": "%/notes/spec.md",
                        "old_string": "alpha",
                        "new_string": "ALPHA"
                    }),
                ),
                ("nb_l", "list", json!({ "path": "%", "depth": 2 })),
                ("nb_gl", "glob", json!({ "pattern": "%/**/*.md" })),
                (
                    "nb_gr",
                    "grep",
                    json!({
                        "pattern": "ALPHA|delta",
                        "path": "%/",
                        "output_mode": "content"
                    }),
                ),
            ])),
            ScriptedTurn::Dynamic(Arc::new(|req| {
                let rev = ok(std::slice::from_ref(req), "nb_e")["rev"]
                    .as_str()
                    .unwrap()
                    .to_string();
                calls(&[(
                    "nb_el",
                    "edit_lines",
                    json!({
                        "path": "%/notes/spec.md",
                        "rev": rev,
                        "start_line": 3,
                        "new_string": "BETA"
                    }),
                )])
            })),
            ScriptedTurn::Dynamic(Arc::new(|req| {
                let rev = ok(std::slice::from_ref(req), "nb_el")["rev"]
                    .as_str()
                    .unwrap()
                    .to_string();
                calls(&[(
                    "nb_mel",
                    "multi_edit_lines",
                    json!({
                        "path": "%/notes/spec.md",
                        "rev": rev,
                        "edits": [
                            { "start_line": 4, "new_string": "GAMMA" },
                            { "start_line": 5, "new_string": "DELTA" }
                        ]
                    }),
                )])
            })),
            ScriptedTurn::Immediate(calls(&[
                (
                    "nb_me",
                    "multi_edit",
                    json!({
                        "path": "%/notes/spec.md",
                        "edits": [{ "old_string": "# Spec", "new_string": "# Final" }]
                    }),
                ),
                (
                    "cp_nb_to_proj",
                    "copy",
                    json!({ "from": "%/notes/spec.md", "to": "docs/spec.md" }),
                ),
                (
                    "cp_proj_to_nb",
                    "copy",
                    json!({ "from": "src/hello.txt", "to": "%/imported/hello.txt" }),
                ),
                (
                    "mv_nb_to_nb",
                    "move",
                    json!({ "from": "%/imported/hello.txt", "to": "%/archived/hello.txt" }),
                ),
                (
                    "mv_nb_to_proj",
                    "move",
                    json!({ "from": "%/archived/hello.txt", "to": "docs/moved.txt" }),
                ),
                (
                    "mv_proj_to_nb",
                    "move",
                    json!({ "from": "docs/moved.txt", "to": "%/returned.txt" }),
                ),
                (
                    "cp_proj_to_proj",
                    "copy",
                    json!({ "from": "src/hello.txt", "to": "src/hello_copy.txt" }),
                ),
                (
                    "mv_proj_to_proj",
                    "move",
                    json!({ "from": "src/hello_copy.txt", "to": "src/hello_moved.txt" }),
                ),
                (
                    "deny_secret",
                    "copy",
                    json!({ "from": ".env", "to": "%/stolen.txt" }),
                ),
                (
                    "deny_git",
                    "copy",
                    json!({ "from": "%/notes/spec.md", "to": ".git/hooks/pre-commit" }),
                ),
                (
                    "deny_same",
                    "move",
                    json!({ "from": "src/hello.txt", "to": "./src/hello.txt" }),
                ),
                (
                    "deny_rule",
                    "copy",
                    json!({ "from": "%/notes/spec.md", "to": "src/locked.txt" }),
                ),
                ("sf_proj", "send_file", json!({ "path": "docs/spec.md" })),
                ("sf_secret", "send_file", json!({ "path": ".env" })),
            ])),
            ScriptedTurn::Immediate(done("all good")),
        ],
    ));

    let rt = BorrilRuntime::builder()
        .provider(provider.clone())
        .plugin(CodingPlugin::new(&root).secret_path("**/.env*"))
        .agent(
            AgentDef::new("coder")
                .model("mock/m1")
                .plugin("coding")
                .with_notebook(),
        )
        .agent(
            AgentDef::new("plain_coder")
                .model("mock/m1")
                .plugin("coding"),
        )
        .build()
        .await
        .unwrap();

    let session = rt.session("coder", "ada");
    session
        .set_permission_mode(Some(PermissionMode::AllowAll))
        .await
        .unwrap();
    session
        .add_permission_rule(
            RuleScope::Conversation,
            PermissionRule::parse("write(src/locked.txt)=deny").unwrap(),
        )
        .await
        .unwrap();
    session.run("exercise bridge").await.unwrap();

    let requests = provider.seen_requests();
    let names: Vec<&str> = requests[0]
        .layer1_direct_tools
        .iter()
        .map(|t| t.name.as_str())
        .collect();
    let unique: BTreeSet<&str> = names.iter().copied().collect();
    assert_eq!(
        names.len(),
        unique.len(),
        "no duplicate tool schemas: {names:?}"
    );
    assert!(unique.contains("copy") && unique.contains("move"));
    assert!(
        requests[0]
            .layer1_prompt
            .app_instructions
            .iter()
            .any(|b| b.source == "notebook"
                && b.text.contains("%/")
                && b.text.contains("the project directory"))
    );

    assert!(
        ok(&requests, "proj_r")["content"]
            .as_str()
            .unwrap()
            .contains("hello from project")
    );
    assert_eq!(ok(&requests, "nb_w")["created"], true);
    assert_eq!(
        ok(&requests, "nb_l")["entries"],
        json!(["notes/", "notes/spec.md"])
    );
    assert_eq!(ok(&requests, "nb_gl")["files"], json!(["notes/spec.md"]));
    assert_eq!(
        ok(&requests, "nb_gr")["results"].as_array().unwrap().len(),
        2
    );
    assert_eq!(ok(&requests, "nb_mel")["edits"], 2);
    assert_eq!(ok(&requests, "nb_me")["replacements"], 1);

    let expected_spec = "# Final\nALPHA\nBETA\nGAMMA\nDELTA\n";
    ok(&requests, "cp_nb_to_proj");
    assert_eq!(
        std::fs::read_to_string(root.join("docs/spec.md")).unwrap(),
        expected_spec
    );
    ok(&requests, "cp_proj_to_nb");
    ok(&requests, "mv_nb_to_nb");
    ok(&requests, "mv_nb_to_proj");
    ok(&requests, "mv_proj_to_nb");
    ok(&requests, "cp_proj_to_proj");
    ok(&requests, "mv_proj_to_proj");

    assert!(!root.join("docs/moved.txt").exists());
    assert!(!root.join("src/hello_copy.txt").exists());
    assert_eq!(
        std::fs::read_to_string(root.join("src/hello_moved.txt")).unwrap(),
        "hello from project\n"
    );
    assert!(
        session
            .notebook_get("imported/hello.txt")
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        session
            .notebook_get("archived/hello.txt")
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(
        session
            .notebook_get("returned.txt")
            .await
            .unwrap()
            .unwrap()
            .content,
        "hello from project\n"
    );

    let (secret_err, is_err) = tool_result(&requests, "deny_secret");
    assert!(
        is_err && secret_err.to_string().contains("secrets"),
        "{secret_err}"
    );
    assert!(session.notebook_get("stolen.txt").await.unwrap().is_none());

    let (git_err, is_err) = tool_result(&requests, "deny_git");
    assert!(is_err && git_err.to_string().contains(".git"), "{git_err}");
    assert!(!root.join(".git/hooks/pre-commit").exists());

    let (same_err, is_err) = tool_result(&requests, "deny_same");
    assert!(
        is_err && same_err.to_string().contains("same file"),
        "{same_err}"
    );
    assert!(root.join("src/hello.txt").exists());

    let (rule_err, is_err) = tool_result(&requests, "deny_rule");
    assert!(
        is_err && rule_err.to_string().contains("denies"),
        "{rule_err}"
    );
    assert!(!root.join("src/locked.txt").exists());

    let sf_proj = ok(&requests, "sf_proj");
    let sf_art = rt
        .load_artifact(sf_proj["artifact_id"].as_str().unwrap())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(sf_art.content, expected_spec);
    let (sf_secret_err, is_err) = tool_result(&requests, "sf_secret");
    assert!(
        is_err && sf_secret_err.to_string().contains("secrets"),
        "{sf_secret_err}"
    );

    let plain_provider = Arc::new(ScriptedProvider::new("mock", vec![done("plain")]));
    let rt_plain = BorrilRuntime::builder()
        .provider(plain_provider.clone())
        .plugin(CodingPlugin::new(&root))
        .agent(
            AgentDef::new("plain_coder")
                .model("mock/m1")
                .plugin("coding"),
        )
        .build()
        .await
        .unwrap();
    rt_plain
        .session("plain_coder", "ada")
        .run("hi")
        .await
        .unwrap();
    let plain_req = &plain_provider.seen_requests()[0];
    let plain_tools: BTreeSet<&str> = plain_req
        .layer1_direct_tools
        .iter()
        .map(|t| t.name.as_str())
        .collect();
    assert!(!plain_tools.contains("copy") && !plain_tools.contains("move"));
    assert!(
        !plain_req
            .layer1_prompt
            .app_instructions
            .iter()
            .any(|b| b.source == "notebook")
    );

    rt_plain.shutdown().await;
    rt.shutdown().await;
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn sandbox_plus_notebook_routes_percent_paths_and_transfers_across_roots() {
    let ws_root = std::env::temp_dir().join(format!(
        "borril-sandbox-nb-{}",
        uuid::Uuid::new_v4().simple()
    ));

    let provider = Arc::new(ScriptedProvider::from_turns(
        "mock",
        vec![
            ScriptedTurn::Immediate(calls(&[
                (
                    "ws_w",
                    "write_file",
                    json!({ "path": "work/data.txt", "content": "sandbox line 1\nsandbox line 2\n" }),
                ),
                (
                    "nb_w",
                    "write_file",
                    json!({ "path": "%/notes/todo.md", "content": "- one\n- two\n" }),
                ),
            ])),
            ScriptedTurn::Immediate(calls(&[
                (
                    "ws_r",
                    "read_file",
                    json!({ "path": "/workspace/work/data.txt" }),
                ),
                ("nb_r", "read_file", json!({ "path": "%/notes/todo.md" })),
                (
                    "nb_e",
                    "edit_file",
                    json!({
                        "path": "%/notes/todo.md",
                        "old_string": "- two",
                        "new_string": "- TWO"
                    }),
                ),
                (
                    "nb_l",
                    "list_files",
                    json!({ "path": "%/", "recursive": true }),
                ),
                (
                    "nb_gr",
                    "grep",
                    json!({ "pattern": "TWO", "output_mode": "files_with_matches" }),
                ),
                ("nb_gl", "glob", json!({ "pattern": "**/*.md" })),
            ])),
            ScriptedTurn::Dynamic(Arc::new(|req| {
                let rev = ok(std::slice::from_ref(req), "nb_e")["rev"]
                    .as_str()
                    .unwrap()
                    .to_string();
                calls(&[
                    (
                        "nb_el",
                        "edit_lines",
                        json!({
                            "path": "%/notes/todo.md",
                            "rev": rev,
                            "start_line": 1,
                            "new_string": "- ONE"
                        }),
                    ),
                    (
                        "cp_nb_to_ws",
                        "copy",
                        json!({ "from": "%/notes/todo.md", "to": "/workspace/from_nb.md" }),
                    ),
                    (
                        "cp_ws_to_nb",
                        "copy",
                        json!({ "from": "work/data.txt", "to": "%/from_ws.txt" }),
                    ),
                    (
                        "mv_ws_to_nb",
                        "move",
                        json!({ "from": "from_nb.md", "to": "%/roundtrip.md" }),
                    ),
                    (
                        "mv_nb_to_ws",
                        "move",
                        json!({ "from": "%/from_ws.txt", "to": "returned.txt" }),
                    ),
                    (
                        "deny_same",
                        "move",
                        json!({ "from": "work/data.txt", "to": "/workspace/work/data.txt" }),
                    ),
                ])
            })),
            ScriptedTurn::Immediate(calls(&[
                (
                    "ws_check_moved",
                    "read_file",
                    json!({ "path": "returned.txt" }),
                ),
                (
                    "ws_check_gone",
                    "read_file",
                    json!({ "path": "from_nb.md" }),
                ),
                (
                    "ws_check_same",
                    "read_file",
                    json!({ "path": "work/data.txt" }),
                ),
                ("sf_ws", "send_file", json!({ "path": "returned.txt" })),
            ])),
            ScriptedTurn::Immediate(done("sandbox bridge done")),
        ],
    ));

    let rt = BorrilRuntime::builder()
        .provider(provider.clone())
        .plugin(SandboxPlugin::new(&ws_root))
        .agent(
            AgentDef::new("runner")
                .model("mock/m1")
                .plugin("sandbox")
                .with_notebook(),
        )
        .build()
        .await
        .unwrap();

    let session = rt.session("runner", "ada");
    session.run("test sandbox notebook").await.unwrap();

    let requests = provider.seen_requests();
    let tools: BTreeSet<&str> = requests[0]
        .layer1_direct_tools
        .iter()
        .map(|t| t.name.as_str())
        .collect();
    for expected in [
        "bash",
        "read_file",
        "write_file",
        "edit_file",
        "list_files",
        "edit_lines",
        "multi_edit",
        "multi_edit_lines",
        "glob",
        "grep",
        "copy",
        "move",
    ] {
        assert!(tools.contains(expected), "missing {expected} in {tools:?}");
    }
    for skipped in ["read", "write", "edit", "list"] {
        assert!(
            !tools.contains(skipped),
            "should not duplicate {skipped} alongside sandbox *_file tools"
        );
    }

    assert!(
        ok(&requests, "ws_r")["content"]
            .as_str()
            .unwrap()
            .contains("sandbox line 1")
    );
    assert!(ok(&requests, "nb_r")["rev"].is_string());
    assert_eq!(
        ok(&requests, "nb_l")["entries"],
        json!(["notes/", "notes/todo.md"])
    );
    assert_eq!(ok(&requests, "nb_gr")["results"], json!(["notes/todo.md"]));
    assert_eq!(ok(&requests, "nb_gl")["files"], json!(["notes/todo.md"]));
    ok(&requests, "nb_el");
    ok(&requests, "cp_nb_to_ws");
    ok(&requests, "cp_ws_to_nb");
    ok(&requests, "mv_ws_to_nb");
    ok(&requests, "mv_nb_to_ws");

    let (same_err, is_err) = tool_result(&requests, "deny_same");
    assert!(
        is_err && same_err.to_string().contains("same file"),
        "{same_err}"
    );

    assert!(
        ok(&requests, "ws_check_moved")["content"]
            .as_str()
            .unwrap()
            .contains("sandbox line 2")
    );
    let (_, gone_err) = tool_result(&requests, "ws_check_gone");
    assert!(gone_err, "from_nb.md should have been removed by move");
    assert!(
        ok(&requests, "ws_check_same")["content"]
            .as_str()
            .unwrap()
            .contains("sandbox line 1")
    );
    let sf_ws = ok(&requests, "sf_ws");
    let sf_ws_art = rt
        .load_artifact(sf_ws["artifact_id"].as_str().unwrap())
        .await
        .unwrap()
        .unwrap();
    assert!(sf_ws_art.content.contains("sandbox line 2"));

    assert!(session.notebook_get("from_ws.txt").await.unwrap().is_none());
    assert_eq!(
        session
            .notebook_get("roundtrip.md")
            .await
            .unwrap()
            .unwrap()
            .content,
        "- ONE\n- TWO\n"
    );

    let plain_provider = Arc::new(ScriptedProvider::new("mock", vec![done("plain")]));
    let rt_plain = BorrilRuntime::builder()
        .provider(plain_provider.clone())
        .plugin(SandboxPlugin::new(&ws_root))
        .agent(
            AgentDef::new("plain_runner")
                .model("mock/m1")
                .plugin("sandbox"),
        )
        .build()
        .await
        .unwrap();
    rt_plain
        .session("plain_runner", "ada")
        .run("hi")
        .await
        .unwrap();
    let plain_reqs = plain_provider.seen_requests();
    let plain_tools: BTreeSet<&str> = plain_reqs[0]
        .layer1_direct_tools
        .iter()
        .map(|t| t.name.as_str())
        .collect();
    assert!(!plain_tools.contains("copy") && !plain_tools.contains("move"));
    assert!(!plain_tools.contains("edit_lines") && !plain_tools.contains("grep"));

    rt_plain.shutdown().await;
    rt.shutdown().await;
    let _ = std::fs::remove_dir_all(&ws_root);
}

#[tokio::test]
async fn binary_send_file_from_coding_and_sandbox_encodes_base64_and_refuses_secrets() {
    let png_bytes: Vec<u8> = vec![
        0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0xff, 0xfe, 0x42,
    ];
    let expected_b64 = "iVBORw0KGgoA//5C";

    let root = std::env::temp_dir().join(format!(
        "borril-binary-coding-{}",
        uuid::Uuid::new_v4().simple()
    ));
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("chart.png"), &png_bytes).unwrap();
    std::fs::write(root.join(".env"), "API_KEY=sk-secret-value\n").unwrap();

    let provider = Arc::new(ScriptedProvider::from_turns(
        "mock",
        vec![
            ScriptedTurn::Immediate(calls(&[
                (
                    "sf_png",
                    "send_file",
                    json!({ "path": "chart.png", "caption": "Quarterly chart" }),
                ),
                ("sf_env", "send_file", json!({ "path": ".env" })),
            ])),
            ScriptedTurn::Immediate(done("Delivered the chart.")),
        ],
    ));

    let rt = BorrilRuntime::builder()
        .provider(provider.clone())
        .plugin(CodingPlugin::new(&root).secret_path("**/.env*"))
        .agent(
            AgentDef::new("coder")
                .model("mock/m1")
                .plugin("coding")
                .with_notebook(),
        )
        .build()
        .await
        .unwrap();

    let session = rt.session("coder", "ada");
    session
        .set_permission_mode(Some(PermissionMode::AllowAll))
        .await
        .unwrap();
    let mut handle = session.send("Send chart.png").await.unwrap();
    let mut sent = Vec::new();
    while let Some(ev) = handle.next().await {
        if let borril_runtime::AgentEvent::FileSent { .. } = ev {
            sent.push(ev);
        }
    }
    assert_eq!(sent.len(), 1, "{sent:?}");
    let borril_runtime::AgentEvent::FileSent {
        artifact_id,
        filename,
        media_type,
        encoding,
        byte_len,
        caption,
        ..
    } = &sent[0]
    else {
        unreachable!();
    };
    assert_eq!(filename, "chart.png");
    assert_eq!(media_type, "image/png");
    assert_eq!(encoding, "base64");
    assert_eq!(*byte_len, png_bytes.len());
    assert_eq!(caption.as_deref(), Some("Quarterly chart"));

    let art = rt.load_artifact(artifact_id).await.unwrap().unwrap();
    assert_eq!(art.content, expected_b64);
    assert_eq!(art.byte_len, png_bytes.len());

    let requests = provider.seen_requests();
    let sf_png = ok(&requests, "sf_png");
    assert_eq!(sf_png["encoding"], "base64");
    assert_eq!(sf_png["media_type"], "image/png");
    let (env_err, is_err) = tool_result(&requests, "sf_env");
    assert!(
        is_err && env_err.to_string().contains("secret"),
        "{env_err}"
    );

    rt.shutdown().await;
    let _ = std::fs::remove_dir_all(&root);

    let ws_root = std::env::temp_dir().join(format!(
        "borril-binary-sandbox-{}",
        uuid::Uuid::new_v4().simple()
    ));
    std::fs::create_dir_all(&ws_root).unwrap();
    let sb_provider = Arc::new(ScriptedProvider::from_turns(
        "mock",
        vec![
            ScriptedTurn::Immediate(calls(&[(
                "sf_sb",
                "send_file",
                json!({ "path": "plot.png" }),
            )])),
            ScriptedTurn::Immediate(done("Delivered sandbox plot.")),
        ],
    ));
    let rt_sb = BorrilRuntime::builder()
        .provider(sb_provider.clone())
        .plugin(SandboxPlugin::new(&ws_root))
        .agent(
            AgentDef::new("runner")
                .model("mock/m1")
                .plugin("sandbox")
                .with_notebook(),
        )
        .build()
        .await
        .unwrap();
    let sb_session = rt_sb.session("runner", "ada");
    let ws_dir = {
        use sha2::{Digest, Sha256};
        let mut hasher = Sha256::new();
        hasher.update(sb_session.instance_id().canonical().as_bytes());
        ws_root.join(format!("{:x}", hasher.finalize()))
    };
    std::fs::create_dir_all(&ws_dir).unwrap();
    std::fs::write(ws_dir.join("plot.png"), &png_bytes).unwrap();

    sb_session.run("Send plot.png").await.unwrap();
    let sb_reqs = sb_provider.seen_requests();
    let sf_sb = ok(&sb_reqs, "sf_sb");
    assert_eq!(sf_sb["encoding"], "base64");
    assert_eq!(sf_sb["media_type"], "image/png");
    let sb_art = rt_sb
        .load_artifact(sf_sb["artifact_id"].as_str().unwrap())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(sb_art.content, expected_b64);

    rt_sb.shutdown().await;
    let _ = std::fs::remove_dir_all(&ws_root);
}

#[tokio::test]
async fn coding_and_sandbox_read_support_outline_and_multi_ranges() {
    let root = std::env::temp_dir().join(format!(
        "borril-outline-coding-{}",
        uuid::Uuid::new_v4().simple()
    ));
    std::fs::create_dir_all(&root).unwrap();
    let rs_src = "use std::fmt;\n\
                  pub struct Config {\n\
                      pub port: u16,\n\
                  }\n\
                  impl Config {\n\
                      pub fn default_port() -> u16 {\n\
                          8080\n\
                      }\n\
                  }\n";
    std::fs::write(root.join("config.rs"), rs_src).unwrap();

    let provider = Arc::new(ScriptedProvider::from_turns(
        "mock",
        vec![
            ScriptedTurn::Immediate(calls(&[
                (
                    "c_out",
                    "read",
                    json!({ "path": "config.rs", "outline": true }),
                ),
                (
                    "c_rng",
                    "read",
                    json!({
                        "path": "config.rs",
                        "ranges": [
                            { "start_line": 2, "end_line": 4 },
                            { "start_line": 6, "end_line": 8 }
                        ]
                    }),
                ),
            ])),
            ScriptedTurn::Immediate(done("ok")),
        ],
    ));
    let rt = BorrilRuntime::builder()
        .provider(provider.clone())
        .plugin(CodingPlugin::new(&root))
        .agent(
            AgentDef::new("coder")
                .model("mock/m1")
                .plugin("coding")
                .with_notebook(),
        )
        .build()
        .await
        .unwrap();
    let session = rt.session("coder", "ada");
    session.run("inspect").await.unwrap();
    let reqs = provider.seen_requests();
    let c_out = ok(&reqs, "c_out");
    assert_eq!(c_out["outline"], true);
    assert_eq!(c_out["symbols"], 3);
    let c_rng = ok(&reqs, "c_rng");
    assert_eq!(c_rng["ranges"], json!([[2, 4], [6, 8]]));
    assert_eq!(c_out["rev"], c_rng["rev"]);
    assert!(
        c_rng["content"]
            .as_str()
            .unwrap()
            .contains("2\tpub struct Config {\n")
    );
    assert!(c_rng["content"].as_str().unwrap().contains("\n...\n6\t"));
    rt.shutdown().await;
    let _ = std::fs::remove_dir_all(&root);

    let ws_root = std::env::temp_dir().join(format!(
        "borril-outline-sandbox-{}",
        uuid::Uuid::new_v4().simple()
    ));
    std::fs::create_dir_all(&ws_root).unwrap();
    let sb_provider = Arc::new(ScriptedProvider::from_turns(
        "mock",
        vec![
            ScriptedTurn::Immediate(calls(&[
                (
                    "s_out",
                    "read_file",
                    json!({ "path": "worker.py", "outline": true }),
                ),
                (
                    "s_rng",
                    "read_file",
                    json!({
                        "path": "worker.py",
                        "ranges": [
                            { "start_line": 1 },
                            { "start_line": 5, "end_line": 6 }
                        ]
                    }),
                ),
            ])),
            ScriptedTurn::Immediate(done("ok")),
        ],
    ));
    let rt_sb = BorrilRuntime::builder()
        .provider(sb_provider.clone())
        .plugin(SandboxPlugin::new(&ws_root))
        .agent(
            AgentDef::new("runner")
                .model("mock/m1")
                .plugin("sandbox")
                .with_notebook(),
        )
        .build()
        .await
        .unwrap();
    let sb_session = rt_sb.session("runner", "ada");
    let ws_dir = {
        use sha2::{Digest, Sha256};
        let mut hasher = Sha256::new();
        hasher.update(sb_session.instance_id().canonical().as_bytes());
        ws_root.join(format!("{:x}", hasher.finalize()))
    };
    std::fs::create_dir_all(&ws_dir).unwrap();
    std::fs::write(
        ws_dir.join("worker.py"),
        "class Worker:\n    x = 1\n    y = 2\n\n    def run(self):\n        return self.x\n",
    )
    .unwrap();
    sb_session.run("inspect worker.py").await.unwrap();
    let sb_reqs = sb_provider.seen_requests();
    let s_out = ok(&sb_reqs, "s_out");
    assert_eq!(s_out["outline"], true);
    assert_eq!(s_out["symbols"], 2);
    assert_eq!(s_out["content"], "1\tclass Worker:\n5\t  def run(self):\n");
    let s_rng = ok(&sb_reqs, "s_rng");
    assert_eq!(s_rng["ranges"], json!([[1, 1], [5, 6]]));
    assert_eq!(
        s_rng["content"],
        "1\tclass Worker:\n...\n5\t    def run(self):\n6\t        return self.x\n"
    );
    rt_sb.shutdown().await;
    let _ = std::fs::remove_dir_all(&ws_root);
}

#[tokio::test]
async fn output_path_follows_the_rules_of_the_tool_that_writes_the_notebook() {
    for (plugin, rule) in [
        ("coding", "write(%/private/**)=deny"),
        ("sandbox", "write_file=deny"),
    ] {
        let root = std::env::temp_dir().join(format!(
            "borril-output-path-{plugin}-{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let spawn = |id: &'static str, path: &str| {
            calls(&[(
                id,
                "spawn_subagent",
                json!({ "template_id": "helper", "brief": "look", "output_path": path }),
            )])
        };
        let provider = Arc::new(ScriptedProvider::new(
            "mock",
            vec![
                spawn("denied", "private/a.md"),
                spawn("saved", "public/a.md"),
                done("findings"),
                done("ok"),
            ],
        ));
        let rt = BorrilRuntime::builder()
            .provider(provider.clone())
            .plugin(CodingPlugin::new(&root))
            .plugin(SandboxPlugin::new(&root))
            .agent(AgentDef::new("helper").model("mock/m1"))
            .agent(
                AgentDef::new("lead")
                    .model("mock/m1")
                    .plugin(plugin)
                    .with_notebook()
                    .subagents(["helper"]),
            )
            .build()
            .await
            .unwrap();
        let session = rt.session("lead", "ada");
        session
            .set_permission_mode(Some(PermissionMode::AllowAll))
            .await
            .unwrap();
        session
            .add_permission_rule(RuleScope::Developer, rule.parse().unwrap())
            .await
            .unwrap();
        session.run("delegate").await.unwrap();
        let requests = provider.seen_requests();
        let (denied, is_error) = tool_result(&requests, "denied");
        assert!(is_error && denied.to_string().contains(rule), "{denied}");
        assert_eq!(session.notebook_get("private/a.md").await.unwrap(), None);
        let (saved, is_error) = tool_result(&requests, "saved");
        if plugin == "coding" {
            assert_eq!(saved["path"], "%/public/a.md", "{saved}");
        } else {
            assert!(is_error && saved.to_string().contains(rule), "{saved}");
        }
        rt.shutdown().await;
        let _ = std::fs::remove_dir_all(&root);
    }
}

#[tokio::test]
async fn write_append_works_across_coding_sandbox_and_notebook_and_guards_secrets() {
    let root = std::env::temp_dir().join(format!(
        "borril-append-coding-{}",
        uuid::Uuid::new_v4().simple()
    ));
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join(".env"), "TOKEN=sk-real-0123456789abcdef\n").unwrap();

    let provider = Arc::new(ScriptedProvider::from_turns(
        "mock",
        vec![
            ScriptedTurn::Immediate(calls(&[
                (
                    "w1",
                    "write",
                    json!({ "path": "notes.log", "content": "one\n", "append": true }),
                ),
                (
                    "w2",
                    "write",
                    json!({ "path": "notes.log", "content": "two\n", "append": true }),
                ),
                ("r_after", "read", json!({ "path": "notes.log" })),
                (
                    "nb_a1",
                    "write",
                    json!({ "path": "%/journal.md", "content": "- a\n", "append": true }),
                ),
                (
                    "nb_a2",
                    "write",
                    json!({ "path": "%/journal.md", "content": "- b\n", "append": true }),
                ),
                (
                    "bad_env",
                    "write",
                    json!({ "path": ".env", "content": "API_KEY=***\n", "append": true }),
                ),
            ])),
            ScriptedTurn::Immediate(done("ok")),
        ],
    ));
    let rt = BorrilRuntime::builder()
        .provider(provider.clone())
        .plugin(CodingPlugin::new(&root).secret_path("**/.env*"))
        .agent(
            AgentDef::new("coder")
                .model("mock/m1")
                .plugin("coding")
                .with_notebook(),
        )
        .build()
        .await
        .unwrap();
    let session = rt.session("coder", "ada");
    session
        .set_permission_mode(Some(PermissionMode::AllowAll))
        .await
        .unwrap();
    session.run("append test").await.unwrap();

    let reqs = provider.seen_requests();
    let w1 = ok(&reqs, "w1");
    assert_eq!(w1["created"], true);
    assert_eq!(w1["appended"], true);
    let w2 = ok(&reqs, "w2");
    assert_eq!(w2["created"], false);
    assert_eq!(w2["appended"], true);
    assert_eq!(w2["total_bytes"], 8);
    let r_after = ok(&reqs, "r_after");
    assert_eq!(w2["rev"], r_after["rev"]);
    assert_eq!(r_after["content"], "1\tone\n2\ttwo\n");
    assert_eq!(
        session
            .notebook_get("journal.md")
            .await
            .unwrap()
            .unwrap()
            .content,
        "- a\n- b\n"
    );
    let (_, bad_env_err) = tool_result(&reqs, "bad_env");
    assert!(
        bad_env_err,
        "appending *** placeholder into secret file must fail"
    );
    rt.shutdown().await;
    let _ = std::fs::remove_dir_all(&root);

    let ws_root = std::env::temp_dir().join(format!(
        "borril-append-sandbox-{}",
        uuid::Uuid::new_v4().simple()
    ));
    std::fs::create_dir_all(&ws_root).unwrap();
    let sb_provider = Arc::new(ScriptedProvider::from_turns(
        "mock",
        vec![
            ScriptedTurn::Immediate(calls(&[
                (
                    "sw1",
                    "write_file",
                    json!({ "path": "out.log", "content": "alpha\n", "append": true }),
                ),
                (
                    "sw2",
                    "write_file",
                    json!({ "path": "out.log", "content": "beta\n", "append": true }),
                ),
                ("sr", "read_file", json!({ "path": "out.log" })),
                (
                    "s_bin",
                    "write_file",
                    json!({ "path": "raw.bin", "content": "more", "append": true }),
                ),
            ])),
            ScriptedTurn::Immediate(done("ok")),
        ],
    ));
    let rt_sb = BorrilRuntime::builder()
        .provider(sb_provider.clone())
        .plugin(SandboxPlugin::new(&ws_root))
        .agent(
            AgentDef::new("runner")
                .model("mock/m1")
                .plugin("sandbox")
                .with_notebook(),
        )
        .build()
        .await
        .unwrap();
    let sb_session = rt_sb.session("runner", "ada");
    let ws_dir = {
        use sha2::{Digest, Sha256};
        let mut hasher = Sha256::new();
        hasher.update(sb_session.instance_id().canonical().as_bytes());
        ws_root.join(format!("{:x}", hasher.finalize()))
    };
    std::fs::create_dir_all(&ws_dir).unwrap();
    std::fs::write(ws_dir.join("raw.bin"), [0x00u8, 0x01, 0x02]).unwrap();

    sb_session.run("sandbox append").await.unwrap();
    let sb_reqs = sb_provider.seen_requests();
    assert_eq!(ok(&sb_reqs, "sw1")["created"], true);
    let sw2 = ok(&sb_reqs, "sw2");
    assert_eq!(sw2["appended"], true);
    assert_eq!(sw2["total_bytes"], 11);
    assert_eq!(ok(&sb_reqs, "sr")["content"], "alpha\nbeta\n");
    let (_, bin_err) = tool_result(&sb_reqs, "s_bin");
    assert!(bin_err, "appending text to a binary file must be refused");
    rt_sb.shutdown().await;
    let _ = std::fs::remove_dir_all(&ws_root);
}

#[tokio::test]
async fn tail_read_and_notebook_only_delete_work_across_coding_and_sandbox() {
    let root = std::env::temp_dir().join(format!(
        "borril-tail-del-coding-{}",
        uuid::Uuid::new_v4().simple()
    ));
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("server.log"), "l1\nl2\nl3\nl4\nl5\n").unwrap();

    let provider = Arc::new(ScriptedProvider::from_turns(
        "mock",
        vec![
            ScriptedTurn::Immediate(calls(&[
                ("t_proj", "read", json!({ "path": "server.log", "tail": 2 })),
                ("f_proj", "read", json!({ "path": "server.log" })),
                ("del_nb", "delete", json!({ "path": "%/scratch.md" })),
                ("del_host", "delete", json!({ "path": "server.log" })),
            ])),
            ScriptedTurn::Immediate(done("ok")),
        ],
    ));
    let rt = BorrilRuntime::builder()
        .provider(provider.clone())
        .plugin(CodingPlugin::new(&root))
        .agent(
            AgentDef::new("coder")
                .model("mock/m1")
                .plugin("coding")
                .with_notebook(),
        )
        .build()
        .await
        .unwrap();
    let session = rt.session("coder", "ada");
    session
        .notebook_put("scratch.md", "temp notes\n", false)
        .await
        .unwrap();
    session.run("tail and delete").await.unwrap();

    let reqs = provider.seen_requests();
    let t_proj = ok(&reqs, "t_proj");
    let f_proj = ok(&reqs, "f_proj");
    assert_eq!(t_proj["first_line"], 4);
    assert_eq!(t_proj["last_line"], 5);
    assert_eq!(t_proj["total_lines"], 5);
    assert_eq!(t_proj["rev"], f_proj["rev"]);
    assert_eq!(t_proj["content"], "4\tl4\n5\tl5\n");
    assert_eq!(ok(&reqs, "del_nb")["deleted"], true);
    assert!(session.notebook_get("scratch.md").await.unwrap().is_none());
    let (_, host_del_err) = tool_result(&reqs, "del_host");
    assert!(host_del_err, "delete must refuse host paths without %/");
    assert!(
        root.join("server.log").exists(),
        "host file must remain untouched"
    );
    rt.shutdown().await;
    let _ = std::fs::remove_dir_all(&root);

    let ws_root = std::env::temp_dir().join(format!(
        "borril-tail-del-sandbox-{}",
        uuid::Uuid::new_v4().simple()
    ));
    std::fs::create_dir_all(&ws_root).unwrap();
    let sb_provider = Arc::new(ScriptedProvider::from_turns(
        "mock",
        vec![
            ScriptedTurn::Immediate(calls(&[
                ("t_ws", "read_file", json!({ "path": "run.log", "tail": 2 })),
                ("del_nb", "delete", json!({ "path": "%/tmp.md" })),
                ("del_ws", "delete", json!({ "path": "run.log" })),
            ])),
            ScriptedTurn::Immediate(done("ok")),
        ],
    ));
    let rt_sb = BorrilRuntime::builder()
        .provider(sb_provider.clone())
        .plugin(SandboxPlugin::new(&ws_root))
        .agent(
            AgentDef::new("runner")
                .model("mock/m1")
                .plugin("sandbox")
                .with_notebook(),
        )
        .build()
        .await
        .unwrap();
    let sb_session = rt_sb.session("runner", "ada");
    sb_session
        .notebook_put("tmp.md", "scratch\n", false)
        .await
        .unwrap();
    let ws_dir = {
        use sha2::{Digest, Sha256};
        let mut hasher = Sha256::new();
        hasher.update(sb_session.instance_id().canonical().as_bytes());
        ws_root.join(format!("{:x}", hasher.finalize()))
    };
    std::fs::create_dir_all(&ws_dir).unwrap();
    std::fs::write(ws_dir.join("run.log"), "a\nb\nc\nd\n").unwrap();

    sb_session.run("sandbox tail and delete").await.unwrap();
    let sb_reqs = sb_provider.seen_requests();
    let t_ws = ok(&sb_reqs, "t_ws");
    assert_eq!(t_ws["first_line"], 3);
    assert_eq!(t_ws["last_line"], 4);
    assert_eq!(t_ws["content"], "3\tc\n4\td\n");
    assert_eq!(ok(&sb_reqs, "del_nb")["deleted"], true);
    let (_, ws_del_err) = tool_result(&sb_reqs, "del_ws");
    assert!(ws_del_err, "delete must refuse workspace paths without %/");
    assert!(ws_dir.join("run.log").exists());
    rt_sb.shutdown().await;
    let _ = std::fs::remove_dir_all(&ws_root);
}
