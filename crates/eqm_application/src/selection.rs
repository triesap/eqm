//! Application-owned exact policy/profile selection and obligation preparation.
//!
//! This module is the reusable operation the CLI, MCP, or a future native
//! transport calls: it takes one immutable finalized graph, an explicit
//! evaluation mode, and explicit versus development-default
//! [`PolicyProfileRequest`]s from an explicit authority origin, then runs the
//! engine's exact selection, builds the validated applicability context, and
//! derives the complete obligation universe. It never inspects the calling
//! command, reselects a latest revision, reloads files, reads the clock, or
//! executes a runner. Host verification stays a separate capability port.

use crate::authority::{AppliedAuthorityTransition, ProtectedEvaluatorReceipt, VerifiedBaseline};
use crate::preparation_cache::{PreparationCache, retention_weight};
use crate::{AuthorityError, AuthorityProvider, AuthorityRequest, PreparedExpectedSelections};
use eqm_domain::{
    DimensionId, PolicyId, ProfileId, RequirementScenarioBindings, Revision, Sha256Digest,
    SymbolicValueId, WorkspaceGraph,
};
use eqm_engine::{
    ApplicabilityContext, ApplicabilityError, AuthorityOrigin, EvaluationMode,
    FinalizedWorkspaceGraph, ObligationDerivation, ObligationError, PolicyProfileRequest,
    PolicyRef, ProfileRequest, RequiredUniverse, SelectedPolicyProfiles, SelectionError,
    derive_obligations_with_scope_bindings, derive_required_universe_with_scope_bindings,
    select_policy_profiles, validate_scope_bindings,
};
use std::error::Error;
use std::fmt::{self, Display, Formatter};
use std::sync::{Arc, Mutex};

/// Failure at the capability-backed protected preparation boundary.
#[derive(Debug)]
pub enum ProtectedPreparationError {
    /// Development evaluation must use the separate non-protected operation.
    DevelopmentMode,
    /// The release transport did not provide explicit protected selection claims.
    ProtectedClaimsRequired,
    /// Protected graph authority was absent, unavailable or invalid.
    Authority(AuthorityError),
    /// Candidate definitions differ from the independently supplied authority.
    CandidateMismatch,
    /// Supplied candidate selection differs from the protected exact scope map.
    CandidateScopeMismatch,
    /// Candidate policy or profile claims do not match the protected selection.
    CandidateSelectionMismatch,
    /// The exact release target is outside the protected policy's subject set.
    CandidateSubjectMismatch,
    /// Candidate readiness selected a required post-deployment record.
    ReadinessRequiresDeploymentEvidence,
    /// Exact selection or obligation preparation failed.
    Preparation(ObligationPreparationError),
}

impl Display for ProtectedPreparationError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        match self {
            Self::DevelopmentMode => {
                formatter.write_str("protected preparation requires a protected evaluation mode")
            }
            Self::ProtectedClaimsRequired => {
                formatter.write_str("release requires explicit protected selection claims")
            }
            Self::Authority(error) => {
                write!(formatter, "protected preparation authority failed: {error}")
            }
            Self::CandidateScopeMismatch => {
                formatter.write_str("candidate scope bindings differ from protected authority")
            }
            Self::CandidateMismatch => {
                formatter.write_str("candidate graph differs from protected authority")
            }
            Self::CandidateSelectionMismatch => formatter.write_str(
                "candidate policy or profile selection differs from protected authority",
            ),
            Self::CandidateSubjectMismatch => formatter
                .write_str("release candidate target is outside the protected policy scope"),
            Self::ReadinessRequiresDeploymentEvidence => formatter
                .write_str("candidate readiness policy requires a deployment record; select a readiness policy"),
            Self::Preparation(error) => write!(formatter, "protected preparation failed: {error}"),
        }
    }
}

impl Error for ProtectedPreparationError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Authority(error) => Some(error),
            Self::Preparation(error) => Some(error),
            Self::DevelopmentMode
            | Self::ProtectedClaimsRequired
            | Self::CandidateMismatch
            | Self::CandidateScopeMismatch
            | Self::CandidateSelectionMismatch
            | Self::CandidateSubjectMismatch
            | Self::ReadinessRequiresDeploymentEvidence => None,
        }
    }
}

/// Prepares protected obligations only from independently supplied graph authority.
///
/// Candidate validation does not authorize it. Exact policy/profile revisions and
/// all dimension assignments are checked before a missing capability is reported.
/// The provider is loaded once, and only its immutable graph is used to derive
/// the denominator. Full semantic equality is deliberately conservative until
/// the separately allocated baseline-change comparison is implemented.
pub fn prepare_protected_obligations<'a>(
    candidate: &FinalizedWorkspaceGraph,
    mode: EvaluationMode,
    input: &PolicySelectionRequest,
    provider: Option<&'a dyn AuthorityProvider>,
    release_context: Option<Sha256Digest>,
) -> Result<PreparedObligations<'a>, ProtectedPreparationError> {
    prepare_protected_obligations_for_request(
        candidate,
        input,
        provider,
        AuthorityRequest::new(mode).with_release_context(release_context),
    )
}

