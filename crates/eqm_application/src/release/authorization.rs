//! Identity admission for release authorization requests and retained records.

use super::CandidateReadiness;
use crate::authority::ProtectedEvaluatorReceipt;
use eqm_domain::{
    EvidenceScopeSubject, ReleaseAuthorizationRecordDigest, ReleaseAuthorizationRequestDigest,
    ReleaseAuthorizationSubjectConfigurationClaim, Sha256Digest, UtcInstant, UtcInstantV2,
};
use eqm_engine::{AuthorityOrigin, EvaluationMode};
use eqm_protocol::{
    CanonicalInstant, CheckedReleaseAuthorizationRecordV2, CheckedReleaseAuthorizationRequestV2,
    CheckedReleaseEvaluationContextV2, CheckedReleaseEvaluationPhaseV2, CheckedSubjectManifestV2,
    canonical_member_bytes,
};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::error::Error;
use std::fmt::{self, Display, Formatter};

/// Independent operator pins for one authorization request and approval.
/// The protected host supplies this from its own approval source.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ProtectedReleaseAuthorizationPin {
    request: ReleaseAuthorizationRequestDigest,
    approval: Sha256Digest,
    record: Option<ReleaseAuthorizationRecordDigest>,
}

impl ProtectedReleaseAuthorizationPin {
    /// Selects the exact request and approval, optionally naming an existing record.
    #[must_use]
    pub const fn from_operator(
        request: ReleaseAuthorizationRequestDigest,
        approval: Sha256Digest,
        record: Option<ReleaseAuthorizationRecordDigest>,
    ) -> Self {
        Self {
            request,
            approval,
            record,
        }
    }
}

/// A request bound to checked readiness and independently pinned operator input.
/// Preparation establishes identities; a later evaluator decides eligibility.
///
/// ```compile_fail
/// use eqm_application::release::{PreparedReleaseAuthorization, ProtectedReleaseAuthorizationPin};
/// use eqm_protocol::CheckedReleaseAuthorizationRequestV2;
/// fn bypass(request: &CheckedReleaseAuthorizationRequestV2, pin: ProtectedReleaseAuthorizationPin, evaluated_at: eqm_domain::UtcInstantV2) {
///     let _ = PreparedReleaseAuthorization { request, pin, evaluated_at };
/// }
/// ```
///
/// ```compile_fail
/// use eqm_application::release::PreparedReleaseAuthorization;
/// fn bypass(bytes: &str) -> serde_json::Result<PreparedReleaseAuthorization<'_>> {
///     serde_json::from_str(bytes)
/// }
/// ```
///
/// ```compile_fail
/// use eqm_protocol::CheckedReleaseAuthorizationRequestV2;
/// fn asserted_authority(request: &CheckedReleaseAuthorizationRequestV2) -> eqm_domain::AuthorityDigest {
///     request.request().terms().authority
/// }
/// ```
#[derive(Debug)]
pub struct PreparedReleaseAuthorization<'a> {
    request: &'a CheckedReleaseAuthorizationRequestV2,
    pin: ProtectedReleaseAuthorizationPin,
    evaluated_at: UtcInstantV2,
}

/// An already-selected record whose exact claims matched a prepared request and
/// independent operator pins. Binding is separate from issuance and consumption.
///
/// ```compile_fail
/// use eqm_application::release::BoundReleaseAuthorizationRecord;
/// fn bypass(bytes: &str) -> serde_json::Result<BoundReleaseAuthorizationRecord<'_>> {
///     serde_json::from_str(bytes)
/// }
/// ```
#[derive(Debug)]
pub struct BoundReleaseAuthorizationRecord<'a> {
    record: &'a CheckedReleaseAuthorizationRecordV2,
}

impl<'a> BoundReleaseAuthorizationRecord<'a> {
    /// Returns the matched record with its exact input bytes.
    #[must_use]
    pub const fn record(&self) -> &'a CheckedReleaseAuthorizationRecordV2 {
        self.record
    }
}

