//! Read-only evaluation of the independently selected release snapshot.

use super::PreparedReleaseCandidate;
use super::exposure::{ReleaseExposureReason, runtime_time};
use super::lifecycle::candidate_subject;
use crate::evaluation::{
    AdmittedFacetRequest, FrozenVerificationReports, evaluate_decision_snapshot,
    prepare_frozen_release_participant_inputs,
};
use crate::storage::sqlite::{
    FreezeEvaluationError, FreezeEvaluationRequest, ReadOnlyEvidenceIndex, SupportingRecordError,
    SupportingRecordExpectation, VerificationReceiptError,
};
use crate::trust::{checked_runtime_v1, checked_runtime_v2};
use crate::{PreparedObligationIdentities, VerificationReport, VerificationRequest};
use eqm_domain::{
    EvidenceSubject, RawObjectDigest, ScenarioSubject, Sha256Digest, TargetId, TrustLevel,
};
use eqm_engine::{
    CompleteCoverageExpectation, CompleteParticipantConformance, EvaluationMode, ObligationKey,
    ReleaseSubject, ScopeSubject, VerificationBinding, VerificationObject, VerificationStatus,
};
use eqm_protocol::{ReleaseRecordDto, RuntimeFactsDto, RuntimeFactsV2Dto};
use std::collections::{BTreeMap, BTreeSet};
use std::error::Error;
use std::path::PathBuf;

/// Independent selection of immutable release inputs and their current checks.
pub struct ReleaseSnapshotInputs<'a> {
    /// Complete capture request bound to the already prepared release authority.
    pub capture: FreezeEvaluationRequest<'a>,
    /// Every required coordinate, including explicit unavailable inputs.
    pub facets: BTreeMap<ObligationKey, Option<AdmittedFacetRequest<'a>>>,
    /// Current checked reports for the retained verification receipts.
    pub verification: FrozenVerificationReports<'a>,
}

/// Canonical conformance and exact supporting observations for one release check.
pub struct ReleaseSnapshot {
    candidate: RawObjectDigest,
    repository_root: PathBuf,
    evaluator: Sha256Digest,
    conformance: CompleteParticipantConformance,
    expected_release: ReleaseSubject,
    observed_release: Option<ReleaseSubject>,
    runtime: Result<RuntimeFactsDto, ReleaseExposureReason>,
    record_trust: Option<TrustLevel>,
    runtime_trust: Option<TrustLevel>,
    effective_trust: Option<TrustLevel>,
    current_source: bool,
    evidence_set: Sha256Digest,
    decision_digest: Sha256Digest,
}

#[derive(Clone, Copy)]
enum RuntimeFormat {
    V1,
    V2,
}

pub(super) struct VerifiedReleaseInputs<'a> {
    subject: &'a EvidenceSubject,
    reports: BTreeMap<&'a VerificationBinding, &'a VerificationReport>,
    current: BTreeSet<&'a VerificationBinding>,
}

