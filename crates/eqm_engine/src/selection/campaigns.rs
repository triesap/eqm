//! Explicit campaign ordering, independent of timestamps and delivery availability.

use crate::{
    AuthorityOrigin, CampaignRetryError, CampaignRetryReport, CompleteCoverageExpectation,
    CompleteEvidenceCandidate, LogicalCountConstraintError, LogicalObservationError,
    LogicalObservationReport, MAX_COMPLETE_COVERAGE_WORK, ObligationKey, RequiredUniverse,
    assess_campaign_retry_history, collect_logical_observations, validate_logical_count_context,
};
use eqm_domain::{CampaignId, ExpectedLineageAuthority, ObligationDigest, PlanId};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::{self, Display, Formatter};

/// Explicit campaign policy preparation for one frozen obligation and plan.
/// The pure evaluator validates context but does not authenticate this input.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CampaignPolicy {
    /// Exact policy, profile, participant and release coordinate.
    pub coordinate: ObligationKey,
    /// Complete pre-result obligation identity.
    pub identity: ObligationDigest,
    /// Origin of the independent policy input.
    pub origin: AuthorityOrigin,
    /// Exact acquisition plan common to these campaigns.
    pub plan: PlanId,
    /// All campaigns explicitly eligible under this policy.
    pub eligible: BTreeSet<CampaignId>,
    /// Directed pairs of `(superseded, replacement)` campaigns.
    pub supersessions: BTreeSet<(CampaignId, CampaignId)>,
}

impl CampaignPolicy {
    /// Checks that the explicit policy resolves uniquely to the frozen campaign.
    pub fn matches_frozen_campaign(
        &self,
        campaign: &CampaignId,
    ) -> Result<bool, CampaignSelectionError> {
        let heads = unsuperseded(self)?;
        Ok(heads.len() == 1 && heads.first() == Some(campaign))
    }
}

/// Result of resolving the supplied campaign authority.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum CampaignSelectionState {
    /// No explicit policy input was supplied.
    MissingAuthority,
    /// Policy declared no eligible campaign.
    MissingCampaign,
    /// Multiple incomparable eligible campaigns remain.
    Ambiguous(BTreeSet<CampaignId>),
    /// Exactly one current campaign matched the frozen expectation.
    Selected(ExpectedLineageAuthority),
}

/// A malformed authority or evaluation input failed closed.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CampaignSelectionError {
    /// The complete set of expectations did not bind to the actual universe.
    FrozenContext(LogicalCountConstraintError),
    /// Exact policy context, origin, plan or selected campaign did not match.
    AuthorityContext,
    /// Relations include an undeclared campaign or a directed cycle.
    InvalidSupersession,
    /// Policy graph exceeds the complete coverage work bound.
    WorkLimit,
    /// Evaluation of the selected campaign failed.
    History(CampaignRetryError),
    /// Input could not be retained in the structural evidence audit.
    Audit(LogicalObservationError),
}

impl Display for CampaignSelectionError {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        write!(f, "campaign policy selection failed: {self:?}")
    }
}

impl std::error::Error for CampaignSelectionError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::FrozenContext(error) => Some(error),
            Self::History(error) => Some(error),
            Self::Audit(error) => Some(error),
            Self::AuthorityContext | Self::InvalidSupersession | Self::WorkLimit => None,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum CampaignEvidence<'a> {
    Audit(Box<LogicalObservationReport<'a>>),
    Selected(Box<CampaignRetryReport<'a>>),
}

/// Current campaign policy decision and its full evidence audit.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CampaignSelectionReport<'a> {
    context: std::sync::Arc<crate::obligations::EvaluationContext>,
    state: CampaignSelectionState,
    evidence: CampaignEvidence<'a>,
}

impl<'a> CampaignSelectionReport<'a> {
    /// Whether the report belongs to this exact frozen evaluation context.
    #[must_use]
    pub fn matches_universe(&self, universe: &RequiredUniverse) -> bool {
        std::sync::Arc::ptr_eq(&self.context, &universe.context) || self.context == universe.context
    }

    /// Selected, missing, or ambiguous explicit authority.
    #[must_use]
    pub const fn state(&self) -> &CampaignSelectionState {
        &self.state
    }

