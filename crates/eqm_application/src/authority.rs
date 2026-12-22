//! Narrow access to protected evaluation authority.
//!
//! The authority port is the only way an application use case obtains
//! protected graph authority. There is no default implementation and no
//! permissive fallback: a use case that requires authority and does not have
//! the capability receives an explicit error.

mod baseline;
mod evaluator;
mod transition;
mod waiver;

pub use baseline::{BaselineMaterial, project_baseline_expectations};
pub use evaluator::{EvaluatorIdentity, EvaluatorObservation, ProtectedEvaluatorReceipt};
pub use transition::{AppliedAuthorityTransition, ApprovedAuthorityTransition};
pub use waiver::ProtectedWaiverApproval;

use crate::{EvidenceVerifier, PreparedExpectedSelections, PreparedObligations};
use eqm_domain::{
    AuthorityDigest, ContractDigest, ExpectedSelectionManifestDigest, ObligationDigest,
    ParticipationDigest, PolicySelectionDigest, ProducerRef, ReleaseRecord,
    RequirementScenarioBindingsDigest, Sha256Digest, SubjectManifestDigest,
    TrustConfigurationDigest, WaiverId,
};
use eqm_engine::{AuthorityOrigin, EvaluationMode, VerificationDimension, compare_protected_scope};
use std::collections::{BTreeMap, BTreeSet};
use std::error::Error;
use std::fmt::{self, Display, Formatter};

/// Explicit request for protected evaluation authority.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AuthorityRequest {
    /// Evaluation mode whose protected authority is required.
    pub mode: EvaluationMode,
    release_context: Option<Sha256Digest>,
    release_phase_record: Option<Option<Sha256Digest>>,
}

impl AuthorityRequest {
    /// Creates an explicit authority request.
    #[must_use]
    pub const fn new(mode: EvaluationMode) -> Self {
        Self {
            mode,
            release_context: None,
            release_phase_record: None,
        }
    }

    /// Carries the consuming release's exact context into baseline validation.
    #[must_use]
    pub const fn with_release_context(mut self, release_context: Option<Sha256Digest>) -> Self {
        self.release_context = release_context;
        self.release_phase_record = None;
        self
    }

    pub(crate) const fn with_release_phase(
        mut self,
        context: Sha256Digest,
        record: Option<Sha256Digest>,
    ) -> Self {
        self.release_context = Some(context);
        self.release_phase_record = Some(record);
        self
    }

    pub(crate) const fn release_phase_record(self) -> Option<Option<Sha256Digest>> {
        self.release_phase_record
    }

    pub(crate) const fn release_record_reference(self) -> Option<Sha256Digest> {
        match self.release_phase_record {
            Some(reference) => reference,
            None => self.release_context,
        }
    }

    /// Returns the exact consuming context, when one was supplied.
    #[must_use]
    pub const fn release_context(self) -> Option<Sha256Digest> {
        self.release_context
    }
}

/// Protected authority could not be supplied.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AuthorityError {
    /// No protected authority provider was configured.
    MissingProvider,
    /// The provider could not read the protected authority.
    Unavailable,
    /// The supplied authority was invalid for the request.
    Invalid,
    /// The protected launcher supplied no usable evaluator measurement.
    EvaluatorUnavailable,
    /// Evaluator measurement differs from the exact configured pin or request.
    EvaluatorMismatch,
}

impl Display for AuthorityError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        let message = match self {
            Self::MissingProvider => "protected authority provider is not configured",
            Self::Unavailable => "protected authority is unavailable",
            Self::Invalid => "protected authority is invalid for the request",
            Self::EvaluatorUnavailable => "protected evaluator measurement is unavailable",
            Self::EvaluatorMismatch => {
                "protected evaluator measurement differs from the pin or request"
            }
        };
        formatter.write_str(message)
    }
}

impl Error for AuthorityError {}

/// Exact baseline projections supplied by the operator before examining a candidate.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BaselineExpectations {
    /// Identity of the complete protected authority projection.
    pub authority: AuthorityDigest,
    /// Contract that supplies the protected requirements.
    pub contract: ContractDigest,
    /// Required target and provider participation.
    pub participation: BTreeSet<ParticipationDigest>,
    /// Selected policy, profile revisions and exact profile values.
    pub policy_selection: PolicySelectionDigest,
    /// Required scope and scenario bindings.
    pub scope: RequirementScenarioBindingsDigest,
    /// Evidence selections required by the protected baseline.
    pub evidence_selections: BTreeSet<ExpectedSelectionManifestDigest>,
}

