# Borril — Native Provider Trait, Adapters & Data-Driven Model Catalog

Borril uses a thin, native Rust provider trait backed by **three HTTP/2 + SSE wire adapters** and a **fully data-driven [`ModelCatalog`](../borril/crates/borril-providers/src/catalog.rs)**:

1. **`AnthropicMessagesProvider`** (`/v1/messages`) — up to 4 explicit `cache_control` breakpoints (`5m` / `1h`), catalog-driven adaptive thinking (`thinking: { type: "adaptive", display: "summarized" }` + `output_config.effort`, or legacy `budget_tokens` strictly for pre-4.6 models), compliant mid-conversation `role: "system"` placement, native `output_config.format` JSON Schema, and multimodal images/PDFs.
2. **`OpenAiResponsesProvider`** (`/v1/responses`) — stateful `previous_response_id` incremental continuation (always carrying per-turn `recalled_context` and automatically retrying once with full history if a server-side response expires), verbatim same-model encrypted reasoning replay, `function_call` item `id`/`status` replay, catalog-gated `reasoning` options, and strict `text.format` JSON Schema.
3. **`OpenAiCompatProvider`** (`/chat/completions`) — Gemini, DeepSeek, OpenRouter, Groq, vLLM, Ollama, `llama.cpp`, and custom OpenAI-compatible endpoints, with `reasoning_content` / `reasoning_details` preservation, safe tool-call assembly, `max_completion_tokens` / `cache_prompt` options, and implicit prefix caching.

No model names, context windows, capability flags, or USD prices are hard-coded in Rust.

---

## 1. Stream Contract & Error Classification

All three adapters share one SSE driver (`http_common::drive_sse_stream`) that guarantees **exactly one terminal event** (`ProviderEvent::Completed` or `ProviderEvent::Error`) on every stream:

- **Clean completion** (`message_stop`, `response.completed`/`response.incomplete`, `[DONE]`) -> `ProviderEvent::Completed { stop_reason, usage }`.
- **Premature EOF** before a terminal marker -> `ProviderEvent::Error(ProviderError::TransientNetwork { detail: "stream ended before terminal event" })` (never synthesized as `Completed`, and half-built tool calls are never flushed).
- **Idle stream timeout** (`HttpTransportConfig::idle_stream_timeout`, default 120s) -> `ProviderEvent::Error(ProviderError::TransientNetwork { .. })`.
- **Cancellation** (`cancel.cancelled()`) -> `ProviderEvent::Completed { stop_reason: StopReason::Aborted, usage }`.
- **Mid-stream & HTTP error classification**:
  - `401` / `403` and quota/billing exhaustion (`429 insufficient_quota`, `billing`, plan limits) -> `ProviderError::AuthFatal` (never retried as rate limit).
  - `413` and provider-specific overflow patterns (Anthropic `request_too_large` / `prompt is too long`, OpenAI, Gemini, xAI, Groq, OpenRouter, Together, Mistral, llama.cpp, vLLM, Ollama, LM Studio, DashScope, MiniMax, Kimi) -> `ProviderError::ContextOverflow`.
  - `429` (non-quota) -> `ProviderError::TransientRateLimit { retry_after_ms }`, parsing `retry-after-ms` and `retry-after` (numeric seconds **or** RFC 7231 HTTP-date).
  - `408`, `500`, `502`, `503`, `504`, `520`, `524`, `525`, `529`, `server_error`, `overloaded_error` -> `ProviderError::TransientNetwork` (with `ProviderError::is_overloaded()` for capacity-shedding responses).
  - `x-should-retry: false` overrides retryable status codes to `InvalidRequest`; `x-should-retry: true` elevates 4xx errors (other than auth/quota/overflow) to `TransientNetwork`.

### Strict Tool Schemas
Strict constrained decoding (`strict: true`) is enabled on tool definitions **only** when the model supports strict tools AND the schema is strict-compatible (object root with non-empty `properties`, every declared property listed in `required` recursively across `properties`, `items`, `anyOf`, `oneOf`, `allOf`, `$defs`/`definitions`, and no open `additionalProperties: true`). Tools with optional parameters automatically stay non-strict so providers never reject requests with HTTP 400.

### Transport & Secret Hygiene
- All config structs (`AnthropicConfig`, `OpenAiResponsesConfig`, `OpenAiCompatConfig`) implement custom `Debug` that redacts `api_key` and sensitive headers (`authorization`, `x-api-key`, etc.).
- API keys are trimmed of leading/trailing whitespace; keys containing illegal HTTP header bytes fail fast with `ProviderError::AuthFatal`.
- Embedders can inject a custom `reqwest::Client` (`.with_client(...)`) and tune `HttpTransportConfig { connect_timeout, idle_stream_timeout, pool_idle_timeout, tcp_keepalive }`.

---

## 2. Data-Driven Model Catalog (`ModelCatalog`)

`ModelCatalog` layers four sources in order, **deep-merging field-by-field per provider and model id** so later layers only override the fields they specify:

