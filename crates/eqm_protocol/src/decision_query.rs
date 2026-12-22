//! Shared presentation components for immutable decision queries.

use crate::{CanonicalInstant, ObligationCoordinateV2Dto, ObligationQueryDenominatorV2, WireUint};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;

/// Context shared by all presentation views over one exact decision.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct DecisionQueryContextV2 {
    /// Domain-separated semantic decision identity.
    pub snapshot: String,
    /// Captured evaluation instant.
    pub evaluated_at: CanonicalInstant,
    /// Full scope totals, independent of the selected presentation.
    pub denominator: ObligationQueryDenominatorV2,
}

/// A presentation result carried with its immutable snapshot identity.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct DecisionQueryViewV2<'a, T> {
    /// Shared complete snapshot context.
    pub context: &'a DecisionQueryContextV2,
    /// The requested view.
    pub result: T,
}

/// Distinct published obligation outcomes and unavailable input state.
#[derive(
    Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, schemars::JsonSchema, Serialize,
)]
#[serde(rename_all = "snake_case")]
pub enum DecisionFacetStateV2 {
    /// Context was complete and the obligation was not applicable.
    NotApplicable,
    /// All required checks passed.
    Satisfied,
    /// An authorized waiver contributed to the decision.
    Waived,
    /// Required evaluation failed.
    Failed,
    /// Evidence exceeded the bound for freshness.
    Stale,
    /// Required observations were missing.
    Missing,
    /// Passing and failing attempts coexist.
    Unstable,
    /// Required context or interpretation could not be established.
    Unknown,
    /// No complete evaluation of this obligation was available.
    Unavailable,
}

impl DecisionFacetStateV2 {
    /// Whether this state belongs in the complete findings view.
    #[must_use]
    pub const fn is_finding(self) -> bool {
        !matches!(self, Self::NotApplicable | Self::Satisfied)
    }
}

/// One exact required coordinate and all of its retained evaluation details.
#[derive(Debug, Serialize)]
pub struct DecisionExplanation {
    /// Canonical obligation reference.
    pub reference: String,
    /// Checked coordinate with policy, subject, selectors and source references.
    pub coordinate: ObligationCoordinateV2Dto,
    /// Distinct saved evaluation state.
    pub state: DecisionFacetStateV2,
    /// Complete saved reasons, campaign audit, verification and waiver outcome.
    pub assessment: Value,
    /// Original reference comparison expectations, when supplied.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub comparisons: Option<Value>,
}

/// Complete blockers and visible unresolved scope records.
#[derive(Debug, Serialize)]
pub struct DecisionFindings<'a> {
    /// Every assessed or unavailable obligation with a finding.
    pub obligations: Vec<&'a DecisionExplanation>,
    /// Scope records that did not yield obligations, including explicit inapplicability.
    pub unresolved: &'a [Value],
}

/// Exact selected inputs and the assessments that explain their use.
#[derive(Debug, Serialize)]
pub struct DecisionProvenance<'a> {
    /// Exact evaluator, authority and trust context captured at evaluation.
    pub invocation: &'a DecisionInvocationV2,
    /// Archived originals, selected receipt links, and campaign and scope inputs.
    pub inputs: &'a Value,
    /// Saved accepted, rejected and conflicting evidence with provenance.
    pub obligations: Vec<&'a DecisionExplanation>,
}

/// Invocation identities saved with one decision.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct DecisionInvocationV2 {
    /// Exact evaluator program, version, artifact, and configuration.
    pub evaluator: DecisionEvaluatorV2,
    /// Recorded protected authority when the evaluation was protected.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub authority: Option<DecisionAuthorityV2>,
    /// Exact trust configuration used at the captured instant.
    pub trust_configuration: String,
    /// Captured permitted observation skew in milliseconds, when configured.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub future_skew_ms: Option<WireUint>,
}

/// Recorded executable and configuration identity of the evaluator.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct DecisionEvaluatorV2 {
    /// Evaluator program identity.
    pub program: String,
    /// Exact executable digest.
    pub artifact: String,
    /// Build version.
    pub version: String,
    /// Effective configuration digest.
    pub configuration: String,
}

/// Protected authority and evaluator receipt recorded with a decision.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct DecisionAuthorityV2 {
    /// Protected authority digest.
    pub digest: String,
    /// Independently measured evaluator receipt identity.
    pub evaluator_receipt: String,
}

/// Aggregate totals over the original complete decision.
#[derive(Debug, Serialize)]
pub struct DecisionSummary<'a> {
    /// Counts by distinct outcome of the complete required universe.
    pub counts: &'a BTreeMap<DecisionFacetStateV2, WireUint>,
    /// Full stored participant conclusions and required/missing coordinates.
    pub participants: &'a [Value],
    /// Independently observed optional verification facts.
    pub optional_verification: &'a Value,
}
