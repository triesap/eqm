//! Coherent native preparation of immutable evaluation inputs.

use super::decisions::read_reference;
use super::publication::check_current_database;
use super::receipts::{
    ReceiptKey, checked_receipt_length_at, material_length_at, material_references,
};
use super::snapshots::{SnapshotRow, read_snapshot_rows, snapshot_generation};
use super::supporting::{load_supporting_original, supporting_length_at};
use super::{
    ArchivedDecision, BusyBudget, DecisionArchiveError, IndexPublicationError,
    ReadOnlyEvidenceIndex, SnapshotError, SnapshotReference, StoreEvidenceIndex,
    SupportingRecordError, SupportingRecordExpectation, VerificationReceiptError,
    VerificationReceiptExpectation, verify_schema,
};
use crate::authority::ProtectedEvaluatorReceipt;
use crate::storage::{
    InstallError, StoreRoots, objects::read_installed_original_named, retention::PublicationPin,
};
use crate::{MAX_EVIDENCE_READ, PreparedObligationIdentities};
use eqm_domain::{
    EvidenceLineage, EvidenceLineageParts, EvidenceScopeSubject, EvidenceSubject, LogicalCaseId,
    MAX_RAW_EVIDENCE_BYTES, RawEvidenceObject, RawObjectDigest, Sha256Digest, SubjectManifest,
    TargetId, UtcInstant,
};
use eqm_engine::{
    CampaignPolicy, EvaluationMode, MAX_COMPLETE_COVERAGE_WORK, ObligationKey,
    ReferenceExpectation, ScopeSubject, TruthValue, VerificationBinding, VerificationObject,
};
use rusqlite::{Connection, TransactionBehavior, params};
use rustix::fs::Stat;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::{self, Display, Formatter};
use std::num::NonZeroUsize;

const MAX_FROZEN_ORIGINAL_BYTES: usize = 8 * MAX_RAW_EVIDENCE_BYTES;

/// One selected supporting original with its independently expected context.
pub struct FrozenSupportingInput<'a> {
    /// Exact installed original selected by the caller.
    pub raw: RawObjectDigest,
    /// Checked supporting family and independent typed expectation.
    pub expected: SupportingRecordExpectation<'a>,
}

/// One selected receipt and the bounds of the context in which it was recorded.
pub struct FrozenVerificationInput<'a> {
    raw: RawObjectDigest,
    expected: VerificationReceiptExpectation<'a>,
    evaluator: Sha256Digest,
    target: &'a TargetId,
    material: BTreeSet<Sha256Digest>,
}

impl<'a> FrozenVerificationInput<'a> {
    /// Selects a checked archive by the same context used when it was committed.
    pub fn for_checked_request(
        raw: RawObjectDigest,
        request: &'a crate::VerificationRequest<'_>,
    ) -> Result<Self, crate::VerificationError> {
        let (_, evaluator) = request.retained_context()?;
        Ok(Self {
            raw,
            expected: VerificationReceiptExpectation {
                binding: request.binding(),
                verifier: crate::trust::provenance::verifier_context(request)?,
            },
            evaluator,
            target: request.target(),
            material: crate::trust::provenance::originals(request)
                .into_keys()
                .collect(),
        })
    }
}

/// Explicit pre-evidence context and bounded storage selection for one freeze.
pub struct FreezeEvaluationRequest<'a> {
    /// Opaque complete universe and exact pre-evidence obligation identities.
    pub identities: &'a PreparedObligationIdentities,
    /// Independently measured evaluator for the same protected preparation.
    pub evaluator: Option<&'a ProtectedEvaluatorReceipt>,
    /// Independently supplied campaign selection inputs.
    pub campaigns: &'a [CampaignPolicy],
    /// The selected exact subject manifest original.
    pub subjects: FrozenSupportingInput<'a>,
    /// Other selected supporting originals, including exact runtime inputs.
    pub supporting: &'a [FrozenSupportingInput<'a>],
    /// Selected verification receipts and their stored material associations.
    pub verification: &'a [FrozenVerificationInput<'a>],
    /// Independently selected additional verification requirements.
    pub required_verification: &'a BTreeMap<ObligationKey, BTreeSet<VerificationBinding>>,
    /// Independently selected reference comparisons keyed by coordinate and case.
    pub comparisons: &'a BTreeMap<ObligationKey, BTreeMap<LogicalCaseId, ReferenceExpectation>>,
    /// Explicit instant for future evaluation.
    pub evaluated_at: UtcInstant,
    /// Maximum retained reference count, including receipt material.
    pub references: NonZeroUsize,
    /// Maximum total retained original bytes.
    pub bytes: NonZeroUsize,
}

/// A reference and its exact original from the captured generation.
pub struct FrozenEvidenceOriginal {
    reference: SnapshotReference,
    lineage: EvidenceLineage,
    original: RawEvidenceObject,
}

impl FrozenEvidenceOriginal {
    /// Returns the recorded attempt and raw and semantic identities.
    #[must_use]
    pub const fn reference(&self) -> &SnapshotReference {
        &self.reference
    }

    /// Returns the indexed plan, campaign, run, case, and attempt.
    #[must_use]
    pub const fn lineage(&self) -> &EvidenceLineage {
        &self.lineage
    }

