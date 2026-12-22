//! Unsigned provenance for one exact evaluated decision.

use crate::PreparedSession;
use crate::evaluation::DecisionSnapshot;
use crate::storage::StoreRootError;
use crate::storage::sqlite::{
    ArchivedDecision, DecisionArchiveError, IndexPublicationError, ReadOnlyEvidenceIndex,
    decision_input_manifest,
};
use eqm_domain::{MAX_RAW_EVIDENCE_BYTES, RawObjectDigest, Sha256Digest, TargetId, WaiverId};
use eqm_protocol::{
    AttestationFacetOutcomeV2Dto, AttestationPredicateV2Dto, AttestationSubjectDto,
    AttestationTargetConformanceV2, AttestationTargetOutcomeV2Dto, AttestationUnresolvedV2Dto,
    CanonicalInstant, CanonicalSet, DecisionFacetStateV2, InTotoStatementV2Dto, SubjectDigestDto,
    SubjectManifestV2Dto, canonical_member_bytes,
};
use serde::Deserialize;
use serde_json::Value;
use std::collections::BTreeSet;
use std::error::Error;
use std::fmt::{self, Display, Formatter};
use std::num::NonZeroUsize;

const ARCHIVE_READ_LIMIT: NonZeroUsize =
    NonZeroUsize::MIN.saturating_add(2 * MAX_RAW_EVIDENCE_BYTES - 1);

/// An exact decision could not be projected into an unsigned statement.
#[derive(Debug)]
pub enum DecisionAttestationError {
    /// The store, index, or exact decision publication is absent.
    MissingDecision,
    /// The existing store could not be safely inspected.
    Store(StoreRootError),
    /// The existing index could not be safely inspected.
    Index(IndexPublicationError),
    /// The archive could not be read or its input manifest could not be derived.
    Archive(DecisionArchiveError),
    /// A saved decision field was malformed or inconsistent.
    InvalidSnapshot,
    /// The saved checked subject-manifest projection or its raw reference was invalid.
    InvalidSubjectManifest,
    /// The checked manifest has no available artifact for any occurrence.
    NoArtifact,
    /// The statement could not be encoded in its canonical representation.
    Encoding,
}

impl Display for DecisionAttestationError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingDecision => formatter.write_str("the exact stored decision is absent"),
            Self::Store(error) => write!(formatter, "evidence store unavailable: {error}"),
            Self::Index(error) => write!(formatter, "evidence index unavailable: {error}"),
            Self::Archive(error) => {
                write!(formatter, "exact decision archive unavailable: {error}")
            }
            Self::InvalidSnapshot => formatter.write_str("invalid saved decision fields"),
            Self::InvalidSubjectManifest => formatter.write_str("invalid saved subject manifest"),
            Self::NoArtifact => {
                formatter.write_str("the decision has no available subject artifact")
            }
            Self::Encoding => formatter.write_str("cannot encode the decision attestation"),
        }
    }
}

impl Error for DecisionAttestationError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Store(error) => Some(error),
            Self::Index(error) => Some(error),
            Self::Archive(error) => Some(error),
            _ => None,
        }
    }
}

/// Projects one evaluated snapshot without consulting external inputs.
pub fn attest_snapshot(
    snapshot: &DecisionSnapshot<'_>,
) -> Result<InTotoStatementV2Dto, DecisionAttestationError> {
    let inputs =
        decision_input_manifest(snapshot.bytes()).map_err(DecisionAttestationError::Archive)?;
    let input_manifest = RawObjectDigest::hash_content(&inputs).as_digest();
    attest_decision(snapshot.digest(), input_manifest, snapshot.bytes())
}

/// Projects one already checked archive using its original decision and input identities.
pub fn attest_archive(
    archive: &ArchivedDecision,
) -> Result<InTotoStatementV2Dto, DecisionAttestationError> {
    let reference = archive.reference();
    attest_decision(
        reference.decision(),
        reference.input_original(),
        archive.decision().bytes(),
    )
}