/// Identity and exact artifact selected by the operator for a trusted program.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AuthorityProgram {
    /// Exact program identity.
    pub identity: ProducerRef,
    /// Content digest of the selected artifact.
    pub artifact: Sha256Digest,
}

/// A verifier explicitly admitted by the operator and the checks it must cover.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct VerifierAuthority {
    /// Exact verifier identity and artifact.
    pub program: AuthorityProgram,
    /// Explicit declarations of the verification dimensions.
    pub dimensions: Vec<VerificationDimension>,
}

/// Invalid or incomplete configuration at the protected authority boundary.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AuthorityConfigurationError {
    /// The requested mode requires a different authority origin.
    InvalidOrigin,
    /// No verification authority was supplied for protected evaluation.
    MissingVerifier,
    /// A program identity is repeated in the configured authority.
    DuplicateIdentity,
    /// A verifier's declared dimensions omit or repeat a required check.
    InvalidDimensions,
    /// A waiver approval lacks protected authority or duplicates an exact exception.
    InvalidWaiverApproval,
    /// A release-phase context was configured for another mode.
    InvalidReleasePhase,
    /// A legacy release expectation requires protected release mode without a phase pin.
    InvalidReleaseExpectation,
}

impl Display for AuthorityConfigurationError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::InvalidOrigin => "protected evaluation requires an independently supplied origin",
            Self::MissingVerifier => "no verifier is configured for protected evaluation",
            Self::DuplicateIdentity => "protected authority repeats a program identity",
            Self::InvalidWaiverApproval => "invalid or duplicate protected waiver approval",
            Self::InvalidReleasePhase => "a release phase requires protected release mode",
            Self::InvalidReleaseExpectation => {
                "the release expectation requires legacy release mode"
            }
            Self::InvalidDimensions => "verifier must declare each required check exactly once",
        })
    }
}

impl Error for AuthorityConfigurationError {}

/// Operator-selected legacy release material before reading candidate inputs.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProtectedReleaseExpectation {
    /// Exact approved release record, including target, build, artifact and channel.
    pub record: ReleaseRecord,
    /// Exact semantic identity of the independently selected candidate manifest.
    pub subject_manifest: SubjectManifestDigest,
}

/// Validated operator configuration for one protected evaluation mode.
///
/// Its fields are expectations. Configuration itself supplies no verified
/// facts and grants no release authorization.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProtectedAuthorityConfiguration {
    mode: EvaluationMode,
    origin: AuthorityOrigin,
    baseline: BaselineExpectations,
    evaluator: EvaluatorIdentity,
    verifiers: BTreeMap<ProducerRef, (Sha256Digest, BTreeSet<VerificationDimension>)>,
    trust_configuration: TrustConfigurationDigest,
    release_phase: Option<Sha256Digest>,
    release_expectation: Option<ProtectedReleaseExpectation>,
    waiver_approvals: BTreeMap<(WaiverId, ObligationDigest, Sha256Digest), ProtectedWaiverApproval>,
}

impl ProtectedAuthorityConfiguration {
    /// Checks independently supplied configuration without reading candidate files.
    pub fn new(
        mode: EvaluationMode,
        origin: AuthorityOrigin,
        baseline: BaselineExpectations,
        evaluator: EvaluatorIdentity,
        verifiers: Vec<VerifierAuthority>,
        trust_configuration: TrustConfigurationDigest,
    ) -> Result<Self, AuthorityConfigurationError> {
        if !matches!(
            (mode, origin),
            (
                EvaluationMode::PullRequest,
                AuthorityOrigin::TrustedInvocation | AuthorityOrigin::ProtectedBaseline
            ) | (EvaluationMode::Release, AuthorityOrigin::ProtectedBaseline)
        ) {
            return Err(AuthorityConfigurationError::InvalidOrigin);
        }
        if verifiers.is_empty() {
            return Err(AuthorityConfigurationError::MissingVerifier);
        }
        let required: BTreeSet<_> = VerificationDimension::ALL.into_iter().collect();
        let mut configured = BTreeMap::new();
        for verifier in verifiers {
            let dimension_count = verifier.dimensions.len();
            let dimensions: BTreeSet<_> = verifier.dimensions.into_iter().collect();
            if dimensions != required || dimension_count != required.len() {
                return Err(AuthorityConfigurationError::InvalidDimensions);
            }
            let AuthorityProgram { identity, artifact } = verifier.program;
            if identity == evaluator.program.identity
                || configured
                    .insert(identity, (artifact, dimensions))
                    .is_some()
            {
                return Err(AuthorityConfigurationError::DuplicateIdentity);
            }
        }
        Ok(Self {
            mode,
            origin,
            baseline,
            evaluator,
            verifiers: configured,
            trust_configuration,
            release_phase: None,
            release_expectation: None,
            waiver_approvals: BTreeMap::new(),
        })
    }

