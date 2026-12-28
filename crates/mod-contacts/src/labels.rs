//! Tags and notes.

use std::fmt;

use chrono::{DateTime, Utc};
use kit_api::Cursor;
use kit_db::{Uuid, is_unique_violation, new_id};
use kit_tenant::ScopeId;
use sqlx::PgConnection;

use crate::contact::{Page, page_size, required, stay};
use crate::{ContactError, Contacts};

/// Most tags that a workspace can have.
pub const MAX_TAGS: i64 = 500;
/// Most characters of the name of a tag.
const MAX_TAG_CHARS: usize = 50;
/// Most characters of a color.
const MAX_COLOR_CHARS: usize = 40;
/// Most characters of a note.
pub const MAX_NOTE_CHARS: usize = 10_000;

/// A word that groups contacts.
#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
#[non_exhaustive]
pub struct Tag {
    /// Its id.
    pub id: Uuid,
    /// Its name. No two tags of a workspace differ only in upper and lower case.
    pub name: String,
    /// How it is shown, in words that the application understands.
    pub color: String,
}

/// A tag and how many have it.
#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
#[non_exhaustive]
pub struct TagCount {
    /// The tag.
    #[sqlx(flatten)]
    pub tag: Tag,
    /// Contacts with it.
    pub contacts: i64,
}

/// A tag of one of several contacts.
#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
#[non_exhaustive]
pub struct ContactTag {
    /// The contact.
    pub contact_id: Uuid,
    /// The tag.
    #[sqlx(flatten)]
    pub tag: Tag,
}

/// What somebody of the team wrote about a contact.
#[derive(Clone, PartialEq, Eq, sqlx::FromRow)]
#[non_exhaustive]
pub struct Note {
    /// Its id.
    pub id: Uuid,
    /// The contact.
    pub contact_id: Uuid,
    /// Who wrote it; `None` when that was nobody of the team, or they are gone.
    pub user_id: Option<Uuid>,
    /// The words.
    pub body: String,
    /// When.
    pub created_at: DateTime<Utc>,
}

/// Without the words.
impl fmt::Debug for Note {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Note")
            .field("id", &self.id)
            .field("contact_id", &self.contact_id)
            .finish_non_exhaustive()
    }
}

/// A unique name that is taken is no fault.
fn name_taken(error: sqlx::Error) -> ContactError {
    if is_unique_violation(&error) {
        ContactError::NameTaken
    } else {
        error.into()
    }
}

impl Contacts {
    /// All tags of a workspace by name, with the number of contacts that have each.
    ///
    /// # Errors
    ///
    /// A database error.
    pub async fn tags(
        &self,
        conn: &mut PgConnection,
        scope: ScopeId,
    ) -> Result<Vec<TagCount>, ContactError> {
        Ok(sqlx::query_as(
            "SELECT t.id, t.name, t.color,
                    (SELECT count(*) FROM contacts.contact_tags c WHERE c.tag_id = t.id) AS contacts
               FROM contacts.tags t WHERE t.scope_id = $1 ORDER BY lower(t.name), t.id LIMIT $2",
        )
        .bind(scope.as_uuid())
        .bind(MAX_TAGS)
        .fetch_all(conn)
        .await?)
    }

    /// The tags of these contacts, by name.
    ///
    /// # Errors
    ///
    /// A database error.
    pub async fn tags_of(
        &self,
        conn: &mut PgConnection,
        scope: ScopeId,
        contacts: &[Uuid],
    ) -> Result<Vec<ContactTag>, ContactError> {
        Ok(sqlx::query_as(
            "SELECT c.contact_id, t.id, t.name, t.color
               FROM contacts.contact_tags c JOIN contacts.tags t ON t.id = c.tag_id
              WHERE c.contact_id = ANY ($1) AND c.scope_id = $2 ORDER BY lower(t.name), t.id",
        )
        .bind(contacts)
        .bind(scope.as_uuid())
        .fetch_all(conn)
        .await?)
    }

