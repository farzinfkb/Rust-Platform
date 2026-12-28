//! Deleting files that no record needs any more, without a race against a record that takes one.

use std::collections::{HashMap, HashSet};

use chrono::{DateTime, Utc};
use kit_db::{Uuid, new_id};
use sqlx::PgConnection;

use crate::purpose::MediaPurpose;
use crate::{FileError, Media};

/// Most files that one deletion or preview looks at.
pub const MAX_DELETION: usize = 5000;

/// A file to be deleted if nothing else needs it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Candidate {
    /// Id of the media row.
    pub id: Uuid,
    /// The records that may be left without the file, such as the conversation it is deleted from. With `None` any record
    /// keeps it. See [`ports::media::MediaHolder::group`].
    pub group: Option<Uuid>,
}

/// What a deletion did, or a preview would do.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct Unused {
    /// The files that are free to go.
    pub ids: Vec<Uuid>,
    /// Their size together.
    pub bytes: u64,
    /// How many candidates stay: a record holds them, they are too new, gone already, in a store that this host does not
    /// have, or beyond [`MAX_DELETION`].
    pub kept: usize,
}

/// What [`Media::preview_deletion`] found.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct DeletionPreview {
    /// For [`Media::take_preview`].
    pub token: Uuid,
    /// When the token ends, ten minutes from now.
    pub expires_at: DateTime<Utc>,
    /// What would be deleted now.
    pub unused: Unused,
}

impl<P: MediaPurpose> Media<P> {
    /// Keeps files for a record that is about to refer to them. Call it in the transaction that writes the record, before
    /// it: [`Media::delete_unused`] then either waits for the record and finds it, or has deleted the file already.
    ///
    /// It says nothing about who may use the files. If their ids come from a person, check owner and purpose too, for instance
    /// with [`ports::media::MediaLookupPort::attachable`] after this.
    ///
    /// # Errors
    /// [`FileError::Removed`] if one of the files is deleted, unknown or not complete; [`FileError::Database`].
    pub async fn claim(&self, conn: &mut PgConnection, ids: &[Uuid]) -> Result<(), FileError> {
        let wanted: HashSet<&Uuid> = ids.iter().collect();
        let found: Vec<Uuid> = sqlx::query_scalar(
            "SELECT id FROM media.media WHERE id = ANY($1) AND status = 'ready' ORDER BY id FOR SHARE",
        )
        .bind(ids)
        .fetch_all(conn)
        .await?;
        if found.len() < wanted.len() {
            return Err(FileError::Removed);
        }
        Ok(())
    }

    /// Deletes those of `candidates` that no record outside their own group holds, in the caller's transaction. They are gone
    /// for readers with the commit; jobs remove the files and give their bytes back to the quota. `by` is the person who
    /// deletes, `None` for the system.
    ///
    /// The records are asked through every [`Media::with_references`], after the files are locked. A file that nothing holds
    /// stays for ten minutes after its upload, since its record may still be on its way. That the person may delete these
    /// files is for the caller to check.
    ///
    /// The transaction must be `READ COMMITTED`, the default: a stricter one does not see records written meanwhile.
    ///
    /// # Errors
    /// [`FileError::NoReferences`] if the host has registered nothing to ask; [`FileError::Port`]; [`FileError::Database`].
    /// Roll back then.
    pub async fn delete_unused(
        &self,
        conn: &mut PgConnection,
        candidates: &[Candidate],
        by: Option<Uuid>,
    ) -> Result<Unused, FileError> {
        let unused = self.find_unused(conn, candidates, true).await?;
        if unused.ids.is_empty() {
            return Ok(unused);
        }
        sqlx::query(
            // The purge jobs get an hour before the clean-up takes over.
            "UPDATE media.media SET status = 'deleted', deleted_at = now(), deleted_by = $2,
                    purge_due_at = now() + interval '1 hour',
                    filename = CASE WHEN owner_erased THEN '' ELSE filename END
              WHERE id = ANY($1)",
        )
        .bind(&unused.ids)
        .bind(by)
        .execute(&mut *conn)
        .await?;
        let jobs: Vec<_> = unused
            .ids
            .iter()
            .map(|id| crate::core::purge_job(*id))
            .collect();
        kit_jobs::enqueue_many(conn, &jobs).await?;
        Ok(unused)
    }

