//! Structural claims for the exact release promotion boundary.
//!
//! These values validate internal consistency. Protected approval and current
//! acceptance are established separately by the application.

use crate::{
    OccurrenceId, ReleaseChannel, RepositoryIdentity, Revision, SelectorText, Sha256Digest,
    SourceCommit, SubjectAssignment, SubjectManifest, UtcInstantV2, WaiverId,
};
use std::error::Error;
use std::fmt::{self, Display, Formatter};

/// A target or provider configuration reference claimed by an authorization subject.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ReleaseAuthorizationSubjectConfigurationClaim {
    /// Claimed target configuration digest.
    Target(Sha256Digest),
    /// Claimed provider configuration digest.
    Provider(Sha256Digest),
}

/// One complete participant assignment claimed by an authorization request.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ReleaseAuthorizationSubjectClaim {
    /// Exact participant occurrence.
    pub occurrence: OccurrenceId,
    /// Claimed repository identity.
    pub repository: RepositoryIdentity,
    /// Claimed source commit.
    pub source_commit: SourceCommit,
    /// Claimed source content digest.
    pub source_content: Sha256Digest,
    /// Claimed target or provider configuration reference.
    pub configuration: ReleaseAuthorizationSubjectConfigurationClaim,
    /// Claimed build identity.
    pub build_id: SelectorText,
    /// Claimed artifact digest.
    pub artifact: Sha256Digest,
}

impl ReleaseAuthorizationSubjectClaim {
    /// Projects a complete subject assignment into structural claims.
    pub fn from_assignment(
        assignment: &SubjectAssignment,
    ) -> Result<Self, ReleaseAuthorizationError> {
        use ReleaseAuthorizationError::IncompleteSubjects;
        use ReleaseAuthorizationSubjectConfigurationClaim::{Provider, Target};
        let configuration = match (
            assignment.target_configuration(),
            assignment.provider_configuration(),
        ) {
            (Some(digest), None) => Target(digest.as_digest()),
            (None, Some(digest)) => Provider(digest.as_digest()),
            _ => return Err(IncompleteSubjects),
        };
        Ok(Self {
            occurrence: assignment.occurrence().clone(),
            repository: assignment.repository().clone(),
            source_commit: assignment.source_commit().clone(),
            source_content: assignment.source_content().ok_or(IncompleteSubjects)?,
            configuration,
            build_id: assignment.build_id().ok_or(IncompleteSubjects)?.clone(),
            artifact: assignment.artifact_digest().ok_or(IncompleteSubjects)?,
        })
    }
}

/// A nonempty, uniquely keyed manifest of complete release subject claims.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ReleaseAuthorizationSubjectManifest {
    id: SelectorText,
    revision: Revision,
    assignments: Vec<ReleaseAuthorizationSubjectClaim>,
}

impl ReleaseAuthorizationSubjectManifest {
    /// Validates the claimed occurrence keys and orders rows by occurrence.
    pub fn new(
        id: SelectorText,
        revision: Revision,
        mut assignments: Vec<ReleaseAuthorizationSubjectClaim>,
    ) -> Result<Self, ReleaseAuthorizationError> {
        if assignments.is_empty() {
            return Err(ReleaseAuthorizationError::SubjectsRequired);
        }
        assignments.sort_unstable_by(|left, right| left.occurrence.cmp(&right.occurrence));
        if assignments
            .windows(2)
            .any(|pair| pair[0].occurrence == pair[1].occurrence)
        {
            return Err(ReleaseAuthorizationError::DuplicateSubjectOccurrence);
        }
        Ok(Self {
            id,
            revision,
            assignments,
        })
    }

    /// Projects a complete domain subject manifest into structural claims.
    pub fn from_manifest(manifest: &SubjectManifest) -> Result<Self, ReleaseAuthorizationError> {
        let assignments = manifest
            .assignments()
            .iter()
            .map(ReleaseAuthorizationSubjectClaim::from_assignment)
            .collect::<Result<_, _>>()?;
        Self::new(manifest.id().clone(), manifest.revision(), assignments)
    }

    /// Returns the claimed manifest identity.
    #[must_use]
    pub const fn id(&self) -> &SelectorText {
        &self.id
    }

