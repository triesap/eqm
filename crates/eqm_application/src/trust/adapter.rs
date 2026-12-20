//! Protected, structured verification adapter boundary.

use super::eligibility::{material_dates_match, revocation_matches, signing_time_matches};
use super::{
    SignerAuthorization, SignerIdentityKind, VerificationEligibility, grouped_signer_scope_digest,
    protected_verification_binding_digest, verification_subject_digest,
};
use crate::authority::AuthorityProgram;
use crate::{PreparedObligationIdentities, PreparedObligations};
use eqm_domain::{
    EvidenceSubject, ExpectedSelectionManifestDigest, MAX_RAW_EVIDENCE_BYTES, ProducerRef,
    RawObjectDigest, SelectorText, Sha256Digest, TargetId, TrustConfigurationDigest, TrustLevel,
    UtcInstant,
};
use eqm_engine::{
    ObligationKey, ReferenceObjects, VerificationAssessment, VerificationBinding,
    VerificationCheck, VerificationDimension, VerificationFacts, VerificationObject,
    assess_independent_verification,
};
use eqm_manifest::canonicalize_expected_selection_v2;
use eqm_manifest::confined::MAX_INGRESS_BATCH_BYTES;
use eqm_protocol::{AdmittedEvidenceV2, InventoryDto, ReleaseRecordDto, RuntimeFactsDto};
use std::collections::{BTreeMap, BTreeSet};
use std::error::Error;
use std::fmt::{self, Display, Formatter};

const MAX_MATERIAL_ORIGINALS: usize = 64;

/// The use of one supporting original expected by the verifier.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum VerificationMaterialRole {
    /// Detached signature bytes.
    Signature,
    /// A signed verification bundle.
    Bundle,
    /// Issued certificate or chain.
    CertificateChain,
    /// Approved verification roots or public-key material.
    TrustRoots,
    /// Authenticated signing-time evidence.
    Timestamp,
    /// Authenticated revocation evidence.
    Revocation,
    /// Transparency material.
    Transparency,
}

impl VerificationMaterialRole {
    pub(super) const fn as_str(self) -> &'static str {
        match self {
            Self::Signature => "signature",
            Self::Bundle => "bundle",
            Self::CertificateChain => "certificate_chain",
            Self::TrustRoots => "trust_roots",
            Self::Timestamp => "timestamp",
            Self::Revocation => "revocation",
            Self::Transparency => "transparency",
        }
    }
}

/// One exact supporting original and its intended verification role.
pub struct VerificationMaterial<'a> {
    /// The role bound to the original in the request.
    pub role: VerificationMaterialRole,
    /// Exact bytes retained for verification.
    pub bytes: &'a [u8],
}

/// Exact originals supplied to a verifier.
pub struct VerificationOriginals<'a> {
    /// Exact immutable payload to be verified.
    pub payload: &'a [u8],
    /// Independently expected raw digest of the payload.
    pub payload_digest: Sha256Digest,
    /// Bounded signature, bundle and supporting originals indexed by raw digest.
    pub material: BTreeMap<Sha256Digest, VerificationMaterial<'a>>,
}

/// Explicit expected signer, producer and policy values. This projection must
/// match the trust configuration pinned by protected evaluation.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct VerificationPolicy {
    /// Operator-selected verifier identity.
    pub verifier: ProducerRef,
    /// Exact authenticated signer identity.
    pub signer: SelectorText,
    /// Exact authenticated issuer.
    pub issuer: SelectorText,
    /// Identity of the approved signer authorization.
    pub signer_authorization: Sha256Digest,
    /// Additional exact permits for other independently checked object families.
    pub additional_signer_authorizations: BTreeSet<Sha256Digest>,
    /// Exact expected builder.
    pub builder: ProducerRef,
    /// Exact builder parameters selected by protected authority.
    pub builder_parameters: Option<BTreeMap<SelectorText, SelectorText>>,
    /// Exact primary and grouped subject projections pinned by protected authority.
    pub subjects: BTreeSet<Sha256Digest>,
    /// Protected limits for authenticated signing time and active trust material.
    pub eligibility: Option<VerificationEligibility>,
    /// Exact expected producer.
    pub producer: ProducerRef,
    /// Independently pinned supporting material required for the checks.
    pub required_material: BTreeMap<Sha256Digest, VerificationMaterialRole>,
}

