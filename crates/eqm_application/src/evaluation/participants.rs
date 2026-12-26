//! Complete participant evaluation over checked admissions and frozen authority.

use super::{
    AdmittedCountConstraintError, CompleteEvidenceDelivery, complete_candidates,
    validate_prepared_count_request,
};
use crate::trust::checked_reference_objects;
use crate::{PreparedObligationIdentities, VerificationReport};
use eqm_domain::{
    DurationMillis, EvidenceKind, EvidenceSubject, LogicalCaseId, TrustConfigurationDigest,
    UtcInstant,
};
use eqm_engine::{
    CampaignPolicy, CampaignSelectionError, CampaignSelectionReport, CampaignSelectionState,
    CompleteCoverageExpectation, CompleteParticipantConformance, ConformanceError, CoverageStatus,
    EvaluationMode, EvidenceOutcome, ExecutableSelectionError, ExecutableSelectionReport,
    FacetEvaluationInput, FacetEvidence, FacetVerification, FreshnessStatus, ManualReviewError,
    ManualReviewReport, ObligationKey, PreciseParticipantFacet, ReferenceExpectation,
    ReferenceObjects, ReferenceSelectionError, ReferenceSelectionReport, SupportingCheck,
    TrustEvaluation, TruthValue, VerificationAssessment, VerificationBinding, VerificationFacts,
    VerificationObject, WaiverCandidate, WaiverContext, WaiverEvaluation, WaiverFacetFacts,
    assess_authorized_campaign, assess_executable_selections, assess_manual_reviews,
    assess_reference_selections_with_release, evaluate_precise_participants,
    evaluate_precise_release_participants, frozen_reference_verification_with_release,
    required_evidence_verification_with_release,
};
use std::collections::{BTreeMap, BTreeSet};
use std::error::Error;
use std::fmt::{self, Display, Formatter};

/// Explicit typed comparisons and supplied non-executable object claims.
#[derive(Debug)]
pub struct AdmittedReferenceInputs<'a> {
    /// Exact typed predicates for the independently selected logical cases.
    pub comparisons: &'a BTreeMap<LogicalCaseId, ReferenceExpectation>,
    /// Supplied object claims, before independent verification.
    pub objects: &'a ReferenceObjects<'a>,
}

/// An explicitly prepared facet request and its actual admitted deliveries.
#[derive(Debug)]
pub struct AdmittedFacetRequest<'a> {
    /// Exact expectations supplied independently of the observed results.
    pub expected: &'a [CompleteCoverageExpectation],
    /// Checked admissions with their explicit lineage and original provenance.
    pub deliveries: &'a [CompleteEvidenceDelivery<'a>],
    /// Independently supplied campaign selection, if available.
    pub campaign: Option<&'a CampaignPolicy>,
    /// Required typed comparisons for referenced evidence kinds.
    pub references: Option<AdmittedReferenceInputs<'a>>,
}

/// Current reports and supporting inputs independently required by protected evaluation.
pub struct AdmittedVerificationInputs<'a> {
    /// Reports from the checked current verification path.
    pub reports: &'a [&'a VerificationReport],
    /// Additional required objects, keyed by their exact prepared coordinate.
    pub additional_required: &'a BTreeMap<ObligationKey, BTreeSet<VerificationBinding>>,
    /// Explicit maximum future skew for admitted observation freshness.
    pub future_skew: Option<DurationMillis>,
}

/// Fail-closed errors while admitting participant inputs.
#[derive(Debug)]
pub enum AdmittedParticipantError {
    /// The coordinate, identity or full frozen set did not match actual preparation.
    Context(AdmittedCountConstraintError),
    /// A delivery, supporting report or campaign did not belong to the frozen inputs.
    FrozenInput,
    /// Exact campaign interpretation failed.
    Campaign(CampaignSelectionError),
    /// Executable outcomes could not be interpreted.
    Executable(ExecutableSelectionError),
    /// Manual review outcomes could not be interpreted.
    Review(ManualReviewError),
    /// Referenced supporting objects could not be interpreted.
    Reference(ReferenceSelectionError),
    /// The complete participant snapshot could not be evaluated.
    Conformance(ConformanceError),
}

impl Display for AdmittedParticipantError {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        write!(f, "admitted participant evaluation failed: {self:?}")
    }
}

impl Error for AdmittedParticipantError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Context(error) => Some(error),
            Self::FrozenInput => None,
            Self::Campaign(error) => Some(error),
            Self::Executable(error) => Some(error),
            Self::Review(error) => Some(error),
            Self::Reference(error) => Some(error),
            Self::Conformance(error) => Some(error),
        }
    }
}

