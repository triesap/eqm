//! Exact authority transitions from the existing operator capability.

use super::{BaselineMaterial, ProtectedAuthorityConfiguration};
use eqm_domain::Revision;
use eqm_engine::ProtectedScopeIssue;

/// One separately approved revision and the complete independently pinned
/// configurations on either side of the transition.
pub struct ApprovedAuthorityTransition<'a> {
    pub(super) revision: Revision,
    pub(super) predecessor: ProtectedAuthorityConfiguration,
    pub(super) successor: ProtectedAuthorityConfiguration,
    pub(super) material: BaselineMaterial<'a>,
}

impl<'a> ApprovedAuthorityTransition<'a> {
    /// Records an explicit operator approval for the exact predecessor and successor.
    #[must_use]
    pub const fn new(
        revision: Revision,
        predecessor: ProtectedAuthorityConfiguration,
        successor: ProtectedAuthorityConfiguration,
        material: BaselineMaterial<'a>,
    ) -> Self {
        Self {
            revision,
            predecessor,
            successor,
            material,
        }
    }
}

/// Record of the checked endpoints and any weakening retained after approval.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AppliedAuthorityTransition {
    /// Exact registered transition revision.
    pub revision: Revision,
    /// Independently configured predecessor checked against its baseline material.
    pub predecessor: ProtectedAuthorityConfiguration,
    /// Independently configured successor checked against its baseline material.
    pub successor: ProtectedAuthorityConfiguration,
    /// Weakening and incomparable changes found in protected work.
    pub issues: Vec<ProtectedScopeIssue>,
}
