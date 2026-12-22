//! Explainable facet decisions over canonical evaluator inputs.

use super::{
    FacetEvaluationInput, FacetStatus, SupportingCheck, TrustEvaluation, provisional_facet_status,
};
use crate::{
    CampaignRetryCase, CampaignRetryReason, CampaignRetryReport, CompleteCoverageExpectation,
    CompleteCoverageMismatch, CoverageExpectation, CoverageStatus, EvidenceOutcome,
    ExecutableSelectionReason, ExecutableSelectionReport, FacetWaiverReport, FreshnessLimits,
    FreshnessStatus, ManualReviewReason, ManualReviewReport, ObservationAge, ReferenceComparison,
    ReferenceSelectionReport, ScopeSubject, TruthValue, VerificationAssessment,
    VerificationBinding, VerificationFacts, VerificationObject, VerificationStatus,
    WaiverCandidate, WaiverContext, WaiverEvaluation, WaiverFacetFacts, WaiverRequest,
    assess_independent_verification, classify_observation_age, validate_logical_count_context,
    waivers::evaluate_facet_waivers_in_context,
};
use eqm_domain::{
    DurationMillis, EvidenceLineage, EvidencePayload, EvidenceScopeSubject, EvidenceSubject,
    ExpectedSelectionSource, PositiveCount, SemanticEvidenceDigest, Sha256Digest, TargetId,
    TrustConfigurationDigest, UtcInstant, WaiverId,
};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

/// One contributing facet reason, retained even below summary precedence.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum FacetReason {
    /// Applicability is false or unresolved.
    Applicability(TruthValue),
    /// Evaluation scope, subject or input context is incompatible.
    Context,
    /// Evidence coverage is incomplete or unknown.
    Coverage(CoverageStatus),
    /// Evidence outcome blocks satisfaction.
    Outcome(EvidenceOutcome),
    /// Freshness blocks satisfaction.
    Freshness(FreshnessStatus),
    /// Effective independently assessed trust blocks satisfaction.
    Trust(TrustEvaluation),
    /// The structural supporting check blocks satisfaction.
    Structure(SupportingCheck),
    /// The exposure supporting check blocks satisfaction.
    Exposure(SupportingCheck),
    /// The release supporting check blocks satisfaction.
    Release(SupportingCheck),
    /// No typed selection evaluation was supplied.
    MissingSelectionEvaluation,
    /// Immutable campaign history cause.
    Retry(CampaignRetryReason),
    /// Executable selection cause.
    Executable(ExecutableSelectionReason),
    /// Manual review cause.
    Review(ManualReviewReason),
    /// A supporting-object comparison for an exact logical case.
    Reference(CampaignRetryCase, ReferenceComparison),
    /// Distinct matched reference units were below the frozen minimum.
    ReferenceCount {
        /// Distinct matched units.
        matched: usize,
        /// Composed policy and specification minimum.
        minimum: PositiveCount,
    },
    /// Supplied reference evaluation or waiver date conflicts with the captured clock.
    EvaluationTime,
    /// An assertion rejected from a particular frozen source.
    RejectedEvidence(
        ExpectedSelectionSource,
        Sha256Digest,
        BTreeSet<CompleteCoverageMismatch>,
    ),
    /// A bare waiver claim was supplied to this decision.
    UnboundWaiver(WaiverId),
}

/// Complete pure facet decision. The summary is a projection of the canonical
/// precedence and does not hide lower-priority causes.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FacetDecision {
    status: FacetStatus,
    provisional: FacetStatus,
    reasons: Vec<FacetReason>,
    verification: Vec<VerificationAssessment>,
    waiver: Option<FacetWaiverReport>,
    selection: Option<Box<FacetSelection>>,
}

/// Exact frozen selections interpreted by a context-bound typed facet decision.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FacetSelection {
    context: WaiverContext,
    expectations: BTreeMap<ExpectedSelectionSource, CoverageExpectation>,
    observed: BTreeMap<ExpectedSelectionSource, BTreeSet<SemanticEvidenceDigest>>,
    attempts: BTreeMap<(EvidenceSubject, EvidenceLineage), BTreeSet<SemanticEvidenceDigest>>,
    campaign_selected: bool,
}

impl FacetSelection {
    /// Prepared obligation identity and exact primary and grouped subjects.
    #[must_use]
    pub const fn context(&self) -> &WaiverContext {
        &self.context
    }