/// Complete selected cohort and the independent campaign-selection audit.
/// Actual immutable deliveries remain available for audit, including rejected
/// and superseded deliveries. This result grants no release authorization.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AdmittedParticipantConformance<'a> {
    conformance: CompleteParticipantConformance,
    campaigns: BTreeMap<ObligationKey, CampaignSelectionReport<'a>>,
    optional_verification: Vec<VerificationAssessment>,
    frozen_generation: Option<eqm_domain::Sha256Digest>,
    unavailable_verification: BTreeMap<ObligationKey, BTreeSet<VerificationBinding>>,
    #[cfg(any(
        all(target_os = "macos", target_arch = "aarch64"),
        all(target_os = "linux", target_arch = "x86_64")
    ))]
    applied_waivers:
        BTreeMap<eqm_domain::ObligationDigest, crate::authority::ProtectedWaiverApproval>,
}

impl<'a> AdmittedParticipantConformance<'a> {
    #[cfg(any(
        all(target_os = "macos", target_arch = "aarch64"),
        all(target_os = "linux", target_arch = "x86_64")
    ))]
    pub(crate) fn into_conformance_and_waivers(
        self,
    ) -> (
        CompleteParticipantConformance,
        BTreeMap<eqm_domain::ObligationDigest, crate::authority::ProtectedWaiverApproval>,
    ) {
        (self.conformance, self.applied_waivers)
    }

    /// Selected participant results and their exact underlying decisions.
    #[must_use]
    pub const fn conformance(&self) -> &CompleteParticipantConformance {
        &self.conformance
    }

    /// Campaign evidence audit for every supplied coordinate.
    #[must_use]
    pub const fn campaigns(&self) -> &BTreeMap<ObligationKey, CampaignSelectionReport<'a>> {
        &self.campaigns
    }

    /// Independently observed verification outside the mandatory input set.
    #[must_use]
    pub fn optional_verification(&self) -> &[VerificationAssessment] {
        &self.optional_verification
    }

    /// Returns the storage generation for a decision over frozen inputs.
    #[must_use]
    pub const fn frozen_generation(&self) -> Option<eqm_domain::Sha256Digest> {
        self.frozen_generation
    }

    /// Returns requirements retained for explicitly unavailable coordinates.
    #[must_use]
    pub const fn unavailable_verification(
        &self,
    ) -> &BTreeMap<ObligationKey, BTreeSet<VerificationBinding>> {
        &self.unavailable_verification
    }
}

enum OutcomeReport<'a> {
    Executable(ExecutableSelectionReport<'a>),
    Review(ManualReviewReport<'a>),
    Reference(ReferenceSelectionReport<'a>),
}

impl<'a> OutcomeReport<'a> {
    fn evidence(&self) -> FacetEvidence<'_, 'a> {
        match self {
            Self::Executable(report) => FacetEvidence::Executable(report),
            Self::Review(report) => FacetEvidence::ManualReview(report),
            Self::Reference(report) => FacetEvidence::Reference(report),
        }
    }
}

struct InterpretedFacet<'a, 'v> {
    context: WaiverContext,
    facts: FacetEvaluationInput,
    campaign: CampaignSelectionReport<'a>,
    outcome: Option<OutcomeReport<'a>>,
    required_verification: BTreeMap<VerificationBinding, Option<&'v VerificationFacts>>,
}

/// Complete checked evaluator inputs with explicit unavailable verification facts.
///
/// This carrier can only be built through preparation. It carries no release
/// authority and can represent failed or unknown observations.
/// ```compile_fail
/// let _: eqm_application::evaluation::PreparedParticipantInputs<'_, '_, '_> =
///     serde_json::from_str(r#"{"complete":true,"verified":true}"#).unwrap();
/// ```
pub struct PreparedParticipantInputs<'p, 'a, 'v> {
    interpreted: InterpretedParticipantInputs<'p, 'a, 'v>,
    generation: eqm_domain::Sha256Digest,
    unavailable_bindings: BTreeMap<ObligationKey, BTreeSet<VerificationBinding>>,
    #[cfg(any(
        all(target_os = "macos", target_arch = "aarch64"),
        all(target_os = "linux", target_arch = "x86_64")
    ))]
    pub(super) frozen: &'p crate::storage::sqlite::FrozenEvaluationInputs,
    #[cfg(any(
        all(target_os = "macos", target_arch = "aarch64"),
        all(target_os = "linux", target_arch = "x86_64")
    ))]
    pub(super) selected_receipts: BTreeMap<&'v VerificationBinding, eqm_domain::RawObjectDigest>,
}

struct InterpretedParticipantInputs<'p, 'a, 'v> {
    authority: &'p PreparedObligationIdentities,
    facets: BTreeMap<ObligationKey, InterpretedFacet<'a, 'v>>,
    evaluated_at: UtcInstant,
    trust_configuration: TrustConfigurationDigest,
    future_skew: Option<DurationMillis>,
    optional_verification: Vec<VerificationAssessment>,
    release_candidate: Option<EvidenceSubject>,
}

