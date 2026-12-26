//! Read-only views over one captured development evaluation.

use super::DevelopmentScopeError;
use crate::evaluation::{
    StoredDevelopmentEvaluation, StoredEvidenceDisposition, StoredEvidenceReceipt,
    capture_stored_development,
};
use crate::{
    PolicySelectionRequest, PreparedObligationIdentities, PreparedObligations, PreparedSession,
    PreparedStructuralObservations, StructuralRoleObserver, prepare_structural_observations,
};
use eqm_domain::{DigestDomain, Sha256Digest};
use eqm_engine::{FacetDecision, ObligationKey};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::error::Error;
use std::fmt::{self, Display, Formatter};
use std::sync::Arc;

mod affected;
mod context;
mod findings;
mod matrix;
mod projection;

pub use affected::{
    AffectedAnalysis, analyze_prepared_impact, project_affected, semantic_projection,
};
pub use context::{CONTEXT_BYTE_BUDGET_RANGE, CONTEXT_DEPTH_RANGE, DevelopmentContextRequest};
pub use findings::{DevelopmentFindings, has_policy_coordinates, project_development_findings};
pub use matrix::{
    DevelopmentMatrixView, parse_matrix_kind, prepare_development_matrix,
    project_development_matrix, uses_development_evidence,
};
pub use projection::{
    DevelopmentQueryInputError, evaluated_obligation_dto, evidence_diagnostic, facet_status,
    is_blocking_facet_status, scope_diagnostics, validate_scope_filters,
};

/// Why a workspace does not provide a complete development decision.
#[derive(Debug)]
pub enum DevelopmentDecisionError {
    /// The requested scope could not be prepared.
    Scope(DevelopmentScopeError),
    /// Existing evidence could not be read or evaluated.
    Evidence(Box<dyn Error>),
    /// Structural observations could not be captured.
    Structure(crate::StructurePreparationError),
    /// The exact capture identity could not be completed.
    Capture(Box<dyn Error>),
}

impl DevelopmentDecisionError {
    /// Public diagnostic category without any product text or local paths.
    #[must_use]
    pub fn failure_code(&self) -> eqm_protocol::CommandFailureCode {
        use eqm_protocol::CommandFailureCode;
        if eqm_protocol::is_output_limit(self) {
            return CommandFailureCode::ResourceLimit;
        }
        match self {
            Self::Scope(_) => CommandFailureCode::InvalidAuthority,
            Self::Evidence(error) => evidence_failure_code(error.as_ref()),
            Self::Structure(error) => error.failure_code(),
            Self::Capture(_) => CommandFailureCode::InternalFailure,
        }
    }
}

fn evidence_failure_code(error: &(dyn Error + 'static)) -> eqm_protocol::CommandFailureCode {
    use eqm_protocol::CommandFailureCode;
    #[cfg(any(
        all(target_os = "macos", target_arch = "aarch64"),
        all(target_os = "linux", target_arch = "x86_64")
    ))]
    {
        use crate::storage::sqlite::CampaignHistoryError;
        let mut cause = Some(error);
        for _ in 0..16 {
            let Some(error) = cause else { break };
            if matches!(
                error.downcast_ref::<CampaignHistoryError>(),
                Some(CampaignHistoryError::LimitExceeded)
            ) {
                return CommandFailureCode::ResourceLimit;
            }
            cause = error.source();
        }
    }
    #[cfg(not(any(
        all(target_os = "macos", target_arch = "aarch64"),
        all(target_os = "linux", target_arch = "x86_64")
    )))]
    let _ = error;
    CommandFailureCode::StorageFailure
}

impl Display for DevelopmentDecisionError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        match self {
            Self::Scope(error) => Display::fmt(error, formatter),
            Self::Evidence(error) | Self::Capture(error) => Display::fmt(error, formatter),
            Self::Structure(error) => Display::fmt(error, formatter),
        }
    }
}

