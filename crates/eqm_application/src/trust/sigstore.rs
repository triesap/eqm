//! Offline Sigstore certificate-backed bundle backend.

use eqm_domain::{MAX_RAW_EVIDENCE_BYTES, SelectorText, Sha256Digest};
use sigstore_verify::trust_root::TrustedRoot;
use sigstore_verify::types::Bundle;
use sigstore_verify::{VerificationPolicy, Verifier};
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

    /// Verifies a certificate-backed bundle over bounded, exact payload bytes.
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
    /// Verification failed under the configured certificate-backed policy.
    Rejected,
}

impl Display for SigstoreVerificationError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::TrustRoot => "Sigstore trust root is unavailable or does not match its pin",
            Self::Bundle => "Sigstore bundle or payload could not be admitted",
            Self::Rejected => "Sigstore verification rejected the bundle",
        })
    }
}

impl std::error::Error for SigstoreVerificationError {}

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
