//! Object-first publication of references in the local SQLite index.

use super::contention::{
    BusyBudget, CheckpointMode, CheckpointOutcome, OperationDeadline, RuntimeAdmissionError,
    RuntimeFacts, admit_runtime, check_linked_identity, data_version, linked_identity,
};
use super::{IndexSchemaError, SqliteEvidenceIndex, contention, verify_schema};
use crate::storage::{
    InstallError, InstalledEvidenceObject, PublicationPinError, ReadOnlyStore, StoreRootError,
    StoreRoots,
};
use eqm_domain::{EvidenceLineage, RawObjectDigest, SemanticEvidenceDigest, Sha256Digest};
use eqm_protocol::{AdmittedEvidenceV2, V2DtoError, canonical_evidence_subject_v2};
use rusqlite::config::DbConfig;
use rusqlite::{
    Connection, DEFAULT_NAME, FileControl, OpenFlags, OptionalExtension, TransactionBehavior,
    params,
};
use rustix::fd::{AsFd, BorrowedFd, OwnedFd};
use rustix::fs::{
    AtFlags, FileType, FlockOperation, Mode, OFlags, RenameFlags, Stat, flock, fstat, fsync,
    openat, renameat_with, statat,
};
use rustix::io::Errno;
use rustix::process::geteuid;
use std::error::Error;
use std::fmt::{self, Display, Formatter};
use std::io;
use std::os::unix::fs::MetadataExt;

const DATABASE_NAME: &str = "evidence.sqlite3";
const ROLLBACK_JOURNAL_NAME: &str = "evidence.sqlite3-journal";
const WAL_NAME: &str = "evidence.sqlite3-wal";
const SHM_NAME: &str = "evidence.sqlite3-shm";
pub(crate) const INDEX_FILE_NAMES: [&str; 4] =
    [DATABASE_NAME, ROLLBACK_JOURNAL_NAME, WAL_NAME, SHM_NAME];

/// A checked original could not be made visible through the local index.
#[derive(Debug)]
pub enum IndexPublicationError {
    /// The configured store namespace is unavailable.
    Store(StoreRootError),
    /// A simultaneous reclamation guard prevented a live read.
    PublicationPin(PublicationPinError),
    /// A database entry or sidecar changed or is unsafe.
    UnsafeDatabase,
    /// WAL inspection requires existing shared memory and a non-root user.
    ReadOnlyWalUnavailable,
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
    /// The index, schema or exact object metadata failed validation.
    Schema(IndexSchemaError),
    /// A lock was unavailable within the budget or a concurrent commit
    /// invalidated the checked snapshot before the write.
    Busy,
    /// The linked SQLite runtime or local configuration is unsupported.
    Runtime(RuntimeAdmissionError),
    /// The exact admission subject could not be encoded.
    Subject(V2DtoError),
    /// A filesystem check could not be completed.
    Io(io::Error),
}

impl Display for IndexPublicationError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        match self {
            Self::Store(error) => write!(formatter, "evidence store is unavailable: {error}"),
            Self::PublicationPin(error) => {
                write!(formatter, "cannot protect evidence read: {error}")
            }
            Self::UnsafeDatabase => formatter.write_str("evidence index entry is unsafe"),
            Self::ReadOnlyWalUnavailable => formatter.write_str(
                "evidence WAL inspection requires existing shared memory and a non-root user",
            ),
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
            Self::Busy => {
                formatter.write_str("evidence index stayed busy for the whole busy budget")
            }
            Self::Runtime(error) => {
                write!(formatter, "evidence index runtime is unsupported: {error}")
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
            Self::PublicationPin(error) => Some(error),
            Self::Object(error) => Some(error),
            Self::Schema(error) => Some(error),
            Self::Runtime(error) => Some(error),
            Self::Subject(error) => Some(error),
            Self::Io(error) => Some(error),
            _ => None,
        }
    }
}

impl From<IndexSchemaError> for IndexPublicationError {
    fn from(error: IndexSchemaError) -> Self {
        match &error {
            IndexSchemaError::Sqlite(sqlite) if contention::is_busy(sqlite) => Self::Busy,
            _ => Self::Schema(error),
        }
    }
}

impl From<rusqlite::Error> for IndexPublicationError {
    fn from(error: rusqlite::Error) -> Self {
        if contention::is_busy(&error) {
            Self::Busy
        } else {
            Self::from(IndexSchemaError::Sqlite(error))
        }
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
    busy_budget: BusyBudget,
    pub(super) deadline: OperationDeadline,
    pub(super) index: SqliteEvidenceIndex,
    // Declared after the connection so that it is released only after the
    // connection has closed: ownership ends after the last possible write.
    _directory_lock: IndexDirectoryLock,
}

/// A native SQLite inspection handle with no publication or execution capability.
pub struct ReadOnlyEvidenceIndex<'a> {
    pub(super) store: &'a StoreRoots,
    pub(super) database: Stat,
    pub(super) deadline: OperationDeadline,
    pub(super) connection: Connection,
    _directory_lock: IndexDirectoryLock,
}

