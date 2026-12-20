//! Exact, bounded recovery manifests for the local discoverability index.

use super::decisions::validate_decision_pair;
use super::history::validate_recorded_history;
use super::leases::EpochMark;
use super::publication::check_current_database;
use super::{
    EVIDENCE_INDEX_VERSION, IndexPublicationError, SqliteEvidenceIndex, StoreEvidenceIndex,
    all_objects, verify_schema,
};
use crate::storage::objects::{read_installed_original_observed, same_original_state};
use crate::storage::retention::{PublicationPin, StoreReclamationGuard};
use crate::storage::{InstallError, StoreRoots};
use eqm_domain::{
    AttemptId, CampaignId, LogicalCaseId, MAX_RAW_EVIDENCE_BYTES, PlanId, RawEvidenceObject,
    RawObjectDigest, RunId, Sha256Digest,
};
use eqm_protocol::CheckedEvidenceResultV2;
use rusqlite::config::DbConfig;
use rusqlite::types::{FromSqlError, ValueRef};
use rusqlite::{Connection, TransactionBehavior, params, params_from_iter};
use rustix::fs::{AtFlags, Dir, Stat, statat};
use std::collections::{BTreeMap, BTreeSet};
use std::error::Error;
use std::fmt::{self, Display, Formatter};
use std::io;
use std::num::NonZeroUsize;

const FORMAT: &[u8] = b"EQM-INDEX-RECOVERY\0\x01";
const FORMAT_INDEX_VERSION: i32 = EVIDENCE_INDEX_VERSION;
const PRE_RECEIPT_FORMAT_INDEX_VERSION: i32 = 6;
const PRE_RECEIPT_TABLE_COUNT: usize = 16;
const PRE_DECISION_FORMAT_INDEX_VERSION: i32 = 7;
const PRE_DECISION_TABLE_COUNT: usize = 19;

/// Explicit bounds for one complete capture or reconstruction.
#[derive(Clone, Copy, Debug)]
pub struct IndexRebuildLimits {
    /// Maximum metadata rows, summed across the captured relations.
    pub rows: NonZeroUsize,
    /// Maximum manifest bytes, capped by the raw-object limit.
    pub manifest_bytes: NonZeroUsize,
    /// Maximum installed original bytes to read and hash.
    pub original_bytes: NonZeroUsize,
    /// Maximum directory entries to inspect for exact original names.
    pub directory_entries: NonZeroUsize,
}

/// An unavailable or unsafe recovery operation.
#[derive(Debug)]
pub enum IndexRebuildError {
    /// The exact manifest differs from the separately preserved identity.
    ManifestDigest,
    /// The manifest format, index version, row shape or order is invalid.
    InvalidManifest,
    /// The operation would exceed a supplied resource limit.
    LimitExceeded,
    /// The destination already contains metadata.
    DestinationNotEmpty,
    /// A recorded original or evidence identity could not be validated.
    Original {
        /// Identity supplied by the manifest, independent of directory contents.
        digest: Sha256Digest,
        /// Failure reopening or reading the original, if applicable.
        error: Option<InstallError>,
    },
    /// A receipt's committed acquisition result could not be recovered.
    AcquisitionResult {
        /// Exact result digest recorded in the retained terminal receipt.
        digest: Sha256Digest,
        /// Failure reading or validating the named result.
        error: eqm_runner::EvidenceWriteError,
    },
    /// SQLite integrity or the retained index identity failed validation.
    Index(IndexPublicationError),
    /// The original directory could not be inspected.
    Io(io::Error),
}

impl Display for IndexRebuildError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        match self {
            Self::ManifestDigest => formatter.write_str("recovery manifest digest mismatch"),
            Self::InvalidManifest => formatter.write_str("invalid recovery manifest metadata"),
            Self::LimitExceeded => formatter.write_str("index recovery exceeds its limits"),
            Self::DestinationNotEmpty => formatter.write_str("rebuild requires an empty index"),
            Self::Original {
                digest,
                error: Some(error),
            } => {
                write!(formatter, "retained original {digest} unavailable: {error}")
            }
            Self::Original {
                digest,
                error: None,
            } => {
                write!(
                    formatter,
                    "retained original {digest} has an invalid identity or name"
                )
            }
            Self::Index(error) => write!(formatter, "cannot use recovery index: {error}"),
            Self::AcquisitionResult { digest, error } => write!(
                formatter,
                "acquisition result {digest} unavailable during recovery: {error}"
            ),
            Self::Io(error) => write!(formatter, "cannot inspect original directory: {error}"),
        }
    }
}

impl Error for IndexRebuildError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Index(error) => Some(error),
            Self::Original {
                error: Some(error), ..
            } => Some(error),
            Self::Io(error) => Some(error),
            Self::AcquisitionResult { error, .. } => Some(error),
            _ => None,
        }
    }
}

impl From<IndexPublicationError> for IndexRebuildError {
    fn from(error: IndexPublicationError) -> Self {
        Self::Index(error)
    }
}

