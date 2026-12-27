//! Articles for another module in the same process, by translation group. The visibility rule is
//! the one of the public routes. These are part of the public API: hosts
//! and their modules call them.

use kit_db::Uuid;
use kit_db::sqlx::{self, AssertSqlSafe, FromRow};

use crate::Cms;
use crate::store::VISIBLE;

/// One article of a translation group, without its body.
#[derive(Debug, Clone, PartialEq, Eq, FromRow)]
pub struct ArticleHead {
    /// Shared by the translations of one entry.
    pub translation_group: Uuid,
    /// `fa`, `ar` or `en`.
    pub locale: String,
    /// Title.
    pub title: String,
    /// Short summary; may be empty.
    pub excerpt: String,
    /// Public right now. Never show an article that is not: it can be a draft.
    pub visible: bool,
}

/// A public article with its text (Markdown).
#[derive(Debug, Clone, PartialEq, Eq, FromRow)]
pub struct ArticleBody {
    /// Title.
    pub title: String,
    /// Text as Markdown.
    pub body: String,
}

impl Cms {
    /// The articles of these groups in every locale they exist in, by group and locale. Groups
    /// that hold no article are left out.
    ///
    /// # Errors
    ///
    /// A database error.
    pub async fn articles_in_groups(
        &self,
        groups: &[Uuid],
    ) -> Result<Vec<ArticleHead>, sqlx::Error> {
        sqlx::query_as(AssertSqlSafe(format!(
            "SELECT e.translation_group, e.locale, e.title, e.excerpt,
                    {VISIBLE} AS visible
               FROM cms.entries e
              WHERE e.kind = 'article' AND e.translation_group = ANY($1)
              ORDER BY e.translation_group, e.locale"
        )))
        .bind(groups)
        .fetch_all(self.db().pool())
        .await
    }

    /// The article of `group` in `locale`; `None` when there is none or it is not public.
    ///
    /// # Errors
    ///
    /// A database error.
    pub async fn public_article(
        &self,
        group: Uuid,
        locale: &str,
    ) -> Result<Option<ArticleBody>, sqlx::Error> {
        sqlx::query_as(AssertSqlSafe(format!(
            "SELECT e.title, e.body FROM cms.entries e
              WHERE e.kind = 'article' AND e.translation_group = $1 AND e.locale = $2 AND {VISIBLE}"
        )))
        .bind(group)
        .bind(locale)
        .fetch_optional(self.db().pool())
        .await
    }

    /// Whether the entry is public right now. For handlers of [`crate::PUBLISHED_EVENT`]: an event
    /// that waited for its time may be about an entry that was changed, put off or withdrawn since.
    ///
    /// # Errors
    ///
    /// A database error.
    pub async fn is_public(&self, entry_id: Uuid) -> Result<bool, sqlx::Error> {
        sqlx::query_scalar(AssertSqlSafe(format!(
            "SELECT EXISTS (SELECT 1 FROM cms.entries e WHERE e.id = $1 AND {VISIBLE})"
        )))
        .bind(entry_id)
        .fetch_one(self.db().pool())
        .await
    }
}
