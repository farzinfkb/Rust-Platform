//! The contacts themselves: making, changing, finding and deleting them.

use std::fmt;

use chrono::{DateTime, Utc};
use kit_api::Cursor;
use kit_db::{Uuid, like, new_id};
use kit_tenant::ScopeId;
use serde_json::{Map, Value};
use sqlx::types::Json;
use sqlx::{PgConnection, Postgres, QueryBuilder};

use crate::core::{EmailSource, Fields, email_key, name_key, phone_digits};
use crate::{ContactError, Contacts};

/// Most rows of one page.
pub const MAX_PAGE: u32 = 100;
/// Most characters of a search that count.
const MAX_SEARCH_CHARS: usize = 200;
/// Most characters of a name.
pub const MAX_NAME_CHARS: usize = 300;
/// Most characters of a phone number.
const MAX_PHONE_CHARS: usize = 100;
/// Most characters of an e-mail address.
const MAX_EMAIL_CHARS: usize = 320;
/// Most bytes of the address of a picture.
const MAX_URL_BYTES: usize = 4096;
/// Most bytes of the fields of the application together, as JSON.
const MAX_EXTRA_BYTES: usize = 64 << 10;

/// A part of a list.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct Page<T> {
    /// The rows.
    pub items: Vec<T>,
    /// Where the next part begins, if there is one.
    pub next: Option<Cursor>,
}

impl<T> Page<T> {
    /// From rows of which one more than `limit` was asked for.
    pub(crate) fn cut(mut items: Vec<T>, limit: i64, cursor: impl FnOnce(&T) -> Cursor) -> Self {
        let limit = usize::try_from(limit).unwrap_or(usize::MAX);
        let more = items.len() > limit;
        items.truncate(limit);
        let next = items.last().filter(|_| more).map(cursor);
        Self { items, next }
    }
}

pub(crate) fn page_size(limit: u32) -> i64 {
    limit.clamp(1, MAX_PAGE).into()
}

/// A person that the workspace knows, over one channel or several.
#[derive(Clone, PartialEq, sqlx::FromRow)]
#[non_exhaustive]
pub struct Contact {
    /// Its id.
    pub id: Uuid,
    /// The name that is shown.
    pub display_name: String,
    /// Phone number as somebody typed it.
    pub phone: Option<String>,
    /// E-mail address as somebody typed it.
    pub email: Option<String>,
    /// Who wrote `email`; `None` when nobody knows.
    pub email_source: Option<EmailSource>,
    /// Where the picture is.
    pub avatar_url: Option<String>,
    /// Fields of the application, by [`ExtraField::key`](crate::core::ExtraField::key).
    #[sqlx(json)]
    pub extra: Map<String, Value>,
    /// Set for a contact that is never merged or split: the code of the error for whoever tries.
    pub protected_code: Option<String>,
    /// When something last happened with the contact.
    pub last_activity_at: Option<DateTime<Utc>>,
    /// When it was made.
    pub created_at: DateTime<Utc>,
    /// When it was last changed.
    pub updated_at: DateTime<Utc>,
}

/// Its id only: the rest is personal data.
impl fmt::Debug for Contact {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Contact({})", self.id)
    }
}

impl Contact {
    /// What a merge decides about.
    #[must_use]
    pub fn fields(&self) -> Fields {
        Fields {
            display_name: self.display_name.clone(),
            phone: self.phone.clone(),
            email: self.email.clone(),
            email_source: self.email_source,
            avatar_url: self.avatar_url.clone(),
            last_activity_at: self.last_activity_at,
            extra: self.extra.clone(),
        }
    }

    pub(crate) fn cursor(&self) -> Cursor {
        Cursor::after(self.last_activity_at.unwrap_or(self.created_at), self.id)
    }

    /// Fails for one that is never merged or split.
    pub(crate) fn unprotected(&self) -> Result<(), ContactError> {
        match &self.protected_code {
            Some(code) => Err(ContactError::Protected(code.clone())),
            None => Ok(()),
        }
    }
}

macro_rules! contact_columns {
    ($rest:literal) => {
        concat!(
            "SELECT c.id, c.display_name, c.phone, c.email, c.email_source, c.avatar_url, c.extra, c.protected_code,
                    c.last_activity_at, c.created_at, c.updated_at
               FROM contacts.contacts c ",
            $rest
        )
    };
}

