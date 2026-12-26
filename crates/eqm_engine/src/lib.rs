//! Pure graph resolution and evaluation for EquivalenceMatrix.

#![forbid(unsafe_code)]

// Reuse the integration fixture loader inside private corruption controls.
#[cfg(test)]
extern crate self as eqm_engine;

mod affected;
mod applicability;
mod candidates;
mod comparison;
mod complete_coverage;
mod conformance;
mod coverage;
mod diagnostics;
mod diff;
mod equivalence;
mod expand;
mod exposure;
mod finalized;
mod freshness;
mod invariants;
mod matrix;
mod monotonicity;
mod obligations;
mod outcomes;
mod release;
mod resolve;
mod scope;
mod selection;
mod structure;
mod waivers;

pub use affected::{
    AffectedFallbackReason, AffectedIndexes, AffectedSet, ChangedFile, analyze_affected_set,
};
pub use applicability::{
    ApplicabilityContext, ApplicabilityError, TruthValue, evaluate_applicability,
    evaluate_participation,
};
pub use candidates::{
    CandidateNormalizationError, EvidenceDeliveryReference, EvidenceNormalizationCandidate,
    ImmutableEvidenceAttempt, MAX_CANDIDATE_DELIVERIES, NormalizedCoverageReport,
    NormalizedEvidenceAssertion, NormalizedEvidenceAttempt, NormalizedEvidenceSet,
    evaluate_normalized_evidence_coverage, normalize_evidence_candidates,
};
pub use comparison::{
    ComparisonEligibility, ComparisonParticipant, evaluate_comparison_eligibility,
};
pub use complete_coverage::{
    CompleteCoverageError, CompleteCoverageExpectation, CompleteCoverageMismatch,
    CompleteCoverageReport, CompleteEvidenceCandidate, CoverageSubjectManifest,
    MAX_COMPLETE_COVERAGE_WORK, evaluate_complete_evidence_coverage, exact_coverage_scope,
    exact_grouped_supporting_scope,
};
pub use conformance::{
    CompleteParticipantConformance, CompletePolicyResolution, ConformanceError, EvaluatedFacets,
    FacetDecision, FacetEvaluationInput, FacetEvidence, FacetReason, FacetSelection, FacetStatus,
    FacetVerification, ParticipantAssessment, PreciseParticipantFacet, SupportingCheck,
    TargetConformance, TrustEvaluation, VerificationAssessment, VerificationBinding,
    VerificationCheck, VerificationDimension, VerificationFacts, VerificationObject,
    VerificationReason, VerificationStatus, aggregate_participant_conformance,
    assess_independent_verification, evaluate_complete_target_conformance, evaluate_facet_decision,
    evaluate_facet_status, evaluate_precise_facet_decision, evaluate_precise_participants,
    evaluate_precise_release_participants, evaluate_required_facets, evaluate_target_conformance,
    frozen_reference_verification, frozen_reference_verification_with_release,
    required_evidence_verification, required_evidence_verification_with_release,
};
pub use coverage::{
    CoverageExpectation, CoverageMismatch, CoverageReport, CoverageStatus, EvidenceCandidate,
    evaluate_evidence_coverage,
};
pub use diagnostics::{diagnostic_registry, explain_diagnostic};
pub use diff::{
    SemanticChange, SemanticChangeKind, SemanticCoordinate, SemanticFieldClass, SemanticProjection,
    SemanticValue, classify_diffs,
};
pub use equivalence::{
    EquivalenceReport, EquivalenceStatus, TargetEvaluation, evaluate_target_set_equivalence,
};
pub use expand::{FragmentDigestMap, expand_fragments};
pub use exposure::{
    ConformanceFact, ExpectedExposure, ExposureComparison, ExposureFacts, ExposureReconciliation,
    ObservedExposure, compare_exposure, reconcile_exposure,
};
pub use finalized::FinalizedWorkspaceGraph;
pub use freshness::{
    FreshnessKey, FreshnessLimits, FreshnessMismatch, FreshnessReport, FreshnessStatus,
    ObservationAge, classify_observation_age, evaluate_evidence_freshness,
};
pub use invariants::validate_graph_invariants;
pub use matrix::{
    Matrix, MatrixAxis, MatrixAxisKey, MatrixCell, MatrixError, MatrixKind, MatrixStatus,
    MatrixValue, generate_evaluated_matrix, generate_matrix, prepare_release_matrix,
};
pub use monotonicity::{
    MonotonicChange, MonotonicityError, ProtectedPolicyInput, ProtectedRequirement,
    ProtectedScopeIssue, compare_protected_scope, enforce_monotonic_policy,
};
pub use obligations::{
    Obligation, ObligationDerivation, ObligationError, ObligationKey, ObligationStrength,
    RequiredUniverse, ScopeSubject, UnresolvedCoordinate, UnresolvedReason, derive_obligations,
    derive_obligations_and_universe_for_release_phase, derive_obligations_with_scope_bindings,
    derive_required_universe, derive_required_universe_with_scope_bindings,
    enforce_required_universe_strengthening,
};
pub use outcomes::{
    CampaignCaseRetryHistory, CampaignRetryCase, CampaignRetryError, CampaignRetryReason,
    CampaignRetryReport, CampaignRetryState, EvidenceOutcome, ExecutableCaseEvaluation,
    ExecutableSelectionError, ExecutableSelectionReason, ExecutableSelectionReport,
    LogicalCountConstraintError, LogicalCountConstraintReport, LogicalCountConstraintStatus,
    LogicalObservationError, LogicalObservationPrerequisite, LogicalObservationReport,
    LogicalObservationUnit, ManualReviewError, ManualReviewReason, ManualReviewReport,
    ManualReviewSlot, ReferenceComparison, ReferenceExpectation, ReferenceObjects,
    ReferenceSelectionError, ReferenceSelectionReport, aggregate_evidence_outcomes,
    assess_campaign_retry_history, assess_executable_selections, assess_logical_count_constraints,
    assess_manual_reviews, assess_reference_selections, assess_reference_selections_with_release,
    collect_logical_observations, validate_logical_count_context,
};
pub use release::{
    ReleaseCheck, ReleaseContext, ReleaseGateInput, ReleaseGateStatus, ReleaseSubject,
    VerifiedReleaseGateInput, evaluate_release_gate, evaluate_verified_release_gate,
};
pub use resolve::{ResolutionError, resolution_diagnostics, resolve_graph};
pub use selection::{
    AuthorityOrigin, CampaignPolicy, CampaignSelectionError, CampaignSelectionReport,
    CampaignSelectionState, EvaluationMode, PolicyProfileRequest, PolicyRef, ProfileRequest,
    SelectedPolicyProfiles, SelectedProfile, SelectionError, assess_authorized_campaign,
    matching_policy_rules, select_policy_profiles,
};
pub use structure::{
    RepositoryEntry, RepositoryEntryKind, RepositoryView, StructureFinding, StructureFindingKind,
    StructureReport, evaluate_structure, evaluate_structure_with_roots,
};
pub use waivers::{
    FacetWaiverReport, WaivableStatus, WaiverApproval, WaiverCandidate, WaiverContext,
    WaiverControls, WaiverEvaluation, WaiverFacetFacts, WaiverInvalidReason, WaiverRequest,
    evaluate_facet_waivers, evaluate_waivers,
};

pub use scope::{ProviderScope, ScenarioScope, ScopeBindingFailure, validate_scope_bindings};

mod expected_selection;
pub use expected_selection::{
    ExpectedSelectionBindingError, ExpectedSelectionMap, SelectionObservation,
    bind_expected_selections, evaluate_required_facets_with_expected_selections,
    expected_selection_coverage,
};
