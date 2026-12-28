//! Finding the key for a call.

use std::{collections::HashMap, fmt};

use async_trait::async_trait;
use kit_egress::Secret;
use kit_tenant::ScopeId;

use crate::core::ProviderId;

/// Finds the key of a provider for one call. The application implements it: a key from the environment, one of the
/// tenant from a vault, or first the one and then the other.
#[async_trait]
pub trait KeyResolver: Send + Sync {
    /// The key to use. It is asked before each request, so an answer from a database should be cached for a while.
    /// The time it takes counts towards the limit of the request.
    ///
    /// # Errors
    ///
    /// [`KeyError::Missing`] when there is none. The router then never takes the key of another provider.
    async fn resolve(&self, call: &KeyContext<'_>) -> Result<Secret, KeyError>;

    /// Whether any call can find a key. `false` turns the feature off for callers that ask first.
    fn is_configured(&self) -> bool {
        true
    }
}

/// What a key is needed for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct KeyContext<'a> {
    /// The tenant, or `None` for the application itself.
    pub scope: Option<ScopeId>,
    /// Whose key.
    pub provider: ProviderId,
    /// The kind of work, as the caller named it.
    pub task: &'a str,
}

impl<'a> KeyContext<'a> {
    /// All of it. For tests of a [`KeyResolver`].
    #[must_use]
    pub fn new(scope: Option<ScopeId>, provider: ProviderId, task: &'a str) -> Self {
        KeyContext {
            scope,
            provider,
            task,
        }
    }
}

/// Why there is no key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum KeyError {
    /// None is stored for this provider and tenant.
    Missing,
    /// It could not be read. Trying again may help.
    Unavailable,
}

impl fmt::Display for KeyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            KeyError::Missing => "no key",
            KeyError::Unavailable => "the key cannot be read",
        })
    }
}

impl std::error::Error for KeyError {}

/// One key for each provider, the same for every tenant.
#[derive(Default)]
pub struct StaticKeys(HashMap<ProviderId, Secret>);

impl StaticKeys {
    /// No keys yet.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds the key of a provider or replaces it.
    #[must_use]
    pub fn with(mut self, provider: ProviderId, key: Secret) -> Self {
        self.0.insert(provider, key);
        self
    }
}

/// The providers only.
impl fmt::Debug for StaticKeys {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_set().entries(self.0.keys()).finish()
    }
}

#[async_trait]
impl KeyResolver for StaticKeys {
    async fn resolve(&self, call: &KeyContext<'_>) -> Result<Secret, KeyError> {
        self.0.get(&call.provider).cloned().ok_or(KeyError::Missing)
    }

    fn is_configured(&self) -> bool {
        !self.0.is_empty()
    }
}