/// Reads and projects exactly the named committed decision from an existing store.
pub fn attest_stored_decision(
    session: &PreparedSession,
    digest: Sha256Digest,
) -> Result<InTotoStatementV2Dto, DecisionAttestationError> {
    attest_archive(&resolve_stored_decision(session, digest)?)
}

pub(crate) fn resolve_stored_decision(
    session: &PreparedSession,
    digest: Sha256Digest,
) -> Result<ArchivedDecision, DecisionAttestationError> {
    use DecisionAttestationError::{Archive, Index, MissingDecision, Store};
    let store = session
        .evidence_store()
        .map_err(Store)?
        .ok_or(MissingDecision)?;
    let mut index = ReadOnlyEvidenceIndex::open(&store)
        .map_err(Index)?
        .ok_or(MissingDecision)?;
    index
        .read_decision_archive(digest, ARCHIVE_READ_LIMIT)
        .map_err(Archive)?
        .ok_or(MissingDecision)
}

// Deserialize only the exact fields retained by the canonical decision that this
// projection exposes. The two entry points admit only immutable app-owned records.
#[derive(Deserialize)]
struct DecisionRecord {
    evaluated_at: CanonicalInstant,
    scope: DecisionScope,
    inputs: DecisionInputs,
    outcome: DecisionOutcome,
}

#[derive(Deserialize)]
struct DecisionScope {
    release_context: Option<String>,
}

#[derive(Deserialize)]
struct DecisionInputs {
    subjects: SubjectManifestReference,
    evidence: Vec<RawReference>,
    supporting: Vec<String>,
    selected_receipts: Vec<RawReference>,
}

#[derive(Deserialize)]
struct SubjectManifestReference {
    raw: String,
    assignments: Value,
}

#[derive(Deserialize)]
struct RawReference {
    raw: String,
}

#[derive(Deserialize)]
struct DecisionOutcome {
    targets: Vec<TargetOutcome>,
    facets: Vec<FacetOutcome>,
}

#[derive(Deserialize)]
struct TargetOutcome {
    target: String,
    status: AttestationTargetConformanceV2,
    // The decision archive stores an array without wire set ordering.
    unresolved: Vec<AttestationUnresolvedV2Dto>,
}

#[derive(Deserialize)]
struct FacetOutcome {
    obligation: String,
    status: DecisionFacetStateV2,
    waiver: Option<WaiverOutcome>,
}

#[derive(Deserialize)]
struct WaiverOutcome {
    applied: Option<String>,
}

