//! Comments under posts.

use std::fmt;

use chrono::{DateTime, Utc};
use kit_db::{Uuid, new_id};
use kit_tenant::ScopeId;
use sqlx::{PgConnection, Postgres, QueryBuilder};

use crate::accounts::{MAX_EXTERNAL_ID, field};
use crate::apply::{Known, account, lock};
use crate::core::{
    Cursor, Direction, MAX_TEXT_CHARS, SortTime, address, comment_lock_key, name, sender_lock_key,
    start,
};
use crate::event::{Arrival, Change, CommentEvent, Participant};
use crate::queries::{Page, page_size};
use crate::{ConversationError, Conversations};

/// A comment, as it is read.
#[derive(Clone, sqlx::FromRow)]
#[non_exhaustive]
pub struct Comment {
    /// Its id.
    pub id: Uuid,
    /// The account whose post it stands under.
    pub account_id: Uuid,
    /// The channel of that account.
    pub channel: String,
    /// Its id on the platform.
    pub external_id: String,
    /// The first comment of its thread; `None` for that one itself.
    pub thread_id: Option<Uuid>,
    /// The id on the platform of the comment it answers.
    pub parent_external_id: Option<String>,
    /// The id of the post on the platform.
    pub external_post_id: String,
    /// The text of the post.
    pub post_text: Option<String>,
    /// The picture of the post.
    pub post_image_url: Option<String>,
    /// The address of the post.
    pub post_url: Option<String>,
    /// Who wrote it, or whom it answers when it is ours.
    pub contact_id: Uuid,
    /// From whom it is.
    pub direction: Direction,
    /// The name of its author then.
    pub author_name: Option<String>,
    /// Its words.
    pub text: String,
    /// The platform shows it to nobody else.
    pub hidden: bool,
    /// When we first answered in the thread.
    pub replied_at: Option<DateTime<Utc>>,
    /// When it was written.
    pub commented_at: DateTime<Utc>,
    /// How many comments its thread has below it, 1000 also for more; 0 for those.
    pub replies: i64,
}

impl Comment {
    /// It starts a thread, everybody sees it, and we have not answered.
    #[must_use]
    pub fn needs_reply(&self) -> bool {
        self.direction == Direction::In
            && self.thread_id.is_none()
            && !self.hidden
            && self.replied_at.is_none()
    }
}

/// Without names and texts.
impl fmt::Debug for Comment {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Comment")
            .field("id", &self.id)
            .field("direction", &self.direction)
            .field("commented_at", &self.commented_at)
            .finish_non_exhaustive()
    }
}

/// Which threads a list has.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum CommentFilter {
    /// All.
    #[default]
    All,
    /// Those that wait for an answer.
    NeedsReply,
    /// Those that are hidden.
    Hidden,
}

/// A comment and what stands under it.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct CommentThread {
    /// The first one.
    pub root: Comment,
    /// The latest ones below it, or with a cursor those before it; in a page the oldest comes first.
    pub replies: Page<Comment>,
}

macro_rules! comment_columns {
    () => {
        "SELECT c.id, c.account_id, a.channel, c.external_id, c.thread_id, c.parent_external_id,
                c.external_post_id, c.post_text, c.post_image_url, c.post_url, c.contact_id, c.direction,
                c.author_name, c.text, c.hidden, c.replied_at, c.commented_at,
                (SELECT count(*) FROM (SELECT FROM conversations.comments r WHERE r.thread_id = c.id LIMIT 1000) r)
                    AS replies
           FROM conversations.comments c
           JOIN conversations.channel_accounts a ON a.id = c.account_id "
    };
}

#[derive(sqlx::FromRow)]
struct Parent {
    id: Uuid,
    thread_id: Option<Uuid>,
    contact_id: Uuid,
    identity_id: Option<Uuid>,
}