    /// Returns the retained original, without admission or trust.
    #[must_use]
    pub const fn original(&self) -> &RawEvidenceObject {
        &self.original
    }
}

/// Unchecked receipt and material from the same index transaction.
pub struct FrozenVerificationOriginal {
    binding: VerificationBinding,
    binding_digest: Sha256Digest,
    verifier: Sha256Digest,
    receipt: RawEvidenceObject,
    material: Vec<RawEvidenceObject>,
}

impl FrozenVerificationOriginal {
    /// Returns the exact expected verification binding.
    #[must_use]
    pub const fn binding(&self) -> &VerificationBinding {
        &self.binding
    }

    /// Returns the stored verifier-context digest.
    #[must_use]
    pub const fn verifier(&self) -> Sha256Digest {
        self.verifier
    }

    /// Returns the unchecked archived receipt bytes.
    #[must_use]
    pub const fn receipt(&self) -> &RawEvidenceObject {
        &self.receipt
    }

    /// Returns the exact associated originals, ordered by raw digest.
    #[must_use]
    pub fn material(&self) -> &[RawEvidenceObject] {
        &self.material
    }
}

/// Immutable originals and checked pre-evidence context. Holding these inputs
/// conveys no verification or release authorization.
pub struct FrozenEvaluationInputs {
    generation: Sha256Digest,
    identities: PreparedObligationIdentities,
    evaluator: Option<ProtectedEvaluatorReceipt>,
    campaigns: Vec<CampaignPolicy>,
    subjects: RawEvidenceObject,
    subject_manifest: SubjectManifest,
    evidence: Vec<FrozenEvidenceOriginal>,
    supporting: Vec<RawEvidenceObject>,
    supporting_payloads: SupportingPayloads,
    verification: Vec<FrozenVerificationOriginal>,
    required_verification: BTreeMap<ObligationKey, BTreeSet<VerificationBinding>>,
    comparisons: BTreeMap<ObligationKey, BTreeMap<LogicalCaseId, ReferenceExpectation>>,
    evaluated_at: UtcInstant,
}

// Verification reports bind plain SHA-256, while storage uses RawObjectDigest.
// A None value records an ambiguous selection of different originals.
#[derive(Default)]
struct SupportingPayloads {
    releases: BTreeMap<Sha256Digest, Option<Sha256Digest>>,
    runtime: BTreeMap<(EvidenceSubject, Sha256Digest), Option<Sha256Digest>>,
}

impl SupportingPayloads {
    fn retain(&mut self, expected: &SupportingRecordExpectation<'_>, original: &RawEvidenceObject) {
        let payload = Some(Sha256Digest::hash_content(original.bytes()));
        let selected = match expected {
            SupportingRecordExpectation::Release { digest, .. }
            | SupportingRecordExpectation::ReleaseForPhase { digest, .. } => {
                self.releases.entry(*digest).or_insert(payload)
            }
            SupportingRecordExpectation::RuntimeV1 { subject, digest }
            | SupportingRecordExpectation::RuntimeV2 { subject, digest } => self
                .runtime
                .entry(((*subject).clone(), *digest))
                .or_insert(payload),
            SupportingRecordExpectation::SubjectManifest { .. } => return,
        };
        if *selected != payload {
            *selected = None;
        }
    }

    fn matches(&self, binding: &VerificationBinding, payload: Sha256Digest) -> bool {
        match binding.object {
            VerificationObject::Release(digest) => {
                self.releases.get(&digest) == Some(&Some(payload))
            }
            VerificationObject::Runtime(digest) => {
                self.runtime.get(&(binding.subject.clone(), digest)) == Some(&Some(payload))
            }
            _ => true,
        }
    }
}

impl FrozenEvaluationInputs {
    /// Returns the captured evidence generation and exact selected record projection.
    #[must_use]
    pub const fn generation(&self) -> Sha256Digest {
        self.generation
    }

    /// Returns the complete captured obligation context.
    #[must_use]
    pub const fn identities(&self) -> &PreparedObligationIdentities {
        &self.identities
    }

    /// Returns the checked evaluator provenance for protected evaluation.
    #[must_use]
    pub const fn evaluator(&self) -> Option<&ProtectedEvaluatorReceipt> {
        self.evaluator.as_ref()
    }

    /// Returns campaign inputs bound to that preparation.
    #[must_use]
    pub fn campaigns(&self) -> &[CampaignPolicy] {
        &self.campaigns
    }

    /// Returns the exact original of the admitted subject manifest.
    #[must_use]
    pub const fn subjects(&self) -> &RawEvidenceObject {
        &self.subjects
    }

    /// Returns the independently matched subject assignments.
    #[must_use]
    pub const fn subject_manifest(&self) -> &SubjectManifest {
        &self.subject_manifest
    }

    pub(crate) fn matches_subjects(
        &self,
        primary: &EvidenceSubject,
        grouped: Option<&eqm_engine::CoverageSubjectManifest>,
    ) -> bool {
        subject_in_manifest(primary, &self.subject_manifest)
            && grouped.is_none_or(|group| {
                group.subjects.assignments().iter().all(|assignment| {
                    self.subject_manifest
                        .assignments()
                        .binary_search(assignment)
                        .is_ok()
                })
            })
    }

