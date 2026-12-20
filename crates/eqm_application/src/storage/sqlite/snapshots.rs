//! Consistent read snapshots of the committed evidence references.

use super::publication::check_current_database;
use super::{IndexPublicationError, StoreEvidenceIndex, verify_schema};
use crate::storage::{
    InstallError, PublicationPinError, StoreRoots,
    objects::{read_installed_original, read_installed_original_named},
    retention::PublicationPin,
};
use eqm_domain::{MAX_RAW_EVIDENCE_BYTES, RawEvidenceObject, RawObjectDigest, Sha256Digest};
use rusqlite::{Connection, TransactionBehavior};
use std::error::Error;
use std::fmt::{self, Display, Formatter};
use std::num::NonZeroUsize;
use std::os::unix::fs::MetadataExt;

/// One committed evidence reference as read in a snapshot.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SnapshotReference {
    attempt: i64,
    raw: RawObjectDigest,
    semantic: Sha256Digest,
    byte_length: NonZeroUsize,
}

impl SnapshotReference {
    /// Stored identifier of the exact execution attempt.
    #[must_use]
    pub const fn attempt(&self) -> i64 {
        self.attempt
    }

    /// Exact original-byte identity of the committed evidence.
    #[must_use]
    pub const fn raw(&self) -> RawObjectDigest {
        self.raw
    }

    /// Recorded normalized identity of the committed evidence, as stored.
    #[must_use]
    pub const fn semantic(&self) -> Sha256Digest {
        self.semantic
    }

    /// Recorded length of the original.
    #[must_use]
    pub const fn byte_length(&self) -> NonZeroUsize {
        self.byte_length
    }
}

/// One consistent state of the committed evidence references.
///
/// The generation digest is derived inside the read transaction from every
/// committed reference in attempt and original order. Two snapshots with one
/// generation hold exactly the same references, and a later commit that
/// changes the reference set yields a different generation. The snapshot owns
/// its data and retains a live publication pin until the last clone is dropped.
#[derive(Clone, Debug)]
pub struct EvidenceSnapshot {
    generation: Sha256Digest,
    identity: StoreIdentity,
    references: Vec<SnapshotReference>,
    _pin: PublicationPin,
}

impl PartialEq for EvidenceSnapshot {
    fn eq(&self, other: &Self) -> bool {
        self.generation == other.generation
            && self.identity == other.identity
            && self.references == other.references
    }
}

impl Eq for EvidenceSnapshot {}

impl EvidenceSnapshot {
    /// Digest of the exact committed reference set that was read.
    #[must_use]
    pub const fn generation(&self) -> Sha256Digest {
        self.generation
    }

    /// Every committed reference of this generation, in attempt and original
    /// order.
    #[must_use]
    pub fn references(&self) -> &[SnapshotReference] {
        &self.references
    }

    /// Loads one referenced original from the retained store within a byte
    /// budget. The store must be the one the snapshot was read from; a store
    /// that merely holds equal bytes is refused.
    pub fn load(
        &self,
        store: &StoreRoots,
        reference: &SnapshotReference,
        limit: NonZeroUsize,
    ) -> Result<RawEvidenceObject, SnapshotError> {
        if store_identity(store)? != self.identity {
            return Err(SnapshotError::ForeignStore);
        }
        if !self.references.iter().any(|held| held == reference) {
            return Err(SnapshotError::ForeignReference);
        }
        if limit < reference.byte_length {
            return Err(SnapshotError::LimitExceeded);
        }
        read_installed_original(store, reference.raw, reference.byte_length)
            .map_err(SnapshotError::Object)
    }
}

/// A consistent snapshot could not be read or loaded.
#[derive(Debug)]
pub enum SnapshotError {
    /// Reclamation exclusion prevented a live reader pin.
    PublicationPin(PublicationPinError),
    /// The index, schema or exact object metadata failed validation.
    Index(IndexPublicationError),
    /// A referenced installed original is missing, changed or unreadable.
    Object(InstallError),
    /// The index holds more committed references than the requested bound.
    TooManyReferences,
    /// The requested original exceeds the byte budget.
    LimitExceeded,
    /// The reference is not part of this snapshot.
    ForeignReference,
    /// The store is not the one this snapshot was read from.
    ForeignStore,
}

