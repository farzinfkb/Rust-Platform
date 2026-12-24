//! Classification of every table as tenant, global or internal, checked against the catalog.

use std::collections::BTreeMap;
use std::fmt;

use kit_db::sqlx::{self, PgConnection, Row, postgres::PgRow};

use crate::{Tenant, TenantError};

/// How a table relates to tenants. Complete on purpose, so that lists of tables can be constants.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TableClass {
    /// Rows belong to one scope: a `uuid NOT NULL` scope column, forced RLS, the `kit_scope`
    /// policy and `SELECT` for the tenant role.
    Tenant {
        /// Name of the scope column.
        scope_column: &'static str,
    },
    /// Shared by all scopes. The tenant role may read the listed columns and nothing else.
    Global {
        /// Columns the tenant role may `SELECT`.
        tenant_readable_columns: &'static [&'static str],
    },
    /// Infrastructure: no privilege for the tenant role. Views are allowed only here, and only
    /// with `security_invoker = true`.
    Internal,
}

/// One classified table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TableEntry {
    /// Schema name.
    pub schema: &'static str,
    /// Table name.
    pub table: &'static str,
    /// Its class.
    pub class: TableClass,
}

/// A table listed twice.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("table {schema}.{table} is classified twice")]
pub struct RegistryError {
    /// Schema name.
    pub schema: String,
    /// Table name.
    pub table: String,
}

type Name = (String, String);

/// Schema and table of a child and of its parent, and whether the child is a partition.
type Child = (String, String, String, String, bool);

/// Schema and table of a foreign key and of what it references, its name, and its columns on both
/// sides.
type Reference = (
    String,
    String,
    String,
    String,
    String,
    Vec<String>,
    Vec<String>,
);

/// The application's classification, assembled from the lists its modules export.
///
/// ```
/// use kit_tenant::{TableClass, TableEntry, TableRegistry};
/// const NOTES: &[TableEntry] = &[TableEntry {
///     schema: "app",
///     table: "notes",
///     class: TableClass::Tenant { scope_column: "scope_id" },
/// }];
/// assert!(TableRegistry::new(&[NOTES]).is_ok());
/// assert!(TableRegistry::new(&[NOTES, NOTES]).is_err());
/// ```
#[derive(Debug, Clone, Default)]
pub struct TableRegistry {
    entries: BTreeMap<Name, TableClass>,
}

impl TableRegistry {
    /// Merges the lists.
    ///
    /// # Errors
    ///
    /// [`RegistryError`] if a table appears twice, even with the same class.
    pub fn new(parts: &[&[TableEntry]]) -> Result<Self, RegistryError> {
        let mut entries = BTreeMap::new();
        for entry in parts.iter().copied().flatten() {
            let name = (entry.schema.to_owned(), entry.table.to_owned());
            if entries.insert(name, entry.class).is_some() {
                return Err(RegistryError {
                    schema: entry.schema.to_owned(),
                    table: entry.table.to_owned(),
                });
            }
        }
        Ok(Self { entries })
    }

    /// The scope column of a tenant table. Without a schema, of any tenant table of that name.
    pub(crate) fn scope_column(&self, schema: Option<&str>, table: &str) -> Option<&'static str> {
        self.entries.iter().find_map(|((s, t), class)| match class {
            TableClass::Tenant { scope_column }
                if t == table && schema.is_none_or(|schema| s == schema) =>
            {
                Some(*scope_column)
            }
            _ => None,
        })
    }
}

/// The classification together with what is a child of what.
struct Lineage<'a> {
    entries: &'a BTreeMap<Name, TableClass>,
    children: Vec<(Name, Name)>,
    /// The parent of each partition.
    partitions: BTreeMap<Name, Name>,
}

impl<'a> Lineage<'a> {
    fn new(registry: &'a TableRegistry, rows: Vec<Child>) -> Self {
        let mut children = Vec::new();
        let mut partitions = BTreeMap::new();
        for (schema, table, parent_schema, parent_table, partition) in rows {
            let (name, parent) = ((schema, table), (parent_schema, parent_table));
            if partition {
                partitions.insert(name.clone(), parent.clone());
            }
            children.push((name, parent));
        }
        Self {
            entries: &registry.entries,
            children,
            partitions,
        }
    }

