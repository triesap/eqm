//! Protected evaluator measurement and invocation receipt.

use super::{AuthorityError, AuthorityProgram, AuthorityRequest, ProtectedAuthorityConfiguration};
use eqm_domain::{
    AuthorityDigest, ProducerRef, SelectorText, Sha256Digest, TrustConfigurationDigest,
};
use eqm_engine::{AuthorityOrigin, EvaluationMode};
use eqm_manifest::confined::{ConfinedFile, MAX_INGRESS_BATCH_BYTES};
use std::path::Path;

/// Exact evaluator binary, reported build version, and effective configuration.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EvaluatorIdentity {
    /// Independently identified evaluator executable.
    pub program: AuthorityProgram,
    /// Exact version of the measured build.
    pub version: SelectorText,
    /// Digest of the effective protected evaluator configuration.
    pub configuration: Sha256Digest,
}

/// Measurement supplied by the protected host for one evaluation request.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EvaluatorObservation {
    request: AuthorityRequest,
    identity: EvaluatorIdentity,
}

impl EvaluatorObservation {
    /// Carries an independently measured host observation into preparation.
    ///
    /// Only the operator-owned authority capability can supply the observation
    /// used by a protected evaluation. This carrier grants no trust by itself.
    #[must_use]
    pub const fn from_operator(request: AuthorityRequest, identity: EvaluatorIdentity) -> Self {
        Self { request, identity }
    }

    /// Measures the evaluator started by a trusted launcher at an exact
    /// read-only installed path. The launcher supplies the selected identity,
    /// path, and effective protected configuration it actually applied.
    pub fn measure_current(
        request: AuthorityRequest,
        program: ProducerRef,
        installed_path: &Path,
        effective_configuration: &[u8],
    ) -> Result<Self, AuthorityError> {
        let current = std::env::current_exe().map_err(|_| AuthorityError::EvaluatorUnavailable)?;
        if current != installed_path
            || !installed_path.is_absolute()
            || installed_path.canonicalize().ok().as_deref() != Some(installed_path)
            || effective_configuration.is_empty()
            || effective_configuration.len() > MAX_INGRESS_BATCH_BYTES
        {
            return Err(AuthorityError::EvaluatorUnavailable);
        }
        let parent = installed_path
            .parent()
            .ok_or(AuthorityError::EvaluatorUnavailable)?;
        let name = installed_path
            .file_name()
            .ok_or(AuthorityError::EvaluatorUnavailable)?;
        let file = ConfinedFile::open(parent, Path::new(name))
            .map_err(|_| AuthorityError::EvaluatorUnavailable)?;
        if !file.is_executable()
            || !file
                .mount_is_read_only()
                .map_err(|_| AuthorityError::EvaluatorUnavailable)?
        {
            return Err(AuthorityError::EvaluatorUnavailable);
        }
        let mut remaining = MAX_INGRESS_BATCH_BYTES;
        let bytes = file
            .read(MAX_INGRESS_BATCH_BYTES, &mut remaining)
            .map_err(|_| AuthorityError::EvaluatorUnavailable)?;
        let version = SelectorText::new(env!("CARGO_PKG_VERSION"))
            .map_err(|_| AuthorityError::EvaluatorUnavailable)?;
        Ok(Self::from_operator(
            request,
            EvaluatorIdentity {
                program: AuthorityProgram {
                    identity: program,
                    artifact: Sha256Digest::hash_content(&bytes),
                },
                version,
                configuration: Sha256Digest::hash_content(effective_configuration),
            },
        ))
    }
}

/// Immutable provenance receipt for a protected evaluation after pin matching.
///
/// Persisted receipt bytes are claims. They are not an evaluator observation
/// or a source of protected authority for a later invocation.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProtectedEvaluatorReceipt {
    request: AuthorityRequest,
    identity: EvaluatorIdentity,
    authority: AuthorityDigest,
    trust_configuration: TrustConfigurationDigest,
    bytes: Vec<u8>,
    operator_configuration: ProtectedAuthorityConfiguration,
}

