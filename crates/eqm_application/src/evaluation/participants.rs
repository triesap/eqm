//! Complete participant evaluation over checked admissions and frozen authority.

use super::{
    AdmittedCountConstraintError, CompleteEvidenceDelivery, complete_candidates,
    validate_prepared_count_request,
};
use crate::trust::checked_reference_objects;
use crate::{PreparedObligationIdentities, VerificationReport};
use eqm_domain::{
    DurationMillis, EvidenceKind, LogicalCaseId, TrustConfigurationDigest, UtcInstant,
};
use eqm_engine::{
    CampaignPolicy, CampaignSelectionError, CampaignSelectionReport, CampaignSelectionState,
    CompleteCoverageExpectation, CompleteParticipantConformance, ConformanceError, CoverageStatus,
    EvidenceOutcome, ExecutableSelectionError, ExecutableSelectionReport, FacetEvaluationInput,
    FacetEvidence, FacetVerification, FreshnessStatus, ManualReviewError, ManualReviewReport,
    ObligationKey, PreciseParticipantFacet, ReferenceExpectation, ReferenceObjects,
    ReferenceSelectionError, ReferenceSelectionReport, SupportingCheck, TrustEvaluation,
    TruthValue, VerificationAssessment, VerificationBinding, VerificationFacts, VerificationObject,
    WaiverCandidate, WaiverContext, WaiverEvaluation, WaiverFacetFacts, assess_authorized_campaign,
    assess_executable_selections, assess_manual_reviews, assess_reference_selections,
    evaluate_precise_participants, frozen_reference_verification, required_evidence_verification,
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
}

impl<'a> AdmittedParticipantConformance<'a> {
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

fn interpret_facet<'a, 'v>(
    prepared: &PreparedObligationIdentities,
    key: &ObligationKey,
    request: AdmittedFacetRequest<'a>,
    evaluated_at: UtcInstant,
    trust_configuration: TrustConfigurationDigest,
    additional: Option<&BTreeSet<VerificationBinding>>,
    reports: &BTreeMap<&'v VerificationBinding, Option<&'v VerificationReport>>,
) -> Result<InterpretedFacet<'a, 'v>, AdmittedParticipantError> {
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
        || frozen_reference_verification(request.expected, trust_configuration, evaluated_at),
        |history| required_evidence_verification(history, trust_configuration, evaluated_at),
    );
    if let Some(additional) = additional {
        for binding in additional {
            if binding.obligation != first.identity
                || binding.trust_configuration != trust_configuration
                || binding.evaluated_at != evaluated_at
                || !request.expected.iter().any(|expected| {
                    binding.subject == expected.structural.subject
                        && binding.grouped_subjects.as_deref() == expected.subjects.as_ref()
                })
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
                    assess_reference_selections(
                        universe,
                        request.expected,
                        &candidates,
                        references.comparisons,
                        &objects,
                        evaluated_at,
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
    if verification
        .additional_required
        .keys()
        .any(|key| !requests.contains_key(key))
    {
        return Err(AdmittedParticipantError::Context(
            AdmittedCountConstraintError::FrozenContext,
        ));
    }
    let mut reports = BTreeMap::new();
    for &report in verification.reports {
        reports
            .entry(report.assessment().binding())
            .and_modify(|slot| *slot = None)
            .or_insert(Some(report));
    }
    let interpreted = requests
        .into_iter()
        .map(|(key, request)| {
            let facet = interpret_facet(
                prepared,
                &key,
                request,
                evaluated_at,
                trust_configuration,
                verification.additional_required.get(&key),
                &reports,
            )?;
            Ok((key, facet))
        })
        .collect::<Result<BTreeMap<_, _>, _>>()?;
    let approvals: BTreeMap<_, Vec<_>> = interpreted
        .iter()
        .map(|(key, facet)| (key, prepared.approved_waivers(&facet.context, evaluated_at)))
        .collect();
    let waiver_candidates: BTreeMap<_, Vec<_>> = approvals
        .iter()
        .map(|(&key, grants)| {
            (
                key,
                grants
                    .iter()
                    .map(|approval| WaiverCandidate {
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
                        future_skew: verification.future_skew,
                        inputs: &prepared.required_verification,
                    },
                },
            )
        })
        .collect();
    let conformance = evaluate_precise_participants(
        prepared.universe(),
        evaluated_at,
        trust_configuration,
        facets,
    )
    .map_err(AdmittedParticipantError::Conformance)?;
    let required: BTreeSet<_> = interpreted
        .values()
        .flat_map(|facet| facet.required_verification.keys())
        .collect();
    let optional_verification = verification
        .reports
        .iter()
        .map(|report| report.assessment())
        .filter(|assessment| !required.contains(assessment.binding()))
        .cloned()
        .collect();
    let campaigns = interpreted
        .into_iter()
        .map(|(key, prepared)| (key, prepared.campaign))
        .collect();
    Ok(AdmittedParticipantConformance {
        conformance,
        campaigns,
        optional_verification,
    })
}
