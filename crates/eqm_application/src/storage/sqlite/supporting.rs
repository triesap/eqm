//! Exact supporting-record originals and their subject-bound index references.

use super::publication::{check_current_database, record_raw_object, same_store};
use super::{IndexPublicationError, StoreEvidenceIndex, verify_schema};
use crate::storage::{
    InstallError, InstalledEvidenceObject, objects::read_installed_original,
    retention::PublicationPin,
};
use eqm_domain::{
    EvidenceSubject, MAX_RAW_EVIDENCE_BYTES, RawEvidenceObject, RawObjectDigest, Sha256Digest,
    SubjectManifestDigest,
};
use eqm_engine::ReleaseSubject;
use eqm_protocol::{
    CheckedReleaseEvaluationContextV2, CheckedReleaseEvaluationPhaseV2, CheckedSubjectManifestV2,
    EvidenceSubjectDto, EvidenceSubjectV2Dto, ExpectedSubjectContext, ReleaseRecordDto,
    RuntimeFactsDto, RuntimeFactsV2Dto, SubjectMatchMode, canonical_evidence_subject_v2,
    match_subjects,
};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use std::error::Error;
use std::fmt::{self, Display, Formatter};
use std::num::NonZeroUsize;

/// Independently supplied identity and subject for one immutable supporting record.
pub enum SupportingRecordExpectation<'a> {
    /// An existing v1 runtime facts original.
    RuntimeV1 {
        /// Exact runtime evidence subject.
        subject: &'a EvidenceSubject,
        /// Exact canonical runtime facts digest.
        digest: Sha256Digest,
    },
    /// A v2 runtime facts original.
    RuntimeV2 {
        /// Exact runtime evidence subject.
        subject: &'a EvidenceSubject,
        /// Exact canonical runtime facts digest.
        digest: Sha256Digest,
    },
    /// A v2 candidate subject manifest.
    SubjectManifest {
        /// Exact canonical identity of the complete manifest.
        digest: SubjectManifestDigest,
        /// Expected occurrence axes prepared independently of this manifest.
        context: &'a ExpectedSubjectContext,
        /// Explicit subject matching profile.
        mode: SubjectMatchMode,
    },
    /// An existing v1 release record.
    Release {
        /// Exact release subject tuple.
        subject: &'a ReleaseSubject,
        /// Exact canonical release record digest.
        digest: Sha256Digest,
    },
    /// An existing v1 release original selected as a later promotion witness.
    ReleaseForPhase {
        /// Exact release subject tuple selected independently of the original.
        subject: &'a ReleaseSubject,
        /// Exact canonical release record digest.
        digest: Sha256Digest,
        /// Checked phase which names this exact raw original.
        phase: &'a CheckedReleaseEvaluationContextV2,
    },
}

#[derive(Clone, Copy)]
struct RecordKey {
    kind: i64,
    context: Sha256Digest,
    digest: Sha256Digest,
}

