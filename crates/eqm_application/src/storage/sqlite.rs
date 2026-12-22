//! Versioned SQLite index initialization and schema admission.

use rusqlite::{Connection, OptionalExtension, TransactionBehavior, config::DbConfig, params};
use std::error::Error;
use std::fmt::{self, Display, Formatter};

#[cfg(any(
    all(target_os = "macos", target_arch = "aarch64"),
    all(target_os = "linux", target_arch = "x86_64")
))]
mod contention;
#[cfg(any(
    all(target_os = "macos", target_arch = "aarch64"),
    all(target_os = "linux", target_arch = "x86_64")
))]
pub use contention::{
    BUSY_CEILING, BusyBudget, BusyBudgetError, CheckpointMode, CheckpointOutcome,
    LINKED_SQLITE_SOURCE_ID, LINKED_SQLITE_VERSION, RuntimeAdmissionError, RuntimeFacts,
    admit_runtime, admit_runtime_identity,
};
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
    CommittedEvidenceReference, ImportDelivery, IndexPublicationError, ReadOnlyEvidenceIndex,
    StoreEvidenceIndex,
};
#[cfg(any(
    all(target_os = "macos", target_arch = "aarch64"),
    all(target_os = "linux", target_arch = "x86_64")
))]
mod history;
#[cfg(any(
    all(target_os = "macos", target_arch = "aarch64"),
    all(target_os = "linux", target_arch = "x86_64")
))]
pub use history::{
    CampaignHistoryError, RecordedCampaign, RecordedInvocation, RecordedRun, RunState,
};
#[cfg(any(
    all(target_os = "macos", target_arch = "aarch64"),
    all(target_os = "linux", target_arch = "x86_64")
))]
mod supporting;
#[cfg(any(
    all(target_os = "macos", target_arch = "aarch64"),
    all(target_os = "linux", target_arch = "x86_64")
))]
pub use supporting::{SupportingRecordError, SupportingRecordExpectation};
#[cfg(any(
    all(target_os = "macos", target_arch = "aarch64"),
    all(target_os = "linux", target_arch = "x86_64")
))]
mod receipts;
#[cfg(any(
    all(target_os = "macos", target_arch = "aarch64"),
    all(target_os = "linux", target_arch = "x86_64")
))]
pub use receipts::{
    MAX_MATERIAL_REFERENCES, VerificationReceiptError, VerificationReceiptExpectation,
    VerificationReceiptOriginal,
};
#[cfg(any(
    all(target_os = "macos", target_arch = "aarch64"),
    all(target_os = "linux", target_arch = "x86_64")
))]
mod snapshots;
#[cfg(any(
    all(target_os = "macos", target_arch = "aarch64"),
    all(target_os = "linux", target_arch = "x86_64")
))]
pub use snapshots::{EvidenceSnapshot, SnapshotError, SnapshotReference, read_evidence_snapshot};
#[cfg(any(
    all(target_os = "macos", target_arch = "aarch64"),
    all(target_os = "linux", target_arch = "x86_64")
))]
mod frozen;
#[cfg(any(
    all(target_os = "macos", target_arch = "aarch64"),
    all(target_os = "linux", target_arch = "x86_64")
))]
pub use frozen::{
    FreezeEvaluationError, FreezeEvaluationRequest, FrozenEvaluationInputs, FrozenEvidenceOriginal,
    FrozenSupportingInput, FrozenVerificationInput, FrozenVerificationOriginal,
};
#[cfg(any(
    all(target_os = "macos", target_arch = "aarch64"),
    all(target_os = "linux", target_arch = "x86_64")
))]
mod decisions;
#[cfg(any(
    all(target_os = "macos", target_arch = "aarch64"),
    all(target_os = "linux", target_arch = "x86_64")
))]
pub(crate) use decisions::input_manifest as decision_input_manifest;
#[cfg(any(
    all(target_os = "macos", target_arch = "aarch64"),
    all(target_os = "linux", target_arch = "x86_64")
))]
pub use decisions::{ArchivedDecision, DecisionArchiveError, DecisionArchiveReference};
#[cfg(any(
    all(target_os = "macos", target_arch = "aarch64"),
    all(target_os = "linux", target_arch = "x86_64")
))]
mod recovery;
#[cfg(any(
    all(target_os = "macos", target_arch = "aarch64"),
    all(target_os = "linux", target_arch = "x86_64")
))]
pub(crate) use publication::INDEX_FILE_NAMES;
#[cfg(any(
    all(target_os = "macos", target_arch = "aarch64"),
    all(target_os = "linux", target_arch = "x86_64")
))]
pub(crate) use recovery::is_staging_name;
#[cfg(any(
    all(target_os = "macos", target_arch = "aarch64"),
    all(target_os = "linux", target_arch = "x86_64")
))]
pub use recovery::{
    RecoveryArea, RecoveryError, RecoveryObservation, inspect_interrupted_publication,
};
#[cfg(any(
    all(target_os = "macos", target_arch = "aarch64"),
    all(target_os = "linux", target_arch = "x86_64")
))]
mod queries;
#[cfg(any(
    all(target_os = "macos", target_arch = "aarch64"),
    all(target_os = "linux", target_arch = "x86_64")
))]
pub use queries::{CoordinateQuery, LocatedReference, QueryError, query_evidence};
#[cfg(any(
    all(target_os = "macos", target_arch = "aarch64"),
    all(target_os = "linux", target_arch = "x86_64")
))]
mod leases;
#[cfg(any(
    all(target_os = "macos", target_arch = "aarch64"),
    all(target_os = "linux", target_arch = "x86_64")
))]
pub use leases::{LeaseError, LeaseId, LeaseKind, LeasePolicy, LiveStorageLease, RecoveredLease};
#[cfg(any(
    all(target_os = "macos", target_arch = "aarch64"),
    all(target_os = "linux", target_arch = "x86_64")
))]
mod garbage;
#[cfg(any(
    all(target_os = "macos", target_arch = "aarch64"),
    all(target_os = "linux", target_arch = "x86_64")
))]
pub use garbage::{
    ReclamationError, ReclamationOutcome, ReclamationRequest, ReclamationTarget, RetentionClass,
    RetentionPolicy, RetentionRule,
};
#[cfg(any(
    all(target_os = "macos", target_arch = "aarch64"),
    all(target_os = "linux", target_arch = "x86_64")
))]
mod rebuild;
#[cfg(any(
    all(target_os = "macos", target_arch = "aarch64"),
    all(target_os = "linux", target_arch = "x86_64")
))]
pub use rebuild::{IndexRebuildError, IndexRebuildLimits};
#[cfg(any(
    all(target_os = "macos", target_arch = "aarch64"),
    all(target_os = "linux", target_arch = "x86_64")
))]
mod migration;
#[cfg(any(
    all(target_os = "macos", target_arch = "aarch64"),
    all(target_os = "linux", target_arch = "x86_64")
))]
pub use migration::{IndexMigrationError, PreparedIndexMigration, prepare_index_migration};

