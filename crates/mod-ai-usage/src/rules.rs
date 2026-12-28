//! Rules that choose a model: "angry customers get the better one".

use std::collections::{BTreeSet, HashSet};
use std::sync::Arc;

use kit_db::{Uuid, is_unique_violation, new_id};
use kit_llm::core::ModelRoute;
use kit_rules::{Conditions, RuleSchema, facts_needed, match_key};
use kit_tenant::ScopeId;
use ports::llm_catalog::{ModelCatalogPort, ModelCheck, ModelNeed};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlx::{Connection as _, PgConnection};

use crate::{AiUsage, TaskSpec, UsageError};

/// Most rules of a workspace.
pub const MAX_MODEL_RULES: usize = 50;

/// Longest name of a rule, in characters.
pub const MAX_RULE_NAME: usize = 80;

/// Most models that a rule names for when its own does not answer.
pub const MAX_RULE_FALLBACKS: usize = 8;

/// What a rule says. Start with [`RuleDraft::new`] and set the rest.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct RuleDraft {
    /// Its name, one of a kind in the workspace.
    pub name: String,
    /// The tasks it is for, at least one.
    pub tasks: Vec<String>,
    /// When it applies, as the application's `RuleSchema` reads it. At least one condition with a value.
    pub conditions: Value,
    /// The route of the model.
    pub model: String,
    /// What to try when that does not answer. Empty: what the workspace has set.
    #[serde(default)]
    pub fallbacks: Vec<String>,
    /// Whether it is on.
    pub enabled: bool,
}

impl RuleDraft {
    /// One that is on, for these tasks, and has no fallbacks of its own.
    #[must_use]
    pub fn new(
        name: impl Into<String>,
        tasks: Vec<String>,
        conditions: Value,
        model: impl Into<String>,
    ) -> Self {
        Self {
            name: name.into(),
            tasks,
            conditions,
            model: model.into(),
            fallbacks: Vec::new(),
            enabled: true,
        }
    }
}

/// A rule as it is stored.
#[derive(Debug, Clone, PartialEq, Serialize, sqlx::FromRow)]
pub struct ModelRule {
    /// Its id.
    pub id: Uuid,
    /// Its name.
    pub name: String,
    /// The tasks it is for.
    pub tasks: Vec<String>,
    /// When it applies.
    pub conditions: Value,
    /// The route of the model.
    pub model: String,
    /// What to try when that does not answer.
    pub fallbacks: Vec<String>,
    /// Whether it is on.
    pub enabled: bool,
}

impl ModelRule {
    /// What it says, to change some of it.
    #[must_use]
    pub fn draft(self) -> RuleDraft {
        RuleDraft {
            name: self.name,
            tasks: self.tasks,
            conditions: self.conditions,
            model: self.model,
            fallbacks: self.fallbacks,
            enabled: self.enabled,
        }
    }
}

/// A [`RuleDraft`] that can be stored, by [`ModelRules::check`].
#[derive(Debug, Clone, PartialEq)]
pub struct CheckedRule(RuleDraft);

macro_rules! rule_columns {
    () => {
        "id, name, tasks, conditions, model, fallbacks, enabled"
    };
}

/// The rules of all workspaces. Cheap to clone.
#[derive(Debug, Clone)]
pub struct ModelRules {
    usage: AiUsage,
    schema: Arc<RuleSchema>,
}

/// The rules of a workspace that are on for one task, in their order.
#[derive(Debug, Clone)]
pub struct RuleSet {
    pub(crate) task: TaskSpec,
    pub(crate) schema: Arc<RuleSchema>,
    pub(crate) rules: Vec<(ModelRule, Conditions)>,
}

impl RuleSet {
    /// The facts that the rules ask for. The others need not be looked up.
    #[must_use]
    pub fn facts_needed(&self) -> BTreeSet<&'static str> {
        facts_needed(
            &self.schema,
            self.rules.iter().map(|(_, conditions)| conditions),
        )
    }
}

