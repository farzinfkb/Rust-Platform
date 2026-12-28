use std::sync::Arc;

use async_trait::async_trait;
use kit_db::sqlx::{self, AssertSqlSafe};

use crate::tenancy::ScopeId;
use crate::{PgConnection, PortError, Uuid};

/// Most ids that [`FollowsContact::restore`] gets in one call.
pub const RESTORE_CHUNK: usize = 1000;

/// Rows that belong to a contact and go along when it is merged into another one. All calls run in the transaction of
/// the merge or its undo, which holds the locks of both contacts.
///
/// [`FollowTable`] does this for a table with the usual columns.
#[async_trait]
pub trait FollowsContact: Send + Sync {
    /// Its name in the history of merges. Undo finds the rows by it, so it never changes.
    fn name(&self) -> &'static str;

    /// Moves all rows of a contact, and returns their ids.
    async fn move_all(
        &self,
        conn: &mut PgConnection,
        scope: ScopeId,
        from: Uuid,
        to: Uuid,
    ) -> Result<Vec<Uuid>, PortError>;

    /// Moves back those of `ids` that are still at `from`, and returns them. The others stay where they are by now.
    async fn restore(
        &self,
        conn: &mut PgConnection,
        scope: ScopeId,
        ids: &[Uuid],
        from: Uuid,
        to: Uuid,
    ) -> Result<Vec<Uuid>, PortError>;

    /// Moves the rows at `from` that came over one of these identities, and returns their ids: an undo gives the
    /// identities back, and what arrived over them since the merge goes with them. Default: there are none.
    async fn follow_identities(
        &self,
        _conn: &mut PgConnection,
        _scope: ScopeId,
        _identities: &[Uuid],
        _from: Uuid,
        _to: Uuid,
    ) -> Result<Vec<Uuid>, PortError> {
        Ok(Vec::new())
    }
}

/// A table whose rows follow contacts: it has `id`, `scope_id` and `contact_id`, all of them `uuid`, and an index that
/// starts with `scope_id, contact_id` or with `contact_id`.
///
/// ```
/// use ports::contacts::FollowTable;
///
/// let orders = FollowTable::new("orders", "shop.orders").touch("updated_at");
/// ```
#[derive(Debug, Clone)]
pub struct FollowTable {
    name: &'static str,
    table: &'static str,
    touch: Option<&'static str>,
    identity: Option<&'static str>,
}

impl FollowTable {
    /// The rows of `table`, which is `schema.table`; for `name` see [`FollowsContact::name`].
    ///
    /// # Panics
    ///
    /// When `table` is anything but two plain lower-case identifiers.
    #[must_use]
    pub fn new(name: &'static str, table: &'static str) -> Self {
        let plain = table
            .split_once('.')
            .is_some_and(|(schema, table)| is_plain(schema) && is_plain(table));
        assert!(plain, "expected `schema.table`, got {table:?}");
        Self {
            name,
            table,
            touch: None,
            identity: None,
        }
    }

    /// Sets this `timestamptz` column to the present when a row moves.
    ///
    /// # Panics
    ///
    /// When it is no plain lower-case identifier.
    #[must_use]
    pub fn touch(mut self, column: &'static str) -> Self {
        assert!(is_plain(column), "expected a column, got {column:?}");
        self.touch = Some(column);
        self
    }

    /// This column has the identity over which a row came; see [`FollowsContact::follow_identities`].
    ///
    /// # Panics
    ///
    /// When it is no plain lower-case identifier.
    #[must_use]
    pub fn identity(mut self, column: &'static str) -> Self {
        assert!(is_plain(column), "expected a column, got {column:?}");
        self.identity = Some(column);
        self
    }

    /// For a list of what follows.
    #[must_use]
    pub fn shared(self) -> Arc<dyn FollowsContact> {
        Arc::new(self)
    }

    /// Moves rows; `and` narrows them down by the ids in `$4`.
    async fn shift(
        &self,
        conn: &mut PgConnection,
        scope: ScopeId,
        (from, to): (Uuid, Uuid),
        narrow: Option<(&'static str, &[Uuid])>,
    ) -> Result<Vec<Uuid>, PortError> {
        let table = self.table;
        let touch = self
            .touch
            .map_or_else(String::new, |column| format!(", {column} = now()"));
        let and = narrow.map_or_else(String::new, |(column, _)| {
            format!(" AND {column} = ANY ($4)")
        });
        // All names passed `is_plain`.
        let sql = format!(
            "UPDATE {table} SET contact_id = $3{touch} WHERE scope_id = $1 AND contact_id = $2{and} RETURNING id"
        );
        let mut query = sqlx::query_scalar(AssertSqlSafe(sql))
            .bind(scope.as_uuid())
            .bind(from)
            .bind(to);
        if let Some((_, ids)) = narrow {
            query = query.bind(ids);
        }
        Ok(query.fetch_all(conn).await?)
    }
}

#[async_trait]
impl FollowsContact for FollowTable {
    fn name(&self) -> &'static str {
        self.name
    }

