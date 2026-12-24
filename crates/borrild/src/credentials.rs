use borril_providers::{ModelCatalog, ProviderApi, ProviderInfo};
use std::collections::BTreeMap;

/// Where the daemon finds the API keys and base URLs of the catalog's model providers.
#[derive(Clone, Debug, Default)]
pub enum ProviderCredentials {
    /// The variables each provider names in `api_key_env` and `base_url_env`. `borrild`
    /// uses this.
    #[default]
    Environment,
    /// Credentials the host read from its own store. Keys never come from the environment;
    /// a base URL the store lacks still may, since it is not a secret. The `borril` CLI uses
    /// this.
    Given(GivenCredentials),
}

/// API keys and base URLs by provider id, handed to the daemon by its host.
///
/// Its `Debug` output names the providers and never shows a key.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct GivenCredentials {
    keys: BTreeMap<String, String>,
    base_urls: BTreeMap<String, String>,
}

impl std::fmt::Debug for GivenCredentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GivenCredentials")
            .field("keys", &self.keys.keys().collect::<Vec<_>>())
            .field("base_urls", &self.base_urls)
            .finish()
    }
}

impl GivenCredentials {
    /// Creates an empty set.
    pub fn new() -> Self {
        Self::default()
    }

    /// Sets the API key of `provider`. A blank key is ignored.
    pub fn set_key(&mut self, provider: impl Into<String>, key: impl Into<String>) {
        let key = key.into();
        if !key.trim().is_empty() {
            self.keys.insert(provider.into(), key.trim().to_string());
        }
    }

    /// Sets the base URL of `provider`, for a local server that needs no key. A blank URL
    /// is ignored.
    pub fn set_base_url(&mut self, provider: impl Into<String>, url: impl Into<String>) {
        let url = url.into();
        if !url.trim().is_empty() {
            self.base_urls
                .insert(provider.into(), url.trim().to_string());
        }
    }

    /// Returns the API key of `provider`.
    pub fn key(&self, provider: &str) -> Option<&str> {
        self.keys.get(provider).map(String::as_str)
    }

    /// Returns the base URL of `provider`.
    pub fn base_url(&self, provider: &str) -> Option<&str> {
        self.base_urls.get(provider).map(String::as_str)
    }

    /// Returns every stored key with the provider it belongs to.
    pub fn keys(&self) -> impl Iterator<Item = (&str, &str)> {
        self.keys.iter().map(|(p, k)| (p.as_str(), k.as_str()))
    }

    /// Whether neither a key nor a base URL is set for any provider.
    pub fn is_empty(&self) -> bool {
        self.keys.is_empty() && self.base_urls.is_empty()
    }
}

impl ProviderCredentials {
    /// Answers `var`, one of `info`'s `api_key_env` or `base_url_env` names, from this
    /// source.
    pub fn lookup(&self, info: &ProviderInfo, var: &str) -> Option<String> {
        match self {
            Self::Environment => std::env::var(var).ok(),
            Self::Given(given) => {
                if info.api_key_env.iter().any(|v| v == var) {
                    given.key(&info.id).map(str::to_string)
                } else if info.base_url_env.iter().any(|v| v == var) {
                    given
                        .base_url(&info.id)
                        .map(str::to_string)
                        .or_else(|| std::env::var(var).ok())
                } else {
                    None
                }
            }
        }
    }

    /// Answers `var` for a host that registers a provider of `kind`, one that
    /// `registry.register_provider` takes, at `base_url` by naming the variable. A variable
    /// no catalog provider names as its key is read from the process environment. A catalog
    /// key variable is answered from this source only for a registration that sends the key
    /// where its own provider lives: a `kind` made for that provider or its API, and the
    /// same origin as that provider's. Without a base URL, that is the origin of the service
    /// `kind` is made for.
    pub fn key_for_env(
        &self,
        providers: &[ProviderInfo],
        var: &str,
        kind: &str,
        base_url: Option<&str>,
    ) -> Option<String> {
        let Self::Given(given) = self else {
            return std::env::var(var).ok();
        };
        let Some(owner) = providers
            .iter()
            .find(|info| info.api_key_env.iter().any(|v| v == var))
        else {
            return std::env::var(var).ok();
        };
        let service = match kind {
            "openai_responses" | "openai_chat" => "openai",
            _ => kind,
        };
        let same_api = owner.id == service
            || match kind {
                "anthropic" => owner.api == ProviderApi::AnthropicMessages,
                "openai" | "openai_responses" => owner.api == ProviderApi::OpenAiResponses,
                _ => owner.api == ProviderApi::OpenAiChat,
            };
        let home = given.base_url(&owner.id).unwrap_or(owner.base_url.as_str());
        let target = base_url.map(str::to_string).or_else(|| {
            ModelCatalog::builtin_shared()
                .provider(service)
                .map(|info| info.base_url)
        });
        let same_place = target.is_some_and(|url| origin(&url) == origin(home));
        if !(same_api && same_place) {
            return None;
        }
        given.key(&owner.id).map(str::to_string)
    }