impl From<rusqlite::Error> for IndexRebuildError {
    fn from(error: rusqlite::Error) -> Self {
        IndexPublicationError::from(error).into()
    }
}

impl From<FromSqlError> for IndexRebuildError {
    fn from(_: FromSqlError) -> Self {
        Self::InvalidManifest
    }
}

type RebuildResult<T> = Result<T, IndexRebuildError>;

struct Table {
    name: &'static str,
    select: &'static str,
    insert: &'static str,
    populated: &'static str,
    fields: &'static [u8],
}

macro_rules! table {
    ($name:literal, $columns:literal, $order:literal, $bind:literal, $fields:literal) => {
        Table {
            name: $name,
            select: concat!(
                "SELECT ",
                $columns,
                " FROM main.",
                $name,
                " ORDER BY ",
                $order
            ),
            insert: concat!(
                "INSERT INTO main.",
                $name,
                " (",
                $columns,
                ") VALUES (",
                $bind,
                ")"
            ),
            populated: concat!("SELECT EXISTS(SELECT 1 FROM main.", $name, ")"),
            fields: $fields,
        }
    };
}

const RAW_OBJECTS: usize = 0;
const EVIDENCE_ORIGINALS: usize = 2;
const EXECUTION_ATTEMPTS: usize = 3;
const COMMITTED_EVIDENCE: usize = 4;
const EVIDENCE_COORDINATES: usize = 13;
const STORAGE_LEASES: usize = 14;
const ARCHIVE_ORIGINALS: usize = 15;
const ACQUISITION_TERMINALS: usize = 18;
const DECISION_ARCHIVES: usize = 19;

#[rustfmt::skip]
const TABLES: &[Table] = &[
    table!("raw_objects", "digest,byte_length", "digest", "?,?", b"bi"),
    table!("semantic_objects", "digest", "digest", "?", b"b"),
    table!("evidence_originals", "raw_digest,semantic_digest", "raw_digest", "?,?", b"bb"),
    table!("execution_attempts", "id,subject,plan,campaign,run,logical_case,attempt", "id", "?,?,?,?,?,?,?", b"ibttttt"),
    table!("committed_evidence", "attempt_id,raw_digest", "attempt_id,raw_digest", "?,?", b"ib"),
    table!("acquisition_plans", "plan,digest", "plan", "?,?", b"tb"),
    table!("campaign_runs", "plan,campaign,run", "plan,campaign,run", "?,?,?", b"ttt"),
    table!("worker_receipts", "plan,campaign,run,outcome", "plan,campaign,run", "?,?,?,?", b"ttti"),
    table!("campaign_supersessions", "plan,superseded,replacement", "plan,superseded,replacement", "?,?,?", b"ttt"),
    table!("campaign_selections", "plan,campaign", "plan", "?,?", b"tt"),
    table!("supporting_originals", "kind,context_digest,record_digest,raw_digest", "kind,context_digest,record_digest,raw_digest", "?,?,?,?", b"ibbb"),
    table!("verification_receipts", "binding_digest,verifier_digest,raw_digest", "binding_digest,verifier_digest,raw_digest", "?,?,?", b"bbb"),
    table!("verification_material", "binding_digest,verifier_digest,receipt_digest,material_digest", "binding_digest,verifier_digest,receipt_digest,material_digest", "?,?,?,?", b"bbbb"),
    table!("evidence_coordinates", "attempt_id,raw_digest,specification_digest,policy_digest", "attempt_id,raw_digest", "?,?,?,?", b"ibbb"),
    table!("storage_leases", "id,kind,started_seconds,started_nanos,expires_seconds,expires_nanos", "id", "?,?,?,?,?,?", b"biiiii"),
    table!("archive_originals", "archive_digest,raw_digest", "archive_digest,raw_digest", "?,?", b"bb"),
    table!("acquisition_invocations", "plan,campaign,run,selection,expected_cases", "plan,campaign,run", "?,?,?,?,?", b"ttttb"),
    table!("acquisition_publications", "plan,campaign,run,evidence_digest", "plan,campaign,run", "?,?,?,?", b"tttb"),
    table!("acquisition_terminals", "plan,campaign,run,reason,evidence_digest", "plan,campaign,run", "?,?,?,?,?", b"tttib"),
    table!("decision_archives", "decision,decision_raw,inputs_raw", "decision", "?,?,?", b"bbb"),
];

fn format_tables(version: i32) -> RebuildResult<&'static [Table]> {
    match version {
        FORMAT_INDEX_VERSION => Ok(TABLES),
        PRE_DECISION_FORMAT_INDEX_VERSION => Ok(&TABLES[..PRE_DECISION_TABLE_COUNT]),
        PRE_RECEIPT_FORMAT_INDEX_VERSION => Ok(&TABLES[..PRE_RECEIPT_TABLE_COUNT]),
        _ => Err(IndexRebuildError::InvalidManifest),
    }
}

