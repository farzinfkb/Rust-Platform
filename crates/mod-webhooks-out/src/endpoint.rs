//! The endpoints of a workspace and their secrets.

use std::fmt;

use chrono::{DateTime, Utc};
use kit_crypto::webhook::standard;
use kit_db::reseal::{ResealError, ResealReport};
use kit_db::{Db, Uuid, new_id};
use kit_tenant::ScopeId;
use sqlx::{Acquire, PgConnection};
use zeroize::Zeroizing;

use crate::core::{Scheme, url_is_valid};
use crate::deliver::deliver_job;
use crate::outside::Rotation;
use crate::{SecretVault, WebhookError, WebhooksOut};

/// Most endpoints of a workspace.
pub const MAX_ENDPOINTS: i64 = 10;

/// Longest description, in characters.
pub const MAX_DESCRIPTION: usize = 200;

/// Hours for which the secret before still counts after a rotation.
pub const ROTATION_HOURS: i32 = 24;

/// Why nothing is sent to an endpoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq, sqlx::Type)]
#[sqlx(type_name = "text", rename_all = "snake_case")]
#[non_exhaustive]
pub enum OffReason {
    /// Somebody of the team switched it off.
    Person,
    /// Nothing arrived for days.
    Failing,
    /// It answered that it is gone for good (410).
    Gone,
}

impl OffReason {
    /// Its name for an API.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Person => "person",
            Self::Failing => "failing",
            Self::Gone => "gone",
        }
    }
}

/// Somewhere that is told what happens.
#[derive(Clone, PartialEq, sqlx::FromRow)]
#[non_exhaustive]
pub struct Endpoint {
    /// Its id.
    pub id: Uuid,
    /// The address. It can hold a token of the receiver.
    pub url: String,
    /// What the team calls it.
    pub description: String,
    /// The kinds of events that it is told.
    pub kinds: Vec<String>,
    /// How requests are signed.
    #[sqlx(try_from = "String")]
    pub scheme: Scheme,
    /// Until when the secret before counts as well.
    pub previous_until: Option<DateTime<Utc>>,
    /// Why nothing is sent there; `None` while it works.
    pub off_reason: Option<OffReason>,
    /// Since when no delivery arrived.
    pub failing_since: Option<DateTime<Utc>>,
    /// Until when nothing is sent there after several failures in a row; `None` while there is no pause.
    pub paused_until: Option<DateTime<Utc>>,
    /// Who made it.
    pub created_by: Option<Uuid>,
    /// When.
    pub created_at: DateTime<Utc>,
    /// When somebody last changed it.
    pub updated_at: DateTime<Utc>,
}

/// Without the address, which can hold a token.
impl fmt::Debug for Endpoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Endpoint")
            .field("id", &self.id)
            .field("kinds", &self.kinds)
            .field("scheme", &self.scheme)
            .field("off_reason", &self.off_reason)
            .finish_non_exhaustive()
    }
}

impl TryFrom<String> for Scheme {
    type Error = String;

    fn try_from(name: String) -> Result<Self, String> {
        [Self::Standard, Self::Timestamped]
            .into_iter()
            .find(|scheme| scheme.as_str() == name)
            .ok_or_else(|| "no such scheme".to_owned())
    }
}

macro_rules! endpoint_columns {
    ($before:literal, $after:literal) => {
        concat!(
            $before,
            " id, url, description, kinds, scheme,
              CASE WHEN previous_until > now() THEN previous_until END AS previous_until,
              off_reason, failing_since,
              CASE WHEN paused_until > now() THEN paused_until END AS paused_until, created_by, created_at, updated_at ",
            $after
        )
    };
}

/// An address that [`WebhooksOut::check_url`] found good.
#[derive(Clone, PartialEq, Eq)]
pub struct CheckedUrl(String);

/// Without the address, which can hold a token.
impl fmt::Debug for CheckedUrl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("CheckedUrl(..)")
    }
}

/// An endpoint to make.
#[derive(Debug, Clone)]
pub struct NewEndpoint {
    /// The address.
    pub url: CheckedUrl,
    /// What the team calls it; may be empty.
    pub description: String,
    /// The kinds of events that it is told, at least one.
    pub kinds: Vec<String>,
    /// How requests are signed.
    pub scheme: Scheme,
}

/// What to change of an endpoint. `None` leaves a value as it is.
#[derive(Debug, Clone, Default)]
pub struct EndpointPatch {
    /// Another address.
    pub url: Option<CheckedUrl>,
    /// Another description.
    pub description: Option<String>,
    /// Other kinds of events.
    pub kinds: Option<Vec<String>>,
    /// Another way to sign.
    pub scheme: Option<Scheme>,
    /// Switches it on, whyever it was off, or off.
    pub on: Option<bool>,
}