#[derive(Clone, Copy)]
struct ParticipantVerificationContext<'a> {
    evaluated_at: UtcInstant,
    configuration: TrustConfigurationDigest,
    release_candidate: Option<&'a EvidenceSubject>,
}

impl PreparedParticipantInputs<'_, '_, '_> {
    #[cfg(any(
        all(target_os = "macos", target_arch = "aarch64"),
        all(target_os = "linux", target_arch = "x86_64")
    ))]
    pub(super) fn release_candidate(&self) -> Option<&EvidenceSubject> {
        self.interpreted.release_candidate.as_ref()
    }

    /// Returns the coherent storage generation used during preparation.
    #[must_use]
    pub const fn generation(&self) -> eqm_domain::Sha256Digest {
        self.generation
    }

    /// Returns the explicit skew limit selected for the evaluation.
    #[must_use]
    pub const fn future_skew(&self) -> Option<DurationMillis> {
        self.interpreted.future_skew
    }

    /// Returns how many required verification bindings lack checked facts.
    #[must_use]
    pub fn unavailable_verification_count(&self) -> usize {
        self.interpreted
            .facets
            .values()
            .flat_map(|facet| facet.required_verification.values())
            .filter(|facts| facts.is_none())
            .count()
            + self
                .unavailable_bindings
                .values()
                .map(BTreeSet::len)
                .sum::<usize>()
    }

    /// Returns the number of required coordinates explicitly supplied as unavailable.
    #[must_use]
    pub fn unavailable_coordinate_count(&self) -> usize {
        self.interpreted.authority.universe().coordinates().len() - self.interpreted.facets.len()
    }

    /// Returns requirements retained for explicitly unavailable coordinates.
    #[must_use]
    pub const fn unavailable_verification_bindings(
        &self,
    ) -> &BTreeMap<ObligationKey, BTreeSet<VerificationBinding>> {
        &self.unavailable_bindings
    }
}

/// Fresh verification reports and the permitted observation clock skew.
#[cfg(any(
    all(target_os = "macos", target_arch = "aarch64"),
    all(target_os = "linux", target_arch = "x86_64")
))]
pub struct FrozenVerificationReports<'v> {
    /// Each checked report and its exact protected request.
    pub reports: &'v [(&'v crate::VerificationRequest<'v>, &'v VerificationReport)],
    /// Explicit maximum skew for admitted observations.
    pub future_skew: Option<DurationMillis>,
}

/// Validates admitted evidence and current reports against one frozen capture.
/// Supply every required coordinate. Use `None` for an unavailable coordinate.
/// A missing verification report remains an explicit unavailable fact.
#[cfg(any(
    all(target_os = "macos", target_arch = "aarch64"),
    all(target_os = "linux", target_arch = "x86_64")
))]
pub fn prepare_frozen_participant_inputs<'p, 'a, 'v>(
    frozen: &'p crate::storage::sqlite::FrozenEvaluationInputs,
    requests: BTreeMap<ObligationKey, Option<AdmittedFacetRequest<'a>>>,
    trust_configuration: TrustConfigurationDigest,
    verification: FrozenVerificationReports<'v>,
) -> Result<PreparedParticipantInputs<'p, 'a, 'v>, AdmittedParticipantError> {
    prepare_frozen_inputs(frozen, requests, trust_configuration, verification, None)
}

/// Prepares a frozen release decision with a separate exact candidate subject.
/// Grouped evidence retains its full scope, while the release record belongs
/// to the candidate and runtime references belong to their respective primary targets.
#[cfg(any(
    all(target_os = "macos", target_arch = "aarch64"),
    all(target_os = "linux", target_arch = "x86_64")
))]
pub fn prepare_frozen_release_participant_inputs<'p, 'a, 'v>(
    frozen: &'p crate::storage::sqlite::FrozenEvaluationInputs,
    requests: BTreeMap<ObligationKey, Option<AdmittedFacetRequest<'a>>>,
    trust_configuration: TrustConfigurationDigest,
    verification: FrozenVerificationReports<'v>,
    candidate: &EvidenceSubject,
) -> Result<PreparedParticipantInputs<'p, 'a, 'v>, AdmittedParticipantError> {
    if &frozen_release_candidate(frozen)? != candidate {
        return Err(AdmittedParticipantError::FrozenInput);
    }
    prepare_frozen_inputs(
        frozen,
        requests,
        trust_configuration,
        verification,
        Some(candidate),
    )
}

