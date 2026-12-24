//! Tokens that let the client of one end user reach one session, and nothing else.

use crate::runtime::{BorrilRuntime, RuntimeError};
use crate::time::now_epoch_ms;
use borril_kernel::InstanceId;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::fmt;
use std::time::Duration;
use uuid::Uuid;

/// What every client token starts with.
pub const CLIENT_TOKEN_PREFIX: &str = "bct1_";
/// How long a client token lives when its issuer doesn't say.
pub const DEFAULT_CLIENT_TOKEN_TTL: Duration = Duration::from_secs(15 * 60);
/// Shortest life a client token may have.
pub const MIN_CLIENT_TOKEN_TTL: Duration = Duration::from_secs(60);
/// Longest life a client token may have.
pub const MAX_CLIENT_TOKEN_TTL: Duration = Duration::from_secs(24 * 60 * 60);
/// Most bytes of JSON a client token's `host_truth` may take.
pub const MAX_CLIENT_HOST_TRUTH_BYTES: usize = 16 * 1024;

const MAX_PRINCIPAL_CHARS: usize = 256;
const ID_HEX_CHARS: usize = 32;
const SECRET_HEX_CHARS: usize = 64;

/// What the holder of a client token may do in its session.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClientPermission {
    /// Read the conversation.
    Read,
    /// Send messages, and answer questions the agent asks.
    Send,
    /// Approve or reject the tool calls that wait for an approval.
    Approve,
}

/// Detail of a turn the holder of a client token may see besides the conversation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClientDetail {
    /// The names of the tools that run.
    Tools,
    /// The model's reasoning.
    Reasoning,
}

/// What a client token grants, as the store holds it. It never holds the token's secret.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ClientGrant {
    /// Names the token in lists and logs. It opens nothing by itself.
    pub token_id: String,
    /// The only session the token reaches.
    pub instance_id: InstanceId,
    /// Who the messages and answers sent with the token come from.
    pub principal: String,
    pub allow: BTreeSet<ClientPermission>,
    pub show: BTreeSet<ClientDetail>,
    /// Facts from the host that go with every message sent with the token.
    pub host_truth: Option<Value>,
    pub created_at_ms: u64,
    pub expires_at_ms: u64,
}

/// A client token as it was issued. This is the only time its secret is known.
#[derive(Clone)]
pub struct ClientToken {
    /// The secret to hand to the client.
    pub token: String,
    /// What it grants.
    pub grant: ClientGrant,
}

impl fmt::Debug for ClientToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ClientToken")
            .field("token", &borril_kernel::MASK)
            .field("grant", &self.grant)
            .finish()
    }
}

/// A grant with the SHA-256 digest of its token's secret, as a store keeps it.
#[derive(Clone, PartialEq)]
pub struct StoredClientToken {
    pub grant: ClientGrant,
    /// The digest in lowercase hexadecimal.
    pub secret_sha256: String,
}

impl fmt::Debug for StoredClientToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StoredClientToken")
            .field("grant", &self.grant)
            .finish_non_exhaustive()
    }
}

/// What a new client token grants, for [`BorrilRuntime::issue_client_token`].
#[derive(Clone, Debug, PartialEq)]
pub struct ClientTokenOptions {
    /// Reading and sending unless set. Approving is left out, because a user who may approve
    /// tool calls can approve what they asked for themselves.
    pub allow: BTreeSet<ClientPermission>,
    /// Nothing unless set.
    pub show: BTreeSet<ClientDetail>,
    /// [`DEFAULT_CLIENT_TOKEN_TTL`] unless set.
    pub ttl: Duration,
    /// Who the user is, or `None` for the session's key.
    pub principal: Option<String>,
    /// Facts for the agent that go with every message sent with the token.
    pub host_truth: Option<Value>,
}

impl Default for ClientTokenOptions {
    fn default() -> Self {
        Self {
            allow: BTreeSet::from([ClientPermission::Read, ClientPermission::Send]),
            show: BTreeSet::new(),
            ttl: DEFAULT_CLIENT_TOKEN_TTL,
            principal: None,
            host_truth: None,
        }
    }
}

impl ClientTokenOptions {
    fn check(&self) -> Result<(), String> {
        if self.allow.is_empty() {
            return Err("a client token must allow at least one of read, send and approve".into());
        }
        if self.ttl < MIN_CLIENT_TOKEN_TTL || self.ttl > MAX_CLIENT_TOKEN_TTL {
            return Err(format!(
                "a client token must live between {} and {} ms",
                MIN_CLIENT_TOKEN_TTL.as_millis(),
                MAX_CLIENT_TOKEN_TTL.as_millis()
            ));
        }
        if let Some(principal) = &self.principal
            && (principal.is_empty()
                || principal.chars().count() > MAX_PRINCIPAL_CHARS
                || principal.chars().any(char::is_control))
        {
            return Err(format!(
                "a client token's principal must be a non-empty string of at most {MAX_PRINCIPAL_CHARS} characters with no control characters"
            ));
        }
        if let Some(host_truth) = &self.host_truth
            && host_truth.to_string().len() > MAX_CLIENT_HOST_TRUTH_BYTES
        {
            return Err(format!(
                "a client token's host_truth must take at most {MAX_CLIENT_HOST_TRUTH_BYTES} bytes of JSON"
            ));
        }
        Ok(())
    }
}