    /// Pins the exact phase independently of the candidate input.
    pub fn with_release_phase(
        mut self,
        context: Sha256Digest,
    ) -> Result<Self, AuthorityConfigurationError> {
        if self.mode != EvaluationMode::Release || self.release_expectation.is_some() {
            return Err(AuthorityConfigurationError::InvalidReleasePhase);
        }
        self.release_phase = Some(context);
        Ok(self)
    }

    /// Pins the exact legacy release record and manifest under operator authority.
    pub fn with_release_expectation(
        mut self,
        expectation: ProtectedReleaseExpectation,
    ) -> Result<Self, AuthorityConfigurationError> {
        if self.mode != EvaluationMode::Release || self.release_phase.is_some() {
            return Err(AuthorityConfigurationError::InvalidReleaseExpectation);
        }
        self.release_expectation = Some(expectation);
        Ok(self)
    }

    /// Returns an explicit operator expectation, if configured for a legacy release.
    #[must_use]
    pub const fn release_expectation(&self) -> Option<&ProtectedReleaseExpectation> {
        self.release_expectation.as_ref()
    }

    /// Installs the complete independently approved exception set for this
    /// protected configuration. An empty set grants no waiver authority.
    pub fn with_waiver_approvals(
        mut self,
        approvals: Vec<ProtectedWaiverApproval>,
    ) -> Result<Self, AuthorityConfigurationError> {
        if !approvals.is_empty() && self.origin != AuthorityOrigin::ProtectedBaseline {
            return Err(AuthorityConfigurationError::InvalidWaiverApproval);
        }
        let count = approvals.len();
        let by_scope: BTreeMap<_, _> = approvals
            .into_iter()
            .map(|approval| (approval.key(), approval))
            .collect();
        if by_scope.len() != count {
            return Err(AuthorityConfigurationError::InvalidWaiverApproval);
        }
        self.waiver_approvals = by_scope;
        Ok(self)
    }

    pub(super) fn waiver_approvals(&self) -> impl Iterator<Item = &ProtectedWaiverApproval> {
        self.waiver_approvals.values()
    }

    /// Returns whether this configuration was admitted for the exact request.
    #[must_use]
    pub fn matches_request(&self, request: AuthorityRequest) -> bool {
        self.mode == request.mode
            && (if request.release_phase_record().is_some() {
                self.release_phase.is_some() && self.release_phase == request.release_context()
            } else {
                self.release_phase.is_none()
                    && self.release_expectation.as_ref().is_none_or(|expectation| {
                        request.release_context() == Some(expectation.record.record_digest())
                    })
            })
    }

    /// Returns the origin chosen at the operator boundary.
    #[must_use]
    pub const fn origin(&self) -> AuthorityOrigin {
        self.origin
    }

    /// Returns the expected baseline projections.
    #[must_use]
    pub const fn baseline(&self) -> &BaselineExpectations {
        &self.baseline
    }

    /// Returns the exact evaluator expected by the operator.
    #[must_use]
    pub const fn evaluator(&self) -> &EvaluatorIdentity {
        &self.evaluator
    }

    /// Returns the exact artifact and required checks for an admitted verifier.
    #[must_use]
    pub fn verifier(
        &self,
        identity: &ProducerRef,
    ) -> Option<&(Sha256Digest, BTreeSet<VerificationDimension>)> {
        self.verifiers.get(identity)
    }

    /// Returns the independently expected trust-configuration identity.
    #[must_use]
    pub const fn trust_configuration(&self) -> TrustConfigurationDigest {
        self.trust_configuration
    }
}

