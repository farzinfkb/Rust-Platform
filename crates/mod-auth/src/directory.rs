//! `UserDirectoryPort`: read-only user facts for other modules (referral).

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use kit_db::Uuid;
use ports::PortError;
use ports::users::{StaffMember, UserDirectoryPort, UserSummary};

/// Stateless: works inside the caller's connection.
#[derive(Clone, Default)]
pub struct UserDirectoryService;

#[async_trait]
impl UserDirectoryPort for UserDirectoryService {
    async fn summaries(
        &self,
        conn: &mut kit_db::sqlx::PgConnection,
        ids: &[Uuid],
    ) -> Result<Vec<UserSummary>, PortError> {
        type Row = (
            Uuid,
            DateTime<Utc>,
            String,
            Option<String>,
            Option<String>,
            Option<String>,
        );
        let rows: Vec<Row> = kit_db::sqlx::query_as(
            "SELECT u.id, u.created_at, u.status,
                    (SELECT i.value FROM auth.identities i
                      WHERE i.user_id = u.id AND i.kind = 'phone' AND i.verified_at IS NOT NULL
                      ORDER BY i.created_at LIMIT 1),
                    u.display_name,
                    (SELECT i.value FROM auth.identities i
                      WHERE i.user_id = u.id AND i.kind = 'email' AND i.verified_at IS NOT NULL
                      ORDER BY i.created_at LIMIT 1)
               FROM auth.users u WHERE u.id = ANY($1)",
        )
        .bind(ids)
        .fetch_all(&mut *conn)
        .await?;
        Ok(rows
            .into_iter()
            .map(
                |(id, created_at, status, verified_phone, display_name, verified_email)| {
                    UserSummary {
                        id,
                        created_at,
                        status,
                        verified_phone,
                        display_name,
                        verified_email,
                    }
                },
            )
            .collect())
    }

    async fn lock_status(
        &self,
        conn: &mut kit_db::sqlx::PgConnection,
        user: Uuid,
    ) -> Result<Option<String>, PortError> {
        let row: Option<(String,)> =
            kit_db::sqlx::query_as("SELECT status FROM auth.users WHERE id = $1 FOR SHARE")
                .bind(user)
                .fetch_optional(&mut *conn)
                .await?;
        Ok(row.map(|r| r.0))
    }

    async fn search_ids(
        &self,
        conn: &mut kit_db::sqlx::PgConnection,
        needle: &str,
        limit: i64,
    ) -> Result<Vec<Uuid>, PortError> {
        let (pattern, kinds): (String, &[&str]) = match phone_digits(needle) {
            Some(d) => (format!("%{d}%"), &["phone"]),
            None => (
                format!("%{}%", like_escape(needle.trim())),
                &["email", "phone"],
            ),
        };
        // A phone-like needle matches phone numbers only; any other needle also matches names.
        let by_name = kinds.len() > 1;
        let ids: Vec<Uuid> = kit_db::sqlx::query_scalar(
            "SELECT u.id FROM auth.users u
              WHERE ($3 AND u.display_name ILIKE $1 ESCAPE '\\')
                 OR EXISTS (SELECT 1 FROM auth.identities i
                             WHERE i.user_id = u.id AND i.kind = ANY($4)
                               AND i.value ILIKE $1 ESCAPE '\\')
              ORDER BY u.id LIMIT $2",
        )
        .bind(pattern)
        .bind(limit)
        .bind(by_name)
        .bind(kinds)
        .fetch_all(&mut *conn)
        .await?;
        Ok(ids)
    }

    async fn has_telegram(
        &self,
        conn: &mut kit_db::sqlx::PgConnection,
        user: Uuid,
    ) -> Result<bool, PortError> {
        let found: Option<(i32,)> = kit_db::sqlx::query_as(
            "SELECT 1 FROM auth.identities
             WHERE user_id = $1 AND kind = 'telegram' AND verified_at IS NOT NULL LIMIT 1",
        )
        .bind(user)
        .fetch_optional(&mut *conn)
        .await?;
        Ok(found.is_some())
    }

    async fn telegram_user_id(
        &self,
        conn: &mut kit_db::sqlx::PgConnection,
        user: Uuid,
    ) -> Result<Option<i64>, PortError> {
        let value: Option<(String,)> = kit_db::sqlx::query_as(
            "SELECT value FROM auth.identities
             WHERE user_id = $1 AND kind = 'telegram' AND verified_at IS NOT NULL LIMIT 1",
        )
        .bind(user)
        .fetch_optional(&mut *conn)
        .await?;
        Ok(value.and_then(|v| v.0.parse().ok()))
    }

