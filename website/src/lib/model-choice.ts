import catalogModels from "virtual:borril-models";
import { useSyncExternalStore } from "react";

export type Protocol = "openai" | "anthropic";

export type ProviderApi =
  "openai_responses" | "openai_chat" | "anthropic_messages";

export interface ProviderOption {
  id: string;
  name: string;
  protocol: Protocol;
  api: ProviderApi;
  builtin: boolean;
  keyVar?: string;
  keyPrefix?: string;
  keyUrl?: string;
  baseUrl?: string;
  urlVar?: string;
  defaultModel: string;
  modelsUrl?: string;
}

export const customProviderId = "custom";

export const providers: ProviderOption[] = [
  {
    id: "openai",
    name: "OpenAI",
    protocol: "openai",
    api: "openai_responses",
    builtin: true,
    keyVar: "OPENAI_API_KEY",
    keyPrefix: "sk-",
    keyUrl: "https://platform.openai.com/api-keys",
    defaultModel: "gpt-6.3-astra",
  },
  {
    id: "openrouter",
    name: "OpenRouter",
    protocol: "openai",
    api: "openai_chat",
    builtin: true,
    keyVar: "OPENROUTER_API_KEY",
    keyPrefix: "sk-or-",
    keyUrl: "https://openrouter.ai/settings/keys",
    defaultModel: "openai/gpt-6.3-astra",
    modelsUrl: "https://openrouter.ai/models",
  },
  {
    id: "gemini",
    name: "Google Gemini",
    protocol: "openai",
    api: "openai_chat",
    builtin: true,
    keyVar: "GEMINI_API_KEY",
    keyPrefix: "AIza",
    keyUrl: "https://aistudio.google.com/apikey",
    defaultModel: "gemini-pro-latest",
  },
  {
    id: "deepseek",
    name: "DeepSeek",
    protocol: "openai",
    api: "openai_chat",
    builtin: true,
    keyVar: "DEEPSEEK_API_KEY",
    keyPrefix: "sk-",
    keyUrl: "https://platform.deepseek.com/api_keys",
    defaultModel: "deepseek-v4-pro",
  },
  {
    id: "groq",
    name: "Groq",
    protocol: "openai",
    api: "openai_chat",
    builtin: true,
    keyVar: "GROQ_API_KEY",
    keyPrefix: "gsk_",
    keyUrl: "https://console.groq.com/keys",
    defaultModel: "openai/gpt-oss-120b",
  },
  {
    id: "mistral",
    name: "Mistral",
    protocol: "openai",
    api: "openai_chat",
    builtin: false,
    keyVar: "MISTRAL_API_KEY",
    keyUrl: "https://console.mistral.ai/api-keys",
    baseUrl: "https://api.mistral.ai/v1",
    defaultModel: "mistral-large-latest",
    modelsUrl: "https://docs.mistral.ai/getting-started/models/",
  },
  {
    id: "xai",
    name: "xAI",
    protocol: "openai",
    api: "openai_chat",
    builtin: false,
    keyVar: "XAI_API_KEY",
    keyPrefix: "xai-",
    keyUrl: "https://console.x.ai",
    baseUrl: "https://api.x.ai/v1",
    defaultModel: "grok-4",
    modelsUrl: "https://docs.x.ai/docs/models",
  },
  {
    id: "together",
    name: "Together AI",
    protocol: "openai",
    api: "openai_chat",
    builtin: false,
    keyVar: "TOGETHER_API_KEY",
    keyUrl: "https://api.together.ai/settings/api-keys",
    baseUrl: "https://api.together.ai/v1",
    defaultModel: "meta-llama/Llama-3.3-70B-Instruct-Turbo",
    modelsUrl: "https://docs.together.ai/docs/serverless-models",
  },
  {
    id: "fireworks",
    name: "Fireworks AI",
    protocol: "openai",
    api: "openai_chat",
    builtin: false,
    keyVar: "FIREWORKS_API_KEY",
    keyPrefix: "fw_",
    keyUrl: "https://app.fireworks.ai/settings/users/api-keys",
    baseUrl: "https://api.fireworks.ai/inference/v1",
    defaultModel: "accounts/fireworks/models/llama-v3p3-70b-instruct",
    modelsUrl: "https://fireworks.ai/models",
  },
  {
    id: "cerebras",
    name: "Cerebras",
    protocol: "openai",
    api: "openai_chat",
    builtin: false,
    keyVar: "CEREBRAS_API_KEY",
    keyPrefix: "csk-",
    keyUrl: "https://cloud.cerebras.ai",
    baseUrl: "https://api.cerebras.ai/v1",
    defaultModel: "llama-3.3-70b",
    modelsUrl: "https://inference-docs.cerebras.ai/models/overview",
  },
  {
    id: "ollama",
    name: "Ollama (local)",
    protocol: "openai",
    api: "openai_chat",
    builtin: true,
    urlVar: "OLLAMA_URL",
    baseUrl: "http://127.0.0.1:11434/v1",
    defaultModel: "qwen3",
    modelsUrl: "https://ollama.com/library",
  },
  {
    id: "llama_cpp",
    name: "llama.cpp server (local)",
    protocol: "openai",
    api: "openai_chat",
    builtin: true,
    urlVar: "LLAMA_CPP_URL",
    baseUrl: "http://127.0.0.1:8080/v1",
    defaultModel: "local-model",
  },
  {
    id: "vllm",
    name: "vLLM (local)",
    protocol: "openai",
    api: "openai_chat",
    builtin: true,
    urlVar: "VLLM_URL",
    baseUrl: "http://127.0.0.1:8000/v1",
    defaultModel: "Qwen/Qwen3-8B",
  },
  {
    id: "lmstudio",
    name: "LM Studio (local)",
    protocol: "openai",
    api: "openai_chat",
    builtin: false,
    baseUrl: "http://127.0.0.1:1234/v1",
    defaultModel: "local-model",
  },
  {
    id: "anthropic",
    name: "Anthropic",
    protocol: "anthropic",
    api: "anthropic_messages",
    builtin: true,
    keyVar: "ANTHROPIC_API_KEY",
    keyPrefix: "sk-ant-",
    keyUrl: "https://console.anthropic.com/settings/keys",
    defaultModel: "claude-opus-5-5",
  },
  {
    id: "minimax",
    name: "MiniMax",
    protocol: "anthropic",
    api: "anthropic_messages",
    builtin: false,
    keyVar: "MINIMAX_API_KEY",
    keyUrl: "https://platform.minimax.io",
    baseUrl: "https://api.minimax.io/anthropic",
    defaultModel: "MiniMax-M2",
    modelsUrl: "https://platform.minimax.io/docs",
  },
];