impl Error for DevelopmentDecisionError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        Some(match self {
            Self::Scope(error) => error,
            Self::Evidence(error) | Self::Capture(error) => error.as_ref(),
            Self::Structure(error) => error,
        })
    }
}

/// The exact selection, canonical identities and captured evaluation used by
/// development context and obligation explanations.
pub struct PreparedDevelopmentDecision<'a> {
    workspace: &'a PreparedSession,
    scope: PreparedObligations<'a>,
    identities: PreparedObligationIdentities,
    evaluated: StoredDevelopmentEvaluation,
    structure: PreparedStructuralObservations,
    capture: Value,
}

/// One exact development obligation and the original evidence it considered.
pub struct DevelopmentExplanation<'a> {
    /// Canonical obligation reference in the prepared context.
    pub reference: String,
    /// Frozen evaluated coordinate.
    pub coordinate: &'a ObligationKey,
    /// Exact capture's decision, including reasons and contributing waiver.
    pub decision: &'a FacetDecision,
    /// Checked local originals and how the evaluator used or rejected them.
    pub observations: Option<&'a BTreeMap<Arc<StoredEvidenceReceipt>, StoredEvidenceDisposition>>,
    /// Display references used by the check finding for this exact coordinate.
    pub references: Option<&'a BTreeSet<Sha256Digest>>,
}

/// Projects only the waiver the checked facet evaluator applied. A declared or
/// rejected waiver provides no contributing identity.
#[must_use]
pub fn contributing_waiver(decision: &FacetDecision) -> Option<&eqm_domain::WaiverId> {
    decision.waiver()?.contributing.as_ref()
}

impl<'a> PreparedDevelopmentDecision<'a> {
    /// Returns the exact workspace used to capture this decision.
    #[must_use]
    pub const fn workspace(&self) -> &'a PreparedSession {
        self.workspace
    }

    /// Immutable, bounded capture metadata shared by both renderers.
    #[must_use]
    pub const fn capture(&self) -> &Value {
        &self.capture
    }

    /// Captured structural findings, evaluated before selecting display rows.
    #[must_use]
    pub const fn structure(&self) -> &PreparedStructuralObservations {
        &self.structure
    }

    /// Returns the full scope before applying presentation filters.
    #[must_use]
    pub const fn scope(&self) -> &PreparedObligations<'_> {
        &self.scope
    }

    /// Explains a coordinate from this exact evaluated scope.
    #[must_use]
    pub fn explain(&self, coordinate: &ObligationKey) -> Option<DevelopmentExplanation<'_>> {
        let (coordinate, decision) = self
            .evaluated
            .conformance()
            .resolution()
            .decisions()
            .get_key_value(coordinate)?;
        Some(DevelopmentExplanation {
            reference: self.identities.identities().get(coordinate)?.reference(),
            coordinate,
            decision,
            observations: self.evaluated.observations(coordinate),
            references: self.evaluated.evidence(coordinate),
        })
    }

    /// Resolves only a canonical reference in this exact evaluated scope.
    #[must_use]
    pub fn explain_reference(&self, reference: &str) -> Option<DevelopmentExplanation<'_>> {
        let digest = reference
            .strip_prefix("eqm:v2:obligation:")?
            .parse::<Sha256Digest>()
            .ok()?;
        let coordinate = self
            .identities
            .identities()
            .iter()
            .find_map(|(key, identity)| (identity.digest().as_digest() == digest).then_some(key))?;
        self.explain(coordinate)
    }
}

/// Captures one complete development evaluation with its identities before
/// any context, evidence audit, or diagnostic projection is performed.
pub fn prepare_development_decision<'a>(
    session: &'a PreparedSession,
    request: &PolicySelectionRequest,
) -> Result<PreparedDevelopmentDecision<'a>, DevelopmentDecisionError> {
    prepare_development_decision_with_observer(session, request, None)
}