pub(crate) fn prepare_protected_obligations_for_request<'a>(
    candidate: &FinalizedWorkspaceGraph,
    input: &PolicySelectionRequest,
    provider: Option<&'a dyn AuthorityProvider>,
    request: AuthorityRequest,
) -> Result<PreparedObligations<'a>, ProtectedPreparationError> {
    let mode = request.mode;
    if mode == EvaluationMode::Development {
        return Err(ProtectedPreparationError::DevelopmentMode);
    }
    // Origin supplied by a transport is a claim. This local prevalidation returns
    // no prepared authority; the returned bundle can only borrow the provider.
    let exact = PolicySelectionRequest::new(
        AuthorityOrigin::ProtectedBaseline,
        input.policy.clone(),
        input.profiles.clone(),
    );
    let resolved = resolve_selection_request(candidate, mode, &exact)
        .map_err(ObligationPreparationError::SelectionPreparation)
        .map_err(ProtectedPreparationError::Preparation)?;
    let claimed_selection = select_policy_profiles(candidate.graph(), mode, Some(&resolved), None)
        .map_err(ObligationPreparationError::Selection)
        .map_err(ProtectedPreparationError::Preparation)?;
    if let Some(bindings) = input.scope_bindings() {
        validate_scope_bindings(candidate, bindings)
            .map_err(ObligationPreparationError::Obligations)
            .map_err(ProtectedPreparationError::Preparation)?;
    }
    let authority = provider
        .ok_or(ProtectedPreparationError::Authority(
            AuthorityError::MissingProvider,
        ))?
        .load_authority(&request)
        .map_err(ProtectedPreparationError::Authority)?;
    let verified = authority
        .verify(request)
        .map_err(ProtectedPreparationError::Authority)?;
    let VerifiedBaseline {
        mut prepared,
        expected,
        material,
        transition,
    } = verified.baseline;
    if candidate.graph() != material.graph.graph() {
        return Err(ProtectedPreparationError::CandidateMismatch);
    }
    if input
        .scope_bindings()
        .is_some_and(|claims| claims != material.scope_bindings)
    {
        return Err(ProtectedPreparationError::CandidateScopeMismatch);
    }
    let protected = prepared.selection();
    if claimed_selection.policy() != protected.policy()
        || claimed_selection.profiles() != protected.profiles()
    {
        return Err(ProtectedPreparationError::CandidateSelectionMismatch);
    }
    prepared.protected_expected_selections = Some(expected);
    prepared.applied_transition = transition;
    prepared.evaluator_receipt = Some(verified.evaluator);
    prepared.verifiers = verified.verifiers;
    Ok(prepared)
}

/// One prepared selection with its applicability context and derived universe.
///
/// The selection borrows the exact policy/profile definitions from the same
/// immutable finalized graph the operation was given.
/// A caller cannot assert protected graph-provider provenance:
/// ```compile_fail
/// fn forge(mut prepared: eqm_application::PreparedObligations<'_>) {
///     prepared.evaluator_receipt = None;
/// }
/// ```
pub struct PreparedObligations<'a> {
    selection: SelectedPolicyProfiles<'a>,
    applicability: ApplicabilityContext,
    derivation: ObligationDerivation,
    universe: RequiredUniverse,
    evaluator_receipt: Option<ProtectedEvaluatorReceipt>,
    pub(crate) protected_expected_selections: Option<PreparedExpectedSelections>,
    applied_transition: Option<AppliedAuthorityTransition>,
    pub(crate) verifiers:
        std::collections::BTreeMap<eqm_domain::ProducerRef, &'a dyn crate::EvidenceVerifier>,
}

impl<'a> PreparedObligations<'a> {
    /// Returns the independently approved transition and its retained scope issues.
    #[must_use]
    pub const fn applied_transition(&self) -> Option<&AppliedAuthorityTransition> {
        self.applied_transition.as_ref()
    }

    /// Returns checked evaluator provenance for a protected invocation.
    #[must_use]
    pub const fn evaluator_receipt(&self) -> Option<&ProtectedEvaluatorReceipt> {
        self.evaluator_receipt.as_ref()
    }

