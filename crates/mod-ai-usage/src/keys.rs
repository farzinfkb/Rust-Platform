//! Keys of a workspace at the providers.

use std::fmt;
use std::sync::Arc;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use kit_crypto::{Key, open, seal};
use kit_db::reseal::{Blob, ResealError, ResealReport, Table};
use kit_db::{Db, Redacted, Uuid, new_id};
use kit_egress::Secret;
use kit_llm::core::ProviderId;
use kit_llm::{KeyCheck, KeyContext, KeyError, KeyResolver, ListError, ListedModel, LlmRouter};
use kit_tenant::ScopeId;
use serde::Serialize;
use sqlx::PgPool;
use zeroize::Zeroizing;

use crate::UsageError;
use crate::core::KeySource;
use crate::ledger::signed;

/// Shortest and longest key that is taken, in characters.
const KEY_CHARS: std::ops::RangeInclusive<usize> = 16..=400;

/// Seals the keys of workspaces. A [`Key`] is one.
///
/// While that key changes, one that opens with either and seals with the new one keeps everything going, and
/// [`KeyVault::reseal`] seals the rest again.
pub trait SecretVault: Send + Sync {
    /// Seals a key so that it opens only for this workspace and provider. `None` when that fails.
    fn seal(&self, scope: ScopeId, provider: &str, secret: &str) -> Option<Vec<u8>>;

    /// Opens what [`seal`](Self::seal) made. `None` when it was sealed otherwise.
    fn open(&self, scope: ScopeId, provider: &str, sealed: &[u8]) -> Option<Zeroizing<String>>;
}

/// Give it a key of its own, by [`Key::derive`].
impl SecretVault for Key {
    fn seal(&self, scope: ScopeId, provider: &str, secret: &str) -> Option<Vec<u8>> {
        seal(self, &bound_to(scope, provider), secret.as_bytes()).ok()
    }

    fn open(&self, scope: ScopeId, provider: &str, sealed: &[u8]) -> Option<Zeroizing<String>> {
        let bytes = Zeroizing::new(open(self, &bound_to(scope, provider), sealed).ok()?);
        let text = std::str::from_utf8(&bytes).ok()?;
        Some(Zeroizing::new(text.to_owned()))
    }
}

fn bound_to(scope: ScopeId, provider: &str) -> Vec<u8> {
    format!("ai-provider-key:{scope}:{provider}").into_bytes()
}

/// Asks a provider about a key. [`LlmRouter`] does, with whatever keys it has of its own.
#[async_trait]
pub trait ProviderAdmin: Send + Sync {
    /// What the provider says of it.
    async fn check_key(&self, provider: ProviderId, key: &Secret) -> KeyCheck;

    /// The models that it can use.
    ///
    /// # Errors
    ///
    /// [`ListError`].
    async fn list_models(
        &self,
        provider: ProviderId,
        key: &Secret,
    ) -> Result<Vec<ListedModel>, ListError>;
}

#[async_trait]
impl ProviderAdmin for LlmRouter {
    async fn check_key(&self, provider: ProviderId, key: &Secret) -> KeyCheck {
        LlmRouter::check_key(self, provider, key).await
    }

    async fn list_models(
        &self,
        provider: ProviderId,
        key: &Secret,
    ) -> Result<Vec<ListedModel>, ListError> {
        LlmRouter::list_models(self, provider, key).await
    }
}

tokio::task_local! {
    /// Whose key the call at hand was checked and written down for.
    pub(crate) static PAYER: KeySource;
}

/// Knows whose key a call will be paid with, before it is made.
#[async_trait]
pub trait KeySources: Send + Sync {
    /// Those of `providers` for which the workspace has a key, and whose it is. One after the first is left out when that
    /// cannot be found out, for it may never be needed.
    ///
    /// # Errors
    ///
    /// [`KeyError::Unavailable`] when it cannot be found out for the first.
    async fn sources(
        &self,
        scope: ScopeId,
        providers: &[ProviderId],
        task: &str,
    ) -> Result<Vec<(ProviderId, KeySource)>, KeyError>;
}

