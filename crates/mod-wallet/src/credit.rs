//! Reseller credit line: the limit lives on the wallet account row, is changed
//! under the same row lock as every movement, and each change is recorded in
//! `wallet.credit_changes`. The balance is still only ever changed by ledger entries.

use async_trait::async_trait;
use kit_db::Uuid;
use kit_money::{Currency, Money};
use ports::wallet::{CreditChange, CreditError, CreditLine, CreditLinePort, MAX_CREDIT_LIMIT};
use ports::{PgConnection, PortError};

use crate::ledger;

/// [`CreditLinePort`] over this module's accounts. Stateless: it works on the caller's connection.
#[derive(Debug, Clone, Copy, Default)]
pub struct CreditLineService;

#[async_trait]
impl CreditLinePort for CreditLineService {
    async fn get(&self, conn: &mut PgConnection, user: Uuid) -> Result<CreditLine, PortError> {
        let row: Option<(i64, i64, bool)> = kit_db::sqlx::query_as(
            "SELECT balance, credit_limit, credit_frozen FROM wallet.accounts
              WHERE owner_id = $1 AND currency = 'IRR' AND kind = 'user'",
        )
        .bind(user)
        .fetch_optional(&mut *conn)
        .await?;
        let (balance, limit, frozen) = row.unwrap_or((0, 0, false));
        Ok(CreditLine {
            limit,
            frozen,
            balance,
        })
    }

    async fn set_limit(
        &self,
        conn: &mut PgConnection,
        user: Uuid,
        limit: Money,
        actor: Uuid,
        reason: &str,
    ) -> Result<CreditChange, CreditError> {
        if limit.currency != Currency::Irr {
            return Err(CreditError::Invalid("currency_unsupported"));
        }
        if !(0..=MAX_CREDIT_LIMIT).contains(&limit.minor) {
            return Err(CreditError::Invalid("credit_limit_range"));
        }
        let reason = reason.trim();
        if !(3..=500).contains(&reason.chars().count()) {
            return Err(CreditError::Invalid("reason_required"));
        }
        // The same lock every payment takes: a payment in flight finishes before the limit
        // changes, and the debt below is the committed one.
        let locked = ledger::lock_user_account(conn, user, Currency::Irr).await?;
        let debt = (-locked.balance).max(0);
        if limit.minor < debt {
            return Err(CreditError::BelowDebt { debt });
        }
        if limit.minor == locked.credit_limit {
            return Ok(CreditChange {
                before: locked.credit_limit,
                after: limit.minor,
                changed: false,
            });
        }
        kit_db::sqlx::query("UPDATE wallet.accounts SET credit_limit = $2 WHERE id = $1")
            .bind(locked.id)
            .bind(limit.minor)
            .execute(&mut *conn)
            .await?;
        kit_db::sqlx::query(
            "INSERT INTO wallet.credit_changes (id, account_id, old_limit, new_limit, actor, reason, created_at)
             VALUES ($1, $2, $3, $4, $5, $6, clock_timestamp())",
        )
        .bind(kit_db::new_id())
        .bind(locked.id)
        .bind(locked.credit_limit)
        .bind(limit.minor)
        .bind(actor)
        .bind(reason)
        .execute(&mut *conn)
        .await?;
        tracing::info!(actor = %actor, user = %user, "wallet credit limit changed");
        Ok(CreditChange {
            before: locked.credit_limit,
            after: limit.minor,
            changed: true,
        })
    }

    async fn set_frozen(
        &self,
        conn: &mut PgConnection,
        user: Uuid,
        frozen: bool,
    ) -> Result<(), PortError> {
        // Lock first: an in-flight payment finishes before the flag flips. Freezing makes a missing
        // account, or a limit set afterwards would open an unfrozen line.
        if frozen {
            ledger::lock_user_account(conn, user, Currency::Irr).await?;
        }
        kit_db::sqlx::query(
            "UPDATE wallet.accounts SET credit_frozen = $2
              WHERE owner_id = $1 AND currency = 'IRR' AND kind = 'user'",
        )
        .bind(user)
        .bind(frozen)
        .execute(&mut *conn)
        .await?;
        Ok(())
    }
}