    /// Frozen sources and their independently expected structural components.
    #[must_use]
    pub const fn expectations(&self) -> &BTreeMap<ExpectedSelectionSource, CoverageExpectation> {
        &self.expectations
    }

    /// Frozen sources with at least one eligible assertion. The decision's
    /// separate status still accounts for coverage, counts, outcome and trust.
    #[must_use]
    pub const fn observed(
        &self,
    ) -> &BTreeMap<ExpectedSelectionSource, BTreeSet<SemanticEvidenceDigest>> {
        &self.observed
    }

    /// The exact interpreted history belonged to the independently selected campaign.
    #[must_use]
    pub const fn campaign_selected(&self) -> bool {
        self.campaign_selected
    }

    /// Semantic assertions per exact immutable attempt, including conflicts.
    #[must_use]
    pub const fn attempts(
        &self,
    ) -> &BTreeMap<(EvidenceSubject, EvidenceLineage), BTreeSet<SemanticEvidenceDigest>> {
        &self.attempts
    }
}

impl FacetDecision {
    pub(super) fn mark_selected_campaign(&mut self) {
        if let Some(selection) = self.selection.as_mut() {
            selection.campaign_selected = true;
        }
    }

    /// Final summary state.
    #[must_use]
    pub const fn status(&self) -> FacetStatus {
        self.status
    }
    /// Canonical summary before considering waivers.
    #[must_use]
    pub const fn provisional(&self) -> FacetStatus {
        self.provisional
    }
    /// Deterministically ordered contributing reasons.
    #[must_use]
    pub fn reasons(&self) -> &[FacetReason] {
        &self.reasons
    }
    /// Full per-object independent-check assessments, including any missing dimensions.
    #[must_use]
    pub fn verification(&self) -> &[VerificationAssessment] {
        &self.verification
    }
    /// Exact contributing, competing and rejected waiver audit, when evaluated.
    #[must_use]
    pub const fn waiver(&self) -> Option<&FacetWaiverReport> {
        self.waiver.as_ref()
    }

    /// Exact typed selection provenance, when both contexts were validated.
    #[must_use]
    pub fn selection(&self) -> Option<&FacetSelection> {
        self.selection.as_deref()
    }
}

fn facet_reasons(input: &FacetEvaluationInput) -> Vec<FacetReason> {
    let mut reasons = Vec::new();
    if input.applicability != TruthValue::True {
        reasons.push(FacetReason::Applicability(input.applicability));
    }
    if !input.context_valid {
        reasons.push(FacetReason::Context);
    }
    if input.coverage != CoverageStatus::Covered {
        reasons.push(FacetReason::Coverage(input.coverage));
    }
    if input.outcome != EvidenceOutcome::Satisfied {
        reasons.push(FacetReason::Outcome(input.outcome));
    }
    if input.freshness != FreshnessStatus::Fresh {
        reasons.push(FacetReason::Freshness(input.freshness));
    }
    if input.trust != TrustEvaluation::Sufficient {
        reasons.push(FacetReason::Trust(input.trust));
    }
    for (check, reason) in [
        (input.structure, FacetReason::Structure(input.structure)),
        (input.exposure, FacetReason::Exposure(input.exposure)),
        (input.release, FacetReason::Release(input.release)),
    ] {
        if !matches!(
            check,
            SupportingCheck::Passed | SupportingCheck::NotRequired
        ) {
            reasons.push(reason);
        }
    }
    if let WaiverEvaluation::Waived(id) = &input.waiver {
        reasons.push(FacetReason::UnboundWaiver(id.clone()));
    }
    reasons
}

/// Canonical structured decision over already prepared facet axes.
/// Precise waiver application and per-record verification use the richer entry point.
#[must_use]
pub fn evaluate_facet_decision(input: &FacetEvaluationInput) -> FacetDecision {
    let provisional = provisional_facet_status(input, input.context_valid);
    FacetDecision {
        status: provisional,
        provisional,
        reasons: facet_reasons(input),
        verification: Vec::new(),
        waiver: None,
        selection: None,
    }
}

/// Typed claim interpretation from the owning selection evaluator.
#[derive(Clone, Copy, Debug)]
pub enum FacetEvidence<'report, 'input> {
    /// Complete executable selection.
    Executable(&'report ExecutableSelectionReport<'input>),
    /// Complete manual review selection.
    ManualReview(&'report ManualReviewReport<'input>),
    /// Complete referenced inventory, runtime or release selection.
    Reference(&'report ReferenceSelectionReport<'input>),
}