/// What changes about a contact. `None` leaves a field as it is.
#[derive(Clone, Default)]
pub struct ContactPatch {
    /// The name.
    pub display_name: Option<String>,
    /// The phone number, or that there is none.
    pub phone: Option<Option<String>>,
    /// The e-mail address and who wrote it, or that there is none.
    pub email: Option<Option<(String, EmailSource)>>,
    /// The picture, or that there is none.
    pub avatar_url: Option<Option<String>>,
    /// Fields of the application. `null` takes a value away, and fields that are not named stay.
    pub extra: Map<String, Value>,
}

/// Which fields change. Their values are personal data.
impl fmt::Debug for ContactPatch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ContactPatch")
            .field("display_name", &self.display_name.is_some())
            .field("phone", &self.phone.is_some())
            .field("email", &self.email.is_some())
            .field("avatar_url", &self.avatar_url.is_some())
            .field("extra", &self.extra.len())
            .finish()
    }
}

/// Which contacts a list shows.
#[derive(Clone, Default)]
pub struct ContactFilter {
    /// Part of the name, the phone number or the e-mail address.
    pub search: Option<String>,
    /// Only those with this tag.
    pub tag: Option<Uuid>,
}

/// Without the search, which is often a name.
impl fmt::Debug for ContactFilter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ContactFilter")
            .field("search", &self.search.is_some())
            .field("tag", &self.tag)
            .finish()
    }
}

/// `text` without space around it. Fails for an empty one, a longer one and one that Postgres cannot store.
pub(crate) fn required(
    field: &'static str,
    text: &str,
    max: usize,
) -> Result<String, ContactError> {
    let text = text.trim();
    if text.is_empty() || text.chars().count() > max || text.contains('\0') {
        return Err(ContactError::InvalidField(field));
    }
    Ok(text.to_owned())
}

/// The same for a field that can be empty.
fn optional(
    field: &'static str,
    text: Option<&str>,
    max: usize,
) -> Result<Option<String>, ContactError> {
    text.filter(|text| !text.trim().is_empty())
        .map(|text| required(field, text, max))
        .transpose()
}

fn storable(value: &Value) -> bool {
    match value {
        Value::String(text) => !text.contains('\0'),
        Value::Array(items) => items.iter().all(storable),
        Value::Object(map) => map
            .iter()
            .all(|(key, value)| !key.contains('\0') && storable(value)),
        Value::Null | Value::Bool(_) | Value::Number(_) => true,
    }
}

impl Contacts {
    /// Makes a contact. The name is needed.
    ///
    /// # Errors
    ///
    /// - [`ContactError::InvalidField`]: a value that cannot be stored, or a field that the application did not name.
    /// - A database error.
    pub async fn create(
        &self,
        conn: &mut PgConnection,
        scope: ScopeId,
        new: &ContactPatch,
    ) -> Result<Contact, ContactError> {
        let mut fields = Fields::default();
        self.apply(&mut fields, new)?;
        if fields.display_name.is_empty() {
            return Err(ContactError::InvalidField("display_name"));
        }
        let id = new_id();
        insert(conn, scope, id, &fields, None).await?;
        self.match_later(conn, scope, &[id]).await?;
        self.get(conn, scope, id).await
    }

    /// Changes a contact.
    ///
    /// # Errors
    ///
    /// - [`ContactError::ContactNotFound`]: the workspace has none with this id.
    /// - [`ContactError::InvalidField`]: a value that cannot be stored, or a field that the application did not name.
    /// - A database error.
    pub async fn update(
        &self,
        conn: &mut PgConnection,
        scope: ScopeId,
        contact: Uuid,
        patch: &ContactPatch,
    ) -> Result<Contact, ContactError> {
        let found: Option<Contact> = sqlx::query_as(contact_columns!(
            "WHERE c.id = $1 AND c.scope_id = $2 FOR NO KEY UPDATE"
        ))
        .bind(contact)
        .bind(scope.as_uuid())
        .fetch_optional(&mut *conn)
        .await?;
        let before = found.ok_or(ContactError::ContactNotFound)?.fields();
        let mut fields = before.clone();
        self.apply(&mut fields, patch)?;
        write(conn, scope, contact, &fields).await?;
        let known_by = |fields: &Fields| {
            let Fields {
                display_name,
                phone,
                email,
                ..
            } = fields;
            (display_name.clone(), phone.clone(), email.clone())
        };
        if known_by(&before) != known_by(&fields) {
            self.match_later(conn, scope, &[contact]).await?;
        }
        self.get(conn, scope, contact).await
    }