impl<'a> ReadOnlyEvidenceIndex<'a> {
    /// Opens an existing index, or reports absence without bootstrapping it.
    /// An active writer can temporarily make the inspection unavailable.
    pub fn open(store: &'a ReadOnlyStore) -> Result<Option<Self>, IndexPublicationError> {
        let store = &store.0;
        let lock = PreparedDatabase::lock_directory(store, FlockOperation::NonBlockingLockShared)?;
        let Some(database) = inspect_entries(store)? else {
            return Ok(None);
        };
        refuse_rollback_journal(&lock)?;
        let (version, source, thread_safe, wal_omitted) =
            linked_identity(&Connection::open_in_memory()?)?;
        check_linked_identity(&version, &source, thread_safe, wal_omitted)
            .map_err(IndexPublicationError::Runtime)?;
        let directory = store
            .index_directory()
            .map_err(IndexPublicationError::Store)?;
        let path = directory.join(DATABASE_NAME);
        // The shared namespace lock excludes every owned writer. Immutable
        // mode reads the checkpointed database without creating sidecars.
        // With a WAL present, the pinned SQLite build reads an existing SHM
        // file in read-only mode and reconstructs its index in memory when
        // needed. Immutable mode would ignore uncheckpointed WAL frames.
        let existing = |name| match statat(&lock, name, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(_) => Ok(true),
            Err(Errno::NOENT) => Ok(false),
            Err(error) => Err(IndexPublicationError::Io(error.into())),
        };
        let options = if existing(WAL_NAME)? {
            // The Unix VFS attempts fchown on SHM when run as root, even
            // for readonly_shm connections.
            if geteuid().as_raw() == 0 || !existing(SHM_NAME)? {
                return Err(IndexPublicationError::ReadOnlyWalUnavailable);
            }
            "?mode=ro&readonly_shm=1"
        } else {
            "?mode=ro&immutable=1"
        };
        let mut uri = String::from("file:");
        use std::fmt::Write;
        for byte in path.as_os_str().as_encoded_bytes() {
            write!(&mut uri, "%{byte:02X}")
                .map_err(|error| IndexPublicationError::Io(io::Error::other(error)))?;
        }
        uri.push_str(options);
        let flags = OpenFlags::SQLITE_OPEN_READ_ONLY
            | OpenFlags::SQLITE_OPEN_URI
            | OpenFlags::SQLITE_OPEN_NO_MUTEX
            | OpenFlags::SQLITE_OPEN_NOFOLLOW;
        let mut connection = Connection::open_with_flags(uri, flags)?;
        let deadline = OperationDeadline::default();
        deadline.install(&mut connection)?;
        PreparedDatabase::disable_checkpoint_on_close(&connection)?;
        connection.pragma_update(None, "temp_store", "MEMORY")?;
        check_current_database(store, &database, &connection)?;
        Ok(Some(Self {
            store,
            database,
            deadline,
            connection,
            _directory_lock: lock,
        }))
    }
}

struct IndexDirectoryLock(OwnedFd);

impl AsFd for IndexDirectoryLock {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.0.as_fd()
    }
}

impl Drop for IndexDirectoryLock {
    fn drop(&mut self) {
        // A concurrently forked child may briefly inherit the descriptor
        // before exec closes it. Release ownership explicitly after SQLite
        // closes, even when another process still has a copy of the fd.
        let _ = flock(&self.0, FlockOperation::Unlock);
    }
}

impl<'a> StoreEvidenceIndex<'a> {
    /// Narrows the lock-wait budget of later operations on this handle. The
    /// ceiling is never exceeded and no retry is stacked on it.
    pub fn set_busy_budget(&mut self, budget: BusyBudget) -> Result<(), IndexPublicationError> {
        self.busy_budget = budget;
        Ok(())
    }

    /// The current lock-wait budget.
    #[must_use]
    pub const fn busy_budget(&self) -> BusyBudget {
        self.busy_budget
    }

    /// Runs one checkpoint as the index owner. Automatic checkpoints and
    /// checkpoints on close stay disabled; this handle decides when.
    pub fn checkpoint(
        &mut self,
        mode: CheckpointMode,
    ) -> Result<CheckpointOutcome, IndexPublicationError> {
        self.with_deadline(|owner| {
            check_current_database(owner.store, &owner.database, &owner.index.connection)?;
            contention::checkpoint(&owner.index.connection, mode).map_err(Into::into)
        })
    }

