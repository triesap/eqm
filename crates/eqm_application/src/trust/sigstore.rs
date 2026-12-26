//! Offline Sigstore certificate-backed bundle backend.

use super::eligibility::{authenticated_times_match, material_dates_match, revocation_matches};
use super::{
    AdapterVerification, EvidenceVerifier, SignerIdentityKind, VerificationError,
    VerificationMaterialRole, VerificationRequest,
};
use crate::authority::AuthorityProgram;
use crate::preparation_cache::{PreparationCache, retention_weight};
use eqm_domain::{MAX_RAW_EVIDENCE_BYTES, SelectorText, Sha256Digest, UtcInstant};
use eqm_engine::{VerificationCheck, VerificationDimension};
use sigstore_verify::crypto::FulcioCiClaims;
use sigstore_verify::trust_root::TrustedRoot;
use sigstore_verify::types::{Bundle, HashAlgorithm, SignatureContent};
use sigstore_verify::{IdentityMatcher, SubjectAltName, VerificationPolicy, Verifier};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::{self, Display, Formatter};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

/// Offline signature verification with an exact, separately pinned trust root.
///
/// Signature verification here grants no EQM authority. The protected adapter
/// owns request binding, verification dimensions and applicability decisions.
pub struct SigstoreBundleVerifier {
    verifier: Verifier,
    policy: VerificationPolicy,
    trust_started_by: i128,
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
        // The pinned backend also consults host time for log keys and
        // timestamp authorities. Memoize only after all pinned windows start.
        let trust_started_by = root
            .tlogs
            .iter()
            .map(|log| log.public_key.valid_for)
            .chain(root.ctlogs.iter().map(|log| log.public_key.valid_for))
            .chain(root.certificate_authorities.iter().map(|ca| ca.valid_for))
            .chain(root.timestamp_authorities.iter().map(|tsa| tsa.valid_for))
            .flatten()
            .map(|range| unix_nanos(range.start.as_second(), range.start.subsec_nanosecond()))
            .max()
            .unwrap_or(i128::MIN);
        Ok(Self {
            verifier,
            policy,
            trust_started_by,
        })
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
        let fresh_host_floor = bundle
            .verification_material
            .tlog_entries
            .iter()
            .filter_map(|entry| entry.integrated_time)
            .map(|time| unix_nanos(time.as_second(), time.subsec_nanosecond()))
            .fold(self.trust_started_by, i128::max);
        Ok(VerifiedSigner {
            signer: SelectorText::new(signer.as_str())
                .map_err(|_| SigstoreVerificationError::Identity)?,
            issuer: SelectorText::new(issuer).map_err(|_| SigstoreVerificationError::Issuer)?,
            kind,
            authenticated_signing_times: result
                .verified_timestamps()
                .iter()
                .map(|time| {
                    let nanos = time.subsec_nanosecond();
                    let seconds = time.as_second() - i64::from(nanos < 0);
                    UtcInstant::from_unix_parts(seconds, nanos.rem_euclid(1_000_000_000) as u32)
                })
                .collect::<Result<_, _>>()
                .map_err(|_| SigstoreVerificationError::Rejected)?,
            ci: result
                .certificate()
                .ok_or(SigstoreVerificationError::Rejected)?
                .ci_claims
                .clone(),
            fresh_host_floor,
        })
    }
}

fn unix_nanos(seconds: i64, subseconds: impl Into<i128>) -> i128 {
    i128::from(seconds) * 1_000_000_000 + subseconds.into()
}

#[derive(Clone, Debug)]
struct VerifiedSigner {
    signer: SelectorText,
    issuer: SelectorText,
    kind: SignerIdentityKind,
    authenticated_signing_times: BTreeSet<UtcInstant>,
    ci: FulcioCiClaims,
    fresh_host_floor: i128,
}

#[derive(Debug)]
struct CachedSigner {
    request: Sha256Digest,
    signer: VerifiedSigner,
}

