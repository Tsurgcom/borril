import { type ConstructorOptions, type OptionNames, refuseUnknownOptions } from "./options.ts";
import { isObject, wireOptionalText, wireText } from "./wire.ts";

export { CONFIRMATION_REQUIRED_CODE } from "./wire.ts";

/**
 * Name of the built-in `ask_user` tool.
 *
 * The model writes one to four multiple-choice questions and the turn suspends until a person
 * answers with `Session.answer` or declines.
 */
export const ASK_USER_TOOL = "ask_user";
/** The `kind` of a suspension that carries a question from {@link ASK_USER_TOOL}. */
export const ASK_USER_KIND = "ask_user";
/** The `kind` of a suspension asking a person to approve a tool call. */
export const TOOL_APPROVAL_KIND = "tool_approval";
/**
 * The `kind` of a suspension asking a person to approve a plan. Its payload holds the `plan` text.
 */
export const PLAN_APPROVAL_KIND = "plan_approval";
/** Id of the one question of an approval dialog. */
export const APPROVAL_QUESTION = "decision";
/** Id of the option that approves. */
export const APPROVE_OPTION = "approve";
/** Id of the option that approves and allows similar calls. */
export const ALWAYS_OPTION = "always";
/** Id of the option that rejects. */
export const REJECT_OPTION = "reject";
/** @internal */
export const MAX_TITLE_CHARS = 120;
/** @internal */
export const MAX_BODY_CHARS = 8_000;
/** @internal */
export const MAX_QUESTION_CHARS = 500;

const OPTION_NAMES: OptionNames<ConstructorOptions<typeof DialogOption>> = {
  id: true,
  label: true,
  description: true,
};
const QUESTION_NAMES: OptionNames<ConstructorOptions<typeof DialogQuestion>> = {
  id: true,
  text: true,
  options: true,
  multiSelect: true,
  allowFreeText: true,
  recommended: true,
};
const DIALOG_NAMES: OptionNames<ConstructorOptions<typeof Dialog>> = {
  id: true,
  title: true,
  body: true,
  questions: true,
};
const ANSWER_NAMES: OptionNames<ConstructorOptions<typeof DialogAnswer>> = {
  questionId: true,
  selected: true,
  text: true,
};

function list(value: unknown): readonly unknown[] {
  return Array.isArray(value) ? value : [];
}

function objects(value: unknown): readonly Record<string, unknown>[] {
  return list(value).map((item) => (isObject(item) ? item : {}));
}

/** One choice of a dialog question. */
export class DialogOption {
  /** Identifies the option within its question. */
  readonly id: string;
  /** A short label. */
  readonly label: string;
  /** What choosing it means, or `null`. */
  readonly description: string | null;

  /**
   * Creates an option.
   *
   * @param fields.id Identifies the option within its question.
   * @param fields.label A short label.
   * @param fields.description What choosing it means.
   */
  constructor(fields: { id: string; label: string; description?: string | null }) {
    refuseUnknownOptions("DialogOption", fields, OPTION_NAMES);
    this.id = fields.id;
    this.label = fields.label;
    this.description = fields.description ?? null;
  }

  /**
   * Reads an option from its wire form.
   *
   * @param raw The option as the daemon sends it.
   * @returns The option.
   */
  static fromWire(raw: Record<string, unknown>): DialogOption {
    return new DialogOption({
      id: wireText(raw.id),
      label: wireText(raw.label),
      description: wireOptionalText(raw.description),
    });
  }
}

/** One multiple-choice question of a dialog. */
export class DialogQuestion {
  /** Identifies the question within its dialog. */
  readonly id: string;
  /** The question as the person reads it. */
  readonly text: string;
  /** Two to six options. */
  readonly options: readonly DialogOption[];
  /** Whether more than one option may be chosen. */
  readonly multiSelect: boolean;
  /** Whether the person may answer in their own words. */
  readonly allowFreeText: boolean;
  /** The id of the option the asker recommends, or `null`. */
  readonly recommended: string | null;