impl<'a> VerifiedReleaseInputs<'a> {
    pub(super) fn new(
        participants: &'a CompleteParticipantConformance,
        target: &TargetId,
        subject: &'a EvidenceSubject,
        reports: &[(&'a VerificationRequest<'_>, &'a VerificationReport)],
    ) -> Result<Self, eqm_engine::ConformanceError> {
        let participant = participants
            .target(target)
            .ok_or(eqm_engine::ConformanceError::UnexpectedTarget)?;
        let decisions = participants.resolution().decisions();
        let current = participant
            .required()
            .iter()
            .filter_map(|key| decisions.get(key))
            .flat_map(|decision| decision.verification())
            .filter(|check| check.status() == VerificationStatus::MeetsMinimum)
            .map(|check| check.binding())
            .collect();
        Ok(Self {
            subject,
            reports: reports
                .iter()
                .map(|&(request, report)| (request.binding(), report))
                .collect(),
            current,
        })
    }

    pub(super) fn trust(&self, object: VerificationObject, original: &[u8]) -> Option<TrustLevel> {
        let payload = Sha256Digest::hash_content(original);
        let mut levels = self
            .reports
            .iter()
            .filter(|(binding, report)| {
                binding.object == object
                    && &binding.subject == self.subject
                    && report.payload_digest() == payload
                    && self.current.contains(*binding)
            })
            .map(|(_, report)| report.effective_trust());
        let first = levels.next()??;
        levels.try_fold(first, |trust, next| next.map(|next| trust.min(next)))
    }
}

impl ReleaseSnapshot {
    /// Checks that a projection belongs to this invocation's exact preparation.
    #[must_use]
    pub fn matches(
        &self,
        candidate: &PreparedReleaseCandidate<'_>,
        identities: &PreparedObligationIdentities,
    ) -> bool {
        Some(self.evaluator) == identities.evaluator_receipt()
            && self.candidate == RawObjectDigest::hash_content(&candidate.original)
            && self.repository_root == candidate.workspace.repository_root()
            && self.conformance.resolution().universe() == identities.universe()
            && self.conformance.evaluation_context().map(|(time, _)| time)
                == Some(candidate.workspace.evaluation_time())
    }

    /// Returns the complete evaluated target, provider and scenario coordinates.
    #[must_use]
    pub const fn conformance(&self) -> &CompleteParticipantConformance {
        &self.conformance
    }

    pub(super) const fn expected_release(&self) -> &ReleaseSubject {
        &self.expected_release
    }

    pub(super) const fn observed_release(&self) -> Option<&ReleaseSubject> {
        self.observed_release.as_ref()
    }

    /// Returns the independently checked current runtime observation.
    #[must_use]
    pub const fn runtime(&self) -> Option<&RuntimeFactsDto> {
        match &self.runtime {
            Ok(runtime) => Some(runtime),
            Err(_) => None,
        }
    }

    pub(super) fn runtime_observation(&self) -> Result<&RuntimeFactsDto, ReleaseExposureReason> {
        self.runtime.as_ref().map_err(|reason| *reason)
    }

    /// Returns the effective trust of the exact retained release record.
    #[must_use]
    pub const fn record_trust(&self) -> Option<TrustLevel> {
        self.record_trust
    }

    /// Returns the runtime observation's trust, independently of conformance.
    #[must_use]
    pub const fn runtime_trust(&self) -> Option<TrustLevel> {
        self.runtime_trust
    }

    /// Returns the least trust across the required original and participant checks.
    #[must_use]
    pub const fn effective_trust(&self) -> Option<TrustLevel> {
        self.effective_trust
    }

    /// Returns whether the matched subject is the clean current candidate.
    #[must_use]
    pub const fn current_source(&self) -> bool {
        self.current_source
    }

    /// Returns the identity of the exact evidence originals in this capture.
    #[must_use]
    pub const fn evidence_set(&self) -> Sha256Digest {
        self.evidence_set
    }

    /// Returns the complete decision identity, including lineage and the verification capture.
    #[must_use]
    pub const fn decision_digest(&self) -> Sha256Digest {
        self.decision_digest
    }
}

impl PreparedReleaseCandidate<'_> {
    /// Uses one read-only store capture and the common typed decision evaluator.
    ///
    /// The application binds the selected inputs to the exact candidate and
    /// already prepared identities before any conformance can be reported.
    pub fn evaluate_snapshot(
        &self,
        identities: &PreparedObligationIdentities,
        inputs: ReleaseSnapshotInputs<'_>,
    ) -> Result<Option<ReleaseSnapshot>, Box<dyn Error>> {
        let ReleaseSnapshotInputs {
            capture,
            facets,
            verification,
        } = inputs;
        let now = self.workspace.evaluation_time();
        let scope = identities.universe();
        if capture.identities != identities
            || capture.evaluated_at != now
            || scope.mode() != EvaluationMode::Release
            || scope.release_context() != Some(self.record.record_digest())
            || !scope.matches_graph(self.workspace.finalized())
        {
            return Err(crate::ProtectedPreparationError::CandidateScopeMismatch.into());
        }
        let evaluator = capture
            .evaluator
            .ok_or("protected release evaluator required")?;
        let Some(expectation) = evaluator.release_expectation() else {
            return Ok(None);
        };
        if expectation.record.record_digest() != self.record.record_digest() {
            return Ok(None);
        }
        let trust = evaluator.trust_configuration();
        let Some(store) = self.workspace.evidence_store()? else {
            return Ok(None);
        };
        let Some(mut index) = ReadOnlyEvidenceIndex::open(&store)? else {
            return Ok(None);
        };
        let supporting = capture.supporting;
        let frozen = match index.freeze_evaluation_inputs(capture) {
            Ok(frozen) => frozen,
            Err(
                FreezeEvaluationError::Supporting(SupportingRecordError::MissingReference)
                | FreezeEvaluationError::Verification(VerificationReceiptError::MissingReference),
            ) => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        let (provenance, observed_subject) = self.source_subject()?;
        let subject = match candidate_subject(
            expectation.record.target(),
            expectation.subject_manifest.as_digest(),
            &frozen,
        ) {
            Ok(subject) if observed_subject == subject => subject,
            _ => return Ok(None),
        };
        let release_raw = RawObjectDigest::hash_content(&self.original);
        let Some(original) = frozen
            .supporting()
            .iter()
            .find(|original| original.digest() == release_raw)
        else {
            return Ok(None);
        };
        let (_, observed_record) = ReleaseRecordDto::decode(original.bytes())?;
        if observed_record.released_at() > now {
            return Ok(None);
        }
        let mut runtime_inputs = supporting.iter().filter_map(|input| match &input.expected {
            SupportingRecordExpectation::RuntimeV1 {
                subject: expected,
                digest,
            } if **expected == subject => Some((input.raw, *digest, RuntimeFormat::V1)),
            SupportingRecordExpectation::RuntimeV2 {
                subject: expected,
                digest,
            } if **expected == subject => Some((input.raw, *digest, RuntimeFormat::V2)),
            _ => None,
        });
        let runtime_input = runtime_inputs.next();
        let ambiguous_runtime = runtime_inputs.next().is_some();
        let runtime_input = runtime_input.filter(|_| !ambiguous_runtime);
        let runtime_digest = runtime_input.map(|(_, digest, _)| digest);
        let current_source = provenance.clean()
            && provenance.source_commit() == self.record.source_commit()
            && facets.iter().all(|(key, request)| {
                !key.subject.participates(self.record.target())
                    || request.as_ref().is_none_or(|request| {
                        request.expected.iter().all(|expected| {
                            matches_release_participant(
                                expected,
                                self.record.target(),
                                &subject,
                                runtime_digest,
                            )
                        })
                    })
            });
        let reports = verification.reports;
        let prepared = prepare_frozen_release_participant_inputs(
            &frozen,
            facets,
            trust,
            verification,
            &subject,
        )?;
        let decision = evaluate_decision_snapshot(self.workspace.finalized(), prepared, None)?;
        let participants = decision.result().conformance();
        let participant = participants
            .target(self.record.target())
            .ok_or(eqm_engine::ConformanceError::UnexpectedTarget)?;
        let decisions = participants.resolution().decisions();
        let verified =
            VerifiedReleaseInputs::new(participants, self.record.target(), &subject, reports)?;
        let record_trust = verified
            .trust(
                VerificationObject::Release(observed_record.record_digest()),
                original.bytes(),
            )
            .map(|trust| trust.min(observed_record.claimed_trust()));
        let observed_release = (record_trust == Some(TrustLevel::SignedCi))
            .then(|| ReleaseSubject::from(&observed_record));
        let mut runtime_trust = None;
        let runtime = if let Some((raw, digest, format)) = runtime_input
            && let Some(original) = frozen
                .supporting()
                .iter()
                .find(|value| value.digest() == raw)
        {
            let record = match format {
                RuntimeFormat::V1 => checked_runtime_v1(original.bytes(), &subject, digest)?,
                RuntimeFormat::V2 => checked_runtime_v2(
                    RuntimeFactsV2Dto::from_json(original.bytes())?,
                    &subject,
                    digest,
                )?,
            };
            if let Some(reason) = runtime_time(&record, now)? {
                Err(reason)
            } else {
                runtime_trust = verified
                    .trust(VerificationObject::Runtime(digest), original.bytes())
                    .zip(record.claimed_trust.parse::<TrustLevel>().ok())
                    .map(|(trust, claimed)| trust.min(claimed));
                if runtime_trust == Some(TrustLevel::SignedCi) {
                    Ok(record)
                } else {
                    Err(ReleaseExposureReason::UnverifiedObservation)
                }
            }
        } else if ambiguous_runtime {
            Err(ReleaseExposureReason::AmbiguousObservation)
        } else if supporting.iter().any(|input| {
            matches!(&input.expected, SupportingRecordExpectation::RuntimeV1 { subject, .. }
                | SupportingRecordExpectation::RuntimeV2 { subject, .. }
                if matches!(subject.scope(), eqm_domain::EvidenceScopeSubject::Target(target)
                    if target == self.record.target()))
        }) {
            Err(ReleaseExposureReason::ForeignContext)
        } else {
            Err(ReleaseExposureReason::MissingObservation)
        };
        // The shared decision checks each selected supporting payload. Apply
        // the release trust floor to the same mandatory checks.
        let effective_trust = record_trust
            .zip(runtime_trust)
            .and_then(|(record, runtime)| {
                participant
                    .required()
                    .iter()
                    .try_fold(record.min(runtime), |trust, key| {
                        decisions
                            .get(key)?
                            .verification()
                            .iter()
                            .try_fold(trust, |trust, check| {
                                if check.status() != VerificationStatus::MeetsMinimum {
                                    return None;
                                }
                                let report = verified.reports.get(check.binding())?;
                                let effective = report.effective_trust()?;
                                Some(trust.min(effective))
                            })
                    })
            });
        let all_required_current = frozen
            .required_verification()
            .iter()
            .filter(|(key, _)| key.subject.participates(self.record.target()))
            .flat_map(|(_, bindings)| bindings)
            .all(|binding| verified.current.contains(binding));
        let evidence: BTreeSet<_> = frozen
            .evidence()
            .iter()
            .map(|object| object.original().digest())
            .collect();
        let evidence_set = Sha256Digest::hash_content(
            &evidence
                .into_iter()
                .flat_map(|digest| digest.as_digest().as_bytes().to_owned())
                .collect::<Vec<_>>(),
        );
        Ok(Some(ReleaseSnapshot {
            candidate: release_raw,
            repository_root: self.workspace.repository_root().to_owned(),
            evaluator: evaluator.digest(),
            conformance: participants.clone(),
            expected_release: ReleaseSubject::from(&expectation.record),
            observed_release,
            runtime,
            record_trust,
            runtime_trust,
            effective_trust: effective_trust.filter(|_| all_required_current),
            current_source,
            evidence_set,
            decision_digest: decision.digest(),
        }))
    }
}

fn matches_release_participant(
    expected: &CompleteCoverageExpectation,
    target: &TargetId,
    subject: &EvidenceSubject,
    runtime: Option<Sha256Digest>,
) -> bool {
    let primary = &expected.structural;
    if matches!(expected.coordinate.subject, ScopeSubject::Target(_)) {
        return &primary.subject == subject && primary.runtime_facts_digest == runtime;
    }
    let primary_subject = &primary.subject;
    let candidate_is_primary = primary.target == *target
        && primary_subject.repository() == subject.repository()
        && primary_subject.repository_id_digest() == subject.repository_id_digest()
        && primary_subject.source_commit() == subject.source_commit()
        && primary_subject.build_id() == subject.build_id()
        && primary_subject.artifact_digest() == subject.artifact_digest()
        && primary_subject.target_configuration_digest() == subject.target_configuration_digest();
    if candidate_is_primary
        && primary.runtime_facts_digest.is_some()
        && primary.runtime_facts_digest != runtime
    {
        return false;
    }
    let Some(group) = &expected.subjects else {
        return true;
    };
    let mut occurrences = group.participants.iter().filter(|participant| {
        matches!(participant.subject(), ScenarioSubject::Target(actor) if actor == target)
    }).peekable();
    occurrences.peek().is_none()
        || occurrences.any(|participant| {
            let assignments = group.subjects.assignments();
            assignments
                .binary_search_by(|assignment| {
                    assignment.occurrence().cmp(participant.occurrence())
                })
                .ok()
                .map(|index| &assignments[index])
                .is_some_and(|assignment| {
                    assignment.repository() == subject.repository()
                        && assignment.source_commit() == subject.source_commit()
                        && assignment.build_id() == subject.build_id()
                        && assignment.artifact_digest() == subject.artifact_digest()
                        && assignment
                            .target_configuration()
                            .map(|digest| digest.as_digest())
                            == Some(subject.target_configuration_digest())
                })
        })
}