/// What a provider last said of a key.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum KeyState {
    /// It works.
    Ok,
    /// The provider knows it but did not answer the question. Calls can work all the same.
    Limited,
    /// The provider does not know it, or it cannot be opened any more.
    Invalid,
    /// The provider did not answer.
    Unreachable,
}

impl KeyState {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Limited => "limited",
            Self::Invalid => "invalid",
            Self::Unreachable => "unreachable",
        }
    }

    fn parse(name: &str) -> Self {
        let all = [Self::Ok, Self::Limited, Self::Invalid];
        let found = all.into_iter().find(|state| state.as_str() == name);
        found.unwrap_or(Self::Unreachable)
    }
}

/// A provider, and the key that the workspace has there.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct KeyInfo {
    /// The stable name of the provider.
    pub provider: &'static str,
    /// Its key, if there is one.
    pub key: Option<StoredKey>,
}

/// A stored key, without the key.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct StoredKey {
    /// Its last four characters.
    pub last4: String,
    /// What the provider last said of it.
    pub state: KeyState,
    /// When it was last asked.
    pub checked_at: DateTime<Utc>,
    /// What it may spend at the provider, in millionths of a US dollar, where that says so.
    pub limit_micro_usd: Option<u64>,
    /// What it has spent there, also for others than this workspace.
    pub usage_micro_usd: Option<u64>,
    /// Who stored it. `None` once that account is gone.
    pub added_by: Option<Uuid>,
    /// When it was stored.
    pub added_at: DateTime<Utc>,
}

#[derive(sqlx::FromRow)]
struct Row {
    provider: String,
    last4: String,
    status: String,
    checked_at: DateTime<Utc>,
    limit_micro_usd: Option<i64>,
    usage_micro_usd: Option<i64>,
    added_by: Option<Uuid>,
    added_at: DateTime<Utc>,
}

impl From<Row> for StoredKey {
    fn from(row: Row) -> Self {
        Self {
            last4: row.last4,
            state: KeyState::parse(&row.status),
            checked_at: row.checked_at,
            limit_micro_usd: row.limit_micro_usd.map(i64::unsigned_abs),
            usage_micro_usd: row.usage_micro_usd.map(i64::unsigned_abs),
            added_by: row.added_by,
            added_at: row.added_at,
        }
    }
}

macro_rules! key_columns {
    ($before:literal) => {
        concat!(
            $before,
            " provider, last4, status, checked_at, limit_micro_usd, usage_micro_usd, added_by, added_at"
        )
    };
}

/// The keys of all workspaces. It gives a call the key of its workspace, and where that has none, a shared one.
///
/// A stored key that cannot be opened stops the call: it is never paid by somebody else instead. The same goes for a key
/// that was stored or deleted since the [`UsageGate`](crate::UsageGate) looked.
pub struct KeyVault {
    pool: PgPool,
    vault: Arc<dyn SecretVault>,
    shared: Arc<dyn KeyResolver>,
    admin: Arc<dyn ProviderAdmin>,
}

impl fmt::Debug for KeyVault {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("KeyVault").finish_non_exhaustive()
    }
}

impl KeyVault {
    /// With the keys of the application for workspaces without their own. It says for which providers there are any: a
    /// workspace then pays for calls to the others itself, or cannot make them.
    #[must_use]
    pub fn new(
        pool: PgPool,
        vault: Arc<dyn SecretVault>,
        shared: Arc<dyn KeyResolver>,
        admin: Arc<dyn ProviderAdmin>,
    ) -> Self {
        Self {
            pool,
            vault,
            shared,
            admin,
        }
    }

    /// Every provider, with a key or without.
    ///
    /// # Errors
    ///
    /// A database error.
    pub async fn list(&self, scope: ScopeId) -> Result<Vec<KeyInfo>, UsageError> {
        // One for each provider at most.
        let mut rows: Vec<Row> = sqlx::query_as(concat!(
            key_columns!("SELECT"),
            " FROM ai_usage.provider_keys WHERE scope_id = $1"
        ))
        .bind(scope.as_uuid())
        .fetch_all(&self.pool)
        .await?;
        let infos = ProviderId::ALL.iter().map(|provider| {
            let at = rows
                .iter()
                .position(|row| row.provider == provider.as_str());
            KeyInfo {
                provider: provider.as_str(),
                key: at.map(|at| rows.swap_remove(at).into()),
            }
        });
        Ok(infos.collect())
    }

