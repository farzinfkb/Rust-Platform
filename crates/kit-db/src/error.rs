/// Errors from the database layer.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("database error: {0}")]
    Sqlx(#[from] sqlx::Error),
    #[error("invalid schema name {0:?}: must match [a-z][a-z0-9_]{{0,62}}")]
    InvalidSchema(String),
    #[error(
        "schema {schema:?}: migration versions must be strictly increasing (got {version} after {previous})"
    )]
    VersionsNotIncreasing {
        schema: String,
        previous: i64,
        version: i64,
    },
    #[error("schema {schema:?}: migration version {version} must be positive")]
    InvalidVersion { schema: String, version: i64 },
    #[error("schema {schema:?}: applied migration {version} ({name}) changed (checksum mismatch)")]
    ChecksumMismatch {
        schema: String,
        version: i64,
        name: String,
    },
    #[error("schema {schema:?}: applied migration {version} ({name}) is no longer declared")]
    AppliedMissing {
        schema: String,
        version: i64,
        name: String,
    },
    #[error(
        "schema {schema:?}: pending migration {version} is not newer than applied version {applied}"
    )]
    PendingNotNewer {
        schema: String,
        version: i64,
        applied: i64,
    },
    #[error("schema {schema:?}: duplicate module in migrate() call")]
    DuplicateSchema { schema: String },
    #[error("schema {schema:?}: migration {version} ({name}) failed: {source}")]
    MigrationFailed {
        schema: String,
        version: i64,
        name: String,
        #[source]
        source: sqlx::Error,
    },
    #[error("schema {schema:?}: baseline upto {upto} is not a declared migration version")]
    InvalidBaseline { schema: String, upto: i64 },
    #[error("DATABASE_URL is not valid unicode")]
    BadEnv,
}

pub type Result<T, E = Error> = std::result::Result<T, E>;