    /// Returns the exact selected policy and profiles.
    #[must_use]
    pub const fn selection(&self) -> &SelectedPolicyProfiles<'a> {
        &self.selection
    }

    /// Returns the validated applicability context.
    #[must_use]
    pub const fn applicability(&self) -> &ApplicabilityContext {
        &self.applicability
    }

    /// Returns the derived obligation universe.
    #[must_use]
    pub const fn derivation(&self) -> &ObligationDerivation {
        &self.derivation
    }

    /// Returns the complete pre-evidence required universe.
    #[must_use]
    pub const fn universe(&self) -> &RequiredUniverse {
        &self.universe
    }

    /// Consumes the bundle into its exact parts.
    #[must_use]
    pub fn into_parts(
        self,
    ) -> (
        SelectedPolicyProfiles<'a>,
        ApplicabilityContext,
        ObligationDerivation,
        RequiredUniverse,
    ) {
        (
            self.selection,
            self.applicability,
            self.derivation,
            self.universe,
        )
    }
}

/// Transport-parsed exact policy reference with an optional exact revision.
///
/// The adapter supplies only the syntax it received; resolving a unique stored
/// revision, rejecting an ambiguous one and checking membership belongs to
/// [`resolve_selection_request`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PolicyReference {
    id: PolicyId,
    revision: Option<Revision>,
}

impl PolicyReference {
    /// Creates one typed policy reference with an optional exact revision.
    #[must_use]
    pub const fn new(id: PolicyId, revision: Option<Revision>) -> Self {
        Self { id, revision }
    }

    /// Returns the exact policy ID.
    #[must_use]
    pub const fn id(&self) -> &PolicyId {
        &self.id
    }

    /// Returns the explicit exact revision, if any.
    #[must_use]
    pub const fn revision(&self) -> Option<Revision> {
        self.revision
    }
}

/// Transport-parsed profile selection with an optional exact revision.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProfileSelection {
    id: ProfileId,
    revision: Option<Revision>,
    values: Vec<(DimensionId, Option<SymbolicValueId>)>,
}

impl ProfileSelection {
    /// Creates one typed profile selection.
    #[must_use]
    pub const fn new(
        id: ProfileId,
        revision: Option<Revision>,
        values: Vec<(DimensionId, Option<SymbolicValueId>)>,
    ) -> Self {
        Self {
            id,
            revision,
            values,
        }
    }

    /// Returns the exact profile ID.
    #[must_use]
    pub const fn id(&self) -> &ProfileId {
        &self.id
    }

    /// Returns the explicit exact revision, if any.
    #[must_use]
    pub const fn revision(&self) -> Option<Revision> {
        self.revision
    }

    /// Returns the explicit known/unknown dimension assignments.
    #[must_use]
    pub fn values(&self) -> &[(DimensionId, Option<SymbolicValueId>)] {
        &self.values
    }
}

/// One typed, transport-independent request for exact selection authority.
///
/// Adapters parse their own syntax into this shape; the shared application
/// operation resolves exact revisions, rejects ambiguity and enforces policy
/// membership against the one immutable session it is given. It never reloads
/// the workspace, selects a latest revision, reads the clock or runs anything.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PolicySelectionRequest {
    origin: AuthorityOrigin,
    policy: Option<PolicyReference>,
    profiles: Vec<ProfileSelection>,
    scope_bindings: Option<RequirementScenarioBindings>,
}

impl PolicySelectionRequest {
    /// Creates one explicit typed selection request.
    #[must_use]
    pub const fn new(
        origin: AuthorityOrigin,
        policy: Option<PolicyReference>,
        profiles: Vec<ProfileSelection>,
    ) -> Self {
        Self {
            origin,
            policy,
            profiles,
            scope_bindings: None,
        }
    }

    /// Creates a candidate-local development request.
    #[must_use]
    pub const fn development(
        policy: Option<PolicyReference>,
        profiles: Vec<ProfileSelection>,
    ) -> Self {
        Self::new(AuthorityOrigin::CandidateLocal, policy, profiles)
    }

    pub(crate) const fn with_origin(mut self, origin: AuthorityOrigin) -> Self {
        self.origin = origin;
        self
    }

    /// Adds explicit non-authorizing scenario selection claims. Protected
    /// preparation compares them with independently supplied scope authority.
    #[must_use]
    pub fn with_scope_bindings(mut self, bindings: RequirementScenarioBindings) -> Self {
        self.scope_bindings = Some(bindings);
        self
    }

    /// Returns supplied scope claims, preserving omission versus explicit empty.
    #[must_use]
    pub const fn scope_bindings(&self) -> Option<&RequirementScenarioBindings> {
        self.scope_bindings.as_ref()
    }

    /// Returns the explicit authority origin.
    #[must_use]
    pub const fn origin(&self) -> AuthorityOrigin {
        self.origin
    }

    /// Returns the requested policy reference, if any.
    #[must_use]
    pub const fn policy(&self) -> Option<&PolicyReference> {
        self.policy.as_ref()
    }

    /// Returns every requested profile selection in transport order.
    #[must_use]
    pub fn profiles(&self) -> &[ProfileSelection] {
        &self.profiles
    }
}