    /// Only current attempts contribute outcomes. The underlying coverage
    /// audit still retains rejected deliveries, including superseded attempts.
    #[must_use]
    pub fn history(&self) -> Option<&CampaignRetryReport<'a>> {
        match &self.evidence {
            CampaignEvidence::Audit(_) => None,
            CampaignEvidence::Selected(history) => Some(history),
        }
    }

    /// Complete structural input audit, even when no campaign can be selected.
    #[must_use]
    pub fn audit(&self) -> &LogicalObservationReport<'a> {
        match &self.evidence {
            CampaignEvidence::Audit(audit) => audit,
            CampaignEvidence::Selected(history) => history.constraints().observations(),
        }
    }
}

fn unsuperseded(policy: &CampaignPolicy) -> Result<BTreeSet<CampaignId>, CampaignSelectionError> {
    if policy
        .eligible
        .len()
        .saturating_add(policy.supersessions.len())
        > MAX_COMPLETE_COVERAGE_WORK
    {
        return Err(CampaignSelectionError::WorkLimit);
    }
    let mut incoming: BTreeMap<_, usize> = policy.eligible.iter().map(|id| (id, 0)).collect();
    let mut outgoing: BTreeMap<_, Vec<_>> = BTreeMap::new();
    for (previous, replacement) in &policy.supersessions {
        if !policy.eligible.contains(previous) {
            return Err(CampaignSelectionError::InvalidSupersession);
        }
        let count = incoming
            .get_mut(replacement)
            .ok_or(CampaignSelectionError::InvalidSupersession)?;
        *count += 1;
        outgoing.entry(previous).or_default().push(replacement);
    }
    let mut ready: Vec<_> = incoming
        .iter()
        .filter_map(|(&id, &count)| (count == 0).then_some(id))
        .collect();
    let mut visited = 0;
    while let Some(previous) = ready.pop() {
        visited += 1;
        for replacement in outgoing.get(previous).into_iter().flatten() {
            let count = incoming
                .get_mut(replacement)
                .ok_or(CampaignSelectionError::InvalidSupersession)?;
            *count -= 1;
            if *count == 0 {
                ready.push(replacement);
            }
        }
    }
    if visited != policy.eligible.len() {
        return Err(CampaignSelectionError::InvalidSupersession);
    }
    Ok(policy
        .eligible
        .iter()
        .filter(|id| !outgoing.contains_key(*id))
        .cloned()
        .collect())
}

/// Select a campaign from explicit policy and evaluate the frozen campaign only.
/// Unknown authority, competing heads and a missing selected delivery never
/// trigger evidence-dependent fallback. This grants no protected acceptance.
pub fn assess_authorized_campaign<'a>(
    universe: &RequiredUniverse,
    expected: &[CompleteCoverageExpectation],
    policy: Option<&CampaignPolicy>,
    candidates: &[CompleteEvidenceCandidate<'a>],
) -> Result<CampaignSelectionReport<'a>, CampaignSelectionError> {
    validate_logical_count_context(universe, expected)
        .map_err(CampaignSelectionError::FrozenContext)?;
    let state = if let Some(policy) = policy {
        let first = &expected[0];
        let source = first.selection.source();
        if policy.coordinate != first.coordinate
            || policy.identity != first.identity
            || policy.origin != universe.authority_origin()
            || policy.plan != source.plan
        {
            return Err(CampaignSelectionError::AuthorityContext);
        }
        let heads = unsuperseded(policy)?;
        match heads.len() {
            0 => CampaignSelectionState::MissingCampaign,
            1 if heads.first() != Some(&source.campaign) => {
                return Err(CampaignSelectionError::AuthorityContext);
            }
            1 => CampaignSelectionState::Selected(ExpectedLineageAuthority::new(
                source.plan.clone(),
                source.campaign.clone(),
            )),
            _ => CampaignSelectionState::Ambiguous(heads),
        }
    } else {
        CampaignSelectionState::MissingAuthority
    };
    let evidence = if matches!(state, CampaignSelectionState::Selected(_)) {
        CampaignEvidence::Selected(Box::new(
            assess_campaign_retry_history(universe, expected, candidates)
                .map_err(CampaignSelectionError::History)?,
        ))
    } else {
        CampaignEvidence::Audit(Box::new(
            collect_logical_observations(expected, candidates)
                .map_err(CampaignSelectionError::Audit)?,
        ))
    };
    Ok(CampaignSelectionReport {
        context: universe.context.clone(),
        state,
        evidence,
    })
}
