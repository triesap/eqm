//! Deterministic audit bytes derived only from an actual protected verification.

use super::{
    VerificationError, VerificationReport, VerificationRequest, verification_binding_digest,
};
use eqm_domain::{RawObjectDigest, Sha256Digest};
use eqm_engine::{
    VerificationCheck, VerificationDimension, VerificationObject, VerificationStatus,
};
use std::collections::BTreeMap;

pub(crate) const MAX_CHECKED_RECEIPT_BYTES: usize = 64 * 1024;
pub(crate) const CHECKED_RECEIPT_HEADER: &[u8] = b"eqm:checked-verification-receipt:v1\n";

/// Indexes a checked receipt under the exact verifier and evaluator context.
pub(crate) fn verifier_context(
    request: &VerificationRequest<'_>,
) -> Result<Sha256Digest, VerificationError> {
    let (verifier, evaluator) = request.retained_context()?;
    let identity = serde_json::to_vec(&(
        "eqm:checked-verifier-context:v1",
        verifier.identity.as_str(),
        verifier.artifact.to_string(),
        evaluator.to_string(),
    ))
    .map_err(|_| VerificationError::InvalidRequest)?;
    Ok(Sha256Digest::hash_content(&identity))
}

/// Distinct retained byte objects, with the verified primary original included.
pub(crate) fn originals<'a>(
    request: &'a VerificationRequest<'_>,
) -> BTreeMap<Sha256Digest, &'a [u8]> {
    let originals = request.originals();
    originals
        .material
        .values()
        .map(|value| value.bytes)
        .chain([originals.payload])
        .map(|bytes| (RawObjectDigest::hash_content(bytes).as_digest(), bytes))
        .collect()
}

pub(crate) fn receipt_bytes(
    request: &VerificationRequest<'_>,
    report: &VerificationReport,
) -> Result<Vec<u8>, VerificationError> {
    let (verifier, evaluator) = request.retained_context()?;
    let binding = request.binding();
    let original = request.originals();
    if report.request() != request.identity()
        || report.evaluator_receipt() != evaluator
        || report.assessment().binding() != binding
        || report.payload_digest() != original.payload_digest
        || report.raw_evidence() != request.raw_evidence_identity()
        || !report.has_bound_original()
    {
        return Err(VerificationError::ForeignResult);
    }
    let (kind, digest) = match binding.object {
        VerificationObject::Evidence(value) => ("evidence_v2", value.as_digest()),
        VerificationObject::EvidenceV1(value) => ("evidence_v1", value),
        VerificationObject::Candidate(value) => ("candidate", value),
        VerificationObject::Release(value) => ("release", value),
        VerificationObject::Runtime(value) => ("runtime", value),
        VerificationObject::Inventory(value) => ("inventory", value),
    };
    let material: Vec<_> = original
        .material
        .iter()
        .map(|(digest, value)| {
            serde_json::json!({
                "digest": digest.to_string(),
                "retained_original": RawObjectDigest::hash_content(value.bytes).to_string(),
                "role": value.role.as_str(),
            })
        })
        .collect();
    let facts = report.facts();
    let checks: BTreeMap<_, _> = VerificationDimension::ALL
        .into_iter()
        .map(|dimension| {
            let name = match dimension {
                VerificationDimension::Signature => "signature",
                VerificationDimension::Identity => "identity",
                VerificationDimension::Issuer => "issuer",
                VerificationDimension::SignerAuthority => "signer_authority",
                VerificationDimension::Producer => "producer",
                VerificationDimension::Subject => "subject",
                VerificationDimension::ExecutionContext => "execution_context",
                VerificationDimension::TemporalEligibility => "temporal_eligibility",
                VerificationDimension::Revocation => "revocation",
                VerificationDimension::Material => "material",
            };
            let status = match facts.checks.get(&dimension) {
                Some(VerificationCheck::Passed) => "passed",
                Some(VerificationCheck::Rejected) => "rejected",
                Some(VerificationCheck::Unknown) | None => "unknown",
            };
            (name, status)
        })
        .collect();
    let assessment = report.assessment();
    let status = match assessment.status() {
        VerificationStatus::MeetsMinimum => "meets_minimum",
        VerificationStatus::Insufficient => "insufficient",
        VerificationStatus::Rejected => "rejected",
        VerificationStatus::Unknown => "unknown",
    };
    let context =
        verification_binding_digest(binding).map_err(|_| VerificationError::InvalidRequest)?;
    let authorization = request
        .signer_authorization()
        .map(super::SignerAuthorization::digest)
        .transpose()?;
    let mut receipt = CHECKED_RECEIPT_HEADER.to_vec();
    serde_json::to_writer(&mut receipt, &serde_json::json!({
        "request": request.identity().to_string(),
        "binding": context.to_string(),
        "object": { "kind": kind, "digest": digest.to_string() },
        "original": original.payload_digest.to_string(),
        "retained_original": RawObjectDigest::hash_content(original.payload).to_string(),
        "trust_configuration": binding.trust_configuration.to_string(),
        "signer_authorization": authorization.map(|digest| digest.to_string()),
        "evaluator_receipt": evaluator.to_string(),
        "verifier": { "identity": verifier.identity.as_str(), "artifact": verifier.artifact.to_string() },
        "evaluated_at": binding.evaluated_at.to_string(),
        "minimum_trust": assessment.minimum_trust().to_string(),
        "reported_trust": facts.effective_trust.map(|trust| trust.to_string()),
        "effective_trust": report.effective_trust().map(|trust| trust.to_string()),
        "verified_source_content": assessment.source_content().map(|digest| digest.to_string()),
        "status": status,
        "checks": checks,
        "material": material,
    })).map_err(|_| VerificationError::InvalidRequest)?;
    if receipt.len() > MAX_CHECKED_RECEIPT_BYTES {
        return Err(VerificationError::InvalidRequest);
    }
    Ok(receipt)
}