    /// Returns the claimed manifest revision.
    #[must_use]
    pub const fn revision(&self) -> Revision {
        self.revision
    }

    /// Returns the complete claim rows in occurrence order.
    #[must_use]
    pub fn assignments(&self) -> &[ReleaseAuthorizationSubjectClaim] {
        &self.assignments
    }
}

/// One exact artifact to promote for an occurrence in the subject manifest.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ReleasePromotionArtifact {
    /// Occurrence to promote.
    pub occurrence: OccurrenceId,
    /// Exact artifact digest for the occurrence.
    pub artifact: Sha256Digest,
}

/// One exact contributing deviation that the request permits.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ReleaseDeviation {
    /// Claimed obligation identity.
    pub obligation: Sha256Digest,
    /// Waiver applied to that obligation.
    pub waiver: WaiverId,
    /// Exact protected waiver approval identity.
    pub approval: Sha256Digest,
}

/// Typed input for the structurally validated release request.
/// Digest references remain raw claims and must be matched against independent inputs.
///
/// ```compile_fail
/// fn trust_claim(terms: &eqm_domain::ReleaseAuthorizationRequestInput) {
///     let _: eqm_domain::AuthorityDigest = terms.authority;
/// }
/// ```
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ReleaseAuthorizationRequestInput {
    /// Exact candidate readiness decision, including role-bearing scope.
    pub decision: Sha256Digest,
    /// Claimed phase context of the candidate readiness decision.
    pub readiness_context: Sha256Digest,
    /// Claimed protected authority bound to the decision.
    pub authority: Sha256Digest,
    /// Exact protected evaluator receipt identity.
    pub evaluator_receipt: Sha256Digest,
    /// Claimed policy and profile selection.
    pub policy_selection: Sha256Digest,
    /// Claimed trust configuration identity.
    pub trust_configuration: Sha256Digest,
    /// Complete subject claims for the decision, including non-promoted participants.
    pub subjects: ReleaseAuthorizationSubjectManifest,
    /// Explicit nonempty subset of the manifest's artifacts to promote.
    pub artifacts: Vec<ReleasePromotionArtifact>,
    /// Exact planned deployment identity.
    pub promotion: SelectorText,
    /// Exact deployment destination.
    pub destination: SelectorText,
    /// Exact release channel.
    pub channel: ReleaseChannel,
    /// Inclusive validity start.
    pub valid_from: UtcInstantV2,
    /// Exclusive validity end.
    pub valid_until: UtcInstantV2,
    /// Exact permitted deviations, with at most one approval per obligation.
    pub allowed_deviations: Vec<ReleaseDeviation>,
}

/// Structurally validated release terms. Holding this request grants no permission.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ReleaseAuthorizationRequest {
    terms: ReleaseAuthorizationRequestInput,
}

impl ReleaseAuthorizationRequest {
    /// Validates the interval, complete subjects, promoted subset, and deviation keys.
    pub fn new(
        mut input: ReleaseAuthorizationRequestInput,
    ) -> Result<Self, ReleaseAuthorizationError> {
        use ReleaseAuthorizationError::*;
        if input.valid_from >= input.valid_until {
            return Err(InvalidInterval);
        }
        if input.artifacts.is_empty() {
            return Err(ArtifactsRequired);
        }
        input
            .artifacts
            .sort_unstable_by(|left, right| left.occurrence.cmp(&right.occurrence));
        if input
            .artifacts
            .windows(2)
            .any(|pair| pair[0].occurrence == pair[1].occurrence)
        {
            return Err(DuplicateArtifactOccurrence);
        }
        let assignments = input.subjects.assignments();
        for artifact in &input.artifacts {
            let index = assignments
                .binary_search_by(|subject| subject.occurrence.cmp(&artifact.occurrence))
                .map_err(|_| UnknownArtifactOccurrence)?;
            if assignments[index].artifact != artifact.artifact {
                return Err(ArtifactMismatch);
            }
        }
        input
            .allowed_deviations
            .sort_unstable_by_key(|deviation| deviation.obligation);
        if input
            .allowed_deviations
            .windows(2)
            .any(|pair| pair[0].obligation == pair[1].obligation)
        {
            return Err(DuplicateDeviationObligation);
        }
        Ok(Self { terms: input })
    }

