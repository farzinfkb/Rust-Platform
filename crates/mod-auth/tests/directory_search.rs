#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "a failed test should panic"
)]

//! `UserDirectoryPort::search_ids` against the real auth schema (staff order search).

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
    // Words in any order, and a dotted e-mail by any of its parts.
    assert_eq!(find("rez al").await, vec![ali]);
    assert_eq!(find("كريمي").await, vec![sara], "Arabic letters");
    // Nothing matches by accident; wildcards are literal.
    for n in ["zzz", "%", "_", "r_zaei", "a%i", "ezaei", "ali zzz", "a\0b"] {
        assert!(find(n).await.is_empty(), "{n}");
    }
    // Last digits that begin with a zero count as typed.
    let mut ends = Vec::new();
    for phone in [
        "+989127770012",
        "+989127770123",
        "+989127771123",
        "+989127770000",
    ] {
        ends.push(user(&db, None, &[("phone", phone)]).await);
    }
    for (needle, i) in [("0012", 0), ("012", 0), ("0123", 1), ("0000", 3)] {
        assert_eq!(find(needle).await, [ends[i]], "{needle}");
    }
    // The limit holds.
    let mut conn = db.db().pool().acquire().await.unwrap();
    let limited = UserDirectoryService
        .search_ids(&mut conn, "e", 1)
        .await
        .unwrap();
    assert_eq!(limited.len(), 1);
}

#[tokio::test]
async fn lists_and_erasure_can_use_their_indexes() {
    let db = source_roles::test_db().await;
    let mut tx = db.db().pool().begin().await.unwrap();
    kit_db::sqlx::query("SET LOCAL enable_seqscan = off")
        .execute(&mut *tx)
        .await
        .unwrap();
    for (sql, index) in [
        (
            "SELECT actor_id FROM auth.admin_audit WHERE actor_id > gen_random_uuid() ORDER BY actor_id LIMIT 1",
            "admin_audit_actor",
        ),
        (
            "SELECT id FROM auth.users u ORDER BY u.created_at DESC, u.id DESC LIMIT 20",
            "users_recent",
        ),
        (
            "DELETE FROM auth.google_logins WHERE user_id = '00000000-0000-0000-0000-000000000001'",
            "google_logins_user",
        ),
    ] {
        let plan: Vec<String> =
            kit_db::sqlx::query_scalar(kit_db::sqlx::AssertSqlSafe(format!("EXPLAIN {sql}")))
                .fetch_all(&mut *tx)
                .await
                .unwrap();
        let plan = plan.join("\n");
        assert!(plan.contains(index), "{index}:\n{plan}");
    }
}

#[tokio::test]
async fn pictures_of_accounts_are_held() {
    use ports::media::{MediaHolder, MediaReferencePort};
    let db = source_roles::test_db().await;
    let id = user(&db, None, &[]).await;
    user(&db, None, &[]).await;
    let (picture, other) = (kit_db::new_id(), kit_db::new_id());
    sqlx::query("UPDATE auth.users SET avatar_media_id = $2 WHERE id = $1")
        .bind(id)
        .bind(picture)
        .execute(db.db().pool())
        .await
        .unwrap();
    let mut conn = db.db().pool().acquire().await.unwrap();
    let held = UserDirectoryService
        .holders(&mut conn, &[picture, other])
        .await
        .unwrap();
    let expected = MediaHolder {
        media_id: picture,
        group: None,
    };
    assert_eq!(held, [expected]);
}

#[tokio::test]
async fn an_account_is_found_by_its_confirmed_address_only() {
    let db = source_roles::test_db().await;
    let ali = user(&db, None, &[("email", "ali@example.com")]).await;
    let open = user(
        &db,
        None,
        &[("email", "open@example.com"), ("google", "g-1")],
    )
    .await;
    sqlx::query(
        "UPDATE auth.identities SET verified_at = NULL WHERE user_id = $1 AND kind = 'email'",
    )
    .bind(open)
    .execute(db.db().pool())
    .await
    .unwrap();
    let mut conn = db.db().pool().acquire().await.unwrap();
    for (email, expected) in [
        ("ali@example.com", Some(ali)),
        ("open@example.com", None),
        ("g-1", None),
        ("ali@example.com\0", None),
    ] {
        let found = UserDirectoryService.find_by_email(&mut conn, email).await;
        assert_eq!(found.unwrap(), expected, "{email:?}");
    }
}