/// Compares two digests in a time that doesn't depend on where they differ.
#[doc(hidden)]
pub fn same_digest(a: &[u8], b: &[u8]) -> bool {
    let diff = a
        .iter()
        .zip(b.iter())
        .fold(0u8, |acc, (a, b)| acc | (a ^ b));
    a.len() == b.len() && std::hint::black_box(diff) == 0
}

fn digest_of(secret: &str) -> String {
    format!("{:x}", Sha256::digest(secret.as_bytes()))
}

fn parts(token: &str) -> Option<(&str, &str)> {
    let is_hex = |text: &str, chars: usize| {
        text.len() == chars && text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    };
    token
        .strip_prefix(CLIENT_TOKEN_PREFIX)?
        .split_once('_')
        .filter(|(id, secret)| is_hex(id, ID_HEX_CHARS) && is_hex(secret, SECRET_HEX_CHARS))
}

/// The ID in a well-formed client token, which may be logged, or `None`.
#[doc(hidden)]
pub fn client_token_id(token: &str) -> Option<&str> {
    parts(token).map(|(id, _)| id)
}

impl BorrilRuntime {
    /// Issues a token that lets one user's client reach one session until it expires.
    ///
    /// Only a digest of the token is stored, so it can't be shown again. Issuing one doesn't
    /// create the session, and the caller decides which session belongs to which user.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError::UnknownTemplate`] when the agent is not registered,
    /// [`RuntimeError::Validation`] when an option is out of range or the session is a
    /// subagent's, [`RuntimeError::Deleting`] while the session is being deleted, and
    /// [`RuntimeError::Store`] when the store cannot be written.
    ///
    /// # Examples
    ///
    /// ```
    /// use borril_runtime::prelude::*;
    /// use borril_runtime::ClientTokenOptions;
    /// # use borril_providers::ScriptedProvider;
    ///
    /// # #[tokio::main]
    /// # async fn main() -> Result<(), Box<dyn std::error::Error>> {
    /// # let provider = std::sync::Arc::new(ScriptedProvider::new("mock", vec![]));
    /// let rt = BorrilRuntime::builder()
    /// #   .provider(provider)
    ///     .agent(AgentDef::new("assistant").model("mock/demo-1"))
    ///     .build()
    ///     .await?;
    /// let ada = InstanceId::new("assistant", "ada");
    /// let issued = rt.issue_client_token(&ada, ClientTokenOptions::default()).await?;
    ///
    /// let grant = rt.client_grant(&issued.token).await?.expect("the token is valid");
    /// assert_eq!(grant.instance_id, ada);
    ///
    /// rt.revoke_client_tokens(&ada, None).await?;
    /// assert!(rt.client_grant(&issued.token).await?.is_none());
    /// # Ok(())
    /// # }
    /// ```
    pub async fn issue_client_token(
        &self,
        instance_id: &InstanceId,
        options: ClientTokenOptions,
    ) -> Result<ClientToken, RuntimeError> {
        instance_id.validate().map_err(RuntimeError::Validation)?;
        options.check().map_err(RuntimeError::Validation)?;
        if !self
            .inner()
            .templates
            .read()
            .await
            .contains_key(&instance_id.template_id)
        {
            return Err(RuntimeError::UnknownTemplate(
                instance_id.template_id.clone(),
            ));
        }
        if self.session_key(instance_id).await? != instance_id.key {
            return Err(RuntimeError::Validation(
                "a client token can't reach a subagent; issue one for the session that runs it"
                    .into(),
            ));
        }
        let secret = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
        let now_ms = now_epoch_ms();
        let grant = ClientGrant {
            token_id: Uuid::new_v4().simple().to_string(),
            instance_id: instance_id.clone(),
            principal: options.principal.unwrap_or_else(|| instance_id.key.clone()),
            allow: options.allow,
            show: options.show,
            host_truth: options.host_truth.filter(|facts| !facts.is_null()),
            created_at_ms: now_ms,
            expires_at_ms: now_ms.saturating_add(options.ttl.as_millis() as u64),
        };
        let stored = StoredClientToken {
            secret_sha256: digest_of(&secret),
            grant: grant.clone(),
        };
        self.inner()
            .admitted(instance_id, || async {
                if self.store().insert_client_token(&stored).await? {
                    Ok(())
                } else {
                    Err(RuntimeError::Deleting(instance_id.canonical()))
                }
            })
            .await?;
        Ok(ClientToken {
            token: format!("{CLIENT_TOKEN_PREFIX}{}_{secret}", grant.token_id),
            grant,
        })
    }