impl<'input> FacetEvidence<'_, 'input> {
    pub(super) fn history(&self) -> &CampaignRetryReport<'input> {
        match self {
            Self::Executable(report) => report.history(),
            Self::ManualReview(report) => report.history(),
            Self::Reference(report) => report.history(),
        }
    }

    fn outcome(&self) -> EvidenceOutcome {
        match self {
            Self::Executable(report) => report.outcome(),
            Self::ManualReview(report)
                if report
                    .reasons()
                    .contains(&ManualReviewReason::DistinctAuthorizedPrincipalsRequired)
                    && report.outcome() == EvidenceOutcome::Satisfied =>
            {
                EvidenceOutcome::Unknown
            }
            Self::ManualReview(report) => report.outcome(),
            Self::Reference(report) => report.outcome(),
        }
    }

    fn collect_reasons(&self, reasons: &mut Vec<FacetReason>) {
        let history = self.history();
        reasons.extend(history.reasons().iter().cloned().map(FacetReason::Retry));
        for (source, report) in history.constraints().observations().matching() {
            reasons.extend(report.rejected().iter().map(|(id, causes)| {
                FacetReason::RejectedEvidence(source.clone(), *id, causes.clone())
            }));
        }
        match self {
            Self::Executable(report) => {
                reasons.extend(
                    report
                        .reasons()
                        .iter()
                        .cloned()
                        .map(FacetReason::Executable),
                );
            }
            Self::ManualReview(report) => {
                reasons.extend(report.reasons().iter().cloned().map(FacetReason::Review));
            }
            Self::Reference(report) => {
                let minimum = history.constraints().effective_minimum();
                let matched = report.matched_units();
                if (matched as u64) < minimum.get() {
                    reasons.push(FacetReason::ReferenceCount { matched, minimum });
                }
                for (case, comparisons) in report.comparisons() {
                    reasons.extend(
                        comparisons
                            .iter()
                            .map(|comparison| FacetReason::Reference(case.clone(), *comparison)),
                    );
                }
            }
        }
    }
}

/// Expected verification context and independently supplied check results.
#[derive(Clone, Copy, Debug)]
pub struct FacetVerification<'a> {
    /// Exact protected trust configuration.
    pub configuration: TrustConfigurationDigest,
    /// Captured evaluation instant for every mandatory object.
    pub evaluated_at: UtcInstant,
    /// Explicit maximum future skew. Absence leaves freshness unresolved.
    pub future_skew: Option<DurationMillis>,
    /// Exact supplied and additionally required inputs. An absent value is
    /// explicitly unresolved. Matched assertions and their supporting objects
    /// are required regardless of membership in this map.
    pub inputs: &'a BTreeMap<VerificationBinding, Option<&'a VerificationFacts>>,
}

fn matched_records<'a>(
    history: &'a CampaignRetryReport<'a>,
) -> impl Iterator<
    Item = (
        eqm_domain::SemanticEvidenceDigest,
        &'a eqm_domain::EvidenceResult,
    ),
> + 'a {
    history.histories().values().flat_map(|case| {
        case.attempts()
            .values()
            .flat_map(|attempt| attempt.iter().map(|(id, result)| (*id, *result)))
    })
}

fn bind_freshness(
    input: FreshnessStatus,
    history: &CampaignRetryReport<'_>,
    verification: FacetVerification<'_>,
    maximum_age: DurationMillis,
) -> FreshnessStatus {
    let Some(future_skew) = verification.future_skew else {
        return FreshnessStatus::Unknown;
    };
    if input == FreshnessStatus::Unknown {
        return input;
    }
    let limits = FreshnessLimits {
        maximum_age,
        future_skew,
    };
    if classify_observation_age(verification.evaluated_at, verification.evaluated_at, limits)
        == ObservationAge::UnsupportedInstant
    {
        return FreshnessStatus::Unknown;
    }
    let mut status = input;
    for (_, result) in matched_records(history) {
        match classify_observation_age(result.observed_at(), verification.evaluated_at, limits) {
            ObservationAge::WithinLimits => {}
            ObservationAge::TooOld => status = FreshnessStatus::Stale,
            ObservationAge::TooFarInFuture | ObservationAge::UnsupportedInstant => {
                return FreshnessStatus::Unknown;
            }
        }
    }
    status
}

