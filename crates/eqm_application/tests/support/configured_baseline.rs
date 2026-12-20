//! Disposable baseline configuration helper for integration fixtures.

use eqm_application::authority::{
    AuthorityError, AuthorityProgram, AuthorityRequest, BaselineMaterial,
    ProtectedAuthorityConfiguration, VerifierAuthority, project_baseline_expectations,
};
use eqm_domain::{Sha256Digest, TrustConfigurationDigest};
use eqm_engine::{AuthorityOrigin, VerificationDimension};

pub fn configuration(
    request: AuthorityRequest,
    material: &BaselineMaterial<'_>,
) -> Result<ProtectedAuthorityConfiguration, AuthorityError> {
    let origin = AuthorityOrigin::ProtectedBaseline;
    let baseline = project_baseline_expectations(request, origin, material)?;
    let program = |role: &str| {
        Ok(AuthorityProgram {
            identity: format!("producer://release/test_baseline/{role}")
                .parse()
                .map_err(|_| AuthorityError::Invalid)?,
            artifact: Sha256Digest::hash_content(role.as_bytes()),
        })
    };
    ProtectedAuthorityConfiguration::new(
        request.mode,
        origin,
        baseline,
        program("test-evaluator")?,
        vec![VerifierAuthority {
            program: program("test-verifier")?,
            dimensions: VerificationDimension::ALL.to_vec(),
        }],
        TrustConfigurationDigest::hash_content(b"test baseline trust configuration"),
    )
    .map_err(|_| AuthorityError::Invalid)
}