    /// Stores a key in place of the one that was there, once the provider knows it.
    ///
    /// # Errors
    ///
    /// [`UsageError::KeyInvalid`] and [`UsageError::ProviderUnreachable`]: what was there stays. A failure of the vault
    /// or the database.
    pub async fn set(
        &self,
        scope: ScopeId,
        provider: ProviderId,
        key: &Secret,
        by: Option<Uuid>,
    ) -> Result<StoredKey, UsageError> {
        let text = key.expose();
        if !KEY_CHARS.contains(&text.len()) || !text.bytes().all(|b| b.is_ascii_graphic()) {
            return Err(UsageError::KeyInvalid);
        }
        let said = Said::from(self.admin.check_key(provider, key).await);
        match said.state {
            KeyState::Invalid => return Err(UsageError::KeyInvalid),
            KeyState::Unreachable => return Err(UsageError::ProviderUnreachable),
            KeyState::Ok | KeyState::Limited => {}
        }
        let sealed = self.vault.seal(scope, provider.as_str(), text);
        let row: Row = sqlx::query_as(concat!(
            "INSERT INTO ai_usage.provider_keys
                    (id, scope_id, provider, secret, last4, status, limit_micro_usd, usage_micro_usd, added_by)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)
             ON CONFLICT (scope_id, provider) DO UPDATE
                SET secret = EXCLUDED.secret, last4 = EXCLUDED.last4, status = EXCLUDED.status, checked_at = now(),
                    limit_micro_usd = EXCLUDED.limit_micro_usd, usage_micro_usd = EXCLUDED.usage_micro_usd,
                    added_by = EXCLUDED.added_by, added_at = now()",
            key_columns!(" RETURNING")
        ))
        .bind(new_id())
        .bind(scope.as_uuid())
        .bind(provider.as_str())
        .bind(sealed.ok_or(UsageError::Vault)?)
        .bind(&text[text.len() - 4..])
        .bind(said.state.as_str())
        .bind(said.limit)
        .bind(said.usage)
        .bind(by)
        .fetch_one(&self.pool)
        .await?;
        Ok(row.into())
    }

    /// Asks the provider again. The key stays, whatever it says.
    ///
    /// # Errors
    ///
    /// [`UsageError::KeyNotSet`], or a database error.
    pub async fn check(
        &self,
        scope: ScopeId,
        provider: ProviderId,
    ) -> Result<StoredKey, UsageError> {
        let sealed = self.sealed(scope, provider).await?;
        let sealed = sealed.ok_or(UsageError::KeyNotSet)?;
        let said = match self.opened(scope, provider, &sealed) {
            Some(key) => self.admin.check_key(provider, &key).await.into(),
            None => Said::of(KeyState::Invalid),
        };
        // It may have been replaced in the meantime. Then this says nothing about the new one.
        let row: Option<Row> = sqlx::query_as(concat!(
            "UPDATE ai_usage.provider_keys
                SET status = CASE WHEN secret = $3 THEN $4 ELSE status END,
                    checked_at = CASE WHEN secret = $3 THEN now() ELSE checked_at END,
                    limit_micro_usd = CASE WHEN secret = $3 AND $4 = 'ok' THEN $5 ELSE limit_micro_usd END,
                    usage_micro_usd = CASE WHEN secret = $3 AND $4 = 'ok' THEN $6 ELSE usage_micro_usd END
              WHERE scope_id = $1 AND provider = $2",
            key_columns!(" RETURNING")
        ))
        .bind(scope.as_uuid())
        .bind(provider.as_str())
        .bind(sealed)
        .bind(said.state.as_str())
        .bind(said.limit)
        .bind(said.usage)
        .fetch_optional(&self.pool)
        .await?;
        row.map(StoredKey::from).ok_or(UsageError::KeyNotSet)
    }

    /// Deletes a key. `false` when there was none.
    ///
    /// # Errors
    ///
    /// A database error.
    pub async fn remove(&self, scope: ScopeId, provider: ProviderId) -> Result<bool, UsageError> {
        let gone =
            sqlx::query("DELETE FROM ai_usage.provider_keys WHERE scope_id = $1 AND provider = $2")
                .bind(scope.as_uuid())
                .bind(provider.as_str())
                .execute(&self.pool)
                .await?;
        Ok(gone.rows_affected() > 0)
    }

    /// The models that the workspace can use with its own key.
    ///
    /// # Errors
    ///
    /// [`UsageError::KeyNotSet`], [`UsageError::KeyInvalid`], which is also remembered, [`UsageError::KeyLimited`],
    /// [`UsageError::ProviderUnreachable`], or a failure of the vault or the database.
    pub async fn models(
        &self,
        scope: ScopeId,
        provider: ProviderId,
    ) -> Result<Vec<ListedModel>, UsageError> {
        let sealed = self.sealed(scope, provider).await?;
        let sealed = sealed.ok_or(UsageError::KeyNotSet)?;
        let key = self.opened(scope, provider, &sealed);
        let key = key.ok_or(UsageError::Vault)?;
        let error = match self.admin.list_models(provider, &key).await {
            Ok(models) => return Ok(models),
            Err(ListError::InvalidKey) => UsageError::KeyInvalid,
            Err(ListError::NotPermitted) => return Err(UsageError::KeyLimited),
            Err(_) => return Err(UsageError::ProviderUnreachable),
        };
        sqlx::query(
            "UPDATE ai_usage.provider_keys SET status = 'invalid', checked_at = now()
              WHERE scope_id = $1 AND provider = $2 AND secret = $3",
        )
        .bind(scope.as_uuid())
        .bind(provider.as_str())
        .bind(sealed)
        .execute(&self.pool)
        .await?;
        Err(error)
    }

    /// Whether the workspace can call any model: with a shared key, or one of its own that is not known to be invalid.
    ///
    /// # Errors
    ///
    /// A database error.
    pub async fn is_usable(&self, scope: ScopeId) -> Result<bool, UsageError> {
        if self.shared.is_configured() {
            return Ok(true);
        }
        let own = sqlx::query_scalar(
            "SELECT EXISTS (SELECT FROM ai_usage.provider_keys WHERE scope_id = $1 AND status <> 'invalid')",
        );
        Ok(own.bind(scope.as_uuid()).fetch_one(&self.pool).await?)
    }

    /// Seals every key that only `old` opens again with `new`, which must open nothing that `old` sealed. See
    /// `kit_db::reseal` for when the old key may go.
    ///
    /// # Errors
    ///
    /// A database error.
    pub async fn reseal(
        db: &Db,
        old: &dyn SecretVault,
        new: &dyn SecretVault,
        batch: usize,
        dry_run: bool,
    ) -> Result<ResealReport, ResealError> {
        kit_db::reseal::run(db, &Rotation { old, new }, batch, dry_run).await
    }

    async fn sealed(
        &self,
        scope: ScopeId,
        provider: ProviderId,
    ) -> Result<Option<Vec<u8>>, sqlx::Error> {
        sqlx::query_scalar(
            "SELECT secret FROM ai_usage.provider_keys WHERE scope_id = $1 AND provider = $2",
        )
        .bind(scope.as_uuid())
        .bind(provider.as_str())
        .fetch_optional(&self.pool)
        .await
    }

    fn opened(&self, scope: ScopeId, provider: ProviderId, sealed: &[u8]) -> Option<Secret> {
        let key = self.vault.open(scope, provider.as_str(), sealed);
        if key.is_none() {
            tracing::error!(%scope, provider = provider.as_str(), "a stored key cannot be opened");
        }
        key.map(|key| Secret::new(&**key))
    }
}

