//! Exact identity of a verification context for stored receipt references.
//!
//! Storage binds a receipt to the digest of its independently expected
//! verification context. The digest identifies the context only; it grants no
//! trust, and a stored receipt stays a claim until it is verified again.

mod adapter;
#[cfg(any(
    all(target_os = "macos", target_arch = "aarch64"),
    all(target_os = "linux", target_arch = "x86_64")
))]
pub mod decision_signing;
mod eligibility;
mod inputs;
#[cfg(any(
    all(target_os = "macos", target_arch = "aarch64"),
    all(target_os = "linux", target_arch = "x86_64")
))]
pub(crate) use inputs::{checked_runtime_v1, checked_runtime_v2};
#[cfg(any(
    all(target_os = "macos", target_arch = "aarch64"),
    all(target_os = "linux", target_arch = "x86_64")
))]
pub(crate) mod provenance;
mod signer;
mod sigstore;
pub(crate) use adapter::checked_reference_objects;

pub use adapter::{
    AdapterVerification, EvidenceVerifier, HistoricalVerificationReport, VerificationCoordinates,
    VerificationError, VerificationMaterial, VerificationMaterialRole, VerificationOriginals,
    VerificationPolicy, VerificationReport, VerificationRequest, verify_historical_input,
    verify_protected_input,
};
pub use eligibility::{MaterialValidity, VerificationEligibility};
pub use signer::{
    SignerAuthorization, SignerIdentityKind, SignerPurpose, grouped_signer_scope_digest,
};
pub use sigstore::{SigstoreBundleVerifier, SigstoreEvidenceVerifier, SigstoreVerificationError};

use crate::{PreparedObligationIdentities, PreparedObligations};
use eqm_domain::Sha256Digest;
use eqm_engine::{CoverageSubjectManifest, ObligationKey, VerificationBinding, VerificationObject};
use eqm_protocol::canonical_evidence_subject_v2;

/// A verification context could not be identified exactly.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum VerificationBindingDigestError {
    /// The exact evidence subject has no valid canonical representation.
    Subject,
    /// A protected receipt belongs to a different trust or release context.
    EvaluatorContext,
}

impl std::fmt::Display for VerificationBindingDigestError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Subject => formatter.write_str("verification subject is not canonical"),
            Self::EvaluatorContext => {
                formatter.write_str("verification differs from protected evaluator context")
            }
        }
    }
}

impl std::error::Error for VerificationBindingDigestError {}

/// One exact context member: a tag and its bytes.
fn member(buffer: &mut Vec<u8>, tag: u8, bytes: &[u8]) {
    buffer.push(tag);
    buffer.extend_from_slice(&(bytes.len() as u32).to_be_bytes());
    buffer.extend_from_slice(bytes);
}

fn text(buffer: &mut Vec<u8>, tag: u8, value: &str) {
    member(buffer, tag, value.as_bytes());
}

fn digest(buffer: &mut Vec<u8>, tag: u8, value: Sha256Digest) {
    member(buffer, tag, value.to_string().as_bytes());
}

fn optional(buffer: &mut Vec<u8>, tag: u8, value: Option<Sha256Digest>) {
    match value {
        Some(value) => digest(buffer, tag, value),
        None => member(buffer, tag, &[]),
    }
}

/// Hashes one exact verification context.
///
/// Every typed member is encoded in a fixed order with length-prefixed bytes,
/// so no member can absorb its neighbour. Grouped participants are encoded in
/// their sorted order and subject assignments in the manifest's stored order.
pub fn verification_binding_digest(
    binding: &VerificationBinding,
) -> Result<Sha256Digest, VerificationBindingDigestError> {
    let mut buffer = Vec::new();
    let (tag, object) = match &binding.object {
        VerificationObject::Evidence(value) => (1, value.as_digest()),
        VerificationObject::Candidate(value) => (2, *value),
        VerificationObject::Release(value) => (3, *value),
        VerificationObject::Runtime(value) => (4, *value),
        VerificationObject::Inventory(value) => (5, *value),
        VerificationObject::EvidenceV1(value) => (19, *value),
    };
    digest(&mut buffer, tag, object);
    digest(&mut buffer, 6, binding.obligation.as_digest());
    let subject = canonical_evidence_subject_v2(&binding.subject)
        .map_err(|_| VerificationBindingDigestError::Subject)?;
    digest(&mut buffer, 7, Sha256Digest::hash_content(&subject));
    match &binding.grouped_subjects {
        Some(grouped) => grouped_members(&mut buffer, grouped),
        None => member(&mut buffer, 8, &[]),
    }
    digest(&mut buffer, 15, binding.trust_configuration.as_digest());
    member(
        &mut buffer,
        16,
        &binding
            .evaluated_at
            .unix_seconds()
            .to_be_bytes()
            .iter()
            .copied()
            .chain(binding.evaluated_at.subsec_nanos().to_be_bytes())
            .collect::<Vec<_>>(),
    );
    Ok(Sha256Digest::hash_content(&buffer))
}

