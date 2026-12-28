use std::fmt;

use kit_db::{Batches, Uuid, is_unique_violation, new_id};
use kit_tenant::ScopeId;
use sqlx::{PgConnection, PgPool};

use crate::core::{AccountStatus, address, name};
use crate::{ConversationError, Conversations};

/// Most accounts that a list has.
const MAX_ACCOUNTS: i64 = 500;
/// Most characters of the name of a channel or a provider.
pub(crate) const MAX_PROVIDER: usize = 40;

/// An account of a channel to connect.
#[derive(Clone)]
#[non_exhaustive]
pub struct NewAccount {
    /// What it is for people, such as the name of the app they write in.
    pub channel: String,
    /// Who delivers for it.
    pub provider: String,
    /// Its id there.
    pub external_id: String,
    /// The name it shows.
    pub display_name: Option<String>,
    /// Its user name.
    pub username: Option<String>,
    /// Its picture.
    pub avatar_url: Option<String>,
}

impl NewAccount {
    /// One of which no name is known yet.
    #[must_use]
    pub fn new(
        channel: impl Into<String>,
        provider: impl Into<String>,
        external_id: impl Into<String>,
    ) -> Self {
        Self {
            channel: channel.into(),
            provider: provider.into(),
            external_id: external_id.into(),
            display_name: None,
            username: None,
            avatar_url: None,
        }
    }
}

/// An account of a workspace.
#[derive(Clone, sqlx::FromRow)]
#[non_exhaustive]
pub struct Account {
    /// Its id.
    pub id: Uuid,
    /// What it is for people.
    pub channel: String,
    /// Who delivers for it.
    pub provider: String,
    /// Its id there.
    pub external_id: String,
    /// The name it shows.
    pub display_name: Option<String>,
    /// Its user name.
    pub username: Option<String>,
    /// Its picture.
    pub avatar_url: Option<String>,
    /// Whether it works.
    pub status: AccountStatus,
}

/// Without its ids and names: an account can be the phone of somebody.
impl fmt::Debug for NewAccount {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NewAccount")
            .field("channel", &self.channel)
            .field("provider", &self.provider)
            .finish_non_exhaustive()
    }
}

/// As for [`NewAccount`].
impl fmt::Debug for Account {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Account")
            .field("id", &self.id)
            .field("channel", &self.channel)
            .field("provider", &self.provider)
            .field("status", &self.status)
            .finish_non_exhaustive()
    }
}

