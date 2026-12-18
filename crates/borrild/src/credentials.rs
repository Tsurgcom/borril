use borril_providers::{ProviderApi, ProviderInfo};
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

    /// Returns the key of the provider whose `api_key_env` lists `var`, for a host that
    /// registers a provider by naming the variable.
    pub fn key_for_env(&self, providers: &[ProviderInfo], var: &str) -> Option<String> {
        match self {
            Self::Environment => std::env::var(var).ok(),
            Self::Given(given) => providers
                .iter()
                .find(|info| info.api_key_env.iter().any(|v| v == var))
                .and_then(|info| given.key(&info.id))
                .map(str::to_string),
        }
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

    /// Whether this source has a base URL for `info`.
    pub fn has_base_url(&self, info: &ProviderInfo) -> bool {
        self.present(info, &info.base_url_env)
            || matches!(self, Self::Given(given) if given.base_url(&info.id).is_some())
    }
}

/// Whether `info` cannot run without an API key: a provider that is not a local server.
pub fn requires_api_key(info: &ProviderInfo) -> bool {
    matches!(
        info.api,
        ProviderApi::AnthropicMessages | ProviderApi::OpenAiResponses
    ) || (!info.api_key_env.is_empty() && info.base_url_env.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;
    use borril_providers::ModelCatalog;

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
        assert_eq!(
            source.key_for_env(&catalog.providers(), &var).as_deref(),
            Some("sk-ant-secret-value-123456")
        );
        assert!(!format!("{source:?}").contains("secret-value"));
    }
}
