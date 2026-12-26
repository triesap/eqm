//! Application-owned preparation of exact release candidates and authority.

#[cfg(any(
    all(target_os = "macos", target_arch = "aarch64"),
    all(target_os = "linux", target_arch = "x86_64")
))]
mod authorization;
#[cfg(any(
    all(target_os = "macos", target_arch = "aarch64"),
    all(target_os = "linux", target_arch = "x86_64")
))]
pub use authorization::{
    BoundReleaseAuthorizationRecord, ConsumedReleaseAuthorization,
    ConsumedTransformedReleaseAuthorization, IssuedReleaseAuthorization, ObservedReleasePromotion,
    PreparedReleaseAuthorization, ProtectedReleaseAuthorizationPin,
    ReleaseAuthorizationAdmissionError, ReleaseAuthorizationConsumptionError,
    ReleaseAuthorizationIssueError, ReleasePromotionFacts, ReleaseTransformationError,
    ReleaseTransformationPolicy, ReleaseTransformationPolicyIdentity,
    ReleaseTransformationProofReference, ValidatedReleasePromotion,
    ValidatedTransformedReleasePromotion, consume_release_authorization,
    consume_transformed_release_authorization, issue_release_authorization,
    prepare_release_authorization, validate_release_promotion,
    validate_transformed_release_promotion,
};
#[cfg(any(
    all(target_os = "macos", target_arch = "aarch64"),
    all(target_os = "linux", target_arch = "x86_64")
))]
pub use authorization::{
    EnforcedReleasePromotion, PromotionValidation, ReleaseEnforcement, ReleaseEnforcementApproval,
    ReleaseEnforcementConfiguration, ReleaseEnforcementError,
};

#[cfg(any(
    all(target_os = "macos", target_arch = "aarch64"),
    all(target_os = "linux", target_arch = "x86_64")
))]
mod exposure;
#[cfg(any(
    all(target_os = "macos", target_arch = "aarch64"),
    all(target_os = "linux", target_arch = "x86_64")
))]
mod gate;
#[cfg(any(
    all(target_os = "macos", target_arch = "aarch64"),
    all(target_os = "linux", target_arch = "x86_64")
))]
mod lifecycle;
#[cfg(any(
    all(target_os = "macos", target_arch = "aarch64"),
    all(target_os = "linux", target_arch = "x86_64")
))]
mod snapshot;
#[cfg(any(
    all(target_os = "macos", target_arch = "aarch64"),
    all(target_os = "linux", target_arch = "x86_64")
))]
pub use exposure::{
    ReleaseExposure, ReleaseExposureCoordinate, ReleaseExposureFinding, ReleaseExposureReason,
};
#[cfg(any(
    all(target_os = "macos", target_arch = "aarch64"),
    all(target_os = "linux", target_arch = "x86_64")
))]
pub use gate::ReleaseGateAssessment;
#[cfg(any(
    all(target_os = "macos", target_arch = "aarch64"),
    all(target_os = "linux", target_arch = "x86_64")
))]
pub(crate) use lifecycle::checked_frozen_phase_candidate;
#[cfg(any(
    all(target_os = "macos", target_arch = "aarch64"),
    all(target_os = "linux", target_arch = "x86_64")
))]
pub use lifecycle::{
    CandidateReadiness, ConsumedDeploymentConformance, DeployedConformance,
    PreparedReleaseEvaluation, ReleaseEvaluation, ReleaseEvaluationError, ReleasePhaseDecision,
    ReleasePredecessor, prepare_release_evaluation,
};
#[cfg(any(
    all(target_os = "macos", target_arch = "aarch64"),
    all(target_os = "linux", target_arch = "x86_64")
))]
pub use snapshot::{ReleaseSnapshot, ReleaseSnapshotInputs};

use crate::session::PreparedSession;
use crate::source::{SourceProvenance, inspect_source_provenance};
use crate::{
    AuthorityProvider, PolicySelectionRequest, PreparedObligations, ProtectedPreparationError,
    prepare_protected_obligations, prepare_target_configuration,
};
use eqm_domain::{
    EvidenceScopeSubject, EvidenceSubject, ReleaseRecord, RepoPath, SelectorText, Sha256Digest,
};
use eqm_engine::{AuthorityOrigin, EvaluationMode};
use eqm_manifest::confined::ConfinedFile;
use eqm_protocol::{MAX_RELEASE_RECORD_BYTES, ReleaseRecordDto};
use std::error::Error;
use std::path::Path;

/// One exact release record read from the retained candidate workspace.
pub struct PreparedReleaseCandidate<'a> {
    workspace: &'a PreparedSession,
    record: ReleaseRecord,
    projection: ReleaseRecordDto,
    original: Vec<u8>,
    target_configuration: Sha256Digest,
}

/// Reads and checks a release record and its target configuration under one workspace.
pub fn prepare_release_candidate<'a>(
    workspace: &'a PreparedSession,
    path: &RepoPath,
) -> Result<PreparedReleaseCandidate<'a>, Box<dyn Error>> {
    let mut remaining = MAX_RELEASE_RECORD_BYTES;
    let original = ConfinedFile::open(workspace.repository_root(), Path::new(path.as_str()))?
        .read(MAX_RELEASE_RECORD_BYTES, &mut remaining)?;
    let (projection, record) = ReleaseRecordDto::decode(&original)?;
    let target_configuration = prepare_target_configuration(workspace, record.target())?
        .digest()
        .as_digest();
    Ok(PreparedReleaseCandidate {
        workspace,
        record,
        projection,
        original,
        target_configuration,
    })
}

impl PreparedReleaseCandidate<'_> {
    /// Prepares the independent protected selection for this exact record.
    pub fn prepare_authority<'a>(
        &self,
        claims: &PolicySelectionRequest,
        provider: Option<&'a dyn AuthorityProvider>,
    ) -> Result<PreparedObligations<'a>, ProtectedPreparationError> {
        if claims.origin() != AuthorityOrigin::ProtectedBaseline {
            return Err(ProtectedPreparationError::ProtectedClaimsRequired);
        }
        let prepared = prepare_protected_obligations(
            self.workspace.finalized(),
            EvaluationMode::Release,
            claims,
            provider,
            Some(self.record.record_digest()),
        )?;
        if !prepared
            .selection()
            .policy()
            .required_targets()
            .contains(self.record.target())
        {
            return Err(ProtectedPreparationError::CandidateSubjectMismatch);
        }
        Ok(prepared)
    }

    /// Returns the exact candidate target configuration identity.
    #[must_use]
    pub const fn target_configuration(&self) -> Sha256Digest {
        self.target_configuration
    }

    /// Observes checkout provenance and binds the exact record subject for verification.
    pub fn source_subject(&self) -> Result<(SourceProvenance, EvidenceSubject), Box<dyn Error>> {
        let provenance = inspect_source_provenance(self.workspace.repository_root())?;
        let subject = EvidenceSubject::new(
            provenance.repository().clone(),
            Sha256Digest::hash_content(provenance.repository().as_str().as_bytes()),
            EvidenceScopeSubject::Target(self.record.target().clone()),
            self.record.source_commit().clone(),
            Some(SelectorText::new(self.record.build_number().as_str())?),
            Some(self.record.artifact_digest()),
            self.target_configuration,
        );
        Ok((provenance, subject))
    }

    /// Takes the validated presentation, typed record and its unchanged bytes.
    #[must_use]
    pub fn into_record(self) -> (ReleaseRecordDto, ReleaseRecord, Vec<u8>) {
        (self.projection, self.record, self.original)
    }
}
