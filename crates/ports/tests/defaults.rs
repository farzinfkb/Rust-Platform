#![allow(clippy::unwrap_used, clippy::expect_used)]

//! The default methods added to existing ports keep their promises for implementations that do
//! not override them.

use std::sync::Mutex;
use std::time::Duration;

use async_trait::async_trait;
use kit_db::{sqlx, testing::TestDb};
use ports::stock::{OutOfStock, OutOfStockAt, StockPort};
use ports::vouchers::{VoucherDiscount, VoucherLine, VoucherPort, VoucherRefusal};
use ports::{PgConnection, PortError, Uuid};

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
    ) -> Result<std::collections::HashMap<Uuid, i64>, PortError> {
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