  /**
   * Creates a question.
   *
   * @param fields.id Identifies the question within its dialog.
   * @param fields.text The question as the person reads it.
   * @param fields.options Two to six options.
   * @param fields.multiSelect Whether more than one option may be chosen. Off by default.
   * @param fields.allowFreeText Whether the person may answer in their own words. Off by default.
   * @param fields.recommended The id of the option the asker recommends.
   */
  constructor(fields: {
    id: string;
    text: string;
    options: readonly DialogOption[];
    multiSelect?: boolean;
    allowFreeText?: boolean;
    recommended?: string | null;
  }) {
    refuseUnknownOptions("DialogQuestion", fields, QUESTION_NAMES);
    this.id = fields.id;
    this.text = fields.text;
    this.options = [...fields.options];
    this.multiSelect = fields.multiSelect ?? false;
    this.allowFreeText = fields.allowFreeText ?? false;
    this.recommended = fields.recommended ?? null;
  }

  /**
   * Reads a question from its wire form.
   *
   * @param raw The question as the daemon sends it.
   * @returns The question.
   */
  static fromWire(raw: Record<string, unknown>): DialogQuestion {
    return new DialogQuestion({
      id: wireText(raw.id),
      text: wireText(raw.text),
      options: objects(raw.options).map((option) => DialogOption.fromWire(option)),
      multiSelect: Boolean(raw.multi_select),
      allowFreeText: Boolean(raw.allow_free_text),
      recommended: wireOptionalText(raw.recommended),
    });
  }
}

/**
 * Multiple-choice questions for a person, in the shape every client shares.
 *
 * The same shape carries a question the model asked with `ask_user`, the choices of a tool or plan
 * approval, and a confirmation a command needs, such as a switch of a large conversation to
 * another model.
 */
export class Dialog {
  /** Identifies the dialog. */
  readonly id: string;
  /** One line that says what is asked. */
  readonly title: string;
  /** Markdown shown under the title; may be empty. */
  readonly body: string;
  /** One to four questions, answered together. */
  readonly questions: readonly DialogQuestion[];

  /**
   * Creates a dialog.
   *
   * @param fields.id Identifies the dialog.
   * @param fields.title One line that says what is asked.
   * @param fields.body Markdown shown under the title.
   * @param fields.questions One to four questions, answered together.
   */
  constructor(fields: {
    id: string;
    title: string;
    body?: string;
    questions?: readonly DialogQuestion[];
  }) {
    refuseUnknownOptions("Dialog", fields, DIALOG_NAMES);
    this.id = fields.id;
    this.title = fields.title;
    this.body = fields.body ?? "";
    this.questions = [...(fields.questions ?? [])];
  }

  /**
   * Reads a dialog from its wire form.
   *
   * @param raw The dialog as the daemon sends it.
   * @returns The dialog.
   */
  static fromWire(raw: Record<string, unknown>): Dialog {
    return new Dialog({
      id: wireText(raw.id),
      title: wireText(raw.title),
      body: wireText(raw.body),
      questions: objects(raw.questions).map((question) => DialogQuestion.fromWire(question)),
    });
  }
}

/**
 * A person's answer to one question of a dialog.
 *
 * @example
 * ```ts
 * await session.answer(event.interactionId, [
 *   DialogAnswer.choose("size", "large"),
 *   new DialogAnswer({ questionId: "name", text: "Ada" }),
 * ]);
 * ```
 */
export class DialogAnswer {
  /** The question answered. */
  readonly questionId: string;
  /** The ids of the chosen options; at most one for a single-select question. */
  readonly selected: readonly string[];
  /** The person's own words, when the question allows them, or `null`. */
  readonly text: string | null;

  /**
   * Creates an answer.
   *
   * @param fields.questionId The question answered.
   * @param fields.selected The ids of the chosen options.
   * @param fields.text The person's own words, when the question allows them.
   */
  constructor(fields: { questionId: string; selected?: readonly string[]; text?: string | null }) {
    refuseUnknownOptions("DialogAnswer", fields, ANSWER_NAMES);
    this.questionId = fields.questionId;
    this.selected = [...(fields.selected ?? [])];
    this.text = fields.text ?? null;
  }

  /**
   * Answers a question by choosing options.
   *
   * @param questionId The question answered.
   * @param options The ids of the chosen options.
   * @returns The answer.
   */
  static choose(questionId: string, ...options: string[]): DialogAnswer {
    return new DialogAnswer({ questionId, selected: options });
  }

  /**
   * Returns the answer in its wire form.
   *
   * @returns The answer as the daemon reads it.
   */
  toWire(): Record<string, unknown> {
    const out: Record<string, unknown> = {
      question_id: this.questionId,
      selected: [...this.selected],
    };
    if (this.text !== null) out.text = this.text;
    return out;
  }