impl Conversations {
    pub(crate) async fn apply_comment(
        &self,
        conn: &mut PgConnection,
        scope: ScopeId,
        event: &CommentEvent,
        arrival: Arrival,
    ) -> Result<Vec<Change>, ConversationError> {
        field("external_id", &event.external_id, MAX_EXTERNAL_ID)?;
        field("post", &event.post.external_id, MAX_EXTERNAL_ID)?;
        let Some(account) = account(conn, scope, &event.account).await? else {
            return Ok(Vec::new());
        };
        if !account.takes_in(arrival) {
            return Ok(Vec::new());
        }
        lock(conn, &comment_lock_key(account.id, &event.external_id)).await?;
        if find(conn, account.id, &event.external_id).await?.is_some() {
            return Ok(Vec::new());
        }
        let mut parent = None;
        if let Some(external_id) = &event.parent {
            field("parent", external_id, MAX_EXTERNAL_ID)?;
            let found = find(conn, account.id, external_id).await?;
            parent = Some(found.ok_or(ConversationError::NotReady("the comment"))?);
        }
        let (contact, identity) = match (&event.author, &parent) {
            (Some(author), _) => {
                let known = self.know(conn, scope, &account, author).await?;
                let Known { contact, identity } = known;
                (contact, Some(identity))
            }
            // Ours belongs to the person it answers. Without them it is no concern of an inbox.
            (None, None) => return Ok(Vec::new()),
            (None, Some(found)) => {
                let fresh = hold_author(conn, found).await?;
                let belongs = (fresh.contact_id, fresh.identity_id);
                parent = Some(fresh);
                belongs
            }
        };
        let at = account.plausible(event.at);
        let thread = parent.as_ref().map(|p| p.thread_id.unwrap_or(p.id));
        if let Some(thread) = thread {
            stay(conn, thread).await?;
        }
        let id = new_id();
        let author = event.author.as_ref();
        sqlx::query(
            "INSERT INTO conversations.comments
                    (id, scope_id, account_id, external_id, thread_id, parent_external_id, external_post_id,
                     post_text, post_image_url, post_url, contact_id, identity_id, direction, author_name,
                     text, commented_at)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16)",
        )
        .bind(id)
        .bind(scope.as_uuid())
        .bind(account.id)
        .bind(&event.external_id)
        .bind(thread)
        .bind(thread.and(event.parent.as_deref()))
        .bind(&event.post.external_id)
        .bind(event.post.text.as_deref().map(|text| start(text, MAX_TEXT_CHARS)))
        .bind(address(event.post.image_url.as_deref()))
        .bind(address(event.post.url.as_deref()))
        .bind(contact)
        .bind(identity)
        .bind(author.map_or(Direction::Out, |_| Direction::In))
        .bind(author.and_then(name_of))
        .bind(start(&event.text, MAX_TEXT_CHARS))
        .bind(at)
        .execute(&mut *conn)
        .await?;
        let mut changes = vec![Change::CommentCreated(id)];
        if author.is_some() {
            self.contacts
                .touch_activity(conn, scope, contact, at)
                .await?;
        }
        if let Some(thread) = thread {
            if author.is_none() {
                answered(conn, thread, at).await?;
            }
            changes.push(Change::CommentUpdated(thread));
        }
        Ok(changes)
    }

    /// The threads of a workspace, the newest first.
    ///
    /// # Errors
    ///
    /// A database error.
    pub async fn list_comments(
        &self,
        conn: &mut PgConnection,
        scope: ScopeId,
        filter: CommentFilter,
        cursor: Option<&Cursor>,
        limit: u32,
    ) -> Result<Page<Comment>, ConversationError> {
        let limit = page_size(limit);
        let mut query = QueryBuilder::<Postgres>::new(comment_columns!());
        query
            .push("WHERE c.direction = 'in' AND c.thread_id IS NULL AND c.scope_id = ")
            .push_bind(scope.as_uuid())
            // As the indexes have it.
            .push(match filter {
                CommentFilter::All => "",
                CommentFilter::NeedsReply => " AND NOT c.hidden AND c.replied_at IS NULL",
                CommentFilter::Hidden => " AND c.hidden",
            });
        page_of(conn, query, cursor, limit).await
    }

    /// A thread, by any of its comments, with a page of what stands under the first one.
    ///
    /// # Errors
    ///
    /// [`ConversationError::CommentNotFound`] or a database error.
    pub async fn comment_thread(
        &self,
        conn: &mut PgConnection,
        scope: ScopeId,
        comment: Uuid,
        cursor: Option<&Cursor>,
        limit: u32,
    ) -> Result<CommentThread, ConversationError> {
        let root: Comment = sqlx::query_as(concat!(
            comment_columns!(),
            "WHERE c.scope_id = $1 AND c.id = (SELECT COALESCE(thread_id, id) FROM conversations.comments
                                                WHERE id = $2 AND scope_id = $1)"
        ))
        .bind(scope.as_uuid())
        .bind(comment)
        .fetch_optional(&mut *conn)
        .await?
        .ok_or(ConversationError::CommentNotFound)?;
        let mut query = QueryBuilder::<Postgres>::new(comment_columns!());
        query.push("WHERE c.thread_id = ").push_bind(root.id);
        let mut replies = page_of(conn, query, cursor, page_size(limit)).await?;
        replies.items.reverse();
        Ok(CommentThread { root, replies })
    }

    /// Notes that the platform hides a comment, or shows it again. Telling the platform is up to the application.
    ///
    /// # Errors
    ///
    /// [`ConversationError::CommentNotFound`] or a database error.
    pub async fn set_comment_hidden(
        &self,
        conn: &mut PgConnection,
        scope: ScopeId,
        comment: Uuid,
        hidden: bool,
    ) -> Result<Vec<Change>, ConversationError> {
        let done = sqlx::query(
            "UPDATE conversations.comments SET hidden = $3 WHERE id = $1 AND scope_id = $2",
        )
        .bind(comment)
        .bind(scope.as_uuid())
        .bind(hidden)
        .execute(conn)
        .await?;
        if done.rows_affected() == 0 {
            return Err(ConversationError::CommentNotFound);
        }
        Ok(vec![Change::CommentUpdated(comment)])
    }
}