impl VerificationPolicy {
    /// Computes the versioned policy projection pinned by the operator.
    pub fn digest(&self) -> Result<TrustConfigurationDigest, VerificationError> {
        if self.required_material.is_empty()
            || self.required_material.len() > MAX_MATERIAL_ORIGINALS
        {
            return Err(VerificationError::InvalidRequest);
        }
        let mut bytes = serde_json::to_vec(&(
            "eqm:verification-policy:v1",
            self.verifier.as_str(),
            self.signer.as_str(),
            self.issuer.as_str(),
            self.signer_authorization.to_string(),
            self.builder.as_str(),
            self.producer.as_str(),
            self.required_material
                .iter()
                .map(|(digest, role)| (digest.to_string(), role.as_str()))
                .collect::<Vec<_>>(),
        ))
        .map_err(|_| VerificationError::InvalidRequest)?;
        if !self.additional_signer_authorizations.is_empty() {
            for grant in &self.additional_signer_authorizations {
                super::member(&mut bytes, 1, grant.to_string().as_bytes());
            }
        }
        if self.builder_parameters.is_none()
            && self.subjects.is_empty()
            && self.eligibility.is_none()
        {
            return Ok(TrustConfigurationDigest::hash_content(&bytes));
        }
        let builder_parameters = self.builder_parameters.as_ref().map(|parameters| {
            parameters
                .iter()
                .map(|(key, value)| (key.as_str(), value.as_str()))
                .collect::<Vec<_>>()
        });
        let with_expectations = serde_json::to_vec(&(
            "eqm:verification-expectation-policy:v1",
            Sha256Digest::hash_content(&bytes).to_string(),
            builder_parameters,
            self.subjects
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>(),
        ))
        .map_err(|_| VerificationError::InvalidRequest)?;
        let Some(eligibility) = &self.eligibility else {
            return Ok(TrustConfigurationDigest::hash_content(&with_expectations));
        };
        if eligibility
            .material_validity
            .keys()
            .any(|digest| !self.required_material.contains_key(digest))
        {
            return Err(VerificationError::InvalidRequest);
        }
        let policy = serde_json::to_vec(&(
            "eqm:verification-eligibility-policy:v1",
            Sha256Digest::hash_content(&with_expectations).to_string(),
            eligibility.digest()?.to_string(),
        ))
        .map_err(|_| VerificationError::InvalidRequest)?;
        Ok(TrustConfigurationDigest::hash_content(&policy))
    }
}

/// Components from one checked protected preparation.
#[derive(Clone, Copy)]
pub struct VerificationCoordinates<'a> {
    /// Protected preparation with a matched evaluator receipt.
    pub preparation: &'a PreparedObligations<'a>,
    /// Exact obligation identities for the frozen preparation.
    pub identities: &'a PreparedObligationIdentities,
    /// Exact consuming obligation coordinate.
    pub coordinate: &'a ObligationKey,
    /// Consuming implementation at that coordinate, including grouped scopes.
    pub target: &'a TargetId,
    /// Exact mandatory object, subject, context and evaluation time.
    pub binding: &'a VerificationBinding,
}

/// Bounded request built only after checking protected preparation and pins.
pub struct VerificationRequest<'a> {
    originals: VerificationOriginals<'a>,
    admitted_evidence: Option<&'a AdmittedEvidenceV2>,
    bound_original: bool,
    signed_producer: Option<ProducerRef>,
    signed_subject: bool,
    reference_projection: Option<Sha256Digest>,
    signer_authorization: Option<&'a SignerAuthorization>,
    coordinates: VerificationCoordinates<'a>,
    policy: &'a VerificationPolicy,
    verifier: AuthorityProgram,
    identity: Sha256Digest,
    minimum_trust: TrustLevel,
}

impl<'a> VerificationRequest<'a> {
    /// Builds a diagnostic request whose original has no typed object binding.
    /// Mandatory input checks require the constructor for that object family.
    pub fn new(
        originals: VerificationOriginals<'a>,
        coordinates: VerificationCoordinates<'a>,
        policy: &'a VerificationPolicy,
    ) -> Result<Self, VerificationError> {
        if matches!(
            coordinates.binding.object,
            VerificationObject::Evidence(_) | VerificationObject::EvidenceV1(_)
        ) {
            return Err(VerificationError::InvalidRequest);
        }
        Self::prepare(originals, None, false, None, false, coordinates, policy)
    }

    /// Builds an evidence request from the checked raw and semantic identities of the same original.
    pub fn for_evidence(
        evidence: &'a AdmittedEvidenceV2,
        material: BTreeMap<Sha256Digest, VerificationMaterial<'a>>,
        coordinates: VerificationCoordinates<'a>,
        policy: &'a VerificationPolicy,
    ) -> Result<Self, VerificationError> {
        if coordinates.binding.object != VerificationObject::Evidence(evidence.semantic_identity())
            || &coordinates.binding.subject != evidence.result().subject()
            || coordinates.target != evidence.result().target()
        {
            return Err(VerificationError::InvalidRequest);
        }
        Self::prepare(
            VerificationOriginals {
                payload: evidence.raw_bytes(),
                payload_digest: Sha256Digest::hash_content(evidence.raw_bytes()),
                material,
            },
            Some(evidence),
            true,
            Some(evidence.result().producer().clone()),
            true,
            coordinates,
            policy,
        )
    }

    pub(super) fn for_bound_original(
        originals: VerificationOriginals<'a>,
        coordinates: VerificationCoordinates<'a>,
        policy: &'a VerificationPolicy,
        producer: Option<ProducerRef>,
        signed_subject: bool,
    ) -> Result<Self, VerificationError> {
        Self::prepare(
            originals,
            None,
            true,
            producer,
            signed_subject,
            coordinates,
            policy,
        )
    }