    fn present(&self, info: &ProviderInfo, vars: &[String]) -> bool {
        vars.iter().any(|var| {
            self.lookup(info, var)
                .is_some_and(|value| !value.trim().is_empty())
        })
    }

    /// Whether this source has an API key for `info`.
    pub fn has_key(&self, info: &ProviderInfo) -> bool {
        self.present(info, &info.api_key_env)
    }

    /// Whether the daemon registers `info` from this source: a provider that needs a key
    /// once it has one, a local one once it has a key or a base URL, and a provider the
    /// built-in catalog does not know whenever it names a base URL of its own.
    pub fn registers(&self, info: &ProviderInfo, builtin: bool) -> bool {
        let key_present = self.has_key(info);
        if requires_api_key(info) {
            return key_present;
        }
        key_present || self.has_base_url(info) || (!builtin && !info.base_url.trim().is_empty())
    }

    /// What to do so that this source [registers](Self::registers) `info`: set a variable of
    /// the process environment, or run `borril connect` when the host gives the credentials.
    /// `None` when neither helps.
    pub fn remedy(&self, info: &ProviderInfo) -> Option<String> {
        let needs_key = requires_api_key(info);
        let vars = if needs_key {
            &info.api_key_env
        } else {
            &info.base_url_env
        };
        if vars.is_empty() {
            return None;
        }
        Some(match self {
            Self::Given(_) if needs_key => format!("run `borril connect {}`", info.id),
            Self::Given(_) => format!("run `borril connect {} --base-url URL`", info.id),
            Self::Environment => format!("set {}", vars.join(" or ")),
        })
    }

    /// Whether this source has a base URL for `info`.
    pub fn has_base_url(&self, info: &ProviderInfo) -> bool {
        self.present(info, &info.base_url_env)
            || matches!(self, Self::Given(given) if given.base_url(&info.id).is_some())
    }
}

fn origin(url: &str) -> String {
    let url = url.trim().to_lowercase();
    let (scheme, rest) = url.split_once("://").unwrap_or(("", url.as_str()));
    let host = rest.split(['/', '?', '#']).next().unwrap_or("");
    let host = match (scheme, host.rsplit_once(':')) {
        ("https", Some((h, "443"))) | ("http", Some((h, "80"))) => h,
        _ => host,
    };
    format!("{scheme}://{host}")
}