fn take_entry(remaining: &mut usize) -> RebuildResult<()> {
    *remaining = remaining
        .checked_sub(1)
        .ok_or(IndexRebuildError::LimitExceeded)?;
    Ok(())
}

fn append(bytes: &mut Vec<u8>, more: &[u8], limit: usize) -> RebuildResult<()> {
    if more.len() > limit.saturating_sub(bytes.len()) {
        return Err(IndexRebuildError::LimitExceeded);
    }
    bytes.extend_from_slice(more);
    Ok(())
}

fn byte_limit(limits: IndexRebuildLimits) -> usize {
    limits.manifest_bytes.get().min(MAX_RAW_EVIDENCE_BYTES)
}

// Fixed relation order, each row preceded by 1 and each relation ended by 0.
// Values are signed big-endian i64 or u32-length-prefixed byte sequences.
fn encode(connection: &Connection, limits: IndexRebuildLimits) -> RebuildResult<Vec<u8>> {
    encode_version_projection(connection, EVIDENCE_INDEX_VERSION, limits)
}

/// Encodes the source schema in the current logical recovery format. Relations
/// introduced after the admitted source version are encoded as empty.
pub(super) fn encode_version_projection(
    connection: &Connection,
    source_version: i32,
    limits: IndexRebuildLimits,
) -> RebuildResult<Vec<u8>> {
    encode_projection(
        connection,
        source_version,
        FORMAT_INDEX_VERSION,
        TABLES,
        limits,
    )
}

fn encode_projection(
    connection: &Connection,
    source_version: i32,
    format_version: i32,
    tables: &[Table],
    limits: IndexRebuildLimits,
) -> RebuildResult<Vec<u8>> {
    let objects = all_objects(source_version).ok_or(IndexRebuildError::InvalidManifest)?;
    let limit = byte_limit(limits);
    let mut bytes = Vec::new();
    append(&mut bytes, FORMAT, limit)?;
    append(&mut bytes, &format_version.to_be_bytes(), limit)?;
    let mut remaining = limits.rows.get();
    for table in tables {
        if !objects
            .iter()
            .any(|(kind, name, _)| *kind == "table" && *name == table.name)
        {
            append(&mut bytes, &[0], limit)?;
            continue;
        }
        let mut statement = connection.prepare(table.select)?;
        let mut rows = statement.query([])?;
        while let Some(row) = rows.next()? {
            take_entry(&mut remaining)?;
            append(&mut bytes, &[1], limit)?;
            for (column, field) in table.fields.iter().enumerate() {
                match (field, row.get_ref(column)?) {
                    (b'i', ValueRef::Integer(value)) => {
                        append(&mut bytes, &value.to_be_bytes(), limit)?
                    }
                    (b'b', ValueRef::Blob(value)) | (b't', ValueRef::Text(value)) => {
                        let length = u32::try_from(value.len())
                            .map_err(|_| IndexRebuildError::LimitExceeded)?;
                        append(&mut bytes, &length.to_be_bytes(), limit)?;
                        append(&mut bytes, value, limit)?;
                    }
                    _ => return Err(IndexRebuildError::InvalidManifest),
                }
            }
        }
        append(&mut bytes, &[0], limit)?;
    }
    Ok(bytes)
}

fn read_prefix<'a>(bytes: &mut &'a [u8], length: usize) -> RebuildResult<&'a [u8]> {
    let (prefix, rest) = bytes
        .split_at_checked(length)
        .ok_or(IndexRebuildError::InvalidManifest)?;
    *bytes = rest;
    Ok(prefix)
}

fn read_array<const N: usize>(bytes: &mut &[u8]) -> RebuildResult<[u8; N]> {
    read_prefix(bytes, N)?
        .try_into()
        .map_err(|_| IndexRebuildError::InvalidManifest)
}

