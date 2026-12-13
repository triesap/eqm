//! Object-first publication of references in the local SQLite index.

use super::{IndexSchemaError, SqliteEvidenceIndex, verify_schema};
use crate::storage::{InstallError, InstalledEvidenceObject, StoreRootError, StoreRoots};
use eqm_domain::{EvidenceLineage, RawObjectDigest, SemanticEvidenceDigest, Sha256Digest};
use eqm_protocol::{AdmittedEvidenceV2, V2DtoError, canonical_evidence_subject_v2};
use rusqlite::{
    Connection, DEFAULT_NAME, FileControl, OpenFlags, OptionalExtension, TransactionBehavior,
    params,
};
use rustix::fd::OwnedFd;
use rustix::fs::{
    AtFlags, FileType, FlockOperation, Mode, OFlags, Stat, flock, fstat, openat, statat,
};
use rustix::io::Errno;
use rustix::process::geteuid;
use std::error::Error;
use std::fmt::{self, Display, Formatter};
use std::io;
use std::os::unix::fs::MetadataExt;

const DATABASE_NAME: &str = "evidence.sqlite3";

/// A checked original could not be made visible through the local index.
#[derive(Debug)]
pub enum IndexPublicationError {
    /// The configured store namespace is unavailable.
    Store(StoreRootError),
    /// A database entry or sidecar changed or is unsafe.
    UnsafeDatabase,
    /// Another connection is preparing the index.
    InitializationBusy,
    /// The installed receipt belongs to a different store.
    ForeignStore,
    /// The installed original is no longer available or exact.
    Object(InstallError),
    /// The admitted assertion does not match the installed bytes.
    ForeignOriginal,
    /// The index holds incompatible metadata for the same original.
    MetadataConflict,
    /// A committed reference has no recorded coordinates and was not
    /// created by this delivery.
    MissingCoordinates,
    /// A committed reference of the exact attempt lacks its original mapping.
    IncompleteReference,
    /// Index schema or connection configuration failed its validation.
    Schema(IndexSchemaError),
    /// The exact admission subject could not be encoded.
    Subject(V2DtoError),
    /// A filesystem check could not be completed.
    Io(io::Error),
}

impl Display for IndexPublicationError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        match self {
            Self::Store(error) => write!(formatter, "evidence store is unavailable: {error}"),
            Self::UnsafeDatabase => formatter.write_str("evidence index entry is unsafe"),
            Self::InitializationBusy => {
                formatter.write_str("evidence index initialization is busy")
            }
            Self::ForeignStore => {
                formatter.write_str("installed object belongs to a different store")
            }
            Self::Object(error) => write!(formatter, "installed original is unavailable: {error}"),
            Self::ForeignOriginal => {
                formatter.write_str("admitted assertion differs from installed original")
            }
            Self::MetadataConflict => {
                formatter.write_str("stored original identity has conflicting metadata")
            }
            Self::IncompleteReference => {
                formatter.write_str("committed reference of the attempt lacks its original")
            }
            Self::Schema(error) => {
                write!(formatter, "evidence index rejected the reference: {error}")
            }
            Self::Subject(error) => {
                write!(formatter, "evidence subject cannot be encoded: {error}")
            }
            Self::MissingCoordinates => {
                formatter.write_str("committed reference has no recorded coordinates")
            }
            Self::Io(error) => write!(formatter, "evidence index filesystem check failed: {error}"),
        }
    }
}

impl Error for IndexPublicationError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Store(error) => Some(error),
            Self::Object(error) => Some(error),
            Self::Schema(error) => Some(error),
            Self::Subject(error) => Some(error),
            Self::Io(error) => Some(error),
            _ => None,
        }
    }
}

impl From<rusqlite::Error> for IndexPublicationError {
    fn from(error: rusqlite::Error) -> Self {
        Self::Schema(IndexSchemaError::Sqlite(error))
    }
}

