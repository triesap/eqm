//! Pure assessment of supplied independent check results for an exact input.

use eqm_domain::{
    EvidenceSubject, ObligationDigest, SemanticEvidenceDigest, Sha256Digest,
    TrustConfigurationDigest, TrustLevel, UtcInstant,
};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

/// Typed identity of a mandatory input.
#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum VerificationObject {
    /// Exact semantic evidence assertion.
    Evidence(SemanticEvidenceDigest),
    /// Exact v1 evidence-result identity.
    EvidenceV1(Sha256Digest),
    /// Exact candidate record.
    Candidate(Sha256Digest),
    /// Exact release record.
    Release(Sha256Digest),
    /// Exact runtime-facts snapshot.
    Runtime(Sha256Digest),
    /// Exact inventory.
    Inventory(Sha256Digest),
}

/// Immutable verification coordinates. This binding does not authenticate results.
#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct VerificationBinding {
    /// Independently expected input identity.
    pub object: VerificationObject,
    /// Complete consuming obligation and its frozen context.
    pub obligation: ObligationDigest,
    /// Exact verified repository, subject and configuration.
    pub subject: EvidenceSubject,
    /// Exact grouped participant and build assignments covered by this result.
    pub grouped_subjects: Option<Arc<crate::CoverageSubjectManifest>>,
    /// Protected trust-policy identity.
    pub trust_configuration: TrustConfigurationDigest,
    /// Evaluation instant covered by these results.
    pub evaluated_at: UtcInstant,
}

/// Each independent verification dimension at the prepared-input boundary.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum VerificationDimension {
    /// Signature and applicable signature policy.
    Signature,
    /// Authenticated identity.
    Identity,
    /// Approved issuer.
    Issuer,
    /// Authority to make the exact assertion.
    SignerAuthority,
    /// Expected builder and producer.
    Producer,
    /// Exact source, build, artifact and configuration subject.
    Subject,
    /// Approved execution and selection context.
    ExecutionContext,
    /// Required temporal eligibility.
    TemporalEligibility,
    /// Required revocation evaluation.
    Revocation,
    /// Required verification material and its integrity.
    Material,
}

impl VerificationDimension {
    /// Complete dimension set for a mandatory input.
    pub const ALL: [Self; 10] = [
        Self::Signature,
        Self::Identity,
        Self::Issuer,
        Self::SignerAuthority,
        Self::Producer,
        Self::Subject,
        Self::ExecutionContext,
        Self::TemporalEligibility,
        Self::Revocation,
        Self::Material,
    ];
}

/// Supplied conclusion for one dimension. Provider authentication remains external.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum VerificationCheck {
    /// Independently checked against the applicable requirement.
    Passed,
    /// The check produced a known rejection.
    Rejected,
    /// A valid conclusion is missing or unavailable.
    Unknown,
}

/// Non-authorizing input from the independent verification boundary.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct VerificationFacts {
    /// Context covered by the supplied results.
    pub binding: VerificationBinding,
    /// Explicit check results. Missing entries remain unknown.
    pub checks: BTreeMap<VerificationDimension, VerificationCheck>,
    /// Effective level concluded by the independent verifier.
    pub effective_trust: Option<TrustLevel>,
    /// Independently verified source content for the primary assertion's subject.
    pub source_content: Option<Sha256Digest>,
}

/// Verification prerequisite assessment, separate from protected acceptance.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum VerificationStatus {
    /// One or more inputs cannot be checked in the expected context.
    Unknown,
    /// All required checks have outcomes and at least one rejects.
    Rejected,
    /// Every check passed but verified trust is below the minimum.
    Insufficient,
    /// All supplied checked dimensions and the effective level meet the minimum.
    MeetsMinimum,
}

