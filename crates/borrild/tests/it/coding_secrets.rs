use borril_kernel::{PermissionMode, ProjectedBlock, ProjectedRequest, StopReason, TokenUsage};
use borril_providers::{ProviderEvent, ScriptedProvider};
use borril_runtime::{AgentDef, BorrilRuntime, OutputHygiene, SqliteStore};
use borrild::launch::DaemonOptions;
use serde_json::{Value, json};
use std::path::PathBuf;
use std::sync::Arc;

const KEY: &str = "correct-horse-battery-4242";

fn prepare(args: &[&str]) -> Result<DaemonOptions, String> {
    let mut opts = DaemonOptions::parse(args.iter().map(|s| s.to_string()))?.expect("not --help");
    opts.prepare()?;
    Ok(opts)
}

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("borrild_{name}_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn call(id: &str, name: &str, args: Value) -> Vec<ProviderEvent> {
    vec![
        ProviderEvent::ToolCallReady {
            index: 0,
            call_id: id.into(),
            name: name.into(),
            args,
        },
        ProviderEvent::Completed {
            stop_reason: StopReason::ToolUse,
            usage: TokenUsage::default(),
        },
    ]
}

fn done() -> Vec<ProviderEvent> {
    vec![
        ProviderEvent::TextDelta("done".into()),
        ProviderEvent::Completed {
            stop_reason: StopReason::EndTurn,
            usage: TokenUsage::default(),
        },
    ]
}

fn result(requests: &[ProjectedRequest], id: &str) -> (String, bool) {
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
            } if call_id == id => Some((
                borril_kernel::unmark_untrusted(content).to_string(),
                *is_error,
            )),
            _ => None,
        })
        .unwrap_or_else(|| panic!("no tool result for {id}"))
}

#[test]
fn coding_secret_paths_come_from_the_config_file_and_the_flags() {
    let dir = scratch("coding_secret_cfg");
    let path = dir.join("borril.toml");
    std::fs::write(
        &path,
        "[daemon]\ncoding_secret_paths = [\"secrets/**\", \"~/.aws/**\"]\n",
    )
    .unwrap();
    let opts = prepare(&[
        "--config",
        path.to_str().unwrap(),
        "--coding-secret-path",
        "**/*.pem",
        "--coding-secret-path",
        "config/prod.toml",
    ])
    .unwrap();
    assert_eq!(
        opts.builtin_plugins.coding_secret_paths,
        ["secrets/**", "~/.aws/**", "**/*.pem", "config/prod.toml"]
    );
    assert!(prepare(&["--coding-secret-path"]).is_err());
    assert!(prepare(&["--coding-secret-path", " "]).is_err());
    std::fs::write(&path, "[daemon]\ncoding_secret_paths = [\"\"]\n").unwrap();
    let error = prepare(&["--config", path.to_str().unwrap()]).unwrap_err();
    assert!(error.contains("coding_secret_paths"), "{error}");
    std::fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test]
async fn a_coding_secret_path_masks_its_values_and_keeps_bash_from_printing_it() {
    let dir = scratch("coding_secret_run");
    let project = dir.join("proj");
    std::fs::create_dir_all(project.join("secrets")).unwrap();
    std::fs::create_dir_all(project.join("src")).unwrap();
    std::fs::write(
        project.join("secrets/prod.conf"),
        format!("API_KEY={KEY}\n"),
    )
    .unwrap();
    std::fs::write(
        project.join("src/client.py"),
        format!("token = \"{KEY}\"\n"),
    )
    .unwrap();
    let opts = prepare(&[
        "--coding-root",
        project.to_str().unwrap(),
        "--coding-secret-path",
        "secrets/**",
        "--no-coding-checkpoints",
    ])
    .unwrap();

    let provider = Arc::new(ScriptedProvider::new(
        "scripted",
        vec![
            call("secret", "read", json!({ "path": "secrets/prod.conf" })),
            call("source", "read", json!({ "path": "src/client.py" })),
            call("cat", "bash", json!({ "command": "cat secrets/prod.conf" })),
            done(),
        ],
    ));
    let rt = BorrilRuntime::new(
        Arc::new(SqliteStore::open_in_memory().unwrap()),
        OutputHygiene::default(),
    );
    rt.register_provider(provider.clone()).await;
    borrild::register_builtin_plugins(&rt, &opts.builtin_plugins)
        .await
        .unwrap();
    let template = AgentDef::new("coder")
        .model("scripted/demo-1")
        .into_template_spec(&Default::default(), None)
        .unwrap();
    rt.register_template_with_plugins(template, &["coding".into()], Default::default())
        .await
        .unwrap();
    rt.set_template_permission_mode("coder", PermissionMode::AllowAll)
        .unwrap();
    rt.session("coder", "u").run("work").await.unwrap();
    rt.shutdown().await;

    let requests = provider.seen_requests();
    let (secret, failed) = result(&requests, "secret");
    assert!(!failed, "{secret}");
    assert!(secret.contains("API_KEY=***"), "{secret}");
    assert!(!secret.contains(KEY), "{secret}");
    let (source, failed) = result(&requests, "source");
    assert!(!failed, "{source}");
    assert!(source.contains("token = "), "{source}");
    assert!(!source.contains(KEY), "{source}");
    let (cat, failed) = result(&requests, "cat");
    assert!(failed, "{cat}");
    assert!(cat.contains("holds secrets"), "{cat}");
    assert!(!cat.contains(KEY), "{cat}");
    std::fs::remove_dir_all(&dir).unwrap();
}
