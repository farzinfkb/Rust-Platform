//! What the application gives: where secrets are sealed, and how requests leave.

use std::fmt;
use std::time::Duration;

use async_trait::async_trait;
use kit_crypto::{Key, open, seal};
use kit_db::Uuid;
use kit_db::reseal::{Blob, Table};
use kit_egress::header::{HeaderName, HeaderValue};
use kit_egress::{Guard, GuardErrorKind, Method};
use zeroize::Zeroizing;

use crate::core::MAX_RESPONSE;
use crate::deliver::ATTEMPT_LIMIT;

/// Seals the secrets of endpoints. A [`Key`] is one.
///
/// While keys change, one that opens with either and seals with the new one keeps everything going, and
/// [`WebhooksOut::reseal`](crate::WebhooksOut::reseal) seals the rest again.
pub trait SecretVault: Send + Sync {
    /// Seals a secret so that it opens only for this endpoint. `None` when that fails.
    fn seal(&self, endpoint: Uuid, secret: &str) -> Option<Vec<u8>>;

    /// Opens what [`seal`](Self::seal) made. `None` when it was sealed otherwise.
    fn open(&self, endpoint: Uuid, sealed: &[u8]) -> Option<Zeroizing<String>>;
}

/// Give it a key of its own, by [`Key::derive`].
impl SecretVault for Key {
    fn seal(&self, endpoint: Uuid, secret: &str) -> Option<Vec<u8>> {
        seal(self, endpoint.as_bytes(), secret.as_bytes()).ok()
    }

    fn open(&self, endpoint: Uuid, sealed: &[u8]) -> Option<Zeroizing<String>> {
        let bytes = Zeroizing::new(open(self, endpoint.as_bytes(), sealed).ok()?);
        std::str::from_utf8(&bytes)
            .ok()
            .map(|text| Zeroizing::new(text.to_owned()))
    }
}

/// What a receiver answered.
#[derive(Clone, PartialEq, Eq)]
pub struct Answer {
    /// The status, any.
    pub status: u16,
    /// The body, or its start.
    pub body: Vec<u8>,
}

/// Without the body.
impl fmt::Debug for Answer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Answer")
            .field("status", &self.status)
            .field("body_bytes", &self.body.len())
            .finish()
    }
}

/// How requests leave. A [`Guard`] is one.
///
/// The addresses are what people of a workspace typed in: an own transport must refuse those of the inner network, also
/// when a name leads there, and follow no redirect.
#[async_trait]
pub trait Transport: Send + Sync {
    /// The normal form of an address that can be told something now.
    ///
    /// # Errors
    ///
    /// Why not, as a stable name.
    async fn check(&self, url: &str) -> Result<String, &'static str>;

    /// Sends a body and tells the answer. After [`ATTEMPT_LIMIT`](crate::ATTEMPT_LIMIT) nobody waits for it.
    ///
    /// The receiver has decided once its status is there: a body that is long, slow or broken is no error but cut, for only
    /// its first [`MAX_RESPONSE`](crate::core::MAX_RESPONSE) bytes are kept.
    ///
    /// # Errors
    ///
    /// Why there is no answer, as a stable name.
    async fn post(
        &self,
        url: &str,
        headers: &[(&'static str, String)],
        body: String,
    ) -> Result<Answer, &'static str>;
}

/// With [`GuardPolicy::any_public`](kit_egress::GuardPolicy::any_public).
#[async_trait]
impl Transport for Guard {
    async fn check(&self, url: &str) -> Result<String, &'static str> {
        let checked = Guard::check(self, url).await;
        checked
            .map(|url| url.to_string())
            .map_err(|error| error.kind.as_str())
    }

    async fn post(
        &self,
        url: &str,
        headers: &[(&'static str, String)],
        body: String,
    ) -> Result<Answer, &'static str> {
        // Ends a little before nobody waits any more, or a slow body would cost the status.
        let limit = ATTEMPT_LIMIT.saturating_sub(Duration::from_secs(1));
        let mut request = self
            .request(Method::POST, url)
            .body(body)
            .timeout(limit)
            .max_body(MAX_RESPONSE)
            .start_of_body();
        for (name, value) in headers {
            let name = HeaderName::try_from(*name).map_err(|_| "invalid_header")?;
            let value = HeaderValue::try_from(value).map_err(|_| "invalid_header")?;
            request = request.header(name, value);
        }
        let answer = request
            .send()
            .await
            .map_err(|error: kit_egress::GuardError| GuardErrorKind::as_str(error.kind))?;
        Ok(Answer {
            status: answer.status.as_u16(),
            body: answer.body.to_vec(),
        })
    }
}

/// The endpoints for `kit_db::reseal`.
pub(crate) struct Rotation<'a> {
    pub(crate) old: &'a dyn SecretVault,
    pub(crate) new: &'a dyn SecretVault,
}

#[derive(sqlx::FromRow)]
pub(crate) struct Sealed {
    id: Uuid,
    secret: Vec<u8>,
    previous_secret: Option<Vec<u8>>,
}

impl Table for Rotation<'_> {
    type Row = Sealed;

    fn select(&self) -> &'static str {
        "SELECT id, secret, previous_secret FROM webhooks_out.endpoints
          WHERE id > $1 ORDER BY id LIMIT $2 FOR UPDATE"
    }

    fn update(&self) -> &'static str {
        "UPDATE webhooks_out.endpoints
            SET secret = COALESCE($2, secret), previous_secret = COALESCE($3, previous_secret)
          WHERE id = $1"
    }

    fn id(row: &Sealed) -> Uuid {
        row.id
    }

    fn plan(&self, row: &Sealed) -> Vec<Blob> {
        let decide = |stored| {
            Blob::decide(
                stored,
                |sealed| self.new.open(row.id, sealed).is_some(),
                |sealed| self.old.open(row.id, sealed),
                |secret| self.new.seal(row.id, &secret),
            )
        };
        vec![
            decide(Some(row.secret.as_slice())),
            decide(row.previous_secret.as_deref()),
        ]
    }
}
