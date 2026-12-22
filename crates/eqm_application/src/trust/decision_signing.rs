//! Explicit operator signing of one exact archived decision statement.

use crate::PreparedSession;
use crate::attestation::{DecisionAttestationError, attest_archive, resolve_stored_decision};
use crate::storage::sqlite::{ArchivedDecision, DecisionArchiveError};
use eqm_domain::{DigestDomain, MAX_RAW_EVIDENCE_BYTES, SelectorText, Sha256Digest};
use eqm_protocol::{
    DSSE_PAYLOAD_TYPE, DsseEnvelopeDto, MAX_REPORT_JSON_BYTES, canonical_member_bytes,
    parse_strict_limited,
};
use eqm_runner::CancellationToken;
use sigstore_verify::crypto::{VerificationKey, validate_raw_public_key};
use sigstore_verify::types::{
    DsseEnvelope, DsseSignature, KeyId, PayloadBytes, SignatureBytes, pae,
};
use std::error::Error;
use std::fmt::{self, Display, Formatter};

const MAX_KEY_BYTES: usize = 8 * 1024;
const MAX_SIGNATURE_BYTES: usize = 8 * 1024;
// The signed report carries only the DSSE envelope in its statement field.
const REPORT_WRAPPER_RESERVE: usize = 4 * 1024;

/// An in-process signer selected by the protected operator for decision signing.
pub trait DecisionSigner {
    /// The configured identifier used to select the provider.
    fn identifier(&self) -> &SelectorText;

    /// Whether the in-process provider can sign without network access.
    fn supports_offline(&self) -> bool {
        false
    }

    /// Signs the exact DSSE PAE with the provider's managed credential.
    fn sign(&self, exact_pae: &[u8]) -> Result<SignatureBytes, Box<dyn Error>>;
}

/// One protected operator grant and independently configured verification key.
/// Only the trusted host may supply this capability. Request and workspace data
/// may name the signer and decision but cannot register a provider or key.
pub struct AttestationSigningAuthority<'a> {
    approved_signer: SelectorText,
    approved_decision: Sha256Digest,
    public_key: VerificationKey,
    provider: &'a dyn DecisionSigner,
}

impl<'a> AttestationSigningAuthority<'a> {
    /// Supplies the operator's exact grant and selected in-process provider.
    #[must_use]
    pub const fn new(
        approved_signer: SelectorText,
        approved_decision: Sha256Digest,
        public_key: VerificationKey,
        provider: &'a dyn DecisionSigner,
    ) -> Self {
        Self {
            approved_signer,
            approved_decision,
            public_key,
            provider,
        }
    }

    /// Checks the exact selection and the configured key without calling the signer.
    #[must_use]
    pub fn authorizes(&self, signer: &SelectorText, decision: Sha256Digest) -> bool {
        self.check_request(signer, decision).is_ok()
    }

    /// Reports whether the trusted provider explicitly supports offline signing.
    #[must_use]
    pub fn supports_offline(&self) -> bool {
        self.provider.supports_offline()
    }

    fn check_request(
        &self,
        signer: &SelectorText,
        decision: Sha256Digest,
    ) -> Result<(), DecisionSigningError> {
        use DecisionSigningError::{DecisionMismatch, InvalidKey, Limit, SignerMismatch};
        if decision != self.approved_decision {
            return Err(DecisionMismatch);
        }
        if signer != &self.approved_signer || signer != self.provider.identifier() {
            return Err(SignerMismatch);
        }
        let key = self.public_key.as_bytes();
        if key.len() > MAX_KEY_BYTES {
            return Err(Limit);
        }
        if key.is_empty() || validate_raw_public_key(self.public_key.scheme(), key).is_err() {
            return Err(InvalidKey);
        }
        Ok(())
    }
}