    /// Returns terms ordered by subject and artifact occurrence and by deviation obligation.
    #[must_use]
    pub const fn terms(&self) -> &ReleaseAuthorizationRequestInput {
        &self.terms
    }
}

/// Structurally validated claims in a release authorization record.
/// The referenced current evaluation and approval require independent checks.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ReleaseAuthorizationRecord {
    request: ReleaseAuthorizationRequest,
    current_evaluation: Sha256Digest,
    approval: Sha256Digest,
    issued_at: UtcInstantV2,
}

impl ReleaseAuthorizationRecord {
    /// Constructs record claims with an issuance instant before the validity end.
    pub fn new(
        request: ReleaseAuthorizationRequest,
        current_evaluation: Sha256Digest,
        approval: Sha256Digest,
        issued_at: UtcInstantV2,
    ) -> Result<Self, ReleaseAuthorizationError> {
        if issued_at >= request.terms().valid_until {
            return Err(ReleaseAuthorizationError::IssuedAtOrAfterValidityEnd);
        }
        Ok(Self {
            request,
            current_evaluation,
            approval,
            issued_at,
        })
    }

    /// Returns the exact request copied into this record.
    #[must_use]
    pub const fn request(&self) -> &ReleaseAuthorizationRequest {
        &self.request
    }

    /// Returns the request's validated terms.
    #[must_use]
    pub const fn terms(&self) -> &ReleaseAuthorizationRequestInput {
        self.request.terms()
    }

    /// Returns the claimed current evaluation identity.
    #[must_use]
    pub const fn current_evaluation(&self) -> Sha256Digest {
        self.current_evaluation
    }

    /// Returns the claimed protected approval identity.
    #[must_use]
    pub const fn approval(&self) -> Sha256Digest {
        self.approval
    }

    /// Returns the claimed issuance instant.
    #[must_use]
    pub const fn issued_at(&self) -> UtcInstantV2 {
        self.issued_at
    }
}

/// Structurally invalid release authorization terms or record claims.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ReleaseAuthorizationError {
    /// The interval must start strictly before it ends.
    InvalidInterval,
    /// No subject claims were declared.
    SubjectsRequired,
    /// More than one subject names the same occurrence.
    DuplicateSubjectOccurrence,
    /// A subject projected from an assignment is missing a required axis.
    IncompleteSubjects,
    /// The request needs at least one artifact to promote.
    ArtifactsRequired,
    /// One occurrence was selected for promotion more than once.
    DuplicateArtifactOccurrence,
    /// A selected occurrence was absent from the subject manifest.
    UnknownArtifactOccurrence,
    /// The selected artifact digest differed from the manifest assignment.
    ArtifactMismatch,
    /// More than one deviation names the same obligation.
    DuplicateDeviationObligation,
    /// The issuance instant is at or after the exclusive validity end.
    IssuedAtOrAfterValidityEnd,
}

impl Display for ReleaseAuthorizationError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::InvalidInterval => "release validity must start before it ends",
            Self::SubjectsRequired => "release authorization requires at least one subject",
            Self::DuplicateSubjectOccurrence => "a release subject occurrence is duplicated",
            Self::IncompleteSubjects => "release authorization requires complete subjects",
            Self::ArtifactsRequired => {
                "release authorization requires at least one promoted artifact"
            }
            Self::DuplicateArtifactOccurrence => "a promoted artifact occurrence is duplicated",
            Self::UnknownArtifactOccurrence => {
                "a promoted artifact occurrence is absent from the subject manifest"
            }
            Self::ArtifactMismatch => {
                "a promoted artifact digest differs from the subject manifest"
            }
            Self::DuplicateDeviationObligation => "a deviation obligation is duplicated",
            Self::IssuedAtOrAfterValidityEnd => {
                "release authorization issuance is at or after its validity end"
            }
        })
    }
}