impl ModelRules {
    /// With the conditions that a rule can have.
    #[must_use]
    pub fn new(usage: AiUsage, schema: RuleSchema) -> Self {
        Self {
            usage,
            schema: Arc::new(schema),
        }
    }

    /// Reads the rules for a task. [`RuleSet::resolve`] then chooses the model.
    ///
    /// # Errors
    ///
    /// [`UsageError::InvalidField`] for a task that the application did not name, or a database error.
    pub async fn load(
        &self,
        conn: &mut PgConnection,
        scope: ScopeId,
        task: &str,
    ) -> Result<RuleSet, UsageError> {
        let task = self.usage.task(task);
        let task = task.ok_or(UsageError::InvalidField("task"))?;
        let rows: Vec<ModelRule> = sqlx::query_as(concat!(
            "SELECT ",
            rule_columns!(),
            " FROM ai_usage.model_rules WHERE scope_id = $1 AND enabled AND $2 = ANY (tasks)
               ORDER BY position LIMIT $3"
        ))
        .bind(scope.as_uuid())
        .bind(task.name)
        .bind(most())
        .fetch_all(conn)
        .await?;
        let read = rows.into_iter().filter_map(|rule| {
            match Conditions::parse(&self.schema, &rule.conditions) {
                Ok(conditions) => Some((rule, conditions)),
                Err(error) => {
                    tracing::warn!(rule = %rule.id, %error, "a rule for a model cannot be read and is left out");
                    None
                }
            }
        });
        Ok(RuleSet {
            task,
            schema: self.schema.clone(),
            rules: read.collect(),
        })
    }

    /// All rules of a workspace, in their order.
    ///
    /// # Errors
    ///
    /// A database error.
    pub async fn list(
        &self,
        conn: &mut PgConnection,
        scope: ScopeId,
    ) -> Result<Vec<ModelRule>, UsageError> {
        let rows = sqlx::query_as(concat!(
            "SELECT ",
            rule_columns!(),
            " FROM ai_usage.model_rules WHERE scope_id = $1 ORDER BY position LIMIT $2"
        ));
        Ok(rows
            .bind(scope.as_uuid())
            .bind(most())
            .fetch_all(conn)
            .await?)
    }

    /// One rule.
    ///
    /// # Errors
    ///
    /// [`UsageError::RuleNotFound`], or a database error.
    pub async fn get(
        &self,
        conn: &mut PgConnection,
        scope: ScopeId,
        id: Uuid,
    ) -> Result<ModelRule, UsageError> {
        let row = sqlx::query_as(concat!(
            "SELECT ",
            rule_columns!(),
            " FROM ai_usage.model_rules WHERE scope_id = $1 AND id = $2"
        ));
        let row = row
            .bind(scope.as_uuid())
            .bind(id)
            .fetch_optional(conn)
            .await?;
        row.ok_or(UsageError::RuleNotFound)
    }

