//! Complete conformance accounting for the selected participant cohort.

use super::{
    CompletePolicyResolution, ConformanceError, EvaluatedFacets, FacetDecision, FacetEvidence,
    FacetVerification, TargetConformance, classify_statuses,
    decision::evaluate_precise_facet_decision_with_release, participates, required_facet_input,
    unresolved_blocks,
};
use crate::{
    CampaignSelectionReport, EvaluationMode, ObligationKey, RequiredUniverse, UnresolvedCoordinate,
    WaiverCandidate, WaiverContext, WaiverControls, WaiverFacetFacts, WaiverRequest,
};
use eqm_domain::{
    EvidenceScopeSubject, EvidenceSubject, TargetId, TrustConfigurationDigest, UtcInstant, WaiverId,
};
use std::collections::{BTreeMap, BTreeSet};

/// Checked per-target assessment over the complete pre-evidence denominator.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ParticipantAssessment {
    status: TargetConformance,
    required: BTreeSet<ObligationKey>,
    missing: BTreeSet<ObligationKey>,
    unresolved: BTreeSet<UnresolvedCoordinate>,
    waivers: BTreeSet<WaiverId>,
}

impl ParticipantAssessment {
    /// Conformance for this participant including its provider and scenario dependencies.
    #[must_use]
    pub const fn status(&self) -> TargetConformance {
        self.status
    }
    /// Every participating obligation in the selected policy.
    #[must_use]
    pub const fn required(&self) -> &BTreeSet<ObligationKey> {
        &self.required
    }
    /// Participating coordinates with no prepared decision.
    #[must_use]
    pub const fn missing(&self) -> &BTreeSet<ObligationKey> {
        &self.missing
    }
    /// Visible non-obligation coordinates affecting this participant.
    #[must_use]
    pub const fn unresolved(&self) -> &BTreeSet<UnresolvedCoordinate> {
        &self.unresolved
    }
    /// Distinct precise waivers that actually contributed to a participating facet.
    #[must_use]
    pub const fn waivers(&self) -> &BTreeSet<WaiverId> {
        &self.waivers
    }
}

/// Immutable resolution and aggregate for every target in the selected policy.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CompleteParticipantConformance {
    resolution: CompletePolicyResolution,
    targets: BTreeMap<TargetId, ParticipantAssessment>,
    evaluation_context: Option<(UtcInstant, TrustConfigurationDigest)>,
}

impl CompleteParticipantConformance {
    /// Complete scope and canonical per-coordinate decisions.
    #[must_use]
    pub const fn resolution(&self) -> &CompletePolicyResolution {
        &self.resolution
    }
    /// Exactly the required cohort, with blocking decisions retained.
    #[must_use]
    pub const fn targets(&self) -> &BTreeMap<TargetId, ParticipantAssessment> {
        &self.targets
    }
    /// An extra target has no assessment in this selected cohort.
    #[must_use]
    pub fn target(&self, target: &TargetId) -> Option<&ParticipantAssessment> {
        self.targets.get(target)
    }

    /// Shared clock and trust configuration captured by precise evaluation.
    #[must_use]
    pub const fn evaluation_context(&self) -> Option<(UtcInstant, TrustConfigurationDigest)> {
        self.evaluation_context
    }
}

pub(super) fn assess_participant(
    target: &TargetId,
    resolution: &CompletePolicyResolution,
) -> ParticipantAssessment {
    let universe = resolution.universe();
    let required: BTreeSet<_> = universe
        .coordinates()
        .iter()
        .filter(|key| participates(&key.subject, target))
        .cloned()
        .collect();
    let mut missing = BTreeSet::new();
    let mut statuses = Vec::new();
    let mut waivers = BTreeSet::new();
    for key in &required {
        if let Some(decision) = resolution.decisions().get(key) {
            statuses.push(decision.status());
            if let Some(waiver) = decision
                .waiver()
                .and_then(|report| report.contributing.as_ref())
            {
                waivers.insert(waiver.clone());
            }
        } else {
            missing.insert(key.clone());
        }
    }
    let unresolved: BTreeSet<_> = universe
        .unresolved()
        .iter()
        .filter(|unresolved| {
            unresolved.reason == crate::UnresolvedReason::MissingScopeAuthority
                || unresolved
                    .subject
                    .as_ref()
                    .is_none_or(|subject| participates(subject, target))
        })
        .cloned()
        .collect();
    let status = if !missing.is_empty()
        || unresolved
            .iter()
            .any(|value| unresolved_blocks(value, target))
    {
        TargetConformance::Nonconformant
    } else {
        classify_statuses(&statuses)
    };
    ParticipantAssessment {
        status,
        required,
        missing,
        unresolved,
        waivers,
    }
}

