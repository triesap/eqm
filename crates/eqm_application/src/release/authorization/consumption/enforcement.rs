//! Operational admission at the trusted deployment commitment boundary.

use super::{
    ReleaseAuthorizationConsumptionError, ReleasePromotionFacts,
    ReleaseTransformationPolicyIdentity, ValidatedReleasePromotion,
    ValidatedTransformedReleasePromotion, ordered_promotion_artifacts, validate_observation_time,
};
use crate::authority::{AuthorityProgram, EvaluatorIdentity};
use eqm_domain::{ReleaseChannel, SelectorText, Sha256Digest, UtcInstantV2};
use std::error::Error;
use std::fmt::{self, Display, Formatter};

/// Exact configuration measured by the trusted deployment integration.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ReleaseEnforcementConfiguration {
    /// Protected deployment environment identity.
    pub environment: SelectorText,
    /// Deployment integration identity and artifact digest.
    pub deployment: AuthorityProgram,
    /// Evaluator identity, artifact, version and effective configuration.
    pub evaluator: EvaluatorIdentity,
    /// Exact protected evaluator authority declaration.
    pub authority: Sha256Digest,
    /// Exact selected release policy.
    pub policy_selection: Sha256Digest,
    /// Exact trust configuration used for release authorization.
    pub trust_configuration: Sha256Digest,
    /// Only destination approved for this activation.
    pub destination: SelectorText,
    /// Only channel approved for this activation.
    pub channel: ReleaseChannel,
    /// Only transformation policy approved for this activation, if any.
    pub transformation_policy: Option<ReleaseTransformationPolicyIdentity>,
}

/// Out-of-band approval obtained from independently protected operator state.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ReleaseEnforcementApproval {
    configuration: ReleaseEnforcementConfiguration,
    approval: Sha256Digest,
}

impl ReleaseEnforcementApproval {
    /// Imports the exact configuration and identity of an independently verified
    /// approval. The trusted host must obtain these values from protected
    /// operator state before calling this function.
    pub fn from_operator(
        configuration: ReleaseEnforcementConfiguration,
        approval: Sha256Digest,
    ) -> Self {
        Self {
            configuration,
            approval,
        }
    }
}

/// Operation-specific pre-promotion validation.
#[derive(Clone, Copy, Debug)]
pub enum PromotionValidation<'a> {
    /// There is no byte transformation between authorization and promotion.
    Exact(&'a ValidatedReleasePromotion<'a>),
    /// Output bytes are covered by verified transformation proofs.
    Transformed(&'a ValidatedTransformedReleasePromotion<'a>),
}

/// Admission for the exact operation measured at the commitment boundary.
#[derive(Debug)]
pub struct EnforcedReleasePromotion<'a> {
    approval: &'a ReleaseEnforcementApproval,
    authorization: Sha256Digest,
    facts: &'a ReleasePromotionFacts,
    admitted_at: UtcInstantV2,
}

impl EnforcedReleasePromotion<'_> {
    /// Returns the identity of the independent approval used for admission.
    #[must_use]
    pub const fn approval(&self) -> Sha256Digest {
        self.approval.approval
    }

    /// Returns the identity of the exact issued release authorization.
    #[must_use]
    pub const fn authorization(&self) -> Sha256Digest {
        self.authorization
    }

    /// Returns the operation facts checked at commitment.
    #[must_use]
    pub const fn facts(&self) -> &ReleasePromotionFacts {
        self.facts
    }

    /// Returns the commitment clock sample used for this admission.
    #[must_use]
    pub const fn admitted_at(&self) -> UtcInstantV2 {
        self.admitted_at
    }
}

/// Operational promotion gate. A new or reverted gate always starts in shadow.
#[derive(Debug, Default)]
pub struct ReleaseEnforcement {
    active: Option<ReleaseEnforcementApproval>,
}