    /// Whether a rule can be stored. The catalog may go over the network, so do this before a transaction.
    ///
    /// The catalog is asked only about what differs from `before`, the rule that is changed: one whose model has gone can
    /// still be renamed or switched off. While it does not answer, every model is taken. That a value of a condition
    /// exists, such as a tag, is for the application to check.
    ///
    /// # Errors
    ///
    /// [`UsageError::InvalidField`], [`UsageError::ModelUnknown`] or [`UsageError::ModelLacks`].
    pub async fn check(
        &self,
        catalog: &dyn ModelCatalogPort,
        mut draft: RuleDraft,
        before: Option<&ModelRule>,
    ) -> Result<CheckedRule, UsageError> {
        draft.name = draft.name.trim().to_owned();
        // A name of signs alone would be the same as every other such name.
        if draft.name.chars().count() > MAX_RULE_NAME
            || draft.name.chars().any(char::is_control)
            || match_key(&draft.name).is_empty()
        {
            return Err(UsageError::InvalidField("name"));
        }
        let needs = self.needs(&draft.tasks)?;
        let conditions = Conditions::parse(&self.schema, &draft.conditions);
        let conditions = conditions.ok().filter(|conditions| !conditions.is_empty());
        let conditions = conditions.ok_or(UsageError::InvalidField("conditions"))?;
        draft.conditions = conditions.to_json();
        if ModelRoute::parse(&draft.model).is_none() {
            return Err(UsageError::InvalidField("model"));
        }
        let mut seen = HashSet::from([draft.model.as_str()]);
        let mut fallbacks = draft.fallbacks.iter();
        let good = fallbacks.all(|route| ModelRoute::parse(route).is_some() && seen.insert(route));
        if draft.fallbacks.len() > MAX_RULE_FALLBACKS || !good {
            return Err(UsageError::InvalidField("fallbacks"));
        }
        let old = before.filter(|before| {
            let had = self.needs(&before.tasks).unwrap_or_default();
            needs.iter().all(|need| had.contains(need))
        });
        for route in std::iter::once(&draft.model).chain(&draft.fallbacks) {
            if old.is_some_and(|old| old.model == *route || old.fallbacks.contains(route)) {
                continue;
            }
            match catalog.check(route, &needs).await {
                ModelCheck::Ok | ModelCheck::Unreachable => {}
                ModelCheck::Unknown => return Err(UsageError::ModelUnknown(route.clone())),
                ModelCheck::Lacks(need) => {
                    let model = route.clone();
                    return Err(UsageError::ModelLacks { model, need });
                }
            }
        }
        Ok(CheckedRule(draft))
    }