    async fn move_all(
        &self,
        conn: &mut PgConnection,
        scope: ScopeId,
        from: Uuid,
        to: Uuid,
    ) -> Result<Vec<Uuid>, PortError> {
        self.shift(conn, scope, (from, to), None).await
    }

    async fn restore(
        &self,
        conn: &mut PgConnection,
        scope: ScopeId,
        ids: &[Uuid],
        from: Uuid,
        to: Uuid,
    ) -> Result<Vec<Uuid>, PortError> {
        let narrow = Some(("id", ids));
        self.shift(conn, scope, (from, to), narrow).await
    }

    async fn follow_identities(
        &self,
        conn: &mut PgConnection,
        scope: ScopeId,
        identities: &[Uuid],
        from: Uuid,
        to: Uuid,
    ) -> Result<Vec<Uuid>, PortError> {
        let Some(column) = self.identity else {
            return Ok(Vec::new());
        };
        let narrow = Some((column, identities));
        self.shift(conn, scope, (from, to), narrow).await
    }
}

/// A lower-case identifier that needs no quotes, for a name that is put into SQL text.
fn is_plain(name: &str) -> bool {
    name.len() <= 63
        && name.starts_with(|c: char| c.is_ascii_lowercase() || c == '_')
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
}

#[cfg(test)]
mod tests {
    use kit_db::testing::TestDb;

    use super::*;

    #[test]
    fn names_that_are_no_identifiers_are_refused() {
        for name in ["", "1a", "a b", "a;drop", "A", "a\"b", &"a".repeat(64)] {
            assert!(!is_plain(name), "{name}");
        }
        assert!(is_plain("_orders_2"));
        for table in ["orders", "shop.orders o", "a.b.c"] {
            let made = std::panic::catch_unwind(|| FollowTable::new("orders", table));
            assert!(made.is_err(), "{table}");
        }
    }

    #[tokio::test]
    async fn rows_move_and_come_back() {
        let db = TestDb::new(&[]).await;
        let mut conn = db.db().pool().acquire().await.unwrap();
        sqlx::raw_sql(
            "CREATE SCHEMA shop;
             CREATE TABLE shop.orders (id uuid PRIMARY KEY, scope_id uuid, contact_id uuid, via uuid,
                                       updated_at timestamptz)",
        )
        .execute(&mut *conn)
        .await
        .unwrap();
        let (scope, other) = (
            ScopeId::from_uuid(kit_db::new_id()),
            ScopeId::from_uuid(kit_db::new_id()),
        );
        let [ann, bob, via] = [(); 3].map(|()| kit_db::new_id());
        let mut ids = Vec::new();
        for (scope, via) in [(scope, None), (scope, Some(via)), (other, Some(via))] {
            let id = kit_db::new_id();
            sqlx::query(
                "INSERT INTO shop.orders (id, scope_id, contact_id, via) VALUES ($1, $2, $3, $4)",
            )
            .bind(id)
            .bind(scope.as_uuid())
            .bind(ann)
            .bind(via)
            .execute(&mut *conn)
            .await
            .unwrap();
            ids.push(id);
        }
        let table = FollowTable::new("orders", "shop.orders").touch("updated_at");
        let mut moved = table.move_all(&mut conn, scope, ann, bob).await.unwrap();
        moved.sort();
        assert_eq!(moved, ids[..2], "nothing of another workspace");
        let touched: i64 =
            sqlx::query_scalar("SELECT count(*) FROM shop.orders WHERE updated_at IS NOT NULL")
                .fetch_one(&mut *conn)
                .await
                .unwrap();
        assert_eq!(touched, 2);

        let back = table.restore(&mut conn, scope, &ids[..1], bob, ann);
        assert_eq!(back.await.unwrap(), ids[..1]);
        let again = table.restore(&mut conn, scope, &ids[..1], bob, ann);
        assert!(again.await.unwrap().is_empty(), "it is there already");

        let identities = [via];
        let none = table.follow_identities(&mut conn, scope, &identities, bob, ann);
        assert!(none.await.unwrap().is_empty(), "no column for it");
        let table = table.identity("via");
        let along = table.follow_identities(&mut conn, scope, &identities, bob, ann);
        assert_eq!(along.await.unwrap(), ids[1..2]);
        drop(conn);
        db.cleanup().await;
    }
}