fn visit_rows(
    mut bytes: &[u8],
    limits: IndexRebuildLimits,
    mut visit: impl FnMut(usize, &[ValueRef<'_>]) -> RebuildResult<()>,
) -> RebuildResult<usize> {
    if bytes.len() > byte_limit(limits) {
        return Err(IndexRebuildError::LimitExceeded);
    }
    if read_prefix(&mut bytes, FORMAT.len())? != FORMAT {
        return Err(IndexRebuildError::InvalidManifest);
    }
    let tables = format_tables(i32::from_be_bytes(read_array(&mut bytes)?))?;
    let mut remaining = limits.rows.get();
    let mut fields = Vec::new();
    for (index, table) in tables.iter().enumerate() {
        loop {
            match read_array(&mut bytes)? {
                [0] => break,
                [1] => take_entry(&mut remaining)?,
                _ => return Err(IndexRebuildError::InvalidManifest),
            }
            fields.clear();
            for field in table.fields {
                let value = if *field == b'i' {
                    ValueRef::Integer(i64::from_be_bytes(read_array(&mut bytes)?))
                } else {
                    let length = u32::from_be_bytes(read_array(&mut bytes)?) as usize;
                    let data = read_prefix(&mut bytes, length)?;
                    if *field == b't' {
                        str::from_utf8(data).map_err(|_| IndexRebuildError::InvalidManifest)?;
                        ValueRef::Text(data)
                    } else {
                        ValueRef::Blob(data)
                    }
                };
                fields.push(value);
            }
            visit(index, &fields)?;
        }
    }
    if !bytes.is_empty() {
        return Err(IndexRebuildError::InvalidManifest);
    }
    Ok(remaining)
}

fn stored_digest(field: ValueRef<'_>) -> RebuildResult<Sha256Digest> {
    Ok(Sha256Digest::from_bytes(
        field
            .as_blob()?
            .try_into()
            .map_err(|_| IndexRebuildError::InvalidManifest)?,
    ))
}

fn invalid_original(digest: Sha256Digest) -> IndexRebuildError {
    IndexRebuildError::Original {
        digest,
        error: None,
    }
}

struct OriginalState {
    digest: Sha256Digest,
    state: Stat,
}

struct EvidenceIdentity {
    subject: Sha256Digest,
    specification: Sha256Digest,
    policy: Sha256Digest,
}

struct ValidatedOriginals {
    states: BTreeMap<String, OriginalState>,
    evidence: BTreeMap<Sha256Digest, EvidenceIdentity>,
}

fn validate_originals(
    store: &StoreRoots,
    manifest: &[u8],
    limits: IndexRebuildLimits,
) -> RebuildResult<ValidatedOriginals> {
    let mut raw = BTreeMap::new();
    let mut semantic = BTreeMap::new();
    let mut published = BTreeSet::new();
    let mut decisions = BTreeMap::new();
    let mut archive_links = BTreeMap::<_, BTreeSet<_>>::new();
    let mut remaining_bytes = limits.original_bytes.get();
    visit_rows(manifest, limits, |index, fields| {
        if index == RAW_OBJECTS {
            let digest = stored_digest(fields[0])?;
            let ValueRef::Integer(length) = fields[1] else {
                return Err(IndexRebuildError::InvalidManifest);
            };
            let length = usize::try_from(length)
                .ok()
                .and_then(NonZeroUsize::new)
                .filter(|length| length.get() <= MAX_RAW_EVIDENCE_BYTES)
                .ok_or(IndexRebuildError::InvalidManifest)?;
            if raw.insert(digest, length).is_some() {
                return Err(IndexRebuildError::InvalidManifest);
            }
            remaining_bytes = remaining_bytes
                .checked_sub(length.get())
                .ok_or(IndexRebuildError::LimitExceeded)?;
        } else if index == EVIDENCE_ORIGINALS {
            let digest = stored_digest(fields[0])?;
            if !raw.contains_key(&digest)
                || semantic.insert(digest, stored_digest(fields[1])?).is_some()
            {
                return Err(IndexRebuildError::InvalidManifest);
            }
        } else if index == ACQUISITION_TERMINALS && fields[3].as_i64()? == 1 {
            published.insert(stored_digest(fields[4])?);
        } else if index == ARCHIVE_ORIGINALS {
            archive_links
                .entry(stored_digest(fields[0])?)
                .or_default()
                .insert(stored_digest(fields[1])?);
        } else if index == DECISION_ARCHIVES {
            let decision = stored_digest(fields[0])?;
            let raw_digest = stored_digest(fields[1])?;
            let inputs = stored_digest(fields[2])?;
            if !raw.contains_key(&raw_digest)
                || !raw.contains_key(&inputs)
                || decisions.insert(raw_digest, (decision, inputs)).is_some()
            {
                return Err(IndexRebuildError::InvalidManifest);
            }
        }
        Ok(())
    })?;
    let mut states = BTreeMap::new();
    let mut evidence = BTreeMap::new();
    for (digest, length) in raw {
        let (original, state) =
            read_installed_original_observed(store, digest, length).map_err(|error| {
                IndexRebuildError::Original {
                    digest,
                    error: Some(error),
                }
            })?;
        if let Some(&(decision, inputs)) = decisions.get(&digest) {
            let backing = validate_decision_pair(decision, original.bytes(), inputs)
                .map_err(|_| invalid_original(digest))?;
            let links = archive_links
                .get(&decision)
                .ok_or(IndexRebuildError::InvalidManifest)?;
            if !backing.is_subset(links) {
                return Err(IndexRebuildError::InvalidManifest);
            }
        }
        if let Some(expected) = semantic.get(&digest) {
            let checked = CheckedEvidenceResultV2::from_bytes(original.bytes())
                .map_err(|_| invalid_original(digest))?;
            if checked.semantic_identity().as_digest() != *expected
                || checked.record().id.parse::<Sha256Digest>().ok() != Some(*expected)
            {
                return Err(invalid_original(digest));
            }
            let identity = EvidenceIdentity {
                subject: Sha256Digest::hash_content(
                    &checked
                        .canonical_subject_bytes()
                        .map_err(|_| invalid_original(digest))?,
                ),
                specification: checked
                    .record()
                    .evidence_spec_digest
                    .parse()
                    .map_err(|_| invalid_original(digest))?,
                policy: checked
                    .record()
                    .policy_digest
                    .parse()
                    .map_err(|_| invalid_original(digest))?,
            };
            evidence.insert(digest, identity);
        }
        states.insert(digest.to_string(), OriginalState { digest, state });
    }
    check_exact_original_names(store, &states, limits.directory_entries)?;
    if !published.is_empty() {
        let repository = store
            .development_repository()
            .map_err(IndexPublicationError::Store)?;
        for digest in published {
            eqm_runner::validate_published_result_bounded(repository, digest, &mut remaining_bytes)
                .map_err(|error| match error {
                    eqm_runner::EvidenceWriteError::TooLarge => IndexRebuildError::LimitExceeded,
                    _ => IndexRebuildError::AcquisitionResult { digest, error },
                })?;
        }
    }
    Ok(ValidatedOriginals { states, evidence })
}

/// Check recorded coordinates and return only the pre-v5 references to backfill.
fn missing_coordinates<'a>(
    manifest: &[u8],
    limits: IndexRebuildLimits,
    evidence: &'a BTreeMap<Sha256Digest, EvidenceIdentity>,
) -> RebuildResult<BTreeMap<(i64, Sha256Digest), &'a EvidenceIdentity>> {
    let mut attempts = BTreeMap::new();
    let mut missing = BTreeMap::new();
    let remaining = visit_rows(manifest, limits, |table, fields| {
        match table {
            EXECUTION_ATTEMPTS => {
                if PlanId::new(fields[2].as_str()?).is_err()
                    || CampaignId::new(fields[3].as_str()?).is_err()
                    || RunId::new(fields[4].as_str()?).is_err()
                    || LogicalCaseId::new(fields[5].as_str()?).is_err()
                    || AttemptId::new(fields[6].as_str()?).is_err()
                {
                    return Err(IndexRebuildError::InvalidManifest);
                }
                let subject = Sha256Digest::hash_content(fields[1].as_blob()?);
                if attempts.insert(fields[0].as_i64()?, subject).is_some() {
                    return Err(IndexRebuildError::InvalidManifest);
                }
            }
            COMMITTED_EVIDENCE => {
                let attempt = fields[0].as_i64()?;
                let raw = stored_digest(fields[1])?;
                let identity = evidence
                    .get(&raw)
                    .ok_or(IndexRebuildError::InvalidManifest)?;
                if attempts.get(&attempt) != Some(&identity.subject)
                    || missing.insert((attempt, raw), identity).is_some()
                {
                    return Err(IndexRebuildError::InvalidManifest);
                }
            }
            EVIDENCE_COORDINATES => {
                let reference = (fields[0].as_i64()?, stored_digest(fields[1])?);
                let identity = missing
                    .remove(&reference)
                    .ok_or(IndexRebuildError::InvalidManifest)?;
                if stored_digest(fields[2])? != identity.specification
                    || stored_digest(fields[3])? != identity.policy
                {
                    return Err(IndexRebuildError::InvalidManifest);
                }
            }
            _ => {}
        }
        Ok(())
    })?;
    if missing.len() > remaining {
        return Err(IndexRebuildError::LimitExceeded);
    }
    Ok(missing)
}