    /// Adds a rule after all others.
    ///
    /// # Errors
    ///
    /// [`UsageError::RuleNameTaken`], [`UsageError::TooManyRules`], or a database error.
    pub async fn create(
        &self,
        conn: &mut PgConnection,
        scope: ScopeId,
        CheckedRule(new): &CheckedRule,
    ) -> Result<ModelRule, UsageError> {
        let mut tx = conn.begin().await?;
        lock(&mut tx, scope).await?;
        let (there, last): (i64, i32) = sqlx::query_as(
            "SELECT count(*), COALESCE(max(position), 0) FROM ai_usage.model_rules WHERE scope_id = $1",
        )
        .bind(scope.as_uuid())
        .fetch_one(&mut *tx)
        .await?;
        if there >= most() {
            return Err(UsageError::TooManyRules);
        }
        let row = sqlx::query_as(concat!(
            "INSERT INTO ai_usage.model_rules
                    (id, scope_id, name, name_key, tasks, conditions, model, fallbacks, enabled, position)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10) RETURNING ",
            rule_columns!()
        ))
        .bind(new_id())
        .bind(scope.as_uuid())
        .bind(&new.name)
        .bind(match_key(&new.name))
        .bind(&new.tasks)
        .bind(&new.conditions)
        .bind(&new.model)
        .bind(&new.fallbacks)
        .bind(new.enabled)
        .bind(last + 1)
        .fetch_one(&mut *tx)
        .await
        .map_err(taken)?;
        tx.commit().await?;
        Ok(row)
    }

    /// Changes a rule. Its place stays.
    ///
    /// # Errors
    ///
    /// [`UsageError::RuleNotFound`], [`UsageError::RuleNameTaken`], or a database error.
    pub async fn update(
        &self,
        conn: &mut PgConnection,
        scope: ScopeId,
        id: Uuid,
        CheckedRule(new): &CheckedRule,
    ) -> Result<ModelRule, UsageError> {
        let row = sqlx::query_as(concat!(
            "UPDATE ai_usage.model_rules
                SET name = $3, name_key = $4, tasks = $5, conditions = $6, model = $7, fallbacks = $8, enabled = $9,
                    updated_at = now()
              WHERE scope_id = $1 AND id = $2 RETURNING ",
            rule_columns!()
        ))
        .bind(scope.as_uuid())
        .bind(id)
        .bind(&new.name)
        .bind(match_key(&new.name))
        .bind(&new.tasks)
        .bind(&new.conditions)
        .bind(&new.model)
        .bind(&new.fallbacks)
        .bind(new.enabled)
        .fetch_optional(conn)
        .await
        .map_err(taken)?;
        row.ok_or(UsageError::RuleNotFound)
    }

    /// Deletes a rule.
    ///
    /// # Errors
    ///
    /// [`UsageError::RuleNotFound`], or a database error.
    pub async fn delete(
        &self,
        conn: &mut PgConnection,
        scope: ScopeId,
        id: Uuid,
    ) -> Result<(), UsageError> {
        let gone = sqlx::query("DELETE FROM ai_usage.model_rules WHERE scope_id = $1 AND id = $2")
            .bind(scope.as_uuid())
            .bind(id)
            .execute(conn)
            .await?;
        if gone.rows_affected() == 0 {
            return Err(UsageError::RuleNotFound);
        }
        Ok(())
    }

    /// Puts the rules in another order. `ids` has every rule of the workspace once.
    ///
    /// # Errors
    ///
    /// [`UsageError::OrderMismatch`], or a database error.
    pub async fn reorder(
        &self,
        conn: &mut PgConnection,
        scope: ScopeId,
        ids: &[Uuid],
    ) -> Result<(), UsageError> {
        let all: HashSet<_> = ids.iter().collect();
        if all.len() != ids.len() || ids.len() > MAX_MODEL_RULES {
            return Err(UsageError::OrderMismatch);
        }
        let mut tx = conn.begin().await?;
        lock(&mut tx, scope).await?;
        let there: i64 =
            sqlx::query_scalar("SELECT count(*) FROM ai_usage.model_rules WHERE scope_id = $1")
                .bind(scope.as_uuid())
                .fetch_one(&mut *tx)
                .await?;
        let moved = sqlx::query(
            "UPDATE ai_usage.model_rules r SET position = o.n
               FROM unnest($2::uuid[]) WITH ORDINALITY AS o (id, n)
              WHERE r.scope_id = $1 AND r.id = o.id",
        )
        .bind(scope.as_uuid())
        .bind(ids)
        .execute(&mut *tx)
        .await?;
        if moved.rows_affected() != ids.len() as u64 || there.unsigned_abs() != ids.len() as u64 {
            return Err(UsageError::OrderMismatch);
        }
        tx.commit().await?;
        Ok(())
    }

    /// What a model must be able to do for all of these tasks.
    fn needs(&self, tasks: &[String]) -> Result<Vec<ModelNeed>, UsageError> {
        let mut needs = Vec::new();
        let mut seen = HashSet::new();
        for name in tasks {
            let task = self.usage.task(name).filter(|_| seen.insert(name));
            let task = task.ok_or(UsageError::InvalidField("tasks"))?;
            needs.extend(task.need.filter(|need| !needs.contains(need)));
        }
        if tasks.is_empty() {
            return Err(UsageError::InvalidField("tasks"));
        }
        Ok(needs)
    }
}

fn most() -> i64 {
    MAX_MODEL_RULES as i64
}

fn taken(error: sqlx::Error) -> UsageError {
    if is_unique_violation(&error) {
        UsageError::RuleNameTaken
    } else {
        UsageError::Db(error)
    }
}

/// Adding and ordering, one at a time until the end of the transaction. Calls do not wait for it.
async fn lock(conn: &mut PgConnection, scope: ScopeId) -> Result<(), sqlx::Error> {
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended('ai_usage.rules:' || $1::text, 0))")
        .bind(scope.as_uuid())
        .execute(conn)
        .await?;
    Ok(())
}
