//! Versioned SQLite index initialization and schema admission.

use rusqlite::{Connection, OptionalExtension, TransactionBehavior, config::DbConfig, params};
use std::error::Error;
use std::fmt::{self, Display, Formatter};

#[cfg(any(
    all(target_os = "macos", target_arch = "aarch64"),
    all(target_os = "linux", target_arch = "x86_64")
))]
mod publication;
#[cfg(any(
    all(target_os = "macos", target_arch = "aarch64"),
    all(target_os = "linux", target_arch = "x86_64")
))]
pub use publication::{
    CommittedEvidenceReference, ImportDelivery, IndexPublicationError, StoreEvidenceIndex,
};

const APPLICATION_ID: i32 = i32::from_be_bytes(*b"EQM1");

/// The initial local index version, independent of evidence and result schemas.
pub const EVIDENCE_INDEX_VERSION: i32 = 1;

// Keep each statement exact. Reopen checks it against SQLite's stored shape,
// including constraints, before handing the connection to index operations.
const V1_TABLES: [(&str, &str); 5] = [
    (
        "raw_objects",
        "CREATE TABLE raw_objects (
    digest BLOB PRIMARY KEY CHECK (length(digest) = 32),
    byte_length INTEGER NOT NULL CHECK (byte_length BETWEEN 1 AND 16777216)
) STRICT, WITHOUT ROWID",
    ),
    (
        "semantic_objects",
        "CREATE TABLE semantic_objects (
    digest BLOB PRIMARY KEY CHECK (length(digest) = 32)
) STRICT, WITHOUT ROWID",
    ),
    (
        "evidence_originals",
        "CREATE TABLE evidence_originals (
    raw_digest BLOB PRIMARY KEY REFERENCES raw_objects(digest),
    semantic_digest BLOB NOT NULL REFERENCES semantic_objects(digest)
) STRICT, WITHOUT ROWID",
    ),
    (
        "execution_attempts",
        "CREATE TABLE execution_attempts (
    id INTEGER PRIMARY KEY CHECK (id > 0),
    subject BLOB NOT NULL CHECK (length(subject) BETWEEN 1 AND 16777216),
    plan TEXT NOT NULL CHECK (length(CAST(plan AS BLOB)) BETWEEN 1 AND 255),
    campaign TEXT NOT NULL CHECK (length(CAST(campaign AS BLOB)) BETWEEN 1 AND 255),
    run TEXT NOT NULL CHECK (length(CAST(run AS BLOB)) BETWEEN 1 AND 255),
    logical_case TEXT NOT NULL CHECK (length(CAST(logical_case AS BLOB)) BETWEEN 1 AND 255),
    attempt TEXT NOT NULL CHECK (length(CAST(attempt AS BLOB)) BETWEEN 1 AND 255),
    UNIQUE (subject, plan, campaign, run, logical_case, attempt)
) STRICT",
    ),
    (
        "committed_evidence",
        "CREATE TABLE committed_evidence (
    attempt_id INTEGER NOT NULL REFERENCES execution_attempts(id),
    raw_digest BLOB NOT NULL REFERENCES evidence_originals(raw_digest),
    PRIMARY KEY (attempt_id, raw_digest)
) STRICT, WITHOUT ROWID",
    ),
];

/// Why a connection could not be admitted to the versioned evidence index.
#[derive(Debug)]
pub enum IndexSchemaError {
    /// The database header names a different application.
    ForeignApplication(i32),
    /// An unmarked database already contains version or schema data.
    UnmanagedDatabase,
    /// The application metadata names a version this writer cannot handle.
    UnsupportedVersion(i32),
    /// The actual schema disagrees with the declared version.
    SchemaMismatch,
    /// The connection did not enable foreign key enforcement.
    ForeignKeysDisabled,
    /// The connection bypasses the schema's CHECK constraints.
    ChecksDisabled,
    /// The local index requires UTF-8 storage for exact lineage byte bounds.
    UnsupportedEncoding,
    /// An SQLite operation failed before admission completed.
    Sqlite(rusqlite::Error),
}

impl Display for IndexSchemaError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        match self {
            Self::ForeignApplication(id) => write!(formatter, "foreign SQLite application ID {id}"),
            Self::UnmanagedDatabase => formatter.write_str("unmarked index database is not empty"),
            Self::UnsupportedVersion(version) => {
                write!(formatter, "unsupported evidence index version {version}")
            }
            Self::SchemaMismatch => {
                formatter.write_str("evidence index schema does not match its version")
            }
            Self::ForeignKeysDisabled => {
                formatter.write_str("evidence index needs foreign key enforcement")
            }
            Self::ChecksDisabled => formatter.write_str("evidence index needs CHECK constraints"),
            Self::UnsupportedEncoding => formatter.write_str("evidence index requires UTF-8"),
            Self::Sqlite(error) => {
                write!(formatter, "evidence index schema operation failed: {error}")
            }
        }
    }
}