/// Captures the same decision with independent structural observations supplied by the host.
pub fn prepare_development_decision_with_observer<'a>(
    session: &'a PreparedSession,
    request: &PolicySelectionRequest,
    observer: Option<&dyn StructuralRoleObserver>,
) -> Result<PreparedDevelopmentDecision<'a>, DevelopmentDecisionError> {
    let (scope, identities) = super::prepare_development_scope(session.finalized(), request)
        .map_err(DevelopmentDecisionError::Scope)?;
    let evaluated =
        capture_stored_development(session, &scope).map_err(DevelopmentDecisionError::Evidence)?;
    let structure = prepare_structural_observations(session, observer)
        .map_err(DevelopmentDecisionError::Structure)?;
    let mut decision = PreparedDevelopmentDecision {
        workspace: session,
        scope,
        identities,
        evaluated,
        structure,
        capture: Value::Null,
    };
    decision.capture =
        capture_metadata(session, &decision).map_err(DevelopmentDecisionError::Capture)?;
    Ok(decision)
}

fn capture_metadata(
    session: &PreparedSession,
    decision: &PreparedDevelopmentDecision<'_>,
) -> Result<Value, Box<dyn Error>> {
    let selection = decision.scope().selection();
    let profiles: Vec<_> = selection.profiles().values().map(|profile| {
        let values: BTreeMap<_, _> = profile.values().iter().map(|(dimension, value)| {
            (dimension.as_str(), value.as_ref().map(|known| known.as_str()))
        }).collect();
        json!({"profile":profile.id().as_str(), "revision":profile.revision().get(), "values":values})
    }).collect();
    let scenarios: BTreeMap<_, _> = decision
        .scope()
        .universe()
        .scope_bindings()
        .bindings()
        .iter()
        .map(|(requirement, scenario)| {
            (
                requirement.as_str(),
                format!("{}@{}", scenario.id(), scenario.revision()),
            )
        })
        .collect();
    let mut metadata = json!({
        "policy":format!("{}@{}", selection.policy().id(), selection.policy().revision()),
        "profiles": profiles,
        "scenarios": scenarios,
        "evaluated_at": session.evaluation_time().to_string(),
    });
    // Each entry binds one checked evaluated coordinate and exact considered
    // originals. The ordered digest list avoids duplicating large audit maps.
    let mut results = Vec::new();
    for key in decision.scope().universe().coordinates() {
        let evidence = decision.explain(key).ok_or("missing capture coordinate")?;
        let audit: Vec<_> = evidence
            .observations
            .into_iter()
            .flatten()
            .map(|(receipt, status)| receipt.describe(*status))
            .collect();
        let item = json!({
            "obligation": evidence.reference,
            "facet": format!("{:?}", evidence.decision),
            "evidence": audit,
            "display_references": evidence.references.into_iter().flatten().map(ToString::to_string).collect::<Vec<_>>(),
        });
        let bytes = eqm_protocol::to_bounded_json(&item, eqm_protocol::MAX_REPORT_JSON_BYTES)?;
        results.push(Sha256Digest::hash_domain(DigestDomain::Decision, &bytes).to_string());
    }
    let unavailable: Vec<_> = decision
        .scope()
        .universe()
        .unresolved()
        .iter()
        .map(|coordinate| format!("{coordinate:?}"))
        .collect();
    let structural: Vec<_> = decision
        .structure()
        .reports()
        .iter()
        .map(|(binding, report)| (binding.as_str(), format!("{report:?}")))
        .collect();
    let exact = json!({
        "kind":"eqm:development-capture:v1",
        "workspace":session.workspace_digest().to_string(),
        "selection":metadata,
        "stored_inputs":decision.evaluated.input_context(),
        "required":results,
        "unresolved":unavailable,
        "structural":structural,
        "structural_observations":format!("{:?}", decision.structure().observations()),
    });
    let canonical = eqm_protocol::to_bounded_json(&exact, eqm_protocol::MAX_REPORT_JSON_BYTES)?;
    let digest = Sha256Digest::hash_domain(DigestDomain::Decision, &canonical);
    metadata["identity"] = json!(format!("{digest}@{}", session.evaluation_time()));
    Ok(metadata)
}
