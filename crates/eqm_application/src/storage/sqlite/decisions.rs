//! Explicit, object-first publication of exact decision manifests.

use super::frozen::ArchivedEvidenceCoordinate;
use super::publication::{check_current_database, record_raw_object};
use super::{
    BusyBudget, IndexPublicationError, ReadOnlyEvidenceIndex, StoreEvidenceIndex, verify_schema,
};
use crate::evaluation::DecisionSnapshot;
use crate::release::ReleasePhaseDecision;
use crate::storage::objects::{
    read_installed_original_named, read_installed_original_with_exact_budget, same_original_state,
    stage_retained_bytes,
};
use crate::storage::retention::PublicationPin;
use crate::storage::{InstallError, StageError, StoreRoots, install_staged_evidence_object};
use eqm_domain::{
    DigestDomain, EvidenceLineage, EvidenceLineageParts, MAX_RAW_EVIDENCE_BYTES, RawEvidenceObject,
    RawObjectDigest, Sha256Digest, UtcInstant,
};
use eqm_protocol::canonical_member_bytes;
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use rustix::fs::{AtFlags, statat};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::error::Error;
use std::fmt::{self, Display, Formatter};
use std::num::NonZeroUsize;

/// The immutable references returned by completed local publication.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DecisionArchiveReference {
    decision: Sha256Digest,
    decision_original: Sha256Digest,
    input_original: Sha256Digest,
}

impl DecisionArchiveReference {
    /// Semantic decision identity supplied in the publication approval.
    #[must_use]
    pub const fn decision(self) -> Sha256Digest {
        self.decision
    }

    /// Exact archived decision bytes.
    #[must_use]
    pub const fn decision_original(self) -> Sha256Digest {
        self.decision_original
    }

    /// Exact archived decision inputs and context, without its conclusions.
    #[must_use]
    pub const fn input_original(self) -> Sha256Digest {
        self.input_original
    }
}

/// Both exact manifests from one checked archive row. Inspection confers no authority.
#[derive(Debug)]
pub struct ArchivedDecision {
    reference: DecisionArchiveReference,
    decision: RawEvidenceObject,
    inputs: RawEvidenceObject,
}

impl ArchivedDecision {
    /// Returns the exact indexed identities.
    #[must_use]
    pub const fn reference(&self) -> DecisionArchiveReference {
        self.reference
    }

    /// Returns the original canonical decision.
    #[must_use]
    pub const fn decision(&self) -> &RawEvidenceObject {
        &self.decision
    }

    /// Returns the original canonical input manifest.
    #[must_use]
    pub const fn inputs(&self) -> &RawEvidenceObject {
        &self.inputs
    }

    /// Returns the captured historical instant.
    pub fn evaluated_at(&self) -> Result<UtcInstant, DecisionArchiveError> {
        let record = self.input_record()?;
        record["evaluated_at"]
            .as_str()
            .ok_or(DecisionArchiveError::Inconsistent)?
            .parse()
            .map_err(|_| DecisionArchiveError::Inconsistent)
    }

    /// Returns the captured historical trust configuration identity.
    pub fn trust_configuration(&self) -> Result<Sha256Digest, DecisionArchiveError> {
        let record = self.input_record()?;
        record["trust_configuration"]
            .as_str()
            .ok_or(DecisionArchiveError::Inconsistent)?
            .parse()
            .map_err(|_| DecisionArchiveError::Inconsistent)
    }

    pub(crate) fn input_record(&self) -> Result<Value, DecisionArchiveError> {
        serde_json::from_slice(self.inputs.bytes()).map_err(|_| DecisionArchiveError::Inconsistent)
    }

    pub(crate) fn matches_reproduced_inputs(
        &self,
        decision_bytes: &[u8],
    ) -> Result<bool, DecisionArchiveError> {
        Ok(input_manifest(decision_bytes)? == self.inputs.bytes())
    }

