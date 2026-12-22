//! Shared current release-gate assessment for report adapters.

use super::{PreparedReleaseCandidate, ReleaseExposure, ReleaseSnapshot};
use crate::{PreparedObligationIdentities, PreparedObligations};
use eqm_domain::WaiverId;
use eqm_engine::{
    FacetStatus, ReleaseCheck, ReleaseGateStatus, TargetConformance, UnresolvedReason,
    VerifiedReleaseGateInput, evaluate_verified_release_gate,
};
use std::collections::BTreeSet;
use std::error::Error;

/// Current gate outcome derived from exact checked inputs and protected expectations.
pub struct ReleaseGateAssessment {
    /// Target-wide gate result.
    pub status: ReleaseGateStatus,
    /// Complete target conformance.
    pub conformance: TargetConformance,
    /// Required and observed exposure in the exact current context.
    pub exposure: ReleaseExposure,
    /// Waivers that actually contributed to the assessed decision.
    pub waivers: BTreeSet<WaiverId>,
}

impl PreparedReleaseCandidate<'_> {
    /// Assesses the legacy release gate from one current snapshot.
    /// The candidate and protected authority must match the same invocation.
    pub fn evaluate_gate(
        &self,
        prepared: &PreparedObligations<'_>,
        identities: &PreparedObligationIdentities,
        snapshot: &ReleaseSnapshot,
    ) -> Result<ReleaseGateAssessment, Box<dyn Error>> {
        let exposure = self.evaluate_exposure(prepared, identities, snapshot)?;
        let participants = snapshot.conformance();
        let participant = participants
            .target(self.record.target())
            .ok_or(eqm_engine::ConformanceError::UnexpectedTarget)?;
        let conformance = participant.status();
        let facets = participants.resolution().facets();
        let mut required: Vec<_> = participant
            .required()
            .iter()
            .map(|key| facets.get(key).copied().unwrap_or(FacetStatus::Unknown))
            .collect();
        if participant.unresolved().iter().any(|coordinate| {
            matches!(
                coordinate.reason,
                UnresolvedReason::UnknownApplicability
                    | UnresolvedReason::UnknownParticipation
                    | UnresolvedReason::MissingScopeAuthority
            )
        }) {
            required.push(FacetStatus::Unknown);
        }
        let current = participants.evaluation_context().is_some_and(|(now, _)| {
            now == self.workspace.evaluation_time() && self.record.released_at() <= now
        }) && snapshot.current_source()
            && exposure.runtime_matches_context();
        let current_acceptance = if current {
            ReleaseCheck::Match
        } else {
            ReleaseCheck::Unknown
        };
        let status = evaluate_verified_release_gate(&VerifiedReleaseGateInput {
            expected_subject: snapshot.expected_release(),
            verified_subject: snapshot.observed_release(),
            current_acceptance,
            exposure: &[exposure.status()],
            conformance: Some(conformance),
            release_facets: &required,
            effective_trust: snapshot.effective_trust(),
            waivers: participant.waivers(),
            empty_scope_authorized: false,
        });
        Ok(ReleaseGateAssessment {
            status,
            conformance,
            exposure,
            waivers: participant.waivers().clone(),
        })
    }
}