    /// Returns committed evidence references and their exact originals.
    #[must_use]
    pub fn evidence(&self) -> &[FrozenEvidenceOriginal] {
        &self.evidence
    }

    /// Returns the additional selected supporting originals.
    #[must_use]
    pub fn supporting(&self) -> &[RawEvidenceObject] {
        &self.supporting
    }

    pub(crate) fn matches_supporting_payload(
        &self,
        binding: &VerificationBinding,
        payload: Sha256Digest,
    ) -> bool {
        self.supporting_payloads.matches(binding, payload)
    }

    /// Returns the independently selected but unchecked verification archives.
    #[must_use]
    pub fn verification(&self) -> &[FrozenVerificationOriginal] {
        &self.verification
    }

    pub(crate) const fn required_verification(
        &self,
    ) -> &BTreeMap<ObligationKey, BTreeSet<VerificationBinding>> {
        &self.required_verification
    }

    pub(crate) const fn comparisons(
        &self,
    ) -> &BTreeMap<ObligationKey, BTreeMap<LogicalCaseId, ReferenceExpectation>> {
        &self.comparisons
    }

    /// Returns the explicit evaluation clock value.
    #[must_use]
    pub const fn evaluated_at(&self) -> UtcInstant {
        self.evaluated_at
    }
}

/// No complete frozen preparation was returned.
#[derive(Debug)]
pub enum FreezeEvaluationError {
    /// The authority, campaign, subject, or verification inputs disagree.
    ForeignContext,
    /// The exact input set exceeds a declared allocation bound.
    LimitExceeded,
    /// The native store or its pinned generation was unavailable.
    Index(IndexPublicationError),
    /// The committed evidence references could not be read.
    Snapshot(SnapshotError),
    /// An exact installed evidence original was unavailable.
    Object(InstallError),
    /// A required supporting original did not match its retained context.
    Supporting(SupportingRecordError),
    /// A required receipt or supporting verification original was unavailable.
    Verification(VerificationReceiptError),
    /// Historical inputs or their exact archive association were unavailable.
    Archive(DecisionArchiveError),
}

impl Display for FreezeEvaluationError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        match self {
            Self::ForeignContext => {
                formatter.write_str("frozen inputs differ from prepared context")
            }
            Self::LimitExceeded => formatter.write_str("frozen input budget exceeded"),
            Self::Index(error) => write!(formatter, "frozen input index: {error}"),
            Self::Snapshot(error) => write!(formatter, "frozen input evidence snapshot: {error}"),
            Self::Object(error) => write!(formatter, "frozen input evidence original: {error}"),
            Self::Supporting(error) => {
                write!(formatter, "frozen input supporting original: {error}")
            }
            Self::Verification(error) => {
                write!(formatter, "frozen input receipt original: {error}")
            }
            Self::Archive(error) => write!(formatter, "frozen historical inputs: {error}"),
        }
    }
}

impl std::error::Error for FreezeEvaluationError {}

struct Budget {
    references: usize,
    bytes: usize,
}

impl Budget {
    fn next_limit(&self) -> Result<NonZeroUsize, FreezeEvaluationError> {
        if self.references == 0 {
            return Err(FreezeEvaluationError::LimitExceeded);
        }
        NonZeroUsize::new(self.bytes).ok_or(FreezeEvaluationError::LimitExceeded)
    }

    fn reserve(&mut self, length: NonZeroUsize) -> Result<(), FreezeEvaluationError> {
        if length > self.next_limit()? {
            return Err(FreezeEvaluationError::LimitExceeded);
        }
        self.references -= 1;
        self.bytes -= length.get();
        Ok(())
    }
}