| Layer | Source | Notes |
| --- | --- | --- |
| 1 | Built-in `data/models.default.json` | Embedded via `include_str!`; works 100% offline with defaults for Anthropic, OpenAI, Gemini, DeepSeek, OpenRouter, Groq, Ollama, `llama.cpp`, and vLLM. |
| 2 | User JSON file(s) | `catalog.merge_file(path)` or `ModelCatalog::from_env()` reading `BORRIL_MODELS` (OS path-list) and `BORRIL_CONFIG`. |
| 3 | Optional remote endpoint(s) | Async `catalog.refresh_remote(&source, &client)` with on-disk cache, TTL, and `ETag` / `If-Modified-Since` conditional GETs. Network/parse errors fall back silently to the cached or prior layer with warnings. |
| 4 | Programmatic overrides | `catalog.upsert_model(...)`, `catalog.upsert_provider(...)`, `catalog.set_default_context_window(...)`. |

### Remote Catalog Formats (`RemoteCatalogFormat`)
1. `Borril` — native Borril catalog document (`{ version, model_defaults, providers }`).
2. `ModelsDev` — `models.dev` `api.json` format.
3. `OpenRouter` — OpenRouter `/api/v1/models` format (`$/token` strings automatically converted to `$/1M tokens`).
4. `OpenAiModels` — plain OpenAI-style `/v1/models` listings (`{ "data": [{ "id": "...", "max_model_len": ... }] }`) for Ollama, vLLM, and `llama.cpp`.

### Model Lookup Order (`catalog.resolve_model(provider_hint, model_id)`)
1. Exact model `id` (under `provider_hint` first, then across providers).
2. Exact alias match in `aliases`.
3. Provider-qualified `"provider/model"` split & match.
4. Longest-prefix fallback (respecting token boundaries `-`, `.`, `:`, `@`, `_`, `/`; local providers with `$0` defaults do not fall through to cloud pricing).
5. Synthesized fallback inheriting provider + global `model_defaults`, marked `known: false`.

`PricingRegistry` is a live view over `ModelCatalog` (`PricingRegistry::from_catalog(catalog)`), and `build_provider(&provider_info, &catalog, env_lookup)` constructs any of the three wire adapters purely from catalog JSON.

---

## 3. Catalog JSON Schema & Example `borril.models.json`

Every field in an override document is optional and deep-merged over the built-in defaults:

```json
{
  "version": 1,
  "model_defaults": {
    "context_window": 128000,
    "max_output_tokens": 16384
  },
  "providers": {
    "anthropic": {
      "models": {
        "claude-opus-5-5": {
          "pricing": {
            "input": 3.5,
            "cache_read": 0.175
          }
        }
      }
    },
    "lab_vllm": {
      "name": "Lab GPU vLLM",
      "api": "openai_chat",
      "base_url": "http://gpu-box.internal:8000/v1",
      "api_key_env": ["LAB_VLLM_API_KEY"],
      "headers": {
        "x-team": "physics-research"
      },
      "options": {
        "cache_mode": "LocalSlot",
        "replay_reasoning_content": true
      },
      "model_defaults": {
        "pricing": {
          "input": 0,
          "output": 0,
          "cache_read": 0,
          "cache_write": 0
        },
        "capabilities": {
          "tool_call": true,
          "reasoning": true,
          "mid_convo_system": false
        }
      },
      "models": {
        "qwen3-coder-32b": {
          "name": "Qwen3 Coder 32B",
          "family": "qwen3",
          "aliases": ["qwen-coder"],
          "context_window": 131072,
          "max_output_tokens": 16384,
          "capabilities": {
            "structured_output": true,
            "input_modalities": ["text"]
          }
        }
      }
    }
  }
}
```

Load it at startup by setting:

```bash
export BORRIL_MODELS=/path/to/borril.models.json
```

Or programmatically in Rust:

```rust
use borril_providers::{ModelCatalog, PricingRegistry, build_provider_from_env};

let (catalog, warnings) = ModelCatalog::from_env();
let pricing = PricingRegistry::from_catalog(catalog.clone());
let vllm_info = catalog.provider("lab_vllm").expect("configured in borril.models.json");
let provider = build_provider_from_env(&vllm_info, &catalog)?;
```

### Schema Field Reference

- **Provider fields**: `id`, `name`, `api` (`"anthropic_messages" | "openai_responses" | "openai_chat"`), `base_url`, `base_url_env: string[]`, `api_key_env: string[]`, `headers: { key: val }`, `options: { api_version, cache_mode, max_cache_breakpoints, max_tokens_field, send_prompt_cache_key, cache_prompt, replay_reasoning_content, replay_reasoning_details, stateful_continuation }`, `model_defaults`, `models`.
- **Model fields**: `id`, `name`, `family`, `aliases: string[]`, `context_window`, `max_output_tokens`, `pricing: { input, output, cache_read, cache_write, cache_write_1h, reasoning }`, `capabilities: { reasoning, reasoning_efforts, adaptive_thinking, thinking_always_on, input_modalities, output_modalities, tool_call, structured_output, strict_tools, prompt_cache, mid_convo_system, temperature, interleaved_reasoning_field }`, `knowledge_cutoff`, `release_date`, `deprecated`, `extra`.