/// The exact authorization claims could not be bound at the protected boundary.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ReleaseAuthorizationAdmissionError {
    /// The independent operator did not select this exact request.
    RequestPin,
    /// The request or saved decision differs from the checked readiness phase.
    Readiness,
    /// The request or saved decision differs from the protected evaluator receipt.
    Evaluator,
    /// The complete subjects or the promoted candidate differ from readiness.
    Subjects,
    /// A requested deviation does not name an exact configured approval for this decision's obligation.
    Deviations,
    /// No existing record was selected, or the record differs from its pin.
    RecordPin,
    /// The existing record names a different request or approval or predates readiness.
    RecordClaims,
}

impl Display for ReleaseAuthorizationAdmissionError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::RequestPin => "release authorization request differs from the operator pin",
            Self::Readiness => {
                "release authorization requires the exact checked readiness decision"
            }
            Self::Evaluator => "release authorization differs from the protected evaluator receipt",
            Self::Subjects => "release authorization differs from the exact readiness subjects",
            Self::Deviations => {
                "release authorization names a deviation outside protected readiness approval"
            }
            Self::RecordPin => "release authorization record differs from the operator pin",
            Self::RecordClaims => {
                "release authorization record differs from the request, approval or readiness time"
            }
        })
    }
}

impl Error for ReleaseAuthorizationAdmissionError {}