    fn prepare(
        originals: VerificationOriginals<'a>,
        admitted_evidence: Option<&'a AdmittedEvidenceV2>,
        bound_original: bool,
        signed_producer: Option<ProducerRef>,
        signed_subject: bool,
        coordinates: VerificationCoordinates<'a>,
        policy: &'a VerificationPolicy,
    ) -> Result<Self, VerificationError> {
        check_originals(&originals)?;
        let binding = coordinates.binding;
        if policy.subjects.is_empty() {
            return Err(VerificationError::MissingSubjectExpectation);
        }
        let requested =
            verification_subject_digest(&binding.subject, binding.grouped_subjects.as_deref())
                .map_err(|_| VerificationError::InvalidRequest)?;
        if !policy.subjects.contains(&requested) {
            return Err(VerificationError::InvalidRequest);
        }
        if !coordinates.identities.matches_verification_subject(
            coordinates.coordinate,
            coordinates.target,
            coordinates.binding,
        ) {
            return Err(VerificationError::InvalidRequest);
        }
        let context = protected_verification_binding_digest(
            coordinates.binding,
            coordinates.preparation,
            coordinates.identities,
            coordinates.coordinate,
        )
        .map_err(|_| VerificationError::InvalidRequest)?;
        let receipt = coordinates
            .preparation
            .evaluator_receipt()
            .ok_or(VerificationError::InvalidRequest)?;
        if policy.digest()? != receipt.trust_configuration() {
            return Err(VerificationError::InvalidRequest);
        }
        let verifier = receipt
            .verifier(&policy.verifier)
            .ok_or(VerificationError::MissingVerifier)?;
        let obligation = coordinates
            .identities
            .universe()
            .obligations()
            .get(coordinates.coordinate)
            .ok_or(VerificationError::InvalidRequest)?;
        let mut bytes = serde_json::to_vec(&(
            "eqm:verification-request:v1",
            context.to_string(),
            coordinates.target.as_str(),
            originals.payload_digest.to_string(),
            originals
                .material
                .iter()
                .map(|(digest, material)| (digest.to_string(), material.role.as_str()))
                .collect::<Vec<_>>(),
            verifier.identity.as_str(),
            verifier.artifact.to_string(),
        ))
        .map_err(|_| VerificationError::InvalidRequest)?;
        if bound_original {
            super::member(&mut bytes, 0, b"eqm:bound-verification-original:v1");
        }
        Ok(Self {
            originals,
            admitted_evidence,
            bound_original,
            signed_producer,
            signed_subject,
            reference_projection: None,
            signer_authorization: None,
            coordinates,
            policy,
            verifier,
            identity: Sha256Digest::hash_content(&bytes),
            minimum_trust: obligation.strength.minimum_trust,
        })
    }

    /// Returns the exact bytes and material selected for verification.
    #[must_use]
    pub const fn originals(&self) -> &VerificationOriginals<'a> {
        &self.originals
    }

    #[cfg(any(
        all(target_os = "macos", target_arch = "aarch64"),
        all(target_os = "linux", target_arch = "x86_64")
    ))]
    pub(crate) fn with_archived_originals<'b>(
        &'b self,
        retained: &'b [eqm_domain::RawEvidenceObject],
    ) -> Result<VerificationRequest<'b>, VerificationError> {
        let retained: BTreeMap<_, _> = retained
            .iter()
            .map(|original| (original.digest(), original.bytes()))
            .collect();
        let expected = super::provenance::originals(self);
        if !retained
            .keys()
            .map(|digest| digest.as_digest())
            .eq(expected.keys().copied())
        {
            return Err(VerificationError::ForeignResult);
        }
        let original = |bytes: &[u8]| {
            retained
                .get(&RawObjectDigest::hash_content(bytes))
                .copied()
                .filter(|retained| *retained == bytes)
                .ok_or(VerificationError::ForeignResult)
        };
        let material = self
            .originals
            .material
            .iter()
            .map(|(digest, value)| {
                Ok((
                    *digest,
                    VerificationMaterial {
                        role: value.role,
                        bytes: original(value.bytes)?,
                    },
                ))
            })
            .collect::<Result<_, VerificationError>>()?;
        Ok(VerificationRequest {
            originals: VerificationOriginals {
                payload: original(self.originals.payload)?,
                payload_digest: self.originals.payload_digest,
                material,
            },
            admitted_evidence: self.admitted_evidence,
            bound_original: self.bound_original,
            signed_producer: self.signed_producer.clone(),
            signed_subject: self.signed_subject,
            reference_projection: self.reference_projection,
            signer_authorization: self.signer_authorization,
            coordinates: self.coordinates,
            policy: self.policy,
            verifier: self.verifier.clone(),
            identity: self.identity,
            minimum_trust: self.minimum_trust,
        })
    }

    /// Returns the admitted, domain-separated raw identity of an evidence object.
    #[must_use]
    pub const fn raw_evidence_identity(&self) -> Option<RawObjectDigest> {
        match self.admitted_evidence {
            Some(evidence) => Some(evidence.raw_identity()),
            None => None,
        }
    }

    pub(super) const fn admitted_evidence(&self) -> Option<&AdmittedEvidenceV2> {
        self.admitted_evidence
    }

    pub(super) const fn signed_producer(&self) -> Option<&ProducerRef> {
        self.signed_producer.as_ref()
    }

    pub(super) const fn has_signed_subject(&self) -> bool {
        self.signed_subject
    }

    pub(super) fn with_reference_projection(
        mut self,
        projection: Result<Vec<u8>, serde_json::Error>,
    ) -> Result<Self, VerificationError> {
        self.reference_projection = Some(Sha256Digest::hash_content(
            &projection.map_err(|_| VerificationError::InvalidRequest)?,
        ));
        Ok(self)
    }

    pub(super) fn matches_admitted_policy(&self, evidence: &AdmittedEvidenceV2) -> bool {
        self.coordinates
            .identities
            .matches_verification_policy(evidence.contract_digest(), evidence.policy_digest())
    }

    /// Returns the exact expected object, subject and protected evaluation time.
    #[must_use]
    pub const fn binding(&self) -> &VerificationBinding {
        self.coordinates.binding
    }

    #[cfg(any(
        all(target_os = "macos", target_arch = "aarch64"),
        all(target_os = "linux", target_arch = "x86_64")
    ))]
    pub(crate) const fn target(&self) -> &TargetId {
        self.coordinates.target
    }

    /// Returns the independently pinned selection of trust checks and values.
    #[must_use]
    pub const fn policy(&self) -> &VerificationPolicy {
        self.policy
    }

    #[cfg(any(
        all(target_os = "macos", target_arch = "aarch64"),
        all(target_os = "linux", target_arch = "x86_64")
    ))]
    pub(crate) fn retained_context(
        &self,
    ) -> Result<(&AuthorityProgram, Sha256Digest), VerificationError> {
        if !self.bound_original {
            return Err(VerificationError::InvalidRequest);
        }
        let evaluator = self
            .coordinates
            .identities
            .evaluator_receipt()
            .ok_or(VerificationError::InvalidRequest)?;
        Ok((&self.verifier, evaluator))
    }

    /// Attaches the exact authorization selected by the pinned operator policy.
    pub fn with_signer_authorization(
        mut self,
        authorization: &'a SignerAuthorization,
    ) -> Result<Self, VerificationError> {
        let digest = authorization.digest()?;
        if (digest != self.policy.signer_authorization
            && !self
                .policy
                .additional_signer_authorizations
                .contains(&digest))
            || authorization.signer != self.policy.signer
            || authorization.issuer != self.policy.issuer
            || self
                .signer_authorization
                .is_some_and(|previous| previous != authorization)
        {
            return Err(VerificationError::InvalidRequest);
        }
        if self.signer_authorization.is_none() {
            let bound = serde_json::to_vec(&(
                "eqm:authorized-verification-request:v1",
                self.identity.to_string(),
                digest.to_string(),
            ))
            .map_err(|_| VerificationError::InvalidRequest)?;
            self.identity = Sha256Digest::hash_content(&bound);
        }
        self.signer_authorization = Some(authorization);
        Ok(self)
    }

    /// Returns the independently selected signer grant, when supplied.
    #[must_use]
    pub const fn signer_authorization(&self) -> Option<&SignerAuthorization> {
        self.signer_authorization
    }

    /// Returns the exact request identity the adapter must echo.
    #[must_use]
    pub const fn identity(&self) -> Sha256Digest {
        self.identity
    }
}