    fn apply(&self, fields: &mut Fields, patch: &ContactPatch) -> Result<(), ContactError> {
        if let Some(name) = &patch.display_name {
            fields.display_name = required("display_name", name, MAX_NAME_CHARS)?;
        }
        if let Some(phone) = &patch.phone {
            fields.phone = optional("phone", phone.as_deref(), MAX_PHONE_CHARS)?;
        }
        if let Some(email) = &patch.email {
            let address = email.as_ref().map(|(address, _)| address.as_str());
            fields.email = optional("email", address, MAX_EMAIL_CHARS)?;
            let source = email.as_ref().map(|(_, source)| *source);
            fields.email_source = source.filter(|_| fields.email.is_some());
        }
        if let Some(url) = &patch.avatar_url {
            fields.avatar_url = optional("avatar_url", url.as_deref(), MAX_URL_BYTES)?;
            if fields
                .avatar_url
                .as_ref()
                .is_some_and(|url| url.len() > MAX_URL_BYTES)
            {
                return Err(ContactError::InvalidField("avatar_url"));
            }
        }
        let size = |fields: &Fields| Value::Object(fields.extra.clone()).to_string().len();
        let had = size(fields);
        for (key, value) in &patch.extra {
            if !self.extra.iter().any(|field| field.key() == key) || !storable(value) {
                return Err(ContactError::InvalidField("extra"));
            }
            if value.is_null() {
                fields.extra.remove(key);
            } else {
                fields.extra.insert(key.clone(), value.clone());
            }
        }
        // Two contacts that became one can have more together, and then only less is possible.
        if size(fields) > MAX_EXTRA_BYTES.max(had) {
            return Err(ContactError::InvalidField("extra"));
        }
        Ok(())
    }

    /// One contact.
    ///
    /// # Errors
    ///
    /// - [`ContactError::ContactNotFound`]: the workspace has none with this id.
    /// - A database error.
    pub async fn get(
        &self,
        conn: &mut PgConnection,
        scope: ScopeId,
        contact: Uuid,
    ) -> Result<Contact, ContactError> {
        let found = self.get_many(conn, scope, &[contact]).await?;
        found
            .into_iter()
            .next()
            .ok_or(ContactError::ContactNotFound)
    }

    /// Those of `contacts` that the workspace has, in no order, for lists of other things that name contacts.
    ///
    /// # Errors
    ///
    /// A database error.
    pub async fn get_many(
        &self,
        conn: &mut PgConnection,
        scope: ScopeId,
        contacts: &[Uuid],
    ) -> Result<Vec<Contact>, ContactError> {
        Ok(sqlx::query_as(contact_columns!(
            "WHERE c.id = ANY ($1) AND c.scope_id = $2"
        ))
        .bind(contacts)
        .bind(scope.as_uuid())
        .fetch_all(conn)
        .await?)
    }

    /// The contacts of a workspace, those with the latest activity first. `limit` is at most [`MAX_PAGE`].
    ///
    /// # Errors
    ///
    /// A database error.
    pub async fn list(
        &self,
        conn: &mut PgConnection,
        scope: ScopeId,
        filter: &ContactFilter,
        cursor: Option<&Cursor>,
        limit: u32,
    ) -> Result<Page<Contact>, ContactError> {
        let limit = page_size(limit);
        let mut query: QueryBuilder<Postgres> =
            QueryBuilder::new(contact_columns!("WHERE c.scope_id = "));
        query.push_bind(scope.as_uuid());
        if let Some(tag) = filter.tag {
            query.push(
                " AND EXISTS (SELECT FROM contacts.contact_tags t WHERE t.contact_id = c.id AND t.tag_id = ",
            );
            query.push_bind(tag).push(")");
        }
        if let Some(search) = &filter.search {
            push_search(&mut query, search);
        }
        if let Some(cursor) = cursor {
            query.push(" AND (c.sort_at, c.id) < (");
            query.push_bind(cursor.at).push(", ");
            query.push_bind(cursor.id).push(")");
        }
        query.push(" ORDER BY c.sort_at DESC, c.id DESC LIMIT ");
        query.push_bind(limit + 1);
        let rows = query.build_query_as().fetch_all(conn).await?;
        Ok(Page::cut(rows, limit, Contact::cursor))
    }

    /// Protects a contact from being merged and split, or with `None` no longer. `code` is what the error says to
    /// whoever tries, such as `staff_contact` for people of the team. No phone number leads to a protected contact.
    ///
    /// # Errors
    ///
    /// - [`ContactError::ContactNotFound`]: the workspace has none with this id.
    /// - [`ContactError::InvalidField`]: the code is not in `snake_case`, or longer than 60 characters.
    /// - A database error.
    pub async fn protect(
        &self,
        conn: &mut PgConnection,
        scope: ScopeId,
        contact: Uuid,
        code: Option<&str>,
    ) -> Result<(), ContactError> {
        let is_code = |code: &str| {
            code.len() <= 60
                && code.starts_with(|c: char| c.is_ascii_lowercase())
                && code
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
        };
        if !code.is_none_or(is_code) {
            return Err(ContactError::InvalidField("code"));
        }
        let done = sqlx::query(
            "UPDATE contacts.contacts SET protected_code = $3, updated_at = now() WHERE id = $1 AND scope_id = $2",
        )
        .bind(contact)
        .bind(scope.as_uuid())
        .bind(code)
        .execute(conn)
        .await?;
        if done.rows_affected() == 0 {
            return Err(ContactError::ContactNotFound);
        }
        Ok(())
    }

