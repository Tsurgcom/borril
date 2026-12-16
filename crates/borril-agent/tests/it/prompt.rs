use crate::support::{Project, agent, text};
use borril_agent::AgentConfig;
use borril_providers::http_common::render_layer1_system;
use borril_runtime::PermissionMode;
use std::path::PathBuf;

fn check_snapshot(name: &str, rendered: &str) {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/it/prompt_snapshots")
        .join(format!("{name}.txt"));
    if std::env::var_os("BORRIL_BLESS").is_some() {
        std::fs::write(&path, rendered).unwrap();
    }
    let expected = std::fs::read_to_string(&path).unwrap_or_else(|e| {
        panic!(
            "{}: {e}; run with BORRIL_BLESS=1 to write it",
            path.display()
        )
    });
    assert_eq!(
        rendered, expected,
        "the agent's rendered system prompt changed; if that is intended, run with BORRIL_BLESS=1 and review the diff"
    );
}

#[tokio::test]
async fn the_full_rendered_prompt_is_pinned() {
    let project = Project::new(&[("AGENTS.md", "Run `make check` before you finish.\n")]);
    let a = agent(
        &project,
        &AgentConfig::default(),
        PermissionMode::Ask,
        &[],
        vec![text("Hello.")],
    )
    .await;
    a.session.run("hi").await.unwrap();
    let request = a.provider.seen_requests().remove(0);
    let rendered = render_layer1_system(&request)
        .replace(&project.root.display().to_string(), "<project>")
        .replace(std::env::consts::OS, "<os>")
        .replace(std::env::consts::ARCH, "<arch>");
    assert!(rendered.contains(borril_agent::INSTRUCTIONS.trim()));
    assert!(rendered.contains("make check"));
    for name in ["Borril", "Anthropic", "OpenAI", "Claude"] {
        let own = rendered.replace(borril_runtime::BasePrompt::Default.text(), "");
        assert!(!own.contains(name), "the prompt names {name}");
    }
    check_snapshot("agent", &rendered);
}