/// The comments that `query` finds, the newest first.
async fn page_of(
    conn: &mut PgConnection,
    mut query: QueryBuilder<Postgres>,
    cursor: Option<&Cursor>,
    limit: i64,
) -> Result<Page<Comment>, ConversationError> {
    if let Some(cursor) = cursor {
        query
            .push(" AND (c.commented_at, c.id) < (")
            .push_bind(cursor.at.as_sql().to_owned())
            .push("::timestamptz, ")
            .push_bind(cursor.id)
            .push(")");
    }
    query
        .push(" ORDER BY c.commented_at DESC, c.id DESC LIMIT ")
        .push_bind(limit + 1);
    let rows: Vec<Comment> = query.build_query_as().fetch_all(conn).await?;
    Ok(Page::cut(rows, limit, |row| Cursor {
        rank: None,
        at: SortTime::new(Some(row.commented_at)),
        id: row.id,
    }))
}

fn name_of(author: &Participant) -> Option<String> {
    name(author.name.as_deref()).or_else(|| name(author.username.as_deref()))
}

async fn find(
    conn: &mut PgConnection,
    account: Uuid,
    external_id: &str,
) -> Result<Option<Parent>, sqlx::Error> {
    sqlx::query_as(
        "SELECT id, thread_id, contact_id, identity_id FROM conversations.comments
          WHERE account_id = $1 AND external_id = $2",
    )
    .bind(account)
    .bind(external_id)
    .fetch_optional(conn)
    .await
}

/// The comment again, with its author locked: whoever moves the rows of a contact holds that lock, so an answer never
/// lands on the contact that a comment was just taken from.
async fn hold_author(
    conn: &mut PgConnection,
    comment: &Parent,
) -> Result<Parent, ConversationError> {
    let author: Option<(Uuid, String)> = sqlx::query_as(
        "SELECT account_id, external_id FROM conversations.identities WHERE id = $1",
    )
    .bind(comment.identity_id)
    .fetch_optional(&mut *conn)
    .await?;
    if let Some((account, external_id)) = author {
        lock(conn, &sender_lock_key(account, &external_id)).await?;
    }
    sqlx::query_as(
        "SELECT id, thread_id, contact_id, identity_id FROM conversations.comments WHERE id = $1",
    )
    .bind(comment.id)
    .fetch_optional(conn)
    .await?
    .ok_or(ConversationError::NotReady("the comment"))
}

/// Keeps the first comment of a thread from being deleted until the end of the transaction.
async fn stay(conn: &mut PgConnection, thread: Uuid) -> Result<(), ConversationError> {
    let found = sqlx::query("SELECT FROM conversations.comments WHERE id = $1 FOR KEY SHARE")
        .bind(thread)
        .fetch_optional(conn)
        .await?;
    found
        .map(|_| ())
        .ok_or(ConversationError::NotReady("the comment"))
}

async fn answered(
    conn: &mut PgConnection,
    thread: Uuid,
    at: DateTime<Utc>,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE conversations.comments SET replied_at = $2
          WHERE id = $1 AND (replied_at IS NULL OR replied_at > $2)",
    )
    .bind(thread)
    .bind(at)
    .execute(conn)
    .await?;
    Ok(())
}