/// Exact selection preparation failure.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SelectionPreparationError {
    /// No policy was named and no unique stored policy ID exists.
    PolicyIdRequired,
    /// The exact policy revision was absent.
    PolicyNotFound {
        /// The exact policy ID.
        id: PolicyId,
        /// The explicit revision, if one was supplied.
        revision: Option<Revision>,
    },
    /// A protected mode omitted the exact policy revision it must name.
    PolicyRevisionRequired {
        /// The policy ID whose revision must be explicit.
        id: PolicyId,
    },
    /// A protected mode omitted the exact profile revision it must name.
    ProfileRevisionRequired {
        /// The profile ID whose revision must be explicit.
        id: ProfileId,
    },
    /// A protected mode omitted a profile the resolved policy declares.
    ProfileSelectionRequired {
        /// The omitted profile authority.
        id: ProfileId,
    },
    /// More than one stored revision exists for the policy ID.
    PolicyAmbiguous {
        /// The ambiguous policy ID.
        id: PolicyId,
    },
    /// A selected profile is not declared by the resolved policy.
    ProfileNotInPolicy {
        /// The offending profile authority.
        profile: ProfileId,
    },
    /// A profile was selected more than once, even identically.
    DuplicateProfile {
        /// The repeated profile authority.
        profile: ProfileId,
    },
    /// The exact profile revision was absent.
    ProfileNotFound {
        /// The exact profile ID.
        id: ProfileId,
        /// The explicit revision, if one was supplied.
        revision: Option<Revision>,
    },
    /// More than one stored revision exists for the profile ID.
    ProfileAmbiguous {
        /// The ambiguous profile ID.
        id: ProfileId,
    },
    /// The validated request shape was rejected by the engine.
    Request(SelectionError),
}

impl Display for SelectionPreparationError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        match self {
            Self::PolicyIdRequired => {
                formatter.write_str("exactly one policy ID is required; select a policy explicitly")
            }
            Self::PolicyNotFound { id, revision } => match revision {
                Some(revision) => write!(formatter, "policy `{id}@{revision}` was not found"),
                None => write!(formatter, "policy `{id}` was not found"),
            },
            Self::PolicyRevisionRequired { id } => write!(
                formatter,
                "policy `{id}` must name an explicit exact revision in this mode"
            ),
            Self::ProfileRevisionRequired { id } => write!(
                formatter,
                "profile `{id}` must name an explicit exact revision in this mode"
            ),
            Self::ProfileSelectionRequired { id } => write!(
                formatter,
                "profile `{id}` must be explicitly selected in this mode"
            ),
            Self::PolicyAmbiguous { id } => write!(
                formatter,
                "policy `{id}` has multiple revisions; select one explicitly"
            ),
            Self::ProfileNotInPolicy { profile } => write!(
                formatter,
                "profile `{profile}` is outside the resolved policy profile set"
            ),
            Self::DuplicateProfile { profile } => {
                write!(formatter, "profile `{profile}` was selected more than once")
            }
            Self::ProfileNotFound { id, revision } => match revision {
                Some(revision) => write!(formatter, "profile `{id}@{revision}` was not found"),
                None => write!(formatter, "profile `{id}` was not found"),
            },
            Self::ProfileAmbiguous { id } => write!(
                formatter,
                "profile `{id}` has multiple revisions; select one explicitly"
            ),
            Self::Request(error) => write!(formatter, "selection request failed: {error}"),
        }
    }
}

impl Error for SelectionPreparationError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Request(error) => Some(error),
            _ => None,
        }
    }
}

impl From<SelectionError> for SelectionPreparationError {
    fn from(value: SelectionError) -> Self {
        Self::Request(value)
    }
}