/// A decision statement could not be signed and independently checked.
#[derive(Debug)]
pub enum DecisionSigningError {
    /// The operator grant names a different decision.
    DecisionMismatch,
    /// The request, grant and selected provider do not name the same signer.
    SignerMismatch,
    /// Offline signing was requested and the provider did not declare support.
    OfflineUnsupported,
    /// The shared invocation was cancelled before signing began.
    Cancelled,
    /// The exact decision archive is absent.
    MissingArchive,
    /// The archive, key, payload, signature, or signed envelope exceeds its bound.
    Limit,
    /// The saved decision bytes are inconsistent or noncanonical.
    InvalidArchive,
    /// The independently configured public key is unavailable or invalid.
    InvalidKey,
    /// The signing provider could not sign the payload.
    Provider,
    /// The provider returned an empty signature or one that failed verification.
    IncorrectSignature,
    /// The archive lookup or statement projection failed.
    Attestation(DecisionAttestationError),
    /// The signed statement could not be encoded.
    Encoding,
}

impl Display for DecisionSigningError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        use DecisionSigningError::*;
        match self {
            DecisionMismatch => formatter.write_str("signing grant names a different decision"),
            SignerMismatch => {
                formatter.write_str("signing grant does not match the selected signer")
            }
            OfflineUnsupported => {
                formatter.write_str("decision signer does not support offline use")
            }
            Cancelled => formatter.write_str("decision signing was cancelled"),
            MissingArchive => formatter.write_str("the exact stored decision is absent"),
            Limit => formatter.write_str("decision signing exceeds its byte budget"),
            InvalidArchive => {
                formatter.write_str("the stored decision is not exact canonical JSON")
            }
            InvalidKey => formatter.write_str("invalid configured decision verification key"),
            Provider => formatter.write_str("decision signing provider failed"),
            IncorrectSignature => formatter.write_str("decision signature failed verification"),
            Attestation(error) => Display::fmt(error, formatter),
            Encoding => formatter.write_str("cannot encode the signed decision statement"),
        }
    }
}

impl Error for DecisionSigningError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Attestation(error) => Some(error),
            _ => None,
        }
    }
}

impl From<DecisionAttestationError> for DecisionSigningError {
    fn from(error: DecisionAttestationError) -> Self {
        match error {
            DecisionAttestationError::MissingDecision => Self::MissingArchive,
            DecisionAttestationError::Archive(DecisionArchiveError::Limit) => Self::Limit,
            DecisionAttestationError::Archive(DecisionArchiveError::Inconsistent) => {
                Self::InvalidArchive
            }
            other => Self::Attestation(other),
        }
    }
}

/// Signs the canonical S170 projection of one exact authorized stored decision.
/// A valid signature preserves the archived verdict and carries no release authority.
pub fn sign_stored_decision(
    session: &PreparedSession,
    digest: Sha256Digest,
    signer: &SelectorText,
    offline: bool,
    cancellation: &CancellationToken,
    authority: &AttestationSigningAuthority<'_>,
) -> Result<DsseEnvelopeDto, DecisionSigningError> {
    authority.check_request(signer, digest)?;
    if offline && !authority.supports_offline() {
        return Err(DecisionSigningError::OfflineUnsupported);
    }
    if cancellation.is_cancelled() {
        return Err(DecisionSigningError::Cancelled);
    }
    let archive = resolve_stored_decision(session, digest)?;
    check_original(digest, &archive)?;
    let statement = attest_archive(&archive)?;
    let payload = canonical_member_bytes(&statement).map_err(|_| DecisionSigningError::Encoding)?;
    sign_payload(payload, cancellation, authority)
}

fn check_original(
    digest: Sha256Digest,
    archive: &ArchivedDecision,
) -> Result<(), DecisionSigningError> {
    use DecisionSigningError::{InvalidArchive, Limit};
    let reference = archive.reference();
    let original = archive.decision();
    let bytes = original.bytes();
    if bytes.len() > MAX_RAW_EVIDENCE_BYTES {
        return Err(Limit);
    }
    if reference.decision() != digest
        || Sha256Digest::hash_domain(DigestDomain::Decision, bytes) != digest
        || original.digest().as_digest() != reference.decision_original()
        || archive.inputs().digest().as_digest() != reference.input_original()
    {
        return Err(InvalidArchive);
    }
    let record = parse_strict_limited(bytes, MAX_RAW_EVIDENCE_BYTES).map_err(|_| InvalidArchive)?;
    if canonical_member_bytes(&record).map_err(|_| InvalidArchive)? != bytes {
        return Err(InvalidArchive);
    }
    Ok(())
}