fn check_originals(originals: &VerificationOriginals<'_>) -> Result<(), VerificationError> {
    if originals.payload.is_empty()
        || originals.payload.len() > MAX_RAW_EVIDENCE_BYTES
        || originals.material.len() > MAX_MATERIAL_ORIGINALS
        || Sha256Digest::hash_content(originals.payload) != originals.payload_digest
    {
        return Err(VerificationError::InvalidRequest);
    }
    let mut remaining = MAX_INGRESS_BATCH_BYTES - originals.payload.len();
    for (digest, material) in &originals.material {
        let bytes = material.bytes;
        if bytes.is_empty() || bytes.len() > MAX_RAW_EVIDENCE_BYTES {
            return Err(VerificationError::InvalidRequest);
        }
        remaining = remaining
            .checked_sub(bytes.len())
            .ok_or(VerificationError::InvalidRequest)?;
        if Sha256Digest::hash_content(bytes) != *digest {
            return Err(VerificationError::InvalidRequest);
        }
    }
    Ok(())
}

/// Individual conclusions returned by a trusted adapter. These values are
/// claims until checked against the same prepared request.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AdapterVerification {
    /// Exact request identity the adapter processed.
    pub request: Sha256Digest,
    /// Independent dimension checks. Omitted checks are unknown.
    pub checks: BTreeMap<VerificationDimension, VerificationCheck>,
    /// Authenticated signing times vouched for by the selected verifier.
    pub authenticated_signing_times: BTreeSet<UtcInstant>,
    /// Authenticated signer identity, when verified.
    pub signer: Option<SelectorText>,
    /// Authenticated signer identity kind, when verified.
    pub signer_identity_kind: Option<SignerIdentityKind>,
    /// Authenticated issuer, when verified.
    pub issuer: Option<SelectorText>,
    /// Exact signer authorization used for the check.
    pub signer_authorization: Option<Sha256Digest>,
    /// Independently verified builder.
    pub builder: Option<ProducerRef>,
    /// Authenticated security-relevant builder parameters.
    pub builder_parameters: Option<BTreeMap<SelectorText, SelectorText>>,
    /// Independently verified producer.
    pub producer: Option<ProducerRef>,
    /// Independently verified subject.
    pub subject: Option<EvidenceSubject>,
    /// Independently verified complete grouped subject scope.
    pub grouped_subject: Option<Sha256Digest>,
    /// Independently verified selection manifest identity.
    pub selection: Option<ExpectedSelectionManifestDigest>,
    /// The exact material digests checked by the adapter.
    pub material: Option<BTreeMap<Sha256Digest, VerificationMaterialRole>>,
    /// Independently concluded effective trust, when available.
    pub effective_trust: Option<TrustLevel>,
    /// Independently verified subject source content, when available.
    pub source_content: Option<Sha256Digest>,
}

