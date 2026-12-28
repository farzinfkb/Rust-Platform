//! Making, listing and ending keys, and finding the one of a token.

use std::collections::BTreeSet;
use std::sync::Arc;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use chrono::{DateTime, Utc};
use kit_db::sqlx::{self, AssertSqlSafe, FromRow, PgConnection, Row as _, postgres::PgRow};
use kit_db::{Uuid, new_id};
use ports::PortError;
use ports::tenancy::{Holder, ScopeId, WorkspaceAccessPort, WorkspaceStatus};
use zeroize::Zeroizing;

use crate::KeyError;
use crate::core::KeyFormat;

/// Days a key can work. None works for ever.
pub const LIFETIMES: &[u16] = &[30, 90, 180, 365];
/// The one of [`LIFETIMES`] to offer first.
pub const DEFAULT_LIFETIME: u16 = 90;
/// Most keys that [`AccessKeys::list`] returns at once.
pub const MAX_PAGE: i64 = 200;
const NAME_CHARS: usize = 60;
const COLUMNS: &str = "id, workspace_id, created_by, name, prefix, last4, permissions, surfaces, \
                       expires_at, revoked_at, last_used_at, last_used_ip, created_at";

/// Where a key works. The router says which one a route belongs to.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, serde::Serialize, serde::Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum Surface {
    /// The HTTP API.
    Api,
    /// The tools for language models.
    Mcp,
}

impl Surface {
    /// The stored name, `api` or `mcp`.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Api => "api",
            Self::Mcp => "mcp",
        }
    }

    pub(crate) fn parse(stored: &str) -> Result<Self, sqlx::Error> {
        [Self::Api, Self::Mcp]
            .into_iter()
            .find(|surface| surface.as_str() == stored)
            .ok_or_else(|| sqlx::Error::Decode("unknown surface of a key".into()))
    }
}

/// The rules of an application.
#[derive(Debug, Clone, Copy)]
pub struct KeyPolicy {
    /// How its tokens look.
    pub format: KeyFormat,
    /// Every permission a key can have, in the order in which lists show them. What is not here never works with a
    /// key, whoever made it.
    pub permissions: &'static [&'static str],
    /// The permission to manage keys. Who loses it, loses the use of the keys they made until they have it again.
    pub manage_keys: &'static str,
    /// Keys of one workspace that are neither revoked nor expired.
    pub max_active: u32,
}

/// A mistake in a [`KeyPolicy`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum PolicyError {
    /// No key could have a permission.
    #[error("keys can have no permission")]
    NoPermission,
    /// [`KeyPolicy::permissions`] has [`KeyPolicy::manage_keys`] in it. A key with it could make others that work after
    /// it was revoked.
    #[error("a key could manage keys")]
    ManagesKeys,
}

/// Keys of workspaces; cheap to clone.
#[derive(Clone)]
pub struct AccessKeys {
    pub(crate) policy: KeyPolicy,
    pub(crate) access: Arc<dyn WorkspaceAccessPort>,
}

impl std::fmt::Debug for AccessKeys {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AccessKeys")
            .field("policy", &self.policy)
            .finish_non_exhaustive()
    }
}

/// What a new key should be.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewKey {
    /// 1 to 60 characters, for people.
    pub name: String,
    /// What it may do. An application with presets passes the list behind one: a preset that changes later does not
    /// change the keys made from it.
    pub permissions: Vec<String>,
    /// Where it works.
    pub surfaces: Vec<Surface>,
    /// One of [`LIFETIMES`].
    pub days: u16,
}

/// The secret of a new key. Nobody can read it again.
#[derive(Clone)]
pub struct KeyToken(Zeroizing<String>);

impl KeyToken {
    fn new(format: KeyFormat) -> Result<Self, KeyError> {
        let no_random = |error| PortError(format!("no random bytes: {error}"));
        let mut id = [0u8; 4];
        getrandom::fill(&mut id).map_err(no_random)?;
        let mut secret = Zeroizing::new([0u8; 32]);
        getrandom::fill(secret.as_mut_slice()).map_err(no_random)?;
        let secret = Zeroizing::new(URL_SAFE_NO_PAD.encode(secret.as_slice()));
        let id = format!("{:08x}", u32::from_be_bytes(id));
        Ok(Self(Zeroizing::new(format.join(&id, &secret))))
    }

    /// The text to show once.
    #[must_use]
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Debug for KeyToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("KeyToken(..)")
    }
}

/// A key and its token, which is shown this once.
#[derive(Debug, Clone)]
pub struct CreatedKey {
    /// The key.
    pub key: Key,
    /// Its secret.
    pub token: KeyToken,
}

