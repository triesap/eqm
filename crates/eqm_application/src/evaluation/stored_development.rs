//! Read-only evaluation of retained development acquisition results.

use crate::{PreparedObligations, PreparedSession};
use eqm_domain::{CampaignId, PlanId, RunId, Sha256Digest};
use eqm_engine::{CompleteParticipantConformance, ObligationKey, SelectedPolicyProfiles};
use eqm_protocol::ProfileValueDto;
use std::collections::{BTreeMap, BTreeSet};
use std::error::Error;
use std::sync::Arc;

#[cfg(any(
    all(target_os = "macos", target_arch = "aarch64"),
    all(target_os = "linux", target_arch = "x86_64")
))]
mod native;

/// Development verdicts over the complete prepared scope and their local evidence references.
pub struct StoredDevelopmentEvaluation {
    conformance: CompleteParticipantConformance,
    evidence: BTreeMap<ObligationKey, BTreeSet<Sha256Digest>>,
    observations:
        BTreeMap<ObligationKey, BTreeMap<Arc<StoredEvidenceReceipt>, StoredEvidenceDisposition>>,
    input_context: BTreeMap<String, String>,
}

/// Exact retained receipt associating one emitted original with its lineage.
#[derive(Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct StoredEvidenceReceipt {
    /// Digest of the immutable publication bytes.
    pub digest: Sha256Digest,
    plan: PlanId,
    plan_digest: Sha256Digest,
    campaign: CampaignId,
    run: RunId,
    selection: String,
    expected_cases: Vec<String>,
    complete: bool,
}

impl StoredEvidenceReceipt {
    /// Conservative byte ceiling for the encoded receipt and its labels.
    #[must_use]
    pub fn json_size_bound(&self) -> usize {
        let text = self
            .plan
            .as_str()
            .len()
            .saturating_add(self.campaign.as_str().len())
            .saturating_add(self.run.as_str().len())
            .saturating_add(self.selection.len());
        self.expected_cases
            .iter()
            .fold(text.saturating_mul(6).saturating_add(512), |size, case| {
                size.saturating_add(case.len().saturating_mul(6).saturating_add(3))
            })
    }

    /// Stable receipt and disposition fields for development evidence views.
    #[must_use]
    pub fn describe(&self, disposition: StoredEvidenceDisposition) -> serde_json::Value {
        serde_json::json!({
            "trust": "untrusted_local",
            "digest": self.digest.to_string(),
            "plan": self.plan.as_str(),
            "plan_digest": self.plan_digest.to_string(),
            "campaign": self.campaign.as_str(),
            "run": self.run.as_str(),
            "selection": self.selection,
            "expected_cases": self.expected_cases,
            "complete": self.complete,
            "disposition": disposition.as_str(),
        })
    }
}

/// Eligibility of a checked local original for one exact development obligation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StoredEvidenceDisposition {
    /// The local observation participates in the outcome, including failures.
    Admitted,
    /// The evidence does not match the exact selection or execution context.
    RejectedContext,
    /// The source, configuration, executable, or observation age is stale.
    Stale,
    /// The admitted local trust is below the required policy minimum.
    InsufficientTrust,
    /// The observation cannot meet the required logical count.
    InsufficientCoverage,
    /// Competing current observations or campaign identities prevent selection.
    Ambiguous,
    /// Exact time or eligibility could not be established.
    Unavailable,
}

impl StoredEvidenceDisposition {
    /// Stable disposition text for bounded context and explanations.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Admitted => "admitted",
            Self::RejectedContext => "rejected_context",
            Self::Stale => "stale",
            Self::InsufficientTrust => "insufficient_trust",
            Self::InsufficientCoverage => "insufficient_coverage",
            Self::Ambiguous => "ambiguous",
            Self::Unavailable => "unavailable",
        }
    }
}

impl StoredDevelopmentEvaluation {
    /// Exact repository and runner identities inspected for stored results.
    #[must_use]
    pub const fn input_context(&self) -> &BTreeMap<String, String> {
        &self.input_context
    }

    /// Returns the complete outcome before any presentation filter.
    #[must_use]
    pub const fn conformance(&self) -> &CompleteParticipantConformance {
        &self.conformance
    }

    /// Returns checked publication references examined for a coordinate.
    #[must_use]
    pub fn evidence(&self, coordinate: &ObligationKey) -> Option<&BTreeSet<Sha256Digest>> {
        self.evidence.get(coordinate)
    }

    /// Exact original references and the eligibility recorded by the evaluator.
    #[must_use]
    pub fn observations(
        &self,
        coordinate: &ObligationKey,
    ) -> Option<&BTreeMap<Arc<StoredEvidenceReceipt>, StoredEvidenceDisposition>> {
        self.observations.get(coordinate)
    }
}

/// Projects the selected profiles into the retained v1 local acquisition format.
pub fn local_acquisition_profiles(
    selection: &SelectedPolicyProfiles<'_>,
) -> Result<Vec<ProfileValueDto>, Box<dyn Error>> {
    let mut values = Vec::new();
    for selected in selection.profiles().values() {
        for (dimension, value) in selected.values() {
            values.push(ProfileValueDto::from_parts(
                selected.id(),
                selected.revision(),
                dimension,
                value.as_ref().ok_or("unknown selected profile value")?,
            ));
        }
    }
    values.sort_unstable();
    Ok(values)
}

/// Reads published development results without a writer or an acquisition port.
/// A matched local result can only earn the existing untrusted local classification.
pub fn evaluate_stored_development(
    session: &PreparedSession,
    prepared: &PreparedObligations<'_>,
) -> Result<StoredDevelopmentEvaluation, Box<dyn Error>> {
    evaluate(session, prepared, false)
}

pub(crate) fn capture_stored_development(
    session: &PreparedSession,
    prepared: &PreparedObligations<'_>,
) -> Result<StoredDevelopmentEvaluation, Box<dyn Error>> {
    evaluate(session, prepared, true)
}

fn evaluate(
    session: &PreparedSession,
    prepared: &PreparedObligations<'_>,
    retain_audit: bool,
) -> Result<StoredDevelopmentEvaluation, Box<dyn Error>> {
    #[cfg(any(
        all(target_os = "macos", target_arch = "aarch64"),
        all(target_os = "linux", target_arch = "x86_64")
    ))]
    {
        native::evaluate(session, prepared, retain_audit)
    }
    #[cfg(not(any(
        all(target_os = "macos", target_arch = "aarch64"),
        all(target_os = "linux", target_arch = "x86_64")
    )))]
    {
        let _ = (session, prepared, retain_audit);
        Err(crate::storage::StoreRootError::UnsupportedHost.into())
    }
}
