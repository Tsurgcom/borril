use crate::peer::{Daemon, WAIT};
use borrild::{DaemonConfig, GivenCredentials, ProviderCredentials};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

async fn first_request_head(kind: &str, extra: Value) -> String {
    let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let daemon = Daemon::start(Vec::new()).await;
    let host = daemon.peer("host").await;
    let mut provider = json!({
        "id": "local", "kind": kind,
        "base_url": format!("http://{}/v1", server.local_addr().unwrap()),
    });
    for (key, value) in extra.as_object().unwrap() {
        provider[key] = value.clone();
    }
    host.call("registry.register_provider", provider).await;
    host.call(
        "template.upsert",
        json!({"id": "shop", "model": "local/small"}),
    )
    .await;
    host.dispatch("shop:ana", "hi", json!({})).await;
    let request = async {
        let (mut stream, _) = server.accept().await.unwrap();
        let mut head = Vec::new();
        while !head.ends_with(b"\r\n\r\n") {
            head.push(stream.read_u8().await.unwrap());
        }
        let refusal = b"HTTP/1.1 400 Bad Request\r\ncontent-length: 0\r\nconnection: close\r\n\r\n";
        let _ = stream.write_all(refusal).await;
        String::from_utf8(head).unwrap().to_lowercase()
    };
    tokio::time::timeout(WAIT, request)
        .await
        .expect("the provider is called")
}

#[tokio::test]
async fn every_openai_compatible_kind_sends_the_key_it_was_given() {
    for kind in [
        "openai_chat",
        "gemini",
        "deepseek",
        "openrouter",
        "llama_cpp",
        "ollama",
        "openai_compat",
    ] {
        let head = first_request_head(kind, json!({"api_key": "local-key-1"})).await;
        assert!(
            head.contains("authorization: bearer local-key-1"),
            "{kind}: {head}"
        );
    }
}

#[tokio::test]
async fn a_local_server_registered_without_a_key_gets_none() {
    for kind in ["llama_cpp", "ollama"] {
        let head = first_request_head(kind, json!({})).await;
        assert!(!head.contains("authorization"), "{kind}: {head}");
    }
}

#[tokio::test]
async fn a_kind_that_needs_a_key_is_registered_only_when_its_variable_names_one() {
    let mut given = GivenCredentials::new();
    given.set_key("gemini", "key-of-gemini");
    let config = DaemonConfig {
        credentials: ProviderCredentials::Given(given),
        ..DaemonConfig::default()
    };
    let daemon = Daemon::start_with(Vec::new(), config).await;
    let host = daemon.peer("host").await;
    let register = |kind: &str, var: &str| {
        host.try_call(
            "registry.register_provider",
            json!({"id": "p", "kind": kind, "api_key_env": var}),
        )
    };
    register("gemini", "GEMINI_API_KEY").await.unwrap();
    for (kind, var) in [
        ("openai_chat", "OPENAI_API_KEY"),
        ("deepseek", "DEEPSEEK_API_KEY"),
        ("openrouter", "OPENROUTER_API_KEY"),
        ("deepseek", "GEMINI_API_KEY"),
    ] {
        let refused = register(kind, var).await.unwrap_err();
        assert_eq!(refused.code, -32002);
        assert!(
            refused.message.contains("names no key"),
            "{kind}: {refused:?}"
        );
    }
}
