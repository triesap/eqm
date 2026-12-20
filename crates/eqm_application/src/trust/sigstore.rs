//! Offline Sigstore certificate-backed bundle backend.

use super::{
    AdapterVerification, EvidenceVerifier, SignerIdentityKind, VerificationError,
    VerificationMaterialRole, VerificationRequest,
};
use crate::authority::AuthorityProgram;
use eqm_domain::{MAX_RAW_EVIDENCE_BYTES, SelectorText, Sha256Digest};
use eqm_engine::{VerificationCheck, VerificationDimension};
use sigstore_verify::trust_root::TrustedRoot;
use sigstore_verify::types::{Bundle, HashAlgorithm, SignatureContent};
use sigstore_verify::{IdentityMatcher, SubjectAltName, VerificationPolicy, Verifier};
use std::collections::BTreeMap;
use std::fmt::{self, Display, Formatter};

/// Offline signature verification with an exact, separately pinned trust root.
///
/// Signature verification here grants no EQM authority. The protected adapter
/// owns request binding, verification dimensions and applicability decisions.
pub struct SigstoreBundleVerifier {
    verifier: Verifier,
    policy: VerificationPolicy,
}

impl SigstoreBundleVerifier {
    /// Prepares the pinned explicit root and the exact signer and issuer policy.
    pub fn new(
        trusted_root: &[u8],
        expected_root: Sha256Digest,
        signer: &SelectorText,
        issuer: &SelectorText,
    ) -> Result<Self, SigstoreVerificationError> {
        Self::for_identity(trusted_root, expected_root, signer.as_str().into(), issuer)
    }

    fn for_identity(
        trusted_root: &[u8],
        expected_root: Sha256Digest,
        signer: IdentityMatcher,
        issuer: &SelectorText,
    ) -> Result<Self, SigstoreVerificationError> {
        if trusted_root.len() > MAX_RAW_EVIDENCE_BYTES
            || Sha256Digest::hash_content(trusted_root) != expected_root
        {
            return Err(SigstoreVerificationError::TrustRoot);
        }
        let text =
            std::str::from_utf8(trusted_root).map_err(|_| SigstoreVerificationError::TrustRoot)?;
        let root =
            TrustedRoot::from_json(text).map_err(|_| SigstoreVerificationError::TrustRoot)?;
        if root.media_type != "application/vnd.dev.sigstore.trustedroot+json;version=0.1"
            || root.certificate_authorities.is_empty()
            || root.tlogs.is_empty()
            || root.ctlogs.is_empty()
        {
            return Err(SigstoreVerificationError::TrustRoot);
        }
        let verifier = Verifier::new(&root).map_err(|_| SigstoreVerificationError::TrustRoot)?;
        let policy = VerificationPolicy::new(signer, issuer.as_str());
        Ok(Self { verifier, policy })
    }

    /// Verifies a certificate-backed SHA-256 message bundle over exact payload bytes.
    pub fn verify_signature(
        &self,
        payload: &[u8],
        bundle_json: &[u8],
    ) -> Result<(), SigstoreVerificationError> {
        self.verify_signer(payload, bundle_json).map(|_| ())
    }

    fn verify_signer(
        &self,
        payload: &[u8],
        bundle_json: &[u8],
    ) -> Result<VerifiedSigner, SigstoreVerificationError> {
        if payload.len() > MAX_RAW_EVIDENCE_BYTES || bundle_json.len() > MAX_RAW_EVIDENCE_BYTES {
            return Err(SigstoreVerificationError::Bundle);
        }
        let text =
            std::str::from_utf8(bundle_json).map_err(|_| SigstoreVerificationError::Bundle)?;
        let bundle = Bundle::from_json(text).map_err(|_| SigstoreVerificationError::Bundle)?;
        let SignatureContent::MessageSignature(signature) = &bundle.content else {
            return Err(SigstoreVerificationError::UnsupportedFormat);
        };
        let digest = signature
            .message_digest
            .as_ref()
            .ok_or(SigstoreVerificationError::UnsupportedFormat)?;
        if digest.algorithm != HashAlgorithm::Sha2256 {
            return Err(SigstoreVerificationError::UnsupportedFormat);
        }
        if digest.digest.as_bytes() != Sha256Digest::hash_content(payload).as_bytes() {
            return Err(SigstoreVerificationError::Rejected);
        }
        let result = self
            .verifier
            .verify(payload, &bundle, &self.policy)
            .map_err(|error| match error {
                sigstore_verify::Error::IdentityMismatch { .. } => {
                    SigstoreVerificationError::Identity
                }
                sigstore_verify::Error::IssuerMismatch { .. } => SigstoreVerificationError::Issuer,
                _ => SigstoreVerificationError::Rejected,
            })?;
        if !result.certificate_verified() || !result.identity_policy_checked() {
            return Err(SigstoreVerificationError::Rejected);
        }
        let signer = result
            .identity()
            .ok_or(SigstoreVerificationError::Identity)?;
        let issuer = result.issuer().ok_or(SigstoreVerificationError::Issuer)?;
        let kind = match signer {
            SubjectAltName::Email(_) => SignerIdentityKind::Email,
            SubjectAltName::Uri(_) => SignerIdentityKind::Uri,
            _ => return Err(SigstoreVerificationError::Identity),
        };
        Ok(VerifiedSigner {
            signer: SelectorText::new(signer.as_str())
                .map_err(|_| SigstoreVerificationError::Identity)?,
            issuer: SelectorText::new(issuer).map_err(|_| SigstoreVerificationError::Issuer)?,
            kind,
        })
    }
}