impl CachedSigner {
    fn can_reuse_at(&self, request: Sha256Digest, host_time: UtcInstant) -> bool {
        self.request == request
            && unix_nanos(host_time.unix_seconds(), host_time.subsec_nanos())
                >= self.signer.fresh_host_floor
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
    checked_signers: Mutex<PreparationCache<CachedSigner>>,
}

impl SigstoreEvidenceVerifier {
    /// Builds the adapter for an operator-approved program identity and artifact.
    #[must_use]
    pub const fn new(program: AuthorityProgram) -> Self {
        Self {
            program,
            checked_signers: Mutex::new(PreparationCache::new()),
        }
    }

    fn checked_signer(
        &self,
        request: &VerificationRequest<'_>,
    ) -> Result<VerifiedSigner, SignatureInputError> {
        // Only authenticated signature facts for this verifier instance are
        // reused. The admitted identity binds bytes, roles, verifier artifact,
        // evaluator, trust configuration, subject, time, and replay domain.
        if material_dates_match(request) != Some(true) {
            return verify_selected_bundle(request);
        }
        // Sample the clock used by the backend solely for its reuse guard.
        // The operation's evaluation time remains the bound request value.
        let Ok(host_time) = UtcInstant::from_system_time(SystemTime::now()) else {
            return verify_selected_bundle(request);
        };
        self.checked_signer_at(
            request.identity(),
            host_time,
            |signer| {
                authenticated_times_match(request, &signer.authenticated_signing_times)
                    == Some(true)
            },
            || verify_selected_bundle(request),
        )
    }

