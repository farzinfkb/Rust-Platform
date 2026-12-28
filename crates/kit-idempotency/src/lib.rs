//! Requests that a client may repeat when it did not hear the answer: each `Idempotency-Key` makes its change once.
//!
//! - **The same answer again.** A repeated request gets the status and the bytes of the first one, with the header
//!   `Idempotent-Replayed: true`.
//! - **Only the same request.** A key that comes with another route, address or body is refused.
//! - **One at a time.** While the first one runs, the others hear that it does.
//! - **A failure costs nothing.** A request that failed before its change gives its key back.
//! - **No second change.** [`Claim::mark_in`] writes in the transaction of the change that it is made. If the answer is lost
//!   after that, the client hears that it has to look the result up.
//! - **Dead requests do not block.** After [`ABANDONED_AFTER`] the next one takes the key over, and the first one can no
//!   longer commit.
//!
//! [`core`] has the parts without a database, such as [`derived_uuid`](core::derived_uuid) for rows that must not be made
//! twice even when the key is long forgotten.
//!
//! # Left to the application
//!
//! - [`Idempotency::prune`] in a sweep, every hour.
//! - A limit for the size of its answers: they are stored for a day.
//! - Texts for the codes of [`core::Refusal`], if it translates errors.
#![cfg_attr(
    feature = "server",
    doc = r#"
# Example

```no_run
use axum::http::{HeaderMap, StatusCode};
use kit_db::sqlx::PgPool;
use kit_http::ApiError;
use kit_idempotency::{Answer, Idempotency, IdempotencyError, Owner, required_key};
use kit_idempotency::core::Fingerprint;
use serde_json::{Value, json};

async fn create(
    pool: PgPool,
    owner: Owner,
    headers: HeaderMap,
    body: Value,
) -> Result<Answer, ApiError> {
    let key = required_key(&headers)?;
    let request = Fingerprint::of("POST /items", &Value::Null, &body);
    let once = Idempotency::new(pool.clone());
    once.run(owner, key, request, StatusCode::CREATED, |claim| async move {
        let mut tx = pool.begin().await.map_err(IdempotencyError::from)?;
        // The change.
        claim.mark_in(&mut tx).await?;
        tx.commit().await.map_err(IdempotencyError::from)?;
        Ok::<_, ApiError>(json!({"id": 7}))
    })
    .await
}
```
"#
)]

pub mod core;

#[cfg(feature = "server")]
mod claim;
#[cfg(feature = "server")]
mod run;

#[cfg(feature = "server")]
pub use server::*;

#[cfg(feature = "server")]
mod server {
    use kit_db::{Migration, ModuleMigrations};
    use kit_tenant::{TableClass, TableEntry};

    pub use crate::claim::{ABANDONED_AFTER, Claim, Owner};
    pub use crate::run::{Answer, Idempotency, IdempotencyError, RETENTION, key, required_key};

    /// Migrations of the schema `idempotency`.
    pub static MIGRATIONS: ModuleMigrations = ModuleMigrations::new(
        "idempotency",
        &[Migration {
            version: 1,
            name: "init",
            sql: include_str!("../migrations/0001_init.sql"),
        }],
    );

    /// The table for the application's `kit_tenant::TableRegistry`. A tenant transaction does not read it.
    pub const TABLES: &[TableEntry] = &[TableEntry {
        schema: "idempotency",
        table: "claims",
        class: TableClass::Internal,
    }];
}