    pub(super) fn evidence_coordinates(
        &self,
    ) -> Result<Vec<ArchivedEvidenceCoordinate>, DecisionArchiveError> {
        use DecisionArchiveError::Inconsistent;
        let inputs = self.input_record()?;
        inputs["inputs"]["evidence"]
            .as_array()
            .ok_or(Inconsistent)?
            .iter()
            .map(|entry| {
                let raw = entry["raw"]
                    .as_str()
                    .ok_or(Inconsistent)?
                    .parse()
                    .map_err(|_| Inconsistent)?;
                let semantic = entry["semantic"]
                    .as_str()
                    .ok_or(Inconsistent)?
                    .parse()
                    .map_err(|_| Inconsistent)?;
                let lineage = &entry["lineage"];
                let lineage = EvidenceLineage::from_parts(EvidenceLineageParts {
                    plan: lineage["plan"].as_str().and_then(|id| id.parse().ok()),
                    campaign: lineage["campaign"].as_str().and_then(|id| id.parse().ok()),
                    run: lineage["run"].as_str().and_then(|id| id.parse().ok()),
                    logical_case: lineage["case"].as_str().and_then(|id| id.parse().ok()),
                    attempt: lineage["attempt"].as_str().and_then(|id| id.parse().ok()),
                })
                .map_err(|_| Inconsistent)?;
                Ok(ArchivedEvidenceCoordinate {
                    raw,
                    semantic,
                    lineage,
                })
            })
            .collect()
    }
}

/// The decision could not be published or read exactly.
#[derive(Debug)]
pub enum DecisionArchiveError {
    /// Local publication approval named a different decision.
    Approval,
    /// The exact decision or input manifest was invalid or inconsistent.
    Inconsistent,
    /// The total bytes requested exceed the read budget.
    Limit,
    /// Writer-side staging failed before publication.
    Stage(StageError),
    /// An exact original was unavailable or changed.
    Original(InstallError),
    /// Index validation, transaction, or namespace admission failed.
    Index(IndexPublicationError),
}

impl Display for DecisionArchiveError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        match self {
            Self::Approval => {
                formatter.write_str("publication approval names a different decision")
            }
            Self::Inconsistent => {
                formatter.write_str("decision archive references are inconsistent")
            }
            Self::Limit => formatter.write_str("decision archive exceeds the read budget"),
            Self::Stage(error) => write!(formatter, "decision staging failed: {error}"),
            Self::Original(error) => write!(formatter, "decision original unavailable: {error}"),
            Self::Index(error) => write!(formatter, "decision index unavailable: {error}"),
        }
    }
}

impl Error for DecisionArchiveError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Stage(error) => Some(error),
            Self::Original(error) => Some(error),
            Self::Index(error) => Some(error),
            _ => None,
        }
    }
}

impl From<IndexPublicationError> for DecisionArchiveError {
    fn from(error: IndexPublicationError) -> Self {
        Self::Index(error)
    }
}

impl From<rusqlite::Error> for DecisionArchiveError {
    fn from(error: rusqlite::Error) -> Self {
        IndexPublicationError::from(error).into()
    }
}

pub(crate) fn input_manifest(decision: &[u8]) -> Result<Vec<u8>, DecisionArchiveError> {
    use DecisionArchiveError::Inconsistent;
    let Value::Object(mut record) = serde_json::from_slice(decision).map_err(|_| Inconsistent)?
    else {
        return Err(Inconsistent);
    };
    if record.get("kind").and_then(Value::as_str) != Some("eqm:v2:decision")
        || record.remove("outcome").is_none()
    {
        return Err(Inconsistent);
    }
    record.insert("kind".into(), json!("eqm:v2:decision_inputs"));
    let encoded = canonical_member_bytes(&Value::Object(record)).map_err(|_| Inconsistent)?;
    if encoded.len() > MAX_RAW_EVIDENCE_BYTES {
        return Err(DecisionArchiveError::Limit);
    }
    Ok(encoded)
}

fn backing_originals(manifest: &[u8]) -> Result<BTreeSet<Sha256Digest>, DecisionArchiveError> {
    use DecisionArchiveError::Inconsistent;
    let record: Value = serde_json::from_slice(manifest).map_err(|_| Inconsistent)?;
    let inputs = &record["inputs"];
    let raw_id = |value: &Value| {
        value
            .as_str()
            .ok_or(Inconsistent)?
            .parse()
            .map_err(|_| Inconsistent)
    };
    let list = |key: &str| inputs[key].as_array().ok_or(Inconsistent);
    let mut originals = BTreeSet::from([raw_id(&inputs["subjects"]["raw"])?]);
    for name in ["evidence", "verification", "selected_receipts"] {
        for reference in list(name)? {
            originals.insert(raw_id(&reference["raw"])?);
        }
    }
    for raw in list("supporting")? {
        originals.insert(raw_id(raw)?);
    }
    for receipt in list("verification")? {
        for raw in receipt["material"].as_array().ok_or(Inconsistent)? {
            originals.insert(raw_id(raw)?);
        }
    }
    Ok(originals)
}

