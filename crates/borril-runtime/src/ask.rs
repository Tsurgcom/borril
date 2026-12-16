use crate::context::ActorContext;
use crate::tools::ToolHandler;
use async_trait::async_trait;
use borril_kernel::{
    ASK_USER_KIND, ConcurrencyClass, Dialog, DialogOption, DialogQuestion, OnSteerPolicy,
    PendingInteraction, ToolExecutionOutcome, ToolSpec, TrustLevel,
};
use serde_json::{Value, json};

/// Name of the built-in tool with which the model asks the person a multiple-choice question
/// and waits for the answer. A template lists it by name.
pub const ASK_USER_TOOL: &str = "ask_user";

/// The `ask_user` tool as the model sees it.
pub fn tool_spec() -> ToolSpec {
    ToolSpec {
        name: ASK_USER_TOOL.into(),
        description: "Ask the person a multiple-choice question and wait for their answer. \
            Ask only when the answer changes what you do next and you can't find it out \
            yourself by reading, searching or running something: a choice between approaches, \
            a requirement that is missing, or a preference only they know. Don't use it to ask \
            for permission: tools that need approval ask for it themselves, and an answer here \
            never approves anything. Give each question 2 to 6 concrete options, each one a \
            course of action you would actually take, and recommend one when you have a view. \
            Ask up to 4 related questions in one call. The result is their answer: the options \
            they chose, with any words of their own."
            .into(),
        params_schema: json!({
            "type": "object",
            "properties": {
                "title": {
                    "type": "string",
                    "description": "One short line saying what you are asking about."
                },
                "body": {
                    "type": "string",
                    "description": "Optional markdown with what the person needs to choose: what you found and what each choice would mean."
                },
                "questions": {
                    "type": "array",
                    "minItems": 1,
                    "maxItems": 4,
                    "description": "1 to 4 questions, answered together.",
                    "items": {
                        "type": "object",
                        "properties": {
                            "id": {
                                "type": "string",
                                "description": "A short id for the question, unique in this call. Defaults to q1, q2 and so on."
                            },
                            "text": {
                                "type": "string",
                                "description": "The question, in one clear sentence."
                            },
                            "options": {
                                "type": "array",
                                "minItems": 2,
                                "maxItems": 6,
                                "description": "2 to 6 concrete choices.",
                                "items": {
                                    "type": "object",
                                    "properties": {
                                        "id": {
                                            "type": "string",
                                            "description": "A short id, unique in the question. Defaults to 1, 2 and so on."
                                        },
                                        "label": {
                                            "type": "string",
                                            "description": "The choice, in a few words."
                                        },
                                        "description": {
                                            "type": "string",
                                            "description": "Optional: what choosing it means, in one sentence."
                                        }
                                    },
                                    "required": ["label"],
                                    "additionalProperties": false
                                }
                            },
                            "multi_select": {
                                "type": "boolean",
                                "description": "Whether the person may choose more than one option. Defaults to false."
                            },
                            "allow_free_text": {
                                "type": "boolean",
                                "description": "Whether the person may also answer in their own words. Defaults to false."
                            },
                            "recommended": {
                                "type": "string",
                                "description": "Optional: the id of the option you recommend."
                            }
                        },
                        "required": ["text", "options"],
                        "additionalProperties": false
                    }
                }
            },
            "required": ["title", "questions"],
            "additionalProperties": false
        }),
        concurrency: ConcurrencyClass::ReadOnlyParallel,
        trust: TrustLevel::Trusted,
        deferred: false,
    }
}

fn text(v: &Value, key: &str) -> Option<String> {
    v.get(key).and_then(Value::as_str).map(str::to_string)
}

/// Reads the model's `ask_user` arguments as a dialog with id `id`, filling ids it left out.
///
/// # Errors
///
/// Returns a message for the model when the arguments are malformed or the dialog breaks a
/// limit.
pub fn dialog_from_args(id: &str, args: &Value) -> Result<Dialog, String> {
    let questions = args
        .get("questions")
        .and_then(Value::as_array)
        .ok_or("ask_user needs `questions`, a list of 1 to 4 questions.")?;
    let questions = questions
        .iter()
        .enumerate()
        .map(|(i, q)| {
            let options = q
                .get("options")
                .and_then(Value::as_array)
                .ok_or("every question needs `options`, a list of 2 to 6 choices.")?;
            Ok(DialogQuestion {
                id: text(q, "id").unwrap_or_else(|| format!("q{}", i + 1)),
                text: text(q, "text").unwrap_or_default(),
                options: options
                    .iter()
                    .enumerate()
                    .map(|(j, o)| DialogOption {
                        id: text(o, "id").unwrap_or_else(|| (j + 1).to_string()),
                        label: text(o, "label").unwrap_or_default(),
                        description: text(o, "description").filter(|d| !d.trim().is_empty()),
                    })
                    .collect(),
                multi_select: q
                    .get("multi_select")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                allow_free_text: q
                    .get("allow_free_text")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                recommended: text(q, "recommended").filter(|r| !r.trim().is_empty()),
            })
        })
        .collect::<Result<Vec<_>, String>>()?;
    let dialog = Dialog {
        id: id.into(),
        title: text(args, "title").unwrap_or_default(),
        body: text(args, "body").unwrap_or_default(),
        questions,
    };
    dialog.validate()?;
    Ok(dialog)
}

pub(crate) struct AskUserHandler;

fn error(message: impl Into<String>) -> ToolExecutionOutcome {
    ToolExecutionOutcome::Error {
        message: message.into(),
    }
}

#[async_trait]
impl ToolHandler for AskUserHandler {
    async fn execute(
        &self,
        ctx: &ActorContext,
        args: Value,
        approved: bool,
    ) -> ToolExecutionOutcome {
        if approved {
            return error("The question was not answered.");
        }
        let call_id = ctx.tool_call_id.clone().unwrap_or_default();
        let interaction_id = format!("ask_{call_id}");
        let dialog = match dialog_from_args(&interaction_id, &args) {
            Ok(dialog) => dialog,
            Err(message) => return error(format!("The question was not asked: {message}")),
        };
        ToolExecutionOutcome::Suspend {
            interaction: PendingInteraction {
                interaction_id,
                kind: ASK_USER_KIND.into(),
                prompt: dialog.title.clone(),
                payload: json!({
                    "tool_name": ASK_USER_TOOL,
                    "call_id": call_id,
                    "dialog": dialog,
                }),
                on_steer: OnSteerPolicy::Keep,
            },
        }
    }
}
