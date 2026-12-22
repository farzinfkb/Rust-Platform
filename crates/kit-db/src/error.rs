/// Errors from the database layer.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// The driver or the server reported an error. Also used, as `sqlx::Error::Configuration`, when
    /// `DATABASE_URL` is required but unset or empty.
    #[error("database error: {0}")]
    Sqlx(#[from] sqlx::Error),
    /// A module's schema name is malformed or reserved (`kit`, `public`, `information_schema` or a
    /// `pg_` prefix).
    #[error("invalid schema name {0:?}: must match [a-z][a-z0-9_]{{0,62}} and not be reserved")]
    InvalidSchema(String),
    /// A module declares its migrations out of order or repeats a version.
    #[error(
        "schema {schema:?}: migration versions must be strictly increasing (got {version} after {previous})"
    )]
    VersionsNotIncreasing {
        /// Schema of the module.
        schema: String,
        /// The version declared just before the offending one.
        previous: i64,
        /// The offending version.
        version: i64,
    },
    /// A migration version is zero or negative.
    #[error("schema {schema:?}: migration version {version} must be positive")]
    InvalidVersion {
        /// Schema of the module.
        schema: String,
        /// The offending version.
        version: i64,
    },
    /// An applied migration's SQL differs from what was recorded; released migrations must stay
    /// byte-identical.
    #[error("schema {schema:?}: applied migration {version} ({name}) changed (checksum mismatch)")]
    ChecksumMismatch {
        /// Schema of the module.
        schema: String,
        /// Version of the changed migration.
        version: i64,
        /// Name recorded when it was applied.
        name: String,
    },
    /// The database records a migration that the code no longer declares, for example when an older
    /// build runs against a newer database.
    #[error("schema {schema:?}: applied migration {version} ({name}) is no longer declared")]
    AppliedMissing {
        /// Schema of the module.
        schema: String,
        /// Version recorded in the database.
        version: i64,
        /// Name recorded when it was applied.
        name: String,
    },
    /// A not yet applied migration has a lower version than one already applied.
    #[error(
        "schema {schema:?}: pending migration {version} is not newer than applied version {applied}"
    )]
    PendingNotNewer {
        /// Schema of the module.
        schema: String,
        /// Version of the pending migration.
        version: i64,
        /// Highest version applied to this schema.
        applied: i64,
    },
    /// Two modules in one [`crate::migrate`] call use the same schema.
    #[error("schema {schema:?}: duplicate module in migrate() call")]
    DuplicateSchema {
        /// The repeated schema.
        schema: String,
    },
    /// The SQL of a migration or baseline failed.
    #[error("schema {schema:?}: migration {version} ({name}) failed: {source}")]
    MigrationFailed {
        /// Schema of the module.
        schema: String,
        /// Version of the failed migration; for a baseline, the version it goes up to.
        version: i64,
        /// Name of the migration, or `"baseline"`.
        name: String,
        /// The database error.
        #[source]
        source: sqlx::Error,
    },
    /// After a [`crate::NO_TRANSACTION`] migration the module's schema holds an invalid index: this
    /// run or an earlier one did not finish `CREATE INDEX CONCURRENTLY`. The migration is not
    /// recorded; it runs again once the index is dropped.
    #[error(
        "schema {schema:?}: migration {version} ({name}) not recorded: index {index} is invalid \
         (an interrupted or failed CREATE INDEX CONCURRENTLY); run DROP INDEX CONCURRENTLY {index}; \
         then start again"
    )]
    InvalidIndex {
        /// Schema of the module.
        schema: String,
        /// Version of the migration that ran.
        version: i64,
        /// Name of the migration.
        name: String,
        /// The invalid index, quoted and schema-qualified.
        index: String,
    },
    /// A baseline's `upto` matches none of the module's migrations.
    #[error("schema {schema:?}: baseline upto {upto} is not a declared migration version")]
    InvalidBaseline {
        /// Schema of the module.
        schema: String,
        /// The unmatched version.
        upto: i64,
    },
    /// `DATABASE_URL` is set but is not valid Unicode.
    #[error("DATABASE_URL is not valid unicode")]
    BadEnv,
}

/// Result of the database layer; the error defaults to [`enum@Error`].
pub type Result<T, E = Error> = std::result::Result<T, E>;

/// Whether a statement failed because a row with the same unique value exists (SQLSTATE 23505). Which
/// value is in the constraint's name, `e.as_database_error()?.constraint()`.
pub fn is_unique_violation(e: &sqlx::Error) -> bool {
    e.as_database_error()
        .is_some_and(sqlx::error::DatabaseError::is_unique_violation)
}