fn check_exact_original_names(
    store: &StoreRoots,
    states: &BTreeMap<String, OriginalState>,
    budget: NonZeroUsize,
) -> RebuildResult<()> {
    if states.is_empty() {
        return Ok(());
    }
    let io_error = |error: rustix::io::Errno| IndexRebuildError::Io(error.into());
    let mut remaining = budget.get();
    let mut seen = 0;
    for entry in Dir::read_from(store.objects()).map_err(io_error)? {
        let entry = entry.map_err(io_error)?;
        let name = entry.file_name();
        if matches!(name.to_bytes(), b"." | b"..") {
            continue;
        }
        take_entry(&mut remaining)?;
        if let Some(original) = name.to_str().ok().and_then(|name| states.get(name)) {
            let current = statat(store.objects(), name, AtFlags::SYMLINK_NOFOLLOW)
                .map_err(|_| invalid_original(original.digest))?;
            if entry.ino() != current.st_ino || !same_original_state(&original.state, &current) {
                return Err(invalid_original(original.digest));
            }
            seen += 1;
        }
    }
    if seen != states.len() {
        return Err(IndexRebuildError::InvalidManifest);
    }
    Ok(())
}

fn check_original_states(
    store: &StoreRoots,
    states: &BTreeMap<String, OriginalState>,
) -> RebuildResult<()> {
    for (name, original) in states {
        let current = statat(store.objects(), name.as_str(), AtFlags::SYMLINK_NOFOLLOW)
            .map_err(|_| invalid_original(original.digest))?;
        if !same_original_state(&original.state, &current) {
            return Err(invalid_original(original.digest));
        }
    }
    Ok(())
}