fn validate_context(request: &FreezeEvaluationRequest<'_>) -> Result<(), FreezeEvaluationError> {
    use FreezeEvaluationError::{ForeignContext, LimitExceeded};
    if request.references.get() > MAX_EVIDENCE_READ
        || request.campaigns.len() > MAX_EVIDENCE_READ
        || request.bytes.get() > MAX_FROZEN_ORIGINAL_BYTES
        || request.campaigns.iter().fold(0_usize, |work, campaign| {
            work.saturating_add(campaign.eligible.len())
                .saturating_add(campaign.supersessions.len())
        }) > MAX_COMPLETE_COVERAGE_WORK
        || request
            .supporting
            .len()
            .saturating_add(request.verification.len())
            >= request.references.get()
    {
        return Err(LimitExceeded);
    }
    let preparation_items = request
        .required_verification
        .iter()
        .fold(0_usize, |count, (_, required)| {
            count.saturating_add(1).saturating_add(required.len())
        });
    if request
        .comparisons
        .iter()
        .fold(preparation_items, |count, (_, comparisons)| {
            count.saturating_add(1).saturating_add(comparisons.len())
        })
        > MAX_COMPLETE_COVERAGE_WORK
    {
        return Err(LimitExceeded);
    }
    let identities = request.identities;
    let universe = identities.universe();
    let evaluator = request.evaluator;
    let protected = universe.mode() != EvaluationMode::Development;
    if !matches!(
        &request.subjects.expected,
        SupportingRecordExpectation::SubjectManifest { mode, .. }
            if !protected || *mode == eqm_protocol::SubjectMatchMode::Completeness
    ) || request
        .supporting
        .iter()
        .any(|input| match &input.expected {
            SupportingRecordExpectation::SubjectManifest { .. } => true,
            SupportingRecordExpectation::Release { digest, .. } => {
                Some(*digest) != universe.release_context()
            }
            SupportingRecordExpectation::ReleaseForPhase { phase, .. } => {
                universe.mode() != EvaluationMode::Release
                    || Some(phase.digest().as_digest()) != universe.release_context()
            }
            _ => false,
        })
        || protected != evaluator.is_some()
        || evaluator.map(ProtectedEvaluatorReceipt::digest) != identities.evaluator_receipt()
        || evaluator.is_some_and(|receipt| {
            receipt.request().mode != universe.mode()
                || receipt.request().release_context() != universe.release_context()
                || receipt.request().release_record_reference() != universe.release_record_digest()
        })
    {
        return Err(ForeignContext);
    }
    let mut campaign_coordinates = BTreeSet::new();
    for campaign in request.campaigns {
        let manifests = universe
            .expected_selections()
            .and_then(|selections| selections.get(&campaign.coordinate))
            .ok_or(ForeignContext)?;
        let source = manifests.first().ok_or(ForeignContext)?.source();
        if identities
            .identities()
            .get(&campaign.coordinate)
            .map(|identity| identity.digest())
            != Some(campaign.identity)
            || campaign.origin != universe.authority_origin()
            || !campaign_coordinates.insert(&campaign.coordinate)
            || campaign.plan != source.plan
            || manifests.iter().any(|manifest| {
                let other = manifest.source();
                other.plan != source.plan || other.campaign != source.campaign
            })
            || !campaign
                .matches_frozen_campaign(&source.campaign)
                .map_err(|_| ForeignContext)?
        {
            return Err(ForeignContext);
        }
    }
    let obligations: BTreeSet<_> = identities
        .identities()
        .values()
        .map(|value| value.digest())
        .collect();
    for input in request.verification {
        let binding = input.expected.binding;
        if evaluator.map(ProtectedEvaluatorReceipt::trust_configuration)
            != Some(binding.trust_configuration)
            || identities.evaluator_receipt() != Some(input.evaluator)
            || binding.evaluated_at != request.evaluated_at
            || !obligations.contains(&binding.obligation)
        {
            return Err(ForeignContext);
        }
    }
    for (coordinate, required) in request.required_verification {
        let identity = identities
            .identities()
            .get(coordinate)
            .ok_or(ForeignContext)?;
        if required.iter().any(|binding| {
            binding.obligation != identity.digest()
                || binding.evaluated_at != request.evaluated_at
                || evaluator.map(ProtectedEvaluatorReceipt::trust_configuration)
                    != Some(binding.trust_configuration)
                || !coordinate.subject.targets().iter().any(|target| {
                    identities.matches_verification_subject(coordinate, target, binding)
                })
        }) {
            return Err(ForeignContext);
        }
    }
    for (coordinate, cases) in request.comparisons {
        let selections = universe
            .expected_selections()
            .and_then(|selections| selections.get(coordinate))
            .ok_or(ForeignContext)?;
        if cases.iter().any(|(case, comparison)| {
            !selections.iter().any(|selection| {
                selection.kind() == comparison.kind()
                    && (selection.required().contains(case)
                        || selection.alternatives().contains_key(case))
            })
        }) {
            return Err(ForeignContext);
        }
    }
    Ok(())
}

fn subject_in_manifest(subject: &EvidenceSubject, manifest: &SubjectManifest) -> bool {
    manifest.assignments().iter().any(|assignment| {
        assignment.repository() == subject.repository()
            && assignment.source_commit() == subject.source_commit()
            && assignment.build_id() == subject.build_id()
            && assignment.artifact_digest() == subject.artifact_digest()
            && assignment
                .target_configuration()
                .map(|digest| digest.as_digest())
                == Some(subject.target_configuration_digest())
    })
}

fn validate_subjects(
    request: &FreezeEvaluationRequest<'_>,
    subjects: &SubjectManifest,
) -> Result<(), FreezeEvaluationError> {
    if !request.identities.matches_frozen_subjects(subjects)
        || request
            .supporting
            .iter()
            .any(|input| match &input.expected {
                SupportingRecordExpectation::RuntimeV1 { subject, .. }
                | SupportingRecordExpectation::RuntimeV2 { subject, .. } => {
                    !matches!(subject.scope(), EvidenceScopeSubject::Target(target)
                        if target_matches_subject(request.identities, target, subject))
                        || !subject_in_manifest(subject, subjects)
                }
                SupportingRecordExpectation::Release { subject, .. }
                | SupportingRecordExpectation::ReleaseForPhase { subject, .. } => {
                    !subjects.assignments().iter().any(|assignment| {
                        request
                            .identities
                            .frozen_target_configuration(&subject.target)
                            .is_some_and(|pin| assignment.target_configuration() == Some(pin))
                            && assignment.source_commit() == &subject.source_commit
                            && assignment.artifact_digest() == Some(subject.artifact_digest)
                            && assignment.build_id().map(|value| value.as_str())
                                == Some(subject.build_number.as_str())
                    })
                }
                SupportingRecordExpectation::SubjectManifest { .. } => true,
            })
        || request.verification.iter().any(|input| {
            let binding = input.expected.binding;
            !target_matches_subject(request.identities, input.target, &binding.subject)
                || !subject_in_manifest(&binding.subject, subjects)
                || binding.grouped_subjects.as_deref().is_some_and(|group| {
                    group
                        .subjects
                        .assignments()
                        .iter()
                        .any(|assignment| subjects.assignments().binary_search(assignment).is_err())
                })
        })
        || request
            .required_verification
            .values()
            .flatten()
            .any(|binding| {
                !subject_in_manifest(&binding.subject, subjects)
                    || binding.grouped_subjects.as_deref().is_some_and(|group| {
                        group.subjects.assignments().iter().any(|assignment| {
                            subjects.assignments().binary_search(assignment).is_err()
                        })
                    })
            })
    {
        return Err(FreezeEvaluationError::ForeignContext);
    }
    Ok(())
}

