#![allow(clippy::unwrap_used, clippy::expect_used)]

//! `UserDirectoryPort::search_ids` against the real auth schema (staff order search, §81).

#[path = "support/source_roles.rs"]
mod source_roles;

use kit_db::{Uuid, sqlx, testing::TestDb};
use mod_auth::UserDirectoryService;
use ports::users::UserDirectoryPort;

async fn user(db: &TestDb, name: Option<&str>, identities: &[(&str, &str)]) -> Uuid {
    let id = kit_db::new_id();
    sqlx::query("INSERT INTO auth.users (id, display_name) VALUES ($1, $2)")
        .bind(id)
        .bind(name)
        .execute(db.db().pool())
        .await
        .unwrap();
    for (kind, value) in identities {
        sqlx::query(
            "INSERT INTO auth.identities (id, user_id, kind, value, verified_at)
             VALUES ($1, $2, $3, $4, now())",
        )
        .bind(kit_db::new_id())
        .bind(id)
        .bind(kind)
        .bind(value)
        .execute(db.db().pool())
        .await
        .unwrap();
    }
    id
}

async fn find_in(db: &TestDb, needle: &str) -> Vec<Uuid> {
    let mut conn = db.db().pool().acquire().await.unwrap();
    UserDirectoryService
        .search_ids(&mut conn, needle, 50)
        .await
        .unwrap()
}

#[tokio::test]
async fn search_matches_name_email_and_phone_in_any_notation_and_nothing_else() {
    let db = source_roles::test_db().await;
    let ali = user(
        &db,
        Some("Ali Rezaei"),
        &[("phone", "+989121234567"), ("email", "ali.r@example.com")],
    )
    .await;
    let sara = user(&db, Some("سارا کریمی"), &[("phone", "+989351112233")]).await;
    // A Telegram id that looks like a phone fragment must not match: only phone and e-mail count.
    let tg = user(&db, None, &[("telegram", "9121234567")]).await;
    let find = |needle: &'static str| find_in(&db, needle);

    assert_eq!(find("rezaei").await, vec![ali]);
    assert_eq!(find("REZAEI").await, vec![ali]);
    assert_eq!(find("کریمی").await, vec![sara]);
    assert_eq!(find("ali.r@example").await, vec![ali]);
    // Phones: local with a leading zero, international, with spaces, Persian digits.
    for p in [
        "09121234567",
        "+98 912 123 4567",
        "9121234567",
        "۰۹۱۲۱۲۳۴۵۶۷",
        "123-4567",
    ] {
        assert_eq!(find(p).await, vec![ali], "{p}");
    }
    assert_eq!(find("0935").await, vec![sara]);
    assert!(!find("9121234567").await.contains(&tg));
    // Nothing matches by accident; wildcards are literal.
    for n in ["zzz", "%", "_", "r_zaei", "a%i"] {
        assert!(find(n).await.is_empty(), "{n}");
    }
    // The limit holds.
    let mut conn = db.db().pool().acquire().await.unwrap();
    let limited = UserDirectoryService
        .search_ids(&mut conn, "e", 1)
        .await
        .unwrap();
    assert_eq!(limited.len(), 1);
}
