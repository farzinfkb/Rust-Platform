//! Common questions and playbooks in the database.

use std::collections::HashSet;

use kit_db::{Uuid, is_unique_violation, new_id};
use kit_rules::match_key;
use kit_tenant::ScopeId;
use sqlx::postgres::PgRow;
use sqlx::{Connection as _, FromRow, PgConnection, Row as _};

use crate::core::{FaqDraft, FaqItem, Playbook, PlaybookAction, PlaybookDraft};
use crate::{Knowledge, KnowledgeError};

/// Most common questions of a workspace. All that are on go into each prompt.
pub const MAX_FAQ: usize = 500;

/// Most playbooks of a workspace.
pub const MAX_PLAYBOOKS: usize = 200;

macro_rules! faq_columns {
    () => {
        "id, question, answer, keywords, enabled, created_at, updated_at"
    };
}

macro_rules! playbook_columns {
    () => {
        "id, name, applies, action, text, asset_ids, keywords, enabled, created_at, updated_at"
    };
}

impl FromRow<'_, PgRow> for FaqItem {
    fn from_row(row: &PgRow) -> Result<Self, sqlx::Error> {
        Ok(Self {
            id: row.try_get("id")?,
            draft: FaqDraft {
                question: row.try_get("question")?,
                answer: row.try_get("answer")?,
                keywords: row.try_get("keywords")?,
                enabled: row.try_get("enabled")?,
            },
            created_at: row.try_get("created_at")?,
            updated_at: row.try_get("updated_at")?,
        })
    }
}

impl FromRow<'_, PgRow> for Playbook {
    fn from_row(row: &PgRow) -> Result<Self, sqlx::Error> {
        let action: &str = row.try_get("action")?;
        let action = PlaybookAction::parse(action);
        Ok(Self {
            id: row.try_get("id")?,
            draft: PlaybookDraft {
                name: row.try_get("name")?,
                applies: row.try_get("applies")?,
                action: action.ok_or_else(|| sqlx::Error::Decode("unknown action".into()))?,
                text: row.try_get("text")?,
                asset_ids: row.try_get("asset_ids")?,
                keywords: row.try_get("keywords")?,
                enabled: row.try_get("enabled")?,
            },
            created_at: row.try_get("created_at")?,
            updated_at: row.try_get("updated_at")?,
        })
    }
}

/// The statements that both kinds of entries have alike.
struct List {
    count: &'static str,
    delete: &'static str,
    reorder: &'static str,
    most: usize,
}

macro_rules! list {
    ($table:literal, $most:expr) => {
        List {
            count: concat!(
                "SELECT count(*), COALESCE(max(position), 0) FROM knowledge.",
                $table,
                " WHERE scope_id = $1"
            ),
            delete: concat!(
                "DELETE FROM knowledge.",
                $table,
                " WHERE scope_id = $1 AND id = $2"
            ),
            reorder: concat!(
                "UPDATE knowledge.",
                $table,
                " t SET position = o.n FROM unnest($2::uuid[]) WITH ORDINALITY AS o (id, n)
                   WHERE t.scope_id = $1 AND t.id = o.id"
            ),
            most: $most,
        }
    };
}

const FAQ: List = list!("faq_items", MAX_FAQ);
const PLAYBOOKS: List = list!("playbooks", MAX_PLAYBOOKS);

impl List {
    async fn count(
        &self,
        conn: &mut PgConnection,
        scope: ScopeId,
    ) -> Result<(usize, i32), sqlx::Error> {
        let count = sqlx::query_as(self.count).bind(scope.as_uuid());
        let (there, last): (i64, i32) = count.fetch_one(conn).await?;
        Ok((usize::try_from(there).unwrap_or(usize::MAX), last))
    }

    /// The place of a new one, after all others.
    async fn end(&self, conn: &mut PgConnection, scope: ScopeId) -> Result<i32, KnowledgeError> {
        let (there, last) = self.count(conn, scope).await?;
        if there >= self.most {
            return Err(KnowledgeError::TooMany);
        }
        Ok(last + 1)
    }

    async fn delete(
        &self,
        conn: &mut PgConnection,
        scope: ScopeId,
        id: Uuid,
    ) -> Result<(), KnowledgeError> {
        let gone = sqlx::query(self.delete).bind(scope.as_uuid()).bind(id);
        if gone.execute(conn).await?.rows_affected() == 0 {
            return Err(KnowledgeError::NotFound);
        }
        Ok(())
    }

