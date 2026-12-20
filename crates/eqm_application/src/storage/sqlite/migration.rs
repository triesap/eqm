//! Explicit migration of the owned native evidence index.

use super::contention::{
    BusyBudget, OperationDeadline, check_linked_identity, data_version, linked_identity,
};
use super::publication::{PreparedDatabase, check_current_database};
use super::rebuild::{CapturedRecoveryPoint, encode_version_projection, validate_recovery_point};
use super::{
    EVIDENCE_INDEX_VERSION, IndexPublicationError, IndexRebuildError, IndexRebuildLimits,
    IndexSchemaError, upgrade, verify_schema, verify_version,
};
use crate::storage::StoreRoots;
use crate::storage::retention::StoreReclamationGuard;
use eqm_domain::{RawEvidenceObject, RawObjectDigest};
use rusqlite::{Connection, TransactionBehavior};
use std::error::Error;
use std::fmt::{self, Display, Formatter};

/// An older evidence index could not be prepared or migrated safely.
#[derive(Debug)]
pub enum IndexMigrationError {
    /// The selected store does not contain an index to migrate.
    MissingSource,
    /// The independently retained digest differs from the prepared recovery point.
    RecoveryDigest,
    /// The index owner, schema, physical entry or runtime could not be used.
    Index(IndexPublicationError),
    /// The source metadata or retained originals failed recovery validation.
    Recovery(IndexRebuildError),
}

impl Display for IndexMigrationError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingSource => {
                formatter.write_str("evidence index migration source is missing")
            }
            Self::RecoveryDigest => formatter.write_str("migration recovery point digest mismatch"),
            Self::Index(error) => write!(formatter, "cannot migrate evidence index: {error}"),
            Self::Recovery(error) => write!(
                formatter,
                "cannot prepare migration recovery point: {error}"
            ),
        }
    }
}

impl Error for IndexMigrationError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Index(error) => Some(error),
            Self::Recovery(error) => Some(error),
            Self::MissingSource | Self::RecoveryDigest => None,
        }
    }
}

impl From<IndexPublicationError> for IndexMigrationError {
    fn from(error: IndexPublicationError) -> Self {
        Self::Index(error)
    }
}

impl From<IndexSchemaError> for IndexMigrationError {
    fn from(error: IndexSchemaError) -> Self {
        IndexPublicationError::from(error).into()
    }
}

impl From<rusqlite::Error> for IndexMigrationError {
    fn from(error: rusqlite::Error) -> Self {
        IndexPublicationError::from(error).into()
    }
}

impl From<IndexRebuildError> for IndexMigrationError {
    fn from(error: IndexRebuildError) -> Self {
        Self::Recovery(error)
    }
}

/// An exact, recoverable migration holding native store and index ownership.
///
/// Preserve the recovery point and the original objects before committing.
/// Dropping this handle releases both locks without changing the index schema.
pub struct PreparedIndexMigration<'a> {
    // Close SQLite before releasing index-directory ownership.
    connection: Connection,
    prepared: PreparedDatabase<'a>,
    _exclusive: StoreReclamationGuard<'a>,
    deadline: OperationDeadline,
    source_version: i32,
    source_generation: i64,
    recovery: CapturedRecoveryPoint,
}