/// Resolves one typed selection request against the exact immutable session.
///
/// The exact policy is the supplied reference or, when absent, the unique stored
/// policy ID. An omitted revision resolves only when exactly one stored revision
/// exists; otherwise the request is an explicit missing or ambiguity error.
/// Development may use that unique/default candidate lookup; PullRequest and
/// Release require an explicit exact policy and explicit exact profile
/// revisions instead of filling them, so protected authority never comes from
/// an omitted input. Every profile in the resolved policy set is filled from
/// its unique stored revision unless the request names an exact revision, and a
/// profile outside that set rejects. The same immutable graph is used for every
/// lookup, so distinct sessions or contexts cannot be mixed.
pub fn resolve_selection_request(
    finalized: &FinalizedWorkspaceGraph,
    mode: EvaluationMode,
    request: &PolicySelectionRequest,
) -> Result<PolicyProfileRequest, SelectionPreparationError> {
    let graph = finalized.graph();
    let mut seen = std::collections::BTreeSet::new();
    for profile in &request.profiles {
        if !seen.insert(profile.id.clone()) {
            return Err(SelectionPreparationError::DuplicateProfile {
                profile: profile.id.clone(),
            });
        }
    }
    let (policy_id, policy_revision) = match &request.policy {
        Some(reference) => {
            let revision = match reference.revision {
                Some(revision) => {
                    if !graph
                        .policies()
                        .contains_key(&(reference.id.clone(), revision))
                    {
                        return Err(SelectionPreparationError::PolicyNotFound {
                            id: reference.id.clone(),
                            revision: Some(revision),
                        });
                    }
                    revision
                }
                None => {
                    if mode != EvaluationMode::Development {
                        return Err(SelectionPreparationError::PolicyRevisionRequired {
                            id: reference.id.clone(),
                        });
                    }
                    resolve_omitted_revision(
                        graph
                            .policies()
                            .keys()
                            .filter(|(id, _)| id == &reference.id)
                            .map(|(_, revision)| *revision),
                    )
                    .map_err(|cause| match cause {
                        RevisionCause::Missing => SelectionPreparationError::PolicyNotFound {
                            id: reference.id.clone(),
                            revision: None,
                        },
                        RevisionCause::Ambiguous => SelectionPreparationError::PolicyAmbiguous {
                            id: reference.id.clone(),
                        },
                    })?
                }
            };
            (reference.id.clone(), revision)
        }
        None => {
            if mode != EvaluationMode::Development {
                return Err(SelectionPreparationError::PolicyIdRequired);
            }
            let ids: std::collections::BTreeSet<&PolicyId> =
                graph.policies().keys().map(|(id, _)| id).collect();
            if ids.len() != 1 {
                return Err(SelectionPreparationError::PolicyIdRequired);
            }
            let id = ids
                .into_iter()
                .next()
                .ok_or(SelectionPreparationError::PolicyIdRequired)?
                .clone();
            let revision = resolve_omitted_revision(
                graph
                    .policies()
                    .keys()
                    .filter(|(candidate, _)| candidate == &id)
                    .map(|(_, revision)| *revision),
            )
            .map_err(|cause| match cause {
                RevisionCause::Missing => SelectionPreparationError::PolicyNotFound {
                    id: id.clone(),
                    revision: None,
                },
                RevisionCause::Ambiguous => {
                    SelectionPreparationError::PolicyAmbiguous { id: id.clone() }
                }
            })?;
            (id, revision)
        }
    };
    let policy = graph
        .policies()
        .get(&(policy_id.clone(), policy_revision))
        .ok_or_else(|| SelectionPreparationError::PolicyNotFound {
            id: policy_id.clone(),
            revision: Some(policy_revision),
        })?;
    let selected: std::collections::BTreeMap<&ProfileId, &ProfileSelection> = request
        .profiles
        .iter()
        .map(|profile| (&profile.id, profile))
        .collect();
    for profile in selected.keys() {
        if !policy.profiles().contains(*profile) {
            return Err(SelectionPreparationError::ProfileNotInPolicy {
                profile: (*profile).clone(),
            });
        }
    }
    let mut profiles = Vec::with_capacity(policy.profiles().len());
    for id in policy.profiles() {
        let revision = match selected.get(id) {
            Some(selection) => match selection.revision {
                Some(revision) => revision,
                None => {
                    if mode != EvaluationMode::Development {
                        return Err(SelectionPreparationError::ProfileRevisionRequired {
                            id: id.clone(),
                        });
                    }
                    resolve_omitted_revision(
                        graph
                            .profiles()
                            .keys()
                            .filter(|(candidate, _)| candidate == id)
                            .map(|(_, revision)| *revision),
                    )
                    .map_err(|cause| match cause {
                        RevisionCause::Missing => SelectionPreparationError::ProfileNotFound {
                            id: id.clone(),
                            revision: None,
                        },
                        RevisionCause::Ambiguous => {
                            SelectionPreparationError::ProfileAmbiguous { id: id.clone() }
                        }
                    })?
                }
            },
            None => {
                if mode != EvaluationMode::Development {
                    return Err(SelectionPreparationError::ProfileSelectionRequired {
                        id: id.clone(),
                    });
                }
                resolve_omitted_revision(
                    graph
                        .profiles()
                        .keys()
                        .filter(|(candidate, _)| candidate == id)
                        .map(|(_, revision)| *revision),
                )
                .map_err(|cause| match cause {
                    RevisionCause::Missing => SelectionPreparationError::ProfileNotFound {
                        id: id.clone(),
                        revision: None,
                    },
                    RevisionCause::Ambiguous => {
                        SelectionPreparationError::ProfileAmbiguous { id: id.clone() }
                    }
                })?
            }
        };
        if !graph.profiles().contains_key(&(id.clone(), revision)) {
            return Err(SelectionPreparationError::ProfileNotFound {
                id: id.clone(),
                revision: Some(revision),
            });
        }
        let values = selected
            .get(id)
            .map(|selection| selection.values.clone())
            .unwrap_or_default();
        profiles.push(ProfileRequest::new(id.clone(), revision, values)?);
    }
    Ok(PolicyProfileRequest::new(
        request.origin,
        PolicyRef::new(policy_id, policy_revision),
        profiles,
    )?)
}