    /// Makes a tag.
    ///
    /// # Errors
    ///
    /// - [`ContactError::InvalidField`]: the name or the color is empty or too long, or the workspace has
    ///   [`MAX_TAGS`] already (`tags`).
    /// - [`ContactError::NameTaken`]: another one has this name.
    /// - A database error.
    pub async fn create_tag(
        &self,
        conn: &mut PgConnection,
        scope: ScopeId,
        name: &str,
        color: &str,
    ) -> Result<Tag, ContactError> {
        let tag = Tag {
            id: new_id(),
            name: required("name", name, MAX_TAG_CHARS)?,
            color: required("color", color, MAX_COLOR_CHARS)?,
        };
        let made = sqlx::query(
            "INSERT INTO contacts.tags (id, scope_id, name, color)
             SELECT $1, $2, $3, $4 WHERE (SELECT count(*) FROM contacts.tags WHERE scope_id = $2) < $5",
        )
        .bind(tag.id)
        .bind(scope.as_uuid())
        .bind(&tag.name)
        .bind(&tag.color)
        .bind(MAX_TAGS)
        .execute(conn)
        .await
        .map_err(name_taken)?;
        if made.rows_affected() == 0 {
            return Err(ContactError::InvalidField("tags"));
        }
        Ok(tag)
    }

    /// Changes the name or the color of a tag.
    ///
    /// # Errors
    ///
    /// - [`ContactError::TagNotFound`]: the workspace has none with this id.
    /// - [`ContactError::InvalidField`]: the name or the color is empty or too long.
    /// - [`ContactError::NameTaken`]: another one has this name.
    /// - A database error.
    pub async fn update_tag(
        &self,
        conn: &mut PgConnection,
        scope: ScopeId,
        tag: Uuid,
        name: Option<&str>,
        color: Option<&str>,
    ) -> Result<Tag, ContactError> {
        let name = name
            .map(|name| required("name", name, MAX_TAG_CHARS))
            .transpose()?;
        let color = color
            .map(|color| required("color", color, MAX_COLOR_CHARS))
            .transpose()?;
        sqlx::query_as(
            "UPDATE contacts.tags SET name = COALESCE($3, name), color = COALESCE($4, color)
              WHERE id = $1 AND scope_id = $2 RETURNING id, name, color",
        )
        .bind(tag)
        .bind(scope.as_uuid())
        .bind(name)
        .bind(color)
        .fetch_optional(conn)
        .await
        .map_err(name_taken)?
        .ok_or(ContactError::TagNotFound)
    }

    /// Deletes a tag, and takes it off everyone.
    ///
    /// # Errors
    ///
    /// - [`ContactError::TagNotFound`]: the workspace has none with this id.
    /// - A database error.
    pub async fn delete_tag(
        &self,
        conn: &mut PgConnection,
        scope: ScopeId,
        tag: Uuid,
    ) -> Result<(), ContactError> {
        let done = sqlx::query("DELETE FROM contacts.tags WHERE id = $1 AND scope_id = $2")
            .bind(tag)
            .bind(scope.as_uuid())
            .execute(conn)
            .await?;
        if done.rows_affected() == 0 {
            return Err(ContactError::TagNotFound);
        }
        Ok(())
    }

    /// Puts a tag on a contact, and returns whether it is new there.
    ///
    /// # Errors
    ///
    /// - [`ContactError::ContactNotFound`], [`ContactError::TagNotFound`]: the workspace has none with this id.
    /// - A database error.
    pub async fn add_tag(
        &self,
        conn: &mut PgConnection,
        scope: ScopeId,
        contact: Uuid,
        tag: Uuid,
    ) -> Result<bool, ContactError> {
        stay(conn, scope, contact).await?;
        let known =
            sqlx::query("SELECT FROM contacts.tags WHERE id = $1 AND scope_id = $2 FOR KEY SHARE")
                .bind(tag)
                .bind(scope.as_uuid())
                .fetch_optional(&mut *conn)
                .await?;
        if known.is_none() {
            return Err(ContactError::TagNotFound);
        }
        let done = sqlx::query(
            "INSERT INTO contacts.contact_tags (scope_id, contact_id, tag_id) VALUES ($1, $2, $3)
             ON CONFLICT DO NOTHING",
        )
        .bind(scope.as_uuid())
        .bind(contact)
        .bind(tag)
        .execute(conn)
        .await?;
        Ok(done.rows_affected() > 0)
    }