fn target_matches_subject(
    identities: &PreparedObligationIdentities,
    target: &TargetId,
    subject: &EvidenceSubject,
) -> bool {
    identities
        .frozen_target_configuration(target)
        .is_some_and(|pin| pin.as_digest() == subject.target_configuration_digest())
        && match subject.scope() {
            EvidenceScopeSubject::Target(declared) => declared == target,
            EvidenceScopeSubject::TargetSet(targets) => targets.contains(target),
            EvidenceScopeSubject::Provider(provider) => identities
                .universe()
                .coordinates()
                .iter()
                .any(|coordinate| match &coordinate.subject {
                    ScopeSubject::CheckedProvider(scope) => {
                        scope.provider() == provider
                            && scope.participation().get(target) == Some(&TruthValue::True)
                    }
                    ScopeSubject::Scenario(scope) => scope
                        .provider_dependencies()
                        .get(provider)
                        .is_some_and(|dependency| {
                            dependency.dependers().contains(target)
                                && dependency.participation().get(target) == Some(&TruthValue::True)
                        }),
                    _ => false,
                }),
        }
}

fn capture_lineages(
    connection: &rusqlite::Connection,
    rows: &[super::snapshots::SnapshotRow],
) -> Result<Vec<EvidenceLineage>, IndexPublicationError> {
    let mut lookup = connection.prepare(
        "SELECT plan, campaign, run, logical_case, attempt
         FROM main.execution_attempts WHERE id = ?1",
    )?;
    rows.iter()
        .map(|row| {
            let parts = lookup.query_row([row.attempt], |record| {
                Ok(EvidenceLineageParts {
                    plan: record.get::<_, String>(0)?.parse().ok(),
                    campaign: record.get::<_, String>(1)?.parse().ok(),
                    run: record.get::<_, String>(2)?.parse().ok(),
                    logical_case: record.get::<_, String>(3)?.parse().ok(),
                    attempt: record.get::<_, String>(4)?.parse().ok(),
                })
            })?;
            EvidenceLineage::from_parts(parts).map_err(|_| IndexPublicationError::MetadataConflict)
        })
        .collect()
}

pub(super) struct ArchivedEvidenceCoordinate {
    pub(super) raw: Sha256Digest,
    pub(super) semantic: Sha256Digest,
    pub(super) lineage: EvidenceLineage,
}

fn exact_archive_rows(
    connection: &Connection,
    coordinates: &[ArchivedEvidenceCoordinate],
    limit: usize,
) -> Result<(Sha256Digest, Vec<SnapshotRow>), SnapshotError> {
    if coordinates.len() > limit {
        return Err(SnapshotError::TooManyReferences);
    }
    let mut lookup = connection.prepare(
        "SELECT attempt.id, object.byte_length
           FROM main.committed_evidence AS committed
           JOIN main.execution_attempts AS attempt ON attempt.id = committed.attempt_id
           JOIN main.evidence_originals AS original ON original.raw_digest = committed.raw_digest
           JOIN main.raw_objects AS object ON object.digest = committed.raw_digest
          WHERE committed.raw_digest = ?1 AND original.semantic_digest = ?2
            AND attempt.plan = ?3 AND attempt.campaign = ?4 AND attempt.run = ?5
            AND attempt.logical_case = ?6 AND attempt.attempt = ?7
          LIMIT 2",
    )?;
    let mut result = Vec::with_capacity(coordinates.len());
    let mut identities = BTreeSet::new();
    for coordinate in coordinates {
        let lineage = &coordinate.lineage;
        let mut rows = lookup.query(params![
            coordinate.raw.as_bytes(),
            coordinate.semantic.as_bytes(),
            lineage.plan().as_str(),
            lineage.campaign().as_str(),
            lineage.run().as_str(),
            lineage.logical_case().as_str(),
            lineage.attempt().as_str(),
        ])?;
        let row = rows
            .next()?
            .ok_or(IndexPublicationError::IncompleteReference)?;
        let attempt: i64 = row.get(0)?;
        let byte_length = usize::try_from(row.get::<_, i64>(1)?)
            .ok()
            .and_then(NonZeroUsize::new)
            .filter(|value| value.get() <= MAX_RAW_EVIDENCE_BYTES)
            .ok_or(IndexPublicationError::MetadataConflict)?;
        if rows.next()?.is_some() || !identities.insert((attempt, coordinate.raw)) {
            return Err(IndexPublicationError::MetadataConflict.into());
        }
        result.push(SnapshotRow {
            raw: coordinate.raw,
            byte_length,
            attempt,
            semantic: coordinate.semantic,
        });
    }
    result.sort_unstable_by_key(|row| (row.attempt, row.raw));
    Ok((snapshot_generation(&result), result))
}

