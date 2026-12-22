import { inspect } from "node:util";
import { brand, hasBrand } from "./schema.ts";
import { BorrilValueError } from "./wire.ts";

/** Names of the built-in base prompts. */
export const BASE_PROMPT_MODES = ["default", "minimal", "none"] as const;
/** Names of the built-in environment prompts. */
export const ENVIRONMENT_MODES = ["default", "none"] as const;

/**
 * Your own text for a built-in prompt layer, in place of Borril's.
 *
 * Pass it as `basePrompt` or `environment` to `Agent` or `upsertTemplate`.
 *
 * @example
 * ```ts
 * new Agent({ model, basePrompt: new CustomPrompt("You are terse and exact.") });
 * ```
 */
export class CustomPrompt {
  static {
    brand(CustomPrompt, "CustomPrompt");
  }

  /** The text the layer shows the model. */
  readonly text: string;

  /**
   * Creates a custom prompt.
   *
   * @param text The text the layer shows the model.
   */
  constructor(text: string) {
    this.text = text;
  }
}

/**
 * Returns whether a value is a `CustomPrompt`, from any copy of this package.
 *
 * @internal
 */
export function isCustomPrompt(value: unknown): value is CustomPrompt {
  return hasBrand(value, "CustomPrompt");
}

/** A prompt layer: the name of a built-in one, or a {@link CustomPrompt}. */
export type PromptChoice = "default" | "minimal" | "none" | CustomPrompt;

function choiceToWire(
  name: string,
  value: unknown,
  modes: readonly string[],
): string | { custom: string } {
  if (isCustomPrompt(value)) return { custom: value.text };
  if (typeof value === "string" && modes.includes(value)) return value;
  const allowed = modes.map((mode) => inspect(mode)).join(", ");
  throw new BorrilValueError(
    `${name} must be one of ${allowed} or a CustomPrompt, got ${inspect(value)}`,
  );
}

/**
 * Builds the wire fields for an agent's prompt configuration.
 *
 * Default choices are omitted so the daemon applies its own defaults.
 *
 * @internal
 * @param options.basePrompt Built-in base prompt mode or custom text.
 * @param options.purpose What the agent is for, shown in its prompt.
 * @param options.projectInstructions Project instruction texts keyed by source path.
 * @param options.environment Built-in environment prompt mode or custom text.
 * @param options.surface Named interface surface, such as `"cli"`.
 * @returns Wire field names mapped to their configured values.
 * @throws {BorrilValueError} A prompt choice is not a known mode or `CustomPrompt`.
 */
export function promptToWire(
  options: {
    basePrompt?: PromptChoice | null;
    purpose?: string | null;
    projectInstructions?: Readonly<Record<string, string>> | ReadonlyMap<string, string> | null;
    environment?: PromptChoice | null;
    surface?: string | null;
  } = {},
): Record<string, unknown> {
  const wire: Record<string, unknown> = {};
  const base = choiceToWire("basePrompt", options.basePrompt ?? "default", BASE_PROMPT_MODES);
  if (base !== "default") wire.base_prompt = base;
  const environment = choiceToWire(
    "environment",
    options.environment ?? "default",
    ENVIRONMENT_MODES,
  );
  if (environment !== "default") wire.environment = environment;
  if (options.purpose !== null && options.purpose !== undefined) wire.purpose = options.purpose;
  const instructions = options.projectInstructions ?? {};
  const entries =
    instructions instanceof Map ? [...instructions.entries()] : Object.entries(instructions);
  if (entries.length > 0) {
    wire.project_instructions = entries.map(([source, text]) => ({
      source: String(source),
      text: String(text),
    }));
  }
  if (options.surface !== null && options.surface !== undefined) wire.surface = options.surface;
  return wire;
}
