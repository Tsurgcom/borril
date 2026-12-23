use borril_kernel::{ProjectedBlock, StopReason};
use borril_providers::{ProviderEvent, ScriptedProvider, http_common::render_layer1_system};
use borril_runtime::prelude::*;
use borril_runtime::skills::{FileSkillCatalog, FileSkillError};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use uuid::Uuid;

struct Fixture(PathBuf);

impl Fixture {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!("borril-file-skills-{}", Uuid::new_v4()));
        fs::create_dir(&path).unwrap();
        Self(path)
    }

    fn write(&self, path: &str, contents: &str) {
        let path = self.0.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, contents).unwrap();
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn discovers_validated_skills_in_name_order() {
    let fixture = Fixture::new();
    fixture.write("zebra/SKILL.md", "---\nname: zebra\ndescription: >-\n  Inspect the fixture.\n  Report the result.\nmetadata:\n  owner: test\n---\n\nDetailed instructions.\n");
    fixture.write("alpaca/SKILL.md", "\u{feff}---\r\nname: alpaca\r\ndescription: 'Test: alternative line endings'\r\n---\r\n\r\nRead the example.\r\n");
    fixture.write("unrelated/README.md", "This is not a skill.");
    let catalog = FileSkillCatalog::discover(fixture.path()).unwrap();
    assert_eq!(catalog.names().collect::<Vec<_>>(), ["alpaca", "zebra"]);
    let zebra = catalog.summary("zebra").unwrap();
    assert_eq!(zebra.summary, "Inspect the fixture. Report the result.");
    assert_eq!(zebra.body_md.as_deref(), Some("Detailed instructions."));
    assert!(matches!(
        AgentDef::new("demo").file_skill(&catalog, "missing"),
        Err(FileSkillError::Missing(_))
    ));
    assert!(matches!(
        AgentDef::new("demo")
            .file_skill(&catalog, "zebra")
            .unwrap()
            .pinned_file_skill(&catalog, "zebra"),
        Err(FileSkillError::Duplicate(_))
    ));
}

#[test]
fn rejects_invalid_metadata_and_regular_file_limits() {
    let fixture = Fixture::new();
    fixture.write(
        "count-files/SKILL.md",
        "---\nname: wrong-name\ndescription: Count files\n---\nCount them.\n",
    );
    assert!(matches!(
        FileSkillCatalog::discover(fixture.path()),
        Err(FileSkillError::Invalid { .. })
    ));
    fixture.write(
        "count-files/SKILL.md",
        "---\nname: count-files\n---\nCount them.\n",
    );
    assert!(matches!(
        FileSkillCatalog::discover(fixture.path()),
        Err(FileSkillError::Invalid { .. })
    ));
    fixture.write("count-files/SKILL.md", &"x".repeat(16 * 1024 + 1));
    assert!(
        FileSkillCatalog::discover(fixture.path())
            .unwrap_err()
            .to_string()
            .contains("exceeds")
    );
}

#[cfg(unix)]
#[test]
fn rejects_symlinked_skill_files_and_resources() {
    let fixture = Fixture::new();
    fixture.write(
        "target.md",
        "---\nname: selected\ndescription: Example\n---\nRead.",
    );
    fs::create_dir(fixture.path().join("selected")).unwrap();
    let link = fixture.path().join("selected/SKILL.md");
    std::os::unix::fs::symlink("../target.md", &link).unwrap();
    assert!(matches!(
        FileSkillCatalog::discover(fixture.path()),
        Err(FileSkillError::Invalid { .. })
    ));
    fs::remove_file(link).unwrap();
    fixture.write(
        "selected/SKILL.md",
        "---\nname: selected\ndescription: Example\n---\nRead.",
    );
    fs::create_dir(fixture.path().join("selected/references")).unwrap();
    std::os::unix::fs::symlink(
        "../../target.md",
        fixture.path().join("selected/references/data.md"),
    )
    .unwrap();
    assert!(matches!(
        FileSkillCatalog::discover(fixture.path()),
        Err(FileSkillError::Invalid { .. })
    ));
}

#[cfg(unix)]
#[test]
fn following_links_loads_linked_skills_and_resources_but_not_refused_targets() {
    use std::os::unix::fs::symlink;
    let fixture = Fixture::new();
    let skill = |name: &str| format!("---\nname: {name}\ndescription: Example\n---\nRead.");
    fixture.write("shared/team/SKILL.md", &skill("team"));
    fixture.write("shared/team/references/guide.md", "Guide.");
    fixture.write("shared/solo.md", &skill("solo"));
    fixture.write("shared/data.json", "{}");
    fixture.write("skills/local/SKILL.md", &skill("local"));
    fixture.write("skills/local/references/own.md", "Own.");
    fixture.write("secret/creds.json", "{\"key\": \"x\"}");
    let root = fixture.path().join("skills");
    fs::create_dir(root.join("solo")).unwrap();
    symlink(fixture.path().join("shared/team"), root.join("team")).unwrap();
    symlink(
        fixture.path().join("shared/solo.md"),
        root.join("solo/SKILL.md"),
    )
    .unwrap();
    symlink(
        fixture.path().join("shared/data.json"),
        root.join("local/references/data.json"),
    )
    .unwrap();
    symlink(&root, root.join("local/references/loop")).unwrap();
    symlink(fixture.path().join("missing"), root.join("gone")).unwrap();

    assert!(FileSkillCatalog::discover(&root).is_err());
    let allow_all = |_: &Path| true;
    let catalog = FileSkillCatalog::discover_following_links(&root, &allow_all).unwrap();
    assert_eq!(
        catalog.names().collect::<Vec<_>>(),
        ["local", "solo", "team"]
    );
    let local = catalog.resources("local").unwrap();
    assert_eq!(
        local.keys().map(String::as_str).collect::<Vec<_>>(),
        ["references/data.json", "references/own.md"]
    );
    assert_eq!(
        catalog
            .resources("team")
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect::<Vec<_>>(),
        ["references/guide.md"]
    );

    symlink(
        fixture.path().join("secret/creds.json"),
        root.join("team/references/creds.json"),
    )
    .unwrap();
    let secret = fs::canonicalize(fixture.path().join("secret")).unwrap();
    let refuse_secret = |path: &Path| !path.starts_with(&secret);
    assert!(matches!(
        FileSkillCatalog::discover_following_links(&root, &refuse_secret),
        Err(FileSkillError::Invalid { .. })
    ));
}