/// Whether a key works.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum KeyStatus {
    /// It works, unless the workspace is suspended.
    Active,
    /// Its time is over.
    Expired,
    /// Somebody ended it, or its creator left.
    Revoked,
    /// Its creator may not manage keys at present, or their account is not active. It works again when that changes.
    Orphaned,
}

/// A key as lists show it.
#[derive(Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Key {
    /// Its id. A later key has a greater one.
    pub id: Uuid,
    /// Where it works.
    pub workspace: ScopeId,
    /// Who made it.
    pub created_by: Uuid,
    /// The name people gave it.
    pub name: String,
    /// The eight digits after the application's prefix.
    pub prefix: String,
    /// The end of the token.
    pub last4: String,
    /// What it was made for. It may do less: only what its creator still may.
    pub permissions: Vec<String>,
    /// Where it can be used.
    pub surfaces: Vec<Surface>,
    /// When it stops.
    pub expires_at: DateTime<Utc>,
    /// When it was ended.
    pub revoked_at: Option<DateTime<Utc>>,
    /// The last use, to the minute.
    pub last_used_at: Option<DateTime<Utc>>,
    /// The address of that use.
    pub last_used_ip: Option<String>,
    /// When it was made.
    pub created_at: DateTime<Utc>,
}

/// Without the address of the last use.
impl std::fmt::Debug for Key {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Key")
            .field("id", &self.id)
            .field("workspace", &self.workspace)
            .finish_non_exhaustive()
    }
}

impl FromRow<'_, PgRow> for Key {
    fn from_row(row: &PgRow) -> Result<Self, sqlx::Error> {
        let surfaces: Vec<String> = row.try_get("surfaces")?;
        Ok(Self {
            id: row.try_get("id")?,
            workspace: ScopeId::from_uuid(row.try_get("workspace_id")?),
            created_by: row.try_get("created_by")?,
            name: row.try_get("name")?,
            prefix: row.try_get("prefix")?,
            last4: row.try_get("last4")?,
            permissions: row.try_get("permissions")?,
            surfaces: surfaces
                .iter()
                .map(|stored| Surface::parse(stored))
                .collect::<Result<_, _>>()?,
            expires_at: row.try_get("expires_at")?,
            revoked_at: row.try_get("revoked_at")?,
            last_used_at: row.try_get("last_used_at")?,
            last_used_ip: row.try_get("last_used_ip")?,
            created_at: row.try_get("created_at")?,
        })
    }
}

impl AccessKeys {
    /// The service. `access` says what the creator of a key may do, each time the key is used.
    ///
    /// # Errors
    ///
    /// The policy has a mistake.
    pub fn new(
        policy: KeyPolicy,
        access: Arc<dyn WorkspaceAccessPort>,
    ) -> Result<Self, PolicyError> {
        if policy.permissions.is_empty() {
            return Err(PolicyError::NoPermission);
        }
        if policy.permissions.contains(&policy.manage_keys) {
            return Err(PolicyError::ManagesKeys);
        }
        Ok(Self { policy, access })
    }

    /// The rules this was made with.
    #[must_use]
    pub const fn policy(&self) -> &KeyPolicy {
        &self.policy
    }