impl Error for IndexSchemaError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Sqlite(error) => Some(error),
            _ => None,
        }
    }
}

impl From<rusqlite::Error> for IndexSchemaError {
    fn from(error: rusqlite::Error) -> Self {
        Self::Sqlite(error)
    }
}

/// SQLite connection admitted to the current evidence index schema.
pub struct SqliteEvidenceIndex {
    connection: Connection,
}

impl SqliteEvidenceIndex {
    /// Initializes an empty connection or validates the exact existing schema.
    ///
    /// The caller chooses and opens the destination. Initialization acquires
    /// an immediate transaction before inspecting or changing schema metadata.
    pub fn initialize(mut connection: Connection) -> Result<Self, IndexSchemaError> {
        if !connection.set_db_config(DbConfig::SQLITE_DBCONFIG_ENABLE_FKEY, true)? {
            return Err(IndexSchemaError::ForeignKeysDisabled);
        }
        connection.pragma_update(None, "ignore_check_constraints", false)?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        verify_connection(&transaction)?;
        let (application, version) = header(&transaction)?;
        if application == 0 {
            let populated: bool = transaction.query_row(
                "SELECT EXISTS(SELECT 1 FROM main.sqlite_schema)",
                [],
                |row| row.get(0),
            )?;
            if version != 0 || populated {
                return Err(IndexSchemaError::UnmanagedDatabase);
            }
            for (_, create) in V1_TABLES {
                transaction.execute_batch(create)?;
            }
            transaction.pragma_update(None, "application_id", APPLICATION_ID)?;
            transaction.pragma_update(None, "user_version", EVIDENCE_INDEX_VERSION)?;
        }
        verify_schema(&transaction)?;
        transaction.commit()?;
        Ok(Self { connection })
    }

    /// Validates the current schema in a consistent SQLite read transaction.
    pub fn check_schema(&mut self) -> Result<(), IndexSchemaError> {
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Deferred)?;
        verify_schema(&transaction)?;
        transaction.commit()?;
        Ok(())
    }
}

fn header(connection: &Connection) -> rusqlite::Result<(i32, i32)> {
    let application = connection.pragma_query_value(None, "application_id", |row| row.get(0))?;
    let version = connection.pragma_query_value(None, "user_version", |row| row.get(0))?;
    Ok((application, version))
}

fn verify_connection(connection: &Connection) -> Result<(), IndexSchemaError> {
    let encoding: String = connection.pragma_query_value(None, "encoding", |row| row.get(0))?;
    if encoding != "UTF-8" {
        return Err(IndexSchemaError::UnsupportedEncoding);
    }
    if !connection.db_config(DbConfig::SQLITE_DBCONFIG_ENABLE_FKEY)? {
        return Err(IndexSchemaError::ForeignKeysDisabled);
    }
    let ignore_checks: bool =
        connection.pragma_query_value(None, "ignore_check_constraints", |row| row.get(0))?;
    if ignore_checks {
        return Err(IndexSchemaError::ChecksDisabled);
    }
    Ok(())
}