fn validate_archive_selection(
    archive: &ArchivedDecision,
    request: &FreezeEvaluationRequest<'_>,
) -> Result<(), FreezeEvaluationError> {
    use FreezeEvaluationError::{Archive, ForeignContext};
    if archive.evaluated_at().map_err(Archive)? != request.evaluated_at
        || request.evaluator.is_some_and(|receipt| {
            archive.trust_configuration().ok() != Some(receipt.trust_configuration().as_digest())
        })
    {
        return Err(ForeignContext);
    }
    let record = archive.input_record().map_err(Archive)?;
    let inputs = &record["inputs"];
    let digests =
        |value: &serde_json::Value| -> Result<BTreeSet<Sha256Digest>, FreezeEvaluationError> {
            value
                .as_array()
                .ok_or(ForeignContext)?
                .iter()
                .map(|raw| {
                    raw.as_str()
                        .ok_or(ForeignContext)?
                        .parse()
                        .map_err(|_| ForeignContext)
                })
                .collect()
        };
    let supporting: BTreeSet<_> = request
        .supporting
        .iter()
        .map(|input| input.raw.as_digest())
        .collect();
    if inputs["subjects"]["raw"].as_str() != Some(request.subjects.raw.to_string().as_str())
        || digests(&inputs["supporting"])? != supporting
    {
        return Err(ForeignContext);
    }
    let receipts = inputs["verification"].as_array().ok_or(ForeignContext)?;
    if receipts.len() != request.verification.len() {
        return Err(ForeignContext);
    }
    let mut stored = BTreeMap::new();
    for receipt in receipts {
        let Some(raw) = receipt["raw"].as_str() else {
            return Err(ForeignContext);
        };
        if stored.insert(raw, receipt).is_some() {
            return Err(ForeignContext);
        }
    }
    for receipt in request.verification {
        let archived = stored
            .remove(receipt.raw.to_string().as_str())
            .ok_or(ForeignContext)?;
        let binding = crate::trust::verification_binding_digest(receipt.expected.binding)
            .map_err(|_| ForeignContext)?;
        if archived["binding"].as_str() != Some(binding.to_string().as_str())
            || archived["verifier"].as_str() != Some(receipt.expected.verifier.to_string().as_str())
            || digests(&archived["material"])? != receipt.material
        {
            return Err(ForeignContext);
        }
    }
    Ok(())
}

impl StoreEvidenceIndex<'_> {
    /// Captures the context and all selected originals against one short read
    /// transaction. Exact originals are already owned on return, so later
    /// writes and reclamation cannot change this preparation.
    pub fn freeze_evaluation_inputs(
        &mut self,
        request: FreezeEvaluationRequest<'_>,
    ) -> Result<FrozenEvaluationInputs, FreezeEvaluationError> {
        let _deadline = self.deadline.start(self.busy_budget().duration());
        EvaluationRead {
            store: self.store,
            database: &self.database,
            connection: &mut self.index.connection,
        }
        .capture(request, None)
    }
}

impl ReadOnlyEvidenceIndex<'_> {
    /// Captures selected immutable inputs without creating or writing store state.
    pub fn freeze_evaluation_inputs(
        &mut self,
        request: FreezeEvaluationRequest<'_>,
    ) -> Result<FrozenEvaluationInputs, FreezeEvaluationError> {
        let _deadline = self.deadline.start(BusyBudget::ceiling().duration());
        EvaluationRead {
            store: self.store,
            database: &self.database,
            connection: &mut self.connection,
        }
        .capture(request, None)
    }

    /// Loads only the exact committed originals selected by a previously
    /// opened archive. Later deliveries never enter the replay cohort.
    /// The caller provides the independently retained typed historical context.
    pub fn freeze_archived_decision_inputs(
        &mut self,
        archive: &ArchivedDecision,
        request: FreezeEvaluationRequest<'_>,
    ) -> Result<FrozenEvaluationInputs, FreezeEvaluationError> {
        use FreezeEvaluationError::{Archive, ForeignContext};
        validate_context(&request)?;
        validate_archive_selection(archive, &request)?;
        let _deadline = self.deadline.start(BusyBudget::ceiling().duration());
        check_current_database(self.store, &self.database, &self.connection)
            .map_err(FreezeEvaluationError::Index)?;
        let reference = read_reference(&self.connection, archive.reference().decision())
            .map_err(Archive)?
            .map(|row| row.0);
        if reference != Some(archive.reference()) {
            return Err(ForeignContext);
        }
        let coordinates = archive.evidence_coordinates().map_err(Archive)?;
        EvaluationRead {
            store: self.store,
            database: &self.database,
            connection: &mut self.connection,
        }
        .capture(request, Some(&coordinates))
    }
}