/// How the exact attempt had previously recorded the delivered assertion.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ImportDelivery {
    /// The attempt had no reference to this semantic assertion.
    NewAssertion,
    /// The same semantic assertion already had a different raw original.
    AlternateOriginal,
    /// The attempt already referenced this exact original.
    ExactReplay,
}

/// Identities and attempt state observed in a committed local index transaction.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CommittedEvidenceReference {
    raw: RawObjectDigest,
    semantic: SemanticEvidenceDigest,
    delivery: ImportDelivery,
    attempt_conflicted: bool,
}

impl CommittedEvidenceReference {
    /// Exact original-byte identity in the committed reference.
    #[must_use]
    pub const fn raw(&self) -> RawObjectDigest {
        self.raw
    }

    /// Admitted normalized identity in the committed reference.
    #[must_use]
    pub const fn semantic(&self) -> SemanticEvidenceDigest {
        self.semantic
    }

    /// Delivery classification within this exact attempt.
    #[must_use]
    pub const fn delivery(&self) -> ImportDelivery {
        self.delivery
    }

    /// Whether multiple semantic assertions are committed for this attempt.
    #[must_use]
    pub const fn attempt_conflicted(&self) -> bool {
        self.attempt_conflicted
    }
}

/// A versioned writer tied to the selected native store and database entry.
pub struct StoreEvidenceIndex<'a> {
    pub(super) store: &'a StoreRoots,
    pub(super) database: Stat,
    pub(super) index: SqliteEvidenceIndex,
}

impl<'a> StoreEvidenceIndex<'a> {
    /// Opens or initializes the index beneath the retained private directory.
    ///
    /// The generated filename is opened without URI processing or symlink
    /// following. The connection uses full synchronization. WAL policy and
    /// actual worker isolation are verified through separate host gates.
    pub fn open(store: &'a StoreRoots) -> Result<Self, IndexPublicationError> {
        PreparedDatabase::prepare(store)?.open()
    }

    /// Commits one exact checked assertion for a durably installed original.
    ///
    /// Exact bytes and their typed admission precede database mutation. The
    /// returned reference confers neither verification nor release authority.
    pub fn commit_original(
        &mut self,
        installed: &InstalledEvidenceObject<'_>,
        admitted: &AdmittedEvidenceV2,
    ) -> Result<CommittedEvidenceReference, IndexPublicationError> {
        if !same_store(self.store, installed.store())? {
            return Err(IndexPublicationError::ForeignStore);
        }
        let original = installed
            .read_original()
            .map_err(IndexPublicationError::Object)?;
        if original.digest() != admitted.raw_identity() || original.bytes() != admitted.raw_bytes()
        {
            return Err(IndexPublicationError::ForeignOriginal);
        }
        let subject = canonical_evidence_subject_v2(admitted.result().subject())
            .map_err(IndexPublicationError::Subject)?;
        let (specification, policy) = result_coordinates(admitted);
        let reference = ImportReference {
            raw: original.digest(),
            semantic: admitted.semantic_identity(),
            byte_length: installed.byte_len().get() as i64,
            subject: &subject,
            lineage: admitted.lineage(),
            specification,
            policy,
        };
        let store = self.store;
        let database = &self.database;
        check_current_database(store, database, &self.index.connection)?;
        installed
            .check_published_name()
            .map_err(IndexPublicationError::Object)?;
        let transaction = self
            .index
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        verify_schema(&transaction).map_err(IndexPublicationError::Schema)?;
        let receipt = insert_reference(&transaction, &reference)?;
        check_current_database(store, database, &transaction)?;
        installed
            .check_published_name()
            .map_err(IndexPublicationError::Object)?;
        transaction.commit()?;
        Ok(receipt)
    }
}

struct PreparedDatabase<'a> {
    store: &'a StoreRoots,
    database: Stat,
    _lock: OwnedFd,
}

