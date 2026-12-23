use crate::editor::MenuItem;
use crate::sanitize::clean_line;
use crate::status::{effort_name, mode_name, model_name};
use borril_kernel::{PermissionMode, ReasoningEffort};
use borril_runtime::{CommandInfo, ModelStatus};
use std::collections::HashMap;

const EFFORTS: [ReasoningEffort; 6] = [
    ReasoningEffort::None,
    ReasoningEffort::Low,
    ReasoningEffort::Medium,
    ReasoningEffort::High,
    ReasoningEffort::Max,
    ReasoningEffort::Adaptive,
];

fn item(name: String, description: String) -> MenuItem {
    MenuItem {
        name,
        hint: None,
        description,
    }
}

fn sort_by_name(items: &mut [MenuItem]) {
    items.sort_by(|a, b| {
        a.name
            .to_lowercase()
            .cmp(&b.name.to_lowercase())
            .then_with(|| a.name.cmp(&b.name))
    });
}

/// Builds the theme choices, marking the current theme.
pub fn theme_items(current: &str) -> Vec<MenuItem> {
    let mut items: Vec<MenuItem> = crate::theme::Theme::names()
        .iter()
        .map(|name| {
            let description = if *name == current { "current" } else { "" };
            item((*name).to_string(), description.to_string())
        })
        .collect();
    sort_by_name(&mut items);
    items
}

/// What a list says of the known prices, by `provider/model`. A terminal attached to another
/// process's agent has none.
pub type Prices = HashMap<String, String>;

/// Builds the model choices, with `default` and the session's allowed models.
pub fn model_items(status: Option<&ModelStatus>, prices: &Prices) -> Vec<MenuItem> {
    let default_description = match status {
        Some(status) => clean_line(&format!(
            "{}agent's own model: {}",
            if status.overridden { "" } else { "current · " },
            model_name(&status.definition)
        )),
        None => "agent's own model".to_string(),
    };
    let mut items = vec![item("default".to_string(), default_description)];
    let Some(status) = status else {
        sort_by_name(&mut items);
        return items;
    };
    for allowed in &status.allowed {
        let name = format!("{}/{}", allowed.provider, allowed.model);
        let mut parts = Vec::new();
        if status.overridden
            && allowed.provider == status.current.provider
            && allowed.model == status.current.model
        {
            parts.push("current".to_string());
        }
        parts.extend(prices.get(&name).cloned());
        if !allowed.reasoning_efforts.is_empty() {
            let efforts = allowed
                .reasoning_efforts
                .iter()
                .map(|effort| effort_name(*effort))
                .collect::<Vec<_>>()
                .join(", ");
            parts.push(format!("efforts: {efforts}"));
        }
        items.push(item(name, clean_line(&parts.join(" · "))));
    }
    sort_by_name(&mut items);
    items
}

/// Builds the reasoning-effort choices for the current model, marking the current effort.
pub fn effort_items(status: Option<&ModelStatus>) -> Vec<MenuItem> {
    effort_items_for(status, None)
}

/// Builds the reasoning-effort choices for `model`, or the current model when it is `None`.
///
/// Returns no choices for `default`, which takes no reasoning effort.
pub fn effort_items_for(status: Option<&ModelStatus>, model: Option<&str>) -> Vec<MenuItem> {
    let target = model.map(str::trim).filter(|name| !name.is_empty());
    if target.is_some_and(|name| name.eq_ignore_ascii_case("default")) {
        return Vec::new();
    }
    let chosen = status.and_then(|status| {
        let allowed = &status.allowed;
        match target {
            None => allowed.iter().find(|allowed| {
                allowed.provider == status.current.provider && allowed.model == status.current.model
            }),
            Some(name) => {
                let exact = allowed.iter().find(|allowed| {
                    format!("{}/{}", allowed.provider, allowed.model) == name
                        || allowed.model == name
                });
                exact.or_else(|| {
                    let lowered = name.to_lowercase();
                    allowed.iter().find(|allowed| {
                        format!("{}/{}", allowed.provider, allowed.model).to_lowercase() == lowered
                            || allowed.model.to_lowercase() == lowered
                    })
                })
            }
        }
    });
    let supported: Vec<ReasoningEffort> = chosen
        .filter(|allowed| !allowed.reasoning_efforts.is_empty())
        .map(|allowed| allowed.reasoning_efforts.clone())
        .unwrap_or_else(|| EFFORTS.to_vec());
    let mut ordered: Vec<ReasoningEffort> = EFFORTS
        .iter()
        .copied()
        .filter(|effort| supported.contains(effort))
        .collect();
    let mut extras: Vec<ReasoningEffort> = supported
        .into_iter()
        .filter(|effort| !EFFORTS.contains(effort))
        .collect();
    extras.sort_by(|a, b| {
        let a = effort_name(*a);
        let b = effort_name(*b);
        a.to_lowercase()
            .cmp(&b.to_lowercase())
            .then_with(|| a.cmp(&b))
    });
    extras.dedup();
    ordered.extend(extras);
    let mark_current = match (status, target) {
        (None, _) => false,
        (Some(_), None) => true,
        (Some(status), Some(_)) => chosen.is_some_and(|allowed| {
            allowed.provider == status.current.provider && allowed.model == status.current.model
        }),
    };
    ordered
        .into_iter()
        .map(|effort| {
            let description = if mark_current
                && status.is_some_and(|status| status.current.reasoning_effort == Some(effort))
            {
                "current"
            } else {
                ""
            };
            item(effort_name(effort), description.to_string())
        })
        .collect()
}