  /**
   * Reads an answer from its wire form.
   *
   * @param raw The answer as the daemon sends it.
   * @returns The answer.
   */
  static fromWire(raw: Record<string, unknown>): DialogAnswer {
    return new DialogAnswer({
      questionId: wireText(raw.question_id),
      selected: list(raw.selected).map(String),
      text: wireOptionalText(raw.text),
    });
  }
}

/** The answer to a confirmation, passed when the command is repeated. */
export class Confirmation {
  /** The id of the dialog that was shown. */
  readonly dialogId: string;
  /** The option the person chose. */
  readonly option: string;

  /**
   * Creates a confirmation.
   *
   * @param fields.dialogId The id of the dialog that was shown.
   * @param fields.option The option the person chose.
   */
  constructor(fields: { dialogId: string; option: string }) {
    this.dialogId = fields.dialogId;
    this.option = fields.option;
  }

  /**
   * Returns the confirmation in its wire form.
   *
   * @returns The confirmation as the daemon reads it.
   */
  toWire(): Record<string, unknown> {
    return { dialog_id: this.dialogId, option: this.option };
  }
}

/**
 * Shortens text to a number of code points, ending it with an ellipsis when it was longer.
 *
 * @internal
 */
export function truncateText(value: string, limit: number): string {
  if (value.length <= limit) return value;
  const points = Array.from(value);
  if (points.length <= limit) return value;
  return `${points.slice(0, limit - 1).join("")}…`;
}

/**
 * Returns whether an interaction kind asks for tool approval.
 *
 * @param kind The interaction's kind.
 * @returns Whether the kind is a tool approval.
 */
export function isToolApproval(kind: string): boolean {
  return kind === TOOL_APPROVAL_KIND;
}

/**
 * Returns the dialog a pending interaction asks, or `null`.
 *
 * A question from `ask_user` carries its dialog. A tool approval offers approve, approve and allow
 * similar calls, and reject with a reason; a plan approval offers approve and keep planning with
 * feedback. A host hook's own question or any other interaction kind has none.
 *
 * @param kind The interaction's kind.
 * @param interactionId The interaction's id.
 * @param prompt The interaction's prompt.
 * @param payload The interaction's payload.
 * @returns The dialog, or `null`.
 */
export function interactionDialog(
  kind: string,
  interactionId: string,
  prompt: string,
  payload: unknown,
): Dialog | null {
  const fields = isObject(payload) ? payload : {};
  const title = truncateText(prompt, MAX_TITLE_CHARS);
  if (kind === ASK_USER_KIND) {
    if (!isObject(fields.dialog)) return null;
    const dialog = Dialog.fromWire(fields.dialog);
    return dialog.id === interactionId ? dialog : null;
  }
  if (isToolApproval(kind)) {
    const tool = typeof fields.tool_name === "string" ? fields.tool_name : "the tool";
    return new Dialog({
      id: interactionId,
      title,
      questions: [
        new DialogQuestion({
          id: APPROVAL_QUESTION,
          text: truncateText(`Run ${tool}?`, MAX_QUESTION_CHARS),
          options: [
            new DialogOption({
              id: APPROVE_OPTION,
              label: "Approve",
              description: "Run this call once.",
            }),
            new DialogOption({
              id: ALWAYS_OPTION,
              label: "Approve and allow similar calls",
              description: "Run it, and run matching calls in this conversation without asking.",
            }),
            new DialogOption({
              id: REJECT_OPTION,
              label: "Reject",
              description: "Don't run it. Your words, if any, tell the model why.",
            }),
          ],
          allowFreeText: true,
        }),
      ],
    });
  }
  if (kind === PLAN_APPROVAL_KIND) {
    return new Dialog({
      id: interactionId,
      title,
      body: truncateText(typeof fields.plan === "string" ? fields.plan : "", MAX_BODY_CHARS),
      questions: [
        new DialogQuestion({
          id: APPROVAL_QUESTION,
          text: "Approve this plan and leave plan mode?",
          options: [
            new DialogOption({
              id: APPROVE_OPTION,
              label: "Approve",
              description: "Leave plan mode and carry out the plan.",
            }),
            new DialogOption({
              id: REJECT_OPTION,
              label: "Keep planning",
              description: "Stay in plan mode. Your words, if any, are feedback on the plan.",
            }),
          ],
          allowFreeText: true,
        }),
      ],
    });
  }
  return null;
}