impl<'a> PreparedDatabase<'a> {
    fn prepare(store: &'a StoreRoots) -> Result<Self, IndexPublicationError> {
        store
            .index_directory()
            .map_err(IndexPublicationError::Store)?;
        // A separate directory descriptor coordinates the initial raw file
        // creation. Closing a raw descriptor for an open SQLite file can
        // release that process's SQLite locks, so existing files are stat-only.
        let lock = openat(
            store.index(),
            ".",
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(|error| IndexPublicationError::Io(error.into()))?;
        match flock(&lock, FlockOperation::NonBlockingLockExclusive) {
            Ok(()) => {}
            Err(Errno::WOULDBLOCK) => return Err(IndexPublicationError::InitializationBusy),
            Err(error) => return Err(IndexPublicationError::Io(error.into())),
        }
        let database = match inspect_entries(store)? {
            Some(database) => database,
            None => {
                let file = openat(
                    &lock,
                    DATABASE_NAME,
                    OFlags::WRONLY
                        | OFlags::CREATE
                        | OFlags::EXCL
                        | OFlags::NOFOLLOW
                        | OFlags::CLOEXEC,
                    Mode::RUSR | Mode::WUSR,
                )
                .map_err(|error| IndexPublicationError::Io(error.into()))?;
                fstat(&file).map_err(|error| IndexPublicationError::Io(error.into()))?
            }
        };
        Ok(Self {
            store,
            database,
            _lock: lock,
        })
    }

    fn open(self) -> Result<StoreEvidenceIndex<'a>, IndexPublicationError> {
        let store = self.store;
        let directory = store
            .index_directory()
            .map_err(IndexPublicationError::Store)?;
        check_named_database(store, &self.database)?;
        let flags = OpenFlags::SQLITE_OPEN_READ_WRITE
            | OpenFlags::SQLITE_OPEN_NO_MUTEX
            | OpenFlags::SQLITE_OPEN_NOFOLLOW;
        let connection = Connection::open_with_flags(directory.join(DATABASE_NAME), flags)?;
        check_current_database(store, &self.database, &connection)?;
        connection.pragma_update(None, "synchronous", "FULL")?;
        #[cfg(target_os = "macos")]
        connection.pragma_update(None, "fullfsync", true)?;
        let index =
            SqliteEvidenceIndex::initialize(connection).map_err(IndexPublicationError::Schema)?;
        check_current_database(store, &self.database, &index.connection)?;
        Ok(StoreEvidenceIndex {
            store,
            database: self.database,
            index,
        })
    }
}

pub(super) fn same_store(
    left: &StoreRoots,
    right: &StoreRoots,
) -> Result<bool, IndexPublicationError> {
    for (a, b) in [
        (left.root(), right.root()),
        (left.objects(), right.objects()),
        (left.index(), right.index()),
    ] {
        let a = a.metadata().map_err(IndexPublicationError::Io)?;
        let b = b.metadata().map_err(IndexPublicationError::Io)?;
        if (a.dev(), a.ino()) != (b.dev(), b.ino()) {
            return Ok(false);
        }
    }
    Ok(true)
}

fn same_entry(left: &Stat, right: &Stat) -> bool {
    (left.st_dev, left.st_ino) == (right.st_dev, right.st_ino)
}

fn inspect_entries(store: &StoreRoots) -> Result<Option<Stat>, IndexPublicationError> {
    let mut database = None;
    for name in [
        DATABASE_NAME,
        "evidence.sqlite3-journal",
        "evidence.sqlite3-wal",
        "evidence.sqlite3-shm",
    ] {
        let entry = match statat(store.index(), name, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(entry) => entry,
            Err(Errno::NOENT) => continue,
            Err(error) => return Err(IndexPublicationError::Io(error.into())),
        };
        if FileType::from_raw_mode(entry.st_mode) != FileType::RegularFile
            || entry.st_uid != geteuid().as_raw()
            || entry.st_mode & 0o022 != 0
            || entry.st_nlink != 1
        {
            return Err(IndexPublicationError::UnsafeDatabase);
        }
        if name == DATABASE_NAME {
            database = Some(entry);
        }
    }
    Ok(database)
}

