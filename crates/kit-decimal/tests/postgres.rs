//! `Decimal` against a real Postgres, whose `NUMERIC` is also the judge of its arithmetic.

#![allow(clippy::unwrap_used, reason = "a failed test should panic")]

use kit_db::sqlx::{self, PgPool, Row as _};
use kit_db::testing::TestDb;
use kit_decimal::{Decimal, Rounding};

fn d(text: &str) -> Decimal {
    text.parse().unwrap()
}

/// Numbers of all sizes: from one digit to 36, with 0 to 36 decimals. The same ones in every run.
fn numbers(seed: u64, how_many: usize) -> Vec<Decimal> {
    let mut state = seed;
    let mut next = move |below: u64| {
        // splitmix64
        state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = state;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        (z ^ (z >> 31)) % below
    };
    (0..how_many)
        .map(|_| {
            let digits = 1 + next(36);
            let mantissa = (0..digits).fold(0i128, |m, _| m * 10 + i128::from(next(10)));
            let sign = if next(2) == 0 { 1 } else { -1 };
            Decimal::new(sign * mantissa, next(37) as u32).unwrap()
        })
        .collect()
}

async fn read(pool: &PgPool, number: &str) -> Result<Decimal, sqlx::Error> {
    sqlx::query_scalar("SELECT $1::text::numeric")
        .bind(number)
        .fetch_one(pool)
        .await
}

#[tokio::test]
async fn numbers_come_back_as_they_went() {
    let test = TestDb::new(&[]).await;
    let pool = test.db().pool();
    let mut all = numbers(1, 2_000);
    all.extend(
        [
            "0",
            "1",
            "-1",
            "10000",
            "100000000",
            "0.0001",
            "0.00001",
            "0.1",
            "9999",
            "10000.0001",
            "-0.00010001",
        ]
        .map(d),
    );
    all.push(d(&"9".repeat(36)));
    all.push(-d(&format!("0.{}", "9".repeat(36))));
    all.push(d(&format!("1{}", "0".repeat(35))));
    // As an array and as text, so Postgres says what it understood.
    let rows = sqlx::query(
        "SELECT n, n::text AS t FROM unnest($1) WITH ORDINALITY AS u (n, i) ORDER BY i",
    )
    .bind(&all)
    .fetch_all(pool)
    .await
    .unwrap();
    assert_eq!(rows.len(), all.len());
    for (value, row) in all.iter().zip(rows) {
        assert_eq!(row.get::<Decimal, _>("n"), *value);
        assert_eq!(row.get::<String, _>("t"), value.to_string());
    }
    let back: Vec<Decimal> = sqlx::query_scalar("SELECT $1")
        .bind(&all)
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(back, all);
    // The simple protocol sends text.
    let row = sqlx::raw_sql("SELECT 1.50::numeric AS n")
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(row.get::<Decimal, _>("n"), d("1.5"));
    let none: Option<Decimal> = sqlx::query_scalar("SELECT $1")
        .bind(None::<Decimal>)
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(none, None);
}

#[tokio::test]
async fn what_does_not_fit_is_an_error() {
    let test = TestDb::new(&[]).await;
    let pool = test.db().pool();
    assert_eq!(read(pool, "1.500000").await.unwrap(), d("1.5"));
    assert_eq!(read(pool, "-0.000").await.unwrap(), Decimal::ZERO);
    for number in [
        "NaN".to_owned(),
        "Infinity".to_owned(),
        "-Infinity".to_owned(),
        "1".repeat(37),
        format!("0.{}1", "0".repeat(36)),
        "1e36".to_owned(),
        "1e400".to_owned(),
        "1e-400".to_owned(),
    ] {
        let read = read(pool, &number).await;
        assert!(
            matches!(read, Err(sqlx::Error::ColumnDecode { .. })),
            "{number}: {read:?}"
        );
    }
    let row = sqlx::raw_sql("SELECT 'NaN'::numeric AS n")
        .fetch_one(pool)
        .await
        .unwrap();
    assert!(row.try_get::<Decimal, _>("n").is_err());
    // Another type is refused and not turned into one.
    assert!(
        sqlx::query_scalar::<_, Decimal>("SELECT 1.5::float8")
            .fetch_one(pool)
            .await
            .is_err()
    );
}

/// What Postgres makes of the same numbers. What does not fit in a `Decimal` cannot be read, and has to be an error here
/// too.
#[tokio::test]
async fn arithmetic_agrees_with_postgres() {
    let test = TestDb::new(&[]).await;
    let pool = test.db().pool();
    let (a, b) = (numbers(2, 5_000), numbers(3, 5_000));
    // `div` cuts to a whole number, and the factors are exact: eight decimals.
    let rows = sqlx::query(
        "SELECT a + b AS sum, a - b AS difference, a * b AS product, sign(a - b)::int AS sign,
                div(a * 1e8, nullif(b, 0)) * 1e-8 AS down
           FROM unnest($1, $2) WITH ORDINALITY AS u (a, b, i) ORDER BY i",
    )
    .bind(&a)
    .bind(&b)
    .fetch_all(pool)
    .await
    .unwrap();
    let too_long = d(&format!("1{}", "0".repeat(28)));
    let mut fitted = [0; 4];
    for ((a, b), row) in a.into_iter().zip(b).zip(rows) {
        let ours = [
            ("sum", a.checked_add(b)),
            ("difference", a.checked_sub(b)),
            ("product", a.checked_mul(b)),
            ("down", a.checked_div(b, 8, Rounding::Down)),
        ];
        for (i, (name, ours)) in ours.into_iter().enumerate() {
            if b.is_zero() && name == "down" {
                continue;
            }
            let theirs = row.try_get::<Decimal, _>(name).ok();
            // With eight decimals that go on, what has 29 digits before the point is refused, also when the last is zero.
            if name == "down" && ours.is_err() {
                assert!(theirs.is_none_or(|q| q.abs() >= too_long), "{a} / {b}");
                continue;
            }
            assert_eq!(ours.ok(), theirs, "{name} of {a} and {b}");
            fitted[i] += usize::from(theirs.is_some_and(|n| !n.is_zero()));
        }
        assert_eq!(a.cmp(&b) as i32, row.get::<i32, _>("sign"), "{a} and {b}");
    }
    // Enough of each fitted for this to say something.
    assert!(fitted.iter().all(|n| *n > 500), "{fitted:?}");
}

#[tokio::test]
async fn postgres_rounds_a_column_with_fewer_decimals_like_half_up() {
    let test = TestDb::new(&[]).await;
    let all = numbers(4, 2_000);
    let rounded: Vec<Decimal> = sqlx::query_scalar(
        "SELECT n::numeric(72, 3) FROM unnest($1) WITH ORDINALITY AS u (n, i) ORDER BY i",
    )
    .bind(&all)
    .fetch_all(test.db().pool())
    .await
    .unwrap();
    for (value, rounded) in all.into_iter().zip(rounded) {
        assert_eq!(value.round(3, Rounding::HalfUp), rounded, "{value}");
    }
}
