//! A test-time auditor that finds statements on tenant tables without a scope condition.
//!
//! Row-level security already keeps such a statement inside its scope, so a finding is not a
//! leak. It is a predicate somebody forgot: the statement leans on the second wall alone, and
//! reads as if it touched every tenant's rows.
//!
//! [`SqlAudit::watch`] runs a future and records the statements `sqlx` executes in it, taken from
//! the events `sqlx` emits (target `sqlx::query`). [`audit_statement`] judges one statement.
//!
//! # Rules
//!
//! - Every read of a tenant table (`FROM`, `JOIN`, `USING`, `UPDATE`, `MERGE INTO`, `TABLE`,
//!   `COPY ... TO`) needs a comparison of that table's scope column in a `WHERE`, `ON` or `HAVING`
//!   of the same select, after the read. One comparison covers one read.
//! - A comparison is `scope = $1`, `scope = ANY($1)`, `scope IN ($1, ...)` or
//!   `scope = kit.current_scope()`. One under `NOT` does not count.
//! - `ON CONFLICT ... DO UPDATE` on a tenant table needs one as well, and so does
//!   `WHEN NOT MATCHED BY SOURCE`, after the `AND` of that branch.
//! - `TRUNCATE` of a tenant table, or any `TRUNCATE ... CASCADE`, is always reported.
//! - A plain `INSERT` needs nothing: the column default stamps the scope and the policy refuses
//!   any other value.
//!
//! # Blind spots
//!
//! It reads SQL text and knows no schema, so it is a review aid, not a proof. **Not reported:** an
//! `OR` beside the condition; a condition in the `ON` of an outer join that does not limit the
//! table; a negation other than a leading `NOT`, such as `(scope = $1) IS FALSE`; whether the
//! bound value is the right scope; a read through a view or a function; the body
//! of a `DO` block or a function. **Reported although
//! safe:** a comparison with another table's scope column; `$1 = scope`; `scope IN (SELECT ...)`;
//! a common table expression named like a tenant table.

mod parse;

use std::fmt;
use std::future::Future;
use std::sync::{Arc, LazyLock, Mutex, PoisonError};

use tracing::field::{Field, Visit};
use tracing::instrument::{WithDispatch, WithSubscriber};
use tracing::span;
use tracing::subscriber::NoSubscriber;
use tracing::{Dispatch, Event, Metadata, Subscriber};

use crate::TableRegistry;

/// The target of the events `sqlx` emits for executed statements.
const SQLX_TARGET: &str = "sqlx::query";

/// Why a statement was reported.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Unscoped {
    /// The table is read or updated without a comparison of its scope column.
    Read,
    /// `ON CONFLICT ... DO UPDATE` without one.
    Upsert,
    /// The table is truncated, or a `TRUNCATE ... CASCADE` may reach it.
    Truncate,
}

/// One table in one statement that lacks a scope condition.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Violation {
    /// The statement as executed.
    pub statement: String,
    /// The table as the statement names it; for a cascading truncate, `CASCADE`.
    pub table: String,
    /// What is missing.
    pub kind: Unscoped,
}

impl fmt::Display for Violation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let what = match self.kind {
            Unscoped::Read => "no scope condition for",
            Unscoped::Upsert => "no scope condition in DO UPDATE of",
            Unscoped::Truncate => "TRUNCATE reaches",
        };
        write!(f, "{what} {} in:\n{}", self.table, self.statement.trim())
    }
}

/// Judges one statement, or several separated by `;`, against the registry's tenant tables.
///
/// An unqualified name matches a tenant table in any schema.
///
/// ```
/// use kit_tenant::audit::audit_statement;
/// use kit_tenant::{TableClass, TableEntry, TableRegistry};
/// # fn main() -> Result<(), kit_tenant::RegistryError> {
/// let registry = TableRegistry::new(&[&[TableEntry {
///     schema: "app",
///     table: "notes",
///     class: TableClass::Tenant { scope_column: "scope_id" },
/// }]])?;
/// let scoped = "SELECT body FROM app.notes WHERE scope_id = $1 AND id = $2";
/// assert!(audit_statement(scoped, &registry).is_empty());
/// assert_eq!(audit_statement("SELECT body FROM app.notes WHERE id = $1", &registry).len(), 1);
/// # Ok(())
/// # }
/// ```
#[must_use]
pub fn audit_statement(sql: &str, registry: &TableRegistry) -> Vec<Violation> {
    parse::unscoped(sql, registry)
        .into_iter()
        .map(|(table, kind)| Violation {
            statement: sql.to_owned(),
            table,
            kind,
        })
        .collect()
}