/// Identifies the exact operator-selected primary and grouped subjects.
pub fn verification_subject_digest(
    subject: &eqm_domain::EvidenceSubject,
    grouped: Option<&CoverageSubjectManifest>,
) -> Result<Sha256Digest, VerificationBindingDigestError> {
    let bytes = canonical_evidence_subject_v2(subject)
        .map_err(|_| VerificationBindingDigestError::Subject)?;
    let mut buffer = Vec::new();
    member(&mut buffer, 0, b"eqm:verification-subject:v1");
    digest(&mut buffer, 1, Sha256Digest::hash_content(&bytes));
    match grouped {
        Some(grouped) => digest(&mut buffer, 2, grouped_signer_scope_digest(grouped)),
        None => member(&mut buffer, 2, &[]),
    }
    Ok(Sha256Digest::hash_content(&buffer))
}

/// Binds a protected receipt coordinate to its checked evaluator provenance.
///
/// Existing historical receipt identities retain their original representation.
/// Protected recording uses this identity when an evaluator receipt is required.
pub fn protected_verification_binding_digest(
    binding: &VerificationBinding,
    preparation: &PreparedObligations<'_>,
    identities: &PreparedObligationIdentities,
    coordinate: &ObligationKey,
) -> Result<Sha256Digest, VerificationBindingDigestError> {
    let evaluator = preparation
        .evaluator_receipt()
        .ok_or(VerificationBindingDigestError::EvaluatorContext)?;
    let frozen = preparation
        .protected_expected_selections
        .as_ref()
        .ok_or(VerificationBindingDigestError::EvaluatorContext)?;
    if frozen.universe() != identities.universe()
        || identities.evaluator_receipt() != Some(evaluator.digest())
        || !identities
            .identities()
            .get(coordinate)
            .is_some_and(|identity| identity.digest() == binding.obligation)
        || binding.trust_configuration != evaluator.trust_configuration()
        || matches!(
            &binding.object,
            VerificationObject::Release(digest)
                if evaluator.request().release_record_reference() != Some(*digest)
        )
    {
        return Err(VerificationBindingDigestError::EvaluatorContext);
    }
    let mut bytes = Vec::new();
    member(&mut bytes, 0, b"eqm:protected-verification-binding:v1");
    digest(&mut bytes, 1, verification_binding_digest(binding)?);
    digest(&mut bytes, 2, evaluator.digest());
    Ok(Sha256Digest::hash_content(&bytes))
}