impl ProtectedEvaluatorReceipt {
    pub(super) fn check(
        request: AuthorityRequest,
        configuration: &ProtectedAuthorityConfiguration,
        observation: Option<EvaluatorObservation>,
    ) -> Result<Self, AuthorityError> {
        let measured = observation.ok_or(AuthorityError::EvaluatorUnavailable)?;
        if measured.request != request || &measured.identity != configuration.evaluator() {
            return Err(AuthorityError::EvaluatorMismatch);
        }
        let authority = configuration.baseline().authority;
        let trust_configuration = configuration.trust_configuration();
        let identity = measured.identity;
        let base_receipt = serde_json::to_vec(&(
            "eqm:protected-evaluator-receipt:v1",
            match request.mode {
                EvaluationMode::Development => return Err(AuthorityError::Invalid),
                EvaluationMode::PullRequest => "pull_request",
                EvaluationMode::Release => "release",
            },
            match configuration.origin() {
                AuthorityOrigin::CandidateLocal => return Err(AuthorityError::Invalid),
                AuthorityOrigin::TrustedInvocation => "trusted_invocation",
                AuthorityOrigin::ProtectedBaseline => "protected_baseline",
            },
            request.release_context().map(|digest| digest.to_string()),
            identity.program.identity.as_str(),
            identity.program.artifact.to_string(),
            identity.version.as_str(),
            identity.configuration.to_string(),
            authority.to_string(),
            trust_configuration.to_string(),
        ))
        .map_err(|_| AuthorityError::Invalid)?;
        let approvals: Vec<_> = configuration
            .waiver_approvals()
            .map(|approval| approval.digest().to_string())
            .collect();
        let mut bytes = if approvals.is_empty() {
            base_receipt
        } else {
            serde_json::to_vec(&(
                "eqm:protected-evaluator-waiver-receipt:v1",
                Sha256Digest::hash_content(&base_receipt).to_string(),
                approvals,
            ))
            .map_err(|_| AuthorityError::Invalid)?
        };
        if let Some(expectation) = configuration.release_expectation() {
            bytes = serde_json::to_vec(&(
                "eqm:protected-release-expectation-receipt:v1",
                Sha256Digest::hash_content(&bytes).to_string(),
                eqm_protocol::ReleaseRecordDto::from(&expectation.record),
                expectation.subject_manifest.to_string(),
            ))
            .map_err(|_| AuthorityError::Invalid)?;
        }
        Ok(Self {
            request,
            identity,
            authority,
            trust_configuration,
            bytes,
            operator_configuration: configuration.clone(),
        })
    }

    /// Returns the identity that matched the independently approved pin.
    #[must_use]
    pub const fn identity(&self) -> &EvaluatorIdentity {
        &self.identity
    }

    /// Returns the mode and consuming release context.
    #[must_use]
    pub const fn request(&self) -> AuthorityRequest {
        self.request
    }

    /// Returns the exact selected baseline authority.
    #[must_use]
    pub const fn authority(&self) -> AuthorityDigest {
        self.authority
    }

    /// Returns the checked selection's protected trust configuration identity.
    #[must_use]
    pub const fn trust_configuration(&self) -> TrustConfigurationDigest {
        self.trust_configuration
    }

    #[cfg(any(
        all(target_os = "macos", target_arch = "aarch64"),
        all(target_os = "linux", target_arch = "x86_64")
    ))]
    pub(crate) const fn policy_selection(&self) -> eqm_domain::PolicySelectionDigest {
        self.operator_configuration.baseline().policy_selection
    }

    #[cfg(any(
        all(target_os = "macos", target_arch = "aarch64"),
        all(target_os = "linux", target_arch = "x86_64")
    ))]
    pub(crate) fn admits_release_deviations(
        &self,
        deviations: &[eqm_domain::ReleaseDeviation],
    ) -> bool {
        if deviations.is_empty() {
            return true;
        }
        let approvals: std::collections::BTreeSet<_> = self
            .waiver_approvals()
            .map(|approval| {
                (
                    approval.obligation().as_digest(),
                    approval.waiver().id().as_str(),
                    approval.digest(),
                )
            })
            .collect();
        deviations.iter().all(|deviation| {
            approvals.contains(&(
                deviation.obligation,
                deviation.waiver.as_str(),
                deviation.approval,
            ))
        })
    }

    pub(crate) fn verifier(&self, identity: &ProducerRef) -> Option<AuthorityProgram> {
        self.operator_configuration
            .verifier(identity)
            .map(|(artifact, _)| AuthorityProgram {
                identity: identity.clone(),
                artifact: *artifact,
            })
    }

    pub(crate) fn waiver_approvals(&self) -> impl Iterator<Item = &super::ProtectedWaiverApproval> {
        self.operator_configuration.waiver_approvals()
    }

    pub(crate) const fn release_expectation(&self) -> Option<&super::ProtectedReleaseExpectation> {
        self.operator_configuration.release_expectation()
    }

    /// Returns exact versioned receipt bytes for later recording.
    #[must_use]
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// Returns the exact content digest of the receipt.
    #[must_use]
    pub fn digest(&self) -> Sha256Digest {
        Sha256Digest::hash_content(&self.bytes)
    }
}

#[cfg(all(test, target_os = "macos", target_arch = "aarch64"))]
mod tests {
    use super::*;
    use std::error::Error;

    #[test]
    fn current_executable_on_build_storage_is_unavailable_for_protected_execution()
    -> Result<(), Box<dyn Error>> {
        let path = std::env::current_exe()?;
        assert_eq!(path.canonicalize()?, path);
        let parent = path.parent().ok_or("fixture executable directory")?;
        let name = path.file_name().ok_or("fixture executable name")?;
        let file = ConfinedFile::open(parent, Path::new(name))?;
        assert!(file.is_executable());
        assert!(!file.mount_is_read_only()?);
        let request = AuthorityRequest::new(EvaluationMode::Release);
        let identity = "producer://release/test_evaluator/current".parse()?;
        assert_eq!(
            EvaluatorObservation::measure_current(request, identity, &path, b"synthetic settings"),
            Err(AuthorityError::EvaluatorUnavailable)
        );
        Ok(())
    }
}