    /// Makes a key in the name of `actor`, who must be allowed to manage keys and hold every permission it gets. It
    /// locks their account and the workspace, so it comes before other locks of the transaction.
    ///
    /// # Errors
    ///
    /// Any [`KeyError`] but [`KeyError::KeyNotFound`].
    pub async fn create(
        &self,
        conn: &mut PgConnection,
        workspace: ScopeId,
        actor: Uuid,
        new: NewKey,
    ) -> Result<CreatedKey, KeyError> {
        let name = key_name(&new.name).ok_or(KeyError::InvalidName)?;
        if !LIFETIMES.contains(&new.days) {
            return Err(KeyError::InvalidLifetime);
        }
        if new.permissions.is_empty() {
            return Err(KeyError::NoPermission);
        }
        let surfaces: BTreeSet<Surface> = new.surfaces.into_iter().collect();
        if surfaces.is_empty() {
            return Err(KeyError::NoSurface);
        }
        let holder = self
            .access
            .lock_holder(conn, workspace, actor)
            .await?
            .filter(|holder| self.manages(holder))
            .ok_or(KeyError::Forbidden)?;
        if holder.status == WorkspaceStatus::Suspended {
            return Err(KeyError::WorkspaceSuspended);
        }
        let can_have = |wanted: &String| {
            self.policy.permissions.contains(&wanted.as_str())
                && holder.permissions.contains(wanted)
        };
        if !new.permissions.iter().all(can_have) {
            return Err(KeyError::CannotGrant);
        }
        // Under the lock of the workspace: nobody else adds one meanwhile.
        let active: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM access_keys.keys
              WHERE workspace_id = $1 AND revoked_at IS NULL AND expires_at > now()",
        )
        .bind(workspace.as_uuid())
        .fetch_one(&mut *conn)
        .await?;
        if active >= i64::from(self.policy.max_active) {
            return Err(KeyError::KeyLimit);
        }
        self.insert(
            conn,
            workspace,
            actor,
            name,
            &new.permissions,
            &surfaces,
            new.days,
        )
        .await
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "the columns of one row, already checked"
    )]
    async fn insert(
        &self,
        conn: &mut PgConnection,
        workspace: ScopeId,
        actor: Uuid,
        name: &str,
        wanted: &[String],
        surfaces: &BTreeSet<Surface>,
        days: u16,
    ) -> Result<CreatedKey, KeyError> {
        let token = KeyToken::new(self.policy.format)?;
        let text = token.expose();
        let hash = self.policy.format.hash(text);
        let id_at = self.policy.format.prefix().len() + 1;
        let permissions: Vec<&str> = self
            .policy
            .permissions
            .iter()
            .copied()
            .filter(|key| wanted.iter().any(|wanted| wanted == key))
            .collect();
        let surfaces: Vec<&str> = surfaces.iter().map(|surface| surface.as_str()).collect();
        let key = sqlx::query_as(AssertSqlSafe(format!(
            "INSERT INTO access_keys.keys
                    (id, workspace_id, created_by, name, prefix, last4, token_hash, permissions, surfaces, expires_at)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, now() + make_interval(days => $10))
             RETURNING {COLUMNS}"
        )))
        .bind(new_id())
        .bind(workspace.as_uuid())
        .bind(actor)
        .bind(name)
        .bind(&text[id_at..id_at + 8])
        .bind(&text[text.len() - 4..])
        .bind(hash.as_ref().map(<[u8; 32]>::as_slice))
        .bind(permissions)
        .bind(surfaces)
        .bind(i32::from(days))
        .fetch_one(conn)
        .await?;
        Ok(CreatedKey { key, token })
    }

    /// The keys of a workspace with their state, the newest first, at most [`MAX_PAGE`]. `before` is the id of the last
    /// one of the page before. The caller has checked that the reader may see them.
    ///
    /// # Errors
    ///
    /// The database, or the module of the workspaces, failed.
    pub async fn list(
        &self,
        conn: &mut PgConnection,
        workspace: ScopeId,
        before: Option<Uuid>,
        limit: i64,
    ) -> Result<Vec<(Key, KeyStatus)>, KeyError> {
        let keys: Vec<Key> = sqlx::query_as(AssertSqlSafe(format!(
            "SELECT {COLUMNS} FROM access_keys.keys
              WHERE workspace_id = $1 AND ($2::uuid IS NULL OR id < $2)
              ORDER BY id DESC LIMIT $3"
        )))
        .bind(workspace.as_uuid())
        .bind(before)
        .bind(limit.clamp(1, MAX_PAGE))
        .fetch_all(&mut *conn)
        .await?;
        let creators: BTreeSet<Uuid> = keys.iter().map(|key| key.created_by).collect();
        let creators: Vec<Uuid> = creators.into_iter().collect();
        let holders = self.access.holders(conn, workspace, &creators).await?;
        let now = Utc::now();
        Ok(keys
            .into_iter()
            .map(|key| {
                let status = self.status(&key, holders.get(&key.created_by), now);
                (key, status)
            })
            .collect())
    }

    /// Gives a key another name. The caller has checked that the one who asks may manage keys.
    ///
    /// # Errors
    ///
    /// [`KeyError::InvalidName`], [`KeyError::KeyNotFound`], or a failure.
    pub async fn rename(
        &self,
        conn: &mut PgConnection,
        workspace: ScopeId,
        key: Uuid,
        name: &str,
    ) -> Result<Key, KeyError> {
        let name = key_name(name).ok_or(KeyError::InvalidName)?;
        sqlx::query_as(AssertSqlSafe(format!(
            "UPDATE access_keys.keys SET name = $3 WHERE workspace_id = $1 AND id = $2
             RETURNING {COLUMNS}"
        )))
        .bind(workspace.as_uuid())
        .bind(key)
        .bind(name)
        .fetch_optional(conn)
        .await?
        .ok_or(KeyError::KeyNotFound)
    }

    /// Ends a key for good, from the next call on. `false`: it was ended before. The caller has checked that `actor`
    /// may manage keys.
    ///
    /// # Errors
    ///
    /// [`KeyError::KeyNotFound`], or a failure.
    pub async fn revoke(
        &self,
        conn: &mut PgConnection,
        workspace: ScopeId,
        key: Uuid,
        actor: Uuid,
    ) -> Result<bool, KeyError> {
        let done = sqlx::query(
            "UPDATE access_keys.keys SET revoked_at = now(), revoked_by = $3
              WHERE workspace_id = $1 AND id = $2 AND revoked_at IS NULL",
        )
        .bind(workspace.as_uuid())
        .bind(key)
        .bind(actor)
        .execute(&mut *conn)
        .await?;
        if done.rows_affected() == 1 {
            return Ok(true);
        }
        let known: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM access_keys.keys WHERE workspace_id = $1 AND id = $2)",
        )
        .bind(workspace.as_uuid())
        .bind(key)
        .fetch_one(conn)
        .await?;
        if known {
            Ok(false)
        } else {
            Err(KeyError::KeyNotFound)
        }
    }

    /// Ends the keys that somebody made in workspaces they leave. The application calls it in
    /// `MembershipHooks::on_member_leaving`: the keys of a person who comes back stay ended.
    ///
    /// # Errors
    ///
    /// The database failed.
    pub async fn revoke_of(
        &self,
        conn: &mut PgConnection,
        creator: Uuid,
        workspaces: &[ScopeId],
    ) -> Result<u64, PortError> {
        let ids: Vec<Uuid> = workspaces.iter().map(ScopeId::as_uuid).collect();
        let done = sqlx::query(
            "UPDATE access_keys.keys SET revoked_at = now()
              WHERE created_by = $1 AND workspace_id = ANY($2) AND revoked_at IS NULL",
        )
        .bind(creator)
        .bind(ids)
        .execute(conn)
        .await?;
        Ok(done.rows_affected())
    }

    /// Deletes the keys of a workspace and everything they did, with the workspace. It comes after the deletion in
    /// `mod-tenancy`, in the same transaction: a key that is being made waits for that and is then refused.
    ///
    /// # Errors
    ///
    /// The database failed.
    pub async fn delete_workspace(
        &self,
        conn: &mut PgConnection,
        workspace: ScopeId,
    ) -> Result<(), PortError> {
        // First, and by itself: a call that is under way cannot add a line to a locked key.
        sqlx::query(
            "SELECT 1 FROM access_keys.keys WHERE workspace_id = $1 ORDER BY id FOR UPDATE",
        )
        .bind(workspace.as_uuid())
        .execute(&mut *conn)
        .await?;
        sqlx::query(
            "DELETE FROM access_keys.calls WHERE key_id IN
                    (SELECT id FROM access_keys.keys WHERE workspace_id = $1)",
        )
        .bind(workspace.as_uuid())
        .execute(&mut *conn)
        .await?;
        sqlx::query("DELETE FROM access_keys.keys WHERE workspace_id = $1")
            .bind(workspace.as_uuid())
            .execute(conn)
            .await?;
        Ok(())
    }

    pub(crate) async fn find(
        &self,
        conn: &mut PgConnection,
        hash: &[u8; 32],
    ) -> Result<Option<Key>, sqlx::Error> {
        sqlx::query_as(AssertSqlSafe(format!(
            "SELECT {COLUMNS} FROM access_keys.keys WHERE token_hash = $1"
        )))
        .bind(hash.as_slice())
        .fetch_optional(conn)
        .await
    }

    pub(crate) fn status(
        &self,
        key: &Key,
        creator: Option<&Holder>,
        now: DateTime<Utc>,
    ) -> KeyStatus {
        if key.revoked_at.is_some() {
            KeyStatus::Revoked
        } else if key.expires_at <= now {
            KeyStatus::Expired
        } else if creator.is_some_and(|holder| self.manages(holder)) {
            KeyStatus::Active
        } else {
            KeyStatus::Orphaned
        }
    }

    /// What a key may do now: what it was made for, as far as its creator and the rules still allow it.
    pub(crate) fn effective(&self, key: &Key, creator: &Holder) -> BTreeSet<String> {
        key.permissions
            .iter()
            .filter(|key| self.policy.permissions.contains(&key.as_str()))
            .filter(|key| creator.permissions.contains(*key))
            .cloned()
            .collect()
    }

    pub(crate) fn manages(&self, holder: &Holder) -> bool {
        holder.permissions.contains(self.policy.manage_keys)
    }
}

/// A name without surrounding space, if it fits.
fn key_name(name: &str) -> Option<&str> {
    let name = name.trim();
    let fits =
        (1..=NAME_CHARS).contains(&name.chars().count()) && !name.chars().any(char::is_control);
    fits.then_some(name)
}