pub(super) fn check_current_database(
    store: &StoreRoots,
    expected: &Stat,
    connection: &Connection,
) -> Result<(), IndexPublicationError> {
    store
        .index_directory()
        .map_err(IndexPublicationError::Store)?;
    check_named_database(store, expected)?;
    let mut moved = 0;
    connection.file_control(DEFAULT_NAME, FileControl::HasMoved(&mut moved))?;
    if moved != 0 {
        return Err(IndexPublicationError::UnsafeDatabase);
    }
    Ok(())
}

fn check_named_database(store: &StoreRoots, expected: &Stat) -> Result<(), IndexPublicationError> {
    if inspect_entries(store)?.is_some_and(|actual| same_entry(&actual, expected)) {
        Ok(())
    } else {
        Err(IndexPublicationError::UnsafeDatabase)
    }
}

struct ImportReference<'a> {
    raw: RawObjectDigest,
    semantic: SemanticEvidenceDigest,
    byte_length: i64,
    subject: &'a [u8],
    lineage: &'a EvidenceLineage,
    specification: Sha256Digest,
    policy: Sha256Digest,
}

/// Exact coordinate identities of one admitted result: its typed evidence
/// specification and its typed selected policy, which covers the profile
/// selection. Both are the identities admission already established.
pub(super) fn result_coordinates(admitted: &AdmittedEvidenceV2) -> (Sha256Digest, Sha256Digest) {
    (
        admitted.evidence_spec_digest().as_digest(),
        admitted.policy_digest().as_digest(),
    )
}

pub(super) fn record_raw_object(
    connection: &Connection,
    raw: &[u8],
    expected_length: i64,
) -> Result<(), IndexPublicationError> {
    connection.execute(
        "INSERT INTO main.raw_objects VALUES (?1, ?2) ON CONFLICT(digest) DO NOTHING",
        params![raw, expected_length],
    )?;
    let byte_length: i64 = connection.query_row(
        "SELECT byte_length FROM main.raw_objects WHERE digest = ?1",
        [raw],
        |row| row.get(0),
    )?;
    if byte_length != expected_length {
        return Err(IndexPublicationError::MetadataConflict);
    }
    Ok(())
}

