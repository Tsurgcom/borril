//! The choices the menu offers for commands and their arguments, and which one is current.

use super::Ui;
use super::commands::{COMMANDS, command_spec, ui_command};
use super::options::AcceptEdits;
use super::reports::effort_choices;
use crate::editor::MenuItem;
use crate::sanitize::clean_line;
use crate::screen::{Output, Tone};
use borril_kernel::PermissionMode;
use borril_runtime::{CommandInfo, CommandKind};
use std::collections::{HashMap, HashSet};
use std::io::Write;

impl<W: Write> Ui<W> {
    pub(super) fn set_commands(&mut self, commands: Vec<CommandInfo>) {
        let local: Vec<CommandInfo> = COMMANDS
            .iter()
            .filter(|spec| spec.added)
            .filter_map(ui_command)
            .collect();
        let local_names: HashSet<String> = local.iter().map(|c| c.name.clone()).collect();
        let mut seen = HashSet::new();
        let commands: Vec<CommandInfo> = local
            .into_iter()
            .chain(
                commands
                    .into_iter()
                    .filter(|c| !command_spec(&c.name).is_some_and(|spec| spec.hidden))
                    .filter(|c| !local_names.contains(c.name.as_str())),
            )
            .filter(|c| seen.insert(c.name.clone()))
            .collect();
        self.editor.set_commands(
            commands
                .iter()
                .map(|c| MenuItem {
                    name: c.name.clone(),
                    hint: c.arg_hint.clone(),
                    description: clean_line(&c.description),
                })
                .collect(),
        );
        self.commands = commands;
        self.sync_completions();
    }

    pub(super) async fn reload_commands(&mut self) {
        if let (Some(template), Some(backend)) = (&self.template_id, &self.backend)
            && let Ok(commands) = backend.commands(template).await
        {
            self.set_commands(commands);
        }
    }

    pub(super) fn command_kind(&self, name: &str) -> Option<CommandKind> {
        self.commands
            .iter()
            .find(|c| c.name == name)
            .map(|c| c.kind)
    }

    pub(super) fn sync_completions(&mut self) {
        let mut items = HashMap::new();
        items.insert(
            "theme:0".to_string(),
            crate::completions::theme_items(self.opts.theme.name),
        );
        items.insert(
            "model:0".to_string(),
            crate::completions::model_items(self.model_status.as_ref(), &self.prices),
        );
        let selected_model = self.editor.command_argument("model", 0);
        items.insert(
            "model:1".to_string(),
            crate::completions::effort_items_for(
                self.model_status.as_ref(),
                selected_model.as_deref(),
            ),
        );
        items.insert(
            "effort:0".to_string(),
            crate::completions::effort_items(self.model_status.as_ref()),
        );
        items.insert(
            "approvals:0".to_string(),
            crate::completions::approval_items(self.status.mode, self.accept_edits_on()),
        );
        items.insert(
            "help:0".to_string(),
            crate::completions::help_items(&self.commands),
        );
        self.editor.set_argument_items(items);
    }

    pub(super) fn open_selector(&mut self, command: &str, current: Option<&str>) -> bool {
        self.sync_completions();
        if self.opts.output == Output::Plain {
            return false;
        }
        self.editor.set_menu_rows(self.menu_rows());
        self.editor.open_selector(command, current)
    }

    pub(super) fn open_model_or_effort_selector(
        &mut self,
        command: &str,
        current: Option<&str>,
    ) -> bool {
        if self.open_selector(command, current) {
            if command == "model" {
                self.say_unavailable();
            }
            return true;
        }
        if command == "effort" {
            let items = crate::completions::effort_items(self.model_status.as_ref());
            self.say(effort_choices(current, &items), Tone::Dim);
            return true;
        }
        false
    }

    /// Says, once for each time the list was read, why `/model` may lack models.
    pub(super) fn say_unavailable(&mut self) {
        for failed in std::mem::take(&mut self.unavailable) {
            self.say(failed.to_string(), Tone::Notice);
        }
    }

    pub(super) fn current_model_name(&self) -> Option<String> {
        self.model_status
            .as_ref()
            .map(|status| {
                if status.overridden {
                    format!("{}/{}", status.current.provider, status.current.model)
                } else {
                    "default".to_string()
                }
            })
            .or_else(|| {
                self.status
                    .model
                    .as_ref()
                    .map(|model| format!("{}/{}", model.provider, model.model))
            })
    }

    pub(super) fn current_provider(&self) -> Option<String> {
        self.status
            .model
            .as_ref()
            .or_else(|| self.model_status.as_ref().map(|status| &status.current))
            .map(|model| model.provider.clone())
    }

    pub(super) fn current_effort_name(&self) -> Option<String> {
        let effort = self
            .model_status
            .as_ref()
            .map(|status| status.current.reasoning_effort)
            .unwrap_or_else(|| {
                self.status
                    .model
                    .as_ref()
                    .and_then(|model| model.reasoning_effort)
            });
        effort.map(crate::status::effort_name)
    }

    pub(super) fn accept_edits_on(&self) -> Option<bool> {
        self.opts.accept_edits.as_ref().map(AcceptEdits::is_on)
    }

    pub(super) fn current_approval_name(&self) -> Option<&'static str> {
        match self.status.mode {
            Some(PermissionMode::Ask) if self.accept_edits_on() == Some(true) => {
                Some("accept-edits")
            }
            Some(PermissionMode::Ask) => Some("ask"),
            Some(PermissionMode::Auto) => Some("auto"),
            Some(PermissionMode::AllowAll) => Some("allow-all"),
            _ => None,
        }
    }
}