/// Why an omitted exact revision could not be resolved.
enum RevisionCause {
    /// No stored revision exists for the authority.
    Missing,
    /// More than one stored revision exists for the authority.
    Ambiguous,
}

fn resolve_omitted_revision(
    revisions: impl Iterator<Item = Revision>,
) -> Result<Revision, RevisionCause> {
    let revisions: Vec<_> = revisions.collect();
    match revisions.as_slice() {
        [revision] => Ok(*revision),
        [] => Err(RevisionCause::Missing),
        _ => Err(RevisionCause::Ambiguous),
    }
}

/// Selects and derives obligations from one typed selection request.
pub fn prepare_obligations_from_request<'a>(
    finalized: &'a FinalizedWorkspaceGraph,
    mode: EvaluationMode,
    request: &PolicySelectionRequest,
    release_context: Option<Sha256Digest>,
) -> Result<PreparedObligations<'a>, ObligationPreparationError> {
    prepare_obligations_from_authority_request(
        finalized,
        request,
        AuthorityRequest::new(mode).with_release_context(release_context),
    )
}

pub(crate) fn prepare_obligations_from_authority_request<'a>(
    finalized: &'a FinalizedWorkspaceGraph,
    request: &PolicySelectionRequest,
    authority_request: AuthorityRequest,
) -> Result<PreparedObligations<'a>, ObligationPreparationError> {
    let mode = authority_request.mode;
    let resolved = resolve_selection_request(finalized, mode, request)
        .map_err(ObligationPreparationError::SelectionPreparation)?;
    let empty = RequirementScenarioBindings::new(Vec::new()).map_err(|_| {
        ObligationPreparationError::Obligations(ObligationError::InvalidFinalizedGraph)
    })?;
    prepare_obligations_with_authority(
        finalized,
        Some(&resolved),
        None,
        request.scope_bindings().unwrap_or(&empty),
        authority_request,
    )
}

/// Selection and obligation preparation failure retaining its causal error.
#[derive(Debug)]
pub enum ObligationPreparationError {
    /// Typed selection request resolution failed.
    SelectionPreparation(SelectionPreparationError),
    /// Policy/profile selection failed under the existing engine rules.
    Selection(SelectionError),
    /// The applicability context could not be constructed.
    Applicability(ApplicabilityError),
    /// Obligation derivation failed.
    Obligations(ObligationError),
    /// A selected exact profile definition was absent from the same graph.
    MissingProfileDefinition {
        /// The missing exact profile authority.
        profile: ProfileId,
    },
}

impl Display for ObligationPreparationError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        match self {
            Self::SelectionPreparation(error) => {
                write!(formatter, "selection request preparation failed: {error}")
            }
            Self::Selection(error) => write!(formatter, "policy selection failed: {error}"),
            Self::Applicability(error) => {
                write!(formatter, "applicability context failed: {error}")
            }
            Self::Obligations(error) => write!(formatter, "obligation derivation failed: {error}"),
            Self::MissingProfileDefinition { profile } => {
                write!(
                    formatter,
                    "selected profile definition is missing: {profile}"
                )
            }
        }
    }
}

impl Error for ObligationPreparationError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::SelectionPreparation(error) => Some(error),
            Self::Selection(error) => Some(error),
            Self::Applicability(error) => Some(error),
            Self::Obligations(error) => Some(error),
            Self::MissingProfileDefinition { .. } => None,
        }
    }
}

/// Prepares the exact selected policy/profiles, applicability context, and
/// derived obligations for one explicit evaluation mode and authority input.
///
/// A protected mode never accepts the development default: the engine rejects a
/// missing explicit selection and any authority origin too weak for the mode,
/// so this operation cannot derive protected authority from the caller's name.
pub fn prepare_obligations<'a>(
    finalized: &'a FinalizedWorkspaceGraph,
    mode: EvaluationMode,
    explicit: Option<&PolicyProfileRequest>,
    development_default: Option<&PolicyProfileRequest>,
    release_context: Option<Sha256Digest>,
) -> Result<PreparedObligations<'a>, ObligationPreparationError> {
    let empty = RequirementScenarioBindings::new(Vec::new()).map_err(|_| {
        ObligationPreparationError::Obligations(ObligationError::InvalidFinalizedGraph)
    })?;
    prepare_obligations_with_scope_bindings(
        finalized,
        mode,
        explicit,
        development_default,
        release_context,
        &empty,
    )
}