fn attest_decision(
    decision: Sha256Digest,
    input_manifest: Sha256Digest,
    bytes: &[u8],
) -> Result<InTotoStatementV2Dto, DecisionAttestationError> {
    use DecisionAttestationError::{Encoding, InvalidSnapshot, InvalidSubjectManifest};
    let record: DecisionRecord = serde_json::from_slice(bytes).map_err(|_| InvalidSnapshot)?;
    let subject_manifest = record
        .inputs
        .subjects
        .raw
        .parse::<Sha256Digest>()
        .map_err(|_| InvalidSubjectManifest)?;
    let assignments = canonical_member_bytes(&record.inputs.subjects.assignments)
        .map_err(|_| InvalidSubjectManifest)?;
    let manifest =
        SubjectManifestV2Dto::from_json(&assignments).map_err(|_| InvalidSubjectManifest)?;

    let mut subjects = Vec::new();
    let mut unavailable_subjects = Vec::new();
    for entry in manifest.entries {
        let name = format!("occurrence:{}", entry.occurrence);
        if let Some(artifact) = entry.artifact_digest {
            let hex = artifact
                .strip_prefix("sha256:")
                .ok_or(InvalidSubjectManifest)?;
            subjects.push(AttestationSubjectDto {
                name,
                digest: SubjectDigestDto {
                    sha256: hex.to_owned(),
                },
            });
        } else {
            unavailable_subjects.push(name);
        }
    }
    if subjects.is_empty() {
        return Err(DecisionAttestationError::NoArtifact);
    }

    let mut seen_targets = BTreeSet::new();
    let mut target_outcomes = Vec::new();
    for outcome in record.outcome.targets {
        let target = outcome
            .target
            .parse::<TargetId>()
            .map_err(|_| InvalidSnapshot)?;
        if !seen_targets.insert(target) {
            return Err(InvalidSnapshot);
        }
        target_outcomes.push(AttestationTargetOutcomeV2Dto {
            target: outcome.target,
            conformance: outcome.status,
            unresolved: CanonicalSet::from_members(outcome.unresolved).map_err(|_| Encoding)?,
        });
    }
    let mut seen_facets = BTreeSet::new();
    let mut facet_outcomes = Vec::new();
    let mut waivers = BTreeSet::new();
    for outcome in record.outcome.facets {
        let obligation = outcome
            .obligation
            .parse::<Sha256Digest>()
            .map_err(|_| InvalidSnapshot)?;
        if !seen_facets.insert(obligation) {
            return Err(InvalidSnapshot);
        }
        facet_outcomes.push(AttestationFacetOutcomeV2Dto {
            obligation: obligation.to_string(),
            status: outcome.status,
        });
        if let Some(id) = outcome.waiver.and_then(|waiver| waiver.applied) {
            if outcome.status != DecisionFacetStateV2::Waived {
                return Err(InvalidSnapshot);
            }
            waivers.insert(id.parse::<WaiverId>().map_err(|_| InvalidSnapshot)?);
        }
    }
    let release_context = record
        .scope
        .release_context
        .map(|context| {
            context
                .parse::<Sha256Digest>()
                .map(|digest| digest.to_string())
        })
        .transpose()
        .map_err(|_| InvalidSnapshot)?;
    let predicate = AttestationPredicateV2Dto {
        decision: decision.to_string(),
        input_manifest: input_manifest.to_string(),
        subject_manifest: subject_manifest.to_string(),
        evaluated_at: record.evaluated_at,
        evidence: raw_digests(
            record
                .inputs
                .evidence
                .into_iter()
                .map(|reference| reference.raw),
        )?,
        supporting: raw_digests(record.inputs.supporting)?,
        verification_receipts: raw_digests(
            record
                .inputs
                .selected_receipts
                .into_iter()
                .map(|reference| reference.raw),
        )?,
        target_outcomes: CanonicalSet::from_members(target_outcomes).map_err(|_| Encoding)?,
        facet_outcomes: CanonicalSet::from_members(facet_outcomes).map_err(|_| Encoding)?,
        waivers: CanonicalSet::from_members(waivers.into_iter().map(|id| id.to_string()).collect())
            .map_err(|_| Encoding)?,
        unavailable_subjects: CanonicalSet::from_members(unavailable_subjects)
            .map_err(|_| Encoding)?,
        release_context,
    };
    InTotoStatementV2Dto::new(subjects, predicate).map_err(|_| Encoding)
}

fn raw_digests(
    digests: impl IntoIterator<Item = String>,
) -> Result<CanonicalSet<String>, DecisionAttestationError> {
    let unique = digests
        .into_iter()
        .map(|raw| {
            raw.parse::<Sha256Digest>()
                .map_err(|_| DecisionAttestationError::InvalidSnapshot)
        })
        .collect::<Result<BTreeSet<_>, _>>()?;
    CanonicalSet::from_members(
        unique
            .into_iter()
            .map(|digest| digest.to_string())
            .collect(),
    )
    .map_err(|_| DecisionAttestationError::Encoding)
}

#[cfg(test)]
mod tests {
    use super::*;
    use eqm_domain::DigestDomain;
    use serde_json::json;