/// Validates and captures a recovery point for an exact older owned index.
///
/// The store must already contain that index. Native store and index locks
/// exclude live originals and other admitted writers. The read transaction
/// ends before this handle is returned for protected recovery custody.
pub fn prepare_index_migration(
    store: &StoreRoots,
    source_version: i32,
    limits: IndexRebuildLimits,
) -> Result<PreparedIndexMigration<'_>, IndexMigrationError> {
    if !(1..EVIDENCE_INDEX_VERSION).contains(&source_version) {
        return Err(IndexSchemaError::UnsupportedVersion(source_version).into());
    }
    let deadline = OperationDeadline::default();
    let _active = deadline.start(BusyBudget::ceiling().duration());
    let (version, source, thread_safe, wal_omitted) =
        linked_identity(&Connection::open_in_memory()?)?;
    check_linked_identity(&version, &source, thread_safe, wal_omitted)
        .map_err(IndexPublicationError::Runtime)?;
    let exclusive =
        StoreReclamationGuard::acquire(store).map_err(IndexPublicationError::PublicationPin)?;
    let prepared =
        PreparedDatabase::prepare_existing(store)?.ok_or(IndexMigrationError::MissingSource)?;
    let mut connection = prepared.open_connection(&deadline)?;
    let source_generation = data_version(&connection)?;
    let snapshot = connection.transaction_with_behavior(TransactionBehavior::Deferred)?;
    verify_version(&snapshot, source_version)?;
    let bytes = encode_version_projection(&snapshot, source_version, limits)?;
    snapshot.commit()?;
    let recovery = validate_recovery_point(store, bytes, limits)?;
    check_current_database(store, &prepared.database, &connection)?;
    recovery.check_original_states(store)?;
    if data_version(&connection)? != source_generation {
        return Err(IndexPublicationError::Busy.into());
    }
    Ok(PreparedIndexMigration {
        connection,
        prepared,
        _exclusive: exclusive,
        deadline,
        source_version,
        source_generation,
        recovery,
    })
}