impl Display for SnapshotError {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        match self {
            Self::PublicationPin(error) => write!(f, "cannot protect evidence snapshot: {error}"),
            Self::Index(error) => write!(f, "evidence snapshot index unavailable: {error}"),
            Self::Object(error) => {
                write!(f, "evidence snapshot original unavailable: {error}")
            }
            Self::TooManyReferences => f.write_str("evidence snapshot exceeds its reference bound"),
            Self::LimitExceeded => f.write_str("evidence original exceeds the read budget"),
            Self::ForeignReference => f.write_str("reference is not part of this snapshot"),
            Self::ForeignStore => f.write_str("snapshot belongs to a different store"),
        }
    }
}

impl Error for SnapshotError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::PublicationPin(error) => Some(error),
            Self::Index(error) => Some(error),
            Self::Object(error) => Some(error),
            _ => None,
        }
    }
}

impl From<super::IndexSchemaError> for SnapshotError {
    fn from(error: super::IndexSchemaError) -> Self {
        match &error {
            super::IndexSchemaError::Sqlite(sqlite) if super::contention::is_busy(sqlite) => {
                Self::Index(IndexPublicationError::Busy)
            }
            _ => Self::Index(IndexPublicationError::Schema(error)),
        }
    }
}

impl From<IndexPublicationError> for SnapshotError {
    fn from(error: IndexPublicationError) -> Self {
        Self::Index(error)
    }
}

impl From<rusqlite::Error> for SnapshotError {
    fn from(error: rusqlite::Error) -> Self {
        IndexPublicationError::from(error).into()
    }
}

/// One bounded snapshot of the committed evidence references.
///
/// The reference rows are read in a single deferred transaction. Every
/// referenced installed original is then opened and read by exact digest from
/// the immutable object store, so a missing or changed original fails the whole
/// snapshot explicitly. Nothing is returned when any reference is incomplete.
pub fn read_evidence_snapshot(
    index: &mut StoreEvidenceIndex<'_>,
    max_references: usize,
) -> Result<EvidenceSnapshot, SnapshotError> {
    let _deadline = index.deadline.start(index.busy_budget().duration());
    let store = index.store;
    let pin = PublicationPin::acquire(store).map_err(SnapshotError::PublicationPin)?;
    check_current_database(store, &index.database, &index.index.connection)?;
    let transaction = index
        .index
        .connection
        .transaction_with_behavior(TransactionBehavior::Deferred)?;
    verify_schema(&transaction).map_err(SnapshotError::from)?;
    let (generation, recorded) = read_snapshot_rows(&transaction, max_references)?;
    check_current_database(store, &index.database, &transaction)?;
    transaction.commit()?;
    let identity = store_identity(store)?;

    // The retained originals are immutable and can be loaded after the read
    // transaction while the pin prevents reclamation.
    let mut references = Vec::with_capacity(recorded.len());
    for row in recorded {
        let original = read_installed_original_named(store, row.raw, row.byte_length)
            .map_err(SnapshotError::Object)?;
        references.push(row.reference(&original));
    }
    Ok(EvidenceSnapshot {
        generation,
        identity,
        references,
        _pin: pin,
    })
}

pub(super) struct SnapshotRow {
    pub(super) raw: Sha256Digest,
    pub(super) byte_length: NonZeroUsize,
    pub(super) attempt: i64,
    pub(super) semantic: Sha256Digest,
}

impl SnapshotRow {
    pub(super) fn reference(&self, original: &RawEvidenceObject) -> SnapshotReference {
        SnapshotReference {
            attempt: self.attempt,
            raw: original.digest(),
            semantic: self.semantic,
            byte_length: self.byte_length,
        }
    }
}

