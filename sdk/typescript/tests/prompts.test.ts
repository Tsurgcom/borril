import assert from "node:assert/strict";
import { test } from "node:test";
import { CustomPrompt, type PromptChoice, promptToWire } from "../src/prompts.ts";

test("defaults send nothing", () => {
  assert.deepEqual(promptToWire(), {});
  assert.deepEqual(
    promptToWire({ basePrompt: null, environment: "default", projectInstructions: {} }),
    {},
  );
});

test("choices and fields go on the wire", () => {
  assert.deepEqual(
    promptToWire({
      basePrompt: "minimal",
      purpose: "Coach runners.",
      projectInstructions: { "AGENTS.md": "Use km." },
      environment: new CustomPrompt("Runs on a watch."),
      surface: "a watch",
    }),
    {
      base_prompt: "minimal",
      environment: { custom: "Runs on a watch." },
      purpose: "Coach runners.",
      project_instructions: [{ source: "AGENTS.md", text: "Use km." }],
      surface: "a watch",
    },
  );
  assert.deepEqual(promptToWire({ projectInstructions: new Map([["a", "b"]]) }), {
    project_instructions: [{ source: "a", text: "b" }],
  });
});

test("an unknown mode is refused", () => {
  assert.throws(() => promptToWire({ basePrompt: "minmal" as PromptChoice }), {
    name: "BorrilValueError",
    message:
      "basePrompt must be one of 'default', 'minimal', 'none' or a CustomPrompt, got 'minmal'",
  });
  assert.throws(() => promptToWire({ environment: "minimal" }), /environment must be one of/);
});
