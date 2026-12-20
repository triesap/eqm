//! Offline Sigstore certificate-backed bundle backend.

use super::{
    AdapterVerification, EvidenceVerifier, VerificationError, VerificationMaterialRole,
    VerificationRequest,
};
use crate::authority::AuthorityProgram;
use eqm_domain::{MAX_RAW_EVIDENCE_BYTES, SelectorText, Sha256Digest};
use eqm_engine::{VerificationCheck, VerificationDimension};
use sigstore_verify::trust_root::TrustedRoot;
use sigstore_verify::types::{Bundle, HashAlgorithm, SignatureContent};
use sigstore_verify::{VerificationPolicy, Verifier};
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
        let policy = VerificationPolicy::new(signer.as_str(), issuer.as_str());
        Ok(Self { verifier, policy })
    }

    /// Verifies a certificate-backed SHA-256 message bundle over exact payload bytes.
    pub fn verify_signature(
        &self,
        payload: &[u8],
        bundle_json: &[u8],
    ) -> Result<(), SigstoreVerificationError> {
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
        self.verifier
            .verify(payload, &bundle, &self.policy)
            .map_err(|_| SigstoreVerificationError::Rejected)?;
        Ok(())
    }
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
    /// Verification failed under the configured certificate-backed policy.
    Rejected,
}

impl Display for SigstoreVerificationError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::TrustRoot => "Sigstore trust root is unavailable or does not match its pin",
            Self::Bundle => "Sigstore bundle or payload could not be admitted",
            Self::UnsupportedFormat => "Sigstore bundle does not use a supported message format",
            Self::Rejected => "Sigstore verification rejected the bundle",
        })
    }
}

impl std::error::Error for SigstoreVerificationError {}

/// The Sigstore signature lane for an independently selected verifier program.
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
        let signature = verify_selected_bundle(request)
            .map_or_else(|check| check, |()| VerificationCheck::Passed);
        Ok(AdapterVerification {
            request: request.identity(),
            checks: BTreeMap::from([(VerificationDimension::Signature, signature)]),
            signer: None,
            issuer: None,
            signer_authorization: None,
            builder: None,
            producer: None,
            subject: None,
            material: None,
            effective_trust: None,
            source_content: None,
        })
    }
}

fn verify_selected_bundle(request: &VerificationRequest<'_>) -> Result<(), VerificationCheck> {
    use VerificationMaterialRole::{Bundle, TrustRoots};

    let policy = request.policy();
    let mut configured_roots = policy
        .required_material
        .iter()
        .filter(|(_, role)| **role == TrustRoots);
    let (&expected_root, _) = configured_roots.next().ok_or(VerificationCheck::Unknown)?;
    if configured_roots.next().is_some() {
        return Err(VerificationCheck::Rejected);
    }

    let (root_digest, root) = one_original(request, TrustRoots)?;
    let (bundle_digest, bundle) = one_original(request, Bundle)?;
    if root_digest != expected_root
        || policy
            .required_material
            .iter()
            .any(|(digest, role)| *role == Bundle && *digest != bundle_digest)
    {
        return Err(VerificationCheck::Rejected);
    }
    SigstoreBundleVerifier::new(root, expected_root, &policy.signer, &policy.issuer)
        .and_then(|verifier| verifier.verify_signature(request.originals().payload, bundle))
        .map_err(|_| VerificationCheck::Rejected)
}

fn one_original<'a>(
    request: &VerificationRequest<'a>,
    role: VerificationMaterialRole,
) -> Result<(Sha256Digest, &'a [u8]), VerificationCheck> {
    let mut originals = request
        .originals()
        .material
        .iter()
        .filter(|(_, material)| material.role == role);
    let (digest, material) = originals.next().ok_or(VerificationCheck::Unknown)?;
    if originals.next().is_some() {
        return Err(VerificationCheck::Rejected);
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
        Ok(())
    }
}