    /// Returns what a client token grants now, or `None` when it is unknown, expired or
    /// revoked, which look the same from outside.
    ///
    /// Reads the store each time, so an answer is never older than the call. Check the token
    /// again for every request, and don't keep the grant.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError::Store`] when the store cannot be read. Refuse the request then.
    pub async fn client_grant(&self, token: &str) -> Result<Option<ClientGrant>, RuntimeError> {
        self.client_grant_at(token, now_epoch_ms()).await
    }

    #[doc(hidden)]
    pub async fn client_grant_at(
        &self,
        token: &str,
        now_ms: u64,
    ) -> Result<Option<ClientGrant>, RuntimeError> {
        let Some((id, secret)) = parts(token) else {
            return Ok(None);
        };
        let Some(stored) = self.store().client_token(id).await? else {
            return Ok(None);
        };
        let genuine = same_digest(
            stored.secret_sha256.as_bytes(),
            digest_of(secret).as_bytes(),
        );
        Ok((genuine && stored.grant.expires_at_ms > now_ms).then_some(stored.grant))
    }

    /// Lists the session's client tokens that still work, oldest first, without their secrets.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError::Store`] when the store cannot be read.
    pub async fn client_tokens(
        &self,
        instance_id: &InstanceId,
    ) -> Result<Vec<ClientGrant>, RuntimeError> {
        Ok(self
            .store()
            .list_client_tokens(instance_id, now_epoch_ms())
            .await?)
    }

    /// Revokes one client token of the session, or with `None` all of them, and returns how
    /// many it revoked.
    ///
    /// A revoked token fails from its next use on, in every process that shares the store. A
    /// turn it started goes on.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError::Store`] when the store cannot be written.
    pub async fn revoke_client_tokens(
        &self,
        instance_id: &InstanceId,
        token_id: Option<&str>,
    ) -> Result<u64, RuntimeError> {
        let revoked = self
            .store()
            .revoke_client_tokens(instance_id, token_id, now_epoch_ms())
            .await?;
        self.inner().client_tokens_revoked.send_replace(());
        Ok(revoked)
    }

    /// Returns those of `token_ids` that still work, for whoever keeps a connection open for
    /// one and has to close it when the token stops working.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError::Store`] when the store cannot be read. Close them all then.
    pub async fn live_client_tokens(
        &self,
        token_ids: &[String],
    ) -> Result<Vec<String>, RuntimeError> {
        Ok(self
            .store()
            .live_client_tokens(token_ids, now_epoch_ms())
            .await?)
    }

    /// Returns a receiver that changes when this runtime revokes client tokens or starts to
    /// delete a session. What another process does to the store doesn't change it, so check
    /// [`live_client_tokens`](Self::live_client_tokens) from time to time as well.
    pub fn client_token_revocations(&self) -> tokio::sync::watch::Receiver<()> {
        self.inner().client_tokens_revoked.subscribe()
    }
}

#[cfg(test)]
mod tests {
    use super::{digest_of, parts, same_digest};

    #[test]
    fn only_a_token_of_the_exact_shape_is_looked_up() {
        let id = "0123456789abcdef0123456789abcdef";
        let secret = "0123456789abcdef".repeat(4);
        assert_eq!(
            parts(&format!("bct1_{id}_{secret}")),
            Some((id, secret.as_str()))
        );
        for token in [
            String::new(),
            "bct1_".into(),
            id.into(),
            format!("bct1_{id}"),
            format!("bct1_{id}_"),
            format!("bct2_{id}_{secret}"),
            format!("bct1_{id}_{secret}0"),
            format!("bct1_{id}_{secret} "),
            format!("bct1_{id}_{}", secret.to_uppercase()),
            format!("bct1_%_{secret}"),
            format!("bct1_{}_{secret}", "é".repeat(16)),
        ] {
            assert_eq!(parts(&token), None, "{token}");
        }
    }

    #[test]
    fn digests_are_the_same_only_when_every_byte_is() {
        let digest = digest_of("secret");
        assert!(same_digest(digest.as_bytes(), digest.as_bytes()));
        assert!(!same_digest(
            digest.as_bytes(),
            digest_of("other").as_bytes()
        ));
        assert!(!same_digest(digest.as_bytes(), &digest.as_bytes()[..63]));
        assert!(!same_digest(digest.as_bytes(), b""));
    }
}