    /// Runs one writer or owner operation under one shared deadline: every
    /// lock wait inside it ends when the operation's budget is used, and the
    /// budget is released afterwards.
    pub(super) fn with_deadline<T>(
        &mut self,
        operation: impl FnOnce(&mut Self) -> Result<T, IndexPublicationError>,
    ) -> Result<T, IndexPublicationError> {
        let _deadline = self.deadline.start(self.busy_budget.duration());
        operation(self)
    }

    /// Opens or initializes the index beneath the retained private directory.
    ///
    /// The generated filename is opened without URI processing or symlink
    /// following. The connection uses full synchronization. WAL policy and
    /// actual worker isolation are verified through separate host gates.
    /// Older owned schema versions require [`super::prepare_index_migration`].
    pub fn open(store: &'a StoreRoots) -> Result<Self, IndexPublicationError> {
        Self::open_with_identity(store, || {
            Ok(linked_identity(&Connection::open_in_memory()?)?)
        })
    }

    pub(super) fn open_with_identity(
        store: &'a StoreRoots,
        read_identity: impl FnOnce() -> Result<(String, String, bool, bool), IndexPublicationError>,
    ) -> Result<Self, IndexPublicationError> {
        Self::open_with_deadline(store, OperationDeadline::default(), read_identity)
    }

    pub(super) fn open_with_deadline(
        store: &'a StoreRoots,
        deadline: OperationDeadline,
        read_identity: impl FnOnce() -> Result<(String, String, bool, bool), IndexPublicationError>,
    ) -> Result<Self, IndexPublicationError> {
        let _active = deadline.start(BusyBudget::ceiling().duration());
        // The linked library is process-wide. Probe it without opening or
        // creating any file in the store, even when WAL frames are pending.
        let (version, source, thread_safe, wal_omitted) = read_identity()?;
        check_linked_identity(&version, &source, thread_safe, wal_omitted)
            .map_err(IndexPublicationError::Runtime)?;
        PreparedDatabase::prepare(store, &deadline)?.open(deadline)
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
        let _deadline = self.deadline.start(self.busy_budget.duration());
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
        let stamp = data_version(&self.index.connection)?;
        let classified = {
            let snapshot = self
                .index
                .connection
                .transaction_with_behavior(TransactionBehavior::Deferred)?;
            verify_schema(&snapshot)?;
            let classification = classify_attempt(&snapshot, &reference)?;
            snapshot.commit()?;
            classification
        };
        let transaction = self
            .index
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        if data_version(&transaction)? != stamp {
            return Err(IndexPublicationError::Busy);
        }
        verify_schema(&transaction).map_err(IndexPublicationError::from)?;
        let receipt = insert_reference(&transaction, &reference, classified)?;
        check_current_database(store, database, &transaction)?;
        installed
            .check_published_name()
            .map_err(IndexPublicationError::Object)?;
        transaction.commit()?;
        Ok(receipt)
    }
}

pub(super) struct PreparedDatabase<'a> {
    pub(super) store: &'a StoreRoots,
    pub(super) database: Stat,
    lock: IndexDirectoryLock,
}

impl<'a> PreparedDatabase<'a> {
    pub(super) fn prepare_existing(
        store: &'a StoreRoots,
    ) -> Result<Option<Self>, IndexPublicationError> {
        let lock = Self::lock_index(store)?;
        let Some(database) = inspect_entries(store)? else {
            return Ok(None);
        };
        Ok(Some(Self {
            store,
            database,
            lock,
        }))
    }

    fn prepare(
        store: &'a StoreRoots,
        deadline: &OperationDeadline,
    ) -> Result<Self, IndexPublicationError> {
        Self::prepare_locked(store, Self::lock_index(store)?, deadline, || Ok(()))
    }

    fn lock_index(store: &StoreRoots) -> Result<IndexDirectoryLock, IndexPublicationError> {
        Self::lock_directory(store, FlockOperation::NonBlockingLockExclusive)
    }

    fn lock_directory(
        store: &StoreRoots,
        operation: FlockOperation,
    ) -> Result<IndexDirectoryLock, IndexPublicationError> {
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
        match flock(&lock, operation) {
            Ok(()) => Ok(IndexDirectoryLock(lock)),
            Err(Errno::WOULDBLOCK) => Err(IndexPublicationError::InitializationBusy),
            Err(error) => Err(IndexPublicationError::Io(error.into())),
        }
    }

