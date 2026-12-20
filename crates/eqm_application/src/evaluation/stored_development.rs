//! Read-only evaluation of retained development acquisition results.

use crate::{PreparedObligations, PreparedSession};
use eqm_domain::Sha256Digest;
use eqm_engine::{CompleteParticipantConformance, ObligationKey, SelectedPolicyProfiles};
use eqm_protocol::ProfileValueDto;
use std::collections::{BTreeMap, BTreeSet};
use std::error::Error;

#[cfg(any(
    all(target_os = "macos", target_arch = "aarch64"),
    all(target_os = "linux", target_arch = "x86_64")
))]
mod native;

/// Development verdicts over the complete prepared scope and their local evidence references.
pub struct StoredDevelopmentEvaluation {
    conformance: CompleteParticipantConformance,
    evidence: BTreeMap<ObligationKey, BTreeSet<Sha256Digest>>,
}

impl StoredDevelopmentEvaluation {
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
    #[cfg(any(
        all(target_os = "macos", target_arch = "aarch64"),
        all(target_os = "linux", target_arch = "x86_64")
    ))]
    {
        native::evaluate(session, prepared)
    }
    #[cfg(not(any(
        all(target_os = "macos", target_arch = "aarch64"),
        all(target_os = "linux", target_arch = "x86_64")
    )))]
    {
        let _ = (session, prepared);
        Err(crate::storage::StoreRootError::UnsupportedHost.into())
    }
}