struct VerifiedSigner {
    signer: SelectorText,
    issuer: SelectorText,
    kind: SignerIdentityKind,
}

/// The selected offline backend could not verify the exact bundle and policy.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SigstoreVerificationError {
    /// The configured trust root could not be admitted.
    TrustRoot,
    /// The bundle or payload was malformed or exceeded its limit.
    Bundle,
    /// This backend requires an explicit SHA-256 message digest.
    UnsupportedFormat,
    /// The certificate failed the exact signer identity policy.
    Identity,
    /// The certificate failed the exact issuer policy.
    Issuer,
    /// Verification failed under the configured certificate-backed policy.
    Rejected,
}

impl Display for SigstoreVerificationError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::TrustRoot => "Sigstore trust root is unavailable or does not match its pin",
            Self::Bundle => "Sigstore bundle or payload could not be admitted",
            Self::UnsupportedFormat => "Sigstore bundle does not use a supported message format",
            Self::Identity => "Sigstore certificate signer does not match its policy",
            Self::Issuer => "Sigstore certificate issuer does not match its policy",
            Self::Rejected => "Sigstore verification rejected the bundle",
        })
    }
}

impl std::error::Error for SigstoreVerificationError {}

/// The Sigstore signature and signer lane for an independently selected verifier program.
pub struct SigstoreEvidenceVerifier {
    program: AuthorityProgram,
}

impl SigstoreEvidenceVerifier {
    /// Builds the adapter for an operator-approved program identity and artifact.
    #[must_use]
    pub const fn new(program: AuthorityProgram) -> Self {
        Self { program }
    }
}

impl EvidenceVerifier for SigstoreEvidenceVerifier {
    fn program(&self) -> &AuthorityProgram {
        &self.program
    }

    fn verify(
        &self,
        request: &VerificationRequest<'_>,
    ) -> Result<AdapterVerification, VerificationError> {
        use VerificationDimension::{Identity, Issuer, Signature, SignerAuthority};
        let mut observed = AdapterVerification {
            request: request.identity(),
            checks: BTreeMap::new(),
            signer: None,
            signer_identity_kind: None,
            issuer: None,
            signer_authorization: None,
            builder: None,
            producer: None,
            subject: None,
            material: None,
            effective_trust: None,
            source_content: None,
        };
        match verify_selected_bundle(request) {
            Ok(signer) => {
                observed.signer = Some(signer.signer);
                observed.signer_identity_kind = Some(signer.kind);
                observed.issuer = Some(signer.issuer);
                observed.checks.extend([
                    (Signature, VerificationCheck::Passed),
                    (Identity, VerificationCheck::Passed),
                    (Issuer, VerificationCheck::Passed),
                ]);
                if let Some(authorization) = request.signer_authorization() {
                    observed.signer_authorization = Some(authorization.digest()?);
                    let verdict = if authorization.permits(request.binding()) {
                        VerificationCheck::Passed
                    } else {
                        VerificationCheck::Rejected
                    };
                    observed.checks.insert(SignerAuthority, verdict);
                }
            }
            Err(SignatureInputError::Backend(SigstoreVerificationError::Identity)) => {
                observed
                    .checks
                    .insert(Identity, VerificationCheck::Rejected);
            }
            Err(SignatureInputError::Backend(SigstoreVerificationError::Issuer)) => {
                observed.checks.insert(Issuer, VerificationCheck::Rejected);
            }
            Err(SignatureInputError::Missing) => {}
            Err(SignatureInputError::Ineligible | SignatureInputError::Backend(_)) => {
                observed
                    .checks
                    .insert(Signature, VerificationCheck::Rejected);
            }
        }
        Ok(observed)
    }
}