#[cfg(any(
    all(target_os = "macos", target_arch = "aarch64"),
    all(target_os = "linux", target_arch = "x86_64")
))]
pub(super) fn frozen_release_candidate(
    frozen: &crate::storage::sqlite::FrozenEvaluationInputs,
) -> Result<EvidenceSubject, AdmittedParticipantError> {
    use AdmittedParticipantError::FrozenInput;
    let identities = frozen.identities();
    let universe = identities.universe();
    if universe.mode() != EvaluationMode::Release || frozen.evaluator().is_none() {
        return Err(FrozenInput);
    }
    let mut records = frozen.supporting().iter().filter_map(|original| {
        let (_, record) = eqm_protocol::ReleaseRecordDto::decode(original.bytes()).ok()?;
        (Some(record.record_digest()) == universe.release_context()).then_some(record)
    });
    let record = records.next().ok_or(FrozenInput)?;
    if records.next().is_some()
        || !universe
            .policy()
            .required_targets()
            .contains(record.target())
        || record.released_at() > frozen.evaluated_at()
    {
        return Err(FrozenInput);
    }
    let configuration = identities
        .frozen_target_configuration(record.target())
        .ok_or(FrozenInput)?;
    release_subject_from_manifest(&record, configuration, frozen.subject_manifest())
}

#[cfg(any(
    all(target_os = "macos", target_arch = "aarch64"),
    all(target_os = "linux", target_arch = "x86_64")
))]
fn release_subject_from_manifest(
    record: &eqm_domain::ReleaseRecord,
    configuration: eqm_domain::TargetConfigurationDigest,
    manifest: &eqm_domain::SubjectManifest,
) -> Result<EvidenceSubject, AdmittedParticipantError> {
    use AdmittedParticipantError::FrozenInput;
    use eqm_domain::{EvidenceScopeSubject, SelectorText, Sha256Digest};

    let build = SelectorText::new(record.build_number().as_str()).map_err(|_| FrozenInput)?;
    let mut repositories = manifest
        .assignments()
        .iter()
        .filter(|assignment| {
            assignment.target_configuration() == Some(configuration)
                && assignment.source_commit() == record.source_commit()
                && assignment.build_id() == Some(&build)
                && assignment.artifact_digest() == Some(record.artifact_digest())
        })
        .map(|assignment| assignment.repository());
    let repository = repositories.next().ok_or(FrozenInput)?;
    if repositories.any(|other| other != repository) {
        return Err(FrozenInput);
    }
    Ok(EvidenceSubject::new(
        repository.clone(),
        Sha256Digest::hash_content(repository.as_str().as_bytes()),
        EvidenceScopeSubject::Target(record.target().clone()),
        record.source_commit().clone(),
        Some(build),
        Some(record.artifact_digest()),
        configuration.as_digest(),
    ))
}