const APPLICATION_ID: i32 = i32::from_be_bytes(*b"EQM1");

/// The current local index version, independent of evidence and result schemas.
pub const EVIDENCE_INDEX_VERSION: i32 = 8;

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

// Index version 2 adds recorded campaign history. Each level is additive:
// an upgrade creates the next level's tables and never rewrites a row.
/// Three triggers that make one recorded-history table append-only.
///
/// Rows that record what was delivered are never replaced, updated or
/// deleted through the index, whatever conflict handling a writer uses. A
/// writer can disable trigger execution for its own connection; that is
/// treated as corruption of the index. Explicit retention is a separate,
/// later operation.
macro_rules! append_only_history {
    ($table:literal, $key:literal) => {
        append_only_history!($table, $key, "recorded campaign history is immutable")
    };
    ($table:literal, $key:literal, $reason:literal) => {
        (
            (
                "trigger",
                concat!($table, "_rejects_replacement"),
                concat!(
                    "CREATE TRIGGER ",
                    $table,
                    "_rejects_replacement\nBEFORE INSERT ON ",
                    $table,
                    "\nBEGIN\n    SELECT RAISE(ABORT, '",
                    $reason,
                    "')\n    WHERE EXISTS (SELECT 1 FROM ",
                    $table,
                    " WHERE ",
                    $key,
                    ");\nEND"
                ),
            ),
            (
                "trigger",
                concat!($table, "_rejects_update"),
                concat!(
                    "CREATE TRIGGER ",
                    $table,
                    "_rejects_update\nBEFORE UPDATE ON ",
                    $table,
                    "\nBEGIN\n    SELECT RAISE(ABORT, '",
                    $reason,
                    "');\nEND"
                ),
            ),
            (
                "trigger",
                concat!($table, "_rejects_delete"),
                concat!(
                    "CREATE TRIGGER ",
                    $table,
                    "_rejects_delete\nBEFORE DELETE ON ",
                    $table,
                    "\nBEGIN\n    SELECT RAISE(ABORT, '",
                    $reason,
                    "');\nEND"
                ),
            ),
        )
    };
}

const APPEND_ONLY_HISTORY: [(&str, &str, &str); 12] = [
    append_only_history!(
        "acquisition_plans",
        "plan = NEW.plan OR digest = NEW.digest"
    )
    .0,
    append_only_history!(
        "acquisition_plans",
        "plan = NEW.plan OR digest = NEW.digest"
    )
    .1,
    append_only_history!(
        "acquisition_plans",
        "plan = NEW.plan OR digest = NEW.digest"
    )
    .2,
    append_only_history!(
        "campaign_runs",
        "plan = NEW.plan AND campaign = NEW.campaign AND run = NEW.run"
    )
    .0,
    append_only_history!(
        "campaign_runs",
        "plan = NEW.plan AND campaign = NEW.campaign AND run = NEW.run"
    )
    .1,
    append_only_history!(
        "campaign_runs",
        "plan = NEW.plan AND campaign = NEW.campaign AND run = NEW.run"
    )
    .2,
    append_only_history!(
        "worker_receipts",
        "plan = NEW.plan AND campaign = NEW.campaign AND run = NEW.run"
    )
    .0,
    append_only_history!(
        "worker_receipts",
        "plan = NEW.plan AND campaign = NEW.campaign AND run = NEW.run"
    )
    .1,
    append_only_history!(
        "worker_receipts",
        "plan = NEW.plan AND campaign = NEW.campaign AND run = NEW.run"
    )
    .2,
    append_only_history!(
        "campaign_supersessions",
        "plan = NEW.plan AND superseded = NEW.superseded AND replacement = NEW.replacement"
    )
    .0,
    append_only_history!(
        "campaign_supersessions",
        "plan = NEW.plan AND superseded = NEW.superseded AND replacement = NEW.replacement"
    )
    .1,
    append_only_history!(
        "campaign_supersessions",
        "plan = NEW.plan AND superseded = NEW.superseded AND replacement = NEW.replacement"
    )
    .2,
];

