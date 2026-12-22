// @ts-check
import { Agent } from "../src/agent.ts";
import { s } from "../src/schema.ts";

export const agent = new Agent({
  model: "scripted/x",
  outputSchema: { city: s.string(), people: s.integer().optional() },
});

/** @param {string} question */
export async function ask(question) {
  const { output } = await agent.run(question);
  /** @type {string} */
  const city = output.city;
  /** @type {number | undefined} */
  const people = output.people;
  // @ts-expect-error
  return { city, people, country: output.country };
}

// @ts-expect-error
export const misspelled = () => new Agent({ model: "scripted/x", instruction: "Be brief." });
