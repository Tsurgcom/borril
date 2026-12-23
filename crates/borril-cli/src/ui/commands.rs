//! The table of slash commands this interface knows and how each one runs.

use borril_runtime::{CommandInfo, CommandKind, CommandSource};
use serde_json::json;

#[derive(Clone, Copy)]
pub(super) struct MenuText {
    description: &'static str,
    hint: Option<&'static str>,
}

#[derive(Clone, Copy)]
pub(super) enum LocalAction {
    Exit,
    Detach,
    Agents,
    Help,
    Status,
    Expand,
    Reasoning,
    Plan,
    Clear,
    Connect,
    Theme,
    Approvals,
    Notebook,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum OutcomeAction {
    Export,
    HeadMove,
    Checkpoints,
    Model,
    Compact,
    Fresh,
    Clear,
}

#[derive(Clone, Copy)]
pub(super) struct CommandSpec {
    pub(super) name: &'static str,
    pub(super) menu: Option<MenuText>,
    pub(super) added: bool,
    pub(super) hidden: bool,
    pub(super) read_only: bool,
    pub(super) read_only_bare: bool,
    pub(super) offline: bool,
    pub(super) ui: bool,
    pub(super) action: Option<LocalAction>,
    pub(super) outcome: Option<OutcomeAction>,
    pub(super) repeat: bool,
}

impl CommandSpec {
    const fn new(name: &'static str) -> Self {
        Self {
            name,
            menu: None,
            added: false,
            hidden: false,
            read_only: false,
            read_only_bare: false,
            offline: false,
            ui: false,
            action: None,
            outcome: None,
            repeat: false,
        }
    }

    const fn menu(mut self, description: &'static str, hint: Option<&'static str>) -> Self {
        self.menu = Some(MenuText { description, hint });
        self
    }

    const fn added(mut self) -> Self {
        self.added = true;
        self
    }

    const fn hidden(mut self) -> Self {
        self.hidden = true;
        self
    }

    const fn read_only(mut self) -> Self {
        self.read_only = true;
        self
    }

    const fn bare(mut self) -> Self {
        self.read_only_bare = true;
        self
    }

    const fn offline(mut self) -> Self {
        self.offline = true;
        self
    }

    const fn ui(mut self) -> Self {
        self.ui = true;
        self
    }

    const fn action(mut self, action: LocalAction) -> Self {
        self.action = Some(action);
        self
    }

    const fn outcome(mut self, outcome: OutcomeAction) -> Self {
        self.outcome = Some(outcome);
        self
    }

    const fn repeat(mut self) -> Self {
        self.repeat = true;
        self
    }
}

pub(super) const COMMANDS: &[CommandSpec] = &[
    CommandSpec::new("plan")
        .menu(
            "Toggle plan mode: the agent reads and plans without changing anything",
            None,
        )
        .added()
        .ui()
        .action(LocalAction::Plan),
    CommandSpec::new("approvals")
        .menu(
            "Choose what needs approval: ask, auto or allow-all",
            Some("[ask|auto|allow-all]"),
        )
        .added()
        .ui()
        .action(LocalAction::Approvals),
    CommandSpec::new("expand")
        .menu(
            "Show a tool call's full output; 1 is the latest (also Ctrl+O)",
            Some("[n]"),
        )
        .added()
        .ui()
        .read_only()
        .action(LocalAction::Expand),
    CommandSpec::new("connect")
        .menu(
            "Store a model provider's API key and use it; the key is asked for, never typed \
             after the command",
            None,
        )
        .added()
        .ui()
        .offline()
        .action(LocalAction::Connect),
    CommandSpec::new("clear")
        .menu(
            "Start a new chat and keep the memory; /clear all erases that too",
            Some("[all]"),
        )
        .added()
        .ui()
        .read_only()
        .action(LocalAction::Clear)
        .outcome(OutcomeAction::Fresh),
    CommandSpec::new("theme")
        .menu("Show or switch the terminal colour theme", Some("[NAME]"))
        .added()
        .ui()
        .offline()
        .read_only()
        .action(LocalAction::Theme),
    CommandSpec::new("notebook")
        .menu(
            "Inspect or manage the session notebook: list, read, pin, unpin, delete",
            Some("[list|read|pin|unpin|delete ...]"),
        )
        .added()
        .ui()
        .read_only()
        .action(LocalAction::Notebook),
    CommandSpec::new("quit")
        .ui()
        .offline()
        .read_only()
        .action(LocalAction::Exit),
    CommandSpec::new("new").hidden(),
    CommandSpec::new("fork").hidden(),
    CommandSpec::new("sessions").hidden(),
    CommandSpec::new("resume").hidden(),
    CommandSpec::new("delete")
        .hidden()
        .outcome(OutcomeAction::Clear),
    CommandSpec::new("help")
        .menu(
            "Show commands and keys, or /help NAME for one command",
            Some("[NAME]"),
        )
        .added()
        .ui()
        .offline()
        .read_only()
        .action(LocalAction::Help),
    CommandSpec::new("exit")
        .menu(
            "Leave the chat; a running turn goes on in the background until it ends",
            None,
        )
        .added()
        .ui()
        .offline()
        .read_only()
        .action(LocalAction::Exit),
    CommandSpec::new("detach")
        .menu(
            "Leave the terminal and keep the agent running in the background",
            None,
        )
        .added()
        .ui()
        .read_only()
        .action(LocalAction::Detach),
    CommandSpec::new("agents")
        .menu(
            "List the agents that run now, or stop one",
            Some("[stop ID]"),
        )
        .added()
        .ui()
        .offline()
        .read_only()
        .action(LocalAction::Agents),
    CommandSpec::new("status")
        .menu("Show model, mode, context, cache and cost", None)
        .added()
        .ui()
        .read_only()
        .action(LocalAction::Status),
    CommandSpec::new("reasoning")
        .menu("Show or hide the model's reasoning", None)
        .added()
        .ui()
        .offline()
        .read_only()
        .action(LocalAction::Reasoning),
    CommandSpec::new("model")
        .read_only()
        .bare()
        .outcome(OutcomeAction::Model)
        .repeat(),
    CommandSpec::new("effort").outcome(OutcomeAction::Model),
    CommandSpec::new("export")
        .read_only()
        .outcome(OutcomeAction::Export),
    CommandSpec::new("undo").outcome(OutcomeAction::HeadMove),
    CommandSpec::new("redo").outcome(OutcomeAction::HeadMove),
    CommandSpec::new("checkpoints")
        .read_only()
        .outcome(OutcomeAction::Checkpoints),
    CommandSpec::new("compact").outcome(OutcomeAction::Compact),
];

pub(super) fn command_spec(name: &str) -> Option<&'static CommandSpec> {
    COMMANDS.iter().find(|spec| spec.name == name)
}

/// The names of the commands this interface adds to an agent's own, which custom commands
/// may not take.
pub fn ui_command_names() -> Vec<String> {
    COMMANDS
        .iter()
        .filter(|spec| spec.ui)
        .map(|spec| spec.name.to_string())
        .collect()
}

pub(super) fn ui_command(spec: &CommandSpec) -> Option<CommandInfo> {
    let menu = spec.menu?;
    Some(CommandInfo {
        name: spec.name.into(),
        description: menu.description.into(),
        kind: CommandKind::Ui,
        source: CommandSource::Builtin,
        plugin: None,
        args_schema: json!({ "type": "object", "properties": {} }),
        arg_hint: menu.hint.map(str::to_string),
    })
}