pub(super) type ArchiveRow = (DecisionArchiveReference, NonZeroUsize, NonZeroUsize);

pub(super) fn read_reference(
    connection: &Connection,
    decision: Sha256Digest,
) -> Result<Option<ArchiveRow>, DecisionArchiveError> {
    let row = connection
        .query_row(
            "SELECT a.decision_raw, a.inputs_raw,
                CASE WHEN dr.raw_digest IS NOT NULL THEN d.byte_length END,
                CASE WHEN ir.raw_digest IS NOT NULL THEN i.byte_length END
           FROM main.decision_archives AS a
           LEFT JOIN main.raw_objects AS d ON d.digest = a.decision_raw
           LEFT JOIN main.raw_objects AS i ON i.digest = a.inputs_raw
           LEFT JOIN main.archive_originals AS dr
             ON dr.archive_digest = a.decision AND dr.raw_digest = a.decision_raw
           LEFT JOIN main.archive_originals AS ir
             ON ir.archive_digest = a.decision AND ir.raw_digest = a.inputs_raw
          WHERE a.decision = ?1",
            [decision.as_bytes()],
            |row| {
                Ok((
                    row.get::<_, [u8; 32]>(0)?,
                    row.get::<_, [u8; 32]>(1)?,
                    row.get::<_, Option<i64>>(2)?,
                    row.get::<_, Option<i64>>(3)?,
                ))
            },
        )
        .optional()?;
    row.map(|(raw, inputs, raw_len, input_len)| {
        let length = |length: Option<i64>| {
            length
                .and_then(|n| usize::try_from(n).ok())
                .and_then(NonZeroUsize::new)
                .filter(|n| n.get() <= MAX_RAW_EVIDENCE_BYTES)
                .ok_or(DecisionArchiveError::Inconsistent)
        };
        Ok((
            DecisionArchiveReference {
                decision,
                decision_original: Sha256Digest::from_bytes(raw),
                input_original: Sha256Digest::from_bytes(inputs),
            },
            length(raw_len)?,
            length(input_len)?,
        ))
    })
    .transpose()
}