/// Prepares exact checked scopes with explicit bindings from the calling use
/// case's authority input. This pure operation grants no trust conclusion.
pub fn prepare_obligations_with_scope_bindings<'a>(
    finalized: &'a FinalizedWorkspaceGraph,
    mode: EvaluationMode,
    explicit: Option<&PolicyProfileRequest>,
    development_default: Option<&PolicyProfileRequest>,
    release_context: Option<Sha256Digest>,
    scope_bindings: &RequirementScenarioBindings,
) -> Result<PreparedObligations<'a>, ObligationPreparationError> {
    prepare_obligations_with_authority(
        finalized,
        explicit,
        development_default,
        scope_bindings,
        AuthorityRequest::new(mode).with_release_context(release_context),
    )
}

fn prepare_obligations_with_authority<'a>(
    finalized: &'a FinalizedWorkspaceGraph,
    explicit: Option<&PolicyProfileRequest>,
    development_default: Option<&PolicyProfileRequest>,
    scope_bindings: &RequirementScenarioBindings,
    request: AuthorityRequest,
) -> Result<PreparedObligations<'a>, ObligationPreparationError> {
    prepare_obligations_with_cache(
        finalized,
        explicit,
        development_default,
        scope_bindings,
        request,
        &DEVELOPMENT_DERIVATIONS,
    )
}

struct PreparedDerivation {
    applicability: ApplicabilityContext,
    derivation: ObligationDerivation,
    universe: RequiredUniverse,
}

type DerivationCache = Mutex<PreparationCache<PreparedDerivation>>;
static DEVELOPMENT_DERIVATIONS: DerivationCache = Mutex::new(PreparationCache::new());

fn prepare_obligations_with_cache<'a>(
    finalized: &'a FinalizedWorkspaceGraph,
    explicit: Option<&PolicyProfileRequest>,
    development_default: Option<&PolicyProfileRequest>,
    scope_bindings: &RequirementScenarioBindings,
    request: AuthorityRequest,
    cache: &DerivationCache,
) -> Result<PreparedObligations<'a>, ObligationPreparationError> {
    let graph = finalized.graph();
    let selection = select_policy_profiles(graph, request.mode, explicit, development_default)
        .map_err(ObligationPreparationError::Selection)?;
    let applicability = applicability_context(graph, &selection)?;
    let release_context = request.release_context();
    let cacheable = selection.mode() == EvaluationMode::Development
        && selection.origin() == AuthorityOrigin::CandidateLocal
        && release_context.is_none()
        && request.release_phase_record().is_none();
    let matches = |entry: &PreparedDerivation| {
        entry.universe.policy() == selection.policy()
            && entry.universe.profiles() == selection.profiles()
            && entry.universe.scope_bindings() == scope_bindings
            && entry.applicability == applicability
            && entry.universe.matches_graph(finalized)
    };
    let cached = if cacheable {
        cache.lock().ok().and_then(|entries| entries.get(matches))
    } else {
        None
    };
    let (derivation, universe) = if let Some(entry) = cached {
        (entry.derivation.clone(), entry.universe.clone())
    } else {
        let (derivation, universe) = if let (Some(context), Some(record)) =
            (release_context, request.release_phase_record())
        {
            eqm_engine::derive_obligations_and_universe_for_release_phase(
                finalized,
                &selection,
                &applicability,
                context,
                record,
                scope_bindings,
            )
            .map_err(ObligationPreparationError::Obligations)?
        } else {
            let derivation = derive_obligations_with_scope_bindings(
                finalized,
                &selection,
                &applicability,
                release_context,
                scope_bindings,
            )
            .map_err(ObligationPreparationError::Obligations)?;
            let universe = derive_required_universe_with_scope_bindings(
                finalized,
                &selection,
                &applicability,
                release_context,
                scope_bindings,
            )
            .map_err(ObligationPreparationError::Obligations)?;
            (derivation, universe)
        };
        if cacheable
            && let Some(weight) = retention_weight(&(&applicability, &derivation, &universe))
            && let Ok(mut entries) = cache.lock()
            && entries.get(matches).is_none()
        {
            entries.insert(
                weight,
                Arc::new(PreparedDerivation {
                    applicability: applicability.clone(),
                    derivation: derivation.clone(),
                    universe: universe.clone(),
                }),
            );
        }
        (derivation, universe)
    };
    Ok(PreparedObligations {
        evaluator_receipt: None,
        protected_expected_selections: None,
        applied_transition: None,
        verifiers: Default::default(),
        selection,
        applicability,
        derivation,
        universe,
    })
}

/// Builds the complete applicability context for one exact selection from the
/// same immutable graph, rejecting a missing exact profile definition.
pub fn applicability_context(
    graph: &WorkspaceGraph,
    selection: &SelectedPolicyProfiles<'_>,
) -> Result<ApplicabilityContext, ObligationPreparationError> {
    let mut inputs = Vec::with_capacity(selection.profiles().len());
    for selected in selection.profiles().values() {
        let definition = graph
            .profiles()
            .get(&(selected.id().clone(), selected.revision()))
            .ok_or_else(|| ObligationPreparationError::MissingProfileDefinition {
                profile: selected.id().clone(),
            })?;
        inputs.push((definition, selected.values()));
    }
    ApplicabilityContext::from_profiles(inputs).map_err(ObligationPreparationError::Applicability)
}