fn grouped_members(buffer: &mut Vec<u8>, grouped: &CoverageSubjectManifest) {
    text(buffer, 8, grouped.subjects.id().as_str());
    member(buffer, 9, &grouped.subjects.revision().get().to_be_bytes());
    for assignment in grouped.subjects.assignments() {
        text(buffer, 10, assignment.occurrence().as_str());
        text(buffer, 11, assignment.repository().as_str());
        text(buffer, 12, assignment.source_commit().as_str());
        optional(buffer, 13, assignment.source_content());
        match (
            assignment.target_configuration(),
            assignment.provider_configuration(),
        ) {
            (Some(target), None) => digest(buffer, 14, target.as_digest()),
            (None, Some(provider)) => digest(buffer, 15, provider.as_digest()),
            (None, None) => member(buffer, 14, &[]),
            (Some(_), Some(_)) => member(buffer, 16, &[]),
        }
        match assignment.build_id() {
            Some(build) => text(buffer, 17, build.as_str()),
            None => member(buffer, 17, &[]),
        }
        optional(buffer, 18, assignment.artifact_digest());
    }
    for participant in &grouped.participants {
        text(buffer, 20, participant.occurrence().as_str());
        text(buffer, 21, participant.role().as_str());
        match participant.subject() {
            eqm_domain::ScenarioSubject::Target(target) => text(buffer, 22, target.as_str()),
            eqm_domain::ScenarioSubject::Provider(provider) => {
                text(buffer, 23, provider.as_str());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use eqm_domain::{
        EvidenceScopeSubject, EvidenceSubject, ObligationDigest, OccurrenceId,
        ProviderConfigurationDigest, RepositoryIdentity, Revision, RoleId, ScenarioParticipant,
        ScenarioSubject, SelectorText, SemanticEvidenceDigest, SourceCommit, SubjectAssignment,
        SubjectManifest, TargetConfigurationDigest, TargetId, TrustConfigurationDigest, UtcInstant,
    };
    use std::error::Error;
    use std::sync::Arc;

    type BoxError = Box<dyn Error>;

    fn subject() -> Result<EvidenceSubject, BoxError> {
        Ok(EvidenceSubject::new(
            "https://example.com/fixture".parse()?,
            Sha256Digest::hash_content(b"fixture"),
            EvidenceScopeSubject::Target(TargetId::new("web")?),
            "a".repeat(40).parse::<SourceCommit>()?,
            None,
            None,
            TargetConfigurationDigest::hash_content(b"configuration").as_digest(),
        ))
    }

    fn binding() -> Result<VerificationBinding, BoxError> {
        Ok(VerificationBinding {
            object: VerificationObject::Evidence(SemanticEvidenceDigest::hash_content(
                b"assertion",
            )),
            obligation: ObligationDigest::hash_content(b"obligation"),
            subject: subject()?,
            grouped_subjects: None,
            trust_configuration: TrustConfigurationDigest::hash_content(b"trust"),
            evaluated_at: "2026-01-01T00:00:00.123456789Z".parse::<UtcInstant>()?,
        })
    }

    #[test]
    fn binding_digest_changes_with_every_exact_member() -> Result<(), BoxError> {
        let base = binding()?;
        let object = match base.object {
            VerificationObject::Evidence(digest) => digest.as_digest(),
            _ => unreachable!(),
        };
        let other_subject = VerificationBinding {
            subject: EvidenceSubject::new(
                base.subject.repository().clone(),
                base.subject.repository_id_digest(),
                base.subject.scope().clone(),
                "b".repeat(40).parse::<SourceCommit>()?,
                None,
                None,
                base.subject.target_configuration_digest(),
            ),
            ..base.clone()
        };
        let later = VerificationBinding {
            evaluated_at: "2026-01-01T00:00:00.123456790Z".parse::<UtcInstant>()?,
            ..base.clone()
        };
        let other_trust = VerificationBinding {
            trust_configuration: TrustConfigurationDigest::hash_content(b"other trust"),
            ..base.clone()
        };
        let other_obligation = VerificationBinding {
            obligation: ObligationDigest::hash_content(b"other obligation"),
            ..base.clone()
        };
        let kinds = [
            VerificationObject::Candidate(object),
            VerificationObject::Release(object),
            VerificationObject::Runtime(object),
            VerificationObject::Inventory(object),
        ];
        let mut digests = vec![
            verification_binding_digest(&base)?,
            verification_binding_digest(&other_subject)?,
            verification_binding_digest(&later)?,
            verification_binding_digest(&other_trust)?,
            verification_binding_digest(&other_obligation)?,
        ];
        for object in kinds {
            let kind = VerificationBinding {
                object,
                ..base.clone()
            };
            digests.push(verification_binding_digest(&kind)?);
        }
        for (index, left) in digests.iter().enumerate() {
            for right in &digests[index + 1..] {
                assert_ne!(left, right);
            }
        }
        Ok(())
    }

    #[test]
    fn independently_built_equal_bindings_share_one_digest() -> Result<(), BoxError> {
        let first = binding()?;
        let second = binding()?;
        assert_eq!(first, second);
        assert_eq!(
            verification_binding_digest(&first)?,
            verification_binding_digest(&second)?
        );
        Ok(())
    }

    #[test]
    fn grouped_assignments_and_participants_are_bound_exactly() -> Result<(), BoxError> {
        let repository: RepositoryIdentity = "https://example.com/fixture".parse()?;
        let assignment = SubjectAssignment::new(
            OccurrenceId::new("web")?,
            repository.clone(),
            "a".repeat(40).parse::<SourceCommit>()?,
            None,
            Some(TargetConfigurationDigest::hash_content(b"configuration")),
            None,
            None,
            None,
        )?;
        let other = SubjectAssignment::new(
            OccurrenceId::new("api")?,
            repository,
            "b".repeat(40).parse::<SourceCommit>()?,
            Some(Sha256Digest::hash_content(b"source content")),
            None,
            Some(ProviderConfigurationDigest::hash_content(b"provider")),
            Some(SelectorText::new("build.7")?),
            Some(Sha256Digest::hash_content(b"artifact")),
        )?;
        let actor = ScenarioParticipant::new(
            OccurrenceId::new("web")?,
            RoleId::new("actor")?,
            ScenarioSubject::Target(TargetId::new("web")?),
        );
        let provider = ScenarioParticipant::new(
            OccurrenceId::new("mail")?,
            RoleId::new("provider")?,
            ScenarioSubject::Provider(eqm_domain::ProviderId::new("provider.mail")?),
        );
        let grouped = |assignments: Vec<SubjectAssignment>,
                       participants: Vec<ScenarioParticipant>|
         -> Result<VerificationBinding, BoxError> {
            Ok(VerificationBinding {
                grouped_subjects: Some(Arc::new(CoverageSubjectManifest {
                    participants: participants.into_iter().collect(),
                    subjects: SubjectManifest::new(
                        SelectorText::new("fixture.subjects")?,
                        Revision::new(1)?,
                        assignments,
                    )?,
                })),
                ..binding()?
            })
        };
        let approved = grouped(vec![assignment.clone()], vec![actor.clone()])?;
        let changed_assignment = SubjectAssignment::new(
            assignment.occurrence().clone(),
            assignment.repository().clone(),
            "c".repeat(40).parse::<SourceCommit>()?,
            assignment.source_content(),
            assignment.target_configuration(),
            assignment.provider_configuration(),
            assignment.build_id().cloned(),
            assignment.artifact_digest(),
        )?;
        let changed = grouped(vec![changed_assignment], vec![actor.clone()])?;
        let approved_group = approved
            .grouped_subjects
            .as_deref()
            .ok_or("approved group")?;
        let changed_group = changed.grouped_subjects.as_deref().ok_or("changed group")?;
        assert_eq!(approved_group.subjects.id(), changed_group.subjects.id());
        assert_eq!(
            approved_group.subjects.revision(),
            changed_group.subjects.revision()
        );
        let grant = SignerAuthorization {
            signer: SelectorText::new("fixture signer")?,
            identity_kind: SignerIdentityKind::Email,
            issuer: SelectorText::new("fixture issuer")?,
            repository: approved.subject.repository().clone(),
            repository_id: approved.subject.repository_id_digest(),
            scope: approved.subject.scope().clone(),
            grouped_manifest: Some(grouped_signer_scope_digest(approved_group)),
            purpose: SignerPurpose::Evidence,
        };
        assert!(grant.permits(&approved));
        assert!(!grant.permits(&changed));
        let digests = [
            verification_binding_digest(&approved)?,
            verification_binding_digest(&grouped(
                vec![assignment.clone(), other],
                vec![actor.clone()],
            )?)?,
            verification_binding_digest(&grouped(vec![assignment], vec![actor, provider])?)?,
            verification_binding_digest(&binding()?)?,
        ];
        for (index, left) in digests.iter().enumerate() {
            for right in &digests[index + 1..] {
                assert_ne!(left, right);
            }
        }
        Ok(())
    }
}