    fn prepare_locked(
        store: &'a StoreRoots,
        lock: IndexDirectoryLock,
        deadline: &OperationDeadline,
        before_publish: impl FnOnce() -> Result<(), IndexPublicationError>,
    ) -> Result<Self, IndexPublicationError> {
        let database = match inspect_entries(store)? {
            Some(database) => database,
            None => Self::bootstrap(store, &lock, deadline, |_| {}, before_publish)?,
        };
        Ok(Self {
            store,
            database,
            lock,
        })
    }

    /// Publishes a WAL-mode database header only after the SQLite bootstrap
    /// connection has closed. Failure before publication leaves a private
    /// staging file for recovery and never exposes a final placeholder.
    fn bootstrap(
        store: &StoreRoots,
        lock: &IndexDirectoryLock,
        deadline: &OperationDeadline,
        after_mode_row: impl FnOnce(&Connection),
        before_publish: impl FnOnce() -> Result<(), IndexPublicationError>,
    ) -> Result<Stat, IndexPublicationError> {
        let directory = store
            .index_directory()
            .map_err(IndexPublicationError::Store)?;
        let nonce = getrandom::u64()
            .map_err(|error| IndexPublicationError::Io(io::Error::other(error.to_string())))?;
        let name = format!("stage-index-{nonce:016x}");
        let file = openat(
            lock,
            name.as_str(),
            OFlags::RDWR | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::RUSR | Mode::WUSR,
        )
        .map_err(|error| IndexPublicationError::Io(error.into()))?;
        let stat = fstat(&file).map_err(|error| IndexPublicationError::Io(error.into()))?;
        {
            let flags = OpenFlags::SQLITE_OPEN_READ_WRITE
                | OpenFlags::SQLITE_OPEN_NO_MUTEX
                | OpenFlags::SQLITE_OPEN_NOFOLLOW;
            let mut connection = Connection::open_with_flags(directory.join(&name), flags)?;
            deadline.install(&mut connection)?;
            let named = statat(lock, name.as_str(), AtFlags::SYMLINK_NOFOLLOW)
                .map_err(|error| IndexPublicationError::Io(error.into()))?;
            let mut moved = 0;
            connection.file_control(DEFAULT_NAME, FileControl::HasMoved(&mut moved))?;
            if moved != 0 || !same_entry(&stat, &named) {
                return Err(IndexPublicationError::UnsafeDatabase);
            }
            connection.pragma_update(None, "synchronous", "FULL")?;
            #[cfg(target_os = "macos")]
            connection.pragma_update(None, "fullfsync", true)?;
            let mode: String = {
                let mut statement = connection.prepare("PRAGMA journal_mode = WAL")?;
                let mut rows = statement.query([])?;
                let mode = rows
                    .next()?
                    .ok_or(rusqlite::Error::QueryReturnedNoRows)?
                    .get(0)?;
                // The virtual machine can still fail while committing after
                // returning the mode. Step through SQLITE_DONE explicitly.
                after_mode_row(&connection);
                while rows.next()?.is_some() {}
                mode
            };
            if mode != "wal" {
                return Err(IndexPublicationError::Runtime(
                    RuntimeAdmissionError::JournalMode(mode),
                ));
            }
            connection
                .close()
                .map_err(|(_, error)| IndexPublicationError::from(error))?;
        }
        for suffix in ["-journal", "-wal", "-shm"] {
            match statat(
                lock,
                format!("{name}{suffix}").as_str(),
                AtFlags::SYMLINK_NOFOLLOW,
            ) {
                Ok(_) => return Err(IndexPublicationError::UnsafeDatabase),
                Err(Errno::NOENT) => {}
                Err(error) => return Err(IndexPublicationError::Io(error.into())),
            }
        }
        fsync(&file).map_err(|error| IndexPublicationError::Io(error.into()))?;
        store
            .index_directory()
            .map_err(IndexPublicationError::Store)?;
        let named = statat(lock, name.as_str(), AtFlags::SYMLINK_NOFOLLOW)
            .map_err(|error| IndexPublicationError::Io(error.into()))?;
        if named.st_size == 0 || !same_entry(&stat, &named) || inspect_entries(store)?.is_some() {
            return Err(IndexPublicationError::UnsafeDatabase);
        }
        before_publish()?;
        renameat_with(
            lock,
            name.as_str(),
            lock,
            DATABASE_NAME,
            RenameFlags::NOREPLACE,
        )
        .map_err(|error| {
            if error == Errno::EXIST {
                IndexPublicationError::UnsafeDatabase
            } else {
                IndexPublicationError::Io(error.into())
            }
        })?;
        fsync(lock).map_err(|error| IndexPublicationError::Io(error.into()))?;
        check_named_database(store, &stat)?;
        Ok(stat)
    }