/// Builds the approval-mode choices in safety order, marking the current mode.
/// `accept_edits` offers `accept-edits` after `ask`, and says whether it is on: then it,
/// not `ask`, is current while the mode is `ask`.
pub fn approval_items(
    current: Option<PermissionMode>,
    accept_edits: Option<bool>,
) -> Vec<MenuItem> {
    let edits_on = accept_edits == Some(true);
    let mut choices = vec![(
        "ask",
        "Ask before calls the rules do not allow",
        current == Some(PermissionMode::Ask) && !edits_on,
    )];
    if accept_edits.is_some() {
        choices.push((
            "accept-edits",
            "As ask, but edits inside the project run",
            current == Some(PermissionMode::Ask) && edits_on,
        ));
    }
    choices.extend([
        (
            mode_name(PermissionMode::Auto),
            "A judge model decides calls ask would put to you",
            current == Some(PermissionMode::Auto),
        ),
        (
            mode_name(PermissionMode::AllowAll),
            "Run everything except floors and rules",
            current == Some(PermissionMode::AllowAll),
        ),
    ]);
    choices
        .into_iter()
        .map(|(name, description, is_current)| {
            let description = if is_current {
                format!("current · {description}")
            } else {
                description.to_string()
            };
            item(name.to_string(), description)
        })
        .collect()
}

/// Builds the slash-command choices, sorted by name.
pub fn help_items(commands: &[CommandInfo]) -> Vec<MenuItem> {
    let mut items: Vec<MenuItem> = commands
        .iter()
        .map(|command| item(command.name.clone(), clean_line(&command.description)))
        .collect();
    sort_by_name(&mut items);
    items
}

#[cfg(test)]
mod tests {
    use super::*;
    use borril_kernel::ModelRef;
    use borril_runtime::{AllowedModel, CommandKind, CommandSource};
    use serde_json::json;

    fn model(provider: &str, name: &str, effort: Option<ReasoningEffort>) -> ModelRef {
        ModelRef {
            provider: provider.to_string(),
            model: name.to_string(),
            reasoning_effort: effort,
        }
    }

    fn allowed(provider: &str, name: &str, efforts: &[ReasoningEffort]) -> AllowedModel {
        AllowedModel {
            provider: provider.to_string(),
            model: name.to_string(),
            default_effort: None,
            reasoning_efforts: efforts.to_vec(),
            priced: true,
        }
    }

    fn status(current: ModelRef, definition: ModelRef, allowed: Vec<AllowedModel>) -> ModelStatus {
        ModelStatus {
            current,
            definition,
            overridden: false,
            allowed,
        }
    }

    fn command(name: &str, description: &str) -> CommandInfo {
        CommandInfo {
            name: name.to_string(),
            description: description.to_string(),
            kind: CommandKind::Ui,
            source: CommandSource::Builtin,
            plugin: None,
            args_schema: json!({}),
            arg_hint: None,
        }
    }

    #[test]
    fn themes_are_sorted_and_mark_the_current_one() {
        let items = theme_items("borril");
        let names: Vec<&str> = items.iter().map(|i| i.name.as_str()).collect();
        let mut sorted = names.clone();
        sorted.sort_by_key(|name| name.to_lowercase());
        assert_eq!(names, sorted);
        assert_eq!(items.len(), crate::theme::Theme::names().len());
        let current = items.iter().find(|i| i.name == "borril").unwrap();
        assert_eq!(current.description, "current");
        assert!(current.hint.is_none());
        let other = items.iter().find(|i| i.name == "ansi").unwrap();
        assert_eq!(other.description, "");
    }

