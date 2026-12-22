//! Exact waiver approvals supplied through protected operator configuration.

use super::AuthorityConfigurationError;
use crate::trust::verification_subject_digest;
use eqm_domain::{ObligationDigest, OwnerRef, Sha256Digest, UtcInstant, Waiver, WaiverId};
use eqm_engine::{AuthorityOrigin, WaiverApproval, WaiverContext, exact_coverage_scope};
use std::collections::BTreeSet;

/// One separately approved exception, including the full declaration and exact
/// obligation context covered by the operator's approval.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProtectedWaiverApproval {
    waiver: Waiver,
    context: WaiverContext,
    approvers: BTreeSet<OwnerRef>,
    approved_at: UtcInstant,
    subject: Sha256Digest,
    approval_original: Sha256Digest,
    digest: Sha256Digest,
}

impl ProtectedWaiverApproval {
    /// Records the exact approval supplied by the protected operator and names
    /// the independent approval original by its digest.
    pub fn from_operator(
        waiver: Waiver,
        context: WaiverContext,
        approvers: BTreeSet<OwnerRef>,
        approved_at: UtcInstant,
        approval_original: Sha256Digest,
    ) -> Result<Self, AuthorityConfigurationError> {
        let scope = waiver.scope();
        let profiles = &context.coordinate.profiles;
        let exact_profiles = scope.profiles().len() == profiles.len()
            && scope.profiles().iter().all(|(id, approved)| {
                profiles.get(id).is_some_and(|selected| {
                    selected.values().len() == approved.values().len()
                        && selected.values().iter().all(|(dimension, value)| {
                            value.as_ref().is_some_and(|value| {
                                approved.values().get(dimension) == Some(value)
                            })
                        })
                })
            });
        if approved_at.calendar_date() >= waiver.expires_on()
            || !waiver.approvers().is_subset(&approvers)
            || waiver.policy() != &context.coordinate.policy
            || scope.target() != context.subject.scope()
            || scope.unit() != &context.coordinate.unit
            || scope.requirement() != &context.coordinate.requirement
            || !scope.facets().contains(&context.coordinate.facet)
            || !exact_profiles
            || !exact_coverage_scope(
                &context.coordinate,
                &context.subject,
                &context.target,
                context.subjects.as_ref(),
            )
        {
            return Err(AuthorityConfigurationError::InvalidWaiverApproval);
        }
        let subject = verification_subject_digest(&context.subject, context.subjects.as_ref())
            .map_err(|_| AuthorityConfigurationError::InvalidWaiverApproval)?;
        let full_waiver = eqm_manifest::project_waiver_v2(&waiver)
            .map_err(|_| AuthorityConfigurationError::InvalidWaiverApproval)?;
        let bytes = serde_json::to_vec(&(
            "eqm:protected-waiver-approval:v1",
            full_waiver,
            context.identity.to_string(),
            context.coordinate.policy_revision.get(),
            context.coordinate.facet.as_str(),
            context
                .coordinate
                .release_context
                .map(|digest| digest.to_string()),
            profiles
                .iter()
                .map(|(id, profile)| (id.as_str(), profile.revision().get()))
                .collect::<Vec<_>>(),
            context.target.as_str(),
            subject.to_string(),
            approvers.iter().map(OwnerRef::as_str).collect::<Vec<_>>(),
            approved_at.to_string(),
            approval_original.to_string(),
        ))
        .map_err(|_| AuthorityConfigurationError::InvalidWaiverApproval)?;
        Ok(Self {
            waiver,
            context,
            approvers,
            approved_at,
            subject,
            approval_original,
            digest: Sha256Digest::hash_content(&bytes),
        })
    }

    /// Exact identity contributing to the protected evaluator receipt.
    #[must_use]
    pub const fn digest(&self) -> Sha256Digest {
        self.digest
    }

    pub(super) fn key(&self) -> (WaiverId, ObligationDigest, Sha256Digest) {
        (
            self.waiver.id().clone(),
            self.context.identity,
            self.subject,
        )
    }

    pub(crate) const fn waiver(&self) -> &Waiver {
        &self.waiver
    }

    pub(crate) const fn obligation(&self) -> ObligationDigest {
        self.context.identity
    }

    #[cfg(any(
        all(target_os = "macos", target_arch = "aarch64"),
        all(target_os = "linux", target_arch = "x86_64")
    ))]
    pub(crate) fn same_approval_provenance(&self, other: &Self) -> bool {
        self.approval_original == other.approval_original
            && self.waiver == other.waiver
            && self.approvers == other.approvers
            && self.approved_at == other.approved_at
            && self.subject == other.subject
            && self.context.subject == other.context.subject
            && self.context.subjects == other.context.subjects
            && self.context.target == other.context.target
    }

    #[cfg(any(
        all(target_os = "macos", target_arch = "aarch64"),
        all(target_os = "linux", target_arch = "x86_64")
    ))]
    pub(crate) const fn coordinate(&self) -> &eqm_engine::ObligationKey {
        &self.context.coordinate
    }

    pub(crate) fn admit(
        &self,
        context: &WaiverContext,
        evaluated_at: UtcInstant,
    ) -> Option<WaiverApproval<'_>> {
        (self.context == *context
            && self.approved_at <= evaluated_at
            && self.waiver.is_active_on(evaluated_at.calendar_date()))
        .then_some(WaiverApproval {
            origin: AuthorityOrigin::ProtectedBaseline,
            waiver: &self.waiver,
            context: &self.context,
            approvers: &self.approvers,
        })
    }
}