const V2_OBJECTS: [(&str, &str, &str); 14] = [
    (
        "table",
        "acquisition_plans",
        "CREATE TABLE acquisition_plans (
    plan TEXT PRIMARY KEY CHECK (length(CAST(plan AS BLOB)) BETWEEN 1 AND 255),
    digest BLOB NOT NULL UNIQUE CHECK (length(digest) = 32)
) STRICT, WITHOUT ROWID",
    ),
    (
        "table",
        "campaign_runs",
        "CREATE TABLE campaign_runs (
    plan TEXT NOT NULL REFERENCES acquisition_plans(plan),
    campaign TEXT NOT NULL CHECK (length(CAST(campaign AS BLOB)) BETWEEN 1 AND 255),
    run TEXT NOT NULL CHECK (length(CAST(run AS BLOB)) BETWEEN 1 AND 255),
    PRIMARY KEY (plan, campaign, run)
) STRICT, WITHOUT ROWID",
    ),
    (
        "table",
        "worker_receipts",
        "CREATE TABLE worker_receipts (
    plan TEXT NOT NULL,
    campaign TEXT NOT NULL,
    run TEXT NOT NULL,
    outcome INTEGER NOT NULL CHECK (outcome BETWEEN 1 AND 3),
    PRIMARY KEY (plan, campaign, run),
    FOREIGN KEY (plan, campaign, run) REFERENCES campaign_runs (plan, campaign, run)
) STRICT, WITHOUT ROWID",
    ),
    (
        "table",
        "campaign_supersessions",
        "CREATE TABLE campaign_supersessions (
    plan TEXT NOT NULL REFERENCES acquisition_plans(plan),
    superseded TEXT NOT NULL CHECK (length(CAST(superseded AS BLOB)) BETWEEN 1 AND 255),
    replacement TEXT NOT NULL CHECK (length(CAST(replacement AS BLOB)) BETWEEN 1 AND 255),
    CHECK (superseded <> replacement),
    PRIMARY KEY (plan, superseded, replacement)
) STRICT, WITHOUT ROWID",
    ),
    (
        "table",
        "campaign_selections",
        "CREATE TABLE campaign_selections (
    plan TEXT PRIMARY KEY REFERENCES acquisition_plans(plan),
    campaign TEXT NOT NULL CHECK (length(CAST(campaign AS BLOB)) BETWEEN 1 AND 255)
) STRICT, WITHOUT ROWID",
    ),
    (
        "trigger",
        "campaign_supersession_relates_started_runs",
        "CREATE TRIGGER campaign_supersession_relates_started_runs
BEFORE INSERT ON campaign_supersessions
BEGIN
    SELECT RAISE(ABORT, 'superseded campaign has no started run')
    WHERE NOT EXISTS (SELECT 1 FROM campaign_runs
                      WHERE plan = NEW.plan AND campaign = NEW.superseded);
    SELECT RAISE(ABORT, 'replacement campaign has no started run')
    WHERE NOT EXISTS (SELECT 1 FROM campaign_runs
                      WHERE plan = NEW.plan AND campaign = NEW.replacement);
END",
    ),
    (
        "trigger",
        "campaign_run_has_plan",
        "CREATE TRIGGER campaign_run_has_plan
BEFORE INSERT ON campaign_runs
BEGIN
    SELECT RAISE(ABORT, 'campaign run names an unrecorded plan')
    WHERE NOT EXISTS (SELECT 1 FROM acquisition_plans WHERE plan = NEW.plan);
END",
    ),
    (
        "trigger",
        "worker_receipt_has_started_run",
        "CREATE TRIGGER worker_receipt_has_started_run
BEFORE INSERT ON worker_receipts
BEGIN
    SELECT RAISE(ABORT, 'worker receipt names a run that was not started')
    WHERE NOT EXISTS (SELECT 1 FROM campaign_runs
                      WHERE plan = NEW.plan AND campaign = NEW.campaign AND run = NEW.run);
END",
    ),
    (
        "trigger",
        "campaign_supersession_has_plan",
        "CREATE TRIGGER campaign_supersession_has_plan
BEFORE INSERT ON campaign_supersessions
BEGIN
    SELECT RAISE(ABORT, 'campaign supersession names an unrecorded plan')
    WHERE NOT EXISTS (SELECT 1 FROM acquisition_plans WHERE plan = NEW.plan);
    SELECT RAISE(ABORT, 'superseded campaign is the current selection')
    WHERE EXISTS (SELECT 1 FROM campaign_selections
                  WHERE plan = NEW.plan AND campaign = NEW.superseded);
END",
    ),
    (
        "trigger",
        "campaign_supersession_is_acyclic",
        "CREATE TRIGGER campaign_supersession_is_acyclic
BEFORE INSERT ON campaign_supersessions
BEGIN
    SELECT RAISE(ABORT, 'campaign supersession closes a cycle')
    WHERE EXISTS (
        WITH RECURSIVE chain(campaign) AS (
            SELECT NEW.replacement
            UNION
            SELECT next.replacement
            FROM campaign_supersessions AS next
            JOIN chain ON next.superseded = chain.campaign
            WHERE next.plan = NEW.plan
        )
        SELECT 1 FROM chain WHERE campaign = NEW.superseded
    );
END",
    ),
    (
        "trigger",
        "campaign_selection_is_current",
        "CREATE TRIGGER campaign_selection_is_current
BEFORE INSERT ON campaign_selections
BEGIN
    SELECT RAISE(ABORT, 'selected campaign has no started run')
    WHERE NOT EXISTS (SELECT 1 FROM campaign_runs
                      WHERE plan = NEW.plan AND campaign = NEW.campaign);
    SELECT RAISE(ABORT, 'selected campaign is superseded')
    WHERE EXISTS (SELECT 1 FROM campaign_supersessions
                  WHERE plan = NEW.plan AND superseded = NEW.campaign);
END",
    ),
    (
        "trigger",
        "campaign_selection_update_is_current",
        "CREATE TRIGGER campaign_selection_update_is_current
BEFORE UPDATE ON campaign_selections
BEGIN
    SELECT RAISE(ABORT, 'selected campaign has no started run')
    WHERE NOT EXISTS (SELECT 1 FROM campaign_runs
                      WHERE plan = NEW.plan AND campaign = NEW.campaign);
    SELECT RAISE(ABORT, 'selected campaign is superseded')
    WHERE EXISTS (SELECT 1 FROM campaign_supersessions
                  WHERE plan = NEW.plan AND superseded = NEW.campaign);
END",
    ),
    (
        "trigger",
        "campaign_selection_keeps_plan",
        "CREATE TRIGGER campaign_selection_keeps_plan
BEFORE UPDATE ON campaign_selections
BEGIN
    SELECT RAISE(ABORT, 'a plan keeps its selection row')
    WHERE NEW.plan <> OLD.plan;
END",
    ),
    (
        "trigger",
        "campaign_selection_is_not_deleted",
        "CREATE TRIGGER campaign_selection_is_not_deleted
BEFORE DELETE ON campaign_selections
BEGIN
    SELECT RAISE(ABORT, 'a plan keeps its selection row');
END",
    ),
];