/// Verification adapter registered by the protected operator capability.
/// Descriptive program identity alone does not admit an instance.
pub trait EvidenceVerifier {
    /// Exact adapter identity and artifact independently selected by the host.
    fn program(&self) -> &AuthorityProgram;

    /// Checks the request and returns each known dimension explicitly.
    fn verify(
        &self,
        request: &VerificationRequest<'_>,
    ) -> Result<AdapterVerification, VerificationError>;
}

/// Checked result of a protected adapter invocation.
///
/// This type has no public constructor or serialized trust flag. The result
/// records verification prerequisites and yields no release authorization.
/// ```compile_fail
/// let _: Result<eqm_application::VerificationReport, _> =
///     serde_json::from_str(r#"{"verified":true}"#);
/// ```
pub struct VerificationReport {
    request: Sha256Digest,
    evaluator_receipt: Sha256Digest,
    payload_digest: Sha256Digest,
    raw_evidence: Option<RawObjectDigest>,
    bound_original: bool,
    reference_projection: Option<Sha256Digest>,
    facts: VerificationFacts,
    assessment: VerificationAssessment,
}

impl VerificationReport {
    /// Returns the exact request that produced these conclusions.
    #[must_use]
    pub const fn request(&self) -> Sha256Digest {
        self.request
    }

    /// Exact independently checked evaluator receipt bound into the request.
    #[must_use]
    pub const fn evaluator_receipt(&self) -> Sha256Digest {
        self.evaluator_receipt
    }

    /// Returns the checked verification prerequisites, including unknown dimensions.
    #[must_use]
    pub const fn assessment(&self) -> &VerificationAssessment {
        &self.assessment
    }

    /// Plain SHA-256 of the exact original used by the verifier.
    #[must_use]
    pub const fn payload_digest(&self) -> Sha256Digest {
        self.payload_digest
    }

    /// Effective trust after all required checks passed for the exact binding.
    #[must_use]
    pub fn effective_trust(&self) -> Option<TrustLevel> {
        (self.assessment.status() == eqm_engine::VerificationStatus::MeetsMinimum)
            .then_some(self.facts.effective_trust)
            .flatten()
    }

    pub(crate) const fn facts(&self) -> &VerificationFacts {
        &self.facts
    }

    pub(crate) const fn has_bound_original(&self) -> bool {
        self.bound_original
    }

    pub(crate) const fn raw_evidence(&self) -> Option<RawObjectDigest> {
        self.raw_evidence
    }

    pub(crate) fn matches_reference_projection(&self, canonical: Sha256Digest) -> bool {
        self.effective_trust().is_some() && Some(canonical) == self.reference_projection
    }
}

pub(crate) fn checked_reference_objects<'a>(
    claims: &ReferenceObjects<'a>,
    required: &BTreeSet<VerificationBinding>,
    evaluator_receipt: Option<Sha256Digest>,
    reports: &BTreeMap<&VerificationBinding, Option<&VerificationReport>>,
) -> ReferenceObjects<'a> {
    let mut by_object = BTreeMap::<_, Vec<_>>::new();
    for binding in required {
        if let Some(report) = reports.get(binding).and_then(|report| *report)
            && Some(report.evaluator_receipt()) == evaluator_receipt
        {
            by_object.entry(&binding.object).or_default().push(report);
        }
    }
    let matches = |object, projection: Result<Vec<u8>, serde_json::Error>| {
        by_object.get(&object).is_some_and(|reports| {
            projection.is_ok_and(|bytes| {
                let digest = Sha256Digest::hash_content(&bytes);
                reports
                    .iter()
                    .any(|report| report.matches_reference_projection(digest))
            })
        })
    };
    ReferenceObjects {
        inventories: claims
            .inventories
            .iter()
            .filter(|&(&digest, &record)| {
                matches(
                    VerificationObject::Inventory(digest),
                    serde_json::to_vec(&InventoryDto::from(record)),
                )
            })
            .map(|(&digest, &record)| (digest, record))
            .collect(),
        runtime: claims
            .runtime
            .iter()
            .filter(|&(&digest, &record)| {
                matches(
                    VerificationObject::Runtime(digest),
                    serde_json::to_vec(&RuntimeFactsDto::from(record)),
                )
            })
            .map(|(&digest, &record)| (digest, record))
            .collect(),
        releases: claims
            .releases
            .iter()
            .filter(|&(&digest, &record)| {
                matches(
                    VerificationObject::Release(digest),
                    serde_json::to_vec(&ReleaseRecordDto::from(record)),
                )
            })
            .map(|(&digest, &record)| (digest, record))
            .collect(),
    }
}

#[cfg(test)]
mod reference_tests {
    use super::*;
    use eqm_domain::{
        AppVersion, BuildNumber, EvidenceScopeSubject, ObligationDigest, OccurrenceId,
        ReleaseRecord, Revision, RoleId, ScenarioParticipant, ScenarioSubject, SubjectAssignment,
        SubjectManifest, TargetConfigurationDigest,
    };
    use eqm_engine::CoverageSubjectManifest;
    use std::sync::Arc;