    async fn reorder(
        &self,
        conn: &mut PgConnection,
        scope: ScopeId,
        ids: &[Uuid],
    ) -> Result<(), KnowledgeError> {
        let all: HashSet<_> = ids.iter().collect();
        if all.len() != ids.len() || ids.len() > self.most {
            return Err(KnowledgeError::OrderMismatch);
        }
        let mut tx = conn.begin().await?;
        lock(&mut tx, scope).await?;
        let (there, _) = self.count(&mut tx, scope).await?;
        let moved = sqlx::query(self.reorder).bind(scope.as_uuid()).bind(ids);
        let moved = moved.execute(&mut *tx).await?.rows_affected();
        if moved != ids.len() as u64 || there != ids.len() {
            return Err(KnowledgeError::OrderMismatch);
        }
        tx.commit().await?;
        Ok(())
    }
}

fn invalid(field: &'static str) -> KnowledgeError {
    KnowledgeError::InvalidField(field)
}

fn taken(error: sqlx::Error) -> KnowledgeError {
    if is_unique_violation(&error) {
        KnowledgeError::NameTaken
    } else {
        KnowledgeError::Db(error)
    }
}

/// Adding, ordering and suggesting, one at a time until the end of the transaction. Those who read do not wait for it.
pub(crate) async fn lock(conn: &mut PgConnection, scope: ScopeId) -> Result<(), sqlx::Error> {
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended('knowledge:' || $1::text, 0))")
        .bind(scope.as_uuid())
        .execute(conn)
        .await?;
    Ok(())
}

impl Knowledge {
    /// All common questions of a workspace, in their order.
    ///
    /// # Errors
    ///
    /// A database error.
    pub async fn faq(
        &self,
        conn: &mut PgConnection,
        scope: ScopeId,
    ) -> Result<Vec<FaqItem>, KnowledgeError> {
        read_faq(conn, scope, false).await
    }

    /// Those that are on, for a prompt or for [`match_faq`](crate::core::match_faq).
    ///
    /// # Errors
    ///
    /// A database error.
    pub async fn faq_in_use(
        &self,
        conn: &mut PgConnection,
        scope: ScopeId,
    ) -> Result<Vec<FaqItem>, KnowledgeError> {
        read_faq(conn, scope, true).await
    }

    /// Adds a question after all others.
    ///
    /// # Errors
    ///
    /// [`KnowledgeError::InvalidField`], [`KnowledgeError::TooMany`], or a database error.
    pub async fn add_faq(
        &self,
        conn: &mut PgConnection,
        scope: ScopeId,
        draft: FaqDraft,
    ) -> Result<FaqItem, KnowledgeError> {
        let new = draft.checked().map_err(invalid)?;
        let mut tx = conn.begin().await?;
        lock(&mut tx, scope).await?;
        let position = FAQ.end(&mut tx, scope).await?;
        let row = sqlx::query_as(concat!(
            "INSERT INTO knowledge.faq_items
                    (id, scope_id, question, question_key, answer, keywords, enabled, position)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8) RETURNING ",
            faq_columns!()
        ))
        .bind(new_id())
        .bind(scope.as_uuid())
        .bind(&new.question)
        .bind(match_key(&new.question))
        .bind(&new.answer)
        .bind(&new.keywords)
        .bind(new.enabled)
        .bind(position)
        .fetch_one(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(row)
    }

    /// Changes a question. Its place stays.
    ///
    /// # Errors
    ///
    /// [`KnowledgeError::InvalidField`], [`KnowledgeError::NotFound`], or a database error.
    pub async fn change_faq(
        &self,
        conn: &mut PgConnection,
        scope: ScopeId,
        id: Uuid,
        draft: FaqDraft,
    ) -> Result<FaqItem, KnowledgeError> {
        let new = draft.checked().map_err(invalid)?;
        let row = sqlx::query_as(concat!(
            "UPDATE knowledge.faq_items
                SET question = $3, question_key = $4, answer = $5, keywords = $6, enabled = $7, updated_at = now()
              WHERE scope_id = $1 AND id = $2 RETURNING ",
            faq_columns!()
        ))
        .bind(scope.as_uuid())
        .bind(id)
        .bind(&new.question)
        .bind(match_key(&new.question))
        .bind(&new.answer)
        .bind(&new.keywords)
        .bind(new.enabled)
        .fetch_optional(conn)
        .await?;
        row.ok_or(KnowledgeError::NotFound)
    }