/// Schema objects introduced by one index version: kind, name and exact SQL.
fn objects(version: i32) -> Option<Vec<(&'static str, &'static str, &'static str)>> {
    match version {
        1 => Some(
            V1_TABLES
                .iter()
                .map(|(name, sql)| ("table", *name, *sql))
                .collect(),
        ),
        2 => {
            let mut objects = V2_OBJECTS.to_vec();
            objects.extend(APPEND_ONLY_HISTORY);
            Some(objects)
        }
        3 => Some(vec![(
            "table",
            "supporting_originals",
            "CREATE TABLE supporting_originals (
    kind INTEGER NOT NULL CHECK (kind BETWEEN 1 AND 4),
    context_digest BLOB NOT NULL CHECK (length(context_digest) = 32),
    record_digest BLOB NOT NULL CHECK (length(record_digest) = 32),
    raw_digest BLOB NOT NULL REFERENCES raw_objects(digest),
    PRIMARY KEY (kind, context_digest, record_digest, raw_digest)
) STRICT, WITHOUT ROWID",
        )]),
        4 => Some(vec![
            (
                "table",
                "verification_receipts",
                "CREATE TABLE verification_receipts (
    binding_digest BLOB NOT NULL CHECK (length(binding_digest) = 32),
    verifier_digest BLOB NOT NULL CHECK (length(verifier_digest) = 32),
    raw_digest BLOB NOT NULL REFERENCES raw_objects(digest),
    PRIMARY KEY (binding_digest, verifier_digest, raw_digest)
) STRICT, WITHOUT ROWID",
            ),
            (
                "table",
                "verification_material",
                "CREATE TABLE verification_material (
    binding_digest BLOB NOT NULL CHECK (length(binding_digest) = 32),
    verifier_digest BLOB NOT NULL CHECK (length(verifier_digest) = 32),
    receipt_digest BLOB NOT NULL CHECK (length(receipt_digest) = 32),
    material_digest BLOB NOT NULL REFERENCES raw_objects(digest),
    PRIMARY KEY (binding_digest, verifier_digest, receipt_digest, material_digest),
    FOREIGN KEY (binding_digest, verifier_digest, receipt_digest)
        REFERENCES verification_receipts(binding_digest, verifier_digest, raw_digest)
) STRICT, WITHOUT ROWID",
            ),
        ]),
        5 => Some(vec![
            (
                "table",
                "evidence_coordinates",
                "CREATE TABLE evidence_coordinates (
    attempt_id INTEGER NOT NULL,
    raw_digest BLOB NOT NULL CHECK (length(raw_digest) = 32),
    specification_digest BLOB NOT NULL CHECK (length(specification_digest) = 32),
    policy_digest BLOB NOT NULL CHECK (length(policy_digest) = 32),
    PRIMARY KEY (attempt_id, raw_digest),
    FOREIGN KEY (attempt_id, raw_digest)
        REFERENCES committed_evidence(attempt_id, raw_digest)
) STRICT, WITHOUT ROWID",
            ),
            (
                "index",
                "evidence_coordinates_by_specification",
                "CREATE INDEX evidence_coordinates_by_specification
ON evidence_coordinates (specification_digest, attempt_id, raw_digest)",
            ),
            (
                "index",
                "evidence_coordinates_by_policy",
                "CREATE INDEX evidence_coordinates_by_policy
ON evidence_coordinates (policy_digest, attempt_id, raw_digest)",
            ),
            (
                "index",
                "execution_attempts_by_campaign",
                "CREATE INDEX execution_attempts_by_campaign
ON execution_attempts (campaign, id)",
            ),
            (
                "index",
                "execution_attempts_by_attempt",
                "CREATE INDEX execution_attempts_by_attempt
ON execution_attempts (attempt, id)",
            ),
            (
                "index",
                "execution_attempts_by_subject",
                "CREATE INDEX execution_attempts_by_subject
ON execution_attempts (subject, id)",
            ),
        ]),
        6 => Some(vec![
            (
                "table",
                "storage_leases",
                "CREATE TABLE storage_leases (
    id BLOB PRIMARY KEY CHECK (length(id) = 16),
    kind INTEGER NOT NULL CHECK (kind IN (1, 2)),
    started_seconds INTEGER NOT NULL,
    started_nanos INTEGER NOT NULL CHECK (started_nanos BETWEEN 0 AND 999999999),
    expires_seconds INTEGER NOT NULL,
    expires_nanos INTEGER NOT NULL CHECK (expires_nanos BETWEEN 0 AND 999999999),
    CHECK ((started_seconds, started_nanos) < (expires_seconds, expires_nanos))
) STRICT, WITHOUT ROWID",
            ),
            (
                "table",
                "archive_originals",
                "CREATE TABLE archive_originals (
    archive_digest BLOB NOT NULL CHECK (length(archive_digest) = 32),
    raw_digest BLOB NOT NULL REFERENCES raw_objects(digest),
    PRIMARY KEY (archive_digest, raw_digest)
) STRICT, WITHOUT ROWID",
            ),
            (
                "index",
                "archive_originals_by_raw",
                "CREATE INDEX archive_originals_by_raw ON archive_originals (raw_digest, archive_digest)",
            ),
        ]),
        7 => {
            let mut objects = vec![
                (
                    "table",
                    "acquisition_invocations",
                    "CREATE TABLE acquisition_invocations (
    plan TEXT NOT NULL,
    campaign TEXT NOT NULL,
    run TEXT NOT NULL,
    selection TEXT NOT NULL CHECK (length(CAST(selection AS BLOB)) BETWEEN 1 AND 511),
    expected_cases BLOB NOT NULL CHECK (length(expected_cases) BETWEEN 2 AND 1048576),
    PRIMARY KEY (plan, campaign, run),
    FOREIGN KEY (plan, campaign, run) REFERENCES campaign_runs (plan, campaign, run)
) STRICT, WITHOUT ROWID",
                ),
                (
                    "table",
                    "acquisition_publications",
                    "CREATE TABLE acquisition_publications (
    plan TEXT NOT NULL,
    campaign TEXT NOT NULL,
    run TEXT NOT NULL,
    evidence_digest BLOB NOT NULL CHECK (length(evidence_digest) = 32),
    PRIMARY KEY (plan, campaign, run),
    FOREIGN KEY (plan, campaign, run) REFERENCES acquisition_invocations (plan, campaign, run)
) STRICT, WITHOUT ROWID",
                ),
                (
                    "table",
                    "acquisition_terminals",
                    "CREATE TABLE acquisition_terminals (
    plan TEXT NOT NULL,
    campaign TEXT NOT NULL,
    run TEXT NOT NULL,
    reason INTEGER NOT NULL CHECK (reason BETWEEN 1 AND 7),
    evidence_digest BLOB NOT NULL CHECK ((reason = 1 AND length(evidence_digest) = 32)
        OR (reason <> 1 AND length(evidence_digest) = 0)),
    PRIMARY KEY (plan, campaign, run),
    FOREIGN KEY (plan, campaign, run) REFERENCES acquisition_invocations (plan, campaign, run),
    FOREIGN KEY (plan, campaign, run) REFERENCES worker_receipts (plan, campaign, run)
) STRICT, WITHOUT ROWID",
                ),
            ];
            let key = append_only_history!(
                "acquisition_invocations",
                "plan = NEW.plan AND campaign = NEW.campaign AND run = NEW.run"
            );
            objects.extend([key.0, key.1, key.2]);
            let key = append_only_history!(
                "acquisition_publications",
                "plan = NEW.plan AND campaign = NEW.campaign AND run = NEW.run"
            );
            objects.extend([key.0, key.1, key.2]);
            let key = append_only_history!(
                "acquisition_terminals",
                "plan = NEW.plan AND campaign = NEW.campaign AND run = NEW.run"
            );
            objects.extend([key.0, key.1, key.2]);
            Some(objects)
        }
        8 => {
            let key = append_only_history!(
                "decision_archives",
                "decision = NEW.decision",
                "recorded decision archives are immutable"
            );
            Some(vec![
                (
                    "table",
                    "decision_archives",
                    "CREATE TABLE decision_archives (
    decision BLOB PRIMARY KEY CHECK (length(decision) = 32),
    decision_raw BLOB NOT NULL,
    inputs_raw BLOB NOT NULL,
    FOREIGN KEY (decision, decision_raw) REFERENCES archive_originals (archive_digest, raw_digest),
    FOREIGN KEY (decision, inputs_raw) REFERENCES archive_originals (archive_digest, raw_digest)
) STRICT, WITHOUT ROWID",
                ),
                key.0,
                key.1,
                key.2,
            ])
        }
        _ => None,
    }
}