fn replay_rows(
    connection: &Connection,
    bytes: &[u8],
    limits: IndexRebuildLimits,
) -> RebuildResult<()> {
    if !connection.db_config(DbConfig::SQLITE_DBCONFIG_ENABLE_TRIGGER)? {
        return Err(IndexRebuildError::InvalidManifest);
    }
    // The order in TABLES is the dependency order of the exact local schema.
    // Triggers recheck the campaign graph and selection as the rows are replayed.
    let mut inserts = TABLES
        .iter()
        .map(|table| connection.prepare(table.insert))
        .collect::<Result<Vec<_>, _>>()?;
    visit_rows(bytes, limits, |table, fields| {
        if table == STORAGE_LEASES {
            for (seconds, nanos) in [(fields[2], fields[3]), (fields[4], fields[5])] {
                EpochMark::read(seconds.as_i64()?, nanos.as_i64()?)
                    .map_err(|_| IndexRebuildError::InvalidManifest)?;
            }
        }
        inserts[table].execute(params_from_iter(fields))?;
        Ok(())
    })?;
    let mut statement = connection.prepare("SELECT plan FROM main.acquisition_plans")?;
    let mut rows = statement.query([])?;
    while let Some(row) = rows.next()? {
        let plan = PlanId::new(row.get_ref(0)?.as_str()?)
            .map_err(|_| IndexRebuildError::InvalidManifest)?;
        validate_recorded_history(connection, &plan)
            .map_err(|_| IndexRebuildError::InvalidManifest)?;
    }
    Ok(())
}

pub(super) struct CapturedRecoveryPoint {
    pub(super) manifest: RawEvidenceObject,
    originals: BTreeMap<String, OriginalState>,
}

impl CapturedRecoveryPoint {
    pub(super) fn check_original_states(&self, store: &StoreRoots) -> RebuildResult<()> {
        check_original_states(store, &self.originals)
    }
}

pub(super) fn validate_recovery_point(
    store: &StoreRoots,
    bytes: Vec<u8>,
    limits: IndexRebuildLimits,
) -> RebuildResult<CapturedRecoveryPoint> {
    let originals = validate_originals(store, &bytes, limits)?;
    missing_coordinates(&bytes, limits, &originals.evidence)?;
    // Prove that the bounded generation can be replayed with the real schema.
    let mut scratch = SqliteEvidenceIndex::initialize(Connection::open_in_memory()?)
        .map_err(IndexPublicationError::from)?;
    let scratch_rows = scratch.connection.transaction()?;
    replay_rows(&scratch_rows, &bytes, limits)?;
    let manifest = RawEvidenceObject::new(bytes).map_err(|_| IndexRebuildError::LimitExceeded)?;
    Ok(CapturedRecoveryPoint {
        manifest,
        originals: originals.states,
    })
}

