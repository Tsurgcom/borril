import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";
import {
  ASK_USER_KIND,
  Confirmation,
  Dialog,
  DialogAnswer,
  DialogOption,
  DialogQuestion,
  interactionDialog,
  isToolApproval,
  MAX_BODY_CHARS,
  MAX_QUESTION_CHARS,
  MAX_TITLE_CHARS,
  PLAN_APPROVAL_KIND,
  TOOL_APPROVAL_KIND,
} from "../src/dialogs.ts";

const GOLDENS = new URL(
  "../../../crates/borrild/tests/fixtures/dialogs_wire.json",
  import.meta.url,
);

interface Golden {
  dialog: Record<string, unknown> | null;
  interaction: { kind: string; interaction_id: string; prompt: string; payload: unknown };
}

test("the SDK derives the dialogs the kernel derives", () => {
  const cases = JSON.parse(readFileSync(GOLDENS, "utf8")) as Golden[];
  assert.ok(cases.length >= 4);
  for (const { dialog, interaction } of cases) {
    const derived = interactionDialog(
      interaction.kind,
      interaction.interaction_id,
      interaction.prompt,
      interaction.payload,
    );
    assert.deepEqual(derived, dialog === null ? null : Dialog.fromWire(dialog), interaction.kind);
  }
});

test("a question needs a dialog with the interaction's id", () => {
  const payload = { dialog: { id: "i1", title: "T", questions: [] } };
  assert.equal(interactionDialog(ASK_USER_KIND, "i1", "T", payload)?.title, "T");
  assert.equal(interactionDialog(ASK_USER_KIND, "i2", "T", payload), null);
  assert.equal(interactionDialog(ASK_USER_KIND, "i1", "T", { dialog: "x" }), null);
  assert.equal(interactionDialog(ASK_USER_KIND, "i1", "T", null), null);
  assert.equal(interactionDialog("custom", "i1", "T", payload), null);
});

test("an approval works without a payload", () => {
  const tool = interactionDialog(TOOL_APPROVAL_KIND, "i1", "Allow?", null);
  assert.equal(tool?.questions[0]?.text, "Run the tool?");
  const plan = interactionDialog(PLAN_APPROVAL_KIND, "i1", "Plan?", ["x"]);
  assert.equal(plan?.body, "");
  assert.ok(isToolApproval(TOOL_APPROVAL_KIND));
  assert.ok(!isToolApproval(PLAN_APPROVAL_KIND));
});

test("long text is cut by characters, not by UTF-16 units", () => {
  const exact = "😀".repeat(MAX_TITLE_CHARS);
  assert.equal(interactionDialog(TOOL_APPROVAL_KIND, "i", exact, {})?.title, exact);
  const dialog = interactionDialog(TOOL_APPROVAL_KIND, "i", `${exact}!`, {
    tool_name: "t".repeat(600),
  });
  assert.equal(dialog?.title, `${"😀".repeat(MAX_TITLE_CHARS - 1)}…`);
  assert.equal(dialog?.questions[0]?.text.length, MAX_QUESTION_CHARS);
  const plan = interactionDialog(PLAN_APPROVAL_KIND, "i", "P", { plan: "é".repeat(9_000) });
  assert.equal(plan?.body, `${"é".repeat(MAX_BODY_CHARS - 1)}…`);
});

test("wire dialogs fill in what the daemon leaves out", () => {
  assert.deepEqual(Dialog.fromWire({}), new Dialog({ id: "", title: "" }));
  assert.deepEqual(
    Dialog.fromWire({
      id: "d",
      title: "T",
      body: null,
      questions: [{ id: "q", text: "Q?", options: [{ id: "a", label: "A" }], multi_select: true }],
    }),
    new Dialog({
      id: "d",
      title: "T",
      questions: [
        new DialogQuestion({
          id: "q",
          text: "Q?",
          options: [new DialogOption({ id: "a", label: "A" })],
          multiSelect: true,
        }),
      ],
    }),
  );
});

test("answers and confirmations go on the wire", () => {
  assert.deepEqual(DialogAnswer.choose("db", "pg").toWire(), {
    question_id: "db",
    selected: ["pg"],
  });
  const note = new DialogAnswer({ questionId: "note", text: "hi" });
  assert.deepEqual(note.toWire(), { question_id: "note", selected: [], text: "hi" });
  assert.deepEqual(DialogAnswer.fromWire(note.toWire()), note);
  assert.deepEqual(new Confirmation({ dialogId: "d", option: "switch" }).toWire(), {
    dialog_id: "d",
    option: "switch",
  });
});
