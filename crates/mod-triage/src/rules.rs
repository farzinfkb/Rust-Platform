//! Rules that set a priority: "a message with *refund* goes first".

use std::collections::HashSet;
use std::sync::Arc;

use chrono::{DateTime, Utc};
use kit_db::{Uuid, new_id};
use kit_rules::{Conditions, Facts, RuleSchema, first_match, match_key};
use kit_tenant::ScopeId;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlx::{Connection as _, PgConnection};

use crate::TriageError;
use crate::core::Priority;

/// Most rules of a workspace.
pub const MAX_PRIORITY_RULES: usize = 200;

/// Longest name of a rule, in characters.
pub const MAX_RULE_NAME: usize = 80;

/// What a rule says.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PriorityRuleDraft {
    /// Its name. People see it as the reason of a priority.
    pub name: String,
    /// The priority that it sets.
    pub priority: Priority,
    /// When it applies, as the application's `RuleSchema` reads it. At least one condition with a value.
    pub conditions: Value,
    /// Whether it is on.
    pub enabled: bool,
}

/// A rule as it is stored.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct PriorityRule {
    /// Its id.
    pub id: Uuid,
    /// What it says.
    #[serde(flatten)]
    pub draft: PriorityRuleDraft,
    /// When it was added.
    pub created_at: DateTime<Utc>,
    /// When its content last changed. Another place in the order is no change.
    pub updated_at: DateTime<Utc>,
}

impl sqlx::FromRow<'_, sqlx::postgres::PgRow> for PriorityRule {
    fn from_row(row: &sqlx::postgres::PgRow) -> Result<Self, sqlx::Error> {
        use sqlx::Row as _;
        let priority: String = row.try_get("priority")?;
        let priority = Priority::parse(&priority)
            .ok_or_else(|| sqlx::Error::Decode("an unknown priority".into()))?;
        Ok(Self {
            id: row.try_get("id")?,
            draft: PriorityRuleDraft {
                name: row.try_get("name")?,
                priority,
                conditions: row.try_get("conditions")?,
                enabled: row.try_get("enabled")?,
            },
            created_at: row.try_get("created_at")?,
            updated_at: row.try_get("updated_at")?,
        })
    }
}

macro_rules! rule_columns {
    () => {
        "id, name, priority, conditions, enabled, created_at, updated_at"
    };
}

/// The rules of all workspaces. Cheap to clone.
#[derive(Debug, Clone)]
pub struct PriorityRules {
    schema: Arc<RuleSchema>,
}

impl PriorityRules {
    /// With the conditions that a rule can have. They look at [`FACT_TEXTS`](crate::FACT_TEXTS),
    /// [`FACT_CATEGORY`](crate::FACT_CATEGORY) and what the application adds in `TriageView::facts`.
    #[must_use]
    pub fn new(schema: RuleSchema) -> Self {
        Self {
            schema: Arc::new(schema),
        }
    }

    /// The first rule that is on and matches.
    pub(crate) async fn find(
        &self,
        conn: &mut PgConnection,
        scope: ScopeId,
        facts: &Facts,
    ) -> Result<Option<PriorityRule>, sqlx::Error> {
        let rows = read(conn, scope, true).await?;
        let read = rows.into_iter().filter_map(|rule| {
            match Conditions::parse(&self.schema, &rule.draft.conditions) {
                Ok(conditions) => Some((rule, conditions)),
                Err(error) => {
                    tracing::warn!(rule = %rule.id, %error, "a rule for a priority cannot be read and is left out");
                    None
                }
            }
        });
        Ok(first_match(&self.schema, read, |rule| &rule.1, facts).map(|rule| rule.0))
    }

    /// All rules of a workspace, in their order. The first that matches decides.
    ///
    /// # Errors
    ///
    /// A database error.
    pub async fn list(
        &self,
        conn: &mut PgConnection,
        scope: ScopeId,
    ) -> Result<Vec<PriorityRule>, TriageError> {
        Ok(read(conn, scope, false).await?)
    }