/// A retained reason associated with the exact expected input.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum VerificationReason {
    /// Independent verification results were absent.
    MissingFacts,
    /// Supplied results bind a different immutable input or context.
    BindingMismatch,
    /// A required check did not have a known outcome.
    MissingDimension(VerificationDimension),
    /// A required check rejected the input.
    RejectedDimension(VerificationDimension),
    /// An effective level was unavailable after the checks passed.
    MissingEffectiveTrust,
    /// The independently concluded level was below policy.
    BelowMinimum,
}

/// Interpreted verification prerequisites for one exact mandatory input.
/// This result has no unchecked success constructor and provides no protected
/// authorization or trust receipt.
///
/// ```compile_fail
/// fn fabricate(binding: eqm_engine::VerificationBinding) -> eqm_engine::VerificationAssessment {
///     eqm_engine::VerificationAssessment {
///         binding,
///         minimum_trust: eqm_domain::TrustLevel::SignedCi,
///         status: eqm_engine::VerificationStatus::MeetsMinimum,
///         reasons: Default::default(),
///         source_content: None,
///     }
/// }
/// ```
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct VerificationAssessment {
    binding: VerificationBinding,
    minimum_trust: TrustLevel,
    status: VerificationStatus,
    reasons: BTreeSet<VerificationReason>,
    source_content: Option<Sha256Digest>,
}

impl VerificationAssessment {
    /// The exact independently expected verification binding.
    #[must_use]
    pub const fn binding(&self) -> &VerificationBinding {
        &self.binding
    }

    /// Minimum applied in this assessment.
    #[must_use]
    pub const fn minimum_trust(&self) -> TrustLevel {
        self.minimum_trust
    }

    /// Interpreted prerequisite result.
    #[must_use]
    pub const fn status(&self) -> VerificationStatus {
        self.status
    }

    /// All supporting missing or rejected dimensions.
    #[must_use]
    pub const fn reasons(&self) -> &BTreeSet<VerificationReason> {
        &self.reasons
    }

    /// Verified primary content when the exact verification met its trust floor.
    #[must_use]
    pub const fn source_content(&self) -> Option<Sha256Digest> {
        self.source_content
    }
}

/// Interpret independent conclusions for one externally required input without
/// invoking a verifier or accepting a producer's claimed trust.
#[must_use]
pub fn assess_independent_verification(
    expected: &VerificationBinding,
    facts: Option<&VerificationFacts>,
    minimum_trust: TrustLevel,
) -> VerificationAssessment {
    use VerificationReason::*;
    let mut reasons = BTreeSet::new();
    let status = match facts {
        None => {
            reasons.insert(MissingFacts);
            VerificationStatus::Unknown
        }
        Some(facts) if &facts.binding != expected => {
            reasons.insert(BindingMismatch);
            VerificationStatus::Unknown
        }
        Some(facts) => {
            let mut missing = false;
            let mut rejected = false;
            for dimension in VerificationDimension::ALL {
                match facts.checks.get(&dimension) {
                    Some(VerificationCheck::Passed) => {}
                    Some(VerificationCheck::Rejected) => {
                        rejected = true;
                        reasons.insert(RejectedDimension(dimension));
                    }
                    Some(VerificationCheck::Unknown) | None => {
                        missing = true;
                        reasons.insert(MissingDimension(dimension));
                    }
                }
            }
            if missing {
                VerificationStatus::Unknown
            } else if rejected {
                VerificationStatus::Rejected
            } else {
                match facts.effective_trust {
                    None => {
                        reasons.insert(MissingEffectiveTrust);
                        VerificationStatus::Unknown
                    }
                    Some(trust) if trust < minimum_trust => {
                        reasons.insert(BelowMinimum);
                        VerificationStatus::Insufficient
                    }
                    Some(_) => VerificationStatus::MeetsMinimum,
                }
            }
        }
    };
    let source_content = if status == VerificationStatus::MeetsMinimum {
        facts.and_then(|facts| facts.source_content)
    } else {
        None
    };
    VerificationAssessment {
        binding: expected.clone(),
        minimum_trust,
        status,
        reasons,
        source_content,
    }
}