    /// Tells what [`Media::delete_unused`] would delete and remembers it for `person`, who can confirm it for ten minutes with
    /// the token. A person has one preview at a time.
    ///
    /// # Errors
    /// As for [`Media::delete_unused`].
    pub async fn preview_deletion(
        &self,
        conn: &mut PgConnection,
        person: Uuid,
        candidates: &[Candidate],
    ) -> Result<DeletionPreview, FileError> {
        let unused = self.find_unused(conn, candidates, false).await?;
        let token = new_id();
        let expires_at = sqlx::query_scalar(
            "INSERT INTO media.delete_previews (person, token, media_ids, expires_at)
             VALUES ($1, $2, $3, now() + interval '10 minutes')
             ON CONFLICT (person) DO UPDATE
                SET token = EXCLUDED.token, media_ids = EXCLUDED.media_ids,
                    expires_at = EXCLUDED.expires_at
             RETURNING expires_at",
        )
        .bind(person)
        .bind(token)
        .bind(&unused.ids)
        .fetch_one(conn)
        .await?;
        Ok(DeletionPreview {
            token,
            expires_at,
            unused,
        })
    }

    /// The files of a preview that `person` confirms with its token. It works once. `None` if the token is not theirs, used, too
    /// old or replaced by a later preview.
    ///
    /// Look the files up again, since the person may have lost access to some, and give those left to
    /// [`Media::delete_unused`] in the same transaction. So nothing is deleted that was not shown.
    ///
    /// # Errors
    /// [`FileError::Database`].
    pub async fn take_preview(
        &self,
        conn: &mut PgConnection,
        person: Uuid,
        token: Uuid,
    ) -> Result<Option<Vec<Uuid>>, FileError> {
        Ok(sqlx::query_scalar(
            "DELETE FROM media.delete_previews
              WHERE person = $1 AND token = $2 AND expires_at > now() RETURNING media_ids",
        )
        .bind(person)
        .bind(token)
        .fetch_optional(conn)
        .await?)
    }

    async fn find_unused(
        &self,
        conn: &mut PgConnection,
        candidates: &[Candidate],
        lock: bool,
    ) -> Result<Unused, FileError> {
        if self.0.references.is_empty() {
            return Err(FileError::NoReferences);
        }
        let looked_at = &candidates[..candidates.len().min(MAX_DELETION)];
        let mut groups: HashMap<Uuid, Option<Uuid>> = HashMap::new();
        for c in looked_at {
            groups
                .entry(c.id)
                .and_modify(|g| *g = g.filter(|g| Some(*g) == c.group))
                .or_insert(c.group);
        }
        let ids: Vec<Uuid> = groups.keys().copied().collect();
        let lock = if lock { "FOR UPDATE" } else { "" };
        // All in the same order, so that two deletions cannot wait for each other.
        let live: Vec<(Uuid, i64, bool)> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "SELECT id, size, COALESCE(ready_at, created_at) > now() - interval '10 minutes'
               FROM media.media WHERE id = ANY($1) AND status = 'ready' AND backend = ANY($2)
              ORDER BY id {lock}"
        )))
        .bind(&ids)
        .bind(self.backends())
        .fetch_all(&mut *conn)
        .await?;
        let ids: Vec<Uuid> = live.iter().map(|f| f.0).collect();
        // A statement after the lock, so that it sees the record of whoever had claimed the file before.
        let mut holders: HashMap<Uuid, Vec<Option<Uuid>>> = HashMap::new();
        if !ids.is_empty() {
            for port in &self.0.references {
                for h in port.holders(conn, &ids).await.map_err(FileError::Port)? {
                    holders.entry(h.media_id).or_default().push(h.group);
                }
            }
        }
        let mut unused = Unused::default();
        for (id, size, new) in live {
            let group = groups.get(&id).copied().flatten();
            let free = holders
                .get(&id)
                .map_or(!new, |held_by| is_free(group, held_by));
            if free {
                unused.ids.push(id);
                unused.bytes += size.unsigned_abs();
            }
        }
        unused.kept = groups.len() + (candidates.len() - looked_at.len()) - unused.ids.len();
        Ok(unused)
    }
}

/// Whether a file of `group` can go although records of the groups `held_by` hold it.
fn is_free(group: Option<Uuid>, held_by: &[Option<Uuid>]) -> bool {
    group.is_some() && held_by.iter().all(|h| *h == group)
}

/// Removes previews that nobody confirmed in time.
pub(crate) async fn forget_old_previews(pool: &sqlx::PgPool) -> Result<(), sqlx::Error> {
    sqlx::query("DELETE FROM media.delete_previews WHERE expires_at < now()")
        .execute(pool)
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_records_of_the_same_group_let_a_file_go() {
        let (a, b) = (Some(Uuid::from_u128(1)), Some(Uuid::from_u128(2)));
        assert!(is_free(a, &[a, a]));
        assert!(!is_free(a, &[a, b]));
        assert!(!is_free(a, &[a, None]));
        assert!(!is_free(None, &[a]));
        assert!(!is_free(None, &[None]));
    }
}