impl StoreEvidenceIndex<'_> {
    /// Captures one committed index generation and validates its retained originals.
    ///
    /// Store the manifest bytes and their independently recorded digest in
    /// protected recovery custody. A later write requires a new capture to be
    /// part of the recovery point. The caller retains the referenced originals.
    pub fn capture_rebuild_manifest(
        &mut self,
        limits: IndexRebuildLimits,
    ) -> RebuildResult<RawEvidenceObject> {
        let _deadline = self.deadline.start(self.busy_budget().duration());
        let pin =
            PublicationPin::acquire(self.store).map_err(IndexPublicationError::PublicationPin)?;
        check_current_database(self.store, &self.database, &self.index.connection)?;
        let snapshot = self
            .index
            .connection
            .transaction_with_behavior(TransactionBehavior::Deferred)?;
        verify_schema(&snapshot).map_err(IndexPublicationError::from)?;
        let bytes = encode(&snapshot, limits)?;
        snapshot.commit()?;
        let recovery = validate_recovery_point(self.store, bytes, limits)?;
        check_current_database(self.store, &self.database, &self.index.connection)?;
        recovery.check_original_states(self.store)?;
        drop(pin);
        Ok(recovery.manifest)
    }

    /// Reconstructs an empty admitted index from a protected, exact recovery point.
    ///
    /// Supply the expected digest from independent recovery custody. All rows
    /// commit together after the installed originals and exact metadata match.
    /// Receipt references are discoverable as unchecked original inputs.
    pub fn rebuild_from_manifest(
        &mut self,
        manifest: &[u8],
        expected: RawObjectDigest,
        limits: IndexRebuildLimits,
    ) -> RebuildResult<()> {
        if manifest.len() > byte_limit(limits) {
            return Err(IndexRebuildError::LimitExceeded);
        }
        if RawObjectDigest::hash_content(manifest) != expected {
            return Err(IndexRebuildError::ManifestDigest);
        }
        let _deadline = self.deadline.start(self.busy_budget().duration());
        let _exclusive = StoreReclamationGuard::acquire(self.store)
            .map_err(IndexPublicationError::PublicationPin)?;
        check_current_database(self.store, &self.database, &self.index.connection)?;
        let originals = validate_originals(self.store, manifest, limits)?;
        let missing = missing_coordinates(manifest, limits, &originals.evidence)?;
        let transaction = self
            .index
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        verify_schema(&transaction).map_err(IndexPublicationError::from)?;
        for table in TABLES {
            if transaction.query_row(table.populated, [], |row| row.get(0))? {
                return Err(IndexRebuildError::DestinationNotEmpty);
            }
        }
        replay_rows(&transaction, manifest, limits)?;
        // Verify the exact original encoding, including retained older formats.
        let version = i32::from_be_bytes(read_array(&mut &manifest[FORMAT.len()..])?);
        let canonical = encode_projection(
            &transaction,
            EVIDENCE_INDEX_VERSION,
            version,
            format_tables(version)?,
            limits,
        )?;
        if canonical != manifest {
            return Err(IndexRebuildError::InvalidManifest);
        }
        {
            let mut insert = transaction.prepare(TABLES[EVIDENCE_COORDINATES].insert)?;
            for ((attempt, raw), identity) in missing {
                insert.execute(params![
                    attempt,
                    raw.as_bytes(),
                    identity.specification.as_bytes(),
                    identity.policy.as_bytes()
                ])?;
            }
        }
        check_current_database(self.store, &self.database, &transaction)?;
        check_original_states(self.store, &originals.states)?;
        transaction.commit()?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::{StoreLocation, initialize_store_roots};

    fn limits() -> IndexRebuildLimits {
        const ROWS: NonZeroUsize = NonZeroUsize::MIN.saturating_add(63);
        const BYTES: NonZeroUsize = NonZeroUsize::MIN.saturating_add(4095);
        IndexRebuildLimits {
            rows: ROWS,
            manifest_bytes: BYTES,
            original_bytes: BYTES,
            directory_entries: ROWS,
        }
    }

    #[test]
    fn earlier_recovery_manifest_preserves_campaign_history() -> Result<(), Box<dyn Error>> {
        let original = SqliteEvidenceIndex::initialize(Connection::open_in_memory()?)?;
        original.connection.execute_batch(
            "INSERT INTO main.acquisition_plans VALUES ('plan.fixture', zeroblob(32));
             INSERT INTO main.campaign_runs VALUES ('plan.fixture', 'campaign.fixture', 'run');
             INSERT INTO main.worker_receipts VALUES ('plan.fixture', 'campaign.fixture', 'run', 2);",
        )?;
        for version in [
            PRE_RECEIPT_FORMAT_INDEX_VERSION,
            PRE_DECISION_FORMAT_INDEX_VERSION,
        ] {
            let bytes = encode_projection(
                &original.connection,
                version,
                version,
                format_tables(version)?,
                limits(),
            )?;
            let directory = tempfile::tempdir()?;
            let root = directory.path().canonicalize()?;
            let store = initialize_store_roots(StoreLocation::Development { repository: &root })?;
            let mut writer = StoreEvidenceIndex::open(&store)?;
            writer.rebuild_from_manifest(
                &bytes,
                RawObjectDigest::hash_content(&bytes),
                limits(),
            )?;
            let history = writer.campaign_history(&PlanId::new("plan.fixture")?)?;
            let run = &history[0].runs()[0];
            assert_eq!(
                run.state(),
                super::super::RunState::Terminal(crate::AcquisitionOutcome::Failed)
            );
            assert!(run.invocation().is_none());
        }
        Ok(())
    }

    #[test]
    fn checked_original_identity_rejects_independently_changed_coordinates()
    -> Result<(), Box<dyn Error>> {
        let mut index = SqliteEvidenceIndex::initialize(Connection::open_in_memory()?)?;
        let raw = Sha256Digest::hash_content(b"retained original");
        let specification = Sha256Digest::hash_content(b"specification");
        let policy = Sha256Digest::hash_content(b"policy");
        let subject = b"canonical subject";
        let evidence = BTreeMap::from([(
            raw,
            EvidenceIdentity {
                subject: Sha256Digest::hash_content(subject),
                specification,
                policy,
            },
        )]);
        let database = &mut index.connection;
        database.execute(
            "INSERT INTO main.raw_objects VALUES (?1, 1)",
            [raw.as_bytes()],
        )?;
        database.execute(
            "INSERT INTO main.semantic_objects VALUES (zeroblob(32))",
            [],
        )?;
        database.execute(
            "INSERT INTO main.evidence_originals VALUES (?1, zeroblob(32))",
            [raw.as_bytes()],
        )?;
        database.execute("INSERT INTO main.execution_attempts VALUES (1, ?1, 'plan.fixture', 'campaign.fixture', 'run', 'case', 'attempt')", [subject])?;
        database.execute(
            "INSERT INTO main.committed_evidence VALUES (1, ?1)",
            [raw.as_bytes()],
        )?;
        database.execute(
            TABLES[EVIDENCE_COORDINATES].insert,
            params![
                1,
                raw.as_bytes(),
                specification.as_bytes(),
                policy.as_bytes()
            ],
        )?;
        assert!(missing_coordinates(&encode(database, limits())?, limits(), &evidence)?.is_empty());
        for update in [
            "UPDATE main.execution_attempts SET subject = X'01'",
            "UPDATE main.evidence_coordinates SET specification_digest = zeroblob(32)",
            "UPDATE main.evidence_coordinates SET policy_digest = zeroblob(32)",
        ] {
            let edit = database.transaction()?;
            assert_eq!(edit.execute(update, [])?, 1);
            assert!(matches!(
                missing_coordinates(&encode(&edit, limits())?, limits(), &evidence),
                Err(IndexRebuildError::InvalidManifest)
            ));
            edit.rollback()?;
        }
        Ok(())
    }

    #[test]
    fn a_schema_valid_noncanonical_lease_cannot_be_captured_or_restored()
    -> Result<(), Box<dyn Error>> {
        let fixture = tempfile::tempdir()?;
        let root = fixture.path().canonicalize()?;
        let store = initialize_store_roots(StoreLocation::Development { repository: &root })?;
        let mut writer = StoreEvidenceIndex::open(&store)?;
        writer.index.connection.execute_batch(
            "INSERT INTO main.acquisition_plans VALUES ('plan.fixture', zeroblob(32));
             INSERT INTO main.storage_leases VALUES (zeroblob(16), 1, 253402300800, 0, 253402300805, 0);",
        )?;
        assert!(matches!(
            writer.capture_rebuild_manifest(limits()),
            Err(IndexRebuildError::InvalidManifest)
        ));
        let bytes = encode(&writer.index.connection, limits())?;
        let destination_fixture = tempfile::tempdir()?;
        let destination_root = destination_fixture.path().canonicalize()?;
        let destination = initialize_store_roots(StoreLocation::Development {
            repository: &destination_root,
        })?;
        let mut rebuilt = StoreEvidenceIndex::open(&destination)?;
        let empty = rebuilt.capture_rebuild_manifest(limits())?;
        assert!(matches!(
            rebuilt.rebuild_from_manifest(&bytes, RawObjectDigest::hash_content(&bytes), limits()),
            Err(IndexRebuildError::InvalidManifest)
        ));
        assert_eq!(rebuilt.capture_rebuild_manifest(limits())?, empty);
        Ok(())
    }

    #[test]
    fn malformed_attempt_lineage_cannot_be_captured_or_restored() -> Result<(), Box<dyn Error>> {
        let fixture = tempfile::tempdir()?;
        let root = fixture.path().canonicalize()?;
        let store = initialize_store_roots(StoreLocation::Development { repository: &root })?;
        let mut writer = StoreEvidenceIndex::open(&store)?;
        let empty = writer.capture_rebuild_manifest(limits())?;
        let row = "INSERT INTO main.execution_attempts VALUES (1, X'01', ?1, ?2, ?3, ?4, ?5)";
        let good = ["plan.fixture", "campaign.fixture", "run", "case", "attempt"];
        for invalid in 0..5 {
            let mut lineage = good;
            lineage[invalid] = "invalid identifier";
            assert_eq!(writer.index.connection.execute(row, lineage)?, 1);
            assert!(matches!(
                writer.capture_rebuild_manifest(limits()),
                Err(IndexRebuildError::InvalidManifest)
            ));
            let bytes = encode(&writer.index.connection, limits())?;
            assert_eq!(
                writer
                    .index
                    .connection
                    .execute("DELETE FROM main.execution_attempts WHERE id = 1", [])?,
                1
            );
            assert!(matches!(
                writer.rebuild_from_manifest(
                    &bytes,
                    RawObjectDigest::hash_content(&bytes),
                    limits()
                ),
                Err(IndexRebuildError::InvalidManifest)
            ));
            assert_eq!(writer.capture_rebuild_manifest(limits())?, empty);
        }
        assert_eq!(writer.index.connection.execute(row, good)?, 1);
        assert_ne!(writer.capture_rebuild_manifest(limits())?, empty);
        Ok(())
    }

    #[test]
    fn capture_refuses_a_selection_that_would_fail_replay() -> Result<(), Box<dyn Error>> {
        let fixture = tempfile::tempdir()?;
        let root = fixture.path().canonicalize()?;
        let store = initialize_store_roots(StoreLocation::Development { repository: &root })?;
        let mut writer = StoreEvidenceIndex::open(&store)?;
        let database = &writer.index.connection;
        assert!(!database.set_db_config(DbConfig::SQLITE_DBCONFIG_ENABLE_TRIGGER, false)?);
        database.execute_batch(
            "INSERT INTO main.acquisition_plans VALUES ('plan.fixture', zeroblob(32));
             INSERT INTO main.campaign_selections VALUES ('plan.fixture', 'campaign.unstarted');",
        )?;
        assert!(database.set_db_config(DbConfig::SQLITE_DBCONFIG_ENABLE_TRIGGER, true)?);
        assert!(matches!(
            writer.capture_rebuild_manifest(limits()),
            Err(IndexRebuildError::Index(_))
        ));
        Ok(())
    }
}