impl StoreEvidenceIndex<'_> {
    /// Explicitly archives one approved immutable decision and its input manifest.
    ///
    /// Publication is local. The writer retains all exact referenced originals and
    /// returns an identity only after the index transaction commits. Repeating the
    /// same publication returns the existing reference.
    pub fn archive_decision(
        &mut self,
        approved: Sha256Digest,
        snapshot: &DecisionSnapshot<'_>,
    ) -> Result<DecisionArchiveReference, DecisionArchiveError> {
        if approved != snapshot.digest() {
            return Err(DecisionArchiveError::Approval);
        }
        self.publish_decision(approved, snapshot.bytes(), snapshot.originals(), || Ok(()))
    }

    /// Explicitly archives a phase-bound decision and its exact originals.
    pub fn archive_release_phase(
        &mut self,
        approved: Sha256Digest,
        decision: &ReleasePhaseDecision,
    ) -> Result<DecisionArchiveReference, DecisionArchiveError> {
        if approved != decision.digest() {
            return Err(DecisionArchiveError::Approval);
        }
        self.publish_decision(approved, decision.bytes(), decision.originals(), || Ok(()))
    }

    fn publish_decision(
        &mut self,
        decision: Sha256Digest,
        decision_bytes: &[u8],
        originals: &BTreeMap<RawObjectDigest, NonZeroUsize>,
        before_commit: impl FnOnce() -> Result<(), DecisionArchiveError>,
    ) -> Result<DecisionArchiveReference, DecisionArchiveError> {
        let inputs = input_manifest(decision_bytes)?;
        if !backing_originals(&inputs)?
            .iter()
            .copied()
            .eq(originals.keys().map(|raw| raw.as_digest()))
        {
            return Err(DecisionArchiveError::Inconsistent);
        }
        let decision_original = RawObjectDigest::hash_content(decision_bytes);
        let input_original = RawObjectDigest::hash_content(&inputs);
        let reference = DecisionArchiveReference {
            decision,
            decision_original: decision_original.as_digest(),
            input_original: input_original.as_digest(),
        };
        let _deadline = self.deadline.start(self.busy_budget().duration());
        let store = self.store;
        let _pin = PublicationPin::acquire(store).map_err(IndexPublicationError::PublicationPin)?;
        check_current_database(store, &self.database, &self.index.connection)?;
        verify_schema(&self.index.connection).map_err(IndexPublicationError::from)?;
        let existing = read_reference(&self.index.connection, decision)?;
        let decision_length =
            NonZeroUsize::new(decision_bytes.len()).ok_or(DecisionArchiveError::Inconsistent)?;
        let inputs_length =
            NonZeroUsize::new(inputs.len()).ok_or(DecisionArchiveError::Inconsistent)?;
        let expected = (reference, decision_length, inputs_length);
        if existing.is_some_and(|row| row != expected) {
            return Err(DecisionArchiveError::Inconsistent);
        }
        let inspect = |raw: RawObjectDigest, length| {
            read_installed_original_with_exact_budget(store, raw.as_digest(), length)
                .map(|state| (raw, (length, state)))
                .map_err(DecisionArchiveError::Original)
        };
        let mut states = originals
            .iter()
            .map(|(&raw, &length)| inspect(raw, length))
            .collect::<Result<BTreeMap<_, _>, _>>()?;
        if existing.is_none() {
            for bytes in [decision_bytes, &inputs] {
                let staged =
                    stage_retained_bytes(store, bytes).map_err(DecisionArchiveError::Stage)?;
                install_staged_evidence_object(&staged).map_err(DecisionArchiveError::Original)?;
            }
        }
        states.extend([
            inspect(decision_original, decision_length)?,
            inspect(input_original, inputs_length)?,
        ]);

        let transaction = self
            .index
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        verify_schema(&transaction).map_err(IndexPublicationError::from)?;
        if read_reference(&transaction, decision)? != existing {
            return Err(DecisionArchiveError::Inconsistent);
        }
        for (raw, (length, _)) in &states {
            if existing.is_some() {
                let indexed: Option<i64> = transaction
                    .query_row(
                        "SELECT raw.byte_length FROM main.archive_originals AS entry
                       JOIN main.raw_objects AS raw ON raw.digest = entry.raw_digest
                      WHERE entry.archive_digest = ?1 AND entry.raw_digest = ?2",
                        params![decision.as_bytes(), raw.as_digest().as_bytes()],
                        |row| row.get(0),
                    )
                    .optional()?;
                if indexed != Some(length.get() as i64) {
                    return Err(DecisionArchiveError::Inconsistent);
                }
                continue;
            }
            record_raw_object(
                &transaction,
                raw.as_digest().as_bytes(),
                length.get() as i64,
            )?;
            transaction.execute(
                "INSERT INTO main.archive_originals (archive_digest, raw_digest) VALUES (?1, ?2)
                 ON CONFLICT DO NOTHING",
                params![decision.as_bytes(), raw.as_digest().as_bytes()],
            )?;
        }
        if existing.is_none() {
            transaction.execute(
                "INSERT INTO main.decision_archives (decision, decision_raw, inputs_raw) VALUES (?1, ?2, ?3)",
                params![
                    decision.as_bytes(),
                    reference.decision_original.as_bytes(),
                    reference.input_original.as_bytes(),
                ],
            )?;
        }
        before_commit()?;
        check_current_database(store, &self.database, &transaction)?;
        for (raw, (_, expected)) in states {
            let current = statat(
                store.objects(),
                raw.to_string().as_str(),
                AtFlags::SYMLINK_NOFOLLOW,
            )
            .map_err(|_| DecisionArchiveError::Original(InstallError::UnsafeEntry))?;
            if !same_original_state(&expected, &current) {
                return Err(DecisionArchiveError::Original(InstallError::UnsafeEntry));
            }
        }
        transaction.commit()?;
        Ok(reference)
    }
}