/// Records the statements of a test and judges them.
///
/// ```no_run
/// # async fn test(registry: kit_tenant::TableRegistry) {
/// use kit_tenant::audit::SqlAudit;
/// let audit = SqlAudit::new(registry);
/// audit.watch(async { /* call the module under test */ }).await;
/// audit.assert_clean();
/// # }
/// ```
#[derive(Debug, Clone)]
pub struct SqlAudit {
    registry: TableRegistry,
    exempt: Vec<String>,
    statements: Arc<Mutex<Vec<String>>>,
}

impl SqlAudit {
    /// An empty audit of the registry's tenant tables.
    #[must_use]
    pub fn new(registry: TableRegistry) -> Self {
        LazyLock::force(&KEEP_ASKING_EVERYONE);
        Self {
            registry,
            exempt: Vec::new(),
            statements: Arc::default(),
        }
    }

    /// Exempts one statement, compared word for word apart from white space. Say why in a comment
    /// at the call.
    #[must_use]
    pub fn exempt(mut self, statement: &str) -> Self {
        self.exempt.push(squeeze(statement));
        self
    }

    /// Runs `future` and records every statement `sqlx` executes in it.
    ///
    /// While the future is polled this replaces the current `tracing` subscriber. Tasks it spawns
    /// are not watched, nor is a connection with statement logging turned off.
    pub fn watch<F: Future>(&self, future: F) -> WithDispatch<F> {
        future.with_subscriber(Recorder(Arc::clone(&self.statements)))
    }

    /// The statements recorded so far, in order.
    #[must_use]
    pub fn statements(&self) -> Vec<String> {
        lock(&self.statements).clone()
    }

    /// What is wrong with the recorded statements. A repeated statement is reported once.
    #[must_use]
    pub fn violations(&self) -> Vec<Violation> {
        let mut found: Vec<Violation> = Vec::new();
        for statement in self.statements() {
            if self.exempt.contains(&squeeze(&statement)) {
                continue;
            }
            for violation in audit_statement(&statement, &self.registry) {
                if !found.contains(&violation) {
                    found.push(violation);
                }
            }
        }
        found
    }

    /// Asserts that statements were recorded and none lacks a scope condition.
    ///
    /// # Panics
    ///
    /// If there is a violation, or if nothing was recorded: an audit that saw no statement
    /// proves nothing.
    pub fn assert_clean(&self) {
        assert!(
            !self.statements().is_empty(),
            "the audit recorded no statement"
        );
        let found: Vec<String> = self.violations().iter().map(ToString::to_string).collect();
        assert!(found.is_empty(), "{}", found.join("\n\n"));
    }
}

/// `tracing` remembers for each event whether anybody wants it. As long as a process has a single
/// subscriber, it asks only the thread that reaches the event first: when that is a test running
/// beside the audited one, the answer is "nobody", and the audit would record nothing. With two
/// more subscribers alive it always asks all of them.
static KEEP_ASKING_EVERYONE: LazyLock<[Dispatch; 2]> =
    LazyLock::new(|| [(); 2].map(|()| Dispatch::new(NoSubscriber::new())));

fn squeeze(sql: &str) -> String {
    sql.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn lock(statements: &Mutex<Vec<String>>) -> std::sync::MutexGuard<'_, Vec<String>> {
    statements.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A subscriber that keeps the statement of each `sqlx` event and ignores everything else.
struct Recorder(Arc<Mutex<Vec<String>>>);

impl Subscriber for Recorder {
    fn enabled(&self, metadata: &Metadata<'_>) -> bool {
        metadata.target() == SQLX_TARGET
    }

    fn new_span(&self, _: &span::Attributes<'_>) -> span::Id {
        // Spans are never enabled, so their ids need not differ.
        span::Id::from_u64(1)
    }

    fn record(&self, _: &span::Id, _: &span::Record<'_>) {}

    fn record_follows_from(&self, _: &span::Id, _: &span::Id) {}

    fn event(&self, event: &Event<'_>) {
        if event.metadata().target() != SQLX_TARGET {
            return;
        }
        let mut fields = StatementFields::default();
        event.record(&mut fields);
        // `sqlx` leaves `db.statement` empty when the summary (four words) is the whole text.
        let sql = if fields.statement.is_empty() {
            fields.summary
        } else {
            fields.statement
        };
        lock(&self.0).push(sql);
    }

    fn enter(&self, _: &span::Id) {}

    fn exit(&self, _: &span::Id) {}
}

#[derive(Default)]
struct StatementFields {
    statement: String,
    summary: String,
}

impl Visit for StatementFields {
    fn record_str(&mut self, field: &Field, value: &str) {
        match field.name() {
            "db.statement" => value.clone_into(&mut self.statement),
            "summary" => value.clone_into(&mut self.summary),
            _ => {}
        }
    }

    fn record_debug(&mut self, _: &Field, _: &dyn fmt::Debug) {}
}
