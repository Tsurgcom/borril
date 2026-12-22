// @ts-check

/**
 * The SDK from plain JavaScript, with types from JSDoc.
 *
 * Nothing here is compiled. `// @ts-check` makes an editor check the file with
 * the types the package ships, and the tool's arguments are typed from its
 * `params`, so `minutes` below is a number without an annotation. The reply is
 * read event by event, as a web or chat front end would.
 *
 *     node sdk/typescript/examples/06-plain-javascript.js "Plan a 90 minute study session"
 *
 * It runs offline with a scripted model, or with the model in `BORRIL_MODEL`
 * when that is set.
 */

import { Agent, ProviderSpec, s, tool } from "borril";

/**
 * @typedef {object} Block
 * @property {string} topic What to work on.
 * @property {number} minutes How long to work on it.
 */

/** @type {Block[]} */
const plan = [];

export const addBlock = tool({
  name: "add_block",
  description: "Add a block of work to the study plan.",
  params: {
    topic: s.string("What to work on."),
    minutes: s.integer("How long to work on it."),
  },
  run: ({ topic, minutes }) => {
    plan.push({ topic, minutes });
    return { planned: plan.reduce((total, block) => total + block.minutes, 0) };
  },
});

const model = process.env.BORRIL_MODEL;

export const agent = new Agent({
  model: model ?? "scripted/model",
  provider: model
    ? null
    : ProviderSpec.scripted("scripted", [
        [
          ["add_block", { topic: "Read the chapter", minutes: 50 }],
          ["add_block", { topic: "Practice problems", minutes: 40 }],
        ],
        "Read for 50 minutes, then practise for 40.",
      ]),
  instructions: "You plan study sessions. Add every block with add_block.",
  tools: [addBlock],
});

/**
 * Runs one turn and prints it as it happens.
 *
 * @param {string} message What to ask the agent.
 * @returns {Promise<Block[]>} The plan so far.
 */
export async function study(message) {
  for await (const event of agent.stream(message)) {
    if (event.type === "text_delta") process.stdout.write(event.text);
    if (event.type === "tool_call") console.log(`[${event.name}]`, event.args);
    if (event.type === "turn_failed") throw new Error(event.detail || event.code);
  }
  process.stdout.write("\n");
  return plan;
}

if (process.argv[1] === import.meta.filename) {
  try {
    await agent.start();
    console.table(await study(process.argv[2] ?? "Plan a 90 minute study session"));
  } finally {
    await agent.close();
  }
}