    /// Deletes a contact with its notes, its suggestions, its history and everything that the channels have of it. What
    /// other modules keep about it is for the application to delete, in the same transaction.
    ///
    /// Call it with no lock of a contact or a conversation held, as [`merge`](Self::merge).
    ///
    /// # Errors
    ///
    /// - [`ContactError::ContactNotFound`]: the workspace has none with this id.
    /// - [`ContactError::Changed`]: an identity joined at the same time. Try again.
    /// - Errors of the channels and of the database.
    pub async fn delete(
        &self,
        conn: &mut PgConnection,
        scope: ScopeId,
        contact: Uuid,
    ) -> Result<(), ContactError> {
        if let Some(channels) = &self.channels {
            channels.forget(conn, scope, contact).await?;
        }
        if hold(conn, scope, &[contact]).await?.is_empty() {
            return Err(ContactError::ContactNotFound);
        }
        // One that joined before the row was locked: nobody holds its sender, and to wait for it now could be a deadlock.
        if !self.identities(conn, scope, contact).await?.is_empty() {
            return Err(ContactError::Changed);
        }
        forget_history(conn, scope, contact).await?;
        // Before the notes, as a merge locks them.
        sqlx::query("DELETE FROM contacts.suggestions WHERE scope_id = $1 AND (contact_a_id = $2 OR contact_b_id = $2)")
            .bind(scope.as_uuid())
            .bind(contact)
            .execute(&mut *conn)
            .await?;
        // Once more: a merge of others that held one of the suggestions until now has written it into the history.
        forget_in_snapshots(conn, scope, &[contact]).await?;
        sqlx::query("DELETE FROM contacts.contacts WHERE id = $1")
            .bind(contact)
            .execute(conn)
            .await?;
        Ok(())
    }
}

/// Deletes the history of a contact, with what is known of those that were merged into it, and into them, and takes all of
/// them out of what the history of others keeps.
async fn forget_history(
    conn: &mut PgConnection,
    scope: ScopeId,
    contact: Uuid,
) -> Result<(), sqlx::Error> {
    let gone: Vec<Uuid> = sqlx::query_scalar(
        "WITH RECURSIVE gone (id) AS (
             SELECT $2::uuid
             UNION
             SELECT e.other_contact_id FROM gone JOIN contacts.events e ON e.contact_id = gone.id
              WHERE e.scope_id = $1 AND e.kind = 'merged' AND e.undone_at IS NULL)
         SELECT id FROM gone",
    )
    .bind(scope.as_uuid())
    .bind(contact)
    .fetch_all(&mut *conn)
    .await?;
    // All of it at once and by its ids, as others lock it.
    sqlx::query(
        "SELECT FROM contacts.events
          WHERE scope_id = $1 AND (contact_id = ANY ($2) OR other_contact_id = ANY ($2)
                                   OR (snapshot_names && $2 AND snapshot_names <> '{}'))
          ORDER BY id FOR UPDATE",
    )
    .bind(scope.as_uuid())
    .bind(&gone)
    .execute(&mut *conn)
    .await?;
    sqlx::query(
        "DELETE FROM contacts.events
          WHERE scope_id = $1 AND (contact_id = ANY ($2) OR other_contact_id = ANY ($2))",
    )
    .bind(scope.as_uuid())
    .bind(&gone)
    .execute(&mut *conn)
    .await?;
    forget_in_snapshots(conn, scope, &gone).await
}

/// Takes contacts out of the suggestions that the history of others keeps.
async fn forget_in_snapshots(
    conn: &mut PgConnection,
    scope: ScopeId,
    gone: &[Uuid],
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE contacts.events
            SET snapshot = jsonb_set(snapshot, '{dismissed,rows}', COALESCE(
                    (SELECT jsonb_agg(one) FROM jsonb_array_elements(snapshot #> '{dismissed,rows}') one
                      WHERE (one ->> 'contactAId')::uuid <> ALL ($2) AND (one ->> 'contactBId')::uuid <> ALL ($2)),
                    '[]')),
                snapshot_names = ARRAY(SELECT unnest(snapshot_names) EXCEPT SELECT unnest($2))
          WHERE scope_id = $1 AND snapshot_names && $2 AND snapshot_names <> '{}'",
    )
    .bind(scope.as_uuid())
    .bind(gone)
    .execute(conn)
    .await?;
    Ok(())
}