struct EvaluationRead<'a> {
    store: &'a StoreRoots,
    database: &'a Stat,
    connection: &'a mut Connection,
}

impl EvaluationRead<'_> {
    fn capture(
        self,
        request: FreezeEvaluationRequest<'_>,
        archived: Option<&[ArchivedEvidenceCoordinate]>,
    ) -> Result<FrozenEvaluationInputs, FreezeEvaluationError> {
        use FreezeEvaluationError as Error;
        validate_context(&request)?;
        let store = self.store;
        let _pin = PublicationPin::acquire(store)
            .map_err(|error| Error::Index(IndexPublicationError::PublicationPin(error)))?;
        check_current_database(store, self.database, self.connection).map_err(Error::Index)?;
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Deferred)
            .map_err(|error| Error::Index(error.into()))?;
        verify_schema(&transaction).map_err(|error| Error::Snapshot(error.into()))?;
        let mut budget = Budget {
            references: request.references.get(),
            bytes: request.bytes.get(),
        };
        let (evidence_generation, rows) = match archived {
            Some(coordinates) => exact_archive_rows(&transaction, coordinates, budget.references),
            None => read_snapshot_rows(&transaction, budget.references),
        }
        .map_err(Error::Snapshot)?;

        let mut supporting_length = |input: &FrozenSupportingInput<'_>| {
            let length = supporting_length_at(
                &transaction,
                input.raw,
                &input.expected,
                budget.next_limit()?,
            )
            .map_err(Error::Supporting)?;
            budget.reserve(length)?;
            Ok::<_, Error>(length)
        };
        let subject_length = supporting_length(&request.subjects)?;
        let supporting_lengths = request
            .supporting
            .iter()
            .map(supporting_length)
            .collect::<Result<Vec<_>, _>>()?;
        for row in &rows {
            budget.reserve(row.byte_length)?;
        }
        let lineages = capture_lineages(&transaction, &rows).map_err(Error::Index)?;
        let mut receipts = Vec::with_capacity(request.verification.len());
        for input in request.verification {
            let key = ReceiptKey::new(&input.expected, input.raw).map_err(Error::Verification)?;
            let receipt_length =
                checked_receipt_length_at(&transaction, &key, budget.next_limit()?)
                    .map_err(Error::Verification)?;
            budget.reserve(receipt_length)?;
            let material_digests = material_references(
                &transaction,
                &key,
                Some(budget.references.min(input.material.len())),
            )
            .map_err(Error::Verification)?;
            if !material_digests.iter().eq(&input.material) {
                return Err(Error::Verification(VerificationReceiptError::WrongContext));
            }
            let mut material = Vec::with_capacity(material_digests.len());
            for digest in material_digests {
                let length = material_length_at(&transaction, &key, digest, budget.next_limit()?)
                    .map_err(Error::Verification)?;
                budget.reserve(length)?;
                material.push((digest, length));
            }
            receipts.push((input, key.binding, receipt_length, material));
        }
        check_current_database(store, self.database, &transaction).map_err(Error::Index)?;
        transaction
            .commit()
            .map_err(|error| Error::Index(error.into()))?;

        // Only indexed metadata is read in SQLite. The pin protects the exact
        // captured names while immutable originals are loaded and checked.
        let subjects =
            read_installed_original_named(store, request.subjects.raw.as_digest(), subject_length)
                .map_err(|error| Error::Supporting(SupportingRecordError::Object(error)))?;
        let subject_manifest = request
            .subjects
            .expected
            .matched_subjects(subjects.bytes())
            .map_err(Error::Supporting)?;
        validate_subjects(&request, &subject_manifest)?;
        let mut supporting_payloads = SupportingPayloads::default();
        let mut supporting = request
            .supporting
            .iter()
            .zip(supporting_lengths)
            .map(|(input, length)| {
                let original = load_supporting_original(store, input.raw, &input.expected, length)
                    .map_err(Error::Supporting)?;
                supporting_payloads.retain(&input.expected, &original);
                Ok(original)
            })
            .collect::<Result<Vec<_>, Error>>()?;
        supporting.sort_unstable_by_key(RawEvidenceObject::digest);
        if supporting
            .windows(2)
            .any(|pair| pair[0].digest() == pair[1].digest())
        {
            return Err(Error::ForeignContext);
        }
        let mut evidence = Vec::with_capacity(rows.len());
        for (row, lineage) in rows.into_iter().zip(lineages) {
            let original = read_installed_original_named(store, row.raw, row.byte_length)
                .map_err(Error::Object)?;
            evidence.push(FrozenEvidenceOriginal {
                reference: row.reference(&original),
                lineage,
                original,
            });
        }
        let mut verification = Vec::with_capacity(receipts.len());
        for (input, binding_digest, length, material_lengths) in receipts {
            let receipt = read_installed_original_named(store, input.raw.as_digest(), length)
                .map_err(|error| Error::Verification(VerificationReceiptError::Object(error)))?;
            if !receipt
                .bytes()
                .starts_with(crate::trust::provenance::CHECKED_RECEIPT_HEADER)
            {
                return Err(Error::Verification(VerificationReceiptError::WrongContext));
            }
            let material = material_lengths
                .into_iter()
                .map(|(digest, length)| {
                    read_installed_original_named(store, digest, length).map_err(|error| {
                        Error::Verification(VerificationReceiptError::Object(error))
                    })
                })
                .collect::<Result<Vec<_>, _>>()?;
            verification.push(FrozenVerificationOriginal {
                binding: input.expected.binding.clone(),
                binding_digest,
                verifier: input.expected.verifier,
                receipt,
                material,
            });
        }
        verification.sort_unstable_by_key(|input| (input.receipt.digest(), input.verifier));
        if verification
            .windows(2)
            .any(|pair| pair[0].receipt.digest() == pair[1].receipt.digest())
        {
            return Err(Error::ForeignContext);
        }

        check_current_database(store, self.database, self.connection).map_err(Error::Index)?;
        let mut projection = b"eqm:frozen-index-generation:v1\0".to_vec();
        projection.extend_from_slice(evidence_generation.as_bytes());
        for entry in &evidence {
            for part in [
                entry.lineage.plan().as_str(),
                entry.lineage.campaign().as_str(),
                entry.lineage.run().as_str(),
                entry.lineage.logical_case().as_str(),
                entry.lineage.attempt().as_str(),
            ] {
                projection.extend_from_slice(&(part.len() as u64).to_be_bytes());
                projection.extend_from_slice(part.as_bytes());
            }
        }
        projection.extend_from_slice(subjects.digest().as_digest().as_bytes());
        projection.extend_from_slice(&(supporting.len() as u64).to_be_bytes());
        for original in &supporting {
            projection.extend_from_slice(original.digest().as_digest().as_bytes());
        }
        projection.extend_from_slice(&(verification.len() as u64).to_be_bytes());
        for receipt in &verification {
            projection.extend_from_slice(receipt.receipt.digest().as_digest().as_bytes());
            projection.extend_from_slice(receipt.binding_digest.as_bytes());
            projection.extend_from_slice(receipt.verifier.as_bytes());
            projection.extend_from_slice(&(receipt.material.len() as u64).to_be_bytes());
            for material in &receipt.material {
                projection.extend_from_slice(material.digest().as_digest().as_bytes());
            }
        }
        let mut campaigns = request.campaigns.to_vec();
        campaigns.sort_unstable_by(|left, right| left.coordinate.cmp(&right.coordinate));
        Ok(FrozenEvaluationInputs {
            generation: Sha256Digest::hash_content(&projection),
            identities: request.identities.clone(),
            evaluator: request.evaluator.cloned(),
            campaigns,
            subjects,
            subject_manifest,
            evidence,
            supporting,
            supporting_payloads,
            verification,
            required_verification: request.required_verification.clone(),
            comparisons: request.comparisons.clone(),
            evaluated_at: request.evaluated_at,
        })
    }
}