fn sign_payload(
    bytes: Vec<u8>,
    cancellation: &CancellationToken,
    authority: &AttestationSigningAuthority<'_>,
) -> Result<DsseEnvelopeDto, DecisionSigningError> {
    use DecisionSigningError::{Cancelled, Encoding, IncorrectSignature, Limit, Provider};
    // The hint comes from the grant. Verification below takes the key directly.
    let keyid = KeyId::new(authority.approved_signer.as_str());
    check_wire_budget(bytes.len(), &keyid)?;
    let exact_pae = pae(DSSE_PAYLOAD_TYPE, &bytes);
    if cancellation.is_cancelled() {
        return Err(Cancelled);
    }
    let signature = authority.provider.sign(&exact_pae).map_err(|_| Provider)?;
    if signature.len() > MAX_SIGNATURE_BYTES {
        return Err(Limit);
    }
    if signature.is_empty() || authority.public_key.verify(&exact_pae, &signature).is_err() {
        return Err(IncorrectSignature);
    }
    let envelope = DsseEnvelope::new(
        DSSE_PAYLOAD_TYPE,
        PayloadBytes::new(bytes),
        DsseSignature::new(signature, keyid),
    );
    let wire = serde_json::to_value(envelope).map_err(|_| Encoding)?;
    serde_json::from_value(wire).map_err(|_| Encoding)
}