/// Aggregate every selected target without filtering away missing decisions.
#[must_use]
pub fn aggregate_participant_conformance(
    resolution: CompletePolicyResolution,
) -> CompleteParticipantConformance {
    let targets = resolution
        .universe()
        .policy()
        .required_targets()
        .iter()
        .map(|target| (target.clone(), assess_participant(target, &resolution)))
        .collect();
    CompleteParticipantConformance {
        resolution,
        targets,
        evaluation_context: None,
    }
}

/// Independent inputs for one exact facet evaluation on the shared universe.
#[derive(Clone, Copy, Debug)]
pub struct PreciseParticipantFacet<'a, 'input> {
    /// Prepared facts and their exact context.
    pub facts: WaiverFacetFacts<'a>,
    /// Independently expected context.
    pub expected: &'a WaiverContext,
    /// Independently prepared controls, when available.
    pub controls: Option<WaiverControls<'a>>,
    /// Candidate waivers with independently prepared approvals.
    pub waivers: &'a [WaiverCandidate<'a>],
    /// Exact typed evidence interpretation when available.
    pub evidence: Option<FacetEvidence<'a, 'input>>,
    /// Independently selected campaign and the audit of its interpreted history.
    pub campaign: Option<&'a CampaignSelectionReport<'input>>,
    /// Explicit clock, trust configuration and independent verification results.
    pub verification: FacetVerification<'a>,
}

/// Evaluate precise facets internally and aggregate the actual derived cohort.
/// Missing inputs remain visible; public status maps cannot enter this carrier.
pub fn evaluate_precise_participants(
    universe: &RequiredUniverse,
    evaluated_at: UtcInstant,
    trust_configuration: TrustConfigurationDigest,
    inputs: BTreeMap<ObligationKey, PreciseParticipantFacet<'_, '_>>,
) -> Result<CompleteParticipantConformance, ConformanceError> {
    evaluate_participants(universe, evaluated_at, trust_configuration, inputs, None)
}

/// Evaluates release facets with exact target-scoped supporting receipt subjects.
/// The caller independently binds `candidate` to the selected release original.
pub fn evaluate_precise_release_participants(
    universe: &RequiredUniverse,
    evaluated_at: UtcInstant,
    trust_configuration: TrustConfigurationDigest,
    inputs: BTreeMap<ObligationKey, PreciseParticipantFacet<'_, '_>>,
    candidate: &EvidenceSubject,
) -> Result<CompleteParticipantConformance, ConformanceError> {
    if universe.mode() != EvaluationMode::Release
        || !matches!(candidate.scope(), EvidenceScopeSubject::Target(target)
            if universe.policy().required_targets().contains(target))
    {
        return Err(ConformanceError::ForeignEvaluationContext);
    }
    evaluate_participants(
        universe,
        evaluated_at,
        trust_configuration,
        inputs,
        Some(candidate),
    )
}

fn evaluate_participants(
    universe: &RequiredUniverse,
    evaluated_at: UtcInstant,
    trust_configuration: TrustConfigurationDigest,
    inputs: BTreeMap<ObligationKey, PreciseParticipantFacet<'_, '_>>,
    release_candidate: Option<&EvidenceSubject>,
) -> Result<CompleteParticipantConformance, ConformanceError> {
    let decisions = inputs
        .into_iter()
        .map(|(key, input)| {
            if !universe.contains(&key) {
                return Err(ConformanceError::UnexpectedCoordinate);
            }
            if input.expected.coordinate != key
                || input.facts.context.coordinate != key
                || input.verification.evaluated_at != evaluated_at
                || input.verification.configuration != trust_configuration
            {
                return Err(ConformanceError::ForeignEvaluationContext);
            }
            let facts = required_facet_input(input.facts.input.clone());
            let evidence = input.evidence.filter(|evidence| {
                input
                    .campaign
                    .filter(|report| report.matches_universe(universe))
                    .and_then(CampaignSelectionReport::history)
                    == Some(evidence.history())
            });
            let mut decision: FacetDecision = evaluate_precise_facet_decision_with_release(
                WaiverFacetFacts {
                    input: &facts,
                    ..input.facts
                },
                &WaiverRequest {
                    universe,
                    context: input.expected,
                    evaluated_on: evaluated_at.calendar_date(),
                    controls: input.controls,
                },
                input.waivers,
                evidence,
                input.verification,
                release_candidate,
            );
            decision.mark_selected_campaign();
            Ok((key, decision))
        })
        .collect::<Result<_, _>>()?;
    let evaluated = EvaluatedFacets {
        context: universe.context.clone(),
        decisions,
    };
    let mut result = aggregate_participant_conformance(CompletePolicyResolution::new(
        universe.clone(),
        evaluated,
    )?);
    result.evaluation_context = Some((evaluated_at, trust_configuration));
    Ok(result)
}
