//! Bounded contention, runtime admission and checkpoint ownership.
//!
//! The evidence index runs in write-ahead-log mode on a local filesystem with
//! full synchronization. One index handle owns the index directory, so it also
//! owns checkpoints. Every lock wait is bounded by one explicit per-operation
//! budget of at most one second, and a busy database is reported as busy
//! rather than retried.

use rusqlite::Connection;
use std::error::Error;
use std::fmt::{self, Display, Formatter};
#[cfg(test)]
use std::sync::atomic::AtomicU64;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

/// Longest permitted wait for one database lock.
pub const BUSY_CEILING: Duration = Duration::from_secs(1);

/// Version of the SQLite runtime the repository pins and audits.
pub const LINKED_SQLITE_VERSION: &str = "3.55.0";

/// Source identifier of the pinned SQLite amalgamation.
pub const LINKED_SQLITE_SOURCE_ID: &str = "2026-12-07 14:18:39 \
     c63252be05c68d554991a6c822b67595ea358916c16f2c27d1c611000e56a985";

/// One operation's lock-wait budget. It is never stacked with retries.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct BusyBudget(Duration);

impl BusyBudget {
    /// The longest permitted budget.
    #[must_use]
    pub const fn ceiling() -> Self {
        Self(BUSY_CEILING)
    }

    /// Creates a budget above zero and not above the ceiling.
    pub const fn new(budget: Duration) -> Result<Self, BusyBudgetError> {
        match budget.as_nanos() {
            0 => Err(BusyBudgetError::Zero),
            nanos if nanos > BUSY_CEILING.as_nanos() => Err(BusyBudgetError::AboveCeiling),
            _ => Ok(Self(budget)),
        }
    }

    /// The bounded wait.
    #[must_use]
    pub const fn duration(self) -> Duration {
        self.0
    }
}

/// A busy budget was outside its permitted range.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BusyBudgetError {
    /// A zero budget is not an explicit budget.
    Zero,
    /// The budget exceeds the one-second ceiling.
    AboveCeiling,
}

impl Display for BusyBudgetError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        match self {
            Self::Zero => formatter.write_str("busy budget must be above zero"),
            Self::AboveCeiling => formatter.write_str("busy budget exceeds its ceiling"),
        }
    }
}

impl Error for BusyBudgetError {}

/// The linked runtime and local configuration of one open index.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RuntimeFacts {
    /// `sqlite_version()`.
    pub version: String,
    /// `sqlite_source_id()`.
    pub source_id: String,
    /// Whether the runtime was compiled thread-safe.
    pub thread_safe: bool,
    /// Whether write-ahead logging was omitted at compile time.
    pub wal_omitted: bool,
    /// Current journal mode.
    pub journal_mode: String,
    /// `synchronous` pragma value.
    pub synchronous: i64,
    /// Whether foreign-key enforcement is enabled.
    pub foreign_keys: bool,
    /// `wal_autocheckpoint` pragma value.
    pub wal_autocheckpoint: i64,
    /// Whether this connection checkpoints the log when it closes.
    pub checkpoint_on_close: bool,
    /// `fullfsync` where the platform has it.
    pub fullfsync: Option<bool>,
}

impl RuntimeFacts {
    /// Reads the facts of one connection.
    pub fn read(connection: &Connection) -> rusqlite::Result<Self> {
        let (version, source_id, thread_safe, wal_omitted) = linked_identity(connection)?;
        let integer = |name: &str| -> rusqlite::Result<i64> {
            connection.query_row(&format!("PRAGMA {name}"), [], |row| row.get(0))
        };
        let fullfsync = if cfg!(target_os = "macos") {
            Some(integer("fullfsync")? != 0)
        } else {
            None
        };
        Ok(Self {
            version,
            source_id,
            thread_safe,
            wal_omitted,
            journal_mode: connection.query_row("PRAGMA journal_mode", [], |row| row.get(0))?,
            synchronous: integer("synchronous")?,
            foreign_keys: integer("foreign_keys")? != 0,
            wal_autocheckpoint: integer("wal_autocheckpoint")?,
            checkpoint_on_close: !connection
                .db_config(rusqlite::config::DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE)?,
            fullfsync,
        })
    }
}

