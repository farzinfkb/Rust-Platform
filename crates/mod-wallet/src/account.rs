//! `AccountDataPort` for the wallet: a balance blocks a deletion, and the ledger
//! rows of the customer go into the data export. The ledger is immutable: after a deletion its rows
//! stay as financial history and keep the user id. They hold ids, amounts and kinds, and the reason
//! that staff typed for an adjustment. That text is shown to the customer and cannot be erased, so the
//! host's form should say that no personal data belongs in it.

use async_trait::async_trait;
use kit_db::Uuid;
use ports::PgConnection;
use ports::PortError;
use ports::account::{
    AccountDataPort, DeletionBlocker, EXPORT_MAX_ROWS, ExportSection, rows_section,
};

use crate::ledger;

/// Stateless: works inside the caller's connection.
#[derive(Debug, Clone, Copy, Default)]
pub struct AccountDataService;

#[async_trait]
impl AccountDataPort for AccountDataService {
    async fn deletion_blocker(
        &self,
        conn: &mut PgConnection,
        user: Uuid,
    ) -> Result<Option<DeletionBlocker>, PortError> {
        // The locks every movement takes: a payment or top-up in flight finishes first, so the balance
        // read here is the committed one. Taking the lock makes a missing account, because the very
        // first top-up may be the one in flight and has no row to wait for yet.
        let mut balances = Vec::with_capacity(ledger::CURRENCIES.len());
        for currency in ledger::CURRENCIES {
            balances.push(
                ledger::lock_user_account(conn, user, currency)
                    .await?
                    .balance,
            );
        }
        // Below zero is credit in use (only a reseller can get there); above zero is money owed to the
        // customer. Debt wins when a wallet has both (one per currency).
        if balances.iter().any(|b| *b < 0) {
            return Ok(Some(DeletionBlocker::ResellerDebt));
        }
        if balances.iter().any(|b| *b > 0) {
            return Ok(Some(DeletionBlocker::WalletBalance));
        }
        Ok(None)
    }

    async fn export(
        &self,
        conn: &mut PgConnection,
        user: Uuid,
    ) -> Result<Vec<ExportSection>, PortError> {
        let balances: serde_json::Value = kit_db::sqlx::query_scalar(
            "SELECT COALESCE(jsonb_agg(jsonb_build_object('currency', currency, 'balance', balance)
                                       ORDER BY currency), '[]'::jsonb)
               FROM wallet.accounts WHERE owner_id = $1 AND kind = 'user'",
        )
        .bind(user)
        .fetch_one(&mut *conn)
        .await?;
        let entries: serde_json::Value = kit_db::sqlx::query_scalar(
            "SELECT COALESCE(jsonb_agg(to_jsonb(t) ORDER BY t.created_at DESC, t.id), '[]'::jsonb)
               FROM (SELECT e.id, e.amount, e.currency, e.balance_after, tr.kind,
                            tr.subject_kind, tr.subject_id, tr.reason, e.created_at
                       FROM wallet.entries e
                       JOIN wallet.accounts a ON a.id = e.account_id
                       JOIN wallet.transactions tr ON tr.id = e.transaction_id
                      WHERE a.kind = 'user' AND a.owner_id = $1
                      ORDER BY e.created_at DESC, e.id DESC LIMIT $2) t",
        )
        .bind(user)
        .bind(EXPORT_MAX_ROWS)
        .fetch_one(&mut *conn)
        .await?;
        let count: i64 = kit_db::sqlx::query_scalar(
            "SELECT count(*) FROM wallet.entries e JOIN wallet.accounts a ON a.id = e.account_id
              WHERE a.kind = 'user' AND a.owner_id = $1",
        )
        .bind(user)
        .fetch_one(&mut *conn)
        .await?;
        let mut data = rows_section(entries, count);
        data["balances"] = balances;
        Ok(vec![ExportSection {
            key: "wallet",
            data,
        }])
    }
}