impl ReleaseEnforcement {
    /// Activates precisely the independently approved, presently measured configuration.
    /// An active gate must be reverted before applying a different approval.
    /// The caller must supply a current approval from protected operator state
    /// and owns its withdrawal across reversion and restart.
    pub fn activate(
        &mut self,
        measured: &ReleaseEnforcementConfiguration,
        approval: ReleaseEnforcementApproval,
    ) -> Result<(), ReleaseEnforcementError> {
        if &approval.configuration != measured {
            return Err(ReleaseEnforcementError::Configuration);
        }
        match &self.active {
            Some(active) if active == &approval => Ok(()),
            Some(_) => Err(ReleaseEnforcementError::Approval),
            None => {
                self.active = Some(approval);
                Ok(())
            }
        }
    }

    /// Returns to shadow using the exact approval identifying the active configuration.
    pub fn revert(
        &mut self,
        approval: &ReleaseEnforcementApproval,
    ) -> Result<(), ReleaseEnforcementError> {
        if self.active.as_ref() != Some(approval) {
            return Err(ReleaseEnforcementError::Approval);
        }
        self.active = None;
        Ok(())
    }

    /// Checks activation, authorization, time and the complete operation at commitment.
    /// The trusted integration samples these facts at the boundary and commits only
    /// the admitted operation while holding the result. Receipt validation remains
    /// a separate check on the completed operation.
    pub fn admit_promotion<'a>(
        &'a self,
        measured: &ReleaseEnforcementConfiguration,
        validated: PromotionValidation<'_>,
        facts: &'a ReleasePromotionFacts,
        at: UtcInstantV2,
    ) -> Result<EnforcedReleasePromotion<'a>, ReleaseEnforcementError> {
        let approval = self
            .active
            .as_ref()
            .ok_or(ReleaseEnforcementError::Shadow)?;
        if measured != &approval.configuration {
            return Err(ReleaseEnforcementError::Configuration);
        }
        let (issued, validated_at, outputs) = match validated {
            PromotionValidation::Exact(proof) => (
                proof.issued,
                proof.validated_at,
                proof.issued.record().record().terms().artifacts.as_slice(),
            ),
            PromotionValidation::Transformed(proof) => {
                if measured.transformation_policy.as_ref() != Some(&proof.policy) {
                    return Err(ReleaseEnforcementError::TransformationPolicy);
                }
                (proof.issued, proof.validated_at, proof.outputs.as_slice())
            }
        };
        let record = issued.record().record();
        let terms = record.terms();
        if issued.evaluator != measured.evaluator
            || terms.authority != measured.authority
            || terms.policy_selection != measured.policy_selection
            || terms.trust_configuration != measured.trust_configuration
            || terms.destination != measured.destination
            || terms.channel != measured.channel
        {
            return Err(ReleaseEnforcementError::Authorization);
        }
        validate_observation_time(record, validated_at, at)
            .map_err(ReleaseEnforcementError::Promotion)?;
        let artifacts = ordered_promotion_artifacts(terms, facts)
            .map_err(ReleaseEnforcementError::Promotion)?;
        if artifacts != outputs {
            return Err(ReleaseEnforcementError::Promotion(
                ReleaseAuthorizationConsumptionError::Artifacts,
            ));
        }
        Ok(EnforcedReleasePromotion {
            approval,
            authorization: issued.record().digest().as_digest(),
            facts,
            admitted_at: at,
        })
    }
}

/// Reasons a release activation, reversion or commitment was denied.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ReleaseEnforcementError {
    /// Shadow mode cannot admit promotion.
    Shadow,
    /// Live configuration differs from the approved configuration.
    Configuration,
    /// The approval does not identify the active activation.
    Approval,
    /// The issued authorization differs from the approved configuration.
    Authorization,
    /// The validated transformation used a policy outside the approved configuration.
    TransformationPolicy,
    /// The operation differs from what was validated.
    Promotion(ReleaseAuthorizationConsumptionError),
}

impl Display for ReleaseEnforcementError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        match self {
            Self::Shadow => formatter.write_str("release enforcement is in shadow mode"),
            Self::Configuration => formatter.write_str("release enforcement configuration differs"),
            Self::Approval => formatter.write_str("release enforcement approval differs"),
            Self::Authorization => formatter
                .write_str("release authorization differs from the enforcement configuration"),
            Self::TransformationPolicy => formatter
                .write_str("transformation policy differs from the enforcement configuration"),
            Self::Promotion(error) => Display::fmt(error, formatter),
        }
    }
}

impl Error for ReleaseEnforcementError {}