#[cfg(test)]
mod cache_tests {
    use super::*;
    use std::error::Error;

    #[test]
    fn seeded_warm_scope_matches_cold_canonical_obligation_identities() -> Result<(), Box<dyn Error>>
    {
        let variants = crate::session::tests::prepared_graph_variants()?;
        let authority = AuthorityRequest::new(EvaluationMode::Development);
        let bindings = RequirementScenarioBindings::new(Vec::new())?;
        let mut seed = 0x4551_4d31_8900_u64;
        for round in 0..48 {
            seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
            let session = &variants[(seed >> 32) as usize % variants.len()];
            let graph = session.finalized();
            let region = [None, Some("us"), Some("eu")][(seed >> 48) as usize % 3];
            let request = PolicySelectionRequest::development(
                None,
                vec![ProfileSelection::new(
                    "audience.default".parse()?,
                    None,
                    vec![("region".parse()?, region.map(str::parse).transpose()?)],
                )],
            );

            let (_, first) = crate::query::prepare_development_scope(graph, &request)?;
            let (warm, repeated) = crate::query::prepare_development_scope(graph, &request)?;
            let selected = resolve_selection_request(graph, EvaluationMode::Development, &request)?;
            let reference = prepare_obligations_with_cache(
                graph,
                Some(&selected),
                None,
                &bindings,
                authority,
                &Mutex::new(PreparationCache::new()),
            )?;
            let expected = crate::prepare_expected_selections(graph, &reference, None)?;
            let cold = crate::prepare_obligation_identities(graph, &expected)?;
            assert_eq!(warm.derivation(), reference.derivation(), "sample {round}");
            assert_eq!(warm.universe(), reference.universe(), "sample {round}");
            assert_eq!(first.identities(), cold.identities(), "sample {round}");
            assert_eq!(repeated.identities(), cold.identities(), "sample {round}");
        }
        Ok(())
    }

    #[test]
    fn obligation_cache_reuses_only_the_exact_checked_graph_and_selection()
    -> Result<(), Box<dyn Error>> {
        let variants = crate::session::tests::prepared_graph_variants()?;
        let cache = Mutex::new(PreparationCache::new());
        let authority = AuthorityRequest::new(EvaluationMode::Development);
        let bindings = RequirementScenarioBindings::new(Vec::new())?;
        let request = PolicySelectionRequest::development(None, Vec::new());
        let mut preceding = None;
        for (index, session) in variants.iter().enumerate() {
            let graph = session.finalized();
            let selected = resolve_selection_request(graph, EvaluationMode::Development, &request)?;
            let cold = prepare_obligations_with_cache(
                graph,
                Some(&selected),
                None,
                &bindings,
                authority,
                &cache,
            )?;
            let warm = prepare_obligations_with_cache(
                graph,
                Some(&selected),
                None,
                &bindings,
                authority,
                &cache,
            )?;
            let reference = prepare_obligations_with_cache(
                graph,
                Some(&selected),
                None,
                &bindings,
                authority,
                &Mutex::new(PreparationCache::new()),
            )?;
            assert_eq!(warm.derivation(), reference.derivation());
            assert_eq!(warm.universe(), reference.universe());
            assert!(std::ptr::eq(
                cold.universe().obligations(),
                warm.universe().obligations()
            ));
            assert!(!std::ptr::eq(
                cold.universe().obligations(),
                reference.universe().obligations()
            ));
            if let Some(previous) = &preceding {
                assert_ne!(cold.universe(), previous);
            }
            preceding = Some(cold.universe().clone());
            assert_eq!(
                cache.lock().map_err(|_| "obligation cache lock")?.len(),
                index + 1
            );
        }

        let graph = variants.last().ok_or("fixture graph")?.finalized();
        let profile = ProfileSelection::new(
            "audience.default".parse()?,
            None,
            vec![("region".parse()?, Some("us".parse()?))],
        );
        let alternate = PolicySelectionRequest::development(None, vec![profile]);
        let selected = resolve_selection_request(graph, EvaluationMode::Development, &alternate)?;
        let changed = prepare_obligations_with_cache(
            graph,
            Some(&selected),
            None,
            &bindings,
            authority,
            &cache,
        )?;
        assert_ne!(changed.universe(), &preceding.ok_or("previous scope")?);
        let repeated = prepare_obligations_with_cache(
            graph,
            Some(&selected),
            None,
            &bindings,
            authority,
            &cache,
        )?;
        assert!(std::ptr::eq(
            changed.universe().obligations(),
            repeated.universe().obligations()
        ));
        Ok(())
    }
}