pub(super) fn read_snapshot_rows(
    connection: &Connection,
    max_references: usize,
) -> Result<(Sha256Digest, Vec<SnapshotRow>), SnapshotError> {
    let mut statement = connection.prepare(
        "SELECT committed.attempt_id, committed.raw_digest, original.semantic_digest,
                object.byte_length
         FROM main.committed_evidence AS committed
         LEFT JOIN main.evidence_originals AS original ON original.raw_digest = committed.raw_digest
         LEFT JOIN main.raw_objects AS object ON object.digest = committed.raw_digest
         ORDER BY committed.attempt_id, committed.raw_digest",
    )?;
    let rows = statement.query_map([], |row| {
        Ok((
            row.get::<_, i64>(0)?,
            row.get::<_, Vec<u8>>(1)?,
            row.get::<_, Option<Vec<u8>>>(2)?,
            row.get::<_, Option<i64>>(3)?,
        ))
    })?;
    let mut recorded = Vec::new();
    for row in rows {
        let (attempt, raw, semantic, length) = row?;
        // A committed row whose original mapping is absent is incomplete.
        let semantic = semantic.ok_or(IndexPublicationError::IncompleteReference)?;
        if recorded.len() == max_references {
            return Err(SnapshotError::TooManyReferences);
        }
        let to_digest = |bytes: Vec<u8>| -> Result<[u8; 32], SnapshotError> {
            bytes
                .as_slice()
                .try_into()
                .map_err(|_| IndexPublicationError::MetadataConflict.into())
        };
        let raw = to_digest(raw)?;
        let semantic = to_digest(semantic)?;
        let length = usize::try_from(length.ok_or(IndexPublicationError::IncompleteReference)?)
            .ok()
            .and_then(NonZeroUsize::new)
            .filter(|length| length.get() <= MAX_RAW_EVIDENCE_BYTES)
            .ok_or(IndexPublicationError::MetadataConflict)?;
        recorded.push(SnapshotRow {
            attempt,
            raw: Sha256Digest::from_bytes(raw),
            semantic: Sha256Digest::from_bytes(semantic),
            byte_length: length,
        });
    }
    Ok((snapshot_generation(&recorded), recorded))
}

pub(super) fn snapshot_generation(rows: &[SnapshotRow]) -> Sha256Digest {
    let mut generation = Vec::new();
    for row in rows {
        generation.extend_from_slice(&(row.attempt as u64).to_be_bytes());
        generation.extend_from_slice(row.raw.as_bytes());
        generation.extend_from_slice(row.semantic.as_bytes());
        generation.extend_from_slice(&(row.byte_length.get() as u64).to_be_bytes());
    }
    Sha256Digest::hash_content(&generation)
}

/// Device and inode identity of the three retained store directories.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct StoreIdentity([(u64, u64); 3]);