impl Conversations {
    /// Connects an account, or brings its name and picture up to date. One that was disconnected works again; one that
    /// the team paused stays so until [`resume_account`](Self::resume_account).
    ///
    /// # Errors
    ///
    /// [`ConversationError::AccountTaken`] while it works in another workspace, and when it is here for another channel;
    /// [`ConversationError::InvalidField`] or a database error.
    pub async fn connect_account(
        &self,
        conn: &mut PgConnection,
        scope: ScopeId,
        new: &NewAccount,
    ) -> Result<Account, ConversationError> {
        field("channel", &new.channel, MAX_PROVIDER)?;
        field("provider", &new.provider, MAX_PROVIDER)?;
        field("external_id", &new.external_id, MAX_EXTERNAL_ID)?;
        sqlx::query_as(
            "INSERT INTO conversations.channel_accounts AS a
                    (id, scope_id, channel, provider, external_id, display_name, username, avatar_url)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8)
             ON CONFLICT (scope_id, provider, external_id) DO UPDATE
                SET display_name = COALESCE(EXCLUDED.display_name, a.display_name),
                    username = COALESCE(EXCLUDED.username, a.username),
                    avatar_url = COALESCE(EXCLUDED.avatar_url, a.avatar_url),
                    status = CASE a.status WHEN 'paused' THEN 'paused' ELSE 'active' END,
                    updated_at = now()
              WHERE a.channel = EXCLUDED.channel
             RETURNING id, channel, provider, external_id, display_name, username, avatar_url, status",
        )
        .bind(new_id())
        .bind(scope.as_uuid())
        .bind(&new.channel)
        .bind(&new.provider)
        .bind(&new.external_id)
        .bind(name(new.display_name.as_deref()))
        .bind(name(new.username.as_deref()))
        .bind(address(new.avatar_url.as_deref()))
        .fetch_optional(conn)
        .await
        .map_err(taken)?
        .ok_or(ConversationError::AccountTaken)
    }

    /// Turns an account off. What the platform told us before is still taken in, see [`Arrival`](crate::Arrival).
    /// Messages that wait to be sent fail.
    ///
    /// # Errors
    ///
    /// [`ConversationError::AccountNotFound`] also for one that is not active, or a database error.
    pub async fn pause_account(
        &self,
        conn: &mut PgConnection,
        scope: ScopeId,
        account: Uuid,
    ) -> Result<(), ConversationError> {
        let done = sqlx::query(
            "UPDATE conversations.channel_accounts
                SET status = 'paused', paused_at = clock_timestamp(), updated_at = now()
              WHERE id = $1 AND scope_id = $2 AND status = 'active'",
        )
        .bind(account)
        .bind(scope.as_uuid())
        .execute(conn)
        .await?;
        found(done.rows_affected())
    }

    /// Turns a paused account on again.
    ///
    /// # Errors
    ///
    /// [`ConversationError::AccountTaken`] when it was connected elsewhere meanwhile,
    /// [`ConversationError::AccountNotFound`] also for one that is not paused, or a database error.
    pub async fn resume_account(
        &self,
        conn: &mut PgConnection,
        scope: ScopeId,
        account: Uuid,
    ) -> Result<(), ConversationError> {
        let done = sqlx::query(
            "UPDATE conversations.channel_accounts
                SET status = 'active', paused_at = NULL, updated_at = now()
              WHERE id = $1 AND scope_id = $2 AND status = 'paused'",
        )
        .bind(account)
        .bind(scope.as_uuid())
        .execute(conn)
        .await
        .map_err(taken)?;
        found(done.rows_affected())
    }

    /// Ends the connection. The conversations stay, and nothing is taken in or sent.
    ///
    /// # Errors
    ///
    /// [`ConversationError::AccountNotFound`] or a database error.
    pub async fn disconnect_account(
        &self,
        conn: &mut PgConnection,
        scope: ScopeId,
        account: Uuid,
    ) -> Result<(), ConversationError> {
        let done = sqlx::query(
            "UPDATE conversations.channel_accounts
                SET status = 'disconnected', paused_at = NULL, updated_at = now()
              WHERE id = $1 AND scope_id = $2",
        )
        .bind(account)
        .bind(scope.as_uuid())
        .execute(conn)
        .await?;
        found(done.rows_affected())
    }

    /// The accounts of a workspace, the oldest first; at most 500.
    ///
    /// # Errors
    ///
    /// A database error.
    pub async fn accounts(
        &self,
        conn: &mut PgConnection,
        scope: ScopeId,
    ) -> Result<Vec<Account>, ConversationError> {
        let accounts = sqlx::query_as(
            "SELECT id, channel, provider, external_id, display_name, username, avatar_url, status
               FROM conversations.channel_accounts WHERE scope_id = $1 ORDER BY id LIMIT $2",
        )
        .bind(scope.as_uuid())
        .bind(MAX_ACCOUNTS)
        .fetch_all(conn)
        .await?;
        Ok(accounts)
    }

    /// Disconnects an account and deletes it with everything that came or went through it, `batches` at a time: each
    /// batch is a transaction of its own. Returns whether it is gone; while it is not, call this again.
    ///
    /// # Errors
    ///
    /// [`ConversationError::AccountNotFound`] or a database error. What was deleted before it stays deleted.
    pub async fn delete_account(
        &self,
        pool: &PgPool,
        scope: ScopeId,
        account: Uuid,
        batches: Batches,
    ) -> Result<bool, ConversationError> {
        let mut conn = pool.acquire().await?;
        self.disconnect_account(&mut conn, scope, account).await?;
        drop(conn);
        Ok(wipe(pool, &[account], batches).await?)
    }

    /// Deletes everything of a workspace, as [`delete_account`](Self::delete_account) does.
    ///
    /// # Errors
    ///
    /// A database error.
    pub async fn delete_workspace(
        &self,
        pool: &PgPool,
        scope: ScopeId,
        batches: Batches,
    ) -> Result<bool, ConversationError> {
        let accounts: Vec<Uuid> = sqlx::query_scalar(
            "WITH mine AS (SELECT id FROM conversations.channel_accounts WHERE scope_id = $1 LIMIT $2)
             UPDATE conversations.channel_accounts a
                SET status = 'disconnected', paused_at = NULL, updated_at = now()
               FROM mine WHERE a.id = mine.id RETURNING a.id",
        )
        .bind(scope.as_uuid())
        .bind(MAX_ACCOUNTS)
        .fetch_all(pool)
        .await?;
        let gone = wipe(pool, &accounts, batches).await?;
        Ok(gone && i64::try_from(accounts.len()).is_ok_and(|n| n < MAX_ACCOUNTS))
    }
}