/// Binds an exact request to evaluated readiness and the current protected receipt.
/// The request and the independent operator pin arrive through separate inputs.
pub fn prepare_release_authorization<'a>(
    request: &'a CheckedReleaseAuthorizationRequestV2,
    readiness: &CandidateReadiness,
    evaluator: &ProtectedEvaluatorReceipt,
    pin: ProtectedReleaseAuthorizationPin,
) -> Result<PreparedReleaseAuthorization<'a>, ReleaseAuthorizationAdmissionError> {
    use ReleaseAuthorizationAdmissionError::{
        Deviations, Evaluator, Readiness, RequestPin, Subjects,
    };

    if request.digest() != pin.request {
        return Err(RequestPin);
    }
    let terms = request.request().terms();
    let decision = readiness.decision();
    let context = readiness.context_digest();
    let universe = decision.conformance().resolution().universe();
    if terms.decision != decision.digest()
        || terms.readiness_context != context.as_digest()
        || universe.mode() != EvaluationMode::Release
        || universe.authority_origin() != AuthorityOrigin::ProtectedBaseline
        || universe.release_context() != Some(context.as_digest())
    {
        return Err(Readiness);
    }

    let recorded: Value = serde_json::from_slice(decision.bytes()).map_err(|_| Readiness)?;
    let phase =
        canonical_member_bytes(&recorded["inputs"]["release_phase"]).map_err(|_| Readiness)?;
    let phase = CheckedReleaseEvaluationContextV2::from_bytes(&phase).map_err(|_| Readiness)?;
    let evaluated_at: CanonicalInstant =
        serde_json::from_value(recorded["evaluated_at"].clone()).map_err(|_| Readiness)?;
    if phase.phase() != CheckedReleaseEvaluationPhaseV2::CandidateReadiness
        || phase.digest() != context
        || phase.evaluated_at() != evaluated_at.get()
        || evaluated_at.get().to_string().parse::<UtcInstant>().ok()
            != Some(readiness.evaluated_at())
        || recorded["scope"]["release_context"]
            .as_str()
            .and_then(|digest| digest.parse().ok())
            != Some(context.as_digest())
    {
        return Err(Readiness);
    }

    let authority_request = evaluator.request();
    if authority_request.mode != EvaluationMode::Release
        || authority_request.release_context() != Some(context.as_digest())
        || authority_request.release_phase_record() != Some(None)
        || terms.authority != evaluator.authority().as_digest()
        || terms.evaluator_receipt != evaluator.digest()
        || terms.policy_selection != evaluator.policy_selection().as_digest()
        || terms.trust_configuration != evaluator.trust_configuration().as_digest()
        || decision.conformance().evaluation_context()
            != Some((readiness.evaluated_at(), evaluator.trust_configuration()))
        || recorded["authority"]["digest"]
            .as_str()
            .and_then(|digest| digest.parse().ok())
            != Some(terms.authority)
        || recorded["authority"]["evaluator_receipt"]
            .as_str()
            .and_then(|digest| digest.parse().ok())
            != Some(terms.evaluator_receipt)
        || recorded["trust_configuration"]
            .as_str()
            .and_then(|digest| digest.parse().ok())
            != Some(terms.trust_configuration)
    {
        return Err(Evaluator);
    }

    let manifest = canonical_member_bytes(&recorded["inputs"]["subjects"]["assignments"])
        .map_err(|_| Subjects)?;
    let manifest = CheckedSubjectManifestV2::from_bytes(&manifest).map_err(|_| Subjects)?;
    let candidate = readiness.subject();
    let artifact = candidate.artifact_digest().ok_or(Subjects)?;
    let candidate_configuration = candidate.target_configuration_digest();
    let promotions: BTreeMap<_, _> = terms
        .artifacts
        .iter()
        .map(|promotion| (promotion.occurrence.as_str(), promotion.artifact))
        .collect();
    if manifest.digest().as_digest() != request.subject_manifest_digest()
        || manifest.digest().as_digest() != phase.candidate_manifest_digest()
        || manifest.digest().as_digest() != readiness.manifest_digest()
        || !matches!(candidate.scope(), EvidenceScopeSubject::Target(target) if target == phase.target())
        || !terms.subjects.assignments().iter().any(|assignment| {
            &assignment.repository == candidate.repository()
                && &assignment.source_commit == candidate.source_commit()
                && assignment.configuration
                    == ReleaseAuthorizationSubjectConfigurationClaim::Target(
                        candidate_configuration,
                    )
                && Some(&assignment.build_id) == candidate.build_id()
                && assignment.artifact == artifact
                && promotions.get(assignment.occurrence.as_str()).copied() == Some(artifact)
        })
    {
        return Err(Subjects);
    }
    if !terms.allowed_deviations.is_empty() {
        let obligations: BTreeSet<_> = recorded["outcome"]["facets"]
            .as_array()
            .ok_or(Readiness)?
            .iter()
            .map(|facet| {
                facet["obligation"]
                    .as_str()
                    .and_then(|digest| digest.parse::<Sha256Digest>().ok())
                    .ok_or(Readiness)
            })
            .collect::<Result<_, _>>()?;
        if !evaluator.admits_release_deviations(&terms.allowed_deviations)
            || terms
                .allowed_deviations
                .iter()
                .any(|deviation| !obligations.contains(&deviation.obligation))
        {
            return Err(Deviations);
        }
    }
    Ok(PreparedReleaseAuthorization {
        request,
        pin,
        evaluated_at: evaluated_at.get(),
    })
}

impl<'a> PreparedReleaseAuthorization<'a> {
    /// Returns the independently matched request with its exact input bytes.
    #[must_use]
    pub const fn request(&self) -> &'a CheckedReleaseAuthorizationRequestV2 {
        self.request
    }

    /// Binds an existing record only when the operator also pinned its exact identity.
    pub fn bind_record<'r>(
        &self,
        record: &'r CheckedReleaseAuthorizationRecordV2,
    ) -> Result<BoundReleaseAuthorizationRecord<'r>, ReleaseAuthorizationAdmissionError> {
        use ReleaseAuthorizationAdmissionError::{RecordClaims, RecordPin};

        if self.pin.record != Some(record.digest()) {
            return Err(RecordPin);
        }
        if record.request_digest() != self.request.digest()
            || record.record().request() != self.request.request()
            || record.record().approval() != self.pin.approval
            || record.record().issued_at() < self.evaluated_at
        {
            return Err(RecordClaims);
        }
        Ok(BoundReleaseAuthorizationRecord { record })
    }
}