#[cfg(any(
    all(target_os = "macos", target_arch = "aarch64"),
    all(target_os = "linux", target_arch = "x86_64")
))]
pub(crate) fn prepare_frozen_inputs<'p, 'a, 'v>(
    frozen: &'p crate::storage::sqlite::FrozenEvaluationInputs,
    requests: BTreeMap<ObligationKey, Option<AdmittedFacetRequest<'a>>>,
    trust_configuration: TrustConfigurationDigest,
    verification: FrozenVerificationReports<'v>,
    release_candidate: Option<&EvidenceSubject>,
) -> Result<PreparedParticipantInputs<'p, 'a, 'v>, AdmittedParticipantError> {
    use AdmittedParticipantError::FrozenInput;

    let universe = frozen.identities().universe();
    if requests.keys().any(|key| !universe.contains(key)) {
        return Err(AdmittedParticipantError::Conformance(
            ConformanceError::UnexpectedCoordinate,
        ));
    }
    if requests.len() != universe.coordinates().len() {
        return Err(AdmittedParticipantError::Conformance(
            ConformanceError::IncompletePolicyResolution,
        ));
    }
    let available: BTreeMap<_, _> = requests
        .into_iter()
        .filter_map(|(key, request)| request.map(|request| (key, request)))
        .collect();
    let mapping_work = available.values().fold(0_usize, |work, request| {
        work.saturating_add(
            request
                .expected
                .len()
                .saturating_mul(request.deliveries.len().max(1)),
        )
    });
    if verification.reports.len() > frozen.verification().len()
        || mapping_work > eqm_engine::MAX_COMPLETE_COVERAGE_WORK
        || available.values().fold(0_usize, |count, request| {
            count.saturating_add(request.deliveries.len())
        }) > eqm_engine::MAX_CANDIDATE_DELIVERIES
    {
        return Err(FrozenInput);
    }
    let originals: BTreeSet<_> = frozen
        .evidence()
        .iter()
        .map(|entry| {
            (
                entry.reference().raw(),
                entry.reference().semantic(),
                entry.lineage(),
            )
        })
        .collect();
    let mut by_source = BTreeMap::<_, BTreeSet<_>>::new();
    for entry in frozen.evidence() {
        let original = eqm_protocol::CheckedEvidenceResultV2::from_bytes(entry.original().bytes())
            .map_err(|_| FrozenInput)?;
        let record = original.record();
        let target = eqm_domain::TargetId::new(record.target.as_str()).map_err(|_| FrozenInput)?;
        let specification: eqm_domain::Sha256Digest = record
            .evidence_spec_digest
            .parse()
            .map_err(|_| FrozenInput)?;
        by_source
            .entry((
                target,
                entry.lineage().plan().clone(),
                entry.lineage().campaign().clone(),
                specification,
            ))
            .or_default()
            .insert((
                entry.reference().raw(),
                entry.reference().semantic(),
                entry.lineage(),
            ));
    }
    let campaigns: BTreeMap<_, _> = frozen
        .campaigns()
        .iter()
        .map(|campaign| (&campaign.coordinate, campaign))
        .collect();
    for (coordinate, request) in &available {
        let delivered: BTreeSet<_> = request
            .deliveries
            .iter()
            .map(|delivery| {
                let admitted = delivery.delivery.admitted;
                (
                    admitted.raw_identity(),
                    admitted.semantic_identity().as_digest(),
                    admitted.lineage(),
                )
            })
            .collect();
        if campaigns.get(coordinate).copied() != request.campaign
            || request.expected.iter().any(|expected| {
                let source = expected.selection.source();
                !frozen.matches_subjects(&expected.structural.subject, expected.subjects.as_ref())
                    || by_source
                        .get(&(
                            expected.structural.target.clone(),
                            source.plan.clone(),
                            source.campaign.clone(),
                            source.specification_digest.as_digest(),
                        ))
                        .is_some_and(|captured| {
                            let mapped: BTreeSet<_> = request
                                .deliveries
                                .iter()
                                .filter(|delivery| {
                                    delivery.coordinate == Some(&expected.coordinate)
                                        && delivery.identity == Some(expected.identity)
                                        && delivery.subjects == expected.subjects.as_ref()
                                        && delivery.delivery.evidence_spec_id
                                            == &expected.structural.evidence_spec_id
                                })
                                .map(|delivery| {
                                    let admitted = delivery.delivery.admitted;
                                    (
                                        admitted.raw_identity(),
                                        admitted.semantic_identity().as_digest(),
                                        admitted.lineage(),
                                    )
                                })
                                .collect();
                            !captured.is_subset(&mapped)
                        })
            })
            || !delivered.is_subset(&originals)
            || request.references.as_ref().is_some_and(|references| {
                frozen.comparisons().get(coordinate).map_or_else(
                    || !references.comparisons.is_empty(),
                    |expected| expected != references.comparisons,
                )
            })
        {
            return Err(FrozenInput);
        }
    }
    let mut selected_receipts = BTreeMap::new();
    let mut reports = Vec::with_capacity(verification.reports.len());
    for &(request, report) in verification.reports {
        let binding = request.binding();
        if binding.evaluated_at != frozen.evaluated_at()
            || binding.trust_configuration != trust_configuration
            || Some(report.evaluator_receipt()) != frozen.identities().evaluator_receipt()
        {
            return Err(FrozenInput);
        }
        let canonical =
            crate::trust::provenance::receipt_bytes(request, report).map_err(|_| FrozenInput)?;
        let retained = frozen
            .verification()
            .iter()
            .find(|retained| {
                retained.binding() == binding && retained.receipt().bytes() == canonical.as_slice()
            })
            .ok_or(FrozenInput)?;
        if selected_receipts
            .insert(binding, retained.receipt().digest())
            .is_some()
        {
            return Err(FrozenInput);
        }
        // Preserve the selected receipt in the audit. Only a report over the
        // exact supporting payload selected for this release can affect it.
        if release_candidate.is_none()
            || frozen.matches_supporting_payload(binding, report.payload_digest())
        {
            reports.push(report);
        }
    }
    let (required, unavailable_bindings) = frozen
        .required_verification()
        .iter()
        .map(|(key, bindings)| (key.clone(), bindings.clone()))
        .partition::<BTreeMap<_, _>, _>(|(key, _)| available.contains_key(key));
    prepare_participant_inputs(
        frozen.identities(),
        available,
        ParticipantVerificationContext {
            evaluated_at: frozen.evaluated_at(),
            configuration: trust_configuration,
            release_candidate,
        },
        &reports,
        &required,
        verification.future_skew,
    )
    .map(|interpreted| PreparedParticipantInputs {
        interpreted,
        generation: frozen.generation(),
        unavailable_bindings,
        frozen,
        selected_receipts,
    })
}

