#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "a failed test should panic"
)]

//! The default methods added to existing ports keep their promises for implementations that do
//! not override them.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Duration;

use async_trait::async_trait;
use kit_db::{sqlx, testing::TestDb};
use kit_money::{Currency, Money};
use ports::media::MediaLookupPort;
use ports::payments::{InvoicePort, PayableInvoice, SettleError};
use ports::stock::{OutOfStock, OutOfStockAt, StockPort};
use ports::users::{StaffMember, UserDirectoryPort, UserSummary, is_deleted_locked};
use ports::vouchers::{VoucherDiscount, VoucherLine, VoucherPort, VoucherRefusal};
use ports::wallet::{Movement, WalletError, WalletPort};
use ports::{PgConnection, PortError, Subject, Uuid};

/// Reserves by writing a row, as a real implementation does.
struct WritingVouchers;

#[async_trait]
impl VoucherPort for WritingVouchers {
    async fn reserve(
        &self,
        conn: &mut PgConnection,
        code: &str,
        _user: Uuid,
        invoice: Uuid,
        lines: &[VoucherLine],
        _has_paid_orders: bool,
    ) -> Result<Result<VoucherDiscount, VoucherRefusal>, PortError> {
        if code != "OK" {
            return Ok(Err(VoucherRefusal {
                code: "voucher_invalid",
                min_subtotal: None,
            }));
        }
        sqlx::query("INSERT INTO reservations (invoice) VALUES ($1)")
            .bind(invoice)
            .execute(&mut *conn)
            .await?;
        Ok(Ok(VoucherDiscount {
            code: code.into(),
            total: 10,
            per_line: lines.iter().map(|_| 10).collect(),
        }))
    }
    async fn redeem(&self, _: &mut PgConnection, _: Uuid) -> Result<(), PortError> {
        Ok(())
    }
    async fn release(&self, _: &mut PgConnection, _: Uuid) -> Result<(), PortError> {
        Ok(())
    }
}