fn tool_turn(call_id: &str, name: &str, args: serde_json::Value) -> Vec<ProviderEvent> {
    vec![
        ProviderEvent::ToolCallReady {
            index: 0,
            call_id: call_id.into(),
            name: name.into(),
            args,
        },
        ProviderEvent::Completed {
            stop_reason: StopReason::ToolUse,
            usage: TokenUsage::default(),
        },
    ]
}

#[tokio::test]
async fn a_file_skill_and_its_snapshot_are_accessible_only_on_the_selected_agent() {
    let fixture = Fixture::new();
    fixture.write("selected/SKILL.md", "---\nname: selected\ndescription: Selected summary\nallowed-tools: other_tool\n---\nRead the selected instructions. See [example](references/example.md).\n");
    fixture.write(
        "selected/references/example.md",
        "Original scoped resource.",
    );
    fixture.write(
        "separate/SKILL.md",
        "---\nname: separate\ndescription: Another summary\n---\nSeparate instructions.",
    );
    fixture.write("separate/references/example.md", "Separate resource.");
    let catalog = FileSkillCatalog::discover(fixture.path()).unwrap();
    fixture.write(
        "selected/references/example.md",
        "Changed on disk after discovery.",
    );

    let provider = Arc::new(ScriptedProvider::new(
        "demo",
        vec![
            tool_turn("load", "load_skill", json!({"skill_id": "selected"})),
            tool_turn(
                "list",
                "read_skill_resource",
                json!({"skill_id": "selected"}),
            ),
            tool_turn(
                "read",
                "read_skill_resource",
                json!({"skill_id": "selected", "path": "references/example.md"}),
            ),
            tool_turn(
                "denied",
                "read_skill_resource",
                json!({"skill_id": "separate", "path": "references/example.md"}),
            ),
            vec![
                ProviderEvent::TextDelta("Done.".into()),
                ProviderEvent::Completed {
                    stop_reason: StopReason::EndTurn,
                    usage: TokenUsage::default(),
                },
            ],
        ],
    ));
    let runtime = BorrilRuntime::builder()
        .provider(provider.clone())
        .agent(
            AgentDef::new("reviewer")
                .model("demo/model")
                .file_skill(&catalog, "selected")
                .unwrap(),
        )
        .agent(
            AgentDef::new("other")
                .model("demo/model")
                .pinned_file_skill(&catalog, "separate")
                .unwrap(),
        )
        .build()
        .await
        .unwrap();
    let outcome = runtime
        .session("reviewer", "first")
        .run("Review the example.")
        .await
        .unwrap();
    assert!(matches!(outcome.outcome, TurnOutcome::Completed { .. }));
    let requests = provider.seen_requests();
    let prompt = render_layer1_system(&requests[0]);
    assert!(prompt.contains("Selected summary"));
    assert!(!prompt.contains("selected instructions"));
    assert!(!prompt.contains("Another summary"));
    assert_eq!(
        requests[0]
            .layer1_direct_tools
            .iter()
            .map(|tool| tool.name.as_str())
            .collect::<Vec<_>>(),
        ["read_skill_resource", "load_skill"]
    );
    let last = requests.last().unwrap();
    let results = last
        .layer3_messages
        .iter()
        .flat_map(|message| &message.blocks)
        .filter_map(|block| {
            if let ProjectedBlock::ToolResult {
                call_id,
                content,
                is_error,
                ..
            } = block
            {
                Some((
                    call_id.as_str(),
                    (borril_kernel::unmark_untrusted(content), *is_error),
                ))
            } else {
                None
            }
        })
        .collect::<std::collections::HashMap<_, _>>();
    assert!(!results["load"].1);
    let body = results["load"].0["body_md"].as_str().unwrap();
    assert!(body.contains("Read the selected instructions."));
    assert!(body.contains("references/example.md"));
    assert_eq!(results["list"].0["paths"], json!(["references/example.md"]));
    assert_eq!(results["read"].0["content"], "Original scoped resource.");
    assert!(results["denied"].1);
    assert!(
        !results["denied"]
            .0
            .to_string()
            .contains("Separate resource.")
    );
    runtime.shutdown().await;
}