impl SupportingRecordExpectation<'_> {
    pub(super) fn matched_subjects(
        &self,
        bytes: &[u8],
    ) -> Result<eqm_domain::SubjectManifest, SupportingRecordError> {
        let Self::SubjectManifest {
            digest,
            context,
            mode,
        } = self
        else {
            return Err(SupportingRecordError::WrongContext);
        };
        let decoded = CheckedSubjectManifestV2::from_bytes(bytes)
            .map_err(|_| SupportingRecordError::InvalidRecord)?;
        if decoded.digest() != *digest {
            return Err(SupportingRecordError::WrongContext);
        }
        match_subjects(&decoded, context, *mode).map_err(|_| SupportingRecordError::WrongContext)
    }

    fn key(&self) -> Result<RecordKey, SupportingRecordError> {
        let (kind, context, digest) = match self {
            Self::RuntimeV1 { subject, digest } | Self::RuntimeV2 { subject, digest } => {
                let bytes = canonical_evidence_subject_v2(subject)
                    .map_err(|_| SupportingRecordError::WrongContext)?;
                let kind = if matches!(self, Self::RuntimeV1 { .. }) {
                    1
                } else {
                    2
                };
                (kind, Sha256Digest::hash_content(&bytes), *digest)
            }
            Self::SubjectManifest { digest, .. } => (3, digest.as_digest(), digest.as_digest()),
            Self::Release { subject, digest }
            | Self::ReleaseForPhase {
                subject, digest, ..
            } => {
                // The typed tuple members cannot contain an ASCII NUL.
                let artifact = subject.artifact_digest.to_string();
                let channel = subject.channel.to_string();
                let tuple = [
                    subject.target.as_str(),
                    subject.app_version.as_str(),
                    subject.build_number.as_str(),
                    subject.source_commit.as_str(),
                    &artifact,
                    &channel,
                ];
                (
                    4,
                    Sha256Digest::hash_content(tuple.join("\0").as_bytes()),
                    *digest,
                )
            }
        };
        Ok(RecordKey {
            kind,
            context,
            digest,
        })
    }

    fn validate(&self, bytes: &[u8]) -> Result<(), SupportingRecordError> {
        let matches = match self {
            Self::RuntimeV1 { subject, digest } => {
                let decoded = RuntimeFactsDto::from_exact_json(bytes)
                    .map_err(|_| SupportingRecordError::InvalidRecord)?;
                decoded.facts_digest == digest.to_string()
                    && decoded.subject == EvidenceSubjectDto::from(*subject)
            }
            Self::RuntimeV2 { subject, digest } => {
                let decoded = RuntimeFactsV2Dto::from_json(bytes)
                    .map_err(|_| SupportingRecordError::InvalidRecord)?;
                decoded.facts_digest == digest.to_string()
                    && decoded.subject
                        == EvidenceSubjectV2Dto::try_from(*subject)
                            .map_err(|_| SupportingRecordError::WrongContext)?
            }
            Self::SubjectManifest { .. } => return self.matched_subjects(bytes).map(|_| ()),
            Self::Release { subject, digest }
            | Self::ReleaseForPhase {
                subject, digest, ..
            } => {
                let (_, decoded) = ReleaseRecordDto::decode(bytes)
                    .map_err(|_| SupportingRecordError::InvalidRecord)?;
                let phase_matched = match self {
                    Self::ReleaseForPhase { phase, .. } => {
                        phase.target() == &subject.target
                            && matches!(phase.phase(),
                                CheckedReleaseEvaluationPhaseV2::DeployedConformance {
                                    deployment_receipt_digest, deployment_record_digest, ..
                                } if deployment_record_digest == *digest
                                    && deployment_receipt_digest == RawObjectDigest::hash_content(bytes).as_digest())
                    }
                    _ => true,
                };
                phase_matched
                    && decoded.record_digest() == *digest
                    && ReleaseSubject::from(&decoded) == **subject
            }
        };
        if matches {
            Ok(())
        } else {
            Err(SupportingRecordError::WrongContext)
        }
    }
}

/// A supporting record could not be matched to its stored original.
#[derive(Debug)]
pub enum SupportingRecordError {
    /// The installed object or its retained store failed validation.
    Object(InstallError),
    /// The index, schema or exact object metadata failed validation.
    Index(IndexPublicationError),
    /// The original failed its family's structure or digest checks.
    InvalidRecord,
    /// The original does not match the expected digest or typed subject.
    WrongContext,
    /// The exact supporting reference was not committed.
    MissingReference,
    /// The original exceeds the requested read budget.
    LimitExceeded,
}

impl Display for SupportingRecordError {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        match self {
            Self::Object(error) => write!(f, "supporting original unavailable: {error}"),
            Self::Index(error) => write!(f, "supporting index unavailable: {error}"),
            Self::InvalidRecord => f.write_str("supporting record is invalid"),
            Self::WrongContext => {
                f.write_str("supporting record differs from the expected context")
            }
            Self::MissingReference => f.write_str("supporting reference is missing"),
            Self::LimitExceeded => f.write_str("supporting original exceeds the read budget"),
        }
    }
}

