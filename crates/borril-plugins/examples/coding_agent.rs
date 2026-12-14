//! A coding agent that works on a copy of your project in a sandbox, embedded in a Rust host.
//!
//! The host mounts the project read-only inside the sandbox. The agent copies it into its own
//! workspace, makes the change, runs the tests with `bash`, and ends with a diff. It can't
//! touch the original or reach the network, and each command runs under CPU, memory and
//! process limits. A ten-minute turn budget keeps it from grinding. The conversation is stored
//! in `coder.db` and the workspace is kept, so running again on the same project continues
//! the work.
//!
//! Needs bubblewrap (`bwrap`).
//!
//! ```sh
//! ANTHROPIC_API_KEY=... cargo run -p borril-plugins --example coding_agent -- \
//!     ~/src/my-project "The date parser rejects ISO week dates. Fix it and add a test."
//! ```

use borril_plugins::SandboxPlugin;
use borril_runtime::prelude::*;
use std::io::Write;
use std::time::Duration;

const INSTRUCTIONS: &str = "You are a careful software engineer. The user's project is \
    mounted read-only; copy it into your workspace and work on the copy. Run the tests before \
    you call a task done. Finish with a short summary and `diff -ru` against the original.";

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args().skip(1);
    let (Some(project), Some(task)) = (args.next(), args.next()) else {
        return Err("usage: coding_agent <project-dir> <task>".into());
    };
    let project = std::fs::canonicalize(project)?;
    let key = project.file_name().unwrap_or_default().to_string_lossy();

    let sandbox = SandboxPlugin::new(std::env::current_dir()?.join("coder-workspaces"))
        .read_only_path(&project);
    let workspace = sandbox.workspace_dir(&InstanceId::new("coder", key.as_ref()));

    let runtime = BorrilRuntime::builder()
        .sqlite_file("coder.db")
        .providers_from_catalog()
        .plugin(sandbox)
        .agent(
            AgentDef::new("coder")
                .model("anthropic/claude-sonnet-5-5")
                .instructions(INSTRUCTIONS)
                .plugin("sandbox")
                .max_steps(60)
                .time(TimeSettings {
                    turn_budget: Some(Duration::from_secs(600)),
                    ..TimeSettings::default()
                }),
        )
        .build()
        .await?;

    let session = runtime.session("coder", key.as_ref());
    let message = format!("The project is at {}. {task}", project.display());
    let mut turn = session.send(message).await?;
    while let Some(event) = turn.next().await {
        match event {
            AgentEvent::ToolCallStarted {
                tool_name, args, ..
            } => {
                let args: String = args.to_string().chars().take(100).collect();
                eprintln!("[{tool_name}] {args}");
            }
            AgentEvent::MessageDelta { delta, .. } => {
                print!("{delta}");
                std::io::stdout().flush()?;
            }
            AgentEvent::TurnFinished {
                outcome: TurnOutcome::Failed { detail, .. },
                ..
            } => eprintln!("\nThe turn failed: {detail}"),
            _ => {}
        }
    }
    println!("\n\nThe agent's workspace: {}", workspace.display());

    runtime.shutdown().await;
    Ok(())
}
