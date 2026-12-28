//! `UserDirectoryPort`: read-only user facts for other modules (referral).

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use kit_db::Uuid;
use ports::PortError;
use ports::media::{MediaHolder, MediaReferencePort};
use ports::users::{StaffMember, UserDirectoryPort, UserSummary};

use crate::search::{MATCHES, PhoneNeedle};

/// Stateless: works inside the caller's connection.
#[derive(Clone, Default)]
pub struct UserDirectoryService;

/// Every account keeps its picture.
#[async_trait]
impl MediaReferencePort for UserDirectoryService {
    async fn holders(
        &self,
        conn: &mut kit_db::sqlx::PgConnection,
        media_ids: &[Uuid],
    ) -> Result<Vec<MediaHolder>, PortError> {
        let held: Vec<Uuid> = kit_db::sqlx::query_scalar(
            "SELECT avatar_media_id FROM auth.users WHERE avatar_media_id = ANY($1)",
        )
        .bind(media_ids)
        .fetch_all(conn)
        .await?;
        Ok(held
            .into_iter()
            .map(|media_id| MediaHolder {
                media_id,
                group: None,
            })
            .collect())
    }
}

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
        // No stored text has one, and Postgres refuses it as a parameter.
        if needle.contains('\0') {
            return Ok(Vec::new());
        }
        // A phone-like needle matches phone numbers only.
        let phone = PhoneNeedle::parse(needle);
        let ids: Vec<Uuid> = kit_db::sqlx::query_scalar(kit_db::sqlx::AssertSqlSafe(format!(
            "SELECT m.id FROM ({MATCHES}) m ORDER BY m.id LIMIT $5"
        )))
        .bind(phone.is_none().then_some(needle))
        .bind(phone.as_ref().and_then(|p| p.international.as_ref()))
        .bind(phone.as_ref().and_then(|p| p.national.as_ref()))
        .bind(phone.as_ref().and_then(|p| p.ending.as_ref()))
        .bind(limit)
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

    async fn find_by_email(
        &self,
        conn: &mut kit_db::sqlx::PgConnection,
        email: &str,
    ) -> Result<Option<Uuid>, PortError> {
        // No stored address has one, and Postgres refuses it as a parameter.
        if email.contains('\0') {
            return Ok(None);
        }
        let user: Option<Uuid> = kit_db::sqlx::query_scalar(
            "SELECT user_id FROM auth.identities
              WHERE kind = 'email' AND value = $1 AND verified_at IS NOT NULL",
        )
        .bind(email)
        .fetch_optional(&mut *conn)
        .await?;
        Ok(user)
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
        Ok(crate::account::is_staff(conn, user).await?)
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