    /// The class of a table; a partition without an entry has that of the table it is a part of.
    fn class(&self, name: &Name) -> Option<TableClass> {
        let mut at = name;
        loop {
            if let Some(class) = self.entries.get(at) {
                return Some(*class);
            }
            at = self.partitions.get(at)?;
        }
    }

    /// Foreign keys between tenant tables that leave the scope out.
    fn crossing(&self, references: Vec<Reference>) -> Vec<RegistryProblem> {
        let scope = |name: &Name| match self.class(name) {
            Some(TableClass::Tenant { scope_column }) => Some(scope_column),
            _ => None,
        };
        let mut problems = Vec::new();
        for (schema, table, to_schema, to_table, constraint, from, to) in references {
            let name = (schema, table);
            let (Some(own), Some(theirs)) = (scope(&name), scope(&(to_schema, to_table))) else {
                continue;
            };
            if !from.iter().zip(&to).any(|(a, b)| a == own && b == theirs) {
                problems.push(RegistryProblem::CrossScopeReference {
                    table: label(&name),
                    constraint,
                });
            }
        }
        problems
    }

    /// Classified children whose parent shows the tenant role more of them than their own class does.
    fn misplaced(&self) -> Vec<RegistryProblem> {
        let mut problems = Vec::new();
        for (name, parent) in &self.children {
            let Some(class) = self.entries.get(name) else {
                continue;
            };
            let safe = match self.class(parent) {
                None => false,
                // The role reads nothing there.
                Some(TableClass::Internal) => true,
                // The policy of the parent covers the rows of the child.
                Some(above @ TableClass::Tenant { .. }) => {
                    above == *class || !matches!(class, TableClass::Tenant { .. })
                }
                Some(TableClass::Global {
                    tenant_readable_columns: shown,
                }) => {
                    let own: &[&str] = match class {
                        TableClass::Global {
                            tenant_readable_columns,
                        } => tenant_readable_columns,
                        TableClass::Tenant { .. } | TableClass::Internal => &[],
                    };
                    shown.iter().all(|column| own.contains(column))
                }
            };
            if !safe {
                problems.push(RegistryProblem::ParentOfOtherClass {
                    table: label(name),
                    parent: label(parent),
                });
            }
        }
        problems
    }
}

/// What [`Tenant::check_registry`] found wrong. `table` is `schema.name`.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum RegistryProblem {
    /// The tenant role itself is unsafe.
    UnsafeRole {
        /// What is wrong with it.
        reason: &'static str,
    },
    /// In the database, not in the registry.
    Unclassified {
        /// The table.
        table: String,
    },
    /// In the registry, not in the database.
    MissingTable {
        /// The table.
        table: String,
    },
    /// In a schema that was not passed to the check, although it is classified or the tenant role
    /// holds a privilege on it.
    SchemaNotChecked {
        /// The table.
        table: String,
    },
    /// A materialized or foreign table, or a view that is not an internal `security_invoker`
    /// view: it can read past RLS.
    UnsafeRelation {
        /// The relation.
        table: String,
    },
    /// Tenant table without its scope column.
    TenantNoScopeColumn {
        /// The table.
        table: String,
    },
    /// The scope column is not `uuid`.
    ScopeColumnWrongType {
        /// The table.
        table: String,
    },
    /// The scope column accepts `NULL`.
    TenantScopeNullable {
        /// The table.
        table: String,
    },
    /// RLS is not both enabled and forced.
    TenantRlsNotForced {
        /// The table.
        table: String,
    },
    /// No `kit_scope` policy.
    TenantNoPolicy {
        /// The table.
        table: String,
    },
    /// `kit_scope` is not the policy `kit.enable_tenant_rls` creates.
    TenantPolicyMismatch {
        /// The table.
        table: String,
    },
    /// Another permissive policy applies to the tenant role and widens what it sees.
    TenantExtraPolicy {
        /// The table.
        table: String,
        /// The policy.
        policy: String,
    },
    /// The tenant role cannot `SELECT` from the table or use its schema.
    TenantMissingGrant {
        /// The table.
        table: String,
    },
    /// `TRUNCATE`, `REFERENCES` or `TRIGGER` on a tenant table; these are not filtered by RLS.
    TenantExcessGrant {
        /// The table.
        table: String,
    },
    /// A foreign key to a tenant table, or to itself, that does not pair the two scope columns.
    /// Postgres checks it without RLS: a row may point into another scope, and a cascade from
    /// there changes it.
    CrossScopeReference {
        /// The referencing table.
        table: String,
        /// The foreign key.
        constraint: String,
    },
    /// The table inherits from, or is a partition of, one that shows the tenant role more than the
    /// class of the table allows. A read of the parent returns its rows under the rules of the parent.
    ParentOfOtherClass {
        /// The table.
        table: String,
        /// The parent.
        parent: String,
    },
    /// The tenant role cannot read a column its class promises: `kit.grant_tenant_read` is missing
    /// from a migration, the column does not exist, or the schema is closed to the role.
    GlobalMissingGrant {
        /// The table.
        table: String,
    },
    /// The tenant role holds a privilege on a global table, internal table or partition that
    /// its class does not allow.
    GrantedToTenant {
        /// The table.
        table: String,
    },
}