    /// Takes a tag off a contact, and returns whether it was there.
    ///
    /// # Errors
    ///
    /// - [`ContactError::ContactNotFound`]: the workspace has none with this id.
    /// - A database error.
    pub async fn remove_tag(
        &self,
        conn: &mut PgConnection,
        scope: ScopeId,
        contact: Uuid,
        tag: Uuid,
    ) -> Result<bool, ContactError> {
        stay(conn, scope, contact).await?;
        let done =
            sqlx::query("DELETE FROM contacts.contact_tags WHERE contact_id = $1 AND tag_id = $2")
                .bind(contact)
                .bind(tag)
                .execute(conn)
                .await?;
        Ok(done.rows_affected() > 0)
    }

    /// The notes about a contact, the newest first; none for a contact that the workspace does not have. `limit` is at
    /// most [`MAX_PAGE`](crate::MAX_PAGE).
    ///
    /// # Errors
    ///
    /// A database error.
    pub async fn notes(
        &self,
        conn: &mut PgConnection,
        scope: ScopeId,
        contact: Uuid,
        cursor: Option<&Cursor>,
        limit: u32,
    ) -> Result<Page<Note>, ContactError> {
        let limit = page_size(limit);
        let rows = sqlx::query_as(
            "SELECT id, contact_id, user_id, body, created_at FROM contacts.notes
              WHERE scope_id = $1 AND contact_id = $2
                AND ($3::timestamptz IS NULL OR (created_at, id) < ($3, $4))
              ORDER BY created_at DESC, id DESC LIMIT $5",
        )
        .bind(scope.as_uuid())
        .bind(contact)
        .bind(cursor.map(|cursor| cursor.at))
        .bind(cursor.map(|cursor| cursor.id))
        .bind(limit + 1)
        .fetch_all(conn)
        .await?;
        Ok(Page::cut(rows, limit, |note: &Note| {
            Cursor::after(note.created_at, note.id)
        }))
    }

    /// Writes a note about a contact.
    ///
    /// # Errors
    ///
    /// - [`ContactError::ContactNotFound`]: the workspace has none with this id.
    /// - [`ContactError::InvalidField`]: the note is empty or longer than [`MAX_NOTE_CHARS`].
    /// - A database error.
    pub async fn add_note(
        &self,
        conn: &mut PgConnection,
        scope: ScopeId,
        contact: Uuid,
        user: Option<Uuid>,
        body: &str,
    ) -> Result<Note, ContactError> {
        let body = required("body", body, MAX_NOTE_CHARS)?;
        stay(conn, scope, contact).await?;
        Ok(sqlx::query_as(
            "INSERT INTO contacts.notes (id, scope_id, contact_id, user_id, body) VALUES ($1, $2, $3, $4, $5)
             RETURNING id, contact_id, user_id, body, created_at",
        )
        .bind(new_id())
        .bind(scope.as_uuid())
        .bind(contact)
        .bind(user)
        .bind(body)
        .fetch_one(conn)
        .await?)
    }

    /// One note, for the check whether somebody may delete it.
    ///
    /// # Errors
    ///
    /// - [`ContactError::NoteNotFound`]: the workspace has none with this id.
    /// - A database error.
    pub async fn note(
        &self,
        conn: &mut PgConnection,
        scope: ScopeId,
        note: Uuid,
    ) -> Result<Note, ContactError> {
        sqlx::query_as(
            "SELECT id, contact_id, user_id, body, created_at FROM contacts.notes WHERE id = $1 AND scope_id = $2",
        )
        .bind(note)
        .bind(scope.as_uuid())
        .fetch_optional(conn)
        .await?
        .ok_or(ContactError::NoteNotFound)
    }

    /// Deletes a note.
    ///
    /// # Errors
    ///
    /// - [`ContactError::NoteNotFound`]: the workspace has none with this id.
    /// - A database error.
    pub async fn delete_note(
        &self,
        conn: &mut PgConnection,
        scope: ScopeId,
        note: Uuid,
    ) -> Result<(), ContactError> {
        let done = sqlx::query("DELETE FROM contacts.notes WHERE id = $1 AND scope_id = $2")
            .bind(note)
            .bind(scope.as_uuid())
            .execute(conn)
            .await?;
        if done.rows_affected() == 0 {
            return Err(ContactError::NoteNotFound);
        }
        Ok(())
    }
}