/// Independent verification bindings named by the frozen supporting references.
/// These remain mandatory even when no matching assertion or outcome report exists.
#[must_use]
pub fn frozen_reference_verification(
    expectations: &[CompleteCoverageExpectation],
    configuration: TrustConfigurationDigest,
    evaluated_at: UtcInstant,
) -> BTreeSet<VerificationBinding> {
    frozen_reference_verification_with_release(expectations, configuration, evaluated_at, None)
}

/// Derives mandatory references, projecting grouped release support onto its
/// exact target originals while retaining the full group on every binding.
#[must_use]
pub fn frozen_reference_verification_with_release(
    expectations: &[CompleteCoverageExpectation],
    configuration: TrustConfigurationDigest,
    evaluated_at: UtcInstant,
    release_candidate: Option<&EvidenceSubject>,
) -> BTreeSet<VerificationBinding> {
    expectations
        .iter()
        .flat_map(|expected| {
            let grouped_subjects = expected.subjects.clone().map(Arc::new);
            [
                expected
                    .structural
                    .runtime_facts_digest
                    .map(VerificationObject::Runtime),
                expected
                    .structural
                    .release_record_digest
                    .map(VerificationObject::Release),
            ]
            .into_iter()
            .flatten()
            .map(move |object| {
                let subject = supporting_subject(
                    &object,
                    &expected.coordinate,
                    &expected.structural.subject,
                    &expected.structural.target,
                    grouped_subjects.is_some(),
                    release_candidate,
                );
                VerificationBinding {
                    object,
                    obligation: expected.identity,
                    subject,
                    grouped_subjects: grouped_subjects.clone(),
                    trust_configuration: configuration,
                    evaluated_at,
                }
            })
        })
        .collect()
}

/// Verification required by matched assertions and their frozen or actual
/// supporting references. This is independent of payload comparison availability.
#[must_use]
pub fn required_evidence_verification(
    history: &CampaignRetryReport<'_>,
    configuration: TrustConfigurationDigest,
    evaluated_at: UtcInstant,
) -> BTreeSet<VerificationBinding> {
    required_evidence_verification_with_release(history, configuration, evaluated_at, None)
}

/// Derives required evidence and supporting checks for a checked release candidate.
/// Evidence and inventory bindings keep their original subject.
#[must_use]
pub fn required_evidence_verification_with_release(
    history: &CampaignRetryReport<'_>,
    configuration: TrustConfigurationDigest,
    evaluated_at: UtcInstant,
    release_candidate: Option<&EvidenceSubject>,
) -> BTreeSet<VerificationBinding> {
    let mut required = frozen_reference_verification_with_release(
        history.expectations(),
        configuration,
        evaluated_at,
        release_candidate,
    );
    let grouped_subjects = history
        .expectations()
        .first()
        .and_then(|expected| expected.subjects.clone())
        .map(Arc::new);
    let observations = history.constraints().observations();
    for (id, result) in matched_records(history) {
        let binding = |object| {
            let subject = supporting_subject(
                &object,
                observations.coordinate(),
                result.subject(),
                result.target(),
                grouped_subjects.is_some(),
                release_candidate,
            );
            VerificationBinding {
                object,
                obligation: observations.identity(),
                subject,
                grouped_subjects: grouped_subjects.clone(),
                trust_configuration: configuration,
                evaluated_at,
            }
        };
        required.insert(binding(VerificationObject::Evidence(id)));
        if let Some(digest) = result.runtime_facts_digest() {
            required.insert(binding(VerificationObject::Runtime(digest)));
        }
        if let Some(digest) = result.release_record_digest() {
            required.insert(binding(VerificationObject::Release(digest)));
        }
        if let EvidencePayload::StaticInventory {
            inventory_digest, ..
        } = result.payload()
        {
            required.insert(binding(VerificationObject::Inventory(*inventory_digest)));
        }
    }
    required
}