fn interpret_facet<'a, 'v>(
    prepared: &PreparedObligationIdentities,
    key: &ObligationKey,
    request: AdmittedFacetRequest<'a>,
    verification: ParticipantVerificationContext<'_>,
    additional: Option<&BTreeSet<VerificationBinding>>,
    reports: &BTreeMap<&'v VerificationBinding, Option<&'v VerificationReport>>,
) -> Result<InterpretedFacet<'a, 'v>, AdmittedParticipantError> {
    let ParticipantVerificationContext {
        evaluated_at,
        configuration: trust_configuration,
        release_candidate,
    } = verification;
    validate_prepared_count_request(prepared, request.expected, request.deliveries.len())
        .map_err(AdmittedParticipantError::Context)?;
    let first = &request.expected[0];
    if &first.coordinate != key
        || request
            .expected
            .iter()
            .any(|expected| !prepared.matches_coverage_components(expected))
    {
        return Err(AdmittedParticipantError::Context(
            AdmittedCountConstraintError::FrozenContext,
        ));
    }
    let universe = prepared.universe();
    let candidates = complete_candidates(request.deliveries);
    let campaign =
        assess_authorized_campaign(universe, request.expected, request.campaign, &candidates)
            .map_err(AdmittedParticipantError::Campaign)?;
    let mut required_verification = campaign.history().map_or_else(
        || {
            frozen_reference_verification_with_release(
                request.expected,
                trust_configuration,
                evaluated_at,
                release_candidate,
            )
        },
        |history| {
            required_evidence_verification_with_release(
                history,
                trust_configuration,
                evaluated_at,
                release_candidate,
            )
        },
    );
    if let Some(additional) = additional {
        for binding in additional {
            let projected_reference = release_candidate.is_some()
                && matches!(
                    binding.object,
                    VerificationObject::Release(_) | VerificationObject::Runtime(_)
                )
                && required_verification.contains(binding);
            if binding.obligation != first.identity
                || binding.trust_configuration != trust_configuration
                || binding.evaluated_at != evaluated_at
                || !(projected_reference
                    || request.expected.iter().any(|expected| {
                        binding.subject == expected.structural.subject
                            && binding.grouped_subjects.as_deref() == expected.subjects.as_ref()
                    }))
            {
                return Err(AdmittedParticipantError::Context(
                    AdmittedCountConstraintError::FrozenContext,
                ));
            }
            required_verification.insert(binding.clone());
        }
    }
    let outcome = if matches!(campaign.state(), CampaignSelectionState::Selected(_)) {
        match first.selection.kind() {
            EvidenceKind::Test | EvidenceKind::Snapshot | EvidenceKind::StructuralCheck => Some(
                assess_executable_selections(universe, request.expected, &candidates)
                    .map(OutcomeReport::Executable)
                    .map_err(AdmittedParticipantError::Executable)?,
            ),
            EvidenceKind::ManualReview => Some(
                assess_manual_reviews(universe, request.expected, &candidates)
                    .map(OutcomeReport::Review)
                    .map_err(AdmittedParticipantError::Review)?,
            ),
            EvidenceKind::StaticInventory
            | EvidenceKind::RuntimeSnapshot
            | EvidenceKind::ReleaseRecord => request
                .references
                .map(|references| {
                    let objects = checked_reference_objects(
                        references.objects,
                        &required_verification,
                        prepared.evaluator_receipt(),
                        reports,
                    );
                    assess_reference_selections_with_release(
                        universe,
                        request.expected,
                        &candidates,
                        references.comparisons,
                        &objects,
                        evaluated_at,
                        release_candidate,
                    )
                    .map(OutcomeReport::Reference)
                    .map_err(AdmittedParticipantError::Reference)
                })
                .transpose()?,
        }
    } else {
        None
    };
    let context = WaiverContext {
        coordinate: key.clone(),
        identity: first.identity,
        subject: first.structural.subject.clone(),
        target: first.structural.target.clone(),
        subjects: first.subjects.clone(),
    };
    let facts = FacetEvaluationInput {
        applicability: TruthValue::True,
        context_valid: true,
        coverage: campaign
            .history()
            .map_or(CoverageStatus::Unknown, |history| {
                history.constraints().observations().status()
            }),
        outcome: EvidenceOutcome::Unknown,
        // The engine checks matched observations against the explicit clock
        // and policy age limit. An empty history cannot seed that check.
        freshness: if campaign.history().is_some_and(|history| {
            history
                .histories()
                .values()
                .any(|case| case.attempts().values().any(|attempt| !attempt.is_empty()))
        }) {
            FreshnessStatus::Fresh
        } else {
            FreshnessStatus::Unknown
        },
        trust: TrustEvaluation::Unknown,
        structure: SupportingCheck::NotRequired,
        exposure: SupportingCheck::NotRequired,
        release: SupportingCheck::NotRequired,
        waiver: WaiverEvaluation::NotApplied(BTreeMap::new()),
    };
    let evidence_originals =
        request
            .deliveries
            .iter()
            .fold(BTreeMap::new(), |mut originals, delivery| {
                let admitted = delivery.delivery.admitted;
                originals
                    .entry(admitted.semantic_identity())
                    .or_insert_with(BTreeSet::new)
                    .insert(admitted.raw_identity());
                originals
            });
    Ok(InterpretedFacet {
        context,
        facts,
        campaign,
        outcome,
        required_verification: required_verification
            .into_iter()
            .map(|binding| {
                let checked = reports
                    .get(&binding)
                    .and_then(|report| *report)
                    .filter(|report| {
                        Some(report.evaluator_receipt()) == prepared.evaluator_receipt()
                    })
                    .filter(|report| match binding.object {
                        VerificationObject::Evidence(id) => {
                            report.raw_evidence().is_some_and(|raw| {
                                evidence_originals.get(&id).is_some_and(|originals| {
                                    originals.len() == 1 && originals.contains(&raw)
                                })
                            })
                        }
                        _ => report.has_bound_original(),
                    })
                    .map(VerificationReport::facts);
                (binding, checked)
            })
            .collect(),
    })
}