pub(super) fn linked_identity(
    connection: &Connection,
) -> rusqlite::Result<(String, String, bool, bool)> {
    connection.query_row(
        "SELECT sqlite_version(), sqlite_source_id(),
                sqlite_compileoption_used('THREADSAFE=1'),
                sqlite_compileoption_used('OMIT_WAL')",
        [],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
    )
}

/// The linked runtime or local configuration is not the supported one.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum RuntimeAdmissionError {
    /// The linked runtime is not the pinned, audited one.
    Runtime,
    /// The index is not in write-ahead-log mode.
    JournalMode(String),
    /// Synchronization is below full.
    Synchronous(i64),
    /// Foreign-key enforcement is off.
    ForeignKeys,
    /// Automatic checkpointing is not disabled.
    Autocheckpoint(i64),
    /// The connection would checkpoint on close.
    CheckpointOnClose,
    /// Full filesystem synchronization is off where it is required.
    FullSync,
}

impl Display for RuntimeAdmissionError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        match self {
            Self::Runtime => formatter.write_str("linked SQLite runtime is not the audited one"),
            Self::JournalMode(mode) => {
                write!(formatter, "evidence index journal mode is {mode}, not WAL")
            }
            Self::Synchronous(level) => {
                write!(
                    formatter,
                    "evidence index synchronous level is {level}, not FULL"
                )
            }
            Self::ForeignKeys => formatter.write_str("evidence index has foreign keys disabled"),
            Self::Autocheckpoint(pages) => write!(
                formatter,
                "evidence index auto-checkpoints every {pages} pages instead of never"
            ),
            Self::CheckpointOnClose => {
                formatter.write_str("evidence index connection would checkpoint on close")
            }
            Self::FullSync => {
                formatter.write_str("evidence index lacks full filesystem synchronization")
            }
        }
    }
}

impl Error for RuntimeAdmissionError {}

/// Admits the linked runtime itself, before anything persistent is changed.
pub fn admit_runtime_identity(facts: &RuntimeFacts) -> Result<(), RuntimeAdmissionError> {
    check_linked_identity(
        &facts.version,
        &facts.source_id,
        facts.thread_safe,
        facts.wal_omitted,
    )
}

pub(super) fn check_linked_identity(
    version: &str,
    source_id: &str,
    thread_safe: bool,
    wal_omitted: bool,
) -> Result<(), RuntimeAdmissionError> {
    if version != LINKED_SQLITE_VERSION
        || source_id != LINKED_SQLITE_SOURCE_ID
        || !thread_safe
        || wal_omitted
    {
        return Err(RuntimeAdmissionError::Runtime);
    }
    Ok(())
}

/// Admits exactly the audited runtime and local configuration.
pub fn admit_runtime(facts: &RuntimeFacts) -> Result<(), RuntimeAdmissionError> {
    admit_runtime_identity(facts)?;
    if facts.journal_mode != "wal" {
        return Err(RuntimeAdmissionError::JournalMode(
            facts.journal_mode.clone(),
        ));
    }
    if facts.synchronous != 2 {
        return Err(RuntimeAdmissionError::Synchronous(facts.synchronous));
    }
    if !facts.foreign_keys {
        return Err(RuntimeAdmissionError::ForeignKeys);
    }
    if facts.wal_autocheckpoint != 0 {
        return Err(RuntimeAdmissionError::Autocheckpoint(
            facts.wal_autocheckpoint,
        ));
    }
    if facts.checkpoint_on_close {
        return Err(RuntimeAdmissionError::CheckpointOnClose);
    }
    if cfg!(target_os = "macos") && facts.fullfsync != Some(true) {
        return Err(RuntimeAdmissionError::FullSync);
    }
    Ok(())
}

/// How far the owner's checkpoint must proceed.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CheckpointMode {
    /// Checkpoint as many frames as possible without waiting.
    Passive,
    /// Wait, within the busy budget, until every frame is checkpointed.
    Full,
    /// As `Full`, then reset the log to zero length.
    Truncate,
}

impl CheckpointMode {
    const fn name(self) -> &'static str {
        match self {
            Self::Passive => "PASSIVE",
            Self::Full => "FULL",
            Self::Truncate => "TRUNCATE",
        }
    }
}