fn verify_schema(connection: &Connection) -> Result<(), IndexSchemaError> {
    verify_connection(connection)?;
    let (application, version) = header(connection)?;
    if application != APPLICATION_ID {
        return Err(IndexSchemaError::ForeignApplication(application));
    }
    if version != EVIDENCE_INDEX_VERSION {
        return Err(IndexSchemaError::UnsupportedVersion(version));
    }
    let expected_count = V1_TABLES.len() as i64;
    let object_count: i64 = connection.query_row(
        "SELECT count(*) FROM (
            SELECT 1 FROM main.sqlite_schema WHERE name NOT GLOB 'sqlite_*' LIMIT ?1
        )",
        [expected_count + 1],
        |row| row.get(0),
    )?;
    if object_count != expected_count {
        return Err(IndexSchemaError::SchemaMismatch);
    }
    let mut table = connection
        .prepare("SELECT type = 'table' AND sql = ?2 FROM main.sqlite_schema WHERE name = ?1")?;
    for (name, expected) in V1_TABLES {
        if table
            .query_row(params![name, expected], |row| row.get(0))
            .optional()?
            != Some(true)
        {
            return Err(IndexSchemaError::SchemaMismatch);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use eqm_domain::{MAX_RAW_EVIDENCE_BYTES, PlanId, RawObjectDigest, SemanticEvidenceDigest};
    use rusqlite::ErrorCode;

    fn assert_constraint(result: rusqlite::Result<usize>) {
        assert!(
            matches!(result, Err(rusqlite::Error::SqliteFailure(error, _))
                if error.code == ErrorCode::ConstraintViolation)
        );
    }

    #[test]
    fn fresh_schema_and_reopened_writer_share_one_exact_version() -> Result<(), Box<dyn Error>> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("index.sqlite3");
        let mut index = SqliteEvidenceIndex::initialize(Connection::open(&path)?)?;
        assert_eq!(
            header(&index.connection)?,
            (APPLICATION_ID, EVIDENCE_INDEX_VERSION)
        );
        index.check_schema()?;
        drop(index);

        let mut reopened = SqliteEvidenceIndex::initialize(Connection::open(path)?)?;
        reopened.check_schema()?;
        assert!(
            reopened
                .connection
                .db_config(DbConfig::SQLITE_DBCONFIG_ENABLE_FKEY)?
        );
        Ok(())
    }

    #[test]
    fn utf8_schema_accepts_the_full_lineage_bound_and_refuses_utf16() -> Result<(), Box<dyn Error>>
    {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("utf16.sqlite3");
        let utf16 = Connection::open(&path)?;
        utf16.pragma_update(None, "encoding", "UTF-16le")?;
        assert!(matches!(
            SqliteEvidenceIndex::initialize(utf16),
            Err(IndexSchemaError::UnsupportedEncoding)
        ));
        let state = Connection::open(&path)?;
        assert_eq!(header(&state)?, (0, 0));
        let table_count: i64 =
            state.query_row("SELECT count(*) FROM main.sqlite_schema", [], |row| {
                row.get(0)
            })?;
        assert_eq!(table_count, 0);

        let index = SqliteEvidenceIndex::initialize(Connection::open_in_memory()?)?;
        let segment = "p".repeat(63);
        let plan = PlanId::new([segment.as_str(); 4].join("."))?;
        let insert = "INSERT INTO main.execution_attempts
            (subject, plan, campaign, run, logical_case, attempt)
            VALUES (X'01', ?1, 'campaign', 'run', 'case', 'attempt')";
        assert_eq!(index.connection.execute(insert, [plan.as_str()])?, 1);
        assert_constraint(index.connection.execute(insert, ["p".repeat(256)]));
        Ok(())
    }

    #[test]
    fn supplied_connection_cannot_disable_check_constraints() -> Result<(), Box<dyn Error>> {
        let connection = Connection::open_in_memory()?;
        connection.pragma_update(None, "ignore_check_constraints", true)?;
        let mut index = SqliteEvidenceIndex::initialize(connection)?;
        assert_constraint(
            index
                .connection
                .execute("INSERT INTO main.raw_objects VALUES (X'01', 1)", []),
        );
        index
            .connection
            .pragma_update(None, "ignore_check_constraints", true)?;
        assert!(matches!(
            index.check_schema(),
            Err(IndexSchemaError::ChecksDisabled)
        ));
        Ok(())
    }

    #[test]
    fn unowned_and_unmarked_databases_are_left_untouched() -> Result<(), Box<dyn Error>> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("foreign.sqlite3");
        for (application, version) in [(0, 0), (0, 3), (7, EVIDENCE_INDEX_VERSION)] {
            let connection = Connection::open(&path)?;
            connection.execute_batch(
                "CREATE TABLE IF NOT EXISTS other_data (value TEXT);
                 DELETE FROM other_data;
                 INSERT INTO other_data VALUES ('preserve');",
            )?;
            connection.pragma_update(None, "application_id", application)?;
            connection.pragma_update(None, "user_version", version)?;
            let rejected = SqliteEvidenceIndex::initialize(connection);
            if application == 0 {
                assert!(matches!(rejected, Err(IndexSchemaError::UnmanagedDatabase)));
            } else {
                assert!(matches!(
                    rejected,
                    Err(IndexSchemaError::ForeignApplication(7))
                ));
            }
            let verify = Connection::open(&path)?;
            assert_eq!(header(&verify)?, (application, version));
            let actual: String =
                verify.query_row("SELECT value FROM main.other_data", [], |row| row.get(0))?;
            assert_eq!(actual, "preserve");
        }
        Ok(())
    }

    #[test]
    fn mistaken_versions_and_changed_constraints_reject_writers() -> Result<(), Box<dyn Error>> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("index.sqlite3");
        let index = SqliteEvidenceIndex::initialize(Connection::open(&path)?)?;
        drop(index);
        for unsupported in [0, EVIDENCE_INDEX_VERSION + 1] {
            let state = Connection::open(&path)?;
            state.pragma_update(None, "user_version", unsupported)?;
            assert!(matches!(
                SqliteEvidenceIndex::initialize(state),
                Err(IndexSchemaError::UnsupportedVersion(actual)) if actual == unsupported
            ));
            assert_eq!(
                header(&Connection::open(&path)?)?,
                (APPLICATION_ID, unsupported)
            );
        }
        let state = Connection::open(&path)?;
        state.pragma_update(None, "user_version", EVIDENCE_INDEX_VERSION)?;
        state.execute_batch(
            "DROP TABLE main.committed_evidence;
             CREATE TABLE main.committed_evidence (attempt_id INTEGER, raw_digest BLOB);",
        )?;
        assert!(matches!(
            SqliteEvidenceIndex::initialize(state),
            Err(IndexSchemaError::SchemaMismatch)
        ));
        let verify = Connection::open(path)?;
        let table: String = verify.query_row(
            "SELECT sql FROM main.sqlite_schema WHERE name = 'committed_evidence'",
            [],
            |row| row.get(0),
        )?;
        assert_eq!(
            table,
            "CREATE TABLE committed_evidence (attempt_id INTEGER, raw_digest BLOB)"
        );
        Ok(())
    }

    #[test]
    fn checked_schema_preserves_raw_semantic_and_attempt_relations() -> Result<(), Box<dyn Error>> {
        let index = SqliteEvidenceIndex::initialize(Connection::open_in_memory()?)?;
        let connection = &index.connection;
        let first = RawObjectDigest::hash_content(b"{\"case\":1}").as_digest();
        let second = RawObjectDigest::hash_content(b"{ \"case\": 1 }").as_digest();
        let third = RawObjectDigest::hash_content(b"contradiction").as_digest();
        let same = SemanticEvidenceDigest::hash_content(b"assertion").as_digest();
        let different =
            SemanticEvidenceDigest::hash_content(b"contradictory assertion").as_digest();
        let add_raw = "INSERT INTO main.raw_objects VALUES (?1, ?2)";
        let add_semantic = "INSERT INTO main.semantic_objects VALUES (?1)";
        let relate = "INSERT INTO main.evidence_originals VALUES (?1, ?2)";
        let add_attempt = "INSERT INTO main.execution_attempts
            (subject, plan, campaign, run, logical_case, attempt)
            VALUES (?1, 'fixture.plan', 'fixture.campaign', 'fixture.run', 'fixture.case', 'fixture.attempt')";
        let commit_reference = "INSERT INTO main.committed_evidence VALUES (?1, ?2)";
        connection.execute(add_semantic, [same.as_bytes().as_slice()])?;
        connection.execute(add_semantic, [different.as_bytes().as_slice()])?;
        for (raw, semantic, byte_length) in [
            (first, same, 10),
            (second, same, 13),
            (third, different, 13),
        ] {
            connection.execute(add_raw, params![raw.as_bytes().as_slice(), byte_length])?;
            connection.execute(
                relate,
                params![raw.as_bytes().as_slice(), semantic.as_bytes().as_slice()],
            )?;
        }
        let subject = b"exact subject".as_slice();
        connection.execute(add_attempt, [subject])?;
        let attempt = connection.last_insert_rowid();
        connection.execute(
            commit_reference,
            params![attempt, first.as_bytes().as_slice()],
        )?;
        connection.execute(
            commit_reference,
            params![attempt, second.as_bytes().as_slice()],
        )?;
        let counts = |connection: &Connection| {
            connection.query_row(
                "SELECT count(*), count(DISTINCT semantic_digest)
                 FROM main.committed_evidence JOIN main.evidence_originals USING (raw_digest)
                 WHERE attempt_id = ?1",
                [attempt],
                |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)),
            )
        };
        assert_eq!(counts(connection)?, (2, 1));
        connection.execute(
            commit_reference,
            params![attempt, third.as_bytes().as_slice()],
        )?;
        assert_eq!(counts(connection)?, (3, 2));

        assert_constraint(connection.execute(add_attempt, [subject]));
        assert_constraint(connection.execute(
            commit_reference,
            params![attempt, first.as_bytes().as_slice()],
        ));
        assert_constraint(connection.execute(
            relate,
            params![first.as_bytes().as_slice(), different.as_bytes().as_slice()],
        ));
        let nonexistent = RawObjectDigest::hash_content(b"not committed").as_digest();
        assert_constraint(connection.execute(
            commit_reference,
            params![attempt, nonexistent.as_bytes().as_slice()],
        ));
        assert_constraint(connection.execute(
            commit_reference,
            params![99_i64, first.as_bytes().as_slice()],
        ));
        assert_constraint(connection.execute(
            add_raw,
            params![
                nonexistent.as_bytes().as_slice(),
                MAX_RAW_EVIDENCE_BYTES as i64 + 1
            ],
        ));
        assert_constraint(connection.execute(add_raw, params!["x".repeat(32), 1]));
        assert_eq!(counts(connection)?, (3, 2));
        Ok(())
    }
}
