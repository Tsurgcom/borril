export const swapTargets = [
  { kind: "key", text: "export OPENAI_API_KEY=sk-..." },
  { kind: "connect", text: "borril connect openai" },
  { kind: "model", text: "openai/gpt-6.3-astra" },
] as const;

export type SwapKind = (typeof swapTargets)[number]["kind"];

export const swapAttribute = "data-model-swap";
