use borril_runtime::prelude::*;

const CUSTOM_USER_CATALOG_JSON: &str = r#"{
  "version": 1,
  "providers": {
    "lab_vllm": {
      "name": "Internal Lab vLLM Cluster",
      "api": "openai_chat",
      "base_url": "http://10.0.4.20:8000/v1",
      "api_key_env": ["LAB_VLLM_TOKEN"],
      "options": {
        "cache_mode": "LocalSlot"
      },
      "models": {
        "qwen3-coder-32b": {
          "name": "Qwen3 Coder 32B (Lab)",
          "aliases": ["lab-fast", "local-coder"],
          "context_window": 131072,
          "max_output_tokens": 16384,
          "pricing": { "input": 0.0, "output": 0.0 },
          "capabilities": {
            "reasoning": true,
            "tool_call": true,
            "structured_output": true
          }
        }
      }
    },
    "anthropic": {
      "models": {
        "claude-sonnet-4-6": {
          "aliases": ["corp-default"],
          "pricing": {
            "input": 2.4,
            "output": 12.0,
            "cache_read": 0.24,
            "cache_write": 3.0
          }
        }
      }
    }
  }
}"#;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let catalog = ModelCatalog::with_builtin_defaults();
    catalog.merge_json_str(CUSTOM_USER_CATALOG_JSON)?;

    let local = catalog.resolve_model(None, "lab-fast");
    println!(
        "Resolved alias 'lab-fast' -> provider={} id={} ctx={} known={}",
        local.provider, local.id, local.context_window, local.known
    );

    let enterprise = catalog.resolve_model(Some("anthropic"), "corp-default");
    println!(
        "Resolved alias 'corp-default' -> provider={} id={} ctx={} adaptive_thinking={}",
        enterprise.provider,
        enterprise.id,
        enterprise.context_window,
        enterprise.capabilities.adaptive_thinking
    );

    let rt = BorrilRuntime::builder()
        .catalog(catalog.clone())
        .build()
        .await?;

    let sample_usage = TokenUsage {
        input_tokens: 25_000,
        output_tokens: 1_500,
        cached_read_tokens: 18_000,
        cache_write_tokens: 2_000,
        ..Default::default()
    };
    let cost = rt
        .pricing()
        .calculate("anthropic", "claude-sonnet-4-6", &sample_usage);
    println!(
        "Negotiated enterprise cost for sample turn: ${:.5} (pricing_known={})",
        cost.total_usd, cost.pricing_known
    );

    let lab_info = catalog
        .provider("lab_vllm")
        .expect("lab_vllm registered via JSON");
    let lab_provider = build_provider(&lab_info, &catalog, |_| Some("lab-dev-token".into()))?;
    println!(
        "Constructed provider '{}' dynamically from JSON (max_context={})",
        lab_provider.id(),
        lab_provider
            .capabilities("qwen3-coder-32b")
            .max_context_tokens
    );

    rt.shutdown().await;
    Ok(())
}
