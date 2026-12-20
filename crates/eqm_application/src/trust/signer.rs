//! Operator-pinned signer authorization for exact evidence scopes.

use super::{VerificationError, grouped_members, member, text};
use eqm_domain::{EvidenceScopeSubject, RepositoryIdentity, SelectorText, Sha256Digest};
use eqm_engine::{CoverageSubjectManifest, VerificationBinding, VerificationObject};

/// Identifies the complete grouped subject manifest and its participant roles.
#[must_use]
pub fn grouped_signer_scope_digest(manifest: &CoverageSubjectManifest) -> Sha256Digest {
    let mut bytes = Vec::new();
    member(&mut bytes, 0, b"eqm:signer-grouped-scope:v1");
    grouped_members(&mut bytes, manifest);
    Sha256Digest::hash_content(&bytes)
}

/// The certificate identity kind independently approved for this signer.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SignerIdentityKind {
    /// Exact email SAN.
    Email,
    /// Exact workload URI SAN.
    Uri,
}

impl SignerIdentityKind {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Email => "email",
            Self::Uri => "uri",
        }
    }
}

/// The kind of protected object this signer may attest.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SignerPurpose {
    /// Evidence result.
    Evidence,
    /// Release candidate.
    Candidate,
    /// Release record.
    Release,
    /// Runtime fact.
    Runtime,
    /// Inventory record.
    Inventory,
}

impl SignerPurpose {
    fn for_object(object: &VerificationObject) -> Self {
        match object {
            VerificationObject::Evidence(_) | VerificationObject::EvidenceV1(_) => Self::Evidence,
            VerificationObject::Candidate(_) => Self::Candidate,
            VerificationObject::Release(_) => Self::Release,
            VerificationObject::Runtime(_) => Self::Runtime,
            VerificationObject::Inventory(_) => Self::Inventory,
        }
    }

    const fn as_str(self) -> &'static str {
        match self {
            Self::Evidence => "evidence",
            Self::Candidate => "candidate",
            Self::Release => "release",
            Self::Runtime => "runtime",
            Self::Inventory => "inventory",
        }
    }
}

/// One exact signer grant selected by the protected operator policy.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SignerAuthorization {
    /// Exact signer identity.
    pub signer: SelectorText,
    /// Exact certificate SAN kind.
    pub identity_kind: SignerIdentityKind,
    /// Exact authenticated issuer.
    pub issuer: SelectorText,
    /// Exact repository identity.
    pub repository: RepositoryIdentity,
    /// Stable repository identity digest.
    pub repository_id: Sha256Digest,
    /// Exact target, provider or target set covered by the grant.
    pub scope: EvidenceScopeSubject,
    /// The digest of the full grouped subject scope when applicable.
    pub grouped_manifest: Option<Sha256Digest>,
    /// The protected object type this signer may attest.
    pub purpose: SignerPurpose,
}

impl SignerAuthorization {
    /// Identifies the exact issuer and certificate identity independently of grant scope.
    #[must_use]
    pub fn credential_digest(&self) -> Sha256Digest {
        let mut bytes = Vec::new();
        member(&mut bytes, 0, b"eqm:signer-credential:v1");
        text(&mut bytes, 1, self.identity_kind.as_str());
        text(&mut bytes, 2, self.signer.as_str());
        text(&mut bytes, 3, self.issuer.as_str());
        Sha256Digest::hash_content(&bytes)
    }

    /// Computes the canonical authorization digest pinned by the operator.
    pub fn digest(&self) -> Result<Sha256Digest, VerificationError> {
        let (scope_kind, members) = match &self.scope {
            EvidenceScopeSubject::Target(target) => ("target", vec![target.as_str()]),
            EvidenceScopeSubject::Provider(provider) => ("provider", vec![provider.as_str()]),
            EvidenceScopeSubject::TargetSet(targets) if !targets.is_empty() => (
                "target_set",
                targets.iter().map(|target| target.as_str()).collect(),
            ),
            EvidenceScopeSubject::TargetSet(_) => return Err(VerificationError::InvalidRequest),
        };
        let bytes = serde_json::to_vec(&(
            "eqm:signer-authorization:v1",
            self.signer.as_str(),
            self.identity_kind.as_str(),
            self.issuer.as_str(),
            self.repository.as_str(),
            self.repository_id.to_string(),
            scope_kind,
            members,
            self.grouped_manifest.map(|digest| digest.to_string()),
            self.purpose.as_str(),
        ))
        .map_err(|_| VerificationError::InvalidRequest)?;
        Ok(Sha256Digest::hash_content(&bytes))
    }

    pub(super) fn permits(&self, binding: &VerificationBinding) -> bool {
        let subject = &binding.subject;
        let grouped = binding
            .grouped_subjects
            .as_deref()
            .map(grouped_signer_scope_digest);
        &self.repository == subject.repository()
            && self.repository_id == subject.repository_id_digest()
            && &self.scope == subject.scope()
            && self.grouped_manifest == grouped
            && self.purpose == SignerPurpose::for_object(&binding.object)
    }
}