impl fmt::Display for RegistryProblem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (text, table) = match self {
            Self::UnsafeRole { reason } => return write!(f, "unsafe tenant role: {reason}"),
            Self::TenantExtraPolicy { table, policy } => {
                return write!(f, "{table}: extra permissive policy {policy:?}");
            }
            Self::CrossScopeReference { table, constraint } => {
                return write!(f, "{table}: foreign key {constraint:?} can cross scopes");
            }
            Self::ParentOfOtherClass { table, parent } => {
                return write!(
                    f,
                    "{table}: its parent {parent} shows more of it than its class allows"
                );
            }
            Self::Unclassified { table } => ("not classified", table),
            Self::MissingTable { table } => ("classified but does not exist", table),
            Self::SchemaNotChecked { table } => ("schema not passed to the check", table),
            Self::UnsafeRelation { table } => ("relation can read past RLS", table),
            Self::TenantNoScopeColumn { table } => ("no scope column", table),
            Self::ScopeColumnWrongType { table } => ("scope column is not uuid", table),
            Self::TenantScopeNullable { table } => ("scope column is nullable", table),
            Self::TenantRlsNotForced { table } => ("RLS not enabled and forced", table),
            Self::TenantNoPolicy { table } => ("no kit_scope policy", table),
            Self::TenantPolicyMismatch { table } => ("kit_scope policy was altered", table),
            Self::TenantMissingGrant { table } => ("tenant role cannot read it", table),
            Self::TenantExcessGrant { table } => ("privilege that bypasses RLS", table),
            Self::GlobalMissingGrant { table } => {
                ("tenant role cannot read a column its class promises", table)
            }
            Self::GrantedToTenant { table } => ("privilege its class does not allow", table),
        };
        write!(f, "{table}: {text}")
    }
}

const RELATIONS_SQL: &str = "
SELECT c.oid, n.nspname::text AS schema, c.relname::text AS name, c.relkind::text AS kind,
       c.relispartition AS partition,
       c.relrowsecurity AND c.relforcerowsecurity AS forced,
       EXISTS (SELECT 1 FROM pg_options_to_table(c.reloptions) o
                WHERE o.option_name = 'security_invoker' AND o.option_value::boolean) AS invoker,
       has_schema_privilege($2::name, n.oid, 'USAGE') AS usable,
       has_table_privilege($2::name, c.oid, 'SELECT') AS selectable,
       has_table_privilege($2::name, c.oid, 'TRUNCATE, REFERENCES, TRIGGER')
         OR has_any_column_privilege($2::name, c.oid, 'REFERENCES') AS excess,
       has_table_privilege($2::name, c.oid, 'INSERT, UPDATE, DELETE, TRUNCATE, REFERENCES, TRIGGER')
         OR has_any_column_privilege($2::name, c.oid, 'INSERT, UPDATE, REFERENCES') AS writable,
       ARRAY(SELECT a.attname::text FROM pg_attribute a
              WHERE a.attrelid = c.oid AND a.attnum > 0 AND NOT a.attisdropped
                AND has_column_privilege($2::name, c.oid, a.attnum, 'SELECT')) AS readable,
       has_any_column_privilege($2::name, c.oid, 'SELECT') AS any_select
  FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace
 WHERE n.nspname = ANY($1) AND c.relkind IN ('r', 'p', 'v', 'm', 'f')
   AND NOT EXISTS (SELECT 1 FROM pg_depend d
                    WHERE d.classid = 'pg_class'::regclass AND d.objid = c.oid AND d.deptype = 'e')
 ORDER BY 2, 3";