impl Error for SupportingRecordError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Object(error) => Some(error),
            Self::Index(error) => Some(error),
            _ => None,
        }
    }
}

impl From<super::IndexSchemaError> for SupportingRecordError {
    fn from(error: super::IndexSchemaError) -> Self {
        match &error {
            super::IndexSchemaError::Sqlite(sqlite) if super::contention::is_busy(sqlite) => {
                Self::Index(IndexPublicationError::Busy)
            }
            _ => Self::Index(IndexPublicationError::Schema(error)),
        }
    }
}

impl From<IndexPublicationError> for SupportingRecordError {
    fn from(error: IndexPublicationError) -> Self {
        Self::Index(error)
    }
}

impl From<rusqlite::Error> for SupportingRecordError {
    fn from(error: rusqlite::Error) -> Self {
        IndexPublicationError::from(error).into()
    }
}

fn indexed_length(
    connection: &Connection,
    key: RecordKey,
    raw: Sha256Digest,
) -> Result<Option<i64>, SupportingRecordError> {
    let lookup = connection
        .query_row(
            "SELECT object.byte_length FROM main.supporting_originals AS reference
         LEFT JOIN main.raw_objects AS object ON object.digest = reference.raw_digest
         WHERE reference.kind = ?1 AND reference.context_digest = ?2
           AND reference.record_digest = ?3 AND reference.raw_digest = ?4",
            params![
                key.kind,
                key.context.as_bytes().as_slice(),
                key.digest.as_bytes().as_slice(),
                raw.as_bytes().as_slice()
            ],
            |row| row.get::<_, Option<i64>>(0),
        )
        .optional()?;
    match lookup {
        Some(None) => Err(IndexPublicationError::IncompleteReference.into()),
        _ => Ok(lookup.flatten()),
    }
}

pub(super) fn read_supporting_at(
    connection: &Connection,
    store: &crate::storage::StoreRoots,
    raw: RawObjectDigest,
    expected: &SupportingRecordExpectation<'_>,
    limit: NonZeroUsize,
) -> Result<RawEvidenceObject, SupportingRecordError> {
    let length = supporting_length_at(connection, raw, expected, limit)?;
    load_supporting_original(store, raw, expected, length)
}

pub(super) fn supporting_length_at(
    connection: &Connection,
    raw: RawObjectDigest,
    expected: &SupportingRecordExpectation<'_>,
    limit: NonZeroUsize,
) -> Result<NonZeroUsize, SupportingRecordError> {
    let length = indexed_length(connection, expected.key()?, raw.as_digest())?
        .ok_or(SupportingRecordError::MissingReference)?;
    let length = usize::try_from(length)
        .ok()
        .and_then(NonZeroUsize::new)
        .filter(|length| length.get() <= MAX_RAW_EVIDENCE_BYTES)
        .ok_or(IndexPublicationError::MetadataConflict)?;
    if length > limit {
        return Err(SupportingRecordError::LimitExceeded);
    }
    Ok(length)
}

pub(super) fn load_supporting_original(
    store: &crate::storage::StoreRoots,
    raw: RawObjectDigest,
    expected: &SupportingRecordExpectation<'_>,
    length: NonZeroUsize,
) -> Result<RawEvidenceObject, SupportingRecordError> {
    let original =
        read_installed_original(store, raw, length).map_err(SupportingRecordError::Object)?;
    expected.validate(original.bytes())?;
    Ok(original)
}

