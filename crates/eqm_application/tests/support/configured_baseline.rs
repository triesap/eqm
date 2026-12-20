//! Disposable baseline configuration helper for integration fixtures.

use eqm_application::authority::{
    AuthorityError, AuthorityProgram, AuthorityRequest, BaselineMaterial, EvaluatorIdentity,
    EvaluatorObservation, ProtectedAuthorityConfiguration, VerifierAuthority,
    project_baseline_expectations,
};
use eqm_domain::{SelectorText, Sha256Digest, TrustConfigurationDigest};
use eqm_engine::{AuthorityOrigin, VerificationDimension};

pub fn configuration(
    request: AuthorityRequest,
    material: &BaselineMaterial<'_>,
) -> Result<ProtectedAuthorityConfiguration, AuthorityError> {
    configuration_with_evaluator(request, material, evaluator_identity()?)
}

pub fn configuration_with_evaluator(
    request: AuthorityRequest,
    material: &BaselineMaterial<'_>,
    evaluator: EvaluatorIdentity,
) -> Result<ProtectedAuthorityConfiguration, AuthorityError> {
    configuration_with_pins(
        request,
        material,
        evaluator,
        TrustConfigurationDigest::hash_content(b"test baseline trust configuration"),
    )
}

pub fn configuration_with_pins(
    request: AuthorityRequest,
    material: &BaselineMaterial<'_>,
    evaluator: EvaluatorIdentity,
    trust: TrustConfigurationDigest,
) -> Result<ProtectedAuthorityConfiguration, AuthorityError> {
    let origin = AuthorityOrigin::ProtectedBaseline;
    let baseline = project_baseline_expectations(request, origin, material)?;
    ProtectedAuthorityConfiguration::new(
        request.mode,
        origin,
        baseline,
        evaluator,
        vec![VerifierAuthority {
            program: program("test-verifier")?,
            dimensions: VerificationDimension::ALL.to_vec(),
        }],
        trust,
    )
    .map_err(|_| AuthorityError::Invalid)
}

fn program(role: &str) -> Result<AuthorityProgram, AuthorityError> {
    Ok(AuthorityProgram {
        identity: format!("producer://release/test_baseline/{role}")
            .parse()
            .map_err(|_| AuthorityError::Invalid)?,
        artifact: Sha256Digest::hash_content(role.as_bytes()),
    })
}

pub fn evaluator_identity() -> Result<EvaluatorIdentity, AuthorityError> {
    Ok(EvaluatorIdentity {
        program: program("test-evaluator")?,
        version: SelectorText::new("0.0.0-test").map_err(|_| AuthorityError::Invalid)?,
        configuration: Sha256Digest::hash_content(b"protected evaluator fixture settings"),
    })
}

pub fn observation(request: AuthorityRequest) -> Result<EvaluatorObservation, AuthorityError> {
    Ok(EvaluatorObservation::from_operator(
        request,
        evaluator_identity()?,
    ))
}
