//! Drafts that a model or a report made, for a person to accept.

use std::fmt;

use kit_db::{Uuid, new_id};
use kit_rules::match_key;
use kit_tenant::ScopeId;
use serde::{Deserialize, Serialize};
use sqlx::types::Json;
use sqlx::{Connection as _, PgConnection};

use crate::core::{FaqDraft, FaqItem, Playbook, PlaybookDraft};
use crate::entries::lock;
use crate::{Knowledge, KnowledgeError};

/// Most suggestions of a workspace that wait. A model writes them, so without an end a customer could fill the list.
pub const MAX_OPEN: usize = 100;

/// How long one that was accepted or dismissed is not suggested again.
pub const DISMISSED_DAYS: i32 = 90;

/// What is suggested.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SuggestionDraft {
    /// A common question.
    Faq(FaqDraft),
    /// A playbook.
    Playbook(PlaybookDraft),
}

/// The kind alone: a suggestion can quote a customer.
impl fmt::Debug for SuggestionDraft {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "SuggestionDraft({})", self.key().0)
    }
}

impl SuggestionDraft {
    fn checked(self) -> Result<Self, KnowledgeError> {
        let checked = match self {
            Self::Faq(draft) => draft.checked().map(Self::Faq),
            Self::Playbook(draft) => draft.checked().map(Self::Playbook),
        };
        checked.map_err(KnowledgeError::InvalidField)
    }

    /// The kind, and the question or name as `match_key` sees it.
    fn key(&self) -> (&'static str, String) {
        match self {
            Self::Faq(draft) => ("faq", match_key(&draft.question)),
            Self::Playbook(draft) => ("playbook", match_key(&draft.name)),
        }
    }
}

/// What became of a suggestion.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Suggested {
    /// It waits for a person.
    New(Uuid),
    /// There is such an entry already, or it was suggested before.
    Known,
    /// Too many wait already.
    Full,
}

/// A suggestion that waits.
#[derive(Debug, Clone, PartialEq, Serialize, sqlx::FromRow)]
#[non_exhaustive]
pub struct OpenSuggestion {
    /// Its id.
    pub id: Uuid,
    /// What is suggested.
    #[sqlx(json)]
    pub draft: SuggestionDraft,
    /// What it was learned from.
    pub source_id: Option<Uuid>,
}

/// The entry that a suggestion became.
#[derive(Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Accepted {
    /// A common question.
    Faq(FaqItem),
    /// A playbook.
    Playbook(Playbook),
}

/// The kind and the id.
impl fmt::Debug for Accepted {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Faq(item) => f.debug_tuple("Faq").field(&item.id).finish(),
            Self::Playbook(playbook) => f.debug_tuple("Playbook").field(&playbook.id).finish(),
        }
    }
}

impl Knowledge {
    /// Suggests an entry. `source` is what it was learned from, such as a conversation.
    ///
    /// A source can be erased while a model reads it. In the transaction of this call first lock its row, with
    /// `FOR SHARE`, and see that it is still there: what is stored after [`Knowledge::forget_source`] stays.
    ///
    /// # Errors
    ///
    /// [`KnowledgeError::InvalidField`], or a database error.
    pub async fn suggest(
        &self,
        conn: &mut PgConnection,
        scope: ScopeId,
        draft: SuggestionDraft,
        source: Option<Uuid>,
    ) -> Result<Suggested, KnowledgeError> {
        let draft = draft.checked()?;
        let (kind, key) = draft.key();
        let mut tx = conn.begin().await?;
        lock(&mut tx, scope).await?;
        sqlx::query(
            "DELETE FROM knowledge.suggestions
              WHERE scope_id = $1 AND dismissed_at < now() - make_interval(days => $2)",
        )
        .bind(scope.as_uuid())
        .bind(DISMISSED_DAYS)
        .execute(&mut *tx)
        .await?;
        let (known, open): (bool, i64) = sqlx::query_as(
            "SELECT EXISTS (SELECT FROM knowledge.suggestions WHERE scope_id = $1 AND kind = $2 AND name_key = $3)
                    OR ($2 = 'faq' AND EXISTS (
                        SELECT FROM knowledge.faq_items WHERE scope_id = $1 AND question_key = $3))
                    OR ($2 = 'playbook' AND EXISTS (
                        SELECT FROM knowledge.playbooks WHERE scope_id = $1 AND name_key = $3)),
                    (SELECT count(*) FROM knowledge.suggestions WHERE scope_id = $1 AND dismissed_at IS NULL)",
        )
        .bind(scope.as_uuid())
        .bind(kind)
        .bind(&key)
        .fetch_one(&mut *tx)
        .await?;
        let answer = if known {
            Suggested::Known
        } else if open >= MAX_OPEN as i64 {
            Suggested::Full
        } else {
            let id = new_id();
            sqlx::query(
                "INSERT INTO knowledge.suggestions (id, scope_id, kind, name_key, draft, source_id)
                 VALUES ($1, $2, $3, $4, $5, $6)",
            )
            .bind(id)
            .bind(scope.as_uuid())
            .bind(kind)
            .bind(&key)
            .bind(Json(&draft))
            .bind(source)
            .execute(&mut *tx)
            .await?;
            Suggested::New(id)
        };
        tx.commit().await?;
        Ok(answer)
    }