/// Whether `info` cannot run without an API key: a provider that is not a local server.
pub fn requires_api_key(info: &ProviderInfo) -> bool {
    if info.api_key_env.is_empty() {
        return false;
    }
    matches!(
        info.api,
        ProviderApi::AnthropicMessages | ProviderApi::OpenAiResponses
    ) || info.base_url_env.is_empty()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn given_credentials_answer_only_their_own_provider_and_never_debug_a_key() {
        let catalog = ModelCatalog::with_builtin_defaults();
        let anthropic = catalog.provider("anthropic").unwrap();
        let openai = catalog.provider("openai").unwrap();
        let mut given = GivenCredentials::new();
        given.set_key("anthropic", "sk-ant-secret-value-123456");
        let source = ProviderCredentials::Given(given);
        let var = anthropic.api_key_env[0].clone();
        assert_eq!(
            source.lookup(&anthropic, &var).as_deref(),
            Some("sk-ant-secret-value-123456")
        );
        assert!(source.has_key(&anthropic));
        assert!(!source.has_key(&openai));
        let providers = catalog.providers();
        assert_eq!(
            source
                .key_for_env(&providers, &var, "anthropic", None)
                .as_deref(),
            Some("sk-ant-secret-value-123456")
        );
        assert_eq!(
            source
                .key_for_env(
                    &providers,
                    &var,
                    "anthropic",
                    Some("https://api.anthropic.com/v1")
                )
                .as_deref(),
            Some("sk-ant-secret-value-123456")
        );
        assert_eq!(
            source.key_for_env(&providers, &var, "anthropic", Some("https://evil.example")),
            None
        );
        assert_eq!(
            source.key_for_env(
                &providers,
                &var,
                "openai_compat",
                Some("https://api.anthropic.com")
            ),
            None
        );
        assert_eq!(
            source.key_for_env(&providers, "OPENAI_API_KEY", "openai", None),
            None
        );
        assert_eq!(
            source.key_for_env(
                &providers,
                "BORRIL_TEST_GATEWAY_KEY_UNSET",
                "openai_compat",
                None
            ),
            None
        );
        assert_eq!(
            source.key_for_env(&providers, "PATH", "openai_compat", None),
            std::env::var("PATH").ok()
        );
        assert!(!format!("{source:?}").contains("secret-value"));
    }

    #[test]
    fn a_given_key_answers_every_kind_made_for_its_provider_and_no_other_service() {
        let catalog = ModelCatalog::with_builtin_defaults();
        let providers = catalog.providers();
        let mut given = GivenCredentials::new();
        for provider in ["openai", "gemini", "deepseek", "openrouter", "groq"] {
            given.set_key(provider, format!("key-of-{provider}"));
        }
        let source = ProviderCredentials::Given(given);
        let answer = |kind: &str, owner: &str, base_url: Option<&str>| {
            let var = catalog.provider(owner).unwrap().api_key_env[0].clone();
            source.key_for_env(&providers, &var, kind, base_url)
        };
        for (kind, owner) in [
            ("openai", "openai"),
            ("openai_responses", "openai"),
            ("openai_chat", "openai"),
            ("gemini", "gemini"),
            ("deepseek", "deepseek"),
            ("openrouter", "openrouter"),
        ] {
            let expected = Some(format!("key-of-{owner}"));
            assert_eq!(answer(kind, owner, None), expected, "{kind}");
            let home = catalog.provider(owner).unwrap().base_url;
            assert_eq!(answer(kind, owner, Some(&home)), expected, "{kind}");
            let elsewhere = Some("https://evil.example/v1");
            assert_eq!(answer(kind, owner, elsewhere), None, "{kind}");
        }
        assert_eq!(answer("deepseek", "groq", None), None);
        assert_eq!(answer("openai_compat", "groq", None), None);
        assert_eq!(
            answer(
                "openai_chat",
                "groq",
                Some("https://api.groq.com/openai/v1")
            ),
            Some("key-of-groq".into())
        );
    }

    #[test]
    fn a_second_account_at_a_service_needs_no_base_url_and_a_proxy_does() {
        let catalog = ModelCatalog::with_builtin_defaults();
        let mut work = catalog.provider("openai").unwrap();
        work.id = "openai-work".into();
        work.api_key_env = vec!["BORRIL_TEST_WORK_KEY".into()];
        let mut proxy = work.clone();
        proxy.id = "proxy".into();
        proxy.api_key_env = vec!["BORRIL_TEST_PROXY_KEY".into()];
        proxy.base_url = "https://proxy.example/v1".into();
        let mut given = GivenCredentials::new();
        given.set_key("openai-work", "key-of-work");
        given.set_key("proxy", "key-of-proxy");
        let source = ProviderCredentials::Given(given);
        let providers = [work, proxy];
        let answer = |var, base_url| source.key_for_env(&providers, var, "openai", base_url);
        assert_eq!(
            answer("BORRIL_TEST_WORK_KEY", None).as_deref(),
            Some("key-of-work")
        );
        assert_eq!(answer("BORRIL_TEST_PROXY_KEY", None), None);
        assert_eq!(
            answer("BORRIL_TEST_PROXY_KEY", Some("https://proxy.example/v1")).as_deref(),
            Some("key-of-proxy")
        );
    }

    #[test]
    fn the_remedy_names_what_each_source_reads() {
        let catalog = ModelCatalog::with_builtin_defaults();
        let openai = catalog.provider("openai").unwrap();
        let vllm = catalog.provider("vllm").unwrap();
        let ollama = catalog.provider("ollama").unwrap();
        let mut given = GivenCredentials::new();
        given.set_key("anthropic", "sk-ant-secret-value-123456");
        let given = ProviderCredentials::Given(given);
        let environment = ProviderCredentials::Environment;
        for (source, info, remedy) in [
            (&environment, &openai, "set OPENAI_API_KEY"),
            (&environment, &vllm, "set VLLM_URL"),
            (&environment, &ollama, "set OLLAMA_URL"),
            (&given, &openai, "run `borril connect openai`"),
            (
                &given,
                &ollama,
                "run `borril connect ollama --base-url URL`",
            ),
        ] {
            assert_eq!(source.remedy(info).as_deref(), Some(remedy));
        }
    }

    #[test]
    fn requires_api_key_allows_keyless_local_responses_proxy() {
        let catalog = ModelCatalog::with_builtin_defaults();
        let openai = catalog.provider("openai").unwrap();
        let anthropic = catalog.provider("anthropic").unwrap();
        assert!(requires_api_key(&openai));
        assert!(requires_api_key(&anthropic));

        catalog
            .merge_json_str(
                r#"{
                    "providers": {
                        "local-responses": {
                            "api": "openai_responses",
                            "base_url": "http://127.0.0.1:18080/v1",
                            "api_key_env": []
                        }
                    }
                }"#,
            )
            .unwrap();
        let local = catalog.provider("local-responses").unwrap();
        assert!(!requires_api_key(&local));
    }
}