    fn specimen() -> Value {
        let digest = |id: &str| Sha256Digest::hash_content(id.as_bytes()).to_string();
        let assignment = |occurrence, configuration, artifact: Option<String>| {
            let mut entry = json!({
                "occurrence": occurrence,
                "repository": "https://github.com/example/repo",
                "source_commit": "a".repeat(40),
                "target_configuration_digest": digest(configuration),
            });
            if let Some(artifact) = artifact {
                entry["artifact_digest"] = json!(artifact);
            }
            entry
        };
        json!({
            "kind": "eqm:v2:decision",
            "evaluated_at": "2026-12-22T00:00:00Z",
            "scope": {"release_context": digest("release context")},
            "inputs": {
                "subjects": {
                    "raw": digest("subject manifest original"),
                    "assignments": {
                        "schema": eqm_protocol::SUBJECT_MANIFEST_SCHEMA_V2.to_string(),
                        "id": "specimen.subjects",
                        "revision": 1,
                        "entries": [
                            assignment("desktop_primary", "desktop", Some(digest("artifact"))),
                            assignment("desktop_peer", "desktop", Some(digest("artifact"))),
                            assignment("mobile_primary", "mobile", None),
                        ],
                    },
                },
                "evidence": [{"raw": digest("same evidence")}, {"raw": digest("same evidence")}],
                "supporting": [digest("support")],
                "verification": [{"raw": digest("unselected receipt")}],
                "selected_receipts": [{"raw": digest("selected receipt")}],
            },
            "outcome": {
                "targets": [
                    {"target": "desktop", "status": "conditionally_conformant", "unresolved": [], "waivers": ["ignore"]},
                    {"target": "mobile", "status": "nonconformant", "unresolved": []},
                ],
                "facets": [
                    {"obligation": digest("passed"), "status": "satisfied"},
                    {"obligation": digest("failed"), "status": "failed"},
                    {"obligation": digest("unknown"), "status": "unknown", "waiver": {"rejected": ["ignore"]}},
                    {"obligation": digest("waived"), "status": "waived", "waiver": {"applied": "waiver.accepted"}},
                ],
            },
        })
    }

    fn project(record: &Value) -> Result<InTotoStatementV2Dto, Box<dyn Error>> {
        let bytes = canonical_member_bytes(record)?;
        let inputs = decision_input_manifest(&bytes)?;
        Ok(attest_decision(
            Sha256Digest::hash_domain(DigestDomain::Decision, &bytes),
            RawObjectDigest::hash_content(&inputs).as_digest(),
            &bytes,
        )?)
    }

    #[test]
    fn exact_occurrences_artifacts_and_saved_outcomes() -> Result<(), Box<dyn Error>> {
        let statement = project(&specimen())?;
        assert_eq!(statement.subject.len(), 2);
        assert_eq!(statement.subject[0].name, "occurrence:desktop_peer");
        assert_eq!(statement.subject[1].name, "occurrence:desktop_primary");
        assert_eq!(statement.subject[0].digest, statement.subject[1].digest);
        assert_eq!(
            statement.predicate.unavailable_subjects.as_slice(),
            ["occurrence:mobile_primary"]
        );
        assert_eq!(statement.predicate.target_outcomes.len(), 2);
        assert!(statement.predicate.target_outcomes.iter().any(|outcome| {
            outcome.target == "mobile"
                && outcome.conformance == AttestationTargetConformanceV2::Nonconformant
        }));
        for (id, status) in [
            ("passed", DecisionFacetStateV2::Satisfied),
            ("failed", DecisionFacetStateV2::Failed),
            ("unknown", DecisionFacetStateV2::Unknown),
            ("waived", DecisionFacetStateV2::Waived),
        ] {
            let obligation = Sha256Digest::hash_content(id.as_bytes()).to_string();
            assert!(
                statement
                    .predicate
                    .facet_outcomes
                    .contains(&AttestationFacetOutcomeV2Dto { obligation, status })
            );
        }
        assert_eq!(statement.predicate.waivers.as_slice(), ["waiver.accepted"]);
        assert_eq!(statement.predicate.evidence.len(), 1);
        assert_eq!(statement.predicate.supporting.len(), 1);
        let receipt = Sha256Digest::hash_content(b"selected receipt").to_string();
        assert_eq!(
            statement.predicate.verification_receipts.as_slice(),
            &[receipt]
        );
        assert_eq!(
            statement.predicate.release_context,
            Some(Sha256Digest::hash_content(b"release context").to_string()),
        );
        Ok(())
    }