impl WebhooksOut {
    /// Checks an address before it is stored: its form, and whether it is public. Asks the DNS, so call it outside of a
    /// transaction. Every request checks again where it goes.
    ///
    /// # Errors
    ///
    /// [`WebhookError::InvalidUrl`]
    pub async fn check_url(&self, url: &str) -> Result<CheckedUrl, WebhookError> {
        let url = url.trim();
        if !url_is_valid(url) {
            return Err(WebhookError::InvalidUrl("invalid_url"));
        }
        let checked = self.transport.check(url).await;
        let checked = checked.map_err(WebhookError::InvalidUrl)?;
        // The normal form can be longer.
        if !url_is_valid(&checked) {
            return Err(WebhookError::InvalidUrl("invalid_url"));
        }
        Ok(CheckedUrl(checked))
    }

    /// Makes an endpoint. Also returns its secret, which nobody can read again.
    ///
    /// # Errors
    ///
    /// - [`WebhookError::InvalidField`] for `description` and `kinds`
    /// - [`WebhookError::TooManyEndpoints`]
    /// - [`WebhookError::Vault`], or a database error.
    pub async fn create(
        &self,
        conn: &mut PgConnection,
        scope: ScopeId,
        new: &NewEndpoint,
        by: Option<Uuid>,
    ) -> Result<(Endpoint, Zeroizing<String>), WebhookError> {
        check_description(&new.description)?;
        let kinds = self.checked_kinds(&new.kinds)?;
        // One at a time until the end of a transaction, or two could be the last one that is allowed.
        let mut tx = conn.begin().await?;
        sqlx::query(
            "SELECT pg_advisory_xact_lock(hashtextextended('webhooks_out:' || $1::text, 0))",
        )
        .bind(scope.as_uuid())
        .execute(&mut *tx)
        .await?;
        let there: i64 =
            sqlx::query_scalar("SELECT count(*) FROM webhooks_out.endpoints WHERE scope_id = $1")
                .bind(scope.as_uuid())
                .fetch_one(&mut *tx)
                .await?;
        if there >= MAX_ENDPOINTS {
            return Err(WebhookError::TooManyEndpoints);
        }
        let id = new_id();
        let (secret, sealed) = self.new_secret(id)?;
        let endpoint = sqlx::query_as(endpoint_columns!(
            "INSERT INTO webhooks_out.endpoints
                    (id, scope_id, url, description, kinds, scheme, secret, created_by)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8) RETURNING",
            ""
        ))
        .bind(id)
        .bind(scope.as_uuid())
        .bind(&new.url.0)
        .bind(&new.description)
        .bind(kinds)
        .bind(new.scheme.as_str())
        .bind(sealed)
        .bind(by)
        .fetch_one(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok((endpoint, secret))
    }

    /// The endpoints of a workspace, the oldest first.
    ///
    /// # Errors
    ///
    /// A database error.
    pub async fn list(
        &self,
        conn: &mut PgConnection,
        scope: ScopeId,
    ) -> Result<Vec<Endpoint>, WebhookError> {
        let all = sqlx::query_as(endpoint_columns!(
            "SELECT",
            "FROM webhooks_out.endpoints WHERE scope_id = $1 ORDER BY id LIMIT $2"
        ))
        .bind(scope.as_uuid())
        .bind(MAX_ENDPOINTS)
        .fetch_all(conn)
        .await?;
        Ok(all)
    }

    /// One endpoint.
    ///
    /// # Errors
    ///
    /// [`WebhookError::EndpointNotFound`], or a database error.
    pub async fn get(
        &self,
        conn: &mut PgConnection,
        scope: ScopeId,
        endpoint: Uuid,
    ) -> Result<Endpoint, WebhookError> {
        sqlx::query_as(endpoint_columns!(
            "SELECT",
            "FROM webhooks_out.endpoints WHERE id = $1 AND scope_id = $2"
        ))
        .bind(endpoint)
        .bind(scope.as_uuid())
        .fetch_optional(conn)
        .await?
        .ok_or(WebhookError::EndpointNotFound)
    }

