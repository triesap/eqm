//! Protected signing time and trust-material eligibility.

use super::{
    AdapterVerification, VerificationError, VerificationMaterialRole, VerificationRequest,
};
use eqm_domain::{DurationMillis, Sha256Digest, UtcInstant};
use eqm_engine::{VerificationCheck, VerificationDimension};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

/// An independently approved interval for one pinned material original.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MaterialValidity {
    /// First eligible instant, inclusive.
    pub valid_from: UtcInstant,
    /// First ineligible instant, exclusive.
    pub expires_at: UtcInstant,
}

/// The time and material constraints selected by protected policy.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct VerificationEligibility {
    /// Maximum elapsed time from authenticated signing to evaluation.
    pub maximum_signature_age: DurationMillis,
    /// Independently approved validity of exact material bytes.
    pub material_validity: BTreeMap<Sha256Digest, MaterialValidity>,
}

impl VerificationEligibility {
    pub(super) fn digest(&self) -> Result<Sha256Digest, VerificationError> {
        if self.material_validity.values().any(|window| {
            window.valid_from >= window.expires_at
                || instant_nanos(window.valid_from).is_none()
                || instant_nanos(window.expires_at).is_none()
        }) {
            return Err(VerificationError::InvalidRequest);
        }
        let bytes = serde_json::to_vec(&(
            "eqm:verification-eligibility:v1",
            self.maximum_signature_age.get(),
            self.material_validity
                .iter()
                .map(|(digest, window)| {
                    (
                        digest.to_string(),
                        window.valid_from.to_string(),
                        window.expires_at.to_string(),
                    )
                })
                .collect::<Vec<_>>(),
        ))
        .map_err(|_| VerificationError::InvalidRequest)?;
        Ok(Sha256Digest::hash_content(&bytes))
    }
}

fn instant_nanos(instant: UtcInstant) -> Option<i128> {
    let nanos = instant.subsec_nanos();
    (nanos < 1_000_000_000)
        .then_some(i128::from(instant.unix_seconds()) * 1_000_000_000 + i128::from(nanos))
}

pub(super) fn signing_time_matches(
    request: &VerificationRequest<'_>,
    observed: &AdapterVerification,
) -> Option<bool> {
    if observed.checks.get(&VerificationDimension::Signature) != Some(&VerificationCheck::Passed) {
        return None;
    }
    authenticated_times_match(request, &observed.authenticated_signing_times)
}

pub(super) fn authenticated_times_match(
    request: &VerificationRequest<'_>,
    times: &BTreeSet<UtcInstant>,
) -> Option<bool> {
    if times.is_empty() {
        return None;
    }
    let policy = request.policy().eligibility.as_ref()?;
    let evaluated = instant_nanos(request.binding().evaluated_at)?;
    let maximum_age = i128::from(policy.maximum_signature_age.get()) * 1_000_000;
    Some(times.iter().all(|instant| {
        instant_nanos(*instant)
            .is_some_and(|signed| (0..=maximum_age).contains(&(evaluated - signed)))
    }))
}

pub(super) fn material_dates_match(request: &VerificationRequest<'_>) -> Option<bool> {
    let policy = request.policy();
    let eligibility = policy.eligibility.as_ref()?;
    let evaluated = request.binding().evaluated_at;
    instant_nanos(evaluated)?;
    if eligibility
        .material_validity
        .values()
        .any(|window| !(window.valid_from..window.expires_at).contains(&evaluated))
    {
        return Some(false);
    }
    for role in [
        VerificationMaterialRole::TrustRoots,
        VerificationMaterialRole::Revocation,
    ] {
        let digest = single_required_original(request, role)?;
        let original = request.originals().material.get(&digest)?;
        if original.role != role {
            return Some(false);
        }
        eligibility.material_validity.get(&digest)?;
    }
    Some(true)
}

pub(super) fn revocation_matches(request: &VerificationRequest<'_>) -> Option<bool> {
    let root = single_required_original(request, VerificationMaterialRole::TrustRoots)?;
    let digest = single_required_original(request, VerificationMaterialRole::Revocation)?;
    let material = request.originals().material.get(&digest)?;
    let signer = request.signer_authorization()?;
    if material.role != VerificationMaterialRole::Revocation {
        return Some(false);
    }
    if !material_dates_match(request)? {
        return Some(false);
    }
    // The protected policy pins these exact snapshot bytes. This normalized
    // receipt is supplied independently of the signed candidate's bundle.
    Some(snapshot_allows(
        material.bytes,
        root,
        signer.credential_digest(),
    ))
}

fn snapshot_allows(bytes: &[u8], root: Sha256Digest, signer: Sha256Digest) -> bool {
    let Ok(snapshot) =
        eqm_protocol::parse_strict_limited(bytes, eqm_domain::MAX_RAW_EVIDENCE_BYTES)
    else {
        return false;
    };
    let Some(fields) = snapshot.as_object() else {
        return false;
    };
    let scoped = fields.len() == 3
        && fields.get("trustRoot").and_then(Value::as_str) == Some(root.to_string().as_str())
        && fields.get("signer").and_then(Value::as_str) == Some(signer.to_string().as_str());
    scoped && fields.get("revoked").and_then(Value::as_bool) == Some(false)
}

fn single_required_original(
    request: &VerificationRequest<'_>,
    role: VerificationMaterialRole,
) -> Option<Sha256Digest> {
    let mut selected = request
        .policy()
        .required_material
        .iter()
        .filter(|(_, expected)| **expected == role);
    let (digest, _) = selected.next()?;
    selected.next().is_none().then_some(*digest)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalized_revocation_receipt_checks_exact_root_and_signer() -> Result<(), serde_json::Error>
    {
        let root = Sha256Digest::hash_content(b"approved trust root");
        let signer = Sha256Digest::hash_content(b"approved signer");
        let snapshot = |revoked| {
            serde_json::to_vec(&serde_json::json!({
                "trustRoot": root.to_string(),
                "signer": signer.to_string(),
                "revoked": revoked,
            }))
        };
        let eligible = snapshot(false)?;
        assert!(snapshot_allows(&eligible, root, signer));
        assert!(!snapshot_allows(&snapshot(true)?, root, signer));
        assert!(!snapshot_allows(&eligible, signer, signer));
        assert!(!snapshot_allows(&eligible, root, root));
        assert!(!snapshot_allows(
            format!(
                r#"{{"trustRoot":"{root}","signer":"{signer}","revoked":true,"revoked":false}}"#
            )
            .as_bytes(),
            root,
            signer
        ));
        Ok(())
    }
}