    /// All suggestions that wait, the oldest first.
    ///
    /// # Errors
    ///
    /// A database error.
    pub async fn suggestions(
        &self,
        conn: &mut PgConnection,
        scope: ScopeId,
    ) -> Result<Vec<OpenSuggestion>, KnowledgeError> {
        let rows = sqlx::query_as(
            "SELECT id, draft, source_id FROM knowledge.suggestions
              WHERE scope_id = $1 AND dismissed_at IS NULL ORDER BY id LIMIT $2",
        );
        Ok(rows
            .bind(scope.as_uuid())
            .bind(MAX_OPEN as i64)
            .fetch_all(conn)
            .await?)
    }

    /// Makes an entry of a suggestion: `entry`, which is its draft or what a person made of it. The draft is not suggested
    /// again for [`DISMISSED_DAYS`], even if the entry says it in other words.
    ///
    /// # Errors
    ///
    /// [`KnowledgeError::NotFound`] when it does not wait any more, or an error of [`Knowledge::add_faq`] or
    /// [`Knowledge::add_playbook`]. It waits on then.
    pub async fn accept(
        &self,
        conn: &mut PgConnection,
        scope: ScopeId,
        id: Uuid,
        entry: SuggestionDraft,
    ) -> Result<Accepted, KnowledgeError> {
        let mut tx = conn.begin().await?;
        // In the order in which `suggest` takes its locks.
        lock(&mut tx, scope).await?;
        let gone = sqlx::query(
            "UPDATE knowledge.suggestions SET dismissed_at = now()
              WHERE scope_id = $1 AND id = $2 AND dismissed_at IS NULL",
        );
        let gone = gone.bind(scope.as_uuid()).bind(id);
        if gone.execute(&mut *tx).await?.rows_affected() == 0 {
            return Err(KnowledgeError::NotFound);
        }
        let accepted = match entry {
            SuggestionDraft::Faq(draft) => {
                Accepted::Faq(self.add_faq(&mut tx, scope, draft).await?)
            }
            SuggestionDraft::Playbook(draft) => {
                Accepted::Playbook(self.add_playbook(&mut tx, scope, draft).await?)
            }
        };
        tx.commit().await?;
        Ok(accepted)
    }

    /// Takes a suggestion off the list. The same is not suggested again for [`DISMISSED_DAYS`].
    ///
    /// # Errors
    ///
    /// [`KnowledgeError::NotFound`] when it does not wait any more, or a database error.
    pub async fn dismiss(
        &self,
        conn: &mut PgConnection,
        scope: ScopeId,
        id: Uuid,
    ) -> Result<(), KnowledgeError> {
        let done = sqlx::query(
            "UPDATE knowledge.suggestions SET dismissed_at = now()
              WHERE scope_id = $1 AND id = $2 AND dismissed_at IS NULL",
        );
        let done = done.bind(scope.as_uuid()).bind(id).execute(conn).await?;
        if done.rows_affected() == 0 {
            return Err(KnowledgeError::NotFound);
        }
        Ok(())
    }

    /// Deletes the suggestions that were learned from something that is erased, also those that were accepted or dismissed. The entries stay.
    ///
    /// # Errors
    ///
    /// A database error.
    pub async fn forget_source(
        &self,
        conn: &mut PgConnection,
        scope: ScopeId,
        source: Uuid,
    ) -> Result<(), KnowledgeError> {
        sqlx::query("DELETE FROM knowledge.suggestions WHERE scope_id = $1 AND source_id = $2")
            .bind(scope.as_uuid())
            .bind(source)
            .execute(conn)
            .await?;
        Ok(())
    }
}