/// Compares the search with everything that has a trigram index.
fn push_search(query: &mut QueryBuilder<Postgres>, search: &str) {
    let text: String = search
        .trim()
        .chars()
        .filter(|c| *c != '\0')
        .take(MAX_SEARCH_CHARS)
        .collect();
    if text.is_empty() {
        return;
    }
    query
        .push(" AND (c.display_name ILIKE ")
        .push_bind(like::contains(&text));
    query
        .push(" OR c.email_key LIKE ")
        .push_bind(like::contains(&text.to_lowercase()));
    if let Some(key) = name_key(&text) {
        query
            .push(" OR c.name_key LIKE ")
            .push_bind(like::contains(&key));
        // A number is typed with a zero in front, or two, where the stored one has its country.
        let digits: String = key.chars().filter(char::is_ascii_digit).collect();
        let digits = digits.trim_start_matches('0');
        if digits.len() >= 3 && !key.chars().any(char::is_alphabetic) {
            query
                .push(" OR c.phone_digits LIKE ")
                .push_bind(like::contains(digits));
        }
    }
    query.push(")");
}

/// Locks these contacts in the order of their ids, and returns those that the workspace has.
pub(crate) async fn hold(
    conn: &mut PgConnection,
    scope: ScopeId,
    contacts: &[Uuid],
) -> Result<Vec<Contact>, sqlx::Error> {
    sqlx::query_as(contact_columns!(
        "WHERE c.id = ANY ($1) AND c.scope_id = $2 ORDER BY c.id FOR UPDATE"
    ))
    .bind(contacts)
    .bind(scope.as_uuid())
    .fetch_all(conn)
    .await
}

/// Keeps a contact from being deleted or merged away until the end of the transaction.
pub(crate) async fn stay(
    conn: &mut PgConnection,
    scope: ScopeId,
    contact: Uuid,
) -> Result<(), ContactError> {
    let found =
        sqlx::query("SELECT FROM contacts.contacts WHERE id = $1 AND scope_id = $2 FOR KEY SHARE")
            .bind(contact)
            .bind(scope.as_uuid())
            .fetch_optional(conn)
            .await?;
    found.map(|_| ()).ok_or(ContactError::ContactNotFound)
}

/// Stores a new contact. `created_at` is for one that comes back.
pub(crate) async fn insert(
    conn: &mut PgConnection,
    scope: ScopeId,
    id: Uuid,
    fields: &Fields,
    created_at: Option<DateTime<Utc>>,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO contacts.contacts
                (id, scope_id, display_name, phone, email, email_source, avatar_url, extra, last_activity_at, name_key,
                 phone_digits, email_key, created_at)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, COALESCE($13, now()))",
    )
    .bind(id)
    .bind(scope.as_uuid())
    .bind(&fields.display_name)
    .bind(&fields.phone)
    .bind(&fields.email)
    .bind(fields.email_source)
    .bind(&fields.avatar_url)
    .bind(Json(&fields.extra))
    .bind(fields.last_activity_at)
    .bind(name_key(&fields.display_name))
    .bind(fields.phone.as_deref().and_then(phone_digits))
    .bind(fields.email.as_deref().and_then(email_key))
    .bind(created_at)
    .execute(conn)
    .await?;
    Ok(())
}

/// Stores the fields of a contact that the caller holds.
pub(crate) async fn write(
    conn: &mut PgConnection,
    scope: ScopeId,
    id: Uuid,
    fields: &Fields,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE contacts.contacts
            SET display_name = $3, phone = $4, email = $5, email_source = $6, avatar_url = $7, extra = $8,
                last_activity_at = $9, name_key = $10, phone_digits = $11, email_key = $12, updated_at = now()
          WHERE id = $1 AND scope_id = $2",
    )
    .bind(id)
    .bind(scope.as_uuid())
    .bind(&fields.display_name)
    .bind(&fields.phone)
    .bind(&fields.email)
    .bind(fields.email_source)
    .bind(&fields.avatar_url)
    .bind(Json(&fields.extra))
    .bind(fields.last_activity_at)
    .bind(name_key(&fields.display_name))
    .bind(fields.phone.as_deref().and_then(phone_digits))
    .bind(fields.email.as_deref().and_then(email_key))
    .execute(conn)
    .await?;
    Ok(())
}