pub(crate) fn supporting_subject(
    object: &VerificationObject,
    coordinate: &crate::ObligationKey,
    primary: &EvidenceSubject,
    primary_target: &TargetId,
    grouped: bool,
    release_candidate: Option<&EvidenceSubject>,
) -> EvidenceSubject {
    let Some(candidate) = release_candidate.filter(|_| grouped) else {
        return primary.clone();
    };
    match object {
        VerificationObject::Release(digest)
            if coordinate.release_record_digest == Some(*digest)
                && matches!(candidate.scope(), EvidenceScopeSubject::Target(target)
                    if coordinate.subject.participates(target)) =>
        {
            candidate.clone()
        }
        VerificationObject::Runtime(_) => EvidenceSubject::new(
            primary.repository().clone(),
            primary.repository_id_digest(),
            EvidenceScopeSubject::Target(primary_target.clone()),
            primary.source_commit().clone(),
            primary.build_id().cloned(),
            primary.artifact_digest(),
            primary.target_configuration_digest(),
        ),
        _ => primary.clone(),
    }
}

fn verify_required_inputs(
    history: Option<&CampaignRetryReport<'_>>,
    request: &WaiverRequest<'_>,
    verification: FacetVerification<'_>,
    minimum: eqm_domain::TrustLevel,
    release_candidate: Option<&EvidenceSubject>,
) -> Vec<VerificationAssessment> {
    let mut required: BTreeSet<_> = verification.inputs.keys().cloned().collect();
    if let Some(history) = history {
        required.extend(required_evidence_verification_with_release(
            history,
            verification.configuration,
            verification.evaluated_at,
            release_candidate,
        ));
    }
    let grouped_subjects = request.context.subjects.clone().map(Arc::new);
    required
        .iter()
        .map(|binding| {
            let mut expected = binding.clone();
            expected.obligation = request.context.identity;
            expected.trust_configuration = verification.configuration;
            expected.evaluated_at = verification.evaluated_at;
            expected.grouped_subjects.clone_from(&grouped_subjects);
            assess_independent_verification(
                &expected,
                verification.inputs.get(binding).copied().flatten(),
                minimum,
            )
        })
        .collect()
}

fn prepared_trust(assessments: &[VerificationAssessment]) -> TrustEvaluation {
    if assessments.iter().any(|value| {
        matches!(
            value.status(),
            VerificationStatus::Unknown | VerificationStatus::Rejected
        )
    }) {
        TrustEvaluation::Unknown
    } else if assessments
        .iter()
        .any(|value| value.status() == VerificationStatus::Insufficient)
    {
        TrustEvaluation::Insufficient
    } else {
        TrustEvaluation::Sufficient
    }
}

fn selection_context_matches(
    history: &CampaignRetryReport<'_>,
    request: &WaiverRequest<'_>,
) -> bool {
    let context = request.context;
    let key = &context.coordinate;
    let constraints = history.constraints();
    let observations = constraints.observations();
    let Some(obligation) = request.universe.obligations().get(key) else {
        return false;
    };
    if observations.coordinate() != key
        || observations.identity() != context.identity
        || constraints.policy_minimum() != obligation.strength.minimum_count
        || validate_logical_count_context(request.universe, history.expectations()).is_err()
    {
        return false;
    }
    let graph = &request.universe.context.graph;
    let mut primary_present = false;
    for expectation in history.expectations() {
        let source = expectation.selection.source();
        let Some(specification) = graph
            .bindings()
            .get(&source.binding)
            .and_then(|binding| binding.evidence().get(&source.specification))
        else {
            return false;
        };
        let minimum = specification
            .minimum_count()
            .unwrap_or(eqm_domain::PositiveCount::ONE);
        let primary = expectation.structural.target == context.target
            && expectation.structural.subject == context.subject;
        if constraints.specification_minima().get(source) != Some(&minimum)
            || expectation.subjects != context.subjects
            || (matches!(key.subject, ScopeSubject::Target(_)) && !primary)
        {
            return false;
        }
        primary_present |= primary;
    }
    primary_present
}

