use borril_kernel::{InstructionBlock, InstructionSource, PromptLayers, TimeSettings};
use serde::{Deserialize, Serialize};

const DEFAULT_BASE: &str = include_str!("../prompts/base/default.md");
const MINIMAL_BASE: &str = include_str!("../prompts/base/minimal.md");
const TIMESTAMPS_NOTE: &str = include_str!("../prompts/environment_timestamps.md");

/// The harness rules at the start of every system prompt: identity, persistence, tool errors,
/// parallel calls, when to ask, untrusted data and Borril's notices.
///
/// On the wire a preset is a string (`"default"`, `"minimal"` or `"none"`) and your own text
/// is `{"custom": "..."}`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BasePrompt {
    /// Borril's built-in rules, written for any kind of agent.
    #[default]
    Default,
    /// A short version: identity, persistence, tool errors and untrusted data.
    Minimal,
    /// No base rules. The prompt starts with the purpose or the instructions.
    None,
    /// Your own text in place of Borril's rules.
    Custom(String),
}

impl BasePrompt {
    /// Returns the text this choice puts at the start of the system prompt.
    pub fn text(&self) -> &str {
        match self {
            Self::Default => DEFAULT_BASE,
            Self::Minimal => MINIMAL_BASE,
            Self::None => "",
            Self::Custom(text) => text,
        }
    }
}

/// The `<environment>` block at the end of the system prompt.
///
/// Whatever the choice, plugins the agent enables add their own lines after it, such as the
/// coding plugin's working directory, platform and shell.
///
/// On the wire a preset is a string (`"default"` or `"none"`) and your own text is
/// `{"custom": "..."}`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EnvironmentPrompt {
    /// The surface, when one is set, and how to read the time stamps when they are on.
    #[default]
    Default,
    /// No environment block.
    None,
    /// Your own text inside the block.
    Custom(String),
}

/// Instructions that come with a project or an app, such as the contents of an `AGENTS.md`
/// file. They rank below the base rules and the agent's own instructions.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectInstructions {
    /// Where the text came from, such as `AGENTS.md`. The model sees it.
    pub source: String,
    /// The instructions.
    pub text: String,
}

impl ProjectInstructions {
    /// Creates a block of project instructions read from `source`.
    pub fn new(source: impl Into<String>, text: impl Into<String>) -> Self {
        Self {
            source: source.into(),
            text: text.into(),
        }
    }
}

/// How an agent's built-in prompt layers are chosen. The defaults give every agent Borril's
/// base rules and an environment block.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PromptSettings {
    /// The harness rules at the start of the prompt.
    pub base_prompt: BasePrompt,
    /// One line saying who the agent serves and what for, shown right after the base rules.
    pub purpose: Option<String>,
    /// Project or app instructions, ranked below the base rules and the role.
    pub project_instructions: Vec<ProjectInstructions>,
    /// The environment block at the end of the prompt.
    pub environment: EnvironmentPrompt,
    /// Where the agent is used, such as `a chat app` or `a terminal`. Shown in the default
    /// environment block.
    pub surface: Option<String>,
}

impl PromptSettings {
    /// Resolves the choices to the text a template carries. `time` decides whether the
    /// default environment block explains the message stamps.
    pub fn resolve(&self, time: &TimeSettings) -> PromptLayers {
        let purpose = self
            .purpose
            .as_deref()
            .map(str::trim)
            .filter(|p| !p.is_empty())
            .map(str::to_string);
        let app_instructions = self
            .project_instructions
            .iter()
            .filter(|block| !block.text.trim().is_empty())
            .map(|block| InstructionBlock {
                kind: InstructionSource::Project,
                source: block.source.clone(),
                text: block.text.clone(),
            })
            .collect();
        let environment = match &self.environment {
            EnvironmentPrompt::None => String::new(),
            EnvironmentPrompt::Custom(text) => text.trim_end().to_string(),
            EnvironmentPrompt::Default => {
                let mut lines = Vec::new();
                if let Some(surface) = self.surface.as_deref().map(str::trim)
                    && !surface.is_empty()
                {
                    lines.push(format!("Surface: {surface}"));
                }
                if time.timestamps {
                    lines.push(TIMESTAMPS_NOTE.trim_end().to_string());
                }
                lines.join("\n")
            }
        };
        PromptLayers {
            base: self.base_prompt.text().trim_end().to_string(),
            purpose,
            app_instructions,
            environment,
        }
    }
}