#[async_trait]
impl KeyResolver for KeyVault {
    async fn resolve(&self, call: &KeyContext<'_>) -> Result<Secret, KeyError> {
        let Some(scope) = call.scope else {
            return self.shared.resolve(call).await;
        };
        let sealed = self.sealed(scope, call.provider).await;
        let sealed = sealed.map_err(unavailable)?;
        let found = sealed
            .as_ref()
            .map_or(KeySource::Shared, |_| KeySource::Own);
        if PAYER.try_with(|payer| *payer != found).unwrap_or(false) {
            tracing::info!(%scope, provider = call.provider.as_str(), "the key of a call changed before it was sent");
            return Err(KeyError::Unavailable);
        }
        match sealed {
            Some(sealed) => {
                let key = self.opened(scope, call.provider, &sealed);
                key.ok_or(KeyError::Unavailable)
            }
            None => self.shared.resolve(call).await,
        }
    }

    /// Always: only a workspace itself knows whether it has a key.
    fn is_configured(&self) -> bool {
        true
    }
}

#[async_trait]
impl KeySources for KeyVault {
    async fn sources(
        &self,
        scope: ScopeId,
        providers: &[ProviderId],
        task: &str,
    ) -> Result<Vec<(ProviderId, KeySource)>, KeyError> {
        let names: Vec<_> = providers.iter().map(|provider| provider.as_str()).collect();
        let own: Vec<String> = sqlx::query_scalar(
            "SELECT provider FROM ai_usage.provider_keys WHERE scope_id = $1 AND provider = ANY ($2)",
        )
        .bind(scope.as_uuid())
        .bind(names)
        .fetch_all(&self.pool)
        .await
        .map_err(unavailable)?;
        let mut found: Vec<(ProviderId, KeySource)> = Vec::with_capacity(providers.len());
        for &provider in providers {
            if found.iter().any(|(one, _)| *one == provider) {
                continue;
            }
            if own.iter().any(|name| name == provider.as_str()) {
                found.push((provider, KeySource::Own));
                continue;
            }
            let call = KeyContext::new(Some(scope), provider, task);
            match self.shared.resolve(&call).await {
                Ok(_) => found.push((provider, KeySource::Shared)),
                Err(KeyError::Missing) => {}
                Err(error) if providers.first() == Some(&provider) => return Err(error),
                Err(error) => {
                    tracing::warn!(%scope, provider = provider.as_str(), %error, "a provider that could step in is left out");
                }
            }
        }
        Ok(found)
    }
}