/// Compose typed selections, exact verification and the scoped waiver results.
/// Protected callers still have to provide independently prepared inputs.
#[must_use]
pub fn evaluate_precise_facet_decision(
    facts: WaiverFacetFacts<'_>,
    request: &WaiverRequest<'_>,
    candidates: &[WaiverCandidate<'_>],
    evidence: Option<FacetEvidence<'_, '_>>,
    verification: FacetVerification<'_>,
) -> FacetDecision {
    evaluate_precise_facet_decision_with_release(
        facts,
        request,
        candidates,
        evidence,
        verification,
        None,
    )
}

pub(super) fn evaluate_precise_facet_decision_with_release(
    facts: WaiverFacetFacts<'_>,
    request: &WaiverRequest<'_>,
    candidates: &[WaiverCandidate<'_>],
    evidence: Option<FacetEvidence<'_, '_>>,
    verification: FacetVerification<'_>,
    release_candidate: Option<&EvidenceSubject>,
) -> FacetDecision {
    let mut input = facts.input.clone();
    input.coverage = CoverageStatus::Unknown;
    input.outcome = EvidenceOutcome::Unknown;
    input.trust = TrustEvaluation::Unknown;
    let mut assessments = Vec::new();
    let mut detailed = Vec::new();
    let evaluation_time_matches = request.evaluated_on == verification.evaluated_at.calendar_date()
        && !matches!(evidence, Some(FacetEvidence::Reference(report)) if report.evaluated_at() != verification.evaluated_at);
    let mut exact_selection = evaluation_time_matches;
    if !evaluation_time_matches {
        detailed.push(FacetReason::EvaluationTime);
    }
    if let Some(evidence) = evidence {
        let history = evidence.history();
        let observations = history.constraints().observations();
        let key = &request.context.coordinate;
        exact_selection &= selection_context_matches(history, request);
        evidence.collect_reasons(&mut detailed);
        if input.context_valid
            && exact_selection
            && let Some(obligation) = request.universe.obligations().get(key)
        {
            input.coverage = match (facts.input.coverage, observations.status()) {
                (CoverageStatus::Unknown, _) | (_, CoverageStatus::Unknown) => {
                    CoverageStatus::Unknown
                }
                (CoverageStatus::Missing, _) | (_, CoverageStatus::Missing) => {
                    CoverageStatus::Missing
                }
                _ => CoverageStatus::Covered,
            };
            input.outcome = evidence.outcome();
            input.freshness = bind_freshness(
                input.freshness,
                history,
                verification,
                obligation.strength.maximum_age,
            );
            if matches!(evidence, FacetEvidence::Executable(report) if report.reasons().contains(&ExecutableSelectionReason::StructuralFactsRequired))
                && input.structure == SupportingCheck::NotRequired
            {
                input.structure = SupportingCheck::Unknown;
            }
            assessments = verify_required_inputs(
                Some(history),
                request,
                verification,
                obligation.strength.minimum_trust,
                release_candidate,
            );
            input.trust = prepared_trust(&assessments);
        }
    } else {
        detailed.push(FacetReason::MissingSelectionEvaluation);
        if input.context_valid
            && exact_selection
            && let Some(obligation) = request
                .universe
                .obligations()
                .get(&request.context.coordinate)
        {
            assessments = verify_required_inputs(
                None,
                request,
                verification,
                obligation.strength.minimum_trust,
                release_candidate,
            );
        }
    }
    let waiver = evaluate_facet_waivers_in_context(
        WaiverFacetFacts {
            context: facts.context,
            input: &input,
        },
        request,
        candidates,
        exact_selection,
    );
    input.context_valid &= waiver.context_valid;
    let mut reasons = facet_reasons(&input);
    reasons.extend(detailed);
    let selection = evidence.filter(|_| input.context_valid).map(|evidence| {
        let history = evidence.history();
        Box::new(FacetSelection {
            context: request.context.clone(),
            expectations: history
                .expectations()
                .iter()
                .map(|expected| {
                    (
                        expected.selection.source().clone(),
                        expected.structural.clone(),
                    )
                })
                .collect(),
            observed: history
                .constraints()
                .observations()
                .matching()
                .iter()
                .filter(|(_, report)| !report.eligible().is_empty())
                .map(|(source, report)| {
                    (
                        source.clone(),
                        report
                            .eligible()
                            .iter()
                            .map(|(digest, _)| *digest)
                            .collect(),
                    )
                })
                .collect(),
            attempts: history
                .histories()
                .iter()
                .flat_map(|(case, history)| {
                    history.attempts().iter().map(move |(lineage, assertions)| {
                        (
                            (case.subject.clone(), lineage.clone()),
                            assertions.keys().copied().collect(),
                        )
                    })
                })
                .collect(),
            campaign_selected: false,
        })
    });
    FacetDecision {
        status: waiver.status,
        provisional: waiver.provisional,
        reasons,
        verification: assessments,
        waiver: Some(waiver),
        selection,
    }
}