    async fn find_by_telegram(
        &self,
        conn: &mut kit_db::sqlx::PgConnection,
        telegram_user_id: i64,
    ) -> Result<Option<ports::users::TelegramOwner>, PortError> {
        let row: Option<(Uuid, String)> = kit_db::sqlx::query_as(
            "SELECT i.user_id, u.status FROM auth.identities i JOIN auth.users u ON u.id = i.user_id
             WHERE i.kind = 'telegram' AND i.value = $1 AND i.verified_at IS NOT NULL",
        )
        .bind(telegram_user_id.to_string())
        .fetch_optional(&mut *conn)
        .await?;
        Ok(row.map(|(user_id, status)| ports::users::TelegramOwner {
            user_id,
            active: status == "active",
        }))
    }

    async fn locale(
        &self,
        conn: &mut kit_db::sqlx::PgConnection,
        user: Uuid,
    ) -> Result<Option<String>, PortError> {
        let row: Option<(Option<String>,)> =
            kit_db::sqlx::query_as("SELECT locale FROM auth.users WHERE id = $1")
                .bind(user)
                .fetch_optional(&mut *conn)
                .await?;
        Ok(row.and_then(|r| r.0))
    }

    async fn locales(
        &self,
        conn: &mut kit_db::sqlx::PgConnection,
        ids: &[Uuid],
    ) -> Result<Vec<(Uuid, Option<String>)>, PortError> {
        let rows: Vec<(Uuid, Option<String>)> =
            kit_db::sqlx::query_as("SELECT id, locale FROM auth.users WHERE id = ANY($1)")
                .bind(ids)
                .fetch_all(&mut *conn)
                .await?;
        Ok(rows)
    }

    async fn has_staff_role(
        &self,
        conn: &mut kit_db::sqlx::PgConnection,
        user: Uuid,
    ) -> Result<bool, PortError> {
        let staff: bool = kit_db::sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM auth.user_roles ur JOIN auth.roles r ON r.id = ur.role_id
                             WHERE ur.user_id = $1 AND r.staff)
                 OR EXISTS (SELECT 1 FROM auth.staff_credentials sc WHERE sc.user_id = $1)",
        )
        .bind(user)
        .fetch_one(&mut *conn)
        .await?;
        Ok(staff)
    }

    async fn staff_with_permission(
        &self,
        conn: &mut kit_db::sqlx::PgConnection,
        permission: &str,
    ) -> Result<Vec<StaffMember>, PortError> {
        let rows: Vec<(Uuid, String)> = kit_db::sqlx::query_as(
            "SELECT u.id, COALESCE(NULLIF(btrim(u.display_name), ''), sc.email) AS name
               FROM auth.users u JOIN auth.staff_credentials sc ON sc.user_id = u.id
              WHERE u.status = 'active'
                AND EXISTS (SELECT 1 FROM auth.user_roles ur JOIN auth.roles r ON r.id = ur.role_id
                             WHERE ur.user_id = u.id AND r.staff
                               AND (r.all_perms OR $1 = ANY (r.perms)))
              ORDER BY name, u.id",
        )
        .bind(permission)
        .fetch_all(&mut *conn)
        .await?;
        Ok(rows
            .into_iter()
            .map(|(id, name)| StaffMember { id, name })
            .collect())
    }
}

/// `%`, `_` and `\` of a search term made literal (the queries say `ESCAPE '\\'`).
fn like_escape(t: &str) -> String {
    t.replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_")
}

/// The digits of a phone-like needle (digits, `+`, spaces, dashes; Persian and Arabic-Indic digits
/// accepted) without leading zeros, so `0912...` finds `+98912...`. `None` for any other text.
fn phone_digits(needle: &str) -> Option<String> {
    let mut out = String::new();
    for c in needle.trim().chars() {
        match c {
            '0'..='9' => out.push(c),
            '\u{6f0}'..='\u{6f9}' => out.push(char::from(b'0' + (c as u32 - 0x6f0) as u8)),
            '\u{660}'..='\u{669}' => out.push(char::from(b'0' + (c as u32 - 0x660) as u8)),
            '+' | ' ' | '-' => {}
            _ => return None,
        }
    }
    let t = out.trim_start_matches('0');
    (!t.is_empty()).then(|| t.to_owned())
}

#[cfg(test)]
mod tests {
    use super::{like_escape, phone_digits};

    #[test]
    fn phone_needles_lose_leading_zeros_and_accept_persian_digits() {
        assert_eq!(phone_digits("0912 123-4567").as_deref(), Some("9121234567"));
        assert_eq!(phone_digits("+98912").as_deref(), Some("98912"));
        assert_eq!(
            phone_digits("\u{6f0}\u{6f9}\u{6f1}\u{6f2}").as_deref(),
            Some("912")
        );
        assert_eq!(phone_digits("ali"), None);
        assert_eq!(phone_digits("a@b.c"), None);
        assert_eq!(phone_digits("000"), None);
    }

    #[test]
    fn like_wildcards_are_literal() {
        assert_eq!(like_escape("a%b_c\\d"), "a\\%b\\_c\\\\d");
    }
}