    #[test]
    fn supporting_projection_uses_the_exact_secondary_participant_binding()
    -> Result<(), Box<dyn Error>> {
        let primary = TargetId::new("mobile")?;
        let secondary = TargetId::new("desktop")?;
        let scope =
            EvidenceScopeSubject::TargetSet(BTreeSet::from([primary.clone(), secondary.clone()]));
        let subject = |configuration: TargetConfigurationDigest, build: &str| {
            Ok::<_, Box<dyn Error>>(EvidenceSubject::new(
                "https://example.com/fixture".parse()?,
                Sha256Digest::hash_content(b"sample repository"),
                scope.clone(),
                "a".repeat(40).parse()?,
                Some(SelectorText::new(build)?),
                Some(Sha256Digest::hash_content(build.as_bytes())),
                configuration.as_digest(),
            ))
        };
        let primary_configuration = TargetConfigurationDigest::hash_content(b"mobile config");
        let secondary_configuration = TargetConfigurationDigest::hash_content(b"desktop config");
        let primary_subject = subject(primary_configuration, "1")?;
        let secondary_subject = subject(secondary_configuration, "2")?;
        let primary_occurrence = OccurrenceId::new("primary")?;
        let secondary_occurrence = OccurrenceId::new("secondary")?;
        let assignment = |occurrence, value: &EvidenceSubject, configuration| {
            SubjectAssignment::new(
                occurrence,
                value.repository().clone(),
                value.source_commit().clone(),
                None,
                Some(configuration),
                None,
                value.build_id().cloned(),
                value.artifact_digest(),
            )
        };
        let grouped_subjects = Arc::new(CoverageSubjectManifest {
            participants: BTreeSet::from([
                ScenarioParticipant::new(
                    primary_occurrence.clone(),
                    RoleId::new("primary")?,
                    ScenarioSubject::Target(primary),
                ),
                ScenarioParticipant::new(
                    secondary_occurrence.clone(),
                    RoleId::new("secondary")?,
                    ScenarioSubject::Target(secondary.clone()),
                ),
            ]),
            subjects: SubjectManifest::new(
                SelectorText::new("group.fixture")?,
                Revision::new(1)?,
                vec![
                    assignment(primary_occurrence, &primary_subject, primary_configuration)?,
                    assignment(
                        secondary_occurrence,
                        &secondary_subject,
                        secondary_configuration,
                    )?,
                ],
            )?,
        });
        let digest = Sha256Digest::hash_content(b"fixture release identity");
        let time = "2026-01-02T03:04:05Z".parse()?;
        let record = ReleaseRecord::new(
            secondary,
            AppVersion::new("1.0.0")?,
            BuildNumber::new("2")?,
            secondary_subject.source_commit().clone(),
            secondary_subject
                .artifact_digest()
                .ok_or("fixture artifact")?,
            "production".parse()?,
            time,
            "producer://ci/fixture/2".parse()?,
            TrustLevel::SignedCi,
            digest,
        );
        let secondary_binding = VerificationBinding {
            object: VerificationObject::Release(digest),
            obligation: ObligationDigest::hash_content(b"shared scenario obligation"),
            subject: secondary_subject,
            grouped_subjects: Some(grouped_subjects),
            trust_configuration: TrustConfigurationDigest::hash_content(b"test policy"),
            evaluated_at: time,
        };
        let primary_binding = VerificationBinding {
            subject: primary_subject,
            ..secondary_binding.clone()
        };
        let evaluator = Sha256Digest::hash_content(b"protected evaluator");
        let facts = VerificationFacts {
            binding: secondary_binding.clone(),
            checks: VerificationDimension::ALL
                .into_iter()
                .map(|dimension| (dimension, VerificationCheck::Passed))
                .collect(),
            effective_trust: Some(TrustLevel::SignedCi),
            source_content: None,
        };
        let projection =
            Sha256Digest::hash_content(&serde_json::to_vec(&ReleaseRecordDto::from(&record))?);
        // Synthetic checked conclusions isolate the comparison join from adapter execution.
        let report = VerificationReport {
            request: Sha256Digest::hash_content(b"protected request"),
            evaluator_receipt: evaluator,
            payload_digest: projection,
            raw_evidence: None,
            bound_original: true,
            reference_projection: Some(projection),
            assessment: assess_independent_verification(
                &secondary_binding,
                Some(&facts),
                TrustLevel::SignedCi,
            ),
            facts,
        };
        let claims = ReferenceObjects {
            releases: BTreeMap::from([(digest, &record)]),
            ..Default::default()
        };
        let reports = BTreeMap::from([(&secondary_binding, Some(&report))]);
        let both = BTreeSet::from([primary_binding.clone(), secondary_binding.clone()]);
        assert!(
            checked_reference_objects(&claims, &both, Some(evaluator), &reports)
                .releases
                .contains_key(&digest)
        );
        let first_only = BTreeSet::from([primary_binding]);
        assert!(
            checked_reference_objects(&claims, &first_only, Some(evaluator), &reports)
                .releases
                .is_empty()
        );
        let mut substituted = ReleaseRecordDto::from(&record);
        substituted.channel = "development".to_owned();
        assert!(
            !report.matches_reference_projection(Sha256Digest::hash_content(&serde_json::to_vec(
                &substituted
            )?))
        );
        Ok(())
    }
}