#[tokio::test]
async fn default_preview_answers_like_reserve_and_writes_nothing() {
    let db = TestDb::new(&[]).await;
    let pool = db.db().pool();
    sqlx::query("CREATE TABLE reservations (invoice uuid NOT NULL)")
        .execute(pool)
        .await
        .unwrap();
    let line = VoucherLine {
        product_id: Uuid::nil(),
        category_id: None,
        amount: 100,
    };
    let mut tx = pool.begin().await.unwrap();
    let ok = WritingVouchers
        .preview(
            &mut tx,
            "OK",
            Uuid::nil(),
            std::slice::from_ref(&line),
            false,
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(ok.total, 10);
    let refused = WritingVouchers
        .preview(&mut tx, "NO", Uuid::nil(), &[line], false)
        .await
        .unwrap()
        .unwrap_err();
    assert_eq!(refused.code, "voucher_invalid");
    // Same transaction: the caller's work goes on, and the preview left nothing behind.
    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM reservations")
        .fetch_one(&mut *tx)
        .await
        .unwrap();
    assert_eq!(rows, 0);
    tx.commit().await.unwrap();
}

/// One item per variant on the shelf.
struct Shelf(Mutex<Vec<Uuid>>);

#[async_trait]
impl StockPort for Shelf {
    async fn reserve(
        &self,
        _: &mut PgConnection,
        variant: Uuid,
        _order: Uuid,
        _ttl: Duration,
    ) -> Result<Result<(), OutOfStock>, PortError> {
        let mut shelf = self.0.lock().unwrap();
        match shelf.iter().position(|v| *v == variant) {
            Some(i) => {
                shelf.remove(i);
                Ok(Ok(()))
            }
            None => Ok(Err(OutOfStock)),
        }
    }
    async fn release(&self, _: &mut PgConnection, _: &[Uuid]) -> Result<(), PortError> {
        Ok(())
    }
    async fn available(
        &self,
        _: &mut PgConnection,
        _: &[Uuid],
    ) -> Result<HashMap<Uuid, i64>, PortError> {
        Ok(Default::default())
    }
}

#[tokio::test]
async fn default_reserve_many_reserves_in_order_and_names_the_first_shortage() {
    let db = TestDb::new(&[]).await;
    let mut conn = db.db().pool().acquire().await.unwrap();
    let (a, b) = (Uuid::from_u128(1), Uuid::from_u128(2));
    let shelf = Shelf(Mutex::new(vec![a, b]));
    let ttl = Duration::from_secs(60);
    let order = |n: u128| Uuid::from_u128(100 + n);
    assert_eq!(
        shelf
            .reserve_many(&mut conn, &[(a, order(1)), (b, order(2))], ttl)
            .await
            .unwrap(),
        Ok(())
    );
    shelf.0.lock().unwrap().push(a);
    assert_eq!(
        shelf
            .reserve_many(
                &mut conn,
                &[(a, order(3)), (a, order(4)), (b, order(5))],
                ttl
            )
            .await
            .unwrap(),
        Err(OutOfStockAt { index: 1 })
    );
}

/// Implements only what the port requires; user 1 is active, user 2 erased.
struct Directory;

#[async_trait]
impl UserDirectoryPort for Directory {
    async fn summaries(
        &self,
        _: &mut PgConnection,
        ids: &[Uuid],
    ) -> Result<Vec<UserSummary>, PortError> {
        let status = |id: &Uuid| match id.as_u128() {
            1 => Some("active"),
            2 => Some("deleted"),
            _ => None,
        };
        Ok(ids
            .iter()
            .filter_map(|id| {
                Some(UserSummary {
                    id: *id,
                    created_at: chrono::DateTime::UNIX_EPOCH,
                    status: status(id)?.into(),
                    verified_phone: None,
                    display_name: None,
                    verified_email: None,
                })
            })
            .collect())
    }

    async fn staff_with_permission(
        &self,
        _: &mut PgConnection,
        _: &str,
    ) -> Result<Vec<StaffMember>, PortError> {
        Ok(Vec::new())
    }
}

#[tokio::test]
async fn default_directory_answers_never_let_an_erased_account_or_staff_through() {
    let db = TestDb::new(&[]).await;
    let mut conn = db.db().pool().acquire().await.unwrap();
    let (active, erased, unknown) = (Uuid::from_u128(1), Uuid::from_u128(2), Uuid::from_u128(3));
    let status = Directory.lock_status(&mut conn, active).await.unwrap();
    assert_eq!(status.as_deref(), Some("active"));
    assert!(
        !is_deleted_locked(&Directory, &mut conn, active)
            .await
            .unwrap()
    );
    assert!(
        is_deleted_locked(&Directory, &mut conn, erased)
            .await
            .unwrap()
    );
    assert_eq!(
        Directory.lock_status(&mut conn, unknown).await.unwrap(),
        None
    );
    assert!(Directory.has_staff_role(&mut conn, active).await.is_err());
}

/// An invoice port that knows nothing of split payments.
struct WholeInvoices;

#[async_trait]
impl InvoicePort for WholeInvoices {
    async fn payable(
        &self,
        _: &mut PgConnection,
        _: Uuid,
        _: Uuid,
    ) -> Result<Option<PayableInvoice>, PortError> {
        Ok(None)
    }

    async fn settle(&self, _: &mut PgConnection, _: Uuid, _: Subject) -> Result<bool, SettleError> {
        Ok(true)
    }
}

#[tokio::test]
async fn default_wallet_part_is_refused_not_lost() {
    let db = TestDb::new(&[]).await;
    let mut conn = db.db().pool().acquire().await.unwrap();
    let part = Money::irr(1_000);
    assert!(
        WholeInvoices
            .record_wallet_part(&mut conn, Uuid::nil(), part)
            .await
            .is_err()
    );
}

#[test]
fn debug_of_a_staff_member_hides_the_name() {
    let member = StaffMember {
        id: Uuid::from_u128(7),
        name: "ops@example.com".into(),
    };
    let text = format!("{member:?}");
    assert!(text.contains(&member.id.to_string()), "{text}");
    assert!(!text.contains("ops"), "{text}");
}

#[test]
fn debug_of_an_operator_load_hides_the_name() {
    let load = ports::dashboard::OperatorLoad {
        staff_id: Uuid::from_u128(7),
        name: Some("ops@example.com".into()),
        active: 3,
        waiting: 2,
        breached: 1,
    };
    let text = format!("{load:?}");
    assert!(text.contains(&load.staff_id.to_string()), "{text}");
    assert!(!text.contains("ops"), "{text}");
}

#[tokio::test]
async fn default_exact_settlement_is_refused_not_settled() {
    let db = TestDb::new(&[]).await;
    let mut conn = db.db().pool().acquire().await.unwrap();
    let payment = Subject {
        kind: "payment".into(),
        id: Uuid::nil(),
    };
    let total = Money::irr(1_000);
    let answer = WholeInvoices
        .settle_exact(&mut conn, Uuid::nil(), Uuid::nil(), total, payment)
        .await;
    assert!(matches!(answer, Err(SettleError::Port(_))));
}

/// Counts the debits; every one moves the money under the same id.
struct PlainWallet(Mutex<Vec<Money>>);

#[async_trait]
impl WalletPort for PlainWallet {
    async fn balance(
        &self,
        _: &mut PgConnection,
        _: Uuid,
        currency: Currency,
    ) -> Result<Money, PortError> {
        Ok(Money::new(0, currency))
    }
    async fn debit(
        &self,
        _: &mut PgConnection,
        _: Uuid,
        amount: Money,
        _: Movement,
    ) -> Result<Uuid, WalletError> {
        if amount != Money::irr(100) {
            return Err(WalletError::Insufficient {
                balance: Money::irr(100),
            });
        }
        self.0.lock().unwrap().push(amount);
        Ok(Uuid::from_u128(5))
    }
    async fn credit(
        &self,
        _: &mut PgConnection,
        _: Uuid,
        _: Money,
        _: Movement,
    ) -> Result<Uuid, WalletError> {
        Ok(Uuid::nil())
    }
}

#[tokio::test]
async fn a_wallet_without_credit_support_never_lends() {
    let db = TestDb::new(&[]).await;
    let mut conn = db.db().pool().acquire().await.unwrap();
    let wallet = PlainWallet(Mutex::new(Vec::new()));
    let movement = || Movement {
        kind: "invoice_payment",
        subject: Subject {
            kind: "invoice".into(),
            id: Uuid::nil(),
        },
        actor: None,
        reason: None,
        idempotency_key: "invoice:1:wallet".into(),
    };
    let covered = wallet
        .debit_on_credit(&mut conn, Uuid::nil(), Money::irr(100), movement())
        .await;
    assert_eq!(covered.unwrap(), Uuid::from_u128(5));
    let short = wallet
        .debit_on_credit(&mut conn, Uuid::nil(), Money::irr(101), movement())
        .await;
    assert!(matches!(short, Err(WalletError::Insufficient { .. })));
    assert_eq!(*wallet.0.lock().unwrap(), [Money::irr(100)]);
}

#[tokio::test]
async fn default_locales_ask_for_every_user() {
    let db = TestDb::new(&[]).await;
    let mut conn = db.db().pool().acquire().await.unwrap();
    let ids = [Uuid::from_u128(1), Uuid::from_u128(2)];
    let locales = Directory.locales(&mut conn, &ids).await.unwrap();
    assert_eq!(locales, [(ids[0], None), (ids[1], None)]);
}

/// Knows one public file.
struct OneFile;

#[async_trait]
impl MediaLookupPort for OneFile {
    async fn attachable(
        &self,
        _: &mut PgConnection,
        _: Uuid,
        _: &str,
        _: &[Uuid],
    ) -> Result<Vec<Uuid>, PortError> {
        Ok(Vec::new())
    }
    async fn ready_of_purpose(
        &self,
        _: &mut PgConnection,
        _: &str,
        _: Uuid,
    ) -> Result<bool, PortError> {
        Ok(false)
    }
    async fn public_urls(
        &self,
        _: &mut PgConnection,
        ids: &[Uuid],
    ) -> Result<HashMap<Uuid, String>, PortError> {
        let known = ids.iter().filter(|id| id.as_u128() == 1);
        Ok(known
            .map(|id| (*id, "https://cdn.example.com/1.png".to_owned()))
            .collect())
    }
}

#[tokio::test]
async fn default_public_media_has_the_url_and_no_more() {
    let db = TestDb::new(&[]).await;
    let mut conn = db.db().pool().acquire().await.unwrap();
    let ids = [Uuid::from_u128(1), Uuid::from_u128(2)];
    let media = OneFile.public_media(&mut conn, &ids).await.unwrap();
    assert_eq!(media.len(), 1);
    let file = &media[&ids[0]];
    assert_eq!(file.url, "https://cdn.example.com/1.png");
    assert!(file.width.is_none() && file.height.is_none() && file.variants.is_empty());
}