    /// Adds a rule after all others. That a value of a condition exists, such as a tag, is for the application to check.
    ///
    /// # Errors
    ///
    /// [`TriageError::InvalidField`], [`TriageError::TooManyRules`], or a database error.
    pub async fn create(
        &self,
        conn: &mut PgConnection,
        scope: ScopeId,
        draft: PriorityRuleDraft,
    ) -> Result<PriorityRule, TriageError> {
        let new = self.checked(draft)?;
        let mut tx = conn.begin().await?;
        lock(&mut tx, scope).await?;
        let (there, last): (i64, i32) = sqlx::query_as(
            "SELECT count(*), COALESCE(max(position), 0) FROM triage.priority_rules WHERE scope_id = $1",
        )
        .bind(scope.as_uuid())
        .fetch_one(&mut *tx)
        .await?;
        if there >= most() {
            return Err(TriageError::TooManyRules);
        }
        let row = sqlx::query_as(concat!(
            "INSERT INTO triage.priority_rules (id, scope_id, name, priority, conditions, enabled, position)
             VALUES ($1, $2, $3, $4, $5, $6, $7) RETURNING ",
            rule_columns!()
        ))
        .bind(new_id())
        .bind(scope.as_uuid())
        .bind(&new.name)
        .bind(new.priority.as_str())
        .bind(&new.conditions)
        .bind(new.enabled)
        .bind(last + 1)
        .fetch_one(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(row)
    }

    /// Changes a rule. Its place stays.
    ///
    /// # Errors
    ///
    /// [`TriageError::InvalidField`], [`TriageError::RuleNotFound`], or a database error.
    pub async fn update(
        &self,
        conn: &mut PgConnection,
        scope: ScopeId,
        id: Uuid,
        draft: PriorityRuleDraft,
    ) -> Result<PriorityRule, TriageError> {
        let new = self.checked(draft)?;
        let row = sqlx::query_as(concat!(
            "UPDATE triage.priority_rules
                SET name = $3, priority = $4, conditions = $5, enabled = $6, updated_at = now()
              WHERE scope_id = $1 AND id = $2 RETURNING ",
            rule_columns!()
        ))
        .bind(scope.as_uuid())
        .bind(id)
        .bind(&new.name)
        .bind(new.priority.as_str())
        .bind(&new.conditions)
        .bind(new.enabled)
        .fetch_optional(conn)
        .await?;
        row.ok_or(TriageError::RuleNotFound)
    }

    /// Deletes a rule. What it has set stays until the conversation is read again.
    ///
    /// # Errors
    ///
    /// [`TriageError::RuleNotFound`], or a database error.
    pub async fn delete(
        &self,
        conn: &mut PgConnection,
        scope: ScopeId,
        id: Uuid,
    ) -> Result<(), TriageError> {
        let gone = sqlx::query("DELETE FROM triage.priority_rules WHERE scope_id = $1 AND id = $2")
            .bind(scope.as_uuid())
            .bind(id)
            .execute(conn)
            .await?;
        if gone.rows_affected() == 0 {
            return Err(TriageError::RuleNotFound);
        }
        Ok(())
    }

    /// Puts the rules in another order. `ids` has every rule of the workspace once.
    ///
    /// # Errors
    ///
    /// [`TriageError::OrderMismatch`], or a database error.
    pub async fn reorder(
        &self,
        conn: &mut PgConnection,
        scope: ScopeId,
        ids: &[Uuid],
    ) -> Result<(), TriageError> {
        let all: HashSet<_> = ids.iter().collect();
        if all.len() != ids.len() || ids.len() > MAX_PRIORITY_RULES {
            return Err(TriageError::OrderMismatch);
        }
        let mut tx = conn.begin().await?;
        lock(&mut tx, scope).await?;
        let there: i64 =
            sqlx::query_scalar("SELECT count(*) FROM triage.priority_rules WHERE scope_id = $1")
                .bind(scope.as_uuid())
                .fetch_one(&mut *tx)
                .await?;
        let moved = sqlx::query(
            "UPDATE triage.priority_rules r SET position = o.n
               FROM unnest($2::uuid[]) WITH ORDINALITY AS o (id, n)
              WHERE r.scope_id = $1 AND r.id = o.id",
        )
        .bind(scope.as_uuid())
        .bind(ids)
        .execute(&mut *tx)
        .await?;
        if moved.rows_affected() != ids.len() as u64 || there.unsigned_abs() != ids.len() as u64 {
            return Err(TriageError::OrderMismatch);
        }
        tx.commit().await?;
        Ok(())
    }

    fn checked(&self, mut draft: PriorityRuleDraft) -> Result<PriorityRuleDraft, TriageError> {
        draft.name = draft.name.trim().to_owned();
        let long = draft.name.chars().count() > MAX_RULE_NAME;
        if long || draft.name.contains('\0') || match_key(&draft.name).is_empty() {
            return Err(TriageError::InvalidField("name"));
        }
        let conditions = Conditions::parse(&self.schema, &draft.conditions);
        let conditions = conditions.ok().filter(|conditions| !conditions.is_empty());
        let conditions = conditions.ok_or(TriageError::InvalidField("conditions"))?;
        draft.conditions = conditions.to_json();
        Ok(draft)
    }
}

async fn read(
    conn: &mut PgConnection,
    scope: ScopeId,
    in_use: bool,
) -> Result<Vec<PriorityRule>, sqlx::Error> {
    let rows = sqlx::query_as(concat!(
        "SELECT ",
        rule_columns!(),
        " FROM triage.priority_rules WHERE scope_id = $1 AND (enabled OR NOT $2) ORDER BY position LIMIT $3"
    ));
    rows.bind(scope.as_uuid())
        .bind(in_use)
        .bind(most())
        .fetch_all(conn)
        .await
}

fn most() -> i64 {
    MAX_PRIORITY_RULES as i64
}

/// Adding and ordering, one at a time until the end of the transaction. Reading does not wait for it.
async fn lock(conn: &mut PgConnection, scope: ScopeId) -> Result<(), sqlx::Error> {
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended('triage.rules:' || $1::text, 0))")
        .bind(scope.as_uuid())
        .execute(conn)
        .await?;
    Ok(())
}
