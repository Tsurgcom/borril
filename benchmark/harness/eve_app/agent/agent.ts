import { createOpenAI } from "@ai-sdk/openai";
import { defineAgent } from "eve";

const openai = createOpenAI({ baseURL: process.env.SIM_URL, apiKey: "x" });

export default defineAgent({
  model: openai.responses("gpt-5.5"),
  modelContextWindowTokens: Number(process.env.SIM_WINDOW ?? 1_050_000),
});