/// Rows with a long tail of others below them.
struct Tree {
    /// Some of those rows of the accounts `$1`, at most `$2`.
    pick: &'static str,
    /// Deletes at most `$2` rows below those of `$1`.
    leaves: &'static str,
    /// Deletes those of the rows `$1` with nothing below them: somebody else can delete leaves at the same time, and then
    /// fewer than were asked for are no sign that none is left.
    roots: &'static str,
}

const CONVERSATIONS: Tree = Tree {
    pick: "SELECT id FROM conversations.conversations WHERE account_id = ANY ($1) LIMIT $2",
    leaves: "DELETE FROM conversations.messages WHERE id = ANY (ARRAY(
                 SELECT id FROM conversations.messages WHERE conversation_id = ANY ($1) LIMIT $2))",
    roots: "DELETE FROM conversations.conversations c WHERE id = ANY ($1)
               AND NOT EXISTS (SELECT FROM conversations.messages WHERE conversation_id = c.id)",
};

const THREADS: Tree = Tree {
    pick: "SELECT DISTINCT COALESCE(thread_id, id) FROM (
               SELECT thread_id, id FROM conversations.comments WHERE account_id = ANY ($1) LIMIT $2) some_of_them",
    leaves: "DELETE FROM conversations.comments WHERE id = ANY (ARRAY(
                 SELECT id FROM conversations.comments WHERE thread_id = ANY ($1) LIMIT $2))",
    roots: "DELETE FROM conversations.comments c WHERE id = ANY ($1)
               AND NOT EXISTS (SELECT FROM conversations.comments WHERE thread_id = c.id)",
};

/// Deletes a batch of a tree: what is below a few of its rows, then those rows. Looking for leaves below all of them
/// would walk over the emptied ones again and again. Returns `limit` while there can be more.
async fn cut(
    pool: &PgPool,
    accounts: &[Uuid],
    tree: &Tree,
    limit: i64,
) -> Result<u64, sqlx::Error> {
    let roots: Vec<Uuid> = sqlx::query_scalar(tree.pick)
        .bind(accounts)
        .bind(limit)
        .fetch_all(pool)
        .await?;
    if roots.is_empty() {
        return Ok(0);
    }
    let leaves = sqlx::query(tree.leaves).bind(&roots).bind(limit);
    let batch = limit.unsigned_abs();
    if leaves.execute(pool).await?.rows_affected() < batch {
        sqlx::query(tree.roots).bind(&roots).execute(pool).await?;
    }
    Ok(batch)
}

/// Deletes accounts from the leaves up, so that no statement takes long. Returns whether nothing is left.
async fn wipe(pool: &PgPool, accounts: &[Uuid], batches: Batches) -> Result<bool, sqlx::Error> {
    for tree in [&CONVERSATIONS, &THREADS] {
        let done = batches.run(|limit| cut(pool, accounts, tree, limit));
        if done.await?.more {
            return Ok(false);
        }
    }
    let done = batches.run(|limit| async move {
        let gone = sqlx::query(
            "DELETE FROM conversations.identities WHERE id = ANY (ARRAY(
                 SELECT id FROM conversations.identities WHERE account_id = ANY ($1) LIMIT $2))",
        );
        let gone = gone.bind(accounts).bind(limit).execute(pool).await?;
        Ok::<_, sqlx::Error>(gone.rows_affected())
    });
    if done.await?.more {
        return Ok(false);
    }
    sqlx::query("DELETE FROM conversations.channel_accounts WHERE id = ANY ($1)")
        .bind(accounts)
        .execute(pool)
        .await?;
    Ok(true)
}

/// Most characters of an id of a platform.
pub(crate) const MAX_EXTERNAL_ID: usize = 500;

/// Refuses what the database would refuse.
pub(crate) fn field(name: &'static str, value: &str, max: usize) -> Result<(), ConversationError> {
    let fits = !value.trim().is_empty() && value.chars().count() <= max;
    if fits && !value.chars().any(char::is_control) {
        Ok(())
    } else {
        Err(ConversationError::InvalidField(name))
    }
}

fn found(rows: u64) -> Result<(), ConversationError> {
    if rows == 0 {
        return Err(ConversationError::AccountNotFound);
    }
    Ok(())
}

fn taken(error: sqlx::Error) -> ConversationError {
    if is_unique_violation(&error) {
        return ConversationError::AccountTaken;
    }
    error.into()
}