fn unavailable(error: sqlx::Error) -> KeyError {
    tracing::error!(error = %Redacted(&error), "the keys of a workspace cannot be read");
    KeyError::Unavailable
}

/// What a provider said, as it is stored.
struct Said {
    state: KeyState,
    limit: Option<i64>,
    usage: Option<i64>,
}

impl Said {
    fn of(state: KeyState) -> Self {
        Self {
            state,
            limit: None,
            usage: None,
        }
    }
}

impl From<KeyCheck> for Said {
    fn from(check: KeyCheck) -> Self {
        match check {
            KeyCheck::Ok {
                limit_micro_usd,
                usage_micro_usd,
            } => Self {
                state: KeyState::Ok,
                limit: limit_micro_usd.map(signed),
                usage: usage_micro_usd.map(signed),
            },
            KeyCheck::Invalid => Self::of(KeyState::Invalid),
            KeyCheck::NotPermitted => Self::of(KeyState::Limited),
            _ => Self::of(KeyState::Unreachable),
        }
    }
}

/// The keys for `kit_db::reseal`.
struct Rotation<'a> {
    old: &'a dyn SecretVault,
    new: &'a dyn SecretVault,
}

#[derive(sqlx::FromRow)]
struct Sealed {
    id: Uuid,
    scope_id: Uuid,
    provider: String,
    secret: Vec<u8>,
}

impl Table for Rotation<'_> {
    type Row = Sealed;

    fn select(&self) -> &'static str {
        "SELECT id, scope_id, provider, secret FROM ai_usage.provider_keys
          WHERE id > $1 ORDER BY id LIMIT $2 FOR UPDATE"
    }

    fn update(&self) -> &'static str {
        "UPDATE ai_usage.provider_keys SET secret = COALESCE($2, secret) WHERE id = $1"
    }

    fn id(row: &Sealed) -> Uuid {
        row.id
    }

    fn plan(&self, row: &Sealed) -> Vec<Blob> {
        let scope = ScopeId::from_uuid(row.scope_id);
        vec![Blob::decide(
            Some(row.secret.as_slice()),
            |sealed| self.new.open(scope, &row.provider, sealed).is_some(),
            |sealed| self.old.open(scope, &row.provider, sealed),
            |secret| self.new.seal(scope, &row.provider, &secret),
        )]
    }
}
