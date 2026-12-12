//! Complete participant evaluation over checked admissions and frozen authority.

use super::{
    AdmittedCountConstraintError, CompleteEvidenceDelivery, complete_candidates,
    validate_prepared_count_request,
};
use crate::PreparedObligationIdentities;
use eqm_domain::{EvidenceKind, LogicalCaseId, TrustConfigurationDigest, UtcInstant};
use eqm_engine::{
    CampaignPolicy, CampaignSelectionError, CampaignSelectionReport, CampaignSelectionState,
    CompleteCoverageExpectation, CompleteParticipantConformance, ConformanceError, CoverageStatus,
    EvidenceOutcome, ExecutableSelectionError, ExecutableSelectionReport, FacetEvaluationInput,
    FacetEvidence, FacetVerification, FreshnessStatus, ManualReviewError, ManualReviewReport,
    ObligationKey, PreciseParticipantFacet, ReferenceExpectation, ReferenceObjects,
    ReferenceSelectionError, ReferenceSelectionReport, SupportingCheck, TrustEvaluation,
    TruthValue, VerificationBinding, VerificationFacts, WaiverContext, WaiverEvaluation,
    WaiverFacetFacts, assess_authorized_campaign, assess_executable_selections,
    assess_manual_reviews, assess_reference_selections, evaluate_precise_participants,
    frozen_reference_verification, required_evidence_verification,
};
use std::collections::BTreeMap;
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

struct InterpretedFacet<'a> {
    context: WaiverContext,
    facts: FacetEvaluationInput,
    campaign: CampaignSelectionReport<'a>,
    outcome: Option<OutcomeReport<'a>>,
    required_verification: BTreeMap<VerificationBinding, Option<&'a VerificationFacts>>,
}

fn interpret_facet<'a>(
    prepared: &PreparedObligationIdentities,
    key: &ObligationKey,
    request: AdmittedFacetRequest<'a>,
    evaluated_at: UtcInstant,
    trust_configuration: TrustConfigurationDigest,
) -> Result<InterpretedFacet<'a>, AdmittedParticipantError> {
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
                    assess_reference_selections(
                        universe,
                        request.expected,
                        &candidates,
                        references.comparisons,
                        references.objects,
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
        freshness: FreshnessStatus::Unknown,
        trust: TrustEvaluation::Unknown,
        structure: SupportingCheck::NotRequired,
        exposure: SupportingCheck::NotRequired,
        release: SupportingCheck::NotRequired,
        waiver: WaiverEvaluation::NotApplied(BTreeMap::new()),
    };
    let required_verification = campaign.history().map_or_else(
        || frozen_reference_verification(request.expected, trust_configuration, evaluated_at),
        |history| required_evidence_verification(history, trust_configuration, evaluated_at),
    );
    Ok(InterpretedFacet {
        context,
        facts,
        campaign,
        outcome,
        required_verification: required_verification
            .into_iter()
            .map(|binding| (binding, None))
            .collect(),
    })
}

/// Evaluate the complete selected cohort through actual opaque admissions.
/// This admission lane has no independent verification receipt input yet.
/// Structural admissions, raw claims and supplied campaign policy therefore
/// cannot establish protected conformance. No effects or approvals are performed.
pub fn evaluate_admitted_participant_conformance<'a>(
    prepared: &PreparedObligationIdentities,
    requests: BTreeMap<ObligationKey, AdmittedFacetRequest<'a>>,
    evaluated_at: UtcInstant,
    trust_configuration: TrustConfigurationDigest,
) -> Result<AdmittedParticipantConformance<'a>, AdmittedParticipantError> {
    let interpreted = requests
        .into_iter()
        .map(|(key, request)| {
            let facet =
                interpret_facet(prepared, &key, request, evaluated_at, trust_configuration)?;
            Ok((key, facet))
        })
        .collect::<Result<BTreeMap<_, _>, _>>()?;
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
                    waivers: &[],
                    evidence: prepared.outcome.as_ref().map(OutcomeReport::evidence),
                    campaign: Some(&prepared.campaign),
                    verification: FacetVerification {
                        configuration: trust_configuration,
                        evaluated_at,
                        future_skew: None,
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
    let campaigns = interpreted
        .into_iter()
        .map(|(key, prepared)| (key, prepared.campaign))
        .collect();
    Ok(AdmittedParticipantConformance {
        conformance,
        campaigns,
    })
}