/// Protected verification could not establish an applicable adapter response.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum VerificationError {
    /// The supplied request did not match the protected inputs or budgets.
    InvalidRequest,
    /// The protected policy did not supply any independently expected subjects.
    MissingSubjectExpectation,
    /// The request differs from the operation's captured current instant.
    EvaluationTimeMismatch,
    /// No matching verifier was independently configured.
    MissingVerifier,
    /// Verification material was unavailable or ineligible.
    Unavailable,
    /// The adapter response belongs to another request.
    ForeignResult,
}

impl Display for VerificationError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::InvalidRequest => "verification request differs from protected configuration",
            Self::MissingSubjectExpectation => {
                "verification requires a protected subject expectation"
            }
            Self::EvaluationTimeMismatch => {
                "verification request differs from the current evaluation instant"
            }
            Self::MissingVerifier => "evidence verifier is not configured for this request",
            Self::Unavailable => "verification material is unavailable",
            Self::ForeignResult => "verification adapter response belongs to another request",
        })
    }
}

impl Error for VerificationError {}

/// Verifies for current acceptance at the operation's independently captured instant.
pub fn verify_protected_input(
    request: &VerificationRequest<'_>,
    adapter: &dyn EvidenceVerifier,
    current_evaluation_time: UtcInstant,
) -> Result<VerificationReport, VerificationError> {
    if request.binding().evaluated_at != current_evaluation_time {
        return Err(VerificationError::EvaluationTimeMismatch);
    }
    assess_protected_input(request, adapter)
}

/// Historical evidence for an archived invocation.
pub struct HistoricalVerificationReport {
    report: VerificationReport,
    evaluated_at: UtcInstant,
}

impl HistoricalVerificationReport {
    /// Returns the distinct historical invocation identity.
    #[must_use]
    pub const fn request(&self) -> Sha256Digest {
        self.report.request()
    }

    /// Returns the archived evaluation time used to reproduce the result.
    #[must_use]
    pub const fn evaluated_at(&self) -> UtcInstant {
        self.evaluated_at
    }

    /// Returns the verification outcome at the archived evaluation time.
    #[must_use]
    pub const fn status(&self) -> eqm_engine::VerificationStatus {
        self.report.assessment().status()
    }

    /// Returns missing and rejected checks at the archived evaluation time.
    #[must_use]
    pub const fn reasons(&self) -> &BTreeSet<eqm_engine::VerificationReason> {
        self.report.assessment().reasons()
    }

    #[cfg(any(
        all(target_os = "macos", target_arch = "aarch64"),
        all(target_os = "linux", target_arch = "x86_64")
    ))]
    pub(crate) fn into_receipt_comparison(
        mut self,
        original: &VerificationRequest<'_>,
    ) -> Result<VerificationReport, VerificationError> {
        if self.request() != historical_request_identity(original.identity())? {
            return Err(VerificationError::ForeignResult);
        }
        // Stored receipt bytes encode the original invocation identity.
        // The replay adapter has already echoed the distinct historical one.
        self.report.request = original.identity();
        Ok(self.report)
    }
}

/// Replays the protected checks at the request's archived time.
pub fn verify_historical_input(
    mut request: VerificationRequest<'_>,
    adapter: &dyn EvidenceVerifier,
) -> Result<HistoricalVerificationReport, VerificationError> {
    request.identity = historical_request_identity(request.identity())?;
    Ok(HistoricalVerificationReport {
        evaluated_at: request.binding().evaluated_at,
        report: assess_protected_input(&request, adapter)?,
    })
}

fn historical_request_identity(origin: Sha256Digest) -> Result<Sha256Digest, VerificationError> {
    let historical =
        serde_json::to_vec(&("eqm:historical-verification-request:v1", origin.to_string()))
            .map_err(|_| VerificationError::InvalidRequest)?;
    Ok(Sha256Digest::hash_content(&historical))
}