/// One immutable provider-owned graph and explicit scope-binding selection.
///
/// Construction grants no verification result. The application validates the
/// exact map against this graph, and only the explicitly configured protected
/// capability supplies this bundle for protected evaluation.
pub struct ProtectedAuthority<'a> {
    configuration: ProtectedAuthorityConfiguration,
    material: BaselineMaterial<'a>,
    transition: Option<ApprovedAuthorityTransition<'a>>,
    observation: Option<EvaluatorObservation>,
    verifiers: Vec<&'a dyn EvidenceVerifier>,
}

pub(crate) struct VerifiedBaseline<'a> {
    pub(crate) prepared: PreparedObligations<'a>,
    pub(crate) expected: PreparedExpectedSelections,
    pub(crate) material: BaselineMaterial<'a>,
    pub(crate) transition: Option<AppliedAuthorityTransition>,
}

pub(crate) struct VerifiedEvaluation<'a> {
    pub(crate) baseline: VerifiedBaseline<'a>,
    pub(crate) evaluator: ProtectedEvaluatorReceipt,
    pub(crate) verifiers: BTreeMap<ProducerRef, &'a dyn EvidenceVerifier>,
}

impl<'a> ProtectedAuthority<'a> {
    /// Supplies exact operator configuration and all baseline material together.
    #[must_use]
    pub const fn new(
        configuration: ProtectedAuthorityConfiguration,
        material: BaselineMaterial<'a>,
    ) -> Self {
        Self {
            configuration,
            material,
            transition: None,
            observation: None,
            verifiers: Vec::new(),
        }
    }

    /// Adds a transition supplied by the same protected operator capability.
    #[must_use]
    pub fn with_transition(mut self, transition: ApprovedAuthorityTransition<'a>) -> Self {
        self.transition = Some(transition);
        self
    }

    /// Supplies the observation from the independent launcher for this request.
    #[must_use]
    pub fn with_evaluator_observation(mut self, observation: EvaluatorObservation) -> Self {
        self.observation = Some(observation);
        self
    }

    /// Supplies a verifier instance selected by the operator launcher for this response.
    /// Candidate data and request callers cannot register a verifier.
    #[must_use]
    pub fn with_verifier(mut self, verifier: &'a dyn EvidenceVerifier) -> Self {
        self.verifiers.push(verifier);
        self
    }

    pub(crate) fn verify(
        self,
        request: AuthorityRequest,
    ) -> Result<VerifiedEvaluation<'a>, AuthorityError> {
        let current = verify_baseline(request, &self.configuration, self.material)?;
        let Some(transition) = self.transition else {
            let evaluator =
                ProtectedEvaluatorReceipt::check(request, &self.configuration, self.observation)?;
            let verifiers = bind_verifiers(&self.configuration, self.verifiers)?;
            return Ok(VerifiedEvaluation {
                baseline: current,
                evaluator,
                verifiers,
            });
        };
        if transition.predecessor != self.configuration
            || transition.successor == self.configuration
        {
            return Err(AuthorityError::Invalid);
        }
        let mut successor = verify_baseline(request, &transition.successor, transition.material)?;
        let evaluator =
            ProtectedEvaluatorReceipt::check(request, &transition.successor, self.observation)?;
        let verifiers = bind_verifiers(&transition.successor, self.verifiers)?;
        let issues =
            compare_protected_scope(current.expected.universe(), successor.expected.universe())
                .map_err(|_| AuthorityError::Invalid)?;
        successor.transition = Some(AppliedAuthorityTransition {
            revision: transition.revision,
            predecessor: self.configuration,
            successor: transition.successor,
            issues,
        });
        Ok(VerifiedEvaluation {
            baseline: successor,
            evaluator,
            verifiers,
        })
    }
}

fn bind_verifiers<'a>(
    configuration: &ProtectedAuthorityConfiguration,
    selected: Vec<&'a dyn EvidenceVerifier>,
) -> Result<BTreeMap<ProducerRef, &'a dyn EvidenceVerifier>, AuthorityError> {
    let mut bound = BTreeMap::new();
    for verifier in selected {
        let program = verifier.program();
        if !configuration
            .verifier(&program.identity)
            .is_some_and(|(artifact, _)| *artifact == program.artifact)
            || bound.insert(program.identity.clone(), verifier).is_some()
        {
            return Err(AuthorityError::Invalid);
        }
    }
    Ok(bound)
}