    /// Deletes a question.
    ///
    /// # Errors
    ///
    /// [`KnowledgeError::NotFound`], or a database error.
    pub async fn delete_faq(
        &self,
        conn: &mut PgConnection,
        scope: ScopeId,
        id: Uuid,
    ) -> Result<(), KnowledgeError> {
        FAQ.delete(conn, scope, id).await
    }

    /// Puts the questions in another order. `ids` has every one of the workspace once.
    ///
    /// # Errors
    ///
    /// [`KnowledgeError::OrderMismatch`], or a database error.
    pub async fn reorder_faq(
        &self,
        conn: &mut PgConnection,
        scope: ScopeId,
        ids: &[Uuid],
    ) -> Result<(), KnowledgeError> {
        FAQ.reorder(conn, scope, ids).await
    }

    /// All playbooks of a workspace, in their order.
    ///
    /// # Errors
    ///
    /// A database error.
    pub async fn playbooks(
        &self,
        conn: &mut PgConnection,
        scope: ScopeId,
    ) -> Result<Vec<Playbook>, KnowledgeError> {
        read_playbooks(conn, scope, false).await
    }

    /// Those that are on, for a prompt or for [`match_playbook`](crate::core::match_playbook), which takes the first.
    ///
    /// # Errors
    ///
    /// A database error.
    pub async fn playbooks_in_use(
        &self,
        conn: &mut PgConnection,
        scope: ScopeId,
    ) -> Result<Vec<Playbook>, KnowledgeError> {
        read_playbooks(conn, scope, true).await
    }

    /// The names of the playbooks that send a file. While there are any, the application does not delete it.
    ///
    /// Ask in the transaction that deletes the file, after locking its row with `FOR UPDATE`. A playbook that is being
    /// saved with it, whose [`AssetRefs::exist`](crate::AssetRefs::exist) holds `FOR SHARE`, is then not missed.
    ///
    /// # Errors
    ///
    /// A database error.
    pub async fn playbooks_with_asset(
        &self,
        conn: &mut PgConnection,
        scope: ScopeId,
        asset: Uuid,
    ) -> Result<Vec<String>, KnowledgeError> {
        let names = sqlx::query_scalar(
            "SELECT name FROM knowledge.playbooks WHERE scope_id = $1 AND $2 = ANY (asset_ids)
              ORDER BY position LIMIT $3",
        );
        Ok(names
            .bind(scope.as_uuid())
            .bind(asset)
            .bind(MAX_PLAYBOOKS as i64)
            .fetch_all(conn)
            .await?)
    }