/// Evaluate the complete selected cohort through actual opaque admissions.
/// This lane keeps verification unresolved when no current reports are supplied.
pub fn evaluate_admitted_participant_conformance<'a>(
    prepared: &PreparedObligationIdentities,
    requests: BTreeMap<ObligationKey, AdmittedFacetRequest<'a>>,
    evaluated_at: UtcInstant,
    trust_configuration: TrustConfigurationDigest,
) -> Result<AdmittedParticipantConformance<'a>, AdmittedParticipantError> {
    evaluate_admitted_participant_conformance_with_verification(
        prepared,
        requests,
        evaluated_at,
        trust_configuration,
        AdmittedVerificationInputs {
            reports: &[],
            additional_required: &BTreeMap::new(),
            future_skew: None,
        },
    )
}

/// Evaluates independently required inputs with their exact current reports.
pub fn evaluate_admitted_participant_conformance_with_verification<'a>(
    prepared: &PreparedObligationIdentities,
    requests: BTreeMap<ObligationKey, AdmittedFacetRequest<'a>>,
    evaluated_at: UtcInstant,
    trust_configuration: TrustConfigurationDigest,
    verification: AdmittedVerificationInputs<'_>,
) -> Result<AdmittedParticipantConformance<'a>, AdmittedParticipantError> {
    evaluate_checked_participant_inputs(prepare_participant_inputs(
        prepared,
        requests,
        ParticipantVerificationContext {
            evaluated_at,
            configuration: trust_configuration,
            release_candidate: None,
        },
        verification.reports,
        verification.additional_required,
        verification.future_skew,
    )?)
}

/// Runs the reference evaluator over complete checked input accounting.
///
/// This operation consumes prepared data and an already captured instant.
/// It performs no acquisition, verification dispatch, or storage access.
/// ```compile_fail
/// fn evaluate_with_executor(
///     prepared: eqm_application::evaluation::PreparedParticipantInputs<'_, '_, '_>,
///     capabilities: &eqm_application::Capabilities<'_>,
/// ) {
///     let _ = eqm_application::evaluate_frozen_participant_conformance(prepared, capabilities);
/// }
/// ```
pub fn evaluate_frozen_participant_conformance<'a>(
    prepared: PreparedParticipantInputs<'_, 'a, '_>,
) -> Result<AdmittedParticipantConformance<'a>, AdmittedParticipantError> {
    let PreparedParticipantInputs {
        interpreted,
        generation,
        unavailable_bindings,
        ..
    } = prepared;
    let mut decision = evaluate_checked_participant_inputs(interpreted)?;
    decision.frozen_generation = Some(generation);
    decision.unavailable_verification = unavailable_bindings;
    Ok(decision)
}