/// Every schema object of an index version, from the first level to the named
/// one.
fn all_objects(version: i32) -> Option<Vec<(&'static str, &'static str, &'static str)>> {
    let levels = (1..=version).map(objects).collect::<Option<Vec<_>>>()?;
    Some(levels.into_iter().flatten().collect())
}

/// Why a connection could not be admitted to the versioned evidence index.
#[derive(Debug)]
pub enum IndexSchemaError {
    /// The database header names a different application.
    ForeignApplication(i32),
    /// An unmarked database already contains version or schema data.
    UnmanagedDatabase,
    /// The application metadata names a version this writer cannot handle.
    UnsupportedVersion(i32),
    /// An older owned index requires an explicit protected migration.
    MigrationRequired(i32),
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
            Self::MigrationRequired(version) => {
                write!(
                    formatter,
                    "evidence index version {version} requires explicit migration"
                )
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
    /// An older owned schema requires the explicit native migration workflow.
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
            for (_, _, create) in all_objects(EVIDENCE_INDEX_VERSION)
                .ok_or(IndexSchemaError::UnsupportedVersion(EVIDENCE_INDEX_VERSION))?
            {
                transaction.execute_batch(create)?;
            }
            transaction.pragma_update(None, "application_id", APPLICATION_ID)?;
            transaction.pragma_update(None, "user_version", EVIDENCE_INDEX_VERSION)?;
        } else if application == APPLICATION_ID && version != EVIDENCE_INDEX_VERSION {
            if !(1..EVIDENCE_INDEX_VERSION).contains(&version) {
                return Err(IndexSchemaError::UnsupportedVersion(version));
            }
            verify_version(&transaction, version)?;
            return Err(IndexSchemaError::MigrationRequired(version));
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

/// Upgrades an older owned index one additive level at a time.
///
/// Each existing level is verified against its own exact tables before the
/// next level is created. A version outside the supported range or a schema
/// that disagrees with its declared version leaves the index unchanged.
#[cfg(any(
    test,
    all(target_os = "macos", target_arch = "aarch64"),
    all(target_os = "linux", target_arch = "x86_64")
))]
fn upgrade(connection: &Connection, from: i32) -> Result<(), IndexSchemaError> {
    if !(1..=EVIDENCE_INDEX_VERSION).contains(&from) {
        return Err(IndexSchemaError::UnsupportedVersion(from));
    }
    for version in from..EVIDENCE_INDEX_VERSION {
        verify_version(connection, version)?;
        for (_, _, create) in
            objects(version + 1).ok_or(IndexSchemaError::UnsupportedVersion(version + 1))?
        {
            connection.execute_batch(create)?;
        }
        connection.pragma_update(None, "user_version", version + 1)?;
    }
    Ok(())
}