fn verify_baseline<'a>(
    request: AuthorityRequest,
    configuration: &ProtectedAuthorityConfiguration,
    material: BaselineMaterial<'a>,
) -> Result<VerifiedBaseline<'a>, AuthorityError> {
    if !configuration.matches_request(request) {
        return Err(AuthorityError::Invalid);
    }
    let (prepared, expected, projection) =
        baseline::prepare_baseline(request, configuration.origin(), &material)?;
    if &projection != configuration.baseline() {
        return Err(AuthorityError::Invalid);
    }
    let (prepared, expected) = if request.release_context().is_some() {
        baseline::prepare_material(request, configuration.origin(), &material)?
    } else {
        (prepared, expected)
    };
    Ok(VerifiedBaseline {
        prepared,
        expected,
        material,
        transition: None,
    })
}

/// Narrow provider of protected, already-finalized graph authority.
///
/// Implementations read protected authority configuration; they never execute
/// runners, fetch network content, or mutate authored state.
pub trait AuthorityProvider {
    /// Loads the immutable protected graph and explicit scope map once.
    fn load_authority(
        &self,
        request: &AuthorityRequest,
    ) -> Result<ProtectedAuthority<'_>, AuthorityError>;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture_program(role: &str) -> Result<AuthorityProgram, Box<dyn Error>> {
        Ok(AuthorityProgram {
            identity: format!("producer://release/test_authority/{role}").parse()?,
            artifact: Sha256Digest::hash_content(role.as_bytes()),
        })
    }

    fn fixture_verifier() -> Result<VerifierAuthority, Box<dyn Error>> {
        Ok(VerifierAuthority {
            program: fixture_program("test-verifier")?,
            dimensions: VerificationDimension::ALL.to_vec(),
        })
    }

    fn fixture_evaluator() -> Result<EvaluatorIdentity, Box<dyn Error>> {
        Ok(EvaluatorIdentity {
            program: fixture_program("test-evaluator")?,
            version: eqm_domain::SelectorText::new("0.0.0-test")?,
            configuration: Sha256Digest::hash_content(b"test evaluator configuration"),
        })
    }

    fn fixture_configuration(
        mode: EvaluationMode,
        origin: AuthorityOrigin,
        verifiers: Vec<VerifierAuthority>,
    ) -> Result<ProtectedAuthorityConfiguration, Box<dyn Error>> {
        let baseline = BaselineExpectations {
            authority: AuthorityDigest::hash_content(b"test authority"),
            contract: ContractDigest::hash_content(b"test contract"),
            participation: BTreeSet::from([
                ParticipationDigest::hash_content(b"test participation A"),
                ParticipationDigest::hash_content(b"test participation B"),
            ]),
            policy_selection: PolicySelectionDigest::hash_content(b"test policy selection"),
            scope: RequirementScenarioBindingsDigest::hash_content(b"test scope"),
            evidence_selections: BTreeSet::from([
                ExpectedSelectionManifestDigest::hash_content(b"test selection A"),
                ExpectedSelectionManifestDigest::hash_content(b"test selection B"),
            ]),
        };
        Ok(ProtectedAuthorityConfiguration::new(
            mode,
            origin,
            baseline,
            fixture_evaluator()?,
            verifiers,
            TrustConfigurationDigest::hash_content(b"test trust configuration"),
        )?)
    }

    #[test]
    fn candidate_origin_cannot_supply_protected_configuration() -> Result<(), Box<dyn Error>> {
        for (mode, origin, allowed) in [
            (
                EvaluationMode::Development,
                AuthorityOrigin::ProtectedBaseline,
                false,
            ),
            (
                EvaluationMode::PullRequest,
                AuthorityOrigin::CandidateLocal,
                false,
            ),
            (
                EvaluationMode::PullRequest,
                AuthorityOrigin::TrustedInvocation,
                true,
            ),
            (
                EvaluationMode::PullRequest,
                AuthorityOrigin::ProtectedBaseline,
                true,
            ),
            (
                EvaluationMode::Release,
                AuthorityOrigin::CandidateLocal,
                false,
            ),
            (
                EvaluationMode::Release,
                AuthorityOrigin::TrustedInvocation,
                false,
            ),
            (
                EvaluationMode::Release,
                AuthorityOrigin::ProtectedBaseline,
                true,
            ),
        ] {
            match fixture_configuration(mode, origin, vec![fixture_verifier()?]) {
                Ok(configuration) => {
                    assert!(allowed);
                    assert_eq!(configuration.origin(), origin);
                    assert!(configuration.matches_request(AuthorityRequest::new(mode)));
                    assert!(
                        !configuration
                            .matches_request(AuthorityRequest::new(EvaluationMode::Development))
                    );
                }
                Err(error) => {
                    assert!(!allowed);
                    assert_eq!(
                        error.downcast_ref(),
                        Some(&AuthorityConfigurationError::InvalidOrigin)
                    );
                }
            }
        }
        Ok(())
    }

    #[test]
    fn missing_or_ambiguous_verification_configuration_is_rejected() -> Result<(), Box<dyn Error>> {
        let verifier = fixture_verifier()?;
        let mut other_artifact = verifier.clone();
        other_artifact.program.artifact = Sha256Digest::hash_content(b"another test artifact");
        let mut evaluator_collision = verifier.clone();
        evaluator_collision.program.identity = fixture_program("test-evaluator")?.identity;
        let mut missing_check = verifier.clone();
        missing_check.dimensions.pop();
        let mut duplicate_check = missing_check.clone();
        duplicate_check
            .dimensions
            .push(VerificationDimension::Signature);
        for (verifiers, expected) in [
            (vec![], AuthorityConfigurationError::MissingVerifier),
            (
                vec![verifier, other_artifact],
                AuthorityConfigurationError::DuplicateIdentity,
            ),
            (
                vec![evaluator_collision],
                AuthorityConfigurationError::DuplicateIdentity,
            ),
            (
                vec![missing_check],
                AuthorityConfigurationError::InvalidDimensions,
            ),
            (
                vec![duplicate_check],
                AuthorityConfigurationError::InvalidDimensions,
            ),
        ] {
            let error = fixture_configuration(
                EvaluationMode::Release,
                AuthorityOrigin::ProtectedBaseline,
                verifiers,
            )
            .err()
            .ok_or("invalid test configuration was admitted")?;
            assert_eq!(error.downcast_ref(), Some(&expected));
        }
        Ok(())
    }

    #[test]
    fn fixture_configuration_retains_each_exact_operator_input() -> Result<(), Box<dyn Error>> {
        let verifier = fixture_verifier()?;
        let program = verifier.program.clone();
        let configuration = fixture_configuration(
            EvaluationMode::Release,
            AuthorityOrigin::ProtectedBaseline,
            vec![verifier],
        )?;
        assert!(!configuration.matches_request(AuthorityRequest::new(EvaluationMode::PullRequest)));
        assert_eq!(configuration.evaluator(), &fixture_evaluator()?);
        let (artifact, dimensions) = configuration
            .verifier(&program.identity)
            .ok_or("test verifier")?;
        assert_eq!(*artifact, program.artifact);
        assert_eq!(
            *dimensions,
            VerificationDimension::ALL.into_iter().collect()
        );
        assert!(
            configuration
                .verifier(&configuration.evaluator().program.identity)
                .is_none()
        );
        let baseline = configuration.baseline();
        assert_eq!(
            baseline.authority,
            AuthorityDigest::hash_content(b"test authority")
        );
        assert_eq!(
            baseline.contract,
            ContractDigest::hash_content(b"test contract")
        );
        assert_eq!(
            baseline.participation,
            BTreeSet::from([
                ParticipationDigest::hash_content(b"test participation A"),
                ParticipationDigest::hash_content(b"test participation B"),
            ])
        );
        assert_eq!(
            baseline.policy_selection,
            PolicySelectionDigest::hash_content(b"test policy selection")
        );
        assert_eq!(
            baseline.scope,
            RequirementScenarioBindingsDigest::hash_content(b"test scope")
        );
        assert_eq!(
            baseline.evidence_selections,
            BTreeSet::from([
                ExpectedSelectionManifestDigest::hash_content(b"test selection A"),
                ExpectedSelectionManifestDigest::hash_content(b"test selection B"),
            ])
        );
        assert_eq!(
            configuration.trust_configuration(),
            TrustConfigurationDigest::hash_content(b"test trust configuration")
        );
        Ok(())
    }
}