/// Relations outside the checked schemas on which the tenant role holds a privilege. What belongs
/// to an extension is left out.
const OUTSIDE_SQL: &str = "
SELECT n.nspname::text, c.relname::text
  FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace
 WHERE n.nspname <> ALL($1) AND n.nspname !~ '^pg_' AND n.nspname <> 'information_schema'
   AND c.relkind IN ('r', 'p', 'v', 'm', 'f')
   AND (has_table_privilege($2::name, c.oid, 'SELECT, INSERT, UPDATE, DELETE, TRUNCATE, REFERENCES, TRIGGER')
        OR has_any_column_privilege($2::name, c.oid, 'SELECT, INSERT, UPDATE, REFERENCES'))
   AND NOT EXISTS (SELECT 1 FROM pg_depend d
                    WHERE d.classid = 'pg_class'::regclass AND d.objid = c.oid AND d.deptype = 'e')
 ORDER BY 1, 2";

/// Foreign keys of the checked schemas, without the copies that partitions hold, and their column
/// pairs.
const REFERENCES_SQL: &str = "
SELECT n.nspname::text, c.relname::text, fn.nspname::text, fc.relname::text, k.conname::text,
       ARRAY(SELECT a.attname::text FROM unnest(k.conkey) WITH ORDINALITY u(num, ord)
               JOIN pg_attribute a ON a.attrelid = k.conrelid AND a.attnum = u.num ORDER BY u.ord),
       ARRAY(SELECT a.attname::text FROM unnest(k.confkey) WITH ORDINALITY u(num, ord)
               JOIN pg_attribute a ON a.attrelid = k.confrelid AND a.attnum = u.num ORDER BY u.ord)
  FROM pg_constraint k
  JOIN pg_class c ON c.oid = k.conrelid JOIN pg_namespace n ON n.oid = c.relnamespace
  JOIN pg_class fc ON fc.oid = k.confrelid JOIN pg_namespace fn ON fn.oid = fc.relnamespace
 WHERE k.contype = 'f' AND k.conparentid = 0 AND n.nspname = ANY($1)
 ORDER BY 1, 2, 5";

/// Every child, by inheritance or as a partition, and its parents.
const PARENTS_SQL: &str = "
SELECT n.nspname::text, c.relname::text, pn.nspname::text, p.relname::text, c.relispartition
  FROM pg_inherits i
  JOIN pg_class c ON c.oid = i.inhrelid JOIN pg_namespace n ON n.oid = c.relnamespace
  JOIN pg_class p ON p.oid = i.inhparent JOIN pg_namespace pn ON pn.oid = p.relnamespace
 WHERE c.relkind IN ('r', 'p', 'f')
 ORDER BY 1, 2, 3, 4";

/// Policies of one table, with what is needed to judge them. Runs with an empty `search_path`
/// (set by the caller) so that `pg_get_expr` prints `kit.current_scope()` qualified.
const POLICIES_SQL: &str = "
SELECT p.polname::text AS name,
       p.polpermissive AS permissive,
       EXISTS (SELECT 1 FROM unnest(p.polroles) r(oid)
                WHERE r.oid = 0 OR pg_has_role($2::name, r.oid, 'USAGE')) AS applies,
       coalesce(
         p.polcmd = '*' AND p.polpermissive
         AND p.polroles = ARRAY[(SELECT oid FROM pg_roles WHERE rolname = $2)]
         AND pg_get_expr(p.polqual, p.polrelid) = '(' || quote_ident($3) || ' = kit.current_scope())'
         AND pg_get_expr(p.polwithcheck, p.polrelid) = '(' || quote_ident($3) || ' = kit.current_scope())',
         false) AS standard
  FROM pg_policy p WHERE p.polrelid = $1 ORDER BY 1";