fn prepare_participant_inputs<'p, 'a, 'v>(
    prepared: &'p PreparedObligationIdentities,
    requests: BTreeMap<ObligationKey, AdmittedFacetRequest<'a>>,
    verification: ParticipantVerificationContext<'_>,
    reports: &[&'v VerificationReport],
    additional_required: &BTreeMap<ObligationKey, BTreeSet<VerificationBinding>>,
    future_skew: Option<DurationMillis>,
) -> Result<InterpretedParticipantInputs<'p, 'a, 'v>, AdmittedParticipantError> {
    let ParticipantVerificationContext {
        evaluated_at,
        configuration: trust_configuration,
        release_candidate,
    } = verification;
    let universe = prepared.universe();
    if universe.mode() != EvaluationMode::Development
        && (prepared.evaluator_receipt().is_none()
            || prepared.trust_configuration() != Some(trust_configuration))
    {
        return Err(AdmittedParticipantError::Conformance(
            ConformanceError::ForeignEvaluationContext,
        ));
    }
    if requests.keys().any(|key| !universe.contains(key)) {
        return Err(AdmittedParticipantError::Conformance(
            ConformanceError::UnexpectedCoordinate,
        ));
    }
    if additional_required
        .keys()
        .any(|key| !requests.contains_key(key))
    {
        return Err(AdmittedParticipantError::Context(
            AdmittedCountConstraintError::FrozenContext,
        ));
    }
    let mut by_binding = BTreeMap::new();
    for &report in reports {
        by_binding
            .entry(report.assessment().binding())
            .and_modify(|slot| *slot = None)
            .or_insert(Some(report));
    }
    let facets = requests
        .into_iter()
        .map(|(key, request)| {
            let facet = interpret_facet(
                prepared,
                &key,
                request,
                verification,
                additional_required.get(&key),
                &by_binding,
            )?;
            Ok((key, facet))
        })
        .collect::<Result<BTreeMap<_, _>, _>>()?;
    let required: BTreeSet<_> = facets
        .values()
        .flat_map(|facet| facet.required_verification.keys())
        .collect();
    let optional_verification = reports
        .iter()
        .map(|report| report.assessment())
        .filter(|assessment| !required.contains(assessment.binding()))
        .cloned()
        .collect();
    Ok(InterpretedParticipantInputs {
        authority: prepared,
        facets,
        evaluated_at,
        trust_configuration,
        future_skew,
        optional_verification,
        release_candidate: release_candidate.cloned(),
    })
}

fn evaluate_checked_participant_inputs<'a>(
    inputs: InterpretedParticipantInputs<'_, 'a, '_>,
) -> Result<AdmittedParticipantConformance<'a>, AdmittedParticipantError> {
    let InterpretedParticipantInputs {
        authority: prepared,
        facets: interpreted,
        evaluated_at,
        trust_configuration,
        future_skew,
        optional_verification,
        release_candidate,
    } = inputs;
    let approvals: BTreeMap<_, Vec<_>> = interpreted
        .iter()
        .map(|(key, facet)| {
            (
                key,
                prepared.approved_waiver_grants(&facet.context, evaluated_at),
            )
        })
        .collect();
    let waiver_candidates: BTreeMap<_, Vec<_>> = approvals
        .iter()
        .map(|(&key, grants)| {
            (
                key,
                grants
                    .iter()
                    .map(|(_, approval)| WaiverCandidate {
                        waiver: approval.waiver,
                        approval: Some(approval),
                    })
                    .collect(),
            )
        })
        .collect();
    let facets = interpreted
        .iter()
        .map(|(key, prepared)| {
            (
                key.clone(),
                PreciseParticipantFacet {
                    facts: WaiverFacetFacts {
                        context: &prepared.context,
                        input: &prepared.facts,
                    },
                    expected: &prepared.context,
                    controls: None,
                    waivers: waiver_candidates.get(key).map_or(&[], Vec::as_slice),
                    evidence: prepared.outcome.as_ref().map(OutcomeReport::evidence),
                    campaign: Some(&prepared.campaign),
                    verification: FacetVerification {
                        configuration: trust_configuration,
                        evaluated_at,
                        future_skew,
                        inputs: &prepared.required_verification,
                    },
                },
            )
        })
        .collect();
    let conformance = match &release_candidate {
        Some(candidate) => evaluate_precise_release_participants(
            prepared.universe(),
            evaluated_at,
            trust_configuration,
            facets,
            candidate,
        ),
        None => evaluate_precise_participants(
            prepared.universe(),
            evaluated_at,
            trust_configuration,
            facets,
        ),
    }
    .map_err(AdmittedParticipantError::Conformance)?;
    #[cfg(any(
        all(target_os = "macos", target_arch = "aarch64"),
        all(target_os = "linux", target_arch = "x86_64")
    ))]
    let applied_waivers = conformance
        .resolution()
        .decisions()
        .iter()
        .filter_map(|(key, decision)| {
            let applied = crate::query::contributing_waiver(decision)?;
            let mut matching = approvals
                .get(key)?
                .iter()
                .filter(|(_, approval)| approval.waiver.id() == applied);
            let (grant, approval) = matching.next()?;
            matching
                .next()
                .is_none()
                .then(|| (approval.context.identity, (**grant).clone()))
        })
        .collect();
    let campaigns = interpreted
        .into_iter()
        .map(|(key, prepared)| (key, prepared.campaign))
        .collect();
    Ok(AdmittedParticipantConformance {
        conformance,
        campaigns,
        optional_verification,
        frozen_generation: None,
        unavailable_verification: BTreeMap::new(),
        #[cfg(any(
            all(target_os = "macos", target_arch = "aarch64"),
            all(target_os = "linux", target_arch = "x86_64")
        ))]
        applied_waivers,
    })
}