impl ReadOnlyEvidenceIndex<'_> {
    /// Reads both exact manifests by committed decision identity within a total
    /// byte budget. Absent publication is distinct from missing archived bytes.
    pub fn read_decision_archive(
        &mut self,
        digest: Sha256Digest,
        byte_limit: NonZeroUsize,
    ) -> Result<Option<ArchivedDecision>, DecisionArchiveError> {
        let _deadline = self.deadline.start(BusyBudget::ceiling().duration());
        let _pin =
            PublicationPin::acquire(self.store).map_err(IndexPublicationError::PublicationPin)?;
        check_current_database(self.store, &self.database, &self.connection)?;
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Deferred)?;
        verify_schema(&transaction).map_err(IndexPublicationError::from)?;
        let row = read_reference(&transaction, digest)?;
        check_current_database(self.store, &self.database, &transaction)?;
        transaction.commit()?;
        let Some((reference, decision_len, input_len)) = row else {
            return Ok(None);
        };
        if decision_len.get().saturating_add(input_len.get()) > byte_limit.get() {
            return Err(DecisionArchiveError::Limit);
        }
        let (archived, backing) = load_manifests(self.store, reference, decision_len, input_len)?;
        let mut retained = self.connection.prepare(
            "SELECT EXISTS (SELECT 1 FROM main.archive_originals AS entry
               JOIN main.raw_objects AS raw ON raw.digest = entry.raw_digest
              WHERE entry.archive_digest = ?1 AND entry.raw_digest = ?2)",
        )?;
        for raw in backing {
            let present: bool =
                retained.query_row(params![digest.as_bytes(), raw.as_bytes()], |row| row.get(0))?;
            if !present {
                return Err(DecisionArchiveError::Inconsistent);
            }
        }
        check_current_database(self.store, &self.database, &self.connection)?;
        Ok(Some(archived))
    }
}

fn load_manifests(
    store: &StoreRoots,
    reference: DecisionArchiveReference,
    decision_len: NonZeroUsize,
    input_len: NonZeroUsize,
) -> Result<(ArchivedDecision, BTreeSet<Sha256Digest>), DecisionArchiveError> {
    let decision = read_installed_original_named(store, reference.decision_original, decision_len)
        .map_err(DecisionArchiveError::Original)?;
    let inputs = read_installed_original_named(store, reference.input_original, input_len)
        .map_err(DecisionArchiveError::Original)?;
    let backing = validate_decision_pair(
        reference.decision,
        decision.bytes(),
        reference.input_original,
    )?;
    Ok((
        ArchivedDecision {
            reference,
            decision,
            inputs,
        },
        backing,
    ))
}