impl Error for ReleaseAuthorizationError {}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ProviderConfigurationDigest, TargetConfigurationDigest};

    fn subject(
        name: &str,
        artifact: Option<Sha256Digest>,
    ) -> Result<SubjectAssignment, Box<dyn Error>> {
        let provider = name == "service";
        Ok(SubjectAssignment::new(
            name.parse()?,
            "https://github.com/example/repo".parse()?,
            "a".repeat(40).parse()?,
            Some(Sha256Digest::hash_content(b"source content")),
            (!provider).then(|| TargetConfigurationDigest::hash_content(name.as_bytes())),
            provider.then(|| ProviderConfigurationDigest::hash_content(name.as_bytes())),
            Some(SelectorText::new("build-1")?),
            artifact,
        )?)
    }

    fn fixture() -> Result<ReleaseAuthorizationRequestInput, Box<dyn Error>> {
        let artifact = Sha256Digest::hash_content(b"shared artifact");
        let subjects = SubjectManifest::new(
            SelectorText::new("release.subjects")?,
            Revision::new(1)?,
            vec![
                subject(
                    "service",
                    Some(Sha256Digest::hash_content(b"service artifact")),
                )?,
                subject("mobile", Some(artifact))?,
                subject("desktop", Some(artifact))?,
            ],
        )?;
        Ok(ReleaseAuthorizationRequestInput {
            decision: Sha256Digest::hash_content(b"readiness decision"),
            readiness_context: Sha256Digest::hash_content(b"readiness context claim"),
            authority: Sha256Digest::hash_content(b"operator authority claim"),
            evaluator_receipt: Sha256Digest::hash_content(b"evaluator receipt"),
            policy_selection: Sha256Digest::hash_content(b"policy selection claim"),
            trust_configuration: Sha256Digest::hash_content(b"trust configuration claim"),
            subjects: ReleaseAuthorizationSubjectManifest::from_manifest(&subjects)?,
            artifacts: vec![
                ReleasePromotionArtifact {
                    occurrence: "mobile".parse()?,
                    artifact,
                },
                ReleasePromotionArtifact {
                    occurrence: "desktop".parse()?,
                    artifact,
                },
            ],
            promotion: SelectorText::new("test-promotion-1")?,
            destination: SelectorText::new("test beta destination")?,
            channel: ReleaseChannel::Beta,
            valid_from: "2026-12-22T12:00:00Z".parse()?,
            valid_until: "2026-12-22T12:00:00.000000001Z".parse()?,
            allowed_deviations: vec![
                ReleaseDeviation {
                    obligation: Sha256Digest::hash_content(b"first obligation claim"),
                    waiver: "waiver.first".parse()?,
                    approval: Sha256Digest::hash_content(b"first approval"),
                },
                ReleaseDeviation {
                    obligation: Sha256Digest::hash_content(b"second obligation claim"),
                    waiver: "waiver.second".parse()?,
                    approval: Sha256Digest::hash_content(b"second approval"),
                },
            ],
        })
    }

    #[test]
    fn exact_terms_preserve_distinct_occurrences_and_unpromoted_subjects()
    -> Result<(), Box<dyn Error>> {
        let input = fixture()?;
        let mut permuted = input.clone();
        let mut assignments = input.subjects.assignments().to_vec();
        assignments.reverse();
        permuted.subjects = ReleaseAuthorizationSubjectManifest::new(
            input.subjects.id().clone(),
            input.subjects.revision(),
            assignments,
        )?;
        permuted.artifacts.reverse();
        permuted.allowed_deviations.reverse();
        let authority = input.authority;
        let request = ReleaseAuthorizationRequest::new(input)?;
        assert_eq!(request, ReleaseAuthorizationRequest::new(permuted)?);
        let terms = request.terms();
        assert_eq!(terms.authority, authority);
        let subjects = terms.subjects.assignments();
        assert_eq!(subjects.len(), 3);
        assert_eq!(subjects[2].occurrence.as_str(), "service");
        assert_eq!(
            subjects[2].configuration,
            ReleaseAuthorizationSubjectConfigurationClaim::Provider(
                ProviderConfigurationDigest::hash_content(b"service").as_digest(),
            ),
        );
        assert_eq!(terms.artifacts.len(), 2);
        assert_eq!(terms.artifacts[0].occurrence.as_str(), "desktop");
        assert_eq!(terms.artifacts[1].occurrence.as_str(), "mobile");
        assert_eq!(terms.artifacts[0].artifact, terms.artifacts[1].artifact);
        assert!(terms.allowed_deviations[0].obligation < terms.allowed_deviations[1].obligation);
        Ok(())
    }

    #[test]
    fn missing_substituted_and_duplicate_promotion_facts_reject() -> Result<(), Box<dyn Error>> {
        use ReleaseAuthorizationError::*;
        let input = fixture()?;
        let mut invalid = input.clone();
        invalid.artifacts.clear();
        assert_eq!(
            ReleaseAuthorizationRequest::new(invalid),
            Err(ArtifactsRequired)
        );

        let mut invalid = input.clone();
        invalid.artifacts[0].occurrence = "unassigned".parse()?;
        assert_eq!(
            ReleaseAuthorizationRequest::new(invalid),
            Err(UnknownArtifactOccurrence)
        );

        let mut invalid = input.clone();
        invalid.artifacts[0].artifact = Sha256Digest::hash_content(b"substituted artifact");
        assert_eq!(
            ReleaseAuthorizationRequest::new(invalid),
            Err(ArtifactMismatch)
        );

        let mut invalid = input.clone();
        invalid.artifacts.push(invalid.artifacts[0].clone());
        assert_eq!(
            ReleaseAuthorizationRequest::new(invalid),
            Err(DuplicateArtifactOccurrence)
        );

        assert_eq!(
            ReleaseAuthorizationSubjectManifest::new(
                input.subjects.id().clone(),
                input.subjects.revision(),
                Vec::new(),
            ),
            Err(SubjectsRequired)
        );

        let mut duplicated = input.subjects.assignments().to_vec();
        duplicated.push(duplicated[0].clone());
        assert_eq!(
            ReleaseAuthorizationSubjectManifest::new(
                input.subjects.id().clone(),
                input.subjects.revision(),
                duplicated,
            ),
            Err(DuplicateSubjectOccurrence)
        );
        assert_eq!(
            ReleaseAuthorizationSubjectClaim::from_assignment(&subject("service", None)?),
            Err(IncompleteSubjects)
        );

        let mut invalid = input.clone();
        invalid.allowed_deviations[0].obligation = input.allowed_deviations[1].obligation;
        assert_eq!(
            ReleaseAuthorizationRequest::new(invalid),
            Err(DuplicateDeviationObligation)
        );
        Ok(())
    }

    #[test]
    fn record_keeps_exact_terms_and_respects_the_exclusive_end() -> Result<(), Box<dyn Error>> {
        use ReleaseAuthorizationError::*;
        let input = fixture()?;
        let mut invalid = input.clone();
        invalid.valid_from = invalid.valid_until;
        assert_eq!(
            ReleaseAuthorizationRequest::new(invalid),
            Err(InvalidInterval)
        );
        let mut invalid = input.clone();
        invalid.valid_until = "2026-12-22T11:59:59Z".parse()?;
        assert_eq!(
            ReleaseAuthorizationRequest::new(invalid),
            Err(InvalidInterval)
        );

        let request = ReleaseAuthorizationRequest::new(input)?;
        let current = Sha256Digest::hash_content(b"current evaluation");
        let approval = Sha256Digest::hash_content(b"operator approval");
        let issued_at = "2026-12-22T11:00:00Z".parse()?;
        let record =
            ReleaseAuthorizationRecord::new(request.clone(), current, approval, issued_at)?;
        assert_eq!(record.request(), &request);
        assert_eq!(record.terms(), request.terms());
        assert_eq!(record.current_evaluation(), current);
        assert_eq!(record.approval(), approval);
        assert_eq!(record.issued_at(), issued_at);
        assert_eq!(
            ReleaseAuthorizationRecord::new(
                request.clone(),
                current,
                approval,
                request.terms().valid_until
            ),
            Err(IssuedAtOrAfterValidityEnd),
        );
        assert_eq!(
            ReleaseAuthorizationRecord::new(
                request,
                current,
                approval,
                "2026-12-22T12:00:00.000000002Z".parse()?
            ),
            Err(IssuedAtOrAfterValidityEnd),
        );
        Ok(())
    }
}