/// Result of one owner checkpoint.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CheckpointOutcome {
    busy: bool,
    log_frames: i64,
    checkpointed_frames: i64,
}

impl CheckpointOutcome {
    /// SQLite reported `SQLITE_BUSY` for this checkpoint: a reader or writer
    /// kept it from completing. A passive checkpoint can also stop early
    /// without this flag; use [`Self::complete`] for the overall result.
    #[must_use]
    pub const fn busy(self) -> bool {
        self.busy
    }

    /// Frames in the log when the checkpoint ran.
    #[must_use]
    pub const fn log_frames(self) -> i64 {
        self.log_frames
    }

    /// Frames the checkpoint wrote back.
    #[must_use]
    pub const fn checkpointed_frames(self) -> i64 {
        self.checkpointed_frames
    }

    /// Whether every frame in the log was written back.
    #[must_use]
    pub const fn complete(self) -> bool {
        !self.busy && self.log_frames == self.checkpointed_frames
    }
}

/// Whether a wait may continue at `now` until an operation's `deadline`.
fn should_wait(deadline: Option<Instant>, now: Instant) -> bool {
    deadline.is_some_and(|deadline| now < deadline)
}

/// How long the handler pauses before the next lock attempt.
fn pause(attempts: i32, deadline: Instant, now: Instant) -> Duration {
    let remaining = deadline - now;
    let step = Duration::from_millis(1) * 2_u32.pow(attempts.clamp(0, 6) as u32);
    step.min(remaining).min(Duration::from_millis(50))
}

/// One deadline shared by every lock wait of one operation.
///
/// SQLite's busy timeout restarts for each lock acquisition. This handler
/// instead lets an operation wait only until the one deadline it was given
/// when it began, so no operation can spend several budgets in sequence.
#[derive(Clone, Default)]
pub(super) struct OperationDeadline {
    nanos: Arc<AtomicI64>,
    #[cfg(test)]
    clock: Option<TestClock>,
}

#[cfg(test)]
#[derive(Clone)]
struct TestClock {
    origin: Instant,
    elapsed: Arc<AtomicU64>,
}

#[cfg(test)]
impl TestClock {
    fn now(&self) -> Instant {
        self.origin + Duration::from_nanos(self.elapsed.load(Ordering::Relaxed))
    }

    fn advance(&self, duration: Duration) {
        let nanos = u64::try_from(duration.as_nanos()).unwrap_or(u64::MAX);
        self.elapsed.fetch_add(nanos, Ordering::Relaxed);
    }
}

/// Process start, from which deadlines are counted.
static EPOCH: OnceLock<Instant> = OnceLock::new();

fn encode(deadline: Instant) -> i64 {
    let epoch = EPOCH.get_or_init(Instant::now);
    i64::try_from(deadline.duration_since(*epoch).as_nanos()).unwrap_or(i64::MAX)
}

fn decode(nanos: i64) -> Instant {
    *EPOCH.get_or_init(Instant::now) + Duration::from_nanos(u64::try_from(nanos).unwrap_or(0))
}

impl OperationDeadline {
    /// Installs the handler on the owner's connection.
    pub(super) fn install(&self, connection: &mut Connection) -> rusqlite::Result<()> {
        #[cfg(test)]
        if let Some(clock) = &self.clock {
            let time = clock.clone();
            let sleeper = clock.clone();
            return self.install_with_clock(
                connection,
                move || time.now(),
                move |pause| sleeper.advance(pause),
            );
        }
        self.install_with_clock(connection, Instant::now, std::thread::sleep)
    }

    fn install_with_clock(
        &self,
        connection: &mut Connection,
        now: impl Fn() -> Instant + Send + 'static,
        mut wait: impl FnMut(Duration) + Send + 'static,
    ) -> rusqlite::Result<()> {
        let checked = Arc::clone(&self.nanos);
        connection.busy_handler(Some(move |attempts: i32| {
            let nanos = checked.load(Ordering::Relaxed);
            if nanos == 0 {
                return false;
            }
            let current = now();
            let deadline = decode(nanos);
            if !should_wait(Some(deadline), current) {
                return false;
            }
            wait(pause(attempts, deadline, current));
            should_wait(Some(deadline), now())
        }))
    }