impl StoreEvidenceIndex<'_> {
    /// Commits an exact checked supporting original. Returns whether a new
    /// reference was created. An equal delivery is an idempotent success.
    pub fn commit_supporting_original(
        &mut self,
        installed: &InstalledEvidenceObject<'_>,
        expected: &SupportingRecordExpectation<'_>,
    ) -> Result<bool, SupportingRecordError> {
        let store = self.store;
        let _deadline = self.deadline.start(self.busy_budget().duration());
        if !same_store(store, installed.store())? {
            return Err(IndexPublicationError::ForeignStore.into());
        }
        let original = installed
            .read_original()
            .map_err(SupportingRecordError::Object)?;
        expected.validate(original.bytes())?;
        let key = expected.key()?;
        let raw = original.digest().as_digest();
        let length = installed.byte_len().get() as i64;
        check_current_database(store, &self.database, &self.index.connection)?;
        installed
            .check_published_name()
            .map_err(SupportingRecordError::Object)?;
        let transaction = self
            .index
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        verify_schema(&transaction).map_err(SupportingRecordError::from)?;
        let inserted = match indexed_length(&transaction, key, raw)? {
            Some(existing) if existing == length => false,
            Some(_) => return Err(IndexPublicationError::MetadataConflict.into()),
            None => {
                record_raw_object(&transaction, raw.as_bytes().as_slice(), length)?;
                transaction.execute(
                    "INSERT INTO main.supporting_originals
                     (kind, context_digest, record_digest, raw_digest) VALUES (?1, ?2, ?3, ?4)",
                    params![
                        key.kind,
                        key.context.as_bytes().as_slice(),
                        key.digest.as_bytes().as_slice(),
                        raw.as_bytes().as_slice()
                    ],
                )?;
                true
            }
        };
        check_current_database(store, &self.database, &transaction)?;
        installed
            .check_published_name()
            .map_err(SupportingRecordError::Object)?;
        transaction.commit()?;
        Ok(inserted)
    }

    /// Loads and revalidates one exact indexed supporting original within its
    /// byte budget. The original carries no independent verification.
    pub fn read_supporting_original(
        &mut self,
        raw: RawObjectDigest,
        expected: &SupportingRecordExpectation<'_>,
        limit: NonZeroUsize,
    ) -> Result<RawEvidenceObject, SupportingRecordError> {
        let _deadline = self.deadline.start(self.busy_budget().duration());
        let store = self.store;
        let _pin = PublicationPin::acquire(store).map_err(IndexPublicationError::PublicationPin)?;
        check_current_database(store, &self.database, &self.index.connection)?;
        let transaction = self
            .index
            .connection
            .transaction_with_behavior(TransactionBehavior::Deferred)?;
        verify_schema(&transaction).map_err(SupportingRecordError::from)?;
        let original = read_supporting_at(&transaction, store, raw, expected, limit)?;
        check_current_database(store, &self.database, &transaction)?;
        transaction.commit()?;
        Ok(original)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::{
        StoreLocation, StoreRoots, initialize_store_roots, install_staged_evidence_object,
        stage_evidence_object,
    };
    use eqm_domain::{EvidenceScopeSubject, OccurrenceId, TargetConfigurationDigest, TargetId};
    use eqm_protocol::{
        ExpectedSubjectAxis, ExpectedSubjectConfiguration, RUNTIME_FACTS_SCHEMA,
        RUNTIME_FACTS_SCHEMA_V2, SUBJECT_MANIFEST_SCHEMA_V2, WireUint, canonical_member_bytes,
    };
    use serde_json::json;
    use std::fs;
    use std::io::Write;

    const RELEASE: &[u8] = include_bytes!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../tests/fixtures/signup/releases/pass.json"
    ));

    fn install<'a>(
        store: &'a StoreRoots,
        bytes: &[u8],
    ) -> Result<InstalledEvidenceObject<'a>, Box<dyn Error>> {
        let mut file = tempfile::tempfile()?;
        file.write_all(bytes)?;
        let limit = NonZeroUsize::new(bytes.len()).ok_or("empty fixture")?;
        let staged = stage_evidence_object(store, &file, limit)?;
        Ok(install_staged_evidence_object(&staged)?)
    }

    fn runtime_expectation(
        subject: &EvidenceSubject,
        digest: Sha256Digest,
        v2: bool,
    ) -> SupportingRecordExpectation<'_> {
        if v2 {
            SupportingRecordExpectation::RuntimeV2 { subject, digest }
        } else {
            SupportingRecordExpectation::RuntimeV1 { subject, digest }
        }
    }

    #[test]
    fn exact_release_originals_replay_and_remain_distinct_across_reopen()
    -> Result<(), Box<dyn Error>> {
        let fixture = tempfile::tempdir()?;
        let directory = fixture.path().canonicalize()?;
        let store = initialize_store_roots(StoreLocation::Development {
            repository: &directory,
        })?;
        let (dto, record) = ReleaseRecordDto::decode(RELEASE)?;
        let subject = ReleaseSubject::from(&record);
        let expected = SupportingRecordExpectation::Release {
            subject: &subject,
            digest: record.record_digest(),
        };
        let mut wrong_subject = subject.clone();
        wrong_subject.target = TargetId::new("ios")?;
        let wrong = SupportingRecordExpectation::Release {
            subject: &wrong_subject,
            digest: record.record_digest(),
        };
        let alternate = serde_json::to_vec_pretty(&dto)?;
        let first = install(&store, RELEASE)?;
        let second = install(&store, &alternate)?;
        assert_ne!(first.digest(), second.digest());
        let mut writer = StoreEvidenceIndex::open(&store)?;
        let limit = NonZeroUsize::new(MAX_RAW_EVIDENCE_BYTES).ok_or("fixture limit")?;
        assert!(matches!(
            writer.read_supporting_original(first.digest(), &expected, limit),
            Err(SupportingRecordError::MissingReference)
        ));
        assert!(matches!(
            writer.commit_supporting_original(&first, &wrong),
            Err(SupportingRecordError::WrongContext)
        ));
        assert!(writer.commit_supporting_original(&first, &expected)?);
        assert!(writer.commit_supporting_original(&second, &expected)?);
        drop(writer);
        let mut writer = StoreEvidenceIndex::open(&store)?;
        assert!(!writer.commit_supporting_original(&first, &expected)?);
        assert!(matches!(
            writer.read_supporting_original(first.digest(), &expected, NonZeroUsize::MIN),
            Err(SupportingRecordError::LimitExceeded)
        ));
        for (original, bytes) in [(&first, RELEASE), (&second, alternate.as_slice())] {
            assert_eq!(
                writer
                    .read_supporting_original(original.digest(), &expected, limit)?
                    .bytes(),
                bytes
            );
        }
        // Commit a write between the two metadata reads used by the freeze.
        // A supporting lookup in the existing read transaction must see the
        // same generation as its earlier evidence lookup.
        let capture = writer.index.connection.transaction()?;
        super::super::snapshots::read_snapshot_rows(&capture, 16)?;
        let competing =
            rusqlite::Connection::open(directory.join(".eqm/store/index/evidence.sqlite3"))?;
        assert_eq!(
            competing.execute(
                "DELETE FROM main.supporting_originals WHERE raw_digest = ?1",
                [first.digest().as_digest().as_bytes().as_slice()],
            )?,
            1
        );
        assert_eq!(
            supporting_length_at(&capture, first.digest(), &expected, limit)?.get(),
            RELEASE.len()
        );
        capture.commit()?;
        assert!(matches!(
            writer.read_supporting_original(first.digest(), &expected, limit),
            Err(SupportingRecordError::MissingReference)
        ));
        assert!(writer.commit_supporting_original(&first, &expected)?);
        let corrupt = install(&store, b"{}")?;
        assert!(matches!(
            writer.commit_supporting_original(&corrupt, &expected),
            Err(SupportingRecordError::InvalidRecord)
        ));
        fs::rename(
            directory
                .join(".eqm/store/objects")
                .join(first.digest().to_string()),
            directory.join("parked-original"),
        )?;
        assert!(matches!(
            writer.read_supporting_original(first.digest(), &expected, limit),
            Err(SupportingRecordError::Object(_))
        ));
        Ok(())
    }

    #[test]
    fn runtime_and_candidate_records_require_independently_matched_subjects()
    -> Result<(), Box<dyn Error>> {
        let fixture = tempfile::tempdir()?;
        let directory = fixture.path().canonicalize()?;
        let store = initialize_store_roots(StoreLocation::Development {
            repository: &directory,
        })?;
        let mut writer = StoreEvidenceIndex::open(&store)?;
        let repository = "https://example.com/fixture";
        let commit = "a".repeat(40);
        let configuration = TargetConfigurationDigest::hash_content(b"target configuration");
        let subject = EvidenceSubject::new(
            repository.parse()?,
            Sha256Digest::hash_content(repository.as_bytes()),
            EvidenceScopeSubject::Target(TargetId::new("web")?),
            commit.parse()?,
            None,
            None,
            configuration.as_digest(),
        );
        let wrong_runtime_subject = EvidenceSubject::new(
            subject.repository().clone(),
            subject.repository_id_digest(),
            subject.scope().clone(),
            "b".repeat(40).parse()?,
            None,
            None,
            configuration.as_digest(),
        );
        let limit = NonZeroUsize::new(MAX_RAW_EVIDENCE_BYTES).ok_or("fixture limit")?;
        for v2 in [false, true] {
            let (marker, view) = if v2 {
                (
                    RUNTIME_FACTS_SCHEMA_V2.to_string(),
                    serde_json::to_value(EvidenceSubjectV2Dto::try_from(&subject)?)?,
                )
            } else {
                (
                    RUNTIME_FACTS_SCHEMA.to_string(),
                    serde_json::to_value(EvidenceSubjectDto::from(&subject))?,
                )
            };
            let mut value = json!({
                "schema": marker, "provider": "fixture.runtime", "subject": view,
                "target": "web",
                "profile_values": [{"profile": "fixture.profile", "dimension": "region",
                    "revision": if v2 { json!(WireUint::new(1)) } else { json!(1) },
                    "value": "us"}],
                "facts": [{"surface": "account.create.signup.identifier", "dimension": "availability",
                    "key": "enabled", "value": {"type": "boolean", "value": true}}],
                "observed_at": "2026-01-01T00:00:00Z", "expires_at": "2026-01-02T00:00:00Z",
                "producer": "producer://runtime/fixture/snapshot-1", "claimed_trust": "untrusted_local",
            });
            let digest = Sha256Digest::hash_content(&canonical_member_bytes(&value)?);
            value["facts_digest"] = json!(digest.to_string());
            let bytes = serde_json::to_vec(&value)?;
            let installed = install(&store, &bytes)?;
            let expected = runtime_expectation(&subject, digest, v2);
            for wrong in [
                runtime_expectation(&wrong_runtime_subject, digest, v2),
                runtime_expectation(&subject, Sha256Digest::hash_content(b"other facts"), v2),
            ] {
                assert!(matches!(
                    writer.commit_supporting_original(&installed, &wrong),
                    Err(SupportingRecordError::WrongContext)
                ));
            }
            assert!(matches!(
                writer.commit_supporting_original(
                    &installed,
                    &runtime_expectation(&subject, digest, !v2)
                ),
                Err(SupportingRecordError::InvalidRecord)
            ));
            assert!(writer.commit_supporting_original(&installed, &expected)?);
            assert!(!writer.commit_supporting_original(&installed, &expected)?);
            assert_eq!(
                writer
                    .read_supporting_original(installed.digest(), &expected, limit)?
                    .bytes(),
                bytes
            );
            if !v2 {
                for invalid in [
                    json!([{"profile": "fixture.profile", "revision": 0, "dimension": "region", "value": "us"}]),
                    json!([
                        {"profile": "fixture.profile", "revision": 1, "dimension": "region", "value": "eu"},
                        {"profile": "fixture.profile", "revision": 1, "dimension": "region", "value": "us"}]),
                    json!([
                        {"profile": "fixture.profile", "revision": 1, "dimension": "region", "value": "us"},
                        {"profile": "fixture.profile", "revision": 2, "dimension": "tier", "value": "paid"}]),
                ] {
                    value["profile_values"] = invalid;
                    value
                        .as_object_mut()
                        .ok_or("expected fixture object")?
                        .remove("facts_digest");
                    let digest = Sha256Digest::hash_content(&canonical_member_bytes(&value)?);
                    value["facts_digest"] = json!(digest.to_string());
                    let bytes = serde_json::to_vec(&value)?;
                    assert!(RuntimeFactsDto::from_json(&bytes).is_ok());
                    let malformed = install(&store, &bytes)?;
                    assert!(matches!(
                        writer.commit_supporting_original(
                            &malformed,
                            &runtime_expectation(&subject, digest, false)
                        ),
                        Err(SupportingRecordError::InvalidRecord)
                    ));
                }
                // Beyond the exact JSON number range two distinct originals
                // share one canonical digest. The parser admits both; storage
                // admits only the original the digest reproduces exactly.
                value["profile_values"] = json!([{
                    "profile": "fixture.profile", "revision": 1, "dimension": "region", "value": "us",
                }]);
                let mut shared = None;
                for integer in [9_007_199_254_740_992_u64, 9_007_199_254_740_993_u64] {
                    value["facts"] = json!([{
                        "surface": "account.create.signup.identifier", "dimension": "availability",
                        "key": "enabled", "value": {"type": "integer", "value": integer},
                    }]);
                    value
                        .as_object_mut()
                        .ok_or("expected fixture object")?
                        .remove("facts_digest");
                    let digest = Sha256Digest::hash_content(&canonical_member_bytes(&value)?);
                    value["facts_digest"] = json!(digest.to_string());
                    let bytes = serde_json::to_vec(&value)?;
                    assert!(RuntimeFactsDto::from_json(&bytes).is_ok());
                    if let Some(shared) = shared {
                        assert_eq!(shared, digest);
                    } else {
                        shared = Some(digest);
                    }
                    let installed = install(&store, &bytes)?;
                    let expected = runtime_expectation(&subject, digest, false);
                    let committed = writer.commit_supporting_original(&installed, &expected);
                    if integer == 9_007_199_254_740_992 {
                        assert!(committed?);
                    } else {
                        assert!(matches!(
                            committed,
                            Err(SupportingRecordError::InvalidRecord)
                        ));
                    }
                }
            }
        }

        let occurrence = OccurrenceId::new("web")?;
        let manifest = json!({
            "schema": SUBJECT_MANIFEST_SCHEMA_V2.to_string(), "id": "fixture.candidate",
            "revision": WireUint::new(1), "entries": [{
                "occurrence": occurrence.as_str(), "repository": repository,
                "source_commit": commit, "target_configuration_digest": configuration.to_string(),
            }]
        });
        let bytes = serde_json::to_vec(&manifest)?;
        let manifest = CheckedSubjectManifestV2::from_bytes(&bytes)?;
        let axis = ExpectedSubjectAxis {
            repository: subject.repository().clone(),
            source_commit: subject.source_commit().clone(),
            source_content_digest: None,
            configuration: ExpectedSubjectConfiguration::Target(configuration),
            build_id: None,
            artifact_digest: None,
        };
        let mut other_axis = axis.clone();
        other_axis.source_commit = "b".repeat(40).parse()?;
        let other = ExpectedSubjectContext::new([(occurrence.clone(), other_axis)])?;
        let context = ExpectedSubjectContext::new([(occurrence, axis)])?;
        let wrong = SupportingRecordExpectation::SubjectManifest {
            digest: manifest.digest(),
            context: &other,
            mode: SubjectMatchMode::Development,
        };
        let expected = SupportingRecordExpectation::SubjectManifest {
            digest: manifest.digest(),
            context: &context,
            mode: SubjectMatchMode::Development,
        };
        let installed = install(&store, &bytes)?;
        assert!(matches!(
            writer.commit_supporting_original(&installed, &wrong),
            Err(SupportingRecordError::WrongContext)
        ));
        assert!(writer.commit_supporting_original(&installed, &expected)?);
        assert!(matches!(
            writer.read_supporting_original(installed.digest(), &wrong, limit),
            Err(SupportingRecordError::WrongContext)
        ));
        assert_eq!(
            writer
                .read_supporting_original(installed.digest(), &expected, limit)?
                .bytes(),
            bytes
        );
        Ok(())
    }
}