fn check_wire_budget(payload_bytes: usize, keyid: &KeyId) -> Result<(), DecisionSigningError> {
    use DecisionSigningError::{Encoding, Limit};
    let skeleton = DsseEnvelope::new(
        DSSE_PAYLOAD_TYPE,
        PayloadBytes::new(Vec::new()),
        DsseSignature::new(SignatureBytes::new(Vec::new()), keyid.clone()),
    );
    let overhead = serde_json::to_vec(&skeleton).map_err(|_| Encoding)?.len();
    let report_signer = serde_json::to_vec(keyid).map_err(|_| Encoding)?.len();
    // The library serializes payload and signature as padded standard base64.
    let encoded = |bytes: usize| bytes.div_ceil(3).saturating_mul(4);
    if overhead
        .saturating_add(encoded(payload_bytes))
        .saturating_add(encoded(MAX_SIGNATURE_BYTES))
        .saturating_add(report_signer)
        .saturating_add(REPORT_WRAPPER_RESERVE)
        > MAX_REPORT_JSON_BYTES
    {
        return Err(Limit);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use sigstore_verify::crypto::KeyPair;
    use std::cell::Cell;

    struct TestSigner<F> {
        id: SelectorText,
        calls: Cell<usize>,
        respond: F,
    }

    impl<F: Fn(&[u8]) -> Result<SignatureBytes, Box<dyn Error>>> DecisionSigner for TestSigner<F> {
        fn identifier(&self) -> &SelectorText {
            &self.id
        }

        fn sign(&self, bytes: &[u8]) -> Result<SignatureBytes, Box<dyn Error>> {
            self.calls.set(self.calls.get() + 1);
            (self.respond)(bytes)
        }
    }

    #[test]
    fn exact_payload_signatures_preserve_each_saved_status() -> Result<(), Box<dyn Error>> {
        let key = KeyPair::generate_ecdsa_p256()?;
        let pinned = VerificationKey::from_spki(&key.public_key_der()?)?;
        let signer = TestSigner {
            id: SelectorText::new("fixture-local")?,
            calls: Cell::new(0),
            respond: |bytes: &[u8]| -> Result<_, Box<dyn Error>> { Ok(key.sign(bytes)?) },
        };
        let digest = Sha256Digest::hash_content(b"test-only decision");
        let authority =
            AttestationSigningAuthority::new(signer.id.clone(), digest, pinned, &signer);
        let cancellation = CancellationToken::default();
        assert!(authority.authorizes(&signer.id, digest));
        assert!(!authority.supports_offline());
        for (index, status) in ["satisfied", "failed", "unknown"].into_iter().enumerate() {
            let payload = canonical_member_bytes(&json!({"facet_outcomes": [{"status": status}]}))?;
            let wire = sign_payload(payload.clone(), &cancellation, &authority)?;
            let verified: DsseEnvelope = serde_json::from_value(serde_json::to_value(wire)?)?;
            assert_eq!(verified.payload.as_bytes(), payload);
            assert_eq!(verified.signature.keyid.as_str(), signer.id.as_str());
            VerificationKey::from_spki(&key.public_key_der()?)?
                .verify(verified.pae(), &verified.signature.sig)?;
            assert_eq!(signer.calls.get(), index + 1);
        }
        Ok(())
    }

    #[test]
    fn signer_effects_are_bounded_and_wrong_signatures_never_escape() -> Result<(), Box<dyn Error>>
    {
        let key = KeyPair::generate_ecdsa_p256()?;
        let other_key = KeyPair::generate_ecdsa_p256()?;
        let pin = || VerificationKey::from_spki(&key.public_key_der()?);
        let signer_id = SelectorText::new("fixture-local")?;
        let digest = Sha256Digest::hash_content(b"test-only decision");
        let signer = TestSigner {
            id: signer_id.clone(),
            calls: Cell::new(0),
            respond: |bytes: &[u8]| -> Result<_, Box<dyn Error>> { Ok(other_key.sign(bytes)?) },
        };
        let authority =
            AttestationSigningAuthority::new(signer_id.clone(), digest, pin()?, &signer);
        let cancellation = CancellationToken::default();
        let cancelled = CancellationToken::default();
        cancelled.cancel();
        let unrelated = Sha256Digest::hash_content(b"unapproved decision");
        assert!(!authority.authorizes(&signer_id, unrelated));
        assert!(authority.authorizes(&signer_id, digest));
        assert!(matches!(
            sign_payload(b"exact payload".to_vec(), &cancelled, &authority),
            Err(DecisionSigningError::Cancelled)
        ));
        check_wire_budget(
            MAX_REPORT_JSON_BYTES * 2 / 3,
            &KeyId::new(signer_id.as_str()),
        )?;
        assert!(matches!(
            sign_payload(vec![0; MAX_REPORT_JSON_BYTES], &cancellation, &authority),
            Err(DecisionSigningError::Limit)
        ));
        assert_eq!(signer.calls.get(), 0);
        assert!(matches!(
            sign_payload(b"exact payload".to_vec(), &cancellation, &authority),
            Err(DecisionSigningError::IncorrectSignature)
        ));
        assert_eq!(signer.calls.get(), 1);

        let wrong_bytes = TestSigner {
            id: signer_id.clone(),
            calls: Cell::new(0),
            respond: |_: &[u8]| -> Result<_, Box<dyn Error>> { Ok(key.sign(b"other payload")?) },
        };
        let authority =
            AttestationSigningAuthority::new(signer_id.clone(), digest, pin()?, &wrong_bytes);
        assert!(matches!(
            sign_payload(b"exact payload".to_vec(), &cancellation, &authority),
            Err(DecisionSigningError::IncorrectSignature)
        ));
        assert_eq!(wrong_bytes.calls.get(), 1);

        for (response, expected_limit) in [
            (
                Ok(SignatureBytes::new(vec![0; MAX_SIGNATURE_BYTES + 1])),
                true,
            ),
            (Err("fixture signer failure"), false),
        ] {
            let rejected = TestSigner {
                id: signer_id.clone(),
                calls: Cell::new(0),
                respond: |_: &[u8]| -> Result<_, Box<dyn Error>> { Ok(response.clone()?) },
            };
            let authority =
                AttestationSigningAuthority::new(signer_id.clone(), digest, pin()?, &rejected);
            assert!(matches!(
                (
                    sign_payload(b"exact payload".to_vec(), &cancellation, &authority),
                    expected_limit
                ),
                (Err(DecisionSigningError::Limit), true)
                    | (Err(DecisionSigningError::Provider), false)
            ));
            assert_eq!(rejected.calls.get(), 1);
        }
        Ok(())
    }
}