    fn open(
        self,
        deadline: OperationDeadline,
    ) -> Result<StoreEvidenceIndex<'a>, IndexPublicationError> {
        let connection = self.open_connection(&deadline)?;
        let index =
            SqliteEvidenceIndex::initialize(connection).map_err(IndexPublicationError::from)?;
        check_current_database(self.store, &self.database, &index.connection)?;
        Ok(StoreEvidenceIndex {
            store: self.store,
            database: self.database,
            busy_budget: BusyBudget::ceiling(),
            deadline,
            index,
            // Only the handle that holds this lock may write or checkpoint.
            _directory_lock: self.lock,
        })
    }

    pub(super) fn open_connection(
        &self,
        deadline: &OperationDeadline,
    ) -> Result<Connection, IndexPublicationError> {
        let store = self.store;
        let directory = store
            .index_directory()
            .map_err(IndexPublicationError::Store)?;
        check_named_database(store, &self.database)?;
        let path = directory.join(DATABASE_NAME);
        let flags = OpenFlags::SQLITE_OPEN_NO_MUTEX | OpenFlags::SQLITE_OPEN_NOFOLLOW;
        {
            // Refuse rollback mode before opening read-write, which could
            // replay a hot rollback journal while loading the schema.
            refuse_rollback_journal(&self.lock)?;
            let mut probe =
                Connection::open_with_flags(&path, flags | OpenFlags::SQLITE_OPEN_READ_ONLY)?;
            deadline.install(&mut probe)?;
            Self::disable_checkpoint_on_close(&probe)?;
            check_current_database(store, &self.database, &probe)?;
            let mode: String = probe.pragma_query_value(None, "journal_mode", |row| row.get(0))?;
            if mode != "wal" {
                return Err(IndexPublicationError::Runtime(
                    RuntimeAdmissionError::JournalMode(mode),
                ));
            }
        }
        let mut connection =
            Connection::open_with_flags(path, flags | OpenFlags::SQLITE_OPEN_READ_WRITE)?;
        deadline.install(&mut connection)?;
        Self::disable_checkpoint_on_close(&connection)?;
        check_current_database(store, &self.database, &connection)?;
        if !connection.set_db_config(DbConfig::SQLITE_DBCONFIG_ENABLE_FKEY, true)? {
            return Err(IndexPublicationError::Runtime(
                RuntimeAdmissionError::ForeignKeys,
            ));
        }
        connection.pragma_update(None, "synchronous", "FULL")?;
        #[cfg(target_os = "macos")]
        connection.pragma_update(None, "fullfsync", true)?;
        connection.pragma_update(None, "wal_autocheckpoint", 0)?;
        connection.pragma_update(None, "ignore_check_constraints", false)?;
        // The runtime and the journal mode are admitted before the schema is
        // read or changed, so an unsupported index is left exactly as it was.
        admit_runtime(&RuntimeFacts::read(&connection)?).map_err(IndexPublicationError::Runtime)?;
        Ok(connection)
    }

    fn disable_checkpoint_on_close(connection: &Connection) -> Result<(), IndexPublicationError> {
        if !connection.set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true)? {
            return Err(IndexPublicationError::Runtime(
                RuntimeAdmissionError::CheckpointOnClose,
            ));
        }
        Ok(())
    }
}