impl PreparedIndexMigration<'_> {
    /// The validated recovery point to preserve together with its original objects.
    #[must_use]
    pub const fn recovery_point(&self) -> &RawEvidenceObject {
        &self.recovery.manifest
    }

    /// Applies the additive schema migration after recovery custody confirms its digest.
    ///
    /// A failure before commit rolls back the transaction. Reopen after an
    /// interrupted commit to determine which complete schema is present.
    /// Returning releases both native locks.
    pub fn commit(self, retained_digest: RawObjectDigest) -> Result<(), IndexMigrationError> {
        self.commit_with(retained_digest, || Ok(()))
    }

    fn commit_with(
        mut self,
        retained_digest: RawObjectDigest,
        before_commit: impl FnOnce() -> Result<(), IndexMigrationError>,
    ) -> Result<(), IndexMigrationError> {
        if retained_digest != self.recovery.manifest.digest() {
            return Err(IndexMigrationError::RecoveryDigest);
        }
        let _active = self.deadline.start(BusyBudget::ceiling().duration());
        let store = self.prepared.store;
        check_current_database(store, &self.prepared.database, &self.connection)?;
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        if data_version(&transaction)? != self.source_generation {
            return Err(IndexPublicationError::Busy.into());
        }
        upgrade(&transaction, self.source_version)?;
        verify_schema(&transaction)?;
        before_commit()?;
        check_current_database(store, &self.prepared.database, &transaction)?;
        self.recovery.check_original_states(store)?;
        transaction.commit()?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::sqlite::{
        CheckpointMode, StoreEvidenceIndex, VerificationReceiptExpectation,
    };
    use crate::storage::{
        StoreLocation, initialize_store_roots, install_staged_evidence_object,
        stage_evidence_object,
    };
    use eqm_domain::{
        EvidenceScopeSubject, EvidenceSubject, ObligationDigest, Sha256Digest, TargetId,
        TrustConfigurationDigest,
    };
    use eqm_engine::{VerificationBinding, VerificationObject};
    use std::fs::{self, File};
    use std::io::Write;
    use std::num::NonZeroUsize;
    use std::path::PathBuf;

    const RECEIPT: &[u8] = br#"{"verified":true,"synthetic":true}"#;
    const SIGNATURE: &[u8] = b"fixture detached signature material";
    const LIMIT: NonZeroUsize = NonZeroUsize::MIN.saturating_add(4095);
    const LIMITS: IndexRebuildLimits = IndexRebuildLimits {
        rows: LIMIT,
        manifest_bytes: LIMIT,
        original_bytes: LIMIT,
        directory_entries: LIMIT,
    };

    struct Fixture {
        store: StoreRoots,
        path: PathBuf,
        directory: tempfile::TempDir,
    }

    impl Fixture {
        fn new() -> Result<Self, Box<dyn Error>> {
            let directory = tempfile::tempdir()?;
            let root = directory.path().canonicalize()?;
            let store = initialize_store_roots(StoreLocation::Development { repository: &root })?;
            let path = root.join(".eqm/store/index/evidence.sqlite3");
            Ok(Self {
                store,
                path,
                directory,
            })
        }

        fn seed_v5(
            &self,
            expected: &VerificationReceiptExpectation<'_>,
        ) -> Result<(), Box<dyn Error>> {
            let mut writer = StoreEvidenceIndex::open(&self.store)?;
            let input = |name: &str, bytes: &[u8]| -> Result<_, Box<dyn Error>> {
                let path = self.directory.path().join(name);
                fs::write(&path, bytes)?;
                Ok(stage_evidence_object(
                    &self.store,
                    &File::open(path)?,
                    LIMIT,
                )?)
            };
            let receipt = input("receipt-fixture", RECEIPT)?;
            let signature = input("signature-fixture", SIGNATURE)?;
            let receipt = install_staged_evidence_object(&receipt)?;
            let signature = install_staged_evidence_object(&signature)?;
            assert!(writer.commit_verification_receipt(&receipt, expected, &[&signature])?);
            // Only post-v5 schema objects are removed. The v5 receipt and its exact
            // material remain in the normal WAL recording path.
            writer.index.connection.execute_batch(
                "BEGIN IMMEDIATE;
                 DROP TABLE main.decision_archives;
                 DROP TABLE main.acquisition_terminals;
                 DROP TABLE main.acquisition_publications;
                 DROP TABLE main.acquisition_invocations;
                 DROP TABLE main.storage_leases;
                 DROP TABLE main.archive_originals;
                 PRAGMA main.user_version = 5;
                 COMMIT;",
            )?;
            verify_version(&writer.index.connection, 5)?;
            Ok(())
        }

        fn remove_index(&self) -> std::io::Result<()> {
            for name in ["evidence.sqlite3-shm", "evidence.sqlite3-wal"] {
                let sidecar = self.path.with_file_name(name);
                if sidecar.try_exists()? {
                    fs::remove_file(sidecar)?;
                }
            }
            fs::remove_file(&self.path)
        }
    }

    fn receipt_binding() -> Result<VerificationBinding, Box<dyn Error>> {
        let identity = Sha256Digest::hash_content(b"migration fixture");
        Ok(VerificationBinding {
            object: VerificationObject::Candidate(identity),
            obligation: ObligationDigest::hash_content(b"migration fixture obligation"),
            subject: EvidenceSubject::new(
                "https://example.com/migration-fixture".parse()?,
                identity,
                EvidenceScopeSubject::Target(TargetId::new("web")?),
                "a".repeat(40).parse()?,
                None,
                None,
                identity,
            ),
            grouped_subjects: None,
            trust_configuration: TrustConfigurationDigest::hash_content(b"migration fixture trust"),
            evaluated_at: "2026-01-01T00:00:00Z".parse()?,
        })
    }

    #[test]
    fn v7_migration_keeps_existing_history_and_admits_decision_archives()
    -> Result<(), Box<dyn Error>> {
        let fixture = Fixture::new()?;
        let writer = StoreEvidenceIndex::open(&fixture.store)?;
        writer.index.connection.execute_batch(
            "BEGIN IMMEDIATE;
             INSERT INTO main.acquisition_plans VALUES ('plan.fixture', zeroblob(32));
             DROP TABLE main.decision_archives;
             PRAGMA main.user_version = 7;
             COMMIT;",
        )?;
        drop(writer);
        assert!(matches!(
            StoreEvidenceIndex::open(&fixture.store),
            Err(IndexPublicationError::Schema(
                IndexSchemaError::MigrationRequired(7)
            ))
        ));
        let migration = prepare_index_migration(&fixture.store, 7, LIMITS)?;
        let retained = fixture.directory.path().join("v7-recovery-point");
        let mut backup = File::create_new(&retained)?;
        backup.write_all(migration.recovery_point().bytes())?;
        backup.sync_all()?;
        drop(backup);
        File::open(fixture.directory.path())?.sync_all()?;
        migration.commit(RawObjectDigest::hash_content(&fs::read(&retained)?))?;
        let writer = StoreEvidenceIndex::open(&fixture.store)?;
        let plan: String = writer.index.connection.query_row(
            "SELECT plan FROM main.acquisition_plans",
            [],
            |row| row.get(0),
        )?;
        assert_eq!(plan, "plan.fixture");
        let archives: i64 = writer.index.connection.query_row(
            "SELECT count(*) FROM main.decision_archives",
            [],
            |row| row.get(0),
        )?;
        assert_eq!(archives, 0);
        Ok(())
    }

    #[test]
    fn v5_migration_is_explicit_atomic_and_restorable() -> Result<(), Box<dyn Error>> {
        let fixture = Fixture::new()?;
        let binding = receipt_binding()?;
        let expected = VerificationReceiptExpectation {
            binding: &binding,
            verifier: Sha256Digest::hash_content(b"migration fixture verifier"),
        };
        fixture.seed_v5(&expected)?;
        let requires_migration = || {
            matches!(
                StoreEvidenceIndex::open(&fixture.store),
                Err(IndexPublicationError::Schema(
                    IndexSchemaError::MigrationRequired(5)
                ))
            )
        };
        assert!(requires_migration());
        assert!(matches!(
            prepare_index_migration(&fixture.store, 4, LIMITS),
            Err(IndexMigrationError::Index(IndexPublicationError::Schema(
                IndexSchemaError::UnsupportedVersion(5)
            )))
        ));
        let live_reader = crate::storage::retention::PublicationPin::acquire(&fixture.store)?;
        assert!(matches!(
            prepare_index_migration(&fixture.store, 5, LIMITS),
            Err(IndexMigrationError::Index(
                IndexPublicationError::PublicationPin(crate::storage::PublicationPinError::Busy)
            ))
        ));
        drop(live_reader);
        drop(prepare_index_migration(&fixture.store, 5, LIMITS)?);
        assert!(requires_migration());
        let candidate = prepare_index_migration(&fixture.store, 5, LIMITS)?;
        let recovery = candidate.recovery_point().clone();
        let retained = fixture.directory.path().join("retained-recovery-point");
        let mut backup_file = File::create_new(&retained)?;
        backup_file.write_all(recovery.bytes())?;
        backup_file.sync_all()?;
        drop(backup_file);
        File::open(fixture.directory.path())?.sync_all()?;
        assert!(matches!(
            StoreEvidenceIndex::open(&fixture.store),
            Err(IndexPublicationError::InitializationBusy)
        ));
        assert!(matches!(
            super::super::SqliteEvidenceIndex::initialize(Connection::open(&fixture.path)?),
            Err(IndexSchemaError::MigrationRequired(5))
        ));
        assert_eq!(
            super::super::header(&Connection::open(&fixture.path)?)?.1,
            5
        );
        assert!(matches!(
            prepare_index_migration(&fixture.store, 5, LIMITS),
            Err(IndexMigrationError::Index(
                IndexPublicationError::PublicationPin(crate::storage::PublicationPinError::Busy)
            ))
        ));
        assert!(matches!(
            candidate.commit(RawObjectDigest::hash_content(RECEIPT)),
            Err(IndexMigrationError::RecoveryDigest)
        ));
        assert!(requires_migration());

        let digest = RawObjectDigest::hash_content(&fs::read(&retained)?);
        assert_eq!(digest, recovery.digest());
        let candidate = prepare_index_migration(&fixture.store, 5, LIMITS)?;
        assert_eq!(candidate.recovery_point(), &recovery);
        assert!(matches!(
            candidate.commit_with(digest, || {
                let other = Connection::open(&fixture.path)?;
                assert_eq!(super::super::header(&other)?.1, 5);
                Err(IndexPublicationError::Busy.into())
            }),
            Err(IndexMigrationError::Index(IndexPublicationError::Busy))
        ));
        assert!(requires_migration());

        prepare_index_migration(&fixture.store, 5, LIMITS)?.commit(digest)?;
        let mut writer = StoreEvidenceIndex::open(&fixture.store)?;
        assert!(matches!(
            verify_version(&writer.index.connection, 5),
            Err(IndexSchemaError::UnsupportedVersion(EVIDENCE_INDEX_VERSION))
        ));
        assert_eq!(writer.capture_rebuild_manifest(LIMITS)?, recovery);
        assert!(writer.checkpoint(CheckpointMode::Truncate)?.complete());
        drop(writer);
        fixture.remove_index()?;

        let mut restored = StoreEvidenceIndex::open(&fixture.store)?;
        restored.rebuild_from_manifest(&fs::read(retained)?, digest, LIMITS)?;
        assert_eq!(restored.capture_rebuild_manifest(LIMITS)?, recovery);
        let receipt = RawObjectDigest::hash_content(RECEIPT);
        let signature = RawObjectDigest::hash_content(SIGNATURE).as_digest();
        let original = restored.read_verification_receipt(receipt, &expected, LIMIT)?;
        assert_eq!(original.receipt().bytes(), RECEIPT);
        assert_eq!(original.material(), &[signature]);
        assert_eq!(
            restored
                .read_verification_material(signature, receipt, &expected, LIMIT)?
                .bytes(),
            SIGNATURE
        );
        Ok(())
    }

    #[test]
    fn stale_recovery_point_does_not_migrate_a_competing_generation() -> Result<(), Box<dyn Error>>
    {
        let fixture = Fixture::new()?;
        let binding = receipt_binding()?;
        let expected = VerificationReceiptExpectation {
            binding: &binding,
            verifier: Sha256Digest::hash_content(b"migration verifier"),
        };
        fixture.seed_v5(&expected)?;
        let candidate = prepare_index_migration(&fixture.store, 5, LIMITS)?;
        let digest = candidate.recovery_point().digest();
        let other = Connection::open(&fixture.path)?;
        other.execute(
            "INSERT INTO main.acquisition_plans VALUES ('other.plan', zeroblob(32))",
            [],
        )?;
        assert!(matches!(
            candidate.commit(digest),
            Err(IndexMigrationError::Index(IndexPublicationError::Busy))
        ));
        assert_eq!(super::super::header(&other)?.1, 5);
        assert_ne!(
            prepare_index_migration(&fixture.store, 5, LIMITS)?
                .recovery_point()
                .digest(),
            digest
        );
        Ok(())
    }

    #[test]
    fn migration_refuses_missing_and_future_indexes() -> Result<(), Box<dyn Error>> {
        let fixture = Fixture::new()?;
        assert!(matches!(
            prepare_index_migration(&fixture.store, 5, LIMITS),
            Err(IndexMigrationError::MissingSource)
        ));
        assert!(!fixture.path.try_exists()?);
        let writer = StoreEvidenceIndex::open(&fixture.store)?;
        writer
            .index
            .connection
            .pragma_update(None, "user_version", EVIDENCE_INDEX_VERSION + 1)?;
        drop(writer);
        assert!(
            matches!(StoreEvidenceIndex::open(&fixture.store), Err(IndexPublicationError::Schema(IndexSchemaError::UnsupportedVersion(version))) if version == EVIDENCE_INDEX_VERSION + 1)
        );
        assert!(
            matches!(prepare_index_migration(&fixture.store, 5, LIMITS), Err(IndexMigrationError::Index(IndexPublicationError::Schema(IndexSchemaError::UnsupportedVersion(version)))) if version == EVIDENCE_INDEX_VERSION + 1)
        );
        Ok(())
    }
}