    /// Keeps a single deadline active until the enclosing operation returns.
    pub(super) fn start(&self, budget: Duration) -> ActiveDeadline {
        self.arm(budget);
        ActiveDeadline(self.clone())
    }

    /// Starts one operation: every lock wait of this operation must end by
    /// `budget` from now.
    fn arm(&self, budget: Duration) {
        let now = Instant::now();
        #[cfg(test)]
        let now = self.clock.as_ref().map_or(now, TestClock::now);
        self.nanos.store(encode(now + budget), Ordering::Relaxed);
    }

    /// Ends the operation, so a later lock wait outside an operation does not
    /// wait at all.
    fn disarm(&self) {
        self.nanos.store(0, Ordering::Relaxed);
    }
}

pub(super) struct ActiveDeadline(OperationDeadline);

impl Drop for ActiveDeadline {
    fn drop(&mut self) {
        self.0.disarm();
    }
}

/// Runs one checkpoint on the owner's connection.
pub(super) fn checkpoint(
    connection: &Connection,
    mode: CheckpointMode,
) -> rusqlite::Result<CheckpointOutcome> {
    let (busy, log_frames, checkpointed_frames): (i64, i64, i64) = connection.query_row(
        &format!("PRAGMA wal_checkpoint({})", mode.name()),
        [],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )?;
    Ok(CheckpointOutcome {
        busy: busy != 0,
        log_frames,
        checkpointed_frames,
    })
}

/// Whether an SQLite error reports a busy database.
pub(super) fn is_busy(error: &rusqlite::Error) -> bool {
    error.sqlite_error_code() == Some(rusqlite::ErrorCode::DatabaseBusy)
}

