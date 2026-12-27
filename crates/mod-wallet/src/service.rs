//! [`ports::wallet::WalletPort`] implementation for other modules.

use async_trait::async_trait;
use kit_db::Uuid;
use kit_money::{Currency, Money};
use ports::wallet::{Movement, WalletError, WalletPort};
use ports::{PgConnection, PortError};

use crate::ledger;

/// [`WalletPort`] over this module's ledger. Stateless: it works on the caller's connection, so a
/// movement commits or rolls back with what it pays for.
#[derive(Debug, Clone, Default)]
pub struct WalletService;

#[async_trait]
impl WalletPort for WalletService {
    async fn balance(
        &self,
        conn: &mut PgConnection,
        user: Uuid,
        currency: Currency,
    ) -> Result<Money, PortError> {
        Ok(ledger::balance(conn, user, currency).await?)
    }

    async fn debit(
        &self,
        conn: &mut PgConnection,
        user: Uuid,
        amount: Money,
        m: Movement,
    ) -> Result<Uuid, WalletError> {
        if amount.minor <= 0 {
            return Err(WalletError::Invalid("amount_not_positive"));
        }
        ledger::post(conn, user, -amount, &m).await
    }

    async fn debit_on_credit(
        &self,
        conn: &mut PgConnection,
        user: Uuid,
        amount: Money,
        m: Movement,
    ) -> Result<Uuid, WalletError> {
        if amount.minor <= 0 {
            return Err(WalletError::Invalid("amount_not_positive"));
        }
        ledger::post_on_credit(conn, user, -amount, &m).await
    }

    async fn credit(
        &self,
        conn: &mut PgConnection,
        user: Uuid,
        amount: Money,
        m: Movement,
    ) -> Result<Uuid, WalletError> {
        if amount.minor <= 0 {
            return Err(WalletError::Invalid("amount_not_positive"));
        }
        ledger::post(conn, user, amount, &m).await
    }
}