    #[test]
    fn models_show_the_prices_that_are_known() {
        let own = model("soup", "router/a", None);
        let status = status(
            own.clone(),
            own,
            vec![
                allowed("soup", "router/a", &[ReasoningEffort::Low]),
                allowed("soup", "router/b", &[]),
            ],
        );
        let price = "$1.25 in, $10 out".to_string();
        let prices = Prices::from([("soup/router/a".to_string(), price)]);
        let items = model_items(Some(&status), &prices);
        let shown: Vec<&str> = items.iter().map(|i| i.description.as_str()).collect();
        assert_eq!(shown[1..], ["$1.25 in, $10 out · efforts: low", ""]);
    }

    #[test]
    fn models_include_default_current_efforts_and_sort() {
        let status = status(
            model("zeta", "base", Some(ReasoningEffort::High)),
            model("alpha", "own", Some(ReasoningEffort::Low)),
            vec![
                allowed(
                    "zeta",
                    "base",
                    &[ReasoningEffort::Low, ReasoningEffort::High],
                ),
                allowed("beta", "small", &[]),
            ],
        );
        let items = model_items(Some(&status), &Prices::new());
        let names: Vec<&str> = items.iter().map(|i| i.name.as_str()).collect();
        assert_eq!(names, vec!["beta/small", "default", "zeta/base"]);
        let default = items.iter().find(|i| i.name == "default").unwrap();
        assert_eq!(
            default.description,
            "current · agent's own model: alpha/own low"
        );
        let current = items.iter().find(|i| i.name == "zeta/base").unwrap();
        assert_eq!(current.description, "efforts: low, high");
        let other = items.iter().find(|i| i.name == "beta/small").unwrap();
        assert_eq!(other.description, "");
    }

    #[test]
    fn models_mark_the_overridden_current_and_unmark_default() {
        let mut status = status(
            model("zeta", "base", Some(ReasoningEffort::High)),
            model("alpha", "own", Some(ReasoningEffort::Low)),
            vec![
                allowed(
                    "zeta",
                    "base",
                    &[ReasoningEffort::Low, ReasoningEffort::High],
                ),
                allowed("beta", "small", &[]),
            ],
        );
        status.overridden = true;
        let items = model_items(Some(&status), &Prices::new());
        let default = items.iter().find(|i| i.name == "default").unwrap();
        assert_eq!(default.description, "agent's own model: alpha/own low");
        let current = items.iter().find(|i| i.name == "zeta/base").unwrap();
        assert_eq!(current.description, "current · efforts: low, high");
        let other = items.iter().find(|i| i.name == "beta/small").unwrap();
        assert_eq!(other.description, "");
    }