    fn checked_signer_at(
        &self,
        exact: Sha256Digest,
        host_time: UtcInstant,
        eligible: impl Fn(&VerifiedSigner) -> bool,
        verify: impl FnOnce() -> Result<VerifiedSigner, SignatureInputError>,
    ) -> Result<VerifiedSigner, SignatureInputError> {
        if let Ok(entries) = self.checked_signers.lock()
            && let Some(hit) = entries.get(|entry| entry.can_reuse_at(exact, host_time))
            && eligible(&hit.signer)
        {
            return Ok(hit.signer.clone());
        }
        let signer = verify()?;
        if eligible(&signer) {
            let checked = CachedSigner {
                request: exact,
                signer: signer.clone(),
            };
            if checked.can_reuse_at(exact, host_time)
                && let Some(weight) = retention_weight(&checked)
                && let Ok(mut entries) = self.checked_signers.lock()
                && entries.get(|entry| entry.request == exact).is_none()
            {
                entries.insert(weight, Arc::new(checked));
            }
        }
        Ok(signer)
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
        use VerificationDimension::{
            Identity, Issuer, Material, Revocation, Signature, SignerAuthority, TemporalEligibility,
        };
        let mut observed = AdapterVerification {
            request: request.identity(),
            checks: BTreeMap::new(),
            authenticated_signing_times: BTreeSet::new(),
            signer: None,
            signer_identity_kind: None,
            issuer: None,
            signer_authorization: None,
            builder: None,
            builder_parameters: None,
            producer: None,
            subject: None,
            grouped_subject: None,
            selection: None,
            material: None,
            effective_trust: None,
            source_content: None,
        };
        match self.checked_signer(request) {
            Ok(signer) => {
                observed.authenticated_signing_times = signer.authenticated_signing_times;
                observed.signer = Some(signer.signer);
                observed.signer_identity_kind = Some(signer.kind);
                observed.issuer = Some(signer.issuer);
                observed.checks.extend([
                    (Signature, VerificationCheck::Passed),
                    (Identity, VerificationCheck::Passed),
                    (Issuer, VerificationCheck::Passed),
                ]);
                if !observed.authenticated_signing_times.is_empty() {
                    observed
                        .checks
                        .insert(TemporalEligibility, VerificationCheck::Passed);
                }
                if let Some(current) = revocation_matches(request) {
                    let check = if current {
                        VerificationCheck::Passed
                    } else {
                        VerificationCheck::Rejected
                    };
                    observed.checks.insert(Revocation, check);
                    if current
                        && request.originals().material.values().all(|original| {
                            matches!(
                                original.role,
                                VerificationMaterialRole::TrustRoots
                                    | VerificationMaterialRole::Bundle
                                    | VerificationMaterialRole::Revocation
                            )
                        })
                    {
                        observed.material = Some(
                            request
                                .originals()
                                .material
                                .iter()
                                .map(|(digest, original)| (*digest, original.role))
                                .collect(),
                        );
                        observed.checks.insert(Material, VerificationCheck::Passed);
                    }
                }
                if let Some(authorization) = request.signer_authorization() {
                    observed.signer_authorization = Some(authorization.digest()?);
                    let verdict = if authorization.permits(request.binding()) {
                        VerificationCheck::Passed
                    } else {
                        VerificationCheck::Rejected
                    };
                    observed.checks.insert(SignerAuthority, verdict);
                }
                observe_verified_build(request, &signer.ci, &mut observed);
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

fn observe_verified_build(
    request: &VerificationRequest<'_>,
    ci: &FulcioCiClaims,
    observed: &mut AdapterVerification,
) {
    use VerificationCheck::{Passed, Rejected};
    use VerificationDimension::{ExecutionContext, Producer, Subject};

    let Some(producer) = request.signed_producer() else {
        return;
    };
    if request
        .admitted_evidence()
        .is_some_and(|admitted| !request.matches_admitted_policy(admitted))
    {
        observed.checks.insert(ExecutionContext, Rejected);
    }
    observed.producer = Some(producer.clone());
    let policy = request.policy();
    match certificate_builder_parameters(ci) {
        Ok(parameters) => {
            let exact_builder = ci.build_signer_uri.is_some()
                && ci.build_signer_digest.is_some()
                && policy.builder_parameters.as_ref() == Some(&parameters);
            if exact_builder {
                observed.builder = Some(policy.builder.clone());
                observed.checks.insert(Producer, Passed);
            } else if policy
                .builder_parameters
                .as_ref()
                .is_some_and(|expected| expected != &parameters)
            {
                observed.checks.insert(Producer, Rejected);
            }
            observed.builder_parameters = Some(parameters);
        }
        Err(_) => {
            observed.checks.insert(Producer, Rejected);
        }
    }
    if producer != &policy.producer {
        observed.checks.insert(Producer, Rejected);
    }

    let subject = &request.binding().subject;
    if request.has_signed_subject() {
        observed.subject = Some(subject.clone());
    }
    let repository = ci
        .source_repository_uri
        .as_deref()
        .map(|uri| uri == subject.repository().as_str());
    let commit = ci
        .source_repository_digest
        .as_deref()
        .map(|value| value == subject.source_commit().as_str());
    let subject_checks = [repository, commit];
    if subject_checks.contains(&Some(false)) {
        observed.checks.insert(Subject, Rejected);
    } else if subject_checks == [Some(true); 2] && request.has_signed_subject() {
        observed.checks.insert(Subject, Passed);
    }
}

fn certificate_builder_parameters(
    ci: &FulcioCiClaims,
) -> Result<BTreeMap<SelectorText, SelectorText>, VerificationError> {
    let legacy = &ci.deprecated_github;
    [
        ("build_signer_uri", &ci.build_signer_uri),
        ("build_signer_digest", &ci.build_signer_digest),
        ("runner_environment", &ci.runner_environment),
        ("source_repository_ref", &ci.source_repository_ref),
        (
            "source_repository_identifier",
            &ci.source_repository_identifier,
        ),
        (
            "source_repository_owner_uri",
            &ci.source_repository_owner_uri,
        ),
        (
            "source_repository_owner_identifier",
            &ci.source_repository_owner_identifier,
        ),
        ("build_config_uri", &ci.build_config_uri),
        ("build_config_digest", &ci.build_config_digest),
        ("build_trigger", &ci.build_trigger),
        ("run_invocation_uri", &ci.run_invocation_uri),
        (
            "source_repository_visibility_at_signing",
            &ci.source_repository_visibility_at_signing,
        ),
        ("deployment_environment", &ci.deployment_environment),
        ("token_subject", &ci.token_subject),
        ("github_workflow_trigger", &legacy.workflow_trigger),
        ("github_workflow_sha", &legacy.workflow_sha),
        ("github_workflow_name", &legacy.workflow_name),
        ("github_workflow_repository", &legacy.workflow_repository),
        ("github_workflow_ref", &legacy.workflow_ref),
    ]
    .into_iter()
    .filter_map(|(key, value)| value.as_deref().map(|value| (key, value)))
    .map(|(key, value)| {
        Ok((
            SelectorText::new(key).map_err(|_| VerificationError::InvalidRequest)?,
            SelectorText::new(value).map_err(|_| VerificationError::InvalidRequest)?,
        ))
    })
    .collect()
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
    fn checked_signer_requires_the_exact_request_and_valid_backend_time()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = SIGSTORE_STAGING_TRUSTED_ROOT.as_bytes();
        let signer = SelectorText::new("jku@goto.fi")?;
        let issuer = SelectorText::new("https://github.com/login/oauth")?;
        let verifier =
            SigstoreBundleVerifier::new(root, Sha256Digest::hash_content(root), &signer, &issuer)?;
        let checked = CachedSigner {
            request: Sha256Digest::hash_content(b"exact admitted request"),
            signer: verifier.verify_signer(
                include_bytes!("../../tests/fixtures/sigstore/staging-rekor-v2.txt"),
                include_bytes!("../../tests/fixtures/sigstore/staging-rekor-v2.txt.sigstore.json"),
            )?,
        };
        let floor = checked.signer.fresh_host_floor;
        let instant = |nanos: i128| -> Result<UtcInstant, Box<dyn std::error::Error>> {
            Ok(UtcInstant::from_unix_parts(
                nanos.div_euclid(1_000_000_000).try_into()?,
                nanos.rem_euclid(1_000_000_000).try_into()?,
            )?)
        };
        assert!(!checked.can_reuse_at(checked.request, instant(floor - 1)?));
        assert!(checked.can_reuse_at(checked.request, instant(floor)?));
        assert!(!checked.can_reuse_at(
            Sha256Digest::hash_content(b"historical or changed context"),
            instant(floor)?
        ));

        let program = AuthorityProgram {
            identity: "producer://ci/fixture/sigstore".parse()?,
            artifact: Sha256Digest::hash_content(b"fixture verifier"),
        };
        let adapter = SigstoreEvidenceVerifier::new(program.clone());
        let refused = || Err(SignatureInputError::Missing);
        let exact = checked.request;
        let now = instant(floor)?;
        assert!(
            adapter
                .checked_signer_at(exact, now, |_| true, refused)
                .is_err()
        );
        let cold = adapter
            .checked_signer_at(exact, now, |_| true, || Ok(checked.signer))
            .map_err(|_| "successful native signature is retained")?;
        let warm = adapter
            .checked_signer_at(exact, now, |_| true, refused)
            .map_err(|_| "exact eligible signer is reused")?;
        assert_eq!(cold.signer, warm.signer);
        assert_eq!(
            cold.authenticated_signing_times,
            warm.authenticated_signing_times
        );
        assert!(
            adapter
                .checked_signer_at(exact, now, |_| false, refused)
                .is_err()
        );
        assert!(
            adapter
                .checked_signer_at(exact, instant(floor - 1)?, |_| true, refused)
                .is_err()
        );
        let other_adapter = SigstoreEvidenceVerifier::new(AuthorityProgram {
            artifact: Sha256Digest::hash_content(b"changed verifier artifact"),
            ..program
        });
        assert!(
            other_adapter
                .checked_signer_at(exact, now, |_| true, refused)
                .is_err()
        );
        Ok(())
    }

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