enum SignatureInputError {
    Missing,
    Ineligible,
    Backend(SigstoreVerificationError),
}

fn verify_selected_bundle(
    request: &VerificationRequest<'_>,
) -> Result<VerifiedSigner, SignatureInputError> {
    use VerificationMaterialRole::{Bundle, TrustRoots};

    let policy = request.policy();
    let mut configured_roots = policy
        .required_material
        .iter()
        .filter(|(_, role)| **role == TrustRoots);
    let (&expected_root, _) = configured_roots
        .next()
        .ok_or(SignatureInputError::Missing)?;
    if configured_roots.next().is_some() {
        return Err(SignatureInputError::Ineligible);
    }

    let (root_digest, root) = one_original(request, TrustRoots)?;
    let (bundle_digest, bundle) = one_original(request, Bundle)?;
    if root_digest != expected_root
        || policy
            .required_material
            .iter()
            .any(|(digest, role)| *role == Bundle && *digest != bundle_digest)
    {
        return Err(SignatureInputError::Ineligible);
    }
    let signer = policy.signer.as_str();
    let identity = match request
        .signer_authorization()
        .map(|grant| grant.identity_kind)
    {
        Some(SignerIdentityKind::Email) => IdentityMatcher::Email(signer.to_owned()),
        Some(SignerIdentityKind::Uri) => IdentityMatcher::Uri(signer.to_owned()),
        None => signer.into(),
    };
    SigstoreBundleVerifier::for_identity(root, expected_root, identity, &policy.issuer)
        .and_then(|verifier| verifier.verify_signer(request.originals().payload, bundle))
        .map_err(SignatureInputError::Backend)
}

fn one_original<'a>(
    request: &VerificationRequest<'a>,
    role: VerificationMaterialRole,
) -> Result<(Sha256Digest, &'a [u8]), SignatureInputError> {
    let mut originals = request
        .originals()
        .material
        .iter()
        .filter(|(_, material)| material.role == role);
    let (digest, material) = originals.next().ok_or(SignatureInputError::Missing)?;
    if originals.next().is_some() {
        return Err(SignatureInputError::Ineligible);
    }
    Ok((*digest, material.bytes))
}

#[cfg(test)]
mod tests {
    use super::*;
    use sigstore_verify::trust_root::SIGSTORE_STAGING_TRUSTED_ROOT;

    #[test]
    fn linked_backend_accepts_the_pinned_staging_fixture() -> Result<(), Box<dyn std::error::Error>>
    {
        let root = SIGSTORE_STAGING_TRUSTED_ROOT.as_bytes();
        let signer = SelectorText::new("jku@goto.fi")?;
        let issuer = SelectorText::new("https://github.com/login/oauth")?;
        let expected_root =
            "sha256:44deb991d4bbf2150751ccee235d9810bce4434383c26d8898c1bcadbace6ed8".parse()?;
        let verifier = SigstoreBundleVerifier::new(root, expected_root, &signer, &issuer)?;
        let payload = include_bytes!("../../tests/fixtures/sigstore/staging-rekor-v2.txt");
        let bundle =
            include_bytes!("../../tests/fixtures/sigstore/staging-rekor-v2.txt.sigstore.json");
        verifier.verify_signature(payload, bundle)?;

        let wrong_pin = Sha256Digest::hash_content(b"another trusted root");
        assert_eq!(
            SigstoreBundleVerifier::new(root, wrong_pin, &signer, &issuer).err(),
            Some(SigstoreVerificationError::TrustRoot)
        );
        let wrong_issuer = SelectorText::new("https://example.invalid/issuer")?;
        for (identity, issuer, expected) in [
            (
                IdentityMatcher::Email("other@example.invalid".to_owned()),
                &issuer,
                SigstoreVerificationError::Identity,
            ),
            (
                IdentityMatcher::Uri(signer.as_str().to_owned()),
                &issuer,
                SigstoreVerificationError::Identity,
            ),
            (
                IdentityMatcher::Email(signer.as_str().to_owned()),
                &wrong_issuer,
                SigstoreVerificationError::Issuer,
            ),
        ] {
            assert_eq!(
                SigstoreBundleVerifier::for_identity(root, expected_root, identity, issuer)?
                    .verify_signature(payload, bundle),
                Err(expected)
            );
        }
        Ok(())
    }
}