fn refuse_rollback_journal(lock: &IndexDirectoryLock) -> Result<(), IndexPublicationError> {
    match statat(lock, ROLLBACK_JOURNAL_NAME, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(_) => Err(IndexPublicationError::Runtime(
            RuntimeAdmissionError::JournalMode("rollback journal present".into()),
        )),
        Err(Errno::NOENT) => Ok(()),
        Err(error) => Err(IndexPublicationError::Io(error.into())),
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
    let mut sidecar = false;
    for name in INDEX_FILE_NAMES {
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
        } else {
            sidecar = true;
        }
    }
    if database.is_none() && sidecar {
        return Err(IndexPublicationError::UnsafeDatabase);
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

struct AttemptClassification {
    has_alternate: bool,
    conflicted: bool,
}

/// Checks every existing reference for this attempt in the read snapshot.
/// No replay may fill an unresolved mapping, even for another original.
fn classify_attempt(
    snapshot: &Connection,
    reference: &ImportReference<'_>,
) -> Result<AttemptClassification, IndexPublicationError> {
    let (complete, has_alternate, conflicted) = snapshot.query_row(
        "SELECT
            NOT COALESCE(max(original.semantic_digest IS NULL), 0),
            COALESCE(max(original.semantic_digest = ?7 AND ref.raw_digest <> ?8), 0),
            COALESCE(max(original.semantic_digest <> ?7), 0)
         FROM main.execution_attempts AS attempt
         JOIN main.committed_evidence AS ref ON ref.attempt_id = attempt.id
         LEFT JOIN main.evidence_originals AS original USING (raw_digest)
         WHERE attempt.subject = ?1 AND attempt.plan = ?2 AND attempt.campaign = ?3
           AND attempt.run = ?4 AND attempt.logical_case = ?5 AND attempt.attempt = ?6",
        params![
            reference.subject,
            reference.lineage.plan().as_str(),
            reference.lineage.campaign().as_str(),
            reference.lineage.run().as_str(),
            reference.lineage.logical_case().as_str(),
            reference.lineage.attempt().as_str(),
            reference.semantic.as_digest().as_bytes().as_slice(),
            reference.raw.as_digest().as_bytes().as_slice(),
        ],
        |row| Ok((row.get::<_, bool>(0)?, row.get(1)?, row.get(2)?)),
    )?;
    if !complete {
        return Err(IndexPublicationError::IncompleteReference);
    }
    Ok(AttemptClassification {
        has_alternate,
        conflicted,
    })
}

fn insert_reference(
    transaction: &rusqlite::Transaction<'_>,
    reference: &ImportReference<'_>,
    classified: AttemptClassification,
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
    let delivery = if inserted == 0 {
        ImportDelivery::ExactReplay
    } else if classified.has_alternate {
        ImportDelivery::AlternateOriginal
    } else {
        ImportDelivery::NewAssertion
    };
    Ok(CommittedEvidenceReference {
        raw: reference.raw,
        semantic: reference.semantic,
        delivery,
        attempt_conflicted: classified.conflicted,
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
    fn a_failure_after_the_wal_pragma_result_never_publishes_a_database()
    -> Result<(), Box<dyn Error>> {
        let fixture = tempfile::tempdir()?;
        let root = fixture.path().canonicalize()?;
        let store = initialize_store_roots(StoreLocation::Development { repository: &root })?;
        let directory = store.index_directory()?;
        let deadline = OperationDeadline::default();
        {
            let lock = PreparedDatabase::lock_index(&store)?;
            let result = PreparedDatabase::bootstrap(
                &store,
                &lock,
                &deadline,
                |connection| connection.get_interrupt_handle().interrupt(),
                || Ok(()),
            );
            assert!(matches!(
                result,
                Err(IndexPublicationError::Schema(IndexSchemaError::Sqlite(error)))
                    if error.sqlite_error_code() == Some(rusqlite::ErrorCode::OperationInterrupted)
            ));
        }
        assert!(!directory.join(DATABASE_NAME).exists());
        let _owner = StoreEvidenceIndex::open(&store)?;
        Ok(())
    }

    #[test]
    fn closing_the_owner_releases_the_lock_even_if_a_descriptor_was_inherited()
    -> Result<(), Box<dyn Error>> {
        let fixture = tempfile::tempdir()?;
        let root = fixture.path().canonicalize()?;
        let store = initialize_store_roots(StoreLocation::Development { repository: &root })?;
        let owner = StoreEvidenceIndex::open(&store)?;
        let inherited = rustix::io::dup(&owner._directory_lock)?;
        assert!(matches!(
            StoreEvidenceIndex::open(&store),
            Err(IndexPublicationError::InitializationBusy)
        ));
        drop(owner);
        let second = StoreEvidenceIndex::open(&store)?;
        drop(inherited);
        drop(second);
        Ok(())
    }

    #[test]
    fn bootstrap_failure_never_exposes_a_placeholder_and_retry_is_safe()
    -> Result<(), Box<dyn Error>> {
        let fixture = tempfile::tempdir()?;
        let root = fixture.path().canonicalize()?;
        let store = initialize_store_roots(StoreLocation::Development { repository: &root })?;
        let deadline = OperationDeadline::default();
        let lock = PreparedDatabase::lock_index(&store)?;
        let directory = store.index_directory()?;
        assert!(matches!(
            PreparedDatabase::prepare_locked(&store, lock, &deadline, || Err(
                IndexPublicationError::Busy
            )),
            Err(IndexPublicationError::Busy)
        ));
        let final_path = directory.join(DATABASE_NAME);
        assert!(!final_path.exists());
        assert_eq!(fs::read_dir(&directory)?.count(), 1);
        let lock = PreparedDatabase::lock_index(&store)?;
        assert!(matches!(
            PreparedDatabase::prepare_locked(&store, lock, &deadline, || {
                fs::write(&final_path, b"concurrent replacement").map_err(IndexPublicationError::Io)
            }),
            Err(IndexPublicationError::UnsafeDatabase)
        ));
        assert_eq!(fs::read(&final_path)?, b"concurrent replacement");
        fs::rename(&final_path, root.join("preserved-replacement"))?;
        let _owner = StoreEvidenceIndex::open(&store)?;
        Ok(())
    }

    #[test]
    fn a_sidecar_without_a_database_prevents_bootstrap_and_releases_ownership()
    -> Result<(), Box<dyn Error>> {
        let fixture = tempfile::tempdir()?;
        let root = fixture.path().canonicalize()?;
        let store = initialize_store_roots(StoreLocation::Development { repository: &root })?;
        let directory = store.index_directory()?;
        let sidecar = directory.join(ROLLBACK_JOURNAL_NAME);
        fs::write(&sidecar, b"orphan journal")?;
        let lock = PreparedDatabase::lock_index(&store)?;
        let inherited = rustix::io::dup(&lock)?;
        assert!(matches!(
            PreparedDatabase::prepare_locked(
                &store,
                lock,
                &OperationDeadline::default(),
                || Ok(())
            ),
            Err(IndexPublicationError::UnsafeDatabase)
        ));
        assert!(!directory.join(DATABASE_NAME).exists());
        assert_eq!(fs::read(&sidecar)?, b"orphan journal");
        let acquired = PreparedDatabase::lock_index(&store)?;
        drop(acquired);
        drop(inherited);
        Ok(())
    }

    #[test]
    fn a_hot_rollback_journal_is_refused_without_recovery() -> Result<(), Box<dyn Error>> {
        let fixture = tempfile::tempdir()?;
        let root = fixture.path().canonicalize()?;
        let store = initialize_store_roots(StoreLocation::Development { repository: &root })?;
        let source_path = root.join("source.sqlite");
        let source = Connection::open(&source_path)?;
        source.execute_batch(
            "PRAGMA page_size = 1024; PRAGMA journal_mode = DELETE; PRAGMA cache_size = 7;
             CREATE TABLE fixture (payload BLOB);
             WITH RECURSIVE inputs(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM inputs WHERE i < 128)
             INSERT INTO fixture SELECT zeroblob(800) FROM inputs;",
        )?;
        let clean = fs::read(&source_path)?;
        source.execute_batch("BEGIN IMMEDIATE; UPDATE fixture SET payload = randomblob(800)")?;
        let spilled = fs::read(&source_path)?;
        let journal = fs::read(root.join("source.sqlite-journal"))?;
        // Verify that the copied fixture includes spilled, uncommitted pages
        // and a complete rollback header, rather than a cold journal.
        assert_ne!(spilled, clean);
        assert_eq!(
            journal.get(..8),
            Some([0xd9, 0xd5, 0x05, 0xf9, 0x20, 0xa1, 0x63, 0xd7].as_slice())
        );
        source.execute_batch("ROLLBACK")?;
        let directory = store.index_directory()?;
        let database_path = directory.join(DATABASE_NAME);
        let journal_path = directory.join(ROLLBACK_JOURNAL_NAME);
        for (path, bytes) in [(&database_path, &spilled), (&journal_path, &journal)] {
            fs::write(path, bytes)?;
            fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
        }
        assert!(matches!(
            StoreEvidenceIndex::open(&store),
            Err(IndexPublicationError::Runtime(
                RuntimeAdmissionError::JournalMode(_)
            ))
        ));
        assert_eq!(fs::read(database_path)?, spilled);
        assert_eq!(fs::read(journal_path)?, journal);
        assert_eq!(fs::read_dir(directory)?.count(), 2);
        Ok(())
    }

    #[test]
    fn runtime_refusal_leaves_a_new_or_live_wal_store_unchanged() -> Result<(), Box<dyn Error>> {
        let fixture = tempfile::tempdir()?;
        let root = fixture.path().canonicalize()?;
        let store = initialize_store_roots(StoreLocation::Development { repository: &root })?;
        let directory = store.index_directory()?;
        let reject = || {
            StoreEvidenceIndex::open_with_identity(&store, || {
                Ok(("unrecognized".into(), "unrecognized".into(), true, false))
            })
        };
        assert!(matches!(
            reject(),
            Err(IndexPublicationError::Runtime(
                RuntimeAdmissionError::Runtime
            ))
        ));
        assert!(fs::read_dir(&directory)?.next().is_none());

        let owner = StoreEvidenceIndex::open(&store)?;
        assert!(fs::metadata(directory.join("evidence.sqlite3-wal"))?.len() > 0);
        drop(owner);
        let capture = || -> std::io::Result<std::collections::BTreeMap<_, _>> {
            fs::read_dir(&directory)?
                .map(|entry| {
                    let entry = entry?;
                    Ok((entry.file_name(), fs::read(entry.path())?))
                })
                .collect()
        };
        let before = capture()?;
        assert!(
            before
                .get(std::ffi::OsStr::new("evidence.sqlite3-wal"))
                .is_some_and(|wal| !wal.is_empty())
        );
        assert!(matches!(
            reject(),
            Err(IndexPublicationError::Runtime(
                RuntimeAdmissionError::Runtime
            ))
        ));
        assert_eq!(capture()?, before);
        Ok(())
    }

    #[test]
    fn replaced_index_directory_receives_no_database() -> Result<(), Box<dyn Error>> {
        let fixture = tempfile::tempdir()?;
        let root = fixture.path().canonicalize()?;
        let store = initialize_store_roots(StoreLocation::Development { repository: &root })?;
        let directory = store.index_directory()?;
        let prepared = PreparedDatabase::prepare(&store, &OperationDeadline::default())?;
        assert!(matches!(
            StoreEvidenceIndex::open(&store),
            Err(IndexPublicationError::InitializationBusy)
        ));
        let parked = root.join("parked-index");
        fs::rename(&directory, &parked)?;
        fs::DirBuilder::new().mode(0o700).create(&directory)?;
        assert!(matches!(
            prepared.open(OperationDeadline::default()),
            Err(IndexPublicationError::Store(
                StoreRootError::NamespaceChanged
            ))
        ));
        assert!(fs::read_dir(&directory)?.next().is_none());
        let original = fs::metadata(parked.join(DATABASE_NAME))?;
        assert!(original.len() > 0);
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
            verify_schema(&transaction).map_err(IndexPublicationError::from)?;
            let classification = classify_attempt(&transaction, reference)?;
            let receipt = insert_reference(&transaction, reference, classification)?;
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
    fn a_large_attempt_keeps_alternate_conflict_and_incomplete_results_distinct()
    -> Result<(), Box<dyn Error>> {
        let index = SqliteEvidenceIndex::initialize(Connection::open_in_memory()?)?;
        let conn = &index.connection;
        let lineage = EvidenceLineage::from_parts(EvidenceLineageParts {
            plan: Some(PlanId::new("fixture.plan")?),
            campaign: Some(CampaignId::new("fixture.campaign")?),
            run: Some(RunId::new("fixture.run")?),
            logical_case: Some(LogicalCaseId::new("fixture.case")?),
            attempt: Some(AttemptId::new("fixture.attempt")?),
        })?;
        let reference = ImportReference {
            raw: RawObjectDigest::hash_content(b"new encoding"),
            semantic: SemanticEvidenceDigest::hash_content(b"same assertion"),
            byte_length: 12,
            subject: b"subject",
            lineage: &lineage,
            specification: Sha256Digest::hash_content(b"specification"),
            policy: Sha256Digest::hash_content(b"policy"),
        };
        conn.execute(
            "INSERT INTO execution_attempts VALUES
             (1, ?1, 'fixture.plan', 'fixture.campaign', 'fixture.run', 'fixture.case', 'fixture.attempt')",
            [reference.subject],
        )?;
        conn.execute_batch(
            "WITH RECURSIVE seeds(id) AS (SELECT 1 UNION ALL SELECT id + 1 FROM seeds WHERE id < 256)
             INSERT INTO raw_objects SELECT unhex(printf('%064x', id)), 12 FROM seeds;",
        )?;
        let semantic = reference.semantic.as_digest();
        conn.execute(
            "INSERT INTO semantic_objects VALUES (?1)",
            [semantic.as_bytes()],
        )?;
        conn.execute(
            "INSERT INTO evidence_originals SELECT digest, ?1 FROM raw_objects",
            [semantic.as_bytes()],
        )?;
        conn.execute_batch(
            "INSERT INTO committed_evidence SELECT 1, raw_digest FROM evidence_originals",
        )?;
        let observed = classify_attempt(conn, &reference)?;
        assert!(observed.has_alternate);
        assert!(!observed.conflicted);
        conn.execute_batch(
            "INSERT INTO semantic_objects VALUES (zeroblob(32));
             UPDATE evidence_originals SET semantic_digest = zeroblob(32)
             WHERE raw_digest = unhex(printf('%064x', 256));",
        )?;
        let observed = classify_attempt(conn, &reference)?;
        assert!(observed.has_alternate && observed.conflicted);
        conn.pragma_update(None, "foreign_keys", false)?;
        conn.execute_batch(
            "DELETE FROM evidence_originals WHERE raw_digest = unhex(printf('%064x', 128))",
        )?;
        assert!(matches!(
            classify_attempt(conn, &reference),
            Err(IndexPublicationError::IncompleteReference)
        ));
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
        let classification = classify_attempt(&transaction, &reference)?;
        insert_reference(&transaction, &reference, classification)?;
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