export interface CustomProvider {
  id: string;
  baseUrl: string;
  keyVar: string;
}

export interface ModelChoice {
  protocol: Protocol;
  provider: string;
  model: string;
  custom: CustomProvider;
}

export const defaultChoice: ModelChoice = {
  protocol: "openai",
  provider: "openai",
  model: "gpt-6.3-astra",
  custom: { id: "", baseUrl: "", keyVar: "" },
};

export function modelsOf(provider: string): string[] {
  return catalogModels[provider] ?? [];
}

export function providersFor(protocol: Protocol) {
  return providers.filter((p) => p.protocol === protocol);
}

export function resolveProvider(choice: ModelChoice): ProviderOption {
  if (choice.provider !== customProviderId) {
    const known = providers.find((p) => p.id === choice.provider);
    if (known) return known;
  }
  const id = choice.custom.id.trim() || "my_provider";
  const keyVar = choice.custom.keyVar.trim();
  return {
    id,
    name: "Custom",
    protocol: choice.protocol,
    api: choice.protocol === "anthropic" ? "anthropic_messages" : "openai_chat",
    builtin: false,
    keyVar: keyVar || undefined,
    baseUrl:
      choice.custom.baseUrl.trim() ||
      (choice.protocol === "anthropic"
        ? "https://llm.example.com/anthropic"
        : "https://llm.example.com/v1"),
    defaultModel: "",
  };
}

export function modelRef(choice: ModelChoice) {
  const provider = resolveProvider(choice);
  const model = choice.model.trim() || provider.defaultModel || "model-id";
  return { provider, model, reference: `${provider.id}/${model}` };
}

export function keyLine(provider: ProviderOption) {
  if (provider.keyVar)
    return `export ${provider.keyVar}=${provider.keyPrefix ?? ""}...`;
  if (provider.urlVar) return `export ${provider.urlVar}=${provider.baseUrl}`;
  return `# ${provider.id} needs no API key`;
}

export function connectLine(provider: ProviderOption) {
  if (provider.keyVar) return `borril connect ${provider.id}`;
  if (provider.urlVar)
    return `borril connect ${provider.id} --base-url ${provider.baseUrl}`;
  return `# ${provider.id} needs no API key`;
}

const storageKey = "borril-model";
const listeners = new Set<() => void>();
let cached: ModelChoice | undefined;

function read(): ModelChoice {
  if (cached) return cached;
  try {
    const stored = JSON.parse(localStorage.getItem(storageKey) ?? "null");
    cached =
      stored && typeof stored.provider === "string"
        ? {
            ...defaultChoice,
            ...stored,
            custom: { ...defaultChoice.custom, ...stored.custom },
          }
        : defaultChoice;
  } catch {
    cached = defaultChoice;
  }
  return cached as ModelChoice;
}

function subscribe(listener: () => void) {
  listeners.add(listener);
  const onStorage = (event: StorageEvent) => {
    if (event.key !== storageKey) return;
    cached = undefined;
    listener();
  };
  window.addEventListener("storage", onStorage);
  return () => {
    listeners.delete(listener);
    window.removeEventListener("storage", onStorage);
  };
}

export function setModelChoice(next: ModelChoice) {
  cached = next;
  try {
    localStorage.setItem(storageKey, JSON.stringify(next));
  } catch {}
  for (const listener of listeners) listener();
}

export function useModelChoice() {
  return useSyncExternalStore(subscribe, read, () => defaultChoice);
}