fn insert_reference(
    transaction: &rusqlite::Transaction<'_>,
    reference: &ImportReference<'_>,
) -> Result<CommittedEvidenceReference, IndexPublicationError> {
    let raw_digest = reference.raw.as_digest();
    let raw = raw_digest.as_bytes().as_slice();
    let semantic_digest = reference.semantic.as_digest();
    let semantic = semantic_digest.as_bytes().as_slice();
    record_raw_object(transaction, raw, reference.byte_length)?;
    transaction.execute(
        "INSERT INTO main.semantic_objects VALUES (?1) ON CONFLICT(digest) DO NOTHING",
        [semantic],
    )?;
    let plan = reference.lineage.plan().as_str();
    let campaign = reference.lineage.campaign().as_str();
    let run = reference.lineage.run().as_str();
    let logical_case = reference.lineage.logical_case().as_str();
    let attempt = reference.lineage.attempt().as_str();
    let coordinate = params![
        reference.subject,
        plan,
        campaign,
        run,
        logical_case,
        attempt
    ];
    transaction.execute(
        "INSERT INTO main.execution_attempts (subject, plan, campaign, run, logical_case, attempt)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)
         ON CONFLICT(subject, plan, campaign, run, logical_case, attempt) DO NOTHING",
        coordinate,
    )?;
    let attempt_id: i64 = transaction.query_row(
        "SELECT id FROM main.execution_attempts WHERE subject = ?1 AND plan = ?2 AND campaign = ?3
           AND run = ?4 AND logical_case = ?5 AND attempt = ?6",
        coordinate,
        |row| row.get(0),
    )?;
    // Every reference already committed for this attempt must resolve to one
    // exact original. No original mapping is written before this check, so a
    // replay cannot silently repair an unresolved reference.
    let (committed, resolvable) = transaction.query_row(
        "SELECT (
             SELECT count(*) FROM main.committed_evidence WHERE attempt_id = ?1
         ), (
             SELECT count(*) FROM main.committed_evidence AS ref
             JOIN main.evidence_originals AS original USING (raw_digest)
             WHERE ref.attempt_id = ?1
         )",
        [attempt_id],
        |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)),
    )?;
    if committed != resolvable {
        return Err(IndexPublicationError::IncompleteReference);
    }
    transaction.execute(
        "INSERT INTO main.evidence_originals VALUES (?1, ?2)
         ON CONFLICT(raw_digest) DO NOTHING",
        params![raw, semantic],
    )?;
    let mapping_matches: bool = transaction.query_row(
        "SELECT semantic_digest = ?2 FROM main.evidence_originals WHERE raw_digest = ?1",
        params![raw, semantic],
        |row| row.get(0),
    )?;
    if !mapping_matches {
        return Err(IndexPublicationError::MetadataConflict);
    }
    let inserted = transaction.execute(
        "INSERT INTO main.committed_evidence (attempt_id, raw_digest) VALUES (?1, ?2)
         ON CONFLICT(attempt_id, raw_digest) DO NOTHING",
        params![attempt_id, raw],
    )?;
    // One exact reference carries one exact specification and selected
    // policy. A replay must state the same coordinates as its first delivery,
    // and a reference committed before coordinates were recorded is not
    // completed by a replay: rebuild owns that.
    let coordinates = params![
        attempt_id,
        raw,
        reference.specification.as_bytes().as_slice(),
        reference.policy.as_bytes().as_slice()
    ];
    let recorded: Option<bool> = transaction
        .query_row(
            "SELECT specification_digest = ?3 AND policy_digest = ?4
               FROM main.evidence_coordinates WHERE attempt_id = ?1 AND raw_digest = ?2",
            coordinates,
            |row| row.get(0),
        )
        .optional()?;
    match recorded {
        Some(true) => {}
        Some(false) => return Err(IndexPublicationError::MetadataConflict),
        None if inserted == 0 => return Err(IndexPublicationError::MissingCoordinates),
        None => {
            transaction.execute(
                "INSERT INTO main.evidence_coordinates
                     (attempt_id, raw_digest, specification_digest, policy_digest)
                 VALUES (?1, ?2, ?3, ?4)",
                coordinates,
            )?;
        }
    }
    let (has_alternate, attempt_conflicted) = transaction.query_row(
        "SELECT EXISTS (
             SELECT 1 FROM main.committed_evidence AS ref
             JOIN main.evidence_originals AS original USING (raw_digest)
             WHERE ref.attempt_id = ?1 AND original.semantic_digest = ?2
                   AND ref.raw_digest <> ?3
         ), EXISTS (
             SELECT 1 FROM main.committed_evidence AS ref
             JOIN main.evidence_originals AS original USING (raw_digest)
             WHERE ref.attempt_id = ?1 AND original.semantic_digest <> ?2
         )",
        params![attempt_id, semantic, raw],
        |row| Ok((row.get::<_, bool>(0)?, row.get::<_, bool>(1)?)),
    )?;
    let delivery = if inserted == 0 {
        ImportDelivery::ExactReplay
    } else if has_alternate {
        ImportDelivery::AlternateOriginal
    } else {
        ImportDelivery::NewAssertion
    };
    Ok(CommittedEvidenceReference {
        raw: reference.raw,
        semantic: reference.semantic,
        delivery,
        attempt_conflicted,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::{
        StoreLocation, initialize_store_roots, install_staged_evidence_object,
        stage_evidence_object,
    };
    use eqm_domain::{AttemptId, CampaignId, EvidenceLineageParts, LogicalCaseId, PlanId, RunId};
    use std::fs::{self, File};
    use std::num::NonZeroUsize;
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};

    #[test]
    fn replaced_index_directory_receives_no_database() -> Result<(), Box<dyn Error>> {
        let fixture = tempfile::tempdir()?;
        let root = fixture.path().canonicalize()?;
        let store = initialize_store_roots(StoreLocation::Development { repository: &root })?;
        let directory = store.index_directory()?;
        let prepared = PreparedDatabase::prepare(&store)?;
        assert!(matches!(
            StoreEvidenceIndex::open(&store),
            Err(IndexPublicationError::InitializationBusy)
        ));
        let parked = root.join("parked-index");
        fs::rename(&directory, &parked)?;
        fs::DirBuilder::new().mode(0o700).create(&directory)?;
        assert!(matches!(
            prepared.open(),
            Err(IndexPublicationError::Store(
                StoreRootError::NamespaceChanged
            ))
        ));
        assert!(fs::read_dir(&directory)?.next().is_none());
        let original = fs::metadata(parked.join(DATABASE_NAME))?;
        assert_eq!(original.len(), 0);
        assert_eq!(original.permissions().mode() & 0o777, 0o600);
        Ok(())
    }

    #[test]
    fn connection_identity_is_checked_against_the_current_name() -> Result<(), Box<dyn Error>> {
        let fixture = tempfile::tempdir()?;
        let root = fixture.path().canonicalize()?;
        let store = initialize_store_roots(StoreLocation::Development { repository: &root })?;
        let writer = StoreEvidenceIndex::open(&store)?;
        let database = store.index_directory()?.join(DATABASE_NAME);
        fs::rename(&database, root.join("parked-database"))?;
        fs::write(&database, b"replacement")?;
        let current = inspect_entries(&store)?.ok_or("missing replacement")?;
        assert!(matches!(
            check_current_database(&store, &current, &writer.index.connection),
            Err(IndexPublicationError::UnsafeDatabase)
        ));
        assert_eq!(fs::read(&database)?, b"replacement");
        Ok(())
    }

    fn assert_empty(connection: &Connection) -> rusqlite::Result<()> {
        let counts = connection.query_row(
            "SELECT (SELECT count(*) FROM main.raw_objects),
                    (SELECT count(*) FROM main.semantic_objects),
                    (SELECT count(*) FROM main.evidence_originals),
                    (SELECT count(*) FROM main.execution_attempts),
                    (SELECT count(*) FROM main.committed_evidence)",
            [],
            |row| {
                Ok([
                    row.get::<_, i64>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, i64>(3)?,
                    row.get::<_, i64>(4)?,
                ])
            },
        )?;
        assert_eq!(counts, [0; 5]);
        Ok(())
    }

    #[test]
    fn coordinates_are_recorded_once_and_never_completed_by_a_replay() -> Result<(), Box<dyn Error>>
    {
        let directory = tempfile::tempdir()?;
        let root = directory.path().canonicalize()?;
        let store = initialize_store_roots(StoreLocation::Development { repository: &root })?;
        let bytes = b"original bytes";
        let path = root.join("input");
        fs::write(&path, bytes)?;
        let limit = NonZeroUsize::new(bytes.len()).ok_or("fixture size")?;
        let staged = stage_evidence_object(&store, &File::open(&path)?, limit)?;
        let installed = install_staged_evidence_object(&staged)?;
        let mut writer = StoreEvidenceIndex::open(&store)?;
        let lineage = EvidenceLineage::from_parts(EvidenceLineageParts {
            plan: Some(PlanId::new("fixture.plan")?),
            campaign: Some(CampaignId::new("fixture.campaign")?),
            run: Some(RunId::new("fixture.run")?),
            logical_case: Some(LogicalCaseId::new("fixture.case")?),
            attempt: Some(AttemptId::new("fixture.attempt")?),
        })?;
        let mut reference = ImportReference {
            raw: installed.digest(),
            semantic: SemanticEvidenceDigest::hash_content(b"schema fixture assertion"),
            byte_length: installed.byte_len().get() as i64,
            subject: b"schema fixture subject",
            lineage: &lineage,
            specification: Sha256Digest::hash_content(b"specification fixture"),
            policy: Sha256Digest::hash_content(b"policy"),
        };
        let insert = |writer: &mut StoreEvidenceIndex<'_>, reference: &ImportReference<'_>| {
            let transaction = writer
                .index
                .connection
                .transaction_with_behavior(TransactionBehavior::Immediate)?;
            verify_schema(&transaction).map_err(IndexPublicationError::Schema)?;
            let receipt = insert_reference(&transaction, reference)?;
            transaction.commit().map_err(IndexPublicationError::from)?;
            Ok::<_, IndexPublicationError>(receipt)
        };
        assert_eq!(
            insert(&mut writer, &reference)?.delivery,
            ImportDelivery::NewAssertion
        );
        assert_eq!(
            insert(&mut writer, &reference)?.delivery,
            ImportDelivery::ExactReplay
        );
        let coordinates = |connection: &Connection| -> rusqlite::Result<i64> {
            connection.query_row(
                "SELECT count(*) FROM main.evidence_coordinates WHERE attempt_id = (
                     SELECT id FROM main.execution_attempts WHERE run = 'fixture.run')",
                [],
                |row| row.get(0),
            )
        };
        assert_eq!(coordinates(&writer.index.connection)?, 1);
        // A replay that states other coordinates changes nothing.
        reference.policy = Sha256Digest::hash_content(b"other policy");
        assert!(matches!(
            insert(&mut writer, &reference),
            Err(IndexPublicationError::MetadataConflict)
        ));
        reference.policy = Sha256Digest::hash_content(b"policy");
        // A reference committed before coordinates were recorded is not
        // completed by a replay.
        writer
            .index
            .connection
            .pragma_update(None, "foreign_keys", false)?;
        writer
            .index
            .connection
            .execute("DELETE FROM main.evidence_coordinates", [])?;
        writer
            .index
            .connection
            .pragma_update(None, "foreign_keys", true)?;
        assert!(matches!(
            insert(&mut writer, &reference),
            Err(IndexPublicationError::MissingCoordinates)
        ));
        assert_eq!(coordinates(&writer.index.connection)?, 0);
        Ok(())
    }

    #[test]
    fn interruption_before_commit_leaves_only_an_unindexed_original() -> Result<(), Box<dyn Error>>
    {
        let directory = tempfile::tempdir()?;
        let root = directory.path().canonicalize()?;
        let store = initialize_store_roots(StoreLocation::Development { repository: &root })?;
        let bytes = b"original bytes";
        let path = root.join("input");
        fs::write(&path, bytes)?;
        let limit = NonZeroUsize::new(bytes.len()).ok_or("fixture size")?;
        let staged = stage_evidence_object(&store, &File::open(path)?, limit)?;
        let installed = install_staged_evidence_object(&staged)?;
        let mut writer = StoreEvidenceIndex::open(&store)?;
        let lineage = EvidenceLineage::from_parts(EvidenceLineageParts {
            plan: Some(PlanId::new("fixture.plan")?),
            campaign: Some(CampaignId::new("fixture.campaign")?),
            run: Some(RunId::new("fixture.run")?),
            logical_case: Some(LogicalCaseId::new("fixture.case")?),
            attempt: Some(AttemptId::new("fixture.attempt")?),
        })?;
        let reference = ImportReference {
            raw: installed.digest(),
            semantic: SemanticEvidenceDigest::hash_content(b"schema fixture assertion"),
            byte_length: installed.byte_len().get() as i64,
            subject: b"schema fixture subject",
            lineage: &lineage,
            specification: Sha256Digest::hash_content(b"specification fixture"),
            policy: Sha256Digest::hash_content(b"policy"),
        };
        let observer = Connection::open(store.index_directory()?.join(DATABASE_NAME))?;
        let transaction = writer
            .index
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        verify_schema(&transaction)?;
        insert_reference(&transaction, &reference)?;
        let pending: i64 =
            transaction.query_row("SELECT count(*) FROM main.committed_evidence", [], |row| {
                row.get(0)
            })?;
        assert_eq!(pending, 1);
        assert_empty(&observer)?;
        drop(transaction);
        drop(writer);
        drop(observer);

        let reopened = StoreEvidenceIndex::open(&store)?;
        assert_empty(&reopened.index.connection)?;
        assert_eq!(installed.read_original()?.bytes(), bytes);
        Ok(())
    }
}
