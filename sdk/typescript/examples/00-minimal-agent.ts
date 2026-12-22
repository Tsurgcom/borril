/**
 * The smallest agent: one typed tool and a two-turn conversation.
 *
 * `tool` turns a function into a tool; `description` is what the model reads.
 * `agent.ask(..., { stream: true })` runs a turn and streams its reasoning,
 * tool calls and answer to the terminal. Both questions go to the same session,
 * so the second is answered with the first in context.
 *
 *     node sdk/typescript/examples/00-minimal-agent.ts
 *
 * Without credentials for the model's provider it runs offline: a scripted
 * model, registered with `ProviderSpec.scripted`, plays the model's part, and
 * everything else is real. Set `BORRIL_MODEL` to choose a provider/model and
 * its API key to talk to it, and pass --repl to chat with the agent yourself.
 */

import { Agent, ProviderSpec, ReasoningEffort, s, tool } from "borril";

const FORECASTS: Record<string, { temperatureC: number; condition: string; rain: string }> = {
  paris: { temperatureC: 18, condition: "partly cloudy", rain: "40%" },
  tokyo: { temperatureC: 22, condition: "sunny", rain: "10%" },
};

export const getWeather = tool({
  name: "get_weather",
  description: "Get the weekend weather forecast for a city.",
  params: { city: s.string() },
  run: ({ city }) => ({
    city,
    ...(FORECASTS[city.toLowerCase()] ?? { temperatureC: 20, condition: "mild", rain: "20%" }),
  }),
});

const MODEL = process.env.BORRIL_MODEL ?? "anthropic/claude-sonnet-5-5";
const PROVIDER = MODEL.split("/", 1)[0] ?? "";
const KEYS: Record<string, string> = { anthropic: "ANTHROPIC_API_KEY", openai: "OPENAI_API_KEY" };
const apiKey = process.env[KEYS[PROVIDER] ?? ""];

const OFFLINE_MODEL = ProviderSpec.scripted(PROVIDER, [
  [
    ["get_weather", { city: "Paris" }],
    ["get_weather", { city: "Tokyo" }],
  ],
  "Tokyo: sunny, 22 °C and only a 10% chance of rain. Paris is cloudier.",
  "Light layers and sunglasses; Tokyo will be warm and bright.",
]);

export const agent = new Agent({
  model: MODEL,
  provider: apiKey ? null : OFFLINE_MODEL,
  reasoningEffort: ReasoningEffort.MEDIUM,
  instructions:
    "Use get_weather to check the weather before answering. " +
    "Recommend the city with the better weather for a picnic.",
  tools: [getWeather],
});

if (process.argv[1] === import.meta.filename) {
  if (process.argv.includes("--repl")) {
    await agent.repl();
  } else {
    await agent.ask("Paris or Tokyo for a picnic this weekend?", { stream: true });
    await agent.ask("What should I wear there?", { stream: true });
  }
  await agent.close();
}