fn store_identity(store: &StoreRoots) -> Result<StoreIdentity, SnapshotError> {
    let mut identity = [(0, 0); 3];
    for (slot, directory) in [store.root(), store.objects(), store.index()]
        .into_iter()
        .enumerate()
    {
        let metadata = directory.metadata().map_err(IndexPublicationError::Io)?;
        identity[slot] = (metadata.dev(), metadata.ino());
    }
    Ok(StoreIdentity(identity))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::{
        StoreLocation, initialize_store_roots, install_staged_evidence_object,
        stage_evidence_object,
    };
    use rusqlite::params;
    use std::error::Error;
    use std::fs::{self, OpenOptions};
    use std::io::Write;
    use std::num::NonZeroUsize;
    use std::os::unix::fs::PermissionsExt;

    type BoxError = Box<dyn Error>;
    const BOUND: usize = 1_000;

    /// Installs one original and records it as the evidence of a new attempt.
    fn commit_rows(
        index: &mut StoreEvidenceIndex<'_>,
        bytes: &[u8],
        attempt: &str,
    ) -> Result<RawObjectDigest, BoxError> {
        let store = index.store;
        let mut input = tempfile::tempfile()?;
        input.write_all(bytes)?;
        let limit = NonZeroUsize::new(bytes.len()).ok_or("empty fixture")?;
        let staged = stage_evidence_object(store, &input, limit)?;
        let installed = install_staged_evidence_object(&staged)?;
        let digest = installed.digest();
        let raw = digest.as_digest();
        let semantic = Sha256Digest::hash_content(bytes);
        index.index.connection.execute(
            "INSERT INTO main.raw_objects VALUES (?1, ?2) ON CONFLICT DO NOTHING",
            params![raw.as_bytes().as_slice(), bytes.len() as i64],
        )?;
        index.index.connection.execute(
            "INSERT INTO main.semantic_objects VALUES (?1) ON CONFLICT DO NOTHING",
            [semantic.as_bytes().as_slice()],
        )?;
        index.index.connection.execute(
            "INSERT INTO main.evidence_originals VALUES (?1, ?2) ON CONFLICT DO NOTHING",
            params![raw.as_bytes().as_slice(), semantic.as_bytes().as_slice()],
        )?;
        index.index.connection.execute(
            "INSERT INTO main.execution_attempts
             (subject, plan, campaign, run, logical_case, attempt)
             VALUES (X'01', 'fixture.plan', 'fixture.campaign', ?1, 'fixture.case', ?2)",
            params![attempt, attempt],
        )?;
        let id: i64 = index.index.connection.query_row(
            "SELECT id FROM main.execution_attempts WHERE run = ?1",
            [attempt],
            |row| row.get(0),
        )?;
        index.index.connection.execute(
            "INSERT INTO main.committed_evidence VALUES (?1, ?2)",
            params![id, raw.as_bytes().as_slice()],
        )?;
        Ok(digest)
    }

    #[test]
    fn snapshot_generation_and_references_follow_one_committed_set() -> Result<(), BoxError> {
        let fixture = tempfile::tempdir()?;
        let directory = fixture.path().canonicalize()?;
        let store = initialize_store_roots(StoreLocation::Development {
            repository: &directory,
        })?;
        let mut index = StoreEvidenceIndex::open(&store)?;
        let empty = read_evidence_snapshot(&mut index, BOUND)?;
        assert!(empty.references().is_empty());
        let first = commit_rows(&mut index, b"first original", "run.one")?;
        let second = commit_rows(&mut index, b"second original", "run.two")?;
        let third = commit_rows(&mut index, b"third original", "run.three")?;
        let expected = vec![first, second, third];
        let snapshot = read_evidence_snapshot(&mut index, BOUND)?;
        assert_ne!(snapshot.generation(), empty.generation());
        assert_eq!(
            snapshot
                .references()
                .iter()
                .map(|held| held.raw())
                .collect::<Vec<_>>(),
            expected
        );
        assert_eq!(snapshot.references()[0].attempt(), 1);
        assert_eq!(
            (
                snapshot.references()[1].attempt(),
                snapshot.references()[2].attempt()
            ),
            (2, 3)
        );
        assert_eq!(read_evidence_snapshot(&mut index, BOUND)?, snapshot);
        for (held, bytes) in [
            (&snapshot.references()[0], b"first original".as_slice()),
            (&snapshot.references()[1], b"second original".as_slice()),
            (&snapshot.references()[2], b"third original".as_slice()),
        ] {
            assert_eq!(
                snapshot.load(&store, held, held.byte_length())?.bytes(),
                bytes
            );
            assert!(matches!(
                snapshot.load(&store, held, NonZeroUsize::MIN),
                Err(SnapshotError::LimitExceeded)
            ));
        }
        let later = commit_rows(&mut index, b"fourth original", "run.four")?;
        let next = read_evidence_snapshot(&mut index, BOUND)?;
        assert_ne!(next.generation(), snapshot.generation());
        assert_eq!(next.references().len(), 4);
        let added = next
            .references()
            .iter()
            .find(|held| held.raw() == later)
            .ok_or("later reference")?;
        assert!(matches!(
            snapshot.load(&store, added, added.byte_length()),
            Err(SnapshotError::ForeignReference)
        ));
        // References of the earlier generation still load their exact bytes.
        let retained = &snapshot.references()[0];
        assert_eq!(
            snapshot
                .load(&store, retained, retained.byte_length())?
                .bytes(),
            b"first original"
        );
        // A different store holding equal bytes cannot load this snapshot.
        let other = tempfile::tempdir()?;
        let other_store = initialize_store_roots(StoreLocation::Development {
            repository: &other.path().canonicalize()?,
        })?;
        {
            let mut other_index = StoreEvidenceIndex::open(&other_store)?;
            commit_rows(&mut other_index, b"first original", "run.one")?;
        }
        assert!(matches!(
            snapshot.load(&other_store, retained, retained.byte_length()),
            Err(SnapshotError::ForeignStore)
        ));
        // The bound is exact.
        assert!(matches!(
            read_evidence_snapshot(&mut index, 3),
            Err(SnapshotError::TooManyReferences)
        ));
        assert_eq!(read_evidence_snapshot(&mut index, 4)?.references().len(), 4);
        Ok(())
    }

    #[test]
    fn unavailable_originals_fail_the_whole_snapshot() -> Result<(), BoxError> {
        let fixture = tempfile::tempdir()?;
        let directory = fixture.path().canonicalize()?;
        let store = initialize_store_roots(StoreLocation::Development {
            repository: &directory,
        })?;
        let mut index = StoreEvidenceIndex::open(&store)?;
        let first = commit_rows(&mut index, b"first original", "run.one")?;
        let second = commit_rows(&mut index, b"second original", "run.two")?;
        assert_eq!(
            read_evidence_snapshot(&mut index, BOUND)?
                .references()
                .len(),
            2
        );
        let objects = directory.join(".eqm/store/objects");
        let path = objects.join(first.to_string());
        let parked = directory.join("parked-original");
        fs::rename(&path, &parked)?;
        assert!(matches!(
            read_evidence_snapshot(&mut index, BOUND),
            Err(SnapshotError::Object(_))
        ));
        fs::rename(&parked, &path)?;
        assert_eq!(
            read_evidence_snapshot(&mut index, BOUND)?
                .references()
                .len(),
            2
        );

        // Same length, different bytes, installed mode restored.
        let path = objects.join(second.to_string());
        let mut permissions = fs::metadata(&path)?.permissions();
        #[allow(clippy::permissions_set_readonly_false)]
        permissions.set_readonly(false);
        fs::set_permissions(&path, permissions)?;
        let mut file = OpenOptions::new().write(true).open(&path)?;
        file.write_all(b"second originaL")?;
        drop(file);
        let mut permissions = fs::metadata(&path)?.permissions();
        permissions.set_mode(0o400);
        fs::set_permissions(&path, permissions)?;
        assert!(matches!(
            read_evidence_snapshot(&mut index, BOUND),
            Err(SnapshotError::Object(InstallError::Collision))
        ));
        Ok(())
    }

    #[test]
    fn a_concurrent_writer_commits_after_the_snapshot_and_changes_its_generation()
    -> Result<(), BoxError> {
        let fixture = tempfile::tempdir()?;
        let directory = fixture.path().canonicalize()?;
        let store = initialize_store_roots(StoreLocation::Development {
            repository: &directory,
        })?;
        let mut index = StoreEvidenceIndex::open(&store)?;
        commit_rows(&mut index, b"first original", "run.one")?;
        let taken = read_evidence_snapshot(&mut index, BOUND)?;
        // The snapshot holds no transaction, so another connection can write.
        let other =
            rusqlite::Connection::open(directory.join(".eqm/store/index/evidence.sqlite3"))?;
        other.execute_batch(
            "INSERT INTO main.execution_attempts
                 (subject, plan, campaign, run, logical_case, attempt)
             VALUES (X'01', 'fixture.plan', 'fixture.campaign', 'run.other',
                     'fixture.case', 'other');
             INSERT INTO main.committed_evidence
                 SELECT (SELECT id FROM main.execution_attempts WHERE run = 'run.other'),
                        (SELECT raw_digest FROM main.evidence_originals LIMIT 1);",
        )?;
        assert_eq!(
            read_evidence_snapshot(&mut index, BOUND)?
                .references()
                .len(),
            2
        );
        assert_eq!(taken.references().len(), 1);
        assert_eq!(
            taken
                .load(
                    &store,
                    &taken.references()[0],
                    taken.references()[0].byte_length()
                )?
                .bytes(),
            b"first original"
        );
        assert_ne!(
            read_evidence_snapshot(&mut index, BOUND)?.generation(),
            taken.generation()
        );
        // A write that is still uncommitted while a snapshot is prepared is
        // not part of it; its commit changes the next generation only.
        let prepared = read_evidence_snapshot(&mut index, BOUND)?;
        let pending =
            rusqlite::Connection::open(directory.join(".eqm/store/index/evidence.sqlite3"))?;
        pending.execute_batch(
            "BEGIN IMMEDIATE;
             INSERT INTO main.execution_attempts
                 (subject, plan, campaign, run, logical_case, attempt)
             VALUES (X'01', 'fixture.plan', 'fixture.campaign', 'run.pending',
                     'fixture.case', 'pending');
             INSERT INTO main.committed_evidence
                 VALUES ((SELECT id FROM main.execution_attempts WHERE run = 'run.pending'),
                         (SELECT raw_digest FROM main.evidence_originals ORDER BY raw_digest LIMIT 1));
             SELECT count(*) FROM main.committed_evidence;",
        )?;
        let during = read_evidence_snapshot(&mut index, BOUND)?;
        assert_eq!(during, prepared);
        pending.execute_batch("COMMIT;")?;
        let committed = read_evidence_snapshot(&mut index, BOUND)?;
        assert_eq!(committed.references().len(), during.references().len() + 1);
        assert_ne!(committed.generation(), during.generation());
        assert!(
            committed
                .references()
                .iter()
                .any(|held| !during.references().contains(held))
        );
        assert_eq!(
            read_evidence_snapshot(&mut index, BOUND)?.generation(),
            committed.generation()
        );
        drop(pending);

        // Each case breaks one committed row in one way only: first the stored
        // length of the first original, then, after restoring that row, the
        // original mapping of the last original.
        let first_length: i64 = index.index.connection.query_row(
            "SELECT byte_length FROM main.raw_objects WHERE digest = (
                 SELECT raw_digest FROM main.committed_evidence ORDER BY raw_digest LIMIT 1)",
            [],
            |row| row.get(0),
        )?;
        for statement in [
            "DELETE FROM main.raw_objects WHERE digest = (
                 SELECT raw_digest FROM main.evidence_originals ORDER BY raw_digest LIMIT 1)",
            "DELETE FROM main.evidence_originals WHERE raw_digest = (
                 SELECT raw_digest FROM main.evidence_originals ORDER BY raw_digest DESC LIMIT 1)",
        ] {
            index
                .index
                .connection
                .pragma_update(None, "foreign_keys", false)?;
            index.index.connection.execute(statement, [])?;
            index
                .index
                .connection
                .pragma_update(None, "foreign_keys", true)?;
            assert!(matches!(
                read_evidence_snapshot(&mut index, BOUND),
                Err(SnapshotError::Index(
                    IndexPublicationError::IncompleteReference
                ))
            ));
            // Restore the stored length so the next case breaks one thing only.
            index.index.connection.execute(
                "INSERT OR IGNORE INTO main.raw_objects (digest, byte_length)
                 SELECT raw_digest, ?1 FROM main.committed_evidence ORDER BY raw_digest LIMIT 1",
                [first_length],
            )?;
        }
        Ok(())
    }
}