    #[test]
    fn models_without_status_only_list_default() {
        let items = model_items(None, &Prices::new());
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].name, "default");
        assert_eq!(items[0].description, "agent's own model");
    }

    #[test]
    fn efforts_filter_to_supported_in_canonical_order() {
        let status = status(
            model("zeta", "base", Some(ReasoningEffort::High)),
            model("zeta", "base", None),
            vec![allowed(
                "zeta",
                "base",
                &[ReasoningEffort::High, ReasoningEffort::Low],
            )],
        );
        let items = effort_items(Some(&status));
        let names: Vec<&str> = items.iter().map(|i| i.name.as_str()).collect();
        assert_eq!(names, vec!["low", "high"]);
        assert_eq!(items[0].description, "");
        assert_eq!(items[1].description, "current");
    }

    #[test]
    fn efforts_default_to_all_six_in_canonical_order() {
        let items = effort_items(None);
        let names: Vec<&str> = items.iter().map(|i| i.name.as_str()).collect();
        assert_eq!(
            names,
            vec!["none", "low", "medium", "high", "max", "adaptive"]
        );
        assert!(items.iter().all(|i| i.description.is_empty()));

        let status = status(
            model("zeta", "base", Some(ReasoningEffort::Medium)),
            model("zeta", "base", None),
            vec![allowed("zeta", "base", &[])],
        );
        let items = effort_items(Some(&status));
        let names: Vec<&str> = items.iter().map(|i| i.name.as_str()).collect();
        assert_eq!(
            names,
            vec!["none", "low", "medium", "high", "max", "adaptive"]
        );
        let current = items.iter().find(|i| i.name == "medium").unwrap();
        assert_eq!(current.description, "current");
        let none = items.iter().find(|i| i.name == "none").unwrap();
        assert_eq!(none.description, "");
    }

    #[test]
    fn approvals_keep_safety_order_and_mark_current_ignoring_plan() {
        let items = approval_items(Some(PermissionMode::Auto), None);
        let names: Vec<&str> = items.iter().map(|i| i.name.as_str()).collect();
        assert_eq!(names, vec!["ask", "auto", "allow-all"]);
        assert_eq!(
            items[0].description,
            "Ask before calls the rules do not allow"
        );
        assert_eq!(
            items[1].description,
            "current · A judge model decides calls ask would put to you"
        );
        assert_eq!(
            items[2].description,
            "Run everything except floors and rules"
        );

        let plan = approval_items(Some(PermissionMode::Plan), None);
        assert!(plan.iter().all(|i| !i.description.contains("current")));
        let none = approval_items(None, None);
        assert!(none.iter().all(|i| !i.description.contains("current")));
    }

    #[test]
    fn accept_edits_is_offered_after_ask_and_marked_current_while_on() {
        let on = approval_items(Some(PermissionMode::Ask), Some(true));
        let names: Vec<&str> = on.iter().map(|i| i.name.as_str()).collect();
        assert_eq!(names, vec!["ask", "accept-edits", "auto", "allow-all"]);
        assert!(!on[0].description.starts_with("current"));
        assert!(on[1].description.starts_with("current · "));
        let off = approval_items(Some(PermissionMode::Ask), Some(false));
        assert!(off[0].description.starts_with("current · "));
        assert!(!off[1].description.starts_with("current"));
    }

    #[test]
    fn help_items_sort_by_name_and_clean_descriptions() {
        let commands = vec![
            command("Zed", "last"),
            command("alpha", "line one\nline two"),
            command("beta", "middle"),
        ];
        let items = help_items(&commands);
        let names: Vec<&str> = items.iter().map(|i| i.name.as_str()).collect();
        assert_eq!(names, vec!["alpha", "beta", "Zed"]);
        assert_eq!(items[0].description, "line one line two");
        assert!(items.iter().all(|i| i.hint.is_none()));
    }
    #[test]
    fn efforts_follow_the_selected_model_and_fall_back_when_unknown() {
        let status = status(
            model("zeta", "base", Some(ReasoningEffort::High)),
            model("zeta", "base", None),
            vec![
                allowed(
                    "zeta",
                    "base",
                    &[ReasoningEffort::High, ReasoningEffort::Low],
                ),
                allowed(
                    "alpha",
                    "small",
                    &[ReasoningEffort::Low, ReasoningEffort::Medium],
                ),
                allowed("beta", "none", &[]),
            ],
        );
        let names = |items: Vec<MenuItem>| -> Vec<String> {
            items.into_iter().map(|item| item.name).collect()
        };
        assert_eq!(
            names(effort_items_for(Some(&status), Some("alpha/small"))),
            ["low", "medium"]
        );
        assert_eq!(
            names(effort_items_for(Some(&status), Some("small"))),
            ["low", "medium"]
        );
        let other = effort_items_for(Some(&status), Some("ALPHA/SMALL"));
        assert_eq!(names(other.clone()), ["low", "medium"]);
        assert!(other.iter().all(|item| item.description.is_empty()));
        let current_efforts = effort_items_for(Some(&status), Some("zeta/base"));
        assert_eq!(names(current_efforts.clone()), ["low", "high"]);
        assert_eq!(current_efforts[1].description, "current");
        assert!(effort_items_for(Some(&status), Some("default")).is_empty());
        assert!(effort_items_for(Some(&status), Some("DEFAULT")).is_empty());
        assert_eq!(
            names(effort_items_for(Some(&status), Some("beta/none"))),
            ["none", "low", "medium", "high", "max", "adaptive"]
        );
        let unknown = effort_items_for(Some(&status), Some("missing/model"));
        assert_eq!(
            names(unknown.clone()),
            ["none", "low", "medium", "high", "max", "adaptive"]
        );
        assert!(unknown.iter().all(|item| item.description.is_empty()));
        assert_eq!(
            names(effort_items_for(Some(&status), None)),
            ["low", "high"]
        );
    }
}