#[cfg(test)]
mod supporting_payload_tests {
    use super::*;
    use eqm_domain::{ObligationDigest, TrustConfigurationDigest};

    #[test]
    fn both_runtime_versions_require_the_exact_plain_payload_digest_and_target()
    -> Result<(), Box<dyn std::error::Error>> {
        let target = TargetId::new("fixture")?;
        let subject = EvidenceSubject::new(
            "https://example.test/fixture".parse()?,
            Sha256Digest::hash_content(b"repo"),
            EvidenceScopeSubject::Target(target),
            "a".repeat(40).parse()?,
            None,
            None,
            Sha256Digest::hash_content(b"configuration"),
        );
        let digest = Sha256Digest::hash_content(b"runtime identity");
        let binding = VerificationBinding {
            object: VerificationObject::Runtime(digest),
            obligation: ObligationDigest::hash_content(b"obligation"),
            subject: subject.clone(),
            grouped_subjects: None,
            trust_configuration: TrustConfigurationDigest::hash_content(b"trust"),
            evaluated_at: "2026-01-02T00:00:00Z".parse()?,
        };
        let original = RawEvidenceObject::new(b"exact runtime bytes".to_vec())?;
        let alternative = RawEvidenceObject::new(b"exact runtime bytes\n".to_vec())?;
        let exact = Sha256Digest::hash_content(original.bytes());
        for expected in [
            SupportingRecordExpectation::RuntimeV1 {
                subject: &subject,
                digest,
            },
            SupportingRecordExpectation::RuntimeV2 {
                subject: &subject,
                digest,
            },
        ] {
            let mut selected = SupportingPayloads::default();
            assert!(!selected.matches(&binding, exact));
            selected.retain(&expected, &original);
            assert!(selected.matches(&binding, exact));
            assert!(!selected.matches(&binding, original.digest().as_digest()));
            assert!(!selected.matches(&binding, Sha256Digest::hash_content(alternative.bytes())));
            let mut peer = binding.clone();
            peer.subject = EvidenceSubject::new(
                subject.repository().clone(),
                subject.repository_id_digest(),
                EvidenceScopeSubject::Target(TargetId::new("peer")?),
                subject.source_commit().clone(),
                None,
                None,
                subject.target_configuration_digest(),
            );
            assert!(!selected.matches(&peer, exact));
            selected.retain(&expected, &alternative);
            assert!(!selected.matches(&binding, exact));
        }
        Ok(())
    }
}