pub(crate) fn add_plugin_instructions(prompt: &mut PromptLayers, plugin: &str, text: &str) {
    if text.trim().is_empty() {
        return;
    }
    let block = InstructionBlock {
        kind: InstructionSource::Plugin,
        source: plugin.to_string(),
        text: borril_kernel::mask_text(text),
    };
    if !prompt.app_instructions.contains(&block) {
        let at = prompt
            .app_instructions
            .iter()
            .position(|b| b.kind == InstructionSource::Project)
            .unwrap_or(prompt.app_instructions.len());
        prompt.app_instructions.insert(at, block);
    }
}

pub(crate) fn add_project_instructions(prompt: &mut PromptLayers, source: &str, text: &str) {
    if text.trim().is_empty() {
        return;
    }
    let block = InstructionBlock {
        kind: InstructionSource::Project,
        source: source.to_string(),
        text: borril_kernel::mask_text(text),
    };
    if !prompt.app_instructions.contains(&block) {
        prompt.app_instructions.push(block);
    }
}

pub(crate) fn add_plugin_environment(prompt: &mut PromptLayers, text: &str) {
    let text = borril_kernel::mask_text(text);
    let text = text.trim();
    if text.is_empty() || format!("\n{}\n", prompt.environment).contains(&format!("\n{text}\n")) {
        return;
    }
    if !prompt.environment.is_empty() {
        prompt.environment.push('\n');
    }
    prompt.environment.push_str(text);
}

pub(crate) type SessionContextSource = std::sync::Arc<dyn Fn() -> Vec<String> + Send + Sync>;

pub(crate) type SecretSource =
    std::sync::Arc<dyn Fn(&[(String, serde_json::Value)]) -> Vec<(String, String)> + Send + Sync>;

const SESSION_CONTEXT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

enum SessionContextResult {
    Lines(Vec<String>),
    Failed(String),
    TimedOut,
}

pub(crate) async fn epoch_facts(
    sources: &[SessionContextSource],
    timezone: Option<&str>,
    now_ms: u64,
) -> borril_kernel::EpochFacts {
    let tasks = sources.iter().cloned().map(|source| async move {
        let task = tokio::task::spawn_blocking(move || source());
        match tokio::time::timeout(SESSION_CONTEXT_TIMEOUT, task).await {
            Ok(Ok(lines)) => SessionContextResult::Lines(lines),
            Ok(Err(error)) => SessionContextResult::Failed(error.to_string()),
            Err(_) => SessionContextResult::TimedOut,
        }
    });
    let results = futures::future::join_all(tasks).await;
    let mut environment = Vec::new();
    for result in results {
        match result {
            SessionContextResult::Lines(lines) => {
                environment.extend(lines.iter().map(|line| borril_kernel::mask_text(line)));
            }
            SessionContextResult::Failed(error) => {
                tracing::warn!(error = %error, "a session context source failed");
            }
            SessionContextResult::TimedOut => {
                tracing::warn!("a session context source took too long and was left out");
            }
        }
    }
    borril_kernel::EpochFacts {
        now_ms,
        zone: crate::time::zone_offset_at(timezone, now_ms),
        environment,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plugin_environment_lines_are_added_once() {
        let mut prompt = PromptLayers {
            environment: "Surface: a terminal".into(),
            ..Default::default()
        };
        let block = "Working directory: /p\nPlatform: linux (x86_64)\nShell: bash";
        add_plugin_environment(&mut prompt, block);
        add_plugin_environment(&mut prompt, block);
        assert_eq!(prompt.environment, format!("Surface: a terminal\n{block}"));
    }
}