fn assess_protected_input(
    request: &VerificationRequest<'_>,
    adapter: &dyn EvidenceVerifier,
) -> Result<VerificationReport, VerificationError> {
    let configured = request
        .coordinates
        .preparation
        .verifiers
        .get(&request.verifier.identity)
        .ok_or(VerificationError::MissingVerifier)?;
    if !std::ptr::addr_eq(adapter, *configured) || configured.program() != &request.verifier {
        return Err(VerificationError::MissingVerifier);
    }
    let observed = configured.verify(request)?;
    if observed.request != request.identity {
        return Err(VerificationError::ForeignResult);
    }
    use VerificationDimension::*;
    let material: BTreeMap<_, _> = request
        .originals
        .material
        .iter()
        .map(|(digest, original)| (*digest, original.role))
        .collect();
    let policy = request.policy;
    let material_complete = policy
        .required_material
        .iter()
        .all(|(digest, role)| material.get(digest) == Some(role));
    let signature_present = material.values().any(|role| {
        matches!(
            role,
            VerificationMaterialRole::Signature | VerificationMaterialRole::Bundle
        )
    });
    let binding = request.binding();
    let checks = VerificationDimension::ALL
        .into_iter()
        .map(|dimension| {
            let declared = observed
                .checks
                .get(&dimension)
                .copied()
                .unwrap_or(VerificationCheck::Unknown);
            let observed_matches = match dimension {
                Identity => observed.signer.as_ref().and_then(|value| {
                    let exact_value = value == &policy.signer;
                    match request.signer_authorization() {
                        Some(authorization) => observed
                            .signer_identity_kind
                            .map(|kind| exact_value && kind == authorization.identity_kind),
                        None => Some(exact_value),
                    }
                }),
                Issuer => observed
                    .issuer
                    .as_ref()
                    .map(|value| value == &policy.issuer),
                SignerAuthority if !signature_present => None,
                SignerAuthority => signer_authority_matches(request, &observed),
                Producer => combine_matches([
                    observed
                        .builder
                        .as_ref()
                        .map(|builder| builder == &policy.builder),
                    observed
                        .producer
                        .as_ref()
                        .map(|producer| producer == &policy.producer),
                    Some(
                        request
                            .signed_producer()
                            .is_none_or(|producer| producer == &policy.producer),
                    ),
                    observed
                        .builder_parameters
                        .as_ref()
                        .zip(policy.builder_parameters.as_ref())
                        .map(|(actual, expected)| actual == expected),
                ]),
                Subject => combine_matches([
                    request.bound_original.then_some(true),
                    observed
                        .subject
                        .as_ref()
                        .map(|subject| subject == &binding.subject),
                    grouped_subject_matches(binding, observed.grouped_subject),
                ]),
                ExecutionContext => observed
                    .selection
                    .and_then(|digest| selection_matches(request, digest)),
                Material => combine_matches([
                    material_complete.then_some(true),
                    observed.material.as_ref().map(|value| value == &material),
                    material_dates_match(request),
                ]),
                TemporalEligibility => signing_time_matches(request, &observed),
                Revocation => revocation_matches(request),
                Signature if !signature_present => None,
                Signature => Some(true),
            };
            let checked = match (declared, observed_matches) {
                (VerificationCheck::Passed, None) => VerificationCheck::Unknown,
                (_, Some(false)) => VerificationCheck::Rejected,
                (check, _) => check,
            };
            (dimension, checked)
        })
        .collect();
    let facts = VerificationFacts {
        binding: binding.clone(),
        checks,
        effective_trust: observed.effective_trust,
        source_content: observed.source_content,
    };
    let assessment = assess_independent_verification(binding, Some(&facts), request.minimum_trust);
    Ok(VerificationReport {
        request: request.identity,
        evaluator_receipt: request
            .coordinates
            .identities
            .evaluator_receipt()
            .ok_or(VerificationError::InvalidRequest)?,
        payload_digest: request.originals.payload_digest,
        raw_evidence: request.raw_evidence_identity(),
        bound_original: request.bound_original,
        reference_projection: request.reference_projection,
        facts,
        assessment,
    })
}

fn combine_matches<const N: usize>(checks: [Option<bool>; N]) -> Option<bool> {
    if checks.contains(&Some(false)) {
        return Some(false);
    }
    checks
        .iter()
        .all(|check| *check == Some(true))
        .then_some(true)
}

fn grouped_subject_matches(
    binding: &VerificationBinding,
    observed: Option<Sha256Digest>,
) -> Option<bool> {
    match (&binding.grouped_subjects, observed) {
        (None, None) => Some(true),
        (None, Some(_)) => Some(false),
        (Some(expected), Some(observed)) => Some(grouped_signer_scope_digest(expected) == observed),
        (Some(_), None) => None,
    }
}

fn selection_matches(
    request: &VerificationRequest<'_>,
    digest: ExpectedSelectionManifestDigest,
) -> Option<bool> {
    let selected = request
        .coordinates
        .preparation
        .protected_expected_selections
        .as_ref()?;
    let allowed = selected.digests().get(request.coordinates.coordinate);
    if !allowed.is_some_and(|allowed| allowed.contains(&digest)) {
        return Some(false);
    }
    let Some(evidence) = request.admitted_evidence() else {
        return Some(true);
    };
    if !request.matches_admitted_policy(evidence) {
        return Some(false);
    }
    let manifests = request
        .coordinates
        .identities
        .universe()
        .expected_selections()?
        .get(request.coordinates.coordinate)?;
    Some(manifests.iter().any(|manifest| {
        let source = manifest.source();
        source.binding_digest == evidence.binding_digest()
            && source.specification_digest == evidence.evidence_spec_digest()
            && &source.plan == evidence.lineage().plan()
            && &source.campaign == evidence.lineage().campaign()
            && manifest.kind() == evidence.result().kind()
            && canonicalize_expected_selection_v2(manifest)
                .is_ok_and(|selection| selection.digest() == digest)
    }))
}

fn signer_authority_matches(
    request: &VerificationRequest<'_>,
    observed: &AdapterVerification,
) -> Option<bool> {
    use VerificationDimension::{Identity, Issuer, Signature};

    let authorization = request.signer_authorization()?;
    let digest = observed.signer_authorization?;
    let signer = observed.signer.as_ref()?;
    let identity_kind = observed.signer_identity_kind?;
    let issuer = observed.issuer.as_ref()?;
    let dependencies = [Signature, Identity, Issuer].map(|check| observed.checks.get(&check));
    if dependencies.contains(&Some(&VerificationCheck::Rejected)) {
        return Some(false);
    }
    if dependencies != [Some(&VerificationCheck::Passed); 3] {
        return None;
    }
    Some(
        authorization.digest().is_ok_and(|pinned| digest == pinned)
            && signer == &authorization.signer
            && identity_kind == authorization.identity_kind
            && issuer == &authorization.issuer
            && authorization.permits(request.binding()),
    )
}