    #[test]
    fn unresolved_only_target_preserves_reasons_and_saved_subject() -> Result<(), Box<dyn Error>> {
        let mut record = specimen();
        let subject = json!({
            "kind": "target",
            "target": "mobile",
            "configuration_digest": Sha256Digest::hash_content(b"mobile").to_string(),
        });
        let missing_authority = json!({
            "unit": "mobile.followup",
            "requirement": "mobile.followup#selected",
            "reason": "missing_scope_authority",
            "subject": subject,
        });
        let unknown_participation = json!({
            "unit": "mobile.followup",
            "requirement": "mobile.followup#observed",
            "reason": "unknown_participation",
        });
        record["outcome"]["targets"] = json!([{
            "target": "mobile",
            "status": "nonconformant",
            "required": [],
            "missing": [],
            "unresolved": [unknown_participation, missing_authority],
        }]);
        record["outcome"]["facets"] = json!([]);
        let unresolved = project(&record)?;
        assert!(unresolved.predicate.facet_outcomes.is_empty());
        assert_eq!(
            serde_json::to_value(&unresolved.predicate.target_outcomes[0].unresolved)?,
            json!([missing_authority, unknown_participation]),
        );

        record["outcome"]["targets"][0]["unresolved"] = json!([]);
        let failed_obligation = Sha256Digest::hash_content(b"failed obligation").to_string();
        record["outcome"]["targets"][0]["required"] = json!([failed_obligation]);
        record["outcome"]["facets"] = json!([{
            "obligation": failed_obligation,
            "status": "failed",
        }]);
        let failed = project(&record)?;
        assert_eq!(
            unresolved.predicate.target_outcomes[0].conformance,
            failed.predicate.target_outcomes[0].conformance,
        );
        assert!(failed.predicate.target_outcomes[0].unresolved.is_empty());
        assert_eq!(
            failed.predicate.facet_outcomes[0].status,
            DecisionFacetStateV2::Failed
        );
        Ok(())
    }

    #[test]
    fn missing_artifacts_and_invalid_subjects_fail_explicitly() -> Result<(), Box<dyn Error>> {
        let mut record = specimen();
        let entries = record["inputs"]["subjects"]["assignments"]["entries"]
            .as_array_mut()
            .ok_or("specimen subject entries")?;
        for entry in entries.iter_mut() {
            entry
                .as_object_mut()
                .ok_or("specimen subject")?
                .remove("artifact_digest");
        }
        assert!(matches!(
            project(&record)
                .err()
                .and_then(|error| error.downcast().ok())
                .as_deref(),
            Some(DecisionAttestationError::NoArtifact),
        ));
        record["inputs"]["subjects"]["raw"] = json!("invalid");
        assert!(matches!(
            project(&record)
                .err()
                .and_then(|error| error.downcast().ok())
                .as_deref(),
            Some(DecisionAttestationError::InvalidSubjectManifest),
        ));
        let mut record = specimen();
        record["inputs"]["subjects"]["assignments"]["entries"][2]["occurrence"] =
            json!("desktop_primary");
        assert!(matches!(
            project(&record)
                .err()
                .and_then(|error| error.downcast().ok())
                .as_deref(),
            Some(DecisionAttestationError::InvalidSubjectManifest),
        ));
        Ok(())
    }
}