#[expect(
    clippy::struct_excessive_bools,
    reason = "one row of independent catalog facts, not a state"
)]
struct Relation {
    oid: sqlx::postgres::types::Oid,
    name: Name,
    kind: String,
    partition: bool,
    forced: bool,
    invoker: bool,
    usable: bool,
    selectable: bool,
    excess: bool,
    writable: bool,
    readable: Vec<String>,
    any_select: bool,
}

impl Relation {
    fn from_row(row: &PgRow) -> Result<Self, sqlx::Error> {
        Ok(Self {
            oid: row.try_get("oid")?,
            name: (row.try_get("schema")?, row.try_get("name")?),
            kind: row.try_get("kind")?,
            partition: row.try_get("partition")?,
            forced: row.try_get("forced")?,
            invoker: row.try_get("invoker")?,
            usable: row.try_get("usable")?,
            selectable: row.try_get("selectable")?,
            excess: row.try_get("excess")?,
            writable: row.try_get("writable")?,
            readable: row.try_get("readable")?,
            any_select: row.try_get("any_select")?,
        })
    }

    fn label(&self) -> String {
        label(&self.name)
    }

    /// Whether the tenant role holds more than `SELECT` on the `allowed` columns.
    fn exceeds(&self, allowed: &[&str]) -> bool {
        self.writable || self.readable.iter().any(|c| !allowed.contains(&c.as_str()))
    }

    /// Whether the tenant role can read every one of the `promised` columns.
    fn provides(&self, promised: &[&str]) -> bool {
        promised.is_empty()
            || self.usable
                && promised
                    .iter()
                    .all(|p| self.readable.iter().any(|c| c == p))
    }
}

fn label((schema, table): &Name) -> String {
    format!("{schema}.{table}")
}

impl Tenant {
    /// Compares `registry` with every table, view and foreign table of `schemas` and returns
    /// what is wrong; an application test asserts the result is empty.
    ///
    /// Partitions need no entry: they must simply hold no privilege for the tenant role, which
    /// reaches their rows through the parent. Functions, sequences and what belongs to an extension are
    /// not examined.
    ///
    /// Pass every schema of the application. Of the others, only relations on which the tenant role
    /// holds a privilege are reported: a schema that was forgotten and grants it nothing is not.
    ///
    /// # Errors
    ///
    /// [`TenantError::NotInstalled`] if the role does not exist, [`TenantError::Sqlx`] if the
    /// catalog cannot be read. Findings are not errors.
    pub async fn check_registry(
        &self,
        registry: &TableRegistry,
        schemas: &[&str],
    ) -> Result<Vec<RegistryProblem>, TenantError> {
        let mut tx = self.db.pool().begin().await?;
        sqlx::query("SET LOCAL search_path = pg_catalog")
            .execute(&mut *tx)
            .await?;
        let mut problems = Vec::new();
        match self.role.inspect(&mut tx).await? {
            None => {
                return Err(TenantError::NotInstalled {
                    role: self.role().to_owned(),
                    source: None,
                });
            }
            Some(Some(reason)) => problems.push(RegistryProblem::UnsafeRole { reason }),
            Some(None) => {}
        }

        let rows = sqlx::query(RELATIONS_SQL)
            .bind(schemas)
            .bind(self.role())
            .fetch_all(&mut *tx)
            .await?;
        let mut unseen = registry.entries.clone();
        for row in &rows {
            let relation = Relation::from_row(row)?;
            let class = unseen.remove(&relation.name);
            self.check_relation(&mut tx, &relation, class, &mut problems)
                .await?;
        }
        for name in unseen.keys() {
            let table = label(name);
            problems.push(if schemas.contains(&name.0.as_str()) {
                RegistryProblem::MissingTable { table }
            } else {
                RegistryProblem::SchemaNotChecked { table }
            });
        }
        let outside: Vec<Name> = sqlx::query_as(OUTSIDE_SQL)
            .bind(schemas)
            .bind(self.role())
            .fetch_all(&mut *tx)
            .await?;
        problems.extend(
            outside
                .iter()
                .filter(|name| !unseen.contains_key(name))
                .map(|name| RegistryProblem::SchemaNotChecked { table: label(name) }),
        );
        let references: Vec<Reference> = sqlx::query_as(REFERENCES_SQL)
            .bind(schemas)
            .fetch_all(&mut *tx)
            .await?;
        let children: Vec<Child> = sqlx::query_as(PARENTS_SQL).fetch_all(&mut *tx).await?;
        let lineage = Lineage::new(registry, children);
        problems.extend(lineage.crossing(references));
        problems.extend(lineage.misplaced());
        tx.rollback().await?;
        Ok(problems)
    }