/// Connection-local marker that changes when another connection commits.
pub(super) fn data_version(connection: &Connection) -> rusqlite::Result<i64> {
    connection.pragma_query_value(None, "data_version", |row| row.get(0))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::sqlite::{
        CampaignHistoryError, IndexPublicationError, IndexSchemaError, QueryError, SnapshotError,
        StoreEvidenceIndex, SupportingRecordError, VerificationReceiptError,
    };
    use crate::storage::{StoreLocation, initialize_store_roots};
    use eqm_domain::{CampaignId, PlanId, RunId, Sha256Digest};
    use std::error::Error;
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};
    use std::time::Instant;

    type BoxError = Box<dyn Error>;

    fn admitted() -> RuntimeFacts {
        RuntimeFacts {
            version: LINKED_SQLITE_VERSION.to_owned(),
            source_id: LINKED_SQLITE_SOURCE_ID.to_owned(),
            thread_safe: true,
            wal_omitted: false,
            journal_mode: "wal".to_owned(),
            synchronous: 2,
            foreign_keys: true,
            wal_autocheckpoint: 0,
            checkpoint_on_close: false,
            fullfsync: if cfg!(target_os = "macos") {
                Some(true)
            } else {
                None
            },
        }
    }

    #[test]
    fn runtime_admission_refuses_each_deviation() {
        assert_eq!(admit_runtime(&admitted()), Ok(()));
        let deviations = [
            RuntimeFacts {
                version: "3.51.2".to_owned(),
                ..admitted()
            },
            RuntimeFacts {
                source_id: String::new(),
                ..admitted()
            },
            RuntimeFacts {
                thread_safe: false,
                ..admitted()
            },
            RuntimeFacts {
                wal_omitted: true,
                ..admitted()
            },
            RuntimeFacts {
                journal_mode: "delete".to_owned(),
                ..admitted()
            },
            RuntimeFacts {
                synchronous: 1,
                ..admitted()
            },
            RuntimeFacts {
                foreign_keys: false,
                ..admitted()
            },
            RuntimeFacts {
                wal_autocheckpoint: 1000,
                ..admitted()
            },
            RuntimeFacts {
                checkpoint_on_close: true,
                ..admitted()
            },
        ];
        let expected = [
            RuntimeAdmissionError::Runtime,
            RuntimeAdmissionError::Runtime,
            RuntimeAdmissionError::Runtime,
            RuntimeAdmissionError::Runtime,
            RuntimeAdmissionError::JournalMode("delete".to_owned()),
            RuntimeAdmissionError::Synchronous(1),
            RuntimeAdmissionError::ForeignKeys,
            RuntimeAdmissionError::Autocheckpoint(1000),
            RuntimeAdmissionError::CheckpointOnClose,
        ];
        for (facts, refused) in deviations.into_iter().zip(expected) {
            assert_eq!(admit_runtime(&facts), Err(refused));
        }
        if cfg!(target_os = "macos") {
            let mut facts = admitted();
            facts.fullfsync = Some(false);
            assert_eq!(admit_runtime(&facts), Err(RuntimeAdmissionError::FullSync));
        }
    }

    #[test]
    fn the_shared_deadline_ends_every_later_wait_of_one_operation() {
        let now = Instant::now();
        assert!(!should_wait(None, now));
        let soon = now + Duration::from_millis(20);
        assert!(should_wait(Some(soon), now));
        assert!(!should_wait(Some(soon), soon));
        assert!(!should_wait(Some(soon), now + Duration::from_secs(1)));
        // Pauses back off, never past the deadline, never above 50 ms.
        assert_eq!(pause(0, soon, now), Duration::from_millis(1));
        assert_eq!(pause(9, soon, now), Duration::from_millis(20));
        let far = now + Duration::from_secs(10);
        assert_eq!(pause(9, far, now), Duration::from_millis(50));
        // The stored form of a deadline survives its encoding.
        let deadline = now + Duration::from_millis(500);
        assert_eq!(decode(encode(deadline)), deadline);
    }

    #[test]
    fn busy_budgets_are_explicit_and_bounded() {
        assert_eq!(BusyBudget::new(Duration::ZERO), Err(BusyBudgetError::Zero));
        assert_eq!(
            BusyBudget::new(BUSY_CEILING + Duration::from_millis(1)),
            Err(BusyBudgetError::AboveCeiling)
        );
        assert_eq!(BusyBudget::new(BUSY_CEILING), Ok(BusyBudget::ceiling()));
        assert_eq!(
            BusyBudget::new(Duration::from_millis(10)).map(BusyBudget::duration),
            Ok(Duration::from_millis(10))
        );
    }

    #[test]
    fn a_second_sqlite_lock_wait_receives_only_the_unused_budget() -> Result<(), BoxError> {
        let fixture = tempfile::tempdir()?;
        let first = fixture.path().join("first.sqlite");
        let second = fixture.path().join("second.sqlite");
        let mut waiting = Connection::open(&first)?;
        waiting.execute_batch("CREATE TABLE records (id INTEGER PRIMARY KEY)")?;
        waiting.execute(
            "ATTACH DATABASE ?1 AS second",
            [second.to_str().ok_or("path encoding")?],
        )?;
        waiting.execute_batch("CREATE TABLE second.records (id INTEGER PRIMARY KEY)")?;
        let first_lock = Connection::open(&first)?;
        let second_lock = Connection::open(&second)?;
        first_lock.execute_batch("BEGIN IMMEDIATE")?;
        second_lock.execute_batch("BEGIN IMMEDIATE")?;
        let deadline = OperationDeadline::default();
        let budget = Duration::from_millis(600);
        let guard = deadline.start(budget);
        let origin = decode(deadline.nanos.load(Ordering::Relaxed)) - budget;
        let elapsed = Arc::new(AtomicU64::new(0));
        let clock = Arc::clone(&elapsed);
        let sleeper = Arc::clone(&elapsed);
        let mut first_lock = Some(first_lock);
        deadline.install_with_clock(
            &mut waiting,
            move || origin + Duration::from_nanos(clock.load(Ordering::Relaxed)),
            move |pause| {
                let elapsed = sleeper.fetch_add(pause.as_nanos() as u64, Ordering::Relaxed)
                    + pause.as_nanos() as u64;
                if elapsed >= 400_000_000 {
                    drop(first_lock.take());
                }
            },
        )?;
        waiting.execute("INSERT INTO main.records VALUES (1)", [])?;
        let first_wait = Duration::from_nanos(elapsed.load(Ordering::Relaxed));
        assert!((Duration::from_millis(400)..Duration::from_millis(450)).contains(&first_wait));
        let second_result = waiting.execute("INSERT INTO second.records VALUES (1)", []);
        assert!(matches!(&second_result, Err(error) if is_busy(error)));
        assert_eq!(
            Duration::from_nanos(elapsed.load(Ordering::Relaxed)),
            budget
        );
        drop(guard);
        second_lock.execute_batch("ROLLBACK")?;
        let count: i64 =
            waiting.query_row("SELECT count(*) FROM second.records", [], |row| row.get(0))?;
        assert_eq!(count, 0);
        Ok(())
    }

    #[test]
    fn a_busy_database_is_reported_as_busy() -> Result<(), BoxError> {
        let fixture = tempfile::tempdir()?;
        let directory = fixture.path().canonicalize()?;
        let store = initialize_store_roots(StoreLocation::Development {
            repository: &directory,
        })?;
        let mut owner = StoreEvidenceIndex::open(&store)?;
        let (plan, run) = ids()?;
        let blocker = Connection::open(index_path(&directory))?;
        blocker.execute_batch("BEGIN IMMEDIATE")?;
        assert!(matches!(
            write_run(&mut owner, &plan, &campaign("campaign.a")?, &run),
            Err(CampaignHistoryError::Index(IndexPublicationError::Busy))
        ));
        // Nothing of the refused write was committed.
        let runs: i64 = owner.index.connection.query_row(
            "SELECT count(*) FROM main.campaign_runs",
            [],
            |row| row.get(0),
        )?;
        assert_eq!(runs, 0);
        blocker.execute_batch("ROLLBACK")?;
        assert!(write_run(&mut owner, &plan, &campaign("campaign.a")?, &run).is_ok());
        drop(blocker);
        drop(owner);
        Ok(())
    }

    #[test]
    fn the_opener_uses_the_budget_remaining_after_runtime_admission() -> Result<(), BoxError> {
        let fixture = tempfile::tempdir()?;
        let directory = fixture.path().canonicalize()?;
        let store = initialize_store_roots(StoreLocation::Development {
            repository: &directory,
        })?;
        let path = index_path(&directory);
        let blocker = Connection::open(&path)?;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
        blocker.execute_batch("CREATE TABLE seed (value INTEGER); BEGIN EXCLUSIVE")?;
        let clock = TestClock {
            origin: *EPOCH.get_or_init(Instant::now),
            elapsed: Arc::default(),
        };
        let deadline = OperationDeadline {
            clock: Some(clock.clone()),
            ..Default::default()
        };
        let result = StoreEvidenceIndex::open_with_deadline(&store, deadline, || {
            clock.advance(Duration::from_millis(400));
            Ok((
                LINKED_SQLITE_VERSION.into(),
                LINKED_SQLITE_SOURCE_ID.into(),
                true,
                false,
            ))
        });
        assert!(matches!(result, Err(IndexPublicationError::Busy)));
        assert_eq!(clock.now().duration_since(clock.origin), BUSY_CEILING);
        blocker.execute_batch("ROLLBACK")?;
        Ok(())
    }

    #[test]
    fn an_older_index_in_rollback_mode_is_refused_untouched() -> Result<(), BoxError> {
        let fixture = tempfile::tempdir()?;
        let directory = fixture.path().canonicalize()?;
        let store = initialize_store_roots(StoreLocation::Development {
            repository: &directory,
        })?;
        let path = index_path(&directory);
        let older = Connection::open(&path)?;
        for (_, _, create) in super::super::all_objects(4).ok_or("missing v4 schema")? {
            older.execute_batch(create)?;
        }
        older.pragma_update(None, "application_id", super::super::APPLICATION_ID)?;
        older.pragma_update(None, "user_version", 4)?;
        drop(older);
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
        let original = std::fs::read(&path)?;
        assert!(matches!(
            StoreEvidenceIndex::open(&store),
            Err(IndexPublicationError::Runtime(
                RuntimeAdmissionError::JournalMode(mode)
            )) if mode == "delete"
        ));
        assert_eq!(std::fs::read(&path)?, original);
        assert_eq!(std::fs::read_dir(store.index_directory()?)?.count(), 1);
        let after = Connection::open(path)?;
        let mode: String = after.query_row("PRAGMA journal_mode", [], |row| row.get(0))?;
        assert_eq!(mode, "delete");
        let version: i64 = after.query_row("PRAGMA user_version", [], |row| row.get(0))?;
        assert_eq!(version, 4);
        Ok(())
    }

    #[test]
    fn a_second_handle_cannot_open_while_the_owner_holds_the_directory() -> Result<(), BoxError> {
        let fixture = tempfile::tempdir()?;
        let directory = fixture.path().canonicalize()?;
        let store = initialize_store_roots(StoreLocation::Development {
            repository: &directory,
        })?;
        let owner = StoreEvidenceIndex::open(&store)?;
        assert!(matches!(
            StoreEvidenceIndex::open(&store),
            Err(IndexPublicationError::InitializationBusy)
        ));
        drop(owner);
        let _second_owner = StoreEvidenceIndex::open(&store)?;
        Ok(())
    }

    #[test]
    fn a_busy_schema_step_is_reported_as_busy_by_every_store_path() -> Result<(), BoxError> {
        let busy_schema = || {
            IndexSchemaError::Sqlite(rusqlite::Error::SqliteFailure(
                rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_BUSY),
                None,
            ))
        };
        assert!(matches!(
            IndexPublicationError::from(busy_schema()),
            IndexPublicationError::Busy
        ));
        assert!(matches!(
            CampaignHistoryError::from(busy_schema()),
            CampaignHistoryError::Index(IndexPublicationError::Busy)
        ));
        assert!(matches!(
            SnapshotError::from(busy_schema()),
            SnapshotError::Index(IndexPublicationError::Busy)
        ));
        assert!(matches!(
            QueryError::from(busy_schema()),
            QueryError::Index(IndexPublicationError::Busy)
        ));
        assert!(matches!(
            SupportingRecordError::from(busy_schema()),
            SupportingRecordError::Index(IndexPublicationError::Busy)
        ));
        assert!(matches!(
            VerificationReceiptError::from(busy_schema()),
            VerificationReceiptError::Index(IndexPublicationError::Busy)
        ));
        let other = IndexSchemaError::UnsupportedVersion(9);
        assert!(matches!(
            IndexPublicationError::from(other),
            IndexPublicationError::Schema(_)
        ));
        Ok(())
    }

    fn index_path(directory: &Path) -> PathBuf {
        directory.join(".eqm/store/index/evidence.sqlite3")
    }

    fn campaign(name: &str) -> Result<CampaignId, BoxError> {
        Ok(CampaignId::new(name)?)
    }

    fn ids() -> Result<(PlanId, RunId), BoxError> {
        Ok((PlanId::new("plan.fixture")?, RunId::new("run.fixture")?))
    }

    fn write_run(
        owner: &mut StoreEvidenceIndex<'_>,
        plan: &PlanId,
        campaign: &CampaignId,
        run: &RunId,
    ) -> Result<(), CampaignHistoryError> {
        owner.record_campaign_run(plan, Sha256Digest::hash_content(b"plan"), campaign, run)
    }

    #[test]
    fn a_busy_write_waits_for_its_budget_and_commits_nothing() -> Result<(), BoxError> {
        let fixture = tempfile::tempdir()?;
        let directory = fixture.path().canonicalize()?;
        let store = initialize_store_roots(StoreLocation::Development {
            repository: &directory,
        })?;
        let mut owner = StoreEvidenceIndex::open(&store)?;
        let (plan, run) = ids()?;
        let campaign = campaign("campaign.a")?;
        assert_eq!(owner.busy_budget(), BusyBudget::ceiling());
        for budget in [
            BusyBudget::ceiling(),
            BusyBudget::new(Duration::from_millis(10))?,
        ] {
            owner.set_busy_budget(budget)?;
            assert_eq!(owner.busy_budget(), budget);
            let blocker = Connection::open(index_path(&directory))?;
            blocker.execute_batch("BEGIN IMMEDIATE")?;
            let started = Instant::now();
            assert!(matches!(
                write_run(&mut owner, &plan, &campaign, &run),
                Err(CampaignHistoryError::Index(IndexPublicationError::Busy))
            ));
            // One wait of about the budget: at least the budget, and no
            // stacked retry beyond it.
            let waited = started.elapsed();
            assert!(
                waited >= budget.duration(),
                "waited {waited:?} for {budget:?}"
            );
            assert!(
                waited < budget.duration() + Duration::from_millis(250),
                "waited {waited:?} for {budget:?}"
            );
            // Nothing from the refused write is committed, in either table it
            // would have written.
            for table in ["acquisition_plans", "campaign_runs"] {
                let rows: i64 = owner.index.connection.query_row(
                    &format!("SELECT count(*) FROM main.{table}"),
                    [],
                    |row| row.get(0),
                )?;
                assert_eq!(rows, 0, "{table}");
            }
            drop(blocker);
        }
        owner.set_busy_budget(BusyBudget::ceiling())?;
        assert!(write_run(&mut owner, &plan, &campaign, &run).is_ok());
        Ok(())
    }

    #[test]
    fn a_concurrent_reader_never_blocks_the_owner_and_bounds_checkpoints() -> Result<(), BoxError> {
        let fixture = tempfile::tempdir()?;
        let directory = fixture.path().canonicalize()?;
        let store = initialize_store_roots(StoreLocation::Development {
            repository: &directory,
        })?;
        let mut owner = StoreEvidenceIndex::open(&store)?;
        let (plan, run) = ids()?;
        // The linked runtime and the local configuration are admitted as they are.
        let facts = RuntimeFacts::read(&owner.index.connection)?;
        assert_eq!(admit_runtime(&facts), Ok(()));
        assert_eq!(facts.journal_mode, "wal");
        assert_eq!(facts.wal_autocheckpoint, 0);
        assert!(!facts.checkpoint_on_close);
        assert!(write_run(&mut owner, &plan, &campaign("campaign.a")?, &run).is_ok());
        // A reader on another connection keeps an older read snapshot.
        let reader = Connection::open(index_path(&directory))?;
        reader.execute_batch("BEGIN")?;
        let seen: i64 = reader.query_row("SELECT count(*) FROM main.campaign_runs", [], |row| {
            row.get(0)
        })?;
        assert_eq!(seen, 1);
        assert!(write_run(&mut owner, &plan, &campaign("campaign.b")?, &run).is_ok());
        let wal = directory.join(".eqm/store/index/evidence.sqlite3-wal");
        assert!(std::fs::metadata(&wal)?.len() > 0);
        let before = std::fs::metadata(&wal)?.len();
        // While the reader holds its snapshot, no checkpoint mode completes:
        // the passive one gives up and the waiting ones stop at the budget.
        let passive = owner.checkpoint(CheckpointMode::Passive)?;
        assert!(!passive.complete(), "{passive:?}");
        let started = Instant::now();
        let full = owner.checkpoint(CheckpointMode::Full)?;
        assert!(!full.complete(), "{full:?}");
        assert!(full.busy(), "{full:?}");
        let waited = started.elapsed();
        assert!(
            (BUSY_CEILING - Duration::from_millis(100)..BUSY_CEILING + Duration::from_millis(250))
                .contains(&waited),
            "waited {waited:?}"
        );
        let short_budget = BusyBudget::new(Duration::from_millis(25))?;
        owner.set_busy_budget(short_budget)?;
        let started = Instant::now();
        let truncate = owner.checkpoint(CheckpointMode::Truncate)?;
        let waited = started.elapsed();
        assert!((short_budget.duration()..Duration::from_millis(275)).contains(&waited));
        assert!(!truncate.complete(), "{truncate:?}");
        assert_eq!(std::fs::metadata(&wal)?.len(), before);
        // The snapshot is still coherent for the reader.
        let again: i64 =
            reader.query_row("SELECT count(*) FROM main.campaign_runs", [], |row| {
                row.get(0)
            })?;
        assert_eq!(again, 1);
        reader.execute_batch("COMMIT")?;
        drop(reader);
        let full = owner.checkpoint(CheckpointMode::Full)?;
        assert!(full.complete(), "{full:?}");
        assert!(
            std::fs::metadata(&wal)?.len() > 0,
            "full keeps the log file"
        );
        let truncate = owner.checkpoint(CheckpointMode::Truncate)?;
        assert!(truncate.complete(), "{truncate:?}");
        assert_eq!(std::fs::metadata(&wal)?.len(), 0, "truncate resets the log");
        Ok(())
    }
}