    /// Adds a playbook after all others.
    ///
    /// # Errors
    ///
    /// [`KnowledgeError::InvalidField`], [`KnowledgeError::UnknownAsset`], [`KnowledgeError::NameTaken`],
    /// [`KnowledgeError::TooMany`], [`KnowledgeError::Assets`], or a database error.
    pub async fn add_playbook(
        &self,
        conn: &mut PgConnection,
        scope: ScopeId,
        draft: PlaybookDraft,
    ) -> Result<Playbook, KnowledgeError> {
        let new = draft.checked().map_err(invalid)?;
        let mut tx = conn.begin().await?;
        lock(&mut tx, scope).await?;
        let position = PLAYBOOKS.end(&mut tx, scope).await?;
        self.require_assets(&mut tx, scope, &new.asset_ids).await?;
        let row = sqlx::query_as(concat!(
            "INSERT INTO knowledge.playbooks
                    (id, scope_id, name, name_key, applies, action, text, asset_ids, keywords, enabled, position)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11) RETURNING ",
            playbook_columns!()
        ))
        .bind(new_id())
        .bind(scope.as_uuid())
        .bind(&new.name)
        .bind(match_key(&new.name))
        .bind(&new.applies)
        .bind(new.action.as_str())
        .bind(&new.text)
        .bind(&new.asset_ids)
        .bind(&new.keywords)
        .bind(new.enabled)
        .bind(position)
        .fetch_one(&mut *tx)
        .await
        .map_err(taken)?;
        tx.commit().await?;
        Ok(row)
    }

    /// Changes a playbook. Its place stays. Only files that it did not have before are looked up, so one whose file has gone
    /// can still be renamed or switched off.
    ///
    /// # Errors
    ///
    /// [`KnowledgeError::InvalidField`], [`KnowledgeError::NotFound`], [`KnowledgeError::UnknownAsset`],
    /// [`KnowledgeError::NameTaken`], [`KnowledgeError::Assets`], or a database error.
    pub async fn change_playbook(
        &self,
        conn: &mut PgConnection,
        scope: ScopeId,
        id: Uuid,
        draft: PlaybookDraft,
    ) -> Result<Playbook, KnowledgeError> {
        let new = draft.checked().map_err(invalid)?;
        let mut tx = conn.begin().await?;
        let had: Option<Vec<Uuid>> = sqlx::query_scalar(
            "SELECT asset_ids FROM knowledge.playbooks WHERE scope_id = $1 AND id = $2 FOR UPDATE",
        )
        .bind(scope.as_uuid())
        .bind(id)
        .fetch_optional(&mut *tx)
        .await?;
        let had = had.ok_or(KnowledgeError::NotFound)?;
        let added = new.asset_ids.iter().filter(|id| !had.contains(id));
        let added: Vec<Uuid> = added.copied().collect();
        self.require_assets(&mut tx, scope, &added).await?;
        let row = sqlx::query_as(concat!(
            "UPDATE knowledge.playbooks
                SET name = $3, name_key = $4, applies = $5, action = $6, text = $7, asset_ids = $8, keywords = $9,
                    enabled = $10, updated_at = now()
              WHERE scope_id = $1 AND id = $2 RETURNING ",
            playbook_columns!()
        ))
        .bind(scope.as_uuid())
        .bind(id)
        .bind(&new.name)
        .bind(match_key(&new.name))
        .bind(&new.applies)
        .bind(new.action.as_str())
        .bind(&new.text)
        .bind(&new.asset_ids)
        .bind(&new.keywords)
        .bind(new.enabled)
        .fetch_one(&mut *tx)
        .await
        .map_err(taken)?;
        tx.commit().await?;
        Ok(row)
    }

    /// Deletes a playbook.
    ///
    /// # Errors
    ///
    /// [`KnowledgeError::NotFound`], or a database error.
    pub async fn delete_playbook(
        &self,
        conn: &mut PgConnection,
        scope: ScopeId,
        id: Uuid,
    ) -> Result<(), KnowledgeError> {
        PLAYBOOKS.delete(conn, scope, id).await
    }

    /// Puts the playbooks in another order. `ids` has every one of the workspace once.
    ///
    /// # Errors
    ///
    /// [`KnowledgeError::OrderMismatch`], or a database error.
    pub async fn reorder_playbooks(
        &self,
        conn: &mut PgConnection,
        scope: ScopeId,
        ids: &[Uuid],
    ) -> Result<(), KnowledgeError> {
        PLAYBOOKS.reorder(conn, scope, ids).await
    }

    async fn require_assets(
        &self,
        conn: &mut PgConnection,
        scope: ScopeId,
        ids: &[Uuid],
    ) -> Result<(), KnowledgeError> {
        if ids.is_empty() {
            return Ok(());
        }
        let there = self.assets.exist(conn, scope, ids).await;
        if there.map_err(KnowledgeError::Assets)? {
            Ok(())
        } else {
            Err(KnowledgeError::UnknownAsset)
        }
    }
}

async fn read_faq(
    conn: &mut PgConnection,
    scope: ScopeId,
    in_use: bool,
) -> Result<Vec<FaqItem>, KnowledgeError> {
    let rows = sqlx::query_as(concat!(
        "SELECT ",
        faq_columns!(),
        " FROM knowledge.faq_items WHERE scope_id = $1 AND (enabled OR NOT $2) ORDER BY position LIMIT $3"
    ));
    Ok(rows
        .bind(scope.as_uuid())
        .bind(in_use)
        .bind(MAX_FAQ as i64)
        .fetch_all(conn)
        .await?)
}

async fn read_playbooks(
    conn: &mut PgConnection,
    scope: ScopeId,
    in_use: bool,
) -> Result<Vec<Playbook>, KnowledgeError> {
    let rows = sqlx::query_as(concat!(
        "SELECT ",
        playbook_columns!(),
        " FROM knowledge.playbooks WHERE scope_id = $1 AND (enabled OR NOT $2) ORDER BY position LIMIT $3"
    ));
    Ok(rows
        .bind(scope.as_uuid())
        .bind(in_use)
        .bind(MAX_PLAYBOOKS as i64)
        .fetch_all(conn)
        .await?)
}