fn verify_schema(connection: &Connection) -> Result<(), IndexSchemaError> {
    verify_version(connection, EVIDENCE_INDEX_VERSION)
}

fn verify_version(connection: &Connection, version: i32) -> Result<(), IndexSchemaError> {
    verify_connection(connection)?;
    let (application, actual) = header(connection)?;
    if application != APPLICATION_ID {
        return Err(IndexSchemaError::ForeignApplication(application));
    }
    if actual != version {
        return Err(IndexSchemaError::UnsupportedVersion(actual));
    }
    let mut expected = all_objects(version).ok_or(IndexSchemaError::UnsupportedVersion(version))?;
    let expected_count = expected.len() as i64;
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
    let mut statement = connection
        .prepare("SELECT type = ?2 AND sql = ?3 FROM main.sqlite_schema WHERE name = ?1")?;
    expected.sort_unstable();
    for (kind, name, expected) in expected {
        if statement
            .query_row(params![name, kind, expected], |row| row.get(0))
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

    type UpgradedRow = (
        Vec<u8>,
        i64,
        Vec<u8>,
        Vec<u8>,
        String,
        String,
        String,
        String,
        String,
    );

    fn assert_constraint(result: rusqlite::Result<usize>) {
        assert!(
            matches!(result, Err(rusqlite::Error::SqliteFailure(error, _))
                if error.code == ErrorCode::ConstraintViolation)
        );
    }

    fn upgrade_fixture(
        mut connection: Connection,
    ) -> Result<SqliteEvidenceIndex, IndexSchemaError> {
        connection.set_db_config(DbConfig::SQLITE_DBCONFIG_ENABLE_FKEY, true)?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let (_, version) = header(&transaction)?;
        upgrade(&transaction, version)?;
        transaction.commit()?;
        SqliteEvidenceIndex::initialize(connection)
    }

    fn version_one_index(path: &std::path::Path) -> Result<(), Box<dyn Error>> {
        let old = Connection::open(path)?;
        for (_, create) in V1_TABLES {
            old.execute_batch(create)?;
        }
        old.pragma_update(None, "application_id", APPLICATION_ID)?;
        old.pragma_update(None, "user_version", 1)?;
        old.execute_batch(
            "INSERT INTO main.raw_objects VALUES (X'0100000000000000000000000000000000000000000000000000000000000000', 1);
             INSERT INTO main.semantic_objects VALUES (X'0200000000000000000000000000000000000000000000000000000000000000');
             INSERT INTO main.evidence_originals VALUES (
                 X'0100000000000000000000000000000000000000000000000000000000000000',
                 X'0200000000000000000000000000000000000000000000000000000000000000');
             INSERT INTO main.execution_attempts (subject, plan, campaign, run, logical_case, attempt)
                 VALUES (X'7375626A656374', 'plan', 'campaign', 'run', 'case', 'attempt');
             INSERT INTO main.committed_evidence VALUES (1,
                 X'0100000000000000000000000000000000000000000000000000000000000000');",
        )?;
        Ok(())
    }

    #[test]
    fn version_one_index_upgrades_additively_without_rewriting_rows() -> Result<(), Box<dyn Error>>
    {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("upgrade.sqlite3");
        version_one_index(&path)?;
        let index = upgrade_fixture(Connection::open(&path)?)?;
        let connection = &index.connection;
        assert_eq!(
            header(connection)?,
            (APPLICATION_ID, EVIDENCE_INDEX_VERSION)
        );
        let retained: [i64; 5] = connection.query_row(
            "SELECT (SELECT count(*) FROM main.raw_objects),
                    (SELECT count(*) FROM main.semantic_objects),
                    (SELECT count(*) FROM main.evidence_originals),
                    (SELECT count(*) FROM main.execution_attempts),
                    (SELECT count(*) FROM main.committed_evidence)",
            [],
            |row| {
                Ok([
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                ])
            },
        )?;
        assert_eq!(retained, [1; 5]);
        let row: UpgradedRow = connection.query_row(
            "SELECT objects.digest, objects.byte_length, originals.semantic_digest,
                    attempts.subject, attempts.plan, attempts.campaign, attempts.run,
                    attempts.logical_case, attempts.attempt
             FROM main.committed_evidence AS reference
             JOIN main.evidence_originals AS originals ON originals.raw_digest = reference.raw_digest
             JOIN main.raw_objects AS objects ON objects.digest = originals.raw_digest
             JOIN main.execution_attempts AS attempts ON attempts.id = reference.attempt_id",
            [],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                    row.get(6)?,
                    row.get(7)?,
                    row.get(8)?,
                ))
            },
        )?;
        let mut expected_raw = [0_u8; 32];
        expected_raw[0] = 1;
        let mut expected_semantic = [0_u8; 32];
        expected_semantic[0] = 2;
        assert_eq!(
            row,
            (
                expected_raw.to_vec(),
                1,
                expected_semantic.to_vec(),
                b"subject".to_vec(),
                "plan".to_owned(),
                "campaign".to_owned(),
                "run".to_owned(),
                "case".to_owned(),
                "attempt".to_owned()
            )
        );
        for name in [
            "acquisition_plans",
            "campaign_runs",
            "worker_receipts",
            "campaign_supersessions",
            "campaign_selections",
        ] {
            let rows: i64 =
                connection.query_row(&format!("SELECT count(*) FROM main.{name}"), [], |row| {
                    row.get(0)
                })?;
            assert_eq!(rows, 0, "{name}");
        }
        drop(index);
        SqliteEvidenceIndex::initialize(Connection::open(&path)?)?.check_schema()?;
        Ok(())
    }

    #[test]
    fn version_two_campaign_survives_additive_supporting_record_upgrade()
    -> Result<(), Box<dyn Error>> {
        let old = Connection::open_in_memory()?;
        old.pragma_update(None, "application_id", APPLICATION_ID)?;
        old.pragma_update(None, "user_version", 2)?;
        for (_, _, create) in all_objects(2).ok_or("version 2")? {
            old.execute_batch(create)?;
        }
        let digest = [7_u8; 32];
        old.execute(
            "INSERT INTO main.acquisition_plans VALUES ('fixture.plan', ?1)",
            [digest.as_slice()],
        )?;
        old.execute(
            "INSERT INTO main.campaign_runs VALUES ('fixture.plan', 'fixture.campaign', 'fixture.run')",
            [],
        )?;
        let index = upgrade_fixture(old)?;
        let (runs, originals): (i64, i64) = index.connection.query_row(
            "SELECT (SELECT count(*) FROM main.campaign_runs WHERE run = 'fixture.run'),
                    (SELECT count(*) FROM main.supporting_originals)",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        assert_eq!((runs, originals), (1, 0));
        assert_eq!(
            header(&index.connection)?,
            (APPLICATION_ID, EVIDENCE_INDEX_VERSION)
        );
        Ok(())
    }

    #[test]
    fn version_three_supporting_reference_survives_additive_receipt_upgrade()
    -> Result<(), Box<dyn Error>> {
        let old = Connection::open_in_memory()?;
        old.pragma_update(None, "application_id", APPLICATION_ID)?;
        old.pragma_update(None, "user_version", 3)?;
        for (_, _, create) in all_objects(3).ok_or("version 3")? {
            old.execute_batch(create)?;
        }
        let digest = [9_u8; 32];
        old.execute(
            "INSERT INTO main.raw_objects VALUES (?1, 6)",
            [digest.as_slice()],
        )?;
        old.execute(
            "INSERT INTO main.supporting_originals VALUES (1, ?1, ?1, ?1)",
            [digest.as_slice()],
        )?;
        let index = upgrade_fixture(old)?;
        let (supporting, receipts, material): (i64, i64, i64) = index.connection.query_row(
            "SELECT (SELECT count(*) FROM main.supporting_originals),
                    (SELECT count(*) FROM main.verification_receipts),
                    (SELECT count(*) FROM main.verification_material)",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )?;
        assert_eq!((supporting, receipts, material), (1, 0, 0));
        assert_eq!(
            header(&index.connection)?,
            (APPLICATION_ID, EVIDENCE_INDEX_VERSION)
        );
        Ok(())
    }

    #[test]
    fn version_four_receipt_survives_additive_coordinate_upgrade() -> Result<(), Box<dyn Error>> {
        let old = Connection::open_in_memory()?;
        old.pragma_update(None, "application_id", APPLICATION_ID)?;
        old.pragma_update(None, "user_version", 4)?;
        for (_, _, create) in all_objects(4).ok_or("version 4")? {
            old.execute_batch(create)?;
        }
        let digest = [4_u8; 32];
        old.execute(
            "INSERT INTO main.raw_objects VALUES (?1, 5)",
            [digest.as_slice()],
        )?;
        old.execute(
            "INSERT INTO main.verification_receipts VALUES (?1, ?1, ?1)",
            [digest.as_slice()],
        )?;
        let index = upgrade_fixture(old)?;
        let (receipts, coordinates): (i64, i64) = index.connection.query_row(
            "SELECT (SELECT count(*) FROM main.verification_receipts),
                    (SELECT count(*) FROM main.evidence_coordinates)",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        assert_eq!((receipts, coordinates), (1, 0));
        assert_eq!(
            header(&index.connection)?,
            (APPLICATION_ID, EVIDENCE_INDEX_VERSION)
        );
        Ok(())
    }

    #[test]
    fn version_five_coordinates_survive_additive_lease_upgrade() -> Result<(), Box<dyn Error>> {
        let old = Connection::open_in_memory()?;
        old.pragma_update(None, "application_id", APPLICATION_ID)?;
        old.pragma_update(None, "user_version", 5)?;
        for (_, _, create) in all_objects(5).ok_or("version 5")? {
            old.execute_batch(create)?;
        }
        old.execute_batch(
            "INSERT INTO raw_objects VALUES (zeroblob(32), 7);
             INSERT INTO semantic_objects VALUES (zeroblob(32));
             INSERT INTO evidence_originals VALUES (zeroblob(32), zeroblob(32));
             INSERT INTO execution_attempts VALUES (1, X'01', 'p', 'c', 'r', 'c', 'a');
             INSERT INTO committed_evidence VALUES (1, zeroblob(32));
             INSERT INTO evidence_coordinates VALUES (1, zeroblob(32), zeroblob(32), zeroblob(32));",
        )?;
        let index = upgrade_fixture(old)?;
        let counts: (i64, i64, i64) = index.connection.query_row(
            "SELECT (SELECT count(*) FROM evidence_coordinates),
                    (SELECT count(*) FROM storage_leases),
                    (SELECT count(*) FROM archive_originals)",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )?;
        assert_eq!(counts, (1, 0, 0));
        assert_eq!(
            header(&index.connection)?,
            (APPLICATION_ID, EVIDENCE_INDEX_VERSION)
        );
        Ok(())
    }

    #[test]
    fn upgrade_rejects_newer_mistaken_and_mismatched_versions_untouched()
    -> Result<(), Box<dyn Error>> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("reject.sqlite3");
        version_one_index(&path)?;
        let tables = |connection: &Connection| -> rusqlite::Result<i64> {
            connection.query_row(
                "SELECT count(*) FROM main.sqlite_schema WHERE name NOT GLOB 'sqlite_*'",
                [],
                |row| row.get(0),
            )
        };

        let newer = Connection::open(&path)?;
        newer.pragma_update(None, "user_version", EVIDENCE_INDEX_VERSION + 1)?;
        drop(newer);
        assert!(matches!(
            SqliteEvidenceIndex::initialize(Connection::open(&path)?),
            Err(IndexSchemaError::UnsupportedVersion(actual))
                if actual == EVIDENCE_INDEX_VERSION + 1
        ));
        let verify = Connection::open(&path)?;
        assert_eq!(
            header(&verify)?,
            (APPLICATION_ID, EVIDENCE_INDEX_VERSION + 1)
        );
        assert_eq!(tables(&verify)?, V1_TABLES.len() as i64);
        drop(verify);

        let mistaken = Connection::open(&path)?;
        mistaken.pragma_update(None, "user_version", 1)?;
        mistaken.execute_batch(
            "DROP TABLE main.committed_evidence;
             CREATE TABLE committed_evidence (attempt_id INTEGER, raw_digest BLOB);",
        )?;
        drop(mistaken);
        assert!(matches!(
            SqliteEvidenceIndex::initialize(Connection::open(&path)?),
            Err(IndexSchemaError::SchemaMismatch)
        ));
        let verify = Connection::open(&path)?;
        assert_eq!(header(&verify)?, (APPLICATION_ID, 1));
        assert_eq!(tables(&verify)?, V1_TABLES.len() as i64);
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