    /// Changes an endpoint. What waits for one that is switched off is not sent any more, also not later, and what happens
    /// before it is on again is not told. With another
    /// address its failures are forgotten.
    ///
    /// # Errors
    ///
    /// - [`WebhookError::EndpointNotFound`]
    /// - [`WebhookError::InvalidField`] for `description` and `kinds`
    /// - A database error.
    pub async fn update(
        &self,
        conn: &mut PgConnection,
        scope: ScopeId,
        endpoint: Uuid,
        patch: &EndpointPatch,
    ) -> Result<Endpoint, WebhookError> {
        if let Some(description) = &patch.description {
            check_description(description)?;
        }
        let kinds = patch
            .kinds
            .as_deref()
            .map(|kinds| self.checked_kinds(kinds));
        let changed = sqlx::query_as(endpoint_columns!(
            "UPDATE webhooks_out.endpoints
                SET url = COALESCE($3, url), description = COALESCE($4, description), kinds = COALESCE($5, kinds),
                    scheme = COALESCE($6, scheme),
                    off_reason = CASE WHEN $7 THEN NULL WHEN NOT $7 THEN COALESCE(off_reason, 'person')
                                      ELSE off_reason END,
                    generation = generation + CASE WHEN NOT $7 AND off_reason IS NULL THEN 1 ELSE 0 END,
                    on_since = CASE WHEN $7 AND off_reason IS NOT NULL THEN clock_timestamp() ELSE on_since END,
                    failing_since = CASE WHEN $7 AND off_reason IS NOT NULL OR $3 <> url THEN NULL ELSE failing_since END,
                    failures = CASE WHEN $7 AND off_reason IS NOT NULL OR $3 <> url THEN 0 ELSE failures END,
                    paused_until = CASE WHEN $7 AND off_reason IS NOT NULL OR $3 <> url THEN NULL ELSE paused_until END,
                    updated_at = now()
              WHERE id = $1 AND scope_id = $2 RETURNING",
            ""
        ))
        .bind(endpoint)
        .bind(scope.as_uuid())
        .bind(patch.url.as_ref().map(|url| &url.0))
        .bind(&patch.description)
        .bind(kinds.transpose()?)
        .bind(patch.scheme.map(Scheme::as_str))
        .bind(patch.on)
        .fetch_optional(&mut *conn)
        .await?
        .ok_or(WebhookError::EndpointNotFound)?;
        if patch.on == Some(false) {
            // It gives up what waits.
            kit_jobs::enqueue(conn, deliver_job(endpoint, false)).await?;
        }
        Ok(changed)
    }

    /// Gives an endpoint another secret and returns it; nobody can read it again. The one before counts for
    /// [`ROTATION_HOURS`] more, and one before that no longer.
    ///
    /// # Errors
    ///
    /// [`WebhookError::EndpointNotFound`], [`WebhookError::Vault`], or a database error.
    pub async fn rotate_secret(
        &self,
        conn: &mut PgConnection,
        scope: ScopeId,
        endpoint: Uuid,
    ) -> Result<Zeroizing<String>, WebhookError> {
        let (secret, sealed) = self.new_secret(endpoint)?;
        let changed = sqlx::query(
            "UPDATE webhooks_out.endpoints
                SET previous_secret = secret, previous_until = now() + make_interval(hours => $4), secret = $3,
                    updated_at = now()
              WHERE id = $1 AND scope_id = $2",
        )
        .bind(endpoint)
        .bind(scope.as_uuid())
        .bind(sealed)
        .bind(ROTATION_HOURS)
        .execute(conn)
        .await?;
        if changed.rows_affected() == 0 {
            return Err(WebhookError::EndpointNotFound);
        }
        Ok(secret)
    }

    /// Deletes an endpoint. A job deletes the log of its deliveries, which nobody finds from now on.
    ///
    /// # Errors
    ///
    /// [`WebhookError::EndpointNotFound`], or a database error.
    pub async fn delete(
        &self,
        conn: &mut PgConnection,
        scope: ScopeId,
        endpoint: Uuid,
    ) -> Result<(), WebhookError> {
        let gone =
            sqlx::query("DELETE FROM webhooks_out.endpoints WHERE id = $1 AND scope_id = $2")
                .bind(endpoint)
                .bind(scope.as_uuid())
                .execute(&mut *conn)
                .await?;
        if gone.rows_affected() == 0 {
            return Err(WebhookError::EndpointNotFound);
        }
        kit_jobs::enqueue(conn, deliver_job(endpoint, false)).await?;
        Ok(())
    }

    /// Seals every secret that only `old` opens again with `new`, which must open nothing that `old` sealed. See
    /// `kit_db::reseal` for when the old key may go.
    ///
    /// # Errors
    ///
    /// A database error.
    pub async fn reseal(
        &self,
        db: &Db,
        old: &dyn SecretVault,
        new: &dyn SecretVault,
        batch: usize,
        dry_run: bool,
    ) -> Result<ResealReport, ResealError> {
        kit_db::reseal::run(db, &Rotation { old, new }, batch, dry_run).await
    }

    fn new_secret(&self, endpoint: Uuid) -> Result<(Zeroizing<String>, Vec<u8>), WebhookError> {
        let mut key = Zeroizing::new([0; 32]);
        getrandom::fill(&mut *key).map_err(|_| WebhookError::Vault)?;
        let secret = standard::Secret::from_bytes(&*key).to_text();
        let sealed = self.vault.seal(endpoint, &secret);
        Ok((secret, sealed.ok_or(WebhookError::Vault)?))
    }

    /// Each once and in order, if all exist.
    fn checked_kinds(&self, kinds: &[String]) -> Result<Vec<String>, WebhookError> {
        let mut kinds = kinds.to_vec();
        kinds.sort_unstable();
        kinds.dedup();
        if kinds.is_empty() || !kinds.iter().all(|kind| self.knows(kind)) {
            return Err(WebhookError::InvalidField("kinds"));
        }
        Ok(kinds)
    }
}

fn check_description(text: &str) -> Result<(), WebhookError> {
    if text.chars().count() > MAX_DESCRIPTION || text.contains(char::is_control) {
        return Err(WebhookError::InvalidField("description"));
    }
    Ok(())
}