pub(super) fn validate_decision_pair(
    decision: Sha256Digest,
    bytes: &[u8],
    input_raw: Sha256Digest,
) -> Result<BTreeSet<Sha256Digest>, DecisionArchiveError> {
    let inputs = input_manifest(bytes)?;
    if Sha256Digest::hash_domain(DigestDomain::Decision, bytes) != decision
        || RawObjectDigest::hash_content(&inputs).as_digest() != input_raw
    {
        return Err(DecisionArchiveError::Inconsistent);
    }
    backing_originals(&inputs)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::sqlite::{IndexRebuildError, IndexRebuildLimits};
    use crate::storage::{StoreLocation, initialize_store_roots, open_read_only_store};
    use std::process::Command;

    #[test]
    fn archives_are_visible_only_after_the_index_commit() -> Result<(), Box<dyn Error>> {
        const CHILD_REPOSITORY: &str = "EQM_TEST_DECISION_ARCHIVE_CRASH_REPOSITORY";
        const INTERRUPTED: i32 = 73;
        let subject = RawEvidenceObject::new(b"synthetic retained subject original")?;
        let bytes = canonical_member_bytes(&json!({
            "kind": "eqm:v2:decision",
            "scope": "synthetic publication fixture",
            "inputs": {
                "subjects": {"raw": subject.digest().to_string()},
                "evidence": [],
                "verification": [],
                "selected_receipts": [],
                "supporting": [],
            },
            "outcome": {"status": "unavailable"},
        }))?;
        let decision = Sha256Digest::hash_domain(DigestDomain::Decision, &bytes);
        let originals = BTreeMap::from([(
            subject.digest(),
            NonZeroUsize::new(subject.bytes().len()).ok_or("subject bytes")?,
        )]);
        if let Some(repository) = std::env::var_os(CHILD_REPOSITORY) {
            let repository = std::path::PathBuf::from(repository);
            assert!(repository.join("decision-archive-crash.fixture").is_file());
            let store = initialize_store_roots(StoreLocation::Development {
                repository: &repository,
            })?;
            let staged = stage_retained_bytes(&store, subject.bytes())?;
            install_staged_evidence_object(&staged)?;
            let mut writer = StoreEvidenceIndex::open(&store)?;
            writer.publish_decision(decision, &bytes, &originals, || {
                std::process::exit(INTERRUPTED)
            })?;
            return Err("crash injection did not run".into());
        }

        let fixture = tempfile::tempdir()?;
        let repository = fixture.path().canonicalize()?;
        std::fs::write(
            repository.join("decision-archive-crash.fixture"),
            b"fixture",
        )?;
        let status = Command::new(std::env::current_exe()?)
            .args(["--exact", "storage::sqlite::decisions::tests::archives_are_visible_only_after_the_index_commit"])
            .env(CHILD_REPOSITORY, &repository)
            .status()?;
        assert_eq!(status.code(), Some(INTERRUPTED));

        let location = || StoreLocation::Development {
            repository: &repository,
        };
        let read_only = open_read_only_store(location())?.ok_or("initialized store")?;
        let budget = NonZeroUsize::new(4096).ok_or("test budget")?;
        let mut reader = ReadOnlyEvidenceIndex::open(&read_only)?.ok_or("initialized index")?;
        assert!(reader.read_decision_archive(decision, budget)?.is_none());
        drop(reader);
        let store = initialize_store_roots(location())?;
        // The process exited after installing the objects and before making
        // any archive row visible. Exact publication can safely retry.
        assert!(
            repository
                .join(".eqm/store/objects")
                .join(RawObjectDigest::hash_content(&bytes).to_string())
                .is_file()
        );
        let mut writer = StoreEvidenceIndex::open(&store)?;
        let first = writer.publish_decision(decision, &bytes, &originals, || Ok(()))?;
        let again = writer.publish_decision(decision, &bytes, &originals, || Ok(()))?;
        assert_eq!(first, again);
        let limits = IndexRebuildLimits {
            rows: budget,
            manifest_bytes: budget,
            original_bytes: budget,
            directory_entries: budget,
        };
        let recovery = writer.capture_rebuild_manifest(limits)?;
        drop(writer);
        let mut reader =
            ReadOnlyEvidenceIndex::open(&read_only)?.ok_or("reopened archive index")?;
        let archived = reader
            .read_decision_archive(decision, budget)?
            .ok_or("committed archive")?;
        assert_eq!(archived.reference(), first);
        assert_eq!(archived.decision().bytes(), bytes);
        assert_eq!(archived.inputs().bytes(), input_manifest(&bytes)?);
        drop(reader);

        let rebuilt_fixture = tempfile::tempdir()?;
        let rebuilt_root = rebuilt_fixture.path().canonicalize()?;
        let rebuilt_location = || StoreLocation::Development {
            repository: &rebuilt_root,
        };
        let rebuilt = initialize_store_roots(rebuilt_location())?;
        for original in [archived.decision(), archived.inputs(), &subject] {
            let staged = stage_retained_bytes(&rebuilt, original.bytes())?;
            install_staged_evidence_object(&staged)?;
        }
        let mut rebuilt_writer = StoreEvidenceIndex::open(&rebuilt)?;
        rebuilt_writer.rebuild_from_manifest(recovery.bytes(), recovery.digest(), limits)?;
        assert_eq!(rebuilt_writer.capture_rebuild_manifest(limits)?, recovery);
        let subject_key = subject.digest().as_digest();
        let params = params![decision.as_bytes(), subject_key.as_bytes()];
        assert_eq!(
            rebuilt_writer.index.connection.execute(
                "DELETE FROM main.archive_originals WHERE archive_digest = ?1 AND raw_digest = ?2",
                params,
            )?,
            1
        );
        assert!(matches!(
            rebuilt_writer.capture_rebuild_manifest(limits),
            Err(IndexRebuildError::InvalidManifest)
        ));
        rebuilt_writer
            .index
            .connection
            .execute("INSERT INTO main.archive_originals VALUES (?1, ?2)", params)?;
        drop(rebuilt_writer);
        let read_rebuilt = open_read_only_store(rebuilt_location())?.ok_or("restored store")?;
        let mut rebuilt_reader =
            ReadOnlyEvidenceIndex::open(&read_rebuilt)?.ok_or("restored index")?;
        let restored = rebuilt_reader
            .read_decision_archive(decision, budget)?
            .ok_or("restored archive")?;
        assert_eq!(restored.reference(), first);
        assert_eq!(restored.inputs(), archived.inputs());

        std::fs::rename(
            repository
                .join(".eqm/store/objects")
                .join(first.input_original().to_string()),
            repository.join("held-manifest.fixture"),
        )?;
        let mut reader =
            ReadOnlyEvidenceIndex::open(&read_only)?.ok_or("reopened archive index")?;
        assert!(matches!(
            reader.read_decision_archive(decision, budget),
            Err(DecisionArchiveError::Original(_))
        ));
        Ok(())
    }
}