    async fn check_relation(
        &self,
        conn: &mut PgConnection,
        relation: &Relation,
        class: Option<TableClass>,
        problems: &mut Vec<RegistryProblem>,
    ) -> Result<(), sqlx::Error> {
        let table = relation.label();
        let Some(class) = class else {
            if !relation.partition {
                problems.push(RegistryProblem::Unclassified { table });
            } else if relation.writable || relation.any_select {
                problems.push(RegistryProblem::GrantedToTenant { table });
            }
            return Ok(());
        };
        let safe_kind = match relation.kind.as_str() {
            "r" | "p" => true,
            "v" => relation.invoker && class == TableClass::Internal,
            _ => false,
        };
        if !safe_kind {
            problems.push(RegistryProblem::UnsafeRelation { table });
            return Ok(());
        }
        match class {
            TableClass::Tenant { scope_column } => {
                self.check_tenant(conn, relation, scope_column, problems)
                    .await?;
            }
            TableClass::Global {
                tenant_readable_columns,
            } => {
                if relation.exceeds(tenant_readable_columns) {
                    problems.push(RegistryProblem::GrantedToTenant {
                        table: table.clone(),
                    });
                }
                if !relation.provides(tenant_readable_columns) {
                    problems.push(RegistryProblem::GlobalMissingGrant { table });
                }
            }
            TableClass::Internal => {
                if relation.writable || relation.any_select {
                    problems.push(RegistryProblem::GrantedToTenant { table });
                }
            }
        }
        Ok(())
    }

    async fn check_tenant(
        &self,
        conn: &mut PgConnection,
        relation: &Relation,
        scope_column: &str,
        problems: &mut Vec<RegistryProblem>,
    ) -> Result<(), sqlx::Error> {
        let table = || relation.label();
        let column: Option<(bool, bool)> = sqlx::query_as(
            "SELECT atttypid = 'uuid'::regtype, attnotnull FROM pg_attribute
              WHERE attrelid = $1 AND attname = $2 AND attnum > 0 AND NOT attisdropped",
        )
        .bind(relation.oid)
        .bind(scope_column)
        .fetch_optional(&mut *conn)
        .await?;
        match column {
            None => problems.push(RegistryProblem::TenantNoScopeColumn { table: table() }),
            Some((uuid, not_null)) => {
                if !uuid {
                    problems.push(RegistryProblem::ScopeColumnWrongType { table: table() });
                }
                if !not_null {
                    problems.push(RegistryProblem::TenantScopeNullable { table: table() });
                }
            }
        }
        if !relation.forced {
            problems.push(RegistryProblem::TenantRlsNotForced { table: table() });
        }
        if !(relation.usable && relation.selectable) {
            problems.push(RegistryProblem::TenantMissingGrant { table: table() });
        }
        if relation.excess {
            problems.push(RegistryProblem::TenantExcessGrant { table: table() });
        }

        let policies: Vec<(String, bool, bool, bool)> = sqlx::query_as(POLICIES_SQL)
            .bind(relation.oid)
            .bind(self.role())
            .bind(scope_column)
            .fetch_all(conn)
            .await?;
        let mut found = false;
        for (policy, permissive, applies, standard) in policies {
            if policy == "kit_scope" {
                found = true;
                if !standard {
                    problems.push(RegistryProblem::TenantPolicyMismatch { table: table() });
                }
            } else if permissive && applies {
                problems.push(RegistryProblem::TenantExtraPolicy {
                    table: table(),
                    policy,
                });
            }
        }
        if !found {
            problems.push(RegistryProblem::TenantNoPolicy { table: table() });
        }
        Ok(())
    }
}
