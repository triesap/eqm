//! Exact release-subject gate over immutable records and prepared evidence.

use super::{CommandExecution, attest, evaluation};
use crate::cli::ParsedCli;
use crate::renderer::OutputPayload;
use crate::session::{PreparedSession, SessionRequest, prepare};
use eqm_application::AuthorityError;
use eqm_application::evaluation::local_acquisition_profiles;
use eqm_application::release::prepare_release_candidate;
use eqm_domain::{
    DurationMillis, EvidenceSubject, ReleaseRecord, RepoPath, Sha256Digest, TargetId,
    TrustConfigurationDigest, TrustLevel, UtcInstant,
};
#[cfg(test)]
use eqm_domain::{EvidenceScopeSubject, SelectorText};
use eqm_engine::{
    CoverageStatus, EvidenceOutcome, FacetEvaluationInput, FacetStatus, FreshnessStatus,
    ReleaseCheck, ReleaseContext, ReleaseGateInput, ReleaseGateStatus, ReleaseSubject,
    ScopeSubject, SupportingCheck, TargetConformance, TrustEvaluation, TruthValue,
    VerificationBinding, VerificationObject, WaiverEvaluation, evaluate_release_gate,
};
use eqm_protocol::{
    CommandIdentity, EvaluationModeDto, EvidencePayloadDto, EvidenceResultDto,
    InvocationContextDto, ReleaseCheckResultDto, ReleaseRecordDto, ReportEnvelope, RuntimeFactDto,
    RuntimeFactsDto, ScopeSubjectDto,
};
#[cfg(test)]
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::error::Error;
use std::path::Path;
#[cfg(test)]
use std::process::Command;

/// Evaluates one exact release record against current policy and prepared evidence.
pub fn execute(parsed: ParsedCli, start: &Path) -> Result<CommandExecution, Box<dyn Error>> {
    let now = eqm_application::clock::host_evaluation_time()?;
    execute_with_authority(parsed, start, now, &UnconfiguredTrust)
}

fn execute_with_authority(
    parsed: ParsedCli,
    start: &Path,
    now: UtcInstant,
    authority: &impl ReleaseTrustAuthority,
) -> Result<CommandExecution, Box<dyn Error>> {
    let offline = parsed.global.offline;
    let profiles = parsed.global.profiles.clone();
    let scenarios = parsed.global.scenarios.clone();
    let policy = parsed.global.policy.clone();
    let record_path = option(&parsed, "--release-record")
        .ok_or("release record required")?
        .to_owned();
    let request = SessionRequest::at(parsed.global, parsed.command.name, now);
    let session = prepare(&request, start)?;
    let input = evaluation::release_selection_request(policy.as_deref(), &profiles, &scenarios)?;
    let assessed = assess_release(&session, &input, &record_path, authority)?;
    release_execution(
        &session,
        assessed.record,
        assessed.status,
        assessed.conformance,
        assessed.exposure,
        now,
        offline,
    )
}

pub(super) struct ReleaseAssessment {
    record: ReleaseRecordDto,
    status: ReleaseGateStatus,
    conformance: Option<TargetConformance>,
    exposure: &'static str,
    runtime: BTreeMap<String, ReleaseCheck>,
    scope: Option<ReleaseScope>,
    subject: ReleaseRecord,
    unavailability: Option<&'static str>,
}

struct ReleaseScope {
    conformance: eqm_engine::CompleteParticipantConformance,
    identities: eqm_application::PreparedObligationIdentities,
}

impl ReleaseAssessment {
    pub(super) fn describes_column(&self, column: &eqm_engine::MatrixAxisKey) -> bool {
        matches!(column, eqm_engine::MatrixAxisKey::Target(target) if target == self.subject.target())
    }

    pub(super) fn unavailable_reason(&self) -> &'static str {
        self.unavailability
            .unwrap_or("The exact release assessment lacks required verified input for this cell.")
    }

    pub(super) fn protected_projection(
        &self,
    ) -> Option<(
        &eqm_engine::RequiredUniverse,
        &eqm_application::PreparedObligationIdentities,
    )> {
        let scope = self.scope.as_ref()?;
        Some((scope.conformance.resolution().universe(), &scope.identities))
    }
}

pub(super) fn project_release_assessment(
    kind: eqm_engine::MatrixKind,
    universe: &eqm_engine::RequiredUniverse,
    assessment: Option<&ReleaseAssessment>,
    unit: Option<&eqm_domain::UnitId>,
    target: Option<&TargetId>,
) -> Result<eqm_engine::Matrix, eqm_engine::MatrixError> {
    use eqm_engine::{AuthorityOrigin, EvaluationMode, MatrixAxisKey, MatrixError, MatrixStatus};

    let exact = assessment.and_then(|assessment| {
        assessment
            .protected_projection()
            .map(|(scope, _)| (assessment, scope))
    });
    if exact.is_some_and(|(assessment, scope)| {
        scope.mode() != EvaluationMode::Release
            || scope.authority_origin() != AuthorityOrigin::ProtectedBaseline
            || scope.release_context() != Some(assessment.subject.record_digest())
            || !scope
                .policy()
                .required_targets()
                .contains(assessment.subject.target())
            || assessment.record.target != assessment.subject.target().as_str()
    }) {
        return Err(MatrixError::ForeignAssessmentContext);
    }
    let mut matrix = eqm_engine::prepare_release_matrix(
        kind,
        exact.map_or(universe, |(_, scope)| scope),
        unit,
        target,
    )?;
    if let Some(assessment) = assessment {
        for column in &mut matrix.columns {
            if assessment.describes_column(&column.key) {
                column.label = format!("{} ({})", column.label, assessment.subject.record_digest())
                    .into_boxed_str();
            }
        }
    }
    if let Some((assessment, _)) = exact {
        for cell in &mut matrix.cells {
            if !assessment.describes_column(&cell.column) {
                continue;
            }
            cell.value.status = match &cell.row {
                MatrixAxisKey::ReleaseGate => match assessment.status {
                    ReleaseGateStatus::Pass => MatrixStatus::Pass,
                    ReleaseGateStatus::Conditional => MatrixStatus::Conditional,
                    ReleaseGateStatus::Fail => MatrixStatus::Fail,
                    ReleaseGateStatus::Unknown => MatrixStatus::Unknown,
                },
                MatrixAxisKey::Unit(unit) => match assessment.runtime.get(unit.as_str()) {
                    Some(ReleaseCheck::Match) => MatrixStatus::Pass,
                    Some(ReleaseCheck::Waived) => MatrixStatus::Conditional,
                    Some(ReleaseCheck::Mismatch) => MatrixStatus::Fail,
                    Some(ReleaseCheck::Unknown) | None => MatrixStatus::Unknown,
                },
                _ => return Err(MatrixError::UnsupportedResolutionKind),
            };
        }
    }
    Ok(matrix)
}

pub(super) fn assess_release(
    session: &PreparedSession,
    input: &eqm_application::PolicySelectionRequest,
    record_path: &str,
    authority: &impl ReleaseTrustAuthority,
) -> Result<ReleaseAssessment, Box<dyn Error>> {
    let now = session.evaluation_time();
    let candidate = prepare_release_candidate(session, &RepoPath::new(record_path)?)?;
    let prepared = match candidate.prepare_authority(input, authority.graph_provider()) {
        Ok(prepared) => prepared,
        Err(eqm_application::ProtectedPreparationError::Authority(
            AuthorityError::MissingProvider
            | AuthorityError::Unavailable
            | AuthorityError::EvaluatorUnavailable,
        )) => {
            let (record_dto, record, _) = candidate.into_record();
            return Ok(ReleaseAssessment {
                record: record_dto,
                status: ReleaseGateStatus::Unknown,
                conformance: None,
                exposure: "protected_authority:unknown",
                runtime: BTreeMap::new(),
                scope: None,
                subject: record,
                unavailability: Some("Independent protected release authority is unavailable."),
            });
        }
        Err(error) => return Err(error.into()),
    };
    let target_configuration = candidate.target_configuration();
    let selection = prepared.selection();
    let obligations = prepared.derivation();
    // The protected denominator is fixed before any evidence is read or filtered.
    let paths = attest::evidence_paths(session, &BTreeSet::new())?;
    let evidence = attest::read_evidence_originals(session, &paths)?;
    let evidence_originals = unique_evidence_originals(&evidence);
    let runtime_facts = read_runtime_facts(session)?;
    let (provenance, subject) = candidate.source_subject()?;
    let (record_dto, record, record_bytes) = candidate.into_record();
    let profile_values = local_acquisition_profiles(selection)?;
    let matching = evidence
        .iter()
        .map(|(value, _)| value)
        .filter(|value| {
            value.target == record.target().as_str()
                && value.subject.source_commit == record.source_commit().as_str()
                && value.release_record_digest.as_deref() == Some(&record_dto.record_digest)
                && obligations.obligations.keys().any(|key| {
                    evidence_coordinate_matches(session, key, value, &record_dto, &profile_values)
                })
        })
        .collect::<Vec<_>>();
    let profile_digest = Sha256Digest::hash_content(&serde_json_canonicalizer::to_vec(
        &serde_json::to_value(&profile_values)?,
    )?);
    let evidence_set_digest = evidence_set_digest(&matching);
    let referenced_runtime_digest = common_runtime_digest(&matching);
    let runtime = exact_runtime_snapshot(
        session,
        &record_dto,
        &profile_values,
        referenced_runtime_digest,
        &runtime_facts,
        now,
        target_configuration,
    )?;
    let runtime_digest = runtime
        .map(|(value, _)| value.facts_digest.parse::<Sha256Digest>())
        .transpose()?;
    let expected_context = ReleaseContext {
        contract_digest: session.workspace_digest(),
        policy_digest: session.workspace_digest(),
        profile_values_digest: profile_digest,
        evidence_set_digest,
        runtime_facts_digest: runtime_digest
            .unwrap_or_else(|| Sha256Digest::hash_content(b"missing")),
        trust_config_digest: attest::trust_config_digest(session),
        release_record_digest: record.record_digest(),
        evaluated_at: now,
    };
    let current_repository = provenance.repository().as_str().to_owned();
    let current_commit = provenance.source_commit().as_str().to_owned();
    let frozen =
        eqm_application::prepare_expected_selections(session.finalized(), &prepared, None)?;
    let identities = eqm_application::prepare_obligation_identities(session.finalized(), &frozen)?;
    let verification = CheckedReleaseContext {
        authority,
        identities: &identities,
        subject: &subject,
        configuration: prepared
            .evaluator_receipt()
            .ok_or("protected evaluator receipt required")?
            .trust_configuration(),
        evaluated_at: now,
    };
    let keys = obligations
        .obligations
        .keys()
        .filter(|key| subject_participates(&key.subject, record.target()));
    let record_trust = keys
        .clone()
        .map(|key| {
            verification.trust(
                key,
                VerificationObject::Release(record.record_digest()),
                &record_bytes,
                &record_dto.claimed_trust,
            )
        })
        .collect::<Option<Vec<_>>>()
        .and_then(|values| values.into_iter().min());
    let runtime_trust = runtime
        .zip(runtime_digest)
        .and_then(|((value, bytes), digest)| {
            keys.clone()
                .map(|key| {
                    verification.trust(
                        key,
                        VerificationObject::Runtime(digest),
                        bytes,
                        &value.claimed_trust,
                    )
                })
                .collect::<Option<Vec<_>>>()
                .and_then(|values| values.into_iter().min())
        });
    let (inputs, evidence_trust) = obligation_inputs(
        obligations,
        record.target(),
        &matching,
        now,
        &EvidenceEvaluationContext {
            verification: &verification,
            originals: &evidence_originals,
            session,
            record: &record_dto,
            runtime_digest,
            release_trust: record_trust,
            runtime_trust,
            profile_values: &profile_values,
        },
    );
    let participants =
        eqm_application::evaluate_prepared_participant_conformance(&prepared, inputs)?;
    let conformance = participants
        .target(record.target())
        .ok_or(eqm_engine::ConformanceError::UnexpectedTarget)?
        .status();
    let release_facets = participants
        .resolution()
        .facets()
        .values()
        .copied()
        .collect::<Vec<_>>();
    let additional_complete =
        authority
            .required_supporting_inputs()
            .iter()
            .all(|(binding, original)| {
                verification.accepted(binding, *original) == Some(TrustLevel::SignedCi)
            });
    let effective_trust = evidence_trust
        .zip(record_trust)
        .zip(runtime_trust)
        .and_then(|((evidence, record), runtime)| {
            additional_complete.then_some(evidence.min(record).min(runtime))
        });
    let context_complete = !matching.is_empty()
        && runtime_digest.is_some()
        && record_dto.source_commit == current_commit
        && provenance.clean()
        && matching.iter().all(|value| {
            value.contract_digest == session.workspace_digest().to_string()
                && value.policy_digest == session.workspace_digest().to_string()
                && value.profile_values == profile_values
                && evidence_subject_matches(
                    value,
                    &record_dto,
                    &current_repository,
                    target_configuration,
                    runtime_digest,
                )
        });
    let runtime_comparison = runtime
        .filter(|_| runtime_trust.is_some())
        .zip(authority.expected_runtime_facts());
    let exposure = runtime_comparison.map_or(ReleaseCheck::Unknown, |((snapshot, _), expected)| {
        compare_runtime_exposure(snapshot, expected)
    });
    let runtime = runtime_comparison
        .filter(|_| context_complete && runtime_trust == Some(TrustLevel::SignedCi))
        .map_or_else(BTreeMap::new, |((snapshot, _), expected)| {
            compare_runtime_exposure_by_surface(snapshot, expected)
        });
    let unavailability = if !context_complete || runtime_trust != Some(TrustLevel::SignedCi) {
        Some(
            "Current, independently verified runtime facts for the exact release context are unavailable.",
        )
    } else if runtime_comparison.is_none_or(|(_, expected)| expected.is_empty()) {
        Some("The independently approved runtime expectation is unavailable.")
    } else if exposure == ReleaseCheck::Unknown {
        Some("A required runtime fact is absent from the checked observation.")
    } else {
        None
    };
    let waivers = BTreeSet::new();
    let input = ReleaseGateInput {
        expected_subject: ReleaseSubject::from(&record),
        observed_subject: record_trust.map(|_| ReleaseSubject::from(&record)),
        release_record_verified: record_trust.is_some(),
        expected_context,
        observed_context: context_complete.then_some(expected_context),
        exposure: vec![exposure],
        conformance: Some(conformance),
        release_facets,
        effective_trust,
        waivers: waivers.clone(),
        empty_scope_authorized: false,
    };
    let status = evaluate_release_gate(&input);
    Ok(ReleaseAssessment {
        record: record_dto,
        status,
        conformance: Some(conformance),
        exposure: match exposure {
            ReleaseCheck::Match => "runtime_facts:match",
            ReleaseCheck::Mismatch => "runtime_facts:mismatch",
            ReleaseCheck::Unknown | ReleaseCheck::Waived => "runtime_facts:unknown",
        },
        runtime,
        scope: Some(ReleaseScope {
            conformance: participants,
            identities,
        }),
        subject: record,
        unavailability,
    })
}

fn release_execution(
    session: &PreparedSession,
    record: ReleaseRecordDto,
    status: ReleaseGateStatus,
    conformance: Option<TargetConformance>,
    exposure: &str,
    now: UtcInstant,
    offline: bool,
) -> Result<CommandExecution, Box<dyn Error>> {
    let result = ReleaseCheckResultDto {
        kind: CommandIdentity::ReleaseCheck,
        subject: record,
        status: gate(status).to_owned(),
        conformance: conformance.map_or("unknown", target_conformance).to_owned(),
        equivalence: "unknown".to_owned(),
        exposure: BTreeSet::from([exposure.to_owned()]),
        waivers: BTreeSet::new(),
    };
    let envelope = ReportEnvelope::new(
        CommandIdentity::ReleaseCheck,
        Some(session.workspace_digest()),
        context(offline, now)?,
        Some(result),
        Vec::new(),
    )?;
    Ok(CommandExecution {
        payload: OutputPayload {
            human: format!("release gate: {}", gate(status)),
            json: serde_json::from_slice(
                &envelope.to_public_json(eqm_protocol::MAX_REPORT_JSON_BYTES)?,
            )?,
            sarif: None,
            markdown: None,
        },
        exit_code: match status {
            ReleaseGateStatus::Pass => 0,
            ReleaseGateStatus::Conditional | ReleaseGateStatus::Fail => 1,
            ReleaseGateStatus::Unknown => 7,
        },
    })
}

pub(super) trait ReleaseTrustAuthority {
    fn graph_provider(&self) -> Option<&dyn eqm_application::AuthorityProvider> {
        None
    }
    fn current_report(
        &self,
        _binding: &VerificationBinding,
    ) -> Option<&eqm_application::VerificationReport> {
        None
    }
    fn expected_runtime_facts(&self) -> Option<&[RuntimeFactDto]> {
        None
    }
    fn required_supporting_inputs(&self) -> &[(VerificationBinding, Sha256Digest)] {
        &[]
    }
    fn reference_comparison(
        &self,
        _assertion: &VerificationBinding,
        _reference: &VerificationBinding,
    ) -> Option<ReleaseCheck> {
        None
    }
}

pub(super) struct UnconfiguredTrust;

impl ReleaseTrustAuthority for UnconfiguredTrust {}

struct CheckedReleaseContext<'a, A> {
    authority: &'a A,
    identities: &'a eqm_application::PreparedObligationIdentities,
    subject: &'a EvidenceSubject,
    configuration: TrustConfigurationDigest,
    evaluated_at: UtcInstant,
}

impl<A: ReleaseTrustAuthority> CheckedReleaseContext<'_, A> {
    fn binding(
        &self,
        key: &eqm_engine::ObligationKey,
        object: VerificationObject,
    ) -> Option<VerificationBinding> {
        Some(VerificationBinding {
            object,
            obligation: self.identities.identities().get(key)?.digest(),
            subject: self.subject.clone(),
            grouped_subjects: None,
            trust_configuration: self.configuration,
            evaluated_at: self.evaluated_at,
        })
    }

    fn accepted(
        &self,
        binding: &VerificationBinding,
        payload_digest: Sha256Digest,
    ) -> Option<TrustLevel> {
        let report = self.authority.current_report(binding)?;
        if report.assessment().binding() != binding
            || Some(report.evaluator_receipt()) != self.identities.evaluator_receipt()
            || report.payload_digest() != payload_digest
            || binding.evaluated_at != self.evaluated_at
            || binding.trust_configuration != self.configuration
        {
            return None;
        }
        report.effective_trust()
    }

    fn trust(
        &self,
        key: &eqm_engine::ObligationKey,
        object: VerificationObject,
        original: &[u8],
        claimed: &str,
    ) -> Option<TrustLevel> {
        let binding = self.binding(key, object)?;
        Some(
            self.accepted(&binding, Sha256Digest::hash_content(original))?
                .min(claimed.parse::<TrustLevel>().ok()?),
        )
    }
}

fn compare_runtime_exposure(
    snapshot: &RuntimeFactsDto,
    expected: &[RuntimeFactDto],
) -> ReleaseCheck {
    if expected.is_empty() {
        return ReleaseCheck::Unknown;
    }
    expected
        .iter()
        .map(|wanted| compare_runtime_fact(snapshot, wanted))
        .fold(ReleaseCheck::Match, summarize_runtime_comparison)
}

fn compare_runtime_exposure_by_surface(
    snapshot: &RuntimeFactsDto,
    expected: &[RuntimeFactDto],
) -> BTreeMap<String, ReleaseCheck> {
    let mut values = BTreeMap::new();
    for wanted in expected {
        let comparison = compare_runtime_fact(snapshot, wanted);
        values
            .entry(wanted.surface.clone())
            .and_modify(|existing| *existing = summarize_runtime_comparison(*existing, comparison))
            .or_insert(comparison);
    }
    values
}

fn compare_runtime_fact(snapshot: &RuntimeFactsDto, wanted: &RuntimeFactDto) -> ReleaseCheck {
    let Ok(index) = snapshot.facts.binary_search_by(|value| {
        (&value.surface, &value.dimension, &value.key).cmp(&(
            &wanted.surface,
            &wanted.dimension,
            &wanted.key,
        ))
    }) else {
        return ReleaseCheck::Unknown;
    };
    if snapshot.facts[index].value == wanted.value {
        ReleaseCheck::Match
    } else {
        ReleaseCheck::Mismatch
    }
}

fn summarize_runtime_comparison(left: ReleaseCheck, right: ReleaseCheck) -> ReleaseCheck {
    match (left, right) {
        (ReleaseCheck::Unknown, _) | (_, ReleaseCheck::Unknown) => ReleaseCheck::Unknown,
        (ReleaseCheck::Mismatch, _) | (_, ReleaseCheck::Mismatch) => ReleaseCheck::Mismatch,
        _ => ReleaseCheck::Match,
    }
}

fn unique_evidence_originals(
    evidence: &[attest::EvidenceOriginal],
) -> BTreeMap<&str, Option<&[u8]>> {
    let mut originals = BTreeMap::new();
    for (dto, raw) in evidence {
        originals
            .entry(dto.result_digest.as_str())
            .and_modify(|original| *original = None)
            .or_insert(Some(raw.as_slice()));
    }
    originals
}

type RuntimeOriginal = (RuntimeFactsDto, Vec<u8>);

fn read_runtime_facts(session: &PreparedSession) -> Result<Vec<RuntimeOriginal>, Box<dyn Error>> {
    let paths = attest::optional_input_paths(session, Path::new(".eqm/runtime-facts"))?;
    let mut remaining = eqm_manifest::confined::MAX_INGRESS_BATCH_BYTES;
    paths
        .iter()
        .map(|path| {
            let bytes = confined_bytes(session, path, &mut remaining)?;
            Ok((RuntimeFactsDto::from_exact_json(&bytes)?, bytes))
        })
        .collect()
}

struct EvidenceEvaluationContext<'a, A> {
    verification: &'a CheckedReleaseContext<'a, A>,
    originals: &'a BTreeMap<&'a str, Option<&'a [u8]>>,
    session: &'a PreparedSession,
    record: &'a ReleaseRecordDto,
    runtime_digest: Option<Sha256Digest>,
    release_trust: Option<TrustLevel>,
    runtime_trust: Option<TrustLevel>,
    profile_values: &'a [eqm_protocol::ProfileValueDto],
}

impl<A: ReleaseTrustAuthority> EvidenceEvaluationContext<'_, A> {
    fn reference(
        &self,
        key: &eqm_engine::ObligationKey,
        evidence: &EvidenceResultDto,
        object: VerificationObject,
    ) -> (Option<TrustLevel>, ReleaseCheck) {
        let verified = || {
            let reference = self.verification.binding(key, object.clone())?;
            let trust = match &object {
                VerificationObject::Inventory(_) => self
                    .verification
                    .authority
                    .required_supporting_inputs()
                    .iter()
                    .find(|(binding, _)| binding == &reference)
                    .and_then(|(_, digest)| self.verification.accepted(&reference, *digest))?,
                VerificationObject::Runtime(digest) if Some(*digest) == self.runtime_digest => {
                    self.runtime_trust?
                }
                VerificationObject::Release(digest)
                    if self.record.record_digest == digest.to_string() =>
                {
                    self.release_trust?
                }
                _ => return None,
            };
            let assertion = self.verification.binding(
                key,
                VerificationObject::EvidenceV1(evidence.result_digest.parse().ok()?),
            )?;
            let comparison = self
                .verification
                .authority
                .reference_comparison(&assertion, &reference);
            Some((Some(trust), comparison.unwrap_or(ReleaseCheck::Unknown)))
        };
        verified().unwrap_or((None, ReleaseCheck::Unknown))
    }
}

fn evidence_reference(
    evidence: &EvidenceResultDto,
) -> Result<Option<VerificationObject>, Box<dyn Error>> {
    Ok(match &evidence.payload {
        EvidencePayloadDto::StaticInventory {
            inventory_digest, ..
        } => Some(VerificationObject::Inventory(inventory_digest.parse()?)),
        EvidencePayloadDto::RuntimeSnapshot {
            runtime_facts_digest,
            ..
        } => Some(VerificationObject::Runtime(runtime_facts_digest.parse()?)),
        EvidencePayloadDto::ReleaseRecord {
            release_record_digest,
        } => Some(VerificationObject::Release(release_record_digest.parse()?)),
        _ => None,
    })
}

fn obligation_inputs<A: ReleaseTrustAuthority>(
    derived: &eqm_engine::ObligationDerivation,
    target: &TargetId,
    evidence: &[&EvidenceResultDto],
    evaluated_at: UtcInstant,
    context: &EvidenceEvaluationContext<'_, A>,
) -> (
    BTreeMap<eqm_engine::ObligationKey, FacetEvaluationInput>,
    Option<TrustLevel>,
) {
    let mut required_trust = Vec::new();
    let inputs = derived
        .obligations
        .iter()
        .filter(|(key, _)| subject_participates(&key.subject, target))
        .map(|(key, obligation)| {
            let candidates = evidence.iter().filter(|value| {
                value.unit == key.unit.as_str()
                    && value.requirements.contains(key.requirement.as_str())
                    && value.facets.contains(&key.facet.to_string())
                    && evidence_coordinate_matches(
                        context.session,
                        key,
                        value,
                        context.record,
                        context.profile_values,
                    )
                    && value.runtime_facts_digest.as_deref()
                        == context
                            .runtime_digest
                            .map(|value| value.to_string())
                            .as_deref()
            });
            let statuses = candidates
                .map(|value| {
                    let trust = context
                        .originals
                        .get(value.result_digest.as_str())
                        .and_then(|bytes| *bytes)
                        .zip(value.result_digest.parse::<Sha256Digest>().ok())
                        .and_then(|(bytes, digest)| {
                            context.verification.trust(
                                key,
                                VerificationObject::EvidenceV1(digest),
                                bytes,
                                &value.claimed_trust,
                            )
                        });
                    required_trust.push(trust);
                    let comparison = match evidence_reference(value) {
                        Ok(None) => None,
                        Ok(Some(reference)) => {
                            let (verified, result) = context.reference(key, value, reference);
                            required_trust.push(verified);
                            Some(result)
                        }
                        Err(_) => {
                            required_trust.push(None);
                            Some(ReleaseCheck::Unknown)
                        }
                    };
                    evidence_status(
                        value,
                        trust,
                        comparison,
                        obligation.strength.minimum_trust,
                        obligation.strength.maximum_age,
                        evaluated_at,
                    )
                })
                .collect::<Vec<_>>();
            if statuses.is_empty() {
                required_trust.push(None);
            }
            // These are actual subject/context/trust/freshness evaluations of
            // matching evidence, not imported or caller-asserted facet statuses.
            let input = aggregate_evidence_facts(
                &statuses,
                obligation.strength.minimum_count.get() as usize,
            );
            (key.clone(), input)
        })
        .collect();
    let trust = required_trust
        .into_iter()
        .collect::<Option<Vec<_>>>()
        .and_then(|values| values.into_iter().min());
    (inputs, trust)
}

/// Returns whether `subject` participates in the exact `target` coordinate.
fn subject_participates(subject: &ScopeSubject, target: &TargetId) -> bool {
    subject.participates(target)
}

fn aggregate_evidence_facts(
    statuses: &[FacetStatus],
    minimum_count: usize,
) -> FacetEvaluationInput {
    FacetEvaluationInput {
        applicability: TruthValue::True,
        context_valid: true,
        coverage: if statuses.len() < minimum_count {
            CoverageStatus::Missing
        } else {
            CoverageStatus::Covered
        },
        outcome: if statuses.contains(&FacetStatus::Unknown) {
            EvidenceOutcome::Unknown
        } else if statuses.contains(&FacetStatus::Unstable)
            || (statuses.contains(&FacetStatus::Satisfied)
                && statuses.contains(&FacetStatus::Failed))
        {
            EvidenceOutcome::Unstable
        } else if statuses.contains(&FacetStatus::Failed) {
            EvidenceOutcome::Failed
        } else if statuses.contains(&FacetStatus::Missing) {
            EvidenceOutcome::Missing
        } else {
            EvidenceOutcome::Satisfied
        },
        freshness: if statuses.contains(&FacetStatus::Stale) {
            FreshnessStatus::Stale
        } else {
            FreshnessStatus::Fresh
        },
        // Actual insufficient/unknown effective trust is already a
        // Failed/Unknown evidence outcome above; it cannot become pass.
        trust: TrustEvaluation::Sufficient,
        structure: SupportingCheck::NotRequired,
        exposure: SupportingCheck::NotRequired,
        release: SupportingCheck::NotRequired,
        waiver: WaiverEvaluation::NotApplied(BTreeMap::new()),
    }
}

fn evidence_coordinate_matches(
    session: &PreparedSession,
    key: &eqm_engine::ObligationKey,
    evidence: &EvidenceResultDto,
    record: &ReleaseRecordDto,
    profile_values: &[eqm_protocol::ProfileValueDto],
) -> bool {
    // RF79: an ordinary per-target evidence result can only satisfy the exact
    // target coordinate it was produced for. Provider and TargetSet (scenario/
    // end-to-end) scope requires complete exact subject, configuration,
    // participant and dependency authority; until that representation is
    // integrated by its owning later step these coordinates must fail closed
    // rather than accept an unrestricted-provider or any-member-target-set
    // shortcut. They stay visible as Missing/Unknown and can never produce
    // Pass or Conditional.
    let ScopeSubject::Target(target) = &key.subject else {
        return false;
    };
    if evidence.target != target.as_str()
        || evidence.unit != key.unit.as_str()
        || !evidence.requirements.contains(key.requirement.as_str())
        || !evidence.facets.contains(&key.facet.to_string())
    {
        return false;
    }
    let matching = session
        .finalized()
        .graph()
        .bindings()
        .values()
        .filter(|binding| binding.target() == target && binding.unit().as_str() == evidence.unit)
        .flat_map(|binding| {
            binding
                .evidence()
                .values()
                .filter(move |specification| {
                    specification.requirements().contains(&key.requirement)
                        && specification.facets().contains(&key.facet)
                        && specification.kind().to_string() == evidence.kind
                })
                .map(move |specification| {
                    Sha256Digest::hash_content(
                        format!("{}:{}", binding.id(), specification.id()).as_bytes(),
                    )
                })
        })
        .collect::<Vec<_>>();
    matching.len() == 1
        && evidence.evidence_spec_digest == matching[0].to_string()
        && evidence.binding_digest == matching[0].to_string()
        && evidence.contract_digest == session.workspace_digest().to_string()
        && evidence.policy_digest == session.workspace_digest().to_string()
        && evidence.profile_values == profile_values
        && evidence.release_record_digest.as_deref() == Some(record.record_digest.as_str())
}

fn exact_runtime_snapshot<'a>(
    session: &PreparedSession,
    record: &ReleaseRecordDto,
    profile_values: &[eqm_protocol::ProfileValueDto],
    referenced_digest: Option<Sha256Digest>,
    snapshots: &'a [RuntimeOriginal],
    evaluated_at: UtcInstant,
    target_configuration: Sha256Digest,
) -> Result<Option<&'a RuntimeOriginal>, Box<dyn Error>> {
    let Some(referenced_digest) = referenced_digest else {
        return Ok(None);
    };
    let repository = repository_identity(session.repository_root())?;
    let repository_digest = Sha256Digest::hash_content(repository.as_bytes()).to_string();
    let matches = snapshots
        .iter()
        .filter(|(snapshot, _)| {
            let observed = snapshot.observed_at.parse::<UtcInstant>().ok();
            let expires = snapshot.expires_at.parse::<UtcInstant>().ok();
            snapshot.facts_digest == referenced_digest.to_string()
                && snapshot.target == record.target
                && snapshot.profile_values == profile_values
                && snapshot.subject.repository == repository
                && snapshot.subject.repository_id_digest == repository_digest
                && matches!(&snapshot.subject.scope, ScopeSubjectDto::Target { target } if target == &record.target)
                && snapshot.subject.source_commit == record.source_commit
                && snapshot.subject.build_id.as_deref() == Some(record.build_number.as_str())
                && snapshot.subject.artifact_digest.as_deref() == Some(record.artifact_digest.as_str())
                && (snapshot.subject.target_configuration_digest == target_configuration.to_string()
                    || snapshot.subject.target_configuration_digest == session.workspace_digest().to_string())
                && observed.is_some_and(|value| value <= evaluated_at)
                && expires.is_some_and(|value| evaluated_at < value)
        })
        .collect::<Vec<_>>();
    Ok(match matches.as_slice() {
        [only] => Some(*only),
        _ => None,
    })
}

fn evidence_subject_matches(
    evidence: &EvidenceResultDto,
    record: &ReleaseRecordDto,
    repository: &str,
    target_configuration: Sha256Digest,
    runtime_digest: Option<Sha256Digest>,
) -> bool {
    evidence.target == record.target
        && evidence.subject.repository == repository
        && evidence.subject.repository_id_digest
            == Sha256Digest::hash_content(repository.as_bytes()).to_string()
        && matches!(&evidence.subject.scope, ScopeSubjectDto::Target { target } if target == &record.target)
        && evidence.subject.source_commit == record.source_commit
        && evidence.subject.build_id.as_deref() == Some(record.build_number.as_str())
        && evidence.subject.artifact_digest.as_deref() == Some(record.artifact_digest.as_str())
        && evidence.subject.target_configuration_digest == target_configuration.to_string()
        && evidence.runtime_facts_digest.as_deref()
            == runtime_digest.map(|value| value.to_string()).as_deref()
        && evidence.release_record_digest.as_deref() == Some(record.record_digest.as_str())
}

fn repository_identity(root: &Path) -> Result<String, Box<dyn Error>> {
    Ok(eqm_application::source::repository_identity(root)?
        .as_str()
        .to_owned())
}

#[cfg(test)]
fn git_output(root: &Path, arguments: &[&str]) -> Result<String, Box<dyn Error>> {
    let output = Command::new("git")
        .args(arguments)
        .current_dir(root)
        .output()?;
    if !output.status.success() {
        return Err("Git identity acquisition failed".into());
    }
    Ok(String::from_utf8(output.stdout)?.trim().to_owned())
}

fn evidence_status(
    value: &EvidenceResultDto,
    effective_trust: Option<TrustLevel>,
    supporting_comparison: Option<ReleaseCheck>,
    minimum: TrustLevel,
    maximum_age: DurationMillis,
    evaluated_at: UtcInstant,
) -> FacetStatus {
    let Some(trust) = effective_trust else {
        return FacetStatus::Unknown;
    };
    if trust < minimum {
        return FacetStatus::Unknown;
    }
    let Ok(observed_at) = value.observed_at.parse::<UtcInstant>() else {
        return FacetStatus::Unknown;
    };
    let observed_millis = i128::from(observed_at.unix_seconds()) * 1_000
        + i128::from(observed_at.subsec_nanos() / 1_000_000);
    let evaluated_millis = i128::from(evaluated_at.unix_seconds()) * 1_000
        + i128::from(evaluated_at.subsec_nanos() / 1_000_000);
    if observed_millis > evaluated_millis + 5 * 60 * 1_000 {
        return FacetStatus::Unknown;
    }
    if observed_millis + i128::from(maximum_age.get()) < evaluated_millis {
        return FacetStatus::Stale;
    }
    if let Some(comparison) = supporting_comparison {
        match comparison {
            ReleaseCheck::Mismatch => return FacetStatus::Failed,
            ReleaseCheck::Unknown | ReleaseCheck::Waived => return FacetStatus::Unknown,
            ReleaseCheck::Match => {}
        }
    }
    match &value.payload {
        EvidencePayloadDto::StructuralCheck { execution }
        | EvidencePayloadDto::Test { execution }
        | EvidencePayloadDto::Snapshot { execution }
            if execution.counts.failed > 0 =>
        {
            FacetStatus::Failed
        }
        EvidencePayloadDto::StructuralCheck { execution }
        | EvidencePayloadDto::Test { execution }
        | EvidencePayloadDto::Snapshot { execution }
            if execution.counts.passed == 0 =>
        {
            FacetStatus::Missing
        }
        EvidencePayloadDto::StaticInventory { counts, .. }
        | EvidencePayloadDto::RuntimeSnapshot { counts, .. }
            if counts.failed > 0 =>
        {
            FacetStatus::Failed
        }
        EvidencePayloadDto::StaticInventory { counts, .. }
        | EvidencePayloadDto::RuntimeSnapshot { counts, .. }
            if counts.passed == 0 || counts.passed != counts.selected =>
        {
            FacetStatus::Missing
        }
        _ => FacetStatus::Satisfied,
    }
}

fn evidence_set_digest(evidence: &[&EvidenceResultDto]) -> Sha256Digest {
    let joined = evidence
        .iter()
        .map(|value| value.result_digest.as_str())
        .collect::<Vec<_>>()
        .join("\0");
    Sha256Digest::hash_content(joined.as_bytes())
}

fn common_runtime_digest(evidence: &[&EvidenceResultDto]) -> Option<Sha256Digest> {
    let values = evidence
        .iter()
        .map(|value| value.runtime_facts_digest.as_deref())
        .collect::<Option<BTreeSet<_>>>()?;
    (values.len() == 1)
        .then(|| values.first()?.parse().ok())
        .flatten()
}

fn confined_bytes(
    session: &PreparedSession,
    path: &Path,
    remaining: &mut usize,
) -> Result<Vec<u8>, Box<dyn Error>> {
    use eqm_manifest::confined::{ConfinedFile, ConfinedReadError};

    let root = session.repository_root();
    let relative = path
        .strip_prefix(root)
        .map_err(|_| "input escaped repository confinement")?;
    let bounded_error = |error| -> Box<dyn Error> {
        match error {
            ConfinedReadError::Symlink
            | ConfinedReadError::WrongType
            | ConfinedReadError::TooLarge => "input must be a bounded regular file".into(),
            _ => error.into(),
        }
    };
    let file = ConfinedFile::open(root, relative).map_err(bounded_error)?;
    if file.byte_len() > *remaining as u64 {
        return Err("release input batch exceeds the aggregate byte limit".into());
    }
    file.read(eqm_protocol::MAX_RELEASE_RECORD_BYTES, remaining)
        .map_err(bounded_error)
}

const fn gate(value: ReleaseGateStatus) -> &'static str {
    match value {
        ReleaseGateStatus::Pass => "pass",
        ReleaseGateStatus::Conditional => "conditional",
        ReleaseGateStatus::Fail => "fail",
        ReleaseGateStatus::Unknown => "unknown",
    }
}

const fn target_conformance(value: TargetConformance) -> &'static str {
    match value {
        TargetConformance::Conformant => "conformant",
        TargetConformance::ConditionallyConformant => "conditionally_conformant",
        TargetConformance::Nonconformant => "nonconformant",
    }
}

fn option<'a>(parsed: &'a ParsedCli, name: &str) -> Option<&'a str> {
    parsed
        .command
        .options
        .get(name)
        .and_then(|values| values.first())
        .and_then(Option::as_deref)
}

fn context(offline: bool, at: UtcInstant) -> Result<InvocationContextDto<(), ()>, Box<dyn Error>> {
    Ok(InvocationContextDto::new(
        EvaluationModeDto::Release,
        Vec::new(),
        None,
        None,
        offline,
        at,
    )?)
}

#[cfg(test)]
#[path = "../../../eqm_application/tests/support/configured_baseline.rs"]
mod configured_baseline;

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::cli::{ParseOutcome, parse};
    use serde_json::json;
    use std::fs;

    #[test]
    fn release_context_preserves_injected_subsecond_instant() -> Result<(), Box<dyn Error>> {
        let at: UtcInstant = "2026-01-02T03:04:05.000000123Z".parse()?;
        let value = serde_json::to_value(context(false, at)?)?;
        assert_eq!(value["evaluated_at"], "2026-01-02T03:04:05.000000123Z");
        Ok(())
    }

    #[test]
    fn release_command_uses_the_injected_instant() -> Result<(), Box<dyn Error>> {
        // S011/RF09: the actual release check command carries the injected
        // subsecond instant through to its result envelope, not only a helper.
        let repository = release_fixture("pass", false, "signed_ci")?;
        let at: UtcInstant = "2026-08-08T12:00:00.000000123Z".parse()?;
        let execution = execute_with_authority(
            release_invocation("pass")?,
            repository.path(),
            at,
            &synthetic_release_authority(repository.path())?,
        )?;
        assert_eq!(
            execution.payload.json["context"]["evaluated_at"],
            "2026-08-08T12:00:00.000000123Z"
        );
        Ok(())
    }

    #[test]
    fn overly_nested_workspace_cannot_prepare_a_release_decision() -> Result<(), Box<dyn Error>> {
        let fixture = crate::test_support::example_repository()?;
        let depth = eqm_manifest::confined::WorkspaceWalkLimits::default().depth;
        let mut nested = fixture.path().to_path_buf();
        for _ in 0..=depth {
            nested.push("n");
        }
        std::fs::create_dir_all(nested)?;
        let crate::cli::ParseOutcome::Run(parsed) = crate::cli::parse([
            "release",
            "check",
            "--release-record",
            "fixture.json",
            "--config",
            "eqm.toml",
        ])?
        else {
            return Err("unexpected help".into());
        };
        let error = execute(parsed, fixture.path())
            .err()
            .ok_or("over-depth workspace admitted a release decision")?;
        assert!(matches!(
            error.downcast_ref::<crate::session::SessionError>(),
            Some(crate::session::SessionError::Load(
                eqm_manifest::LoadError::Discovery(eqm_manifest::DiscoveryError::DepthLimit)
            ))
        ));
        Ok(())
    }

    #[test]
    fn release_record_ingress_honors_the_established_bound() -> Result<(), Box<dyn Error>> {
        // RF07: a valid record padded with JSON whitespace behaves as specified
        // immediately below, at and above the 16 MiB release-record bound.
        const LIMIT: usize = 16 * 1024 * 1024;
        let repository = release_fixture("pass", false, "signed_ci")?;
        let root = repository.path();
        let request =
            SessionRequest::new(Default::default(), crate::cli::CommandName::ReleaseCheck);
        let session = prepare(&request, root)?;
        let relative = ".eqm/releases/pass.generated.json";
        let path = root.join(relative);
        let base = fs::read(&path)?;
        for (size, expected_ok) in [(LIMIT - 1, true), (LIMIT, true), (LIMIT + 1, false)] {
            let mut padded = base.clone();
            padded.resize(size, b' ');
            fs::write(&path, &padded)?;
            assert_eq!(
                prepare_release_candidate(&session, &RepoPath::new(relative)?).is_ok(),
                expected_ok,
                "release record of {size} bytes"
            );
        }
        Ok(())
    }

    struct FixtureVerifier(
        eqm_application::authority::AuthorityProgram,
        std::cell::RefCell<Option<eqm_application::AdapterVerification>>,
    );

    impl eqm_application::EvidenceVerifier for FixtureVerifier {
        fn program(&self) -> &eqm_application::authority::AuthorityProgram {
            &self.0
        }

        fn verify(
            &self,
            _: &eqm_application::VerificationRequest<'_>,
        ) -> Result<eqm_application::AdapterVerification, eqm_application::VerificationError>
        {
            self.1
                .borrow()
                .clone()
                .ok_or(eqm_application::VerificationError::Unavailable)
        }
    }

    // This explicit test-only provider represents independently approved graph
    // authority. This fixture provides no current verification reports.
    struct SyntheticReleaseAuthority {
        graph: eqm_engine::FinalizedWorkspaceGraph,
        scope_bindings: eqm_domain::RequirementScenarioBindings,
        selection: eqm_application::PolicySelectionRequest,
        configuration: eqm_application::authority::ProtectedAuthorityConfiguration,
        evaluator_override: Option<eqm_application::authority::EvaluatorIdentity>,
        verifier: Option<std::rc::Rc<FixtureVerifier>>,
        selections: eqm_engine::ExpectedSelectionMap,
        reports: BTreeMap<VerificationBinding, eqm_application::VerificationReport>,
        runtime_expectations: Vec<RuntimeFactDto>,
        supporting_inputs: Vec<(VerificationBinding, Sha256Digest)>,
    }

    fn synthetic_release_authority(
        root: &Path,
    ) -> Result<SyntheticReleaseAuthority, Box<dyn Error>> {
        let request =
            SessionRequest::new(Default::default(), crate::cli::CommandName::ReleaseCheck);
        let session = prepare(&request, root)?;
        // Explicit single-fixture authority input. This test-only mapping is
        // neither a production default nor a selection inferred from evidence.
        let full =
            eqm_domain::FullRequirementId::new("account.create.signup.otp#valid_code_advances")?;
        let end_to_end = session
            .finalized()
            .graph()
            .surfaces()
            .values()
            .filter(|surface| surface.id().as_str() == full.owner())
            .flat_map(|surface| surface.requirements().values())
            .any(|requirement| {
                requirement.id().as_str() == full.local()
                    && requirement.scope() == eqm_domain::RequirementScope::EndToEnd
            });
        let entries = if end_to_end {
            vec![(
                full,
                eqm_domain::ScenarioRef::new(
                    eqm_domain::ScenarioId::new("scenario.release_fixture")?,
                    eqm_domain::Revision::new(1)?,
                ),
            )]
        } else {
            Vec::new()
        };
        let scope_bindings = eqm_domain::RequirementScenarioBindings::new(entries)?;
        let selection = evaluation::selection_request(
            Some("consumer.critical_flow@1"),
            &["audience.default@1=region:us".to_owned()],
        )?;
        let configuration = configured_baseline::configuration(
            eqm_application::AuthorityRequest::new(eqm_engine::EvaluationMode::Release),
            &eqm_application::authority::BaselineMaterial {
                graph: session.finalized(),
                scope_bindings: &scope_bindings,
                selection: selection.clone(),
                expected_selections: Default::default(),
            },
        )?;
        Ok(SyntheticReleaseAuthority {
            graph: session.finalized().clone(),
            scope_bindings,
            selection,
            configuration,
            evaluator_override: None,
            verifier: None,
            selections: BTreeMap::new(),
            reports: BTreeMap::new(),
            runtime_expectations: Vec::new(),
            supporting_inputs: Vec::new(),
        })
    }

    impl eqm_application::AuthorityProvider for SyntheticReleaseAuthority {
        fn load_authority(
            &self,
            request: &eqm_application::AuthorityRequest,
        ) -> Result<eqm_application::ProtectedAuthority<'_>, eqm_application::AuthorityError>
        {
            if request.mode != eqm_engine::EvaluationMode::Release {
                return Err(eqm_application::AuthorityError::Invalid);
            }
            let observation = match &self.evaluator_override {
                Some(identity) => eqm_application::authority::EvaluatorObservation::from_operator(
                    *request,
                    identity.clone(),
                ),
                None => configured_baseline::observation(*request)?,
            };
            let authority = eqm_application::ProtectedAuthority::new(
                self.configuration.clone(),
                eqm_application::authority::BaselineMaterial {
                    graph: &self.graph,
                    scope_bindings: &self.scope_bindings,
                    selection: self.selection.clone(),
                    expected_selections: self.selections.clone(),
                },
            )
            .with_evaluator_observation(observation);
            Ok(match &self.verifier {
                Some(verifier) => authority.with_verifier(verifier.as_ref()),
                None => authority,
            })
        }
    }

    impl ReleaseTrustAuthority for SyntheticReleaseAuthority {
        fn graph_provider(&self) -> Option<&dyn eqm_application::AuthorityProvider> {
            Some(self)
        }
        fn current_report(
            &self,
            binding: &VerificationBinding,
        ) -> Option<&eqm_application::VerificationReport> {
            self.reports.get(binding)
        }
        fn expected_runtime_facts(&self) -> Option<&[RuntimeFactDto]> {
            Some(&self.runtime_expectations)
        }
        fn required_supporting_inputs(&self) -> &[(VerificationBinding, Sha256Digest)] {
            &self.supporting_inputs
        }
    }

    #[test]
    fn malformed_release_record_fails_before_gate_evaluation() -> Result<(), Box<dyn Error>> {
        let repository = crate::test_support::example_repository()?;
        let root = repository.path();
        let request =
            SessionRequest::new(Default::default(), crate::cli::CommandName::ReleaseCheck);
        let session = prepare(&request, root)?;
        assert!(prepare_release_candidate(&session, &RepoPath::new("eqm.lock")?).is_err());
        Ok(())
    }

    #[test]
    fn matrix_assessments_share_release_and_runtime_verdicts() -> Result<(), Box<dyn Error>> {
        use eqm_engine::{MatrixKind, MatrixStatus};

        let repository = release_fixture_with("pass", false, "signed_ci", each_target_only)?;
        let root = repository.path();
        let now = "2026-08-08T12:00:00Z".parse()?;
        let mut authority = checked_release_authority(root, now)?;
        let invocation = release_invocation("pass")?;
        let path = option(&invocation, "--release-record")
            .ok_or("release fixture path")?
            .to_owned();
        let selection = evaluation::release_selection_request(
            invocation.global.policy.as_deref(),
            &invocation.global.profiles,
            &invocation.global.scenarios,
        )?;
        let session = prepare(
            &SessionRequest::at(invocation.global, invocation.command.name, now),
            root,
        )?;
        let unit = "account.create.signup.otp".parse()?;
        let target = TargetId::new("web")?;
        let exact_runtime = authority.runtime_expectations.clone();
        for (check, surface, expected) in [
            (Some(true), "account.create.signup.otp", MatrixStatus::Pass),
            (Some(false), "account.create.signup.otp", MatrixStatus::Fail),
            (
                Some(true),
                "account.create.signup.identifier",
                MatrixStatus::Unknown,
            ),
            (None, "account.create.signup.otp", MatrixStatus::Unknown),
        ] {
            authority.runtime_expectations = check
                .into_iter()
                .map(|expected| {
                    let mut value = exact_runtime[0].clone();
                    value.surface = surface.to_owned();
                    value.value = eqm_protocol::FactValueDto::Boolean(expected);
                    value
                })
                .collect();
            let mut assessed = assess_release(&session, &selection, &path, &authority)?;
            let resolution = assessed
                .scope
                .as_ref()
                .ok_or("protected fixture scope")?
                .conformance
                .resolution();
            let runtime = project_release_assessment(
                MatrixKind::Exposure,
                resolution.universe(),
                Some(&assessed),
                Some(&unit),
                Some(&target),
            )?;
            let release = project_release_assessment(
                MatrixKind::Release,
                resolution.universe(),
                Some(&assessed),
                Some(&unit),
                Some(&target),
            )?;
            let [exposure_cell] = runtime.cells.as_slice() else {
                return Err("one runtime comparison cell".into());
            };
            let [release_cell] = release.cells.as_slice() else {
                return Err("one release gate cell".into());
            };
            assert_eq!(exposure_cell.value.status, expected);
            assert_eq!(release_cell.value.status, expected);
            if expected == MatrixStatus::Pass {
                for kind in ["exposure", "release"] {
                    let crate::cli::ParseOutcome::Run(parsed) = crate::cli::parse([
                        "--policy",
                        "consumer.critical_flow@1",
                        "--profile",
                        "audience.default@1=region:us",
                        "matrix",
                        kind,
                        "--release-record",
                        &path,
                        "--target",
                        "web",
                        "--unit",
                        unit.as_str(),
                        "--format",
                        "json",
                    ])?
                    else {
                        return Err("protected matrix CLI fixture".into());
                    };
                    let output = super::super::matrix::execute_with_authority(
                        parsed,
                        root,
                        Some(now),
                        &authority,
                    )?
                    .payload
                    .json;
                    assert_eq!(output["result"]["cells"][0]["status"], "satisfied");
                }
            }
            let retained = assessed.subject.clone();
            assessed.subject = ReleaseRecord::new(
                target.clone(),
                retained.app_version().clone(),
                retained.build_number().clone(),
                retained.source_commit().clone(),
                retained.artifact_digest(),
                retained.channel(),
                retained.released_at(),
                retained.producer().clone(),
                retained.claimed_trust(),
                Sha256Digest::hash_content(b"foreign same-target release record"),
            );
            assert!(matches!(
                project_release_assessment(
                    MatrixKind::Exposure,
                    resolution.universe(),
                    Some(&assessed),
                    Some(&unit),
                    Some(&target),
                ),
                Err(eqm_engine::MatrixError::ForeignAssessmentContext)
            ));
            let other_target = TargetId::new("ios")?;
            assert!(
                resolution
                    .universe()
                    .policy()
                    .required_targets()
                    .contains(&other_target)
            );
            assessed.subject = ReleaseRecord::new(
                other_target,
                retained.app_version().clone(),
                retained.build_number().clone(),
                retained.source_commit().clone(),
                retained.artifact_digest(),
                retained.channel(),
                retained.released_at(),
                retained.producer().clone(),
                retained.claimed_trust(),
                retained.record_digest(),
            );
            assert!(matches!(
                project_release_assessment(
                    MatrixKind::Release,
                    resolution.universe(),
                    Some(&assessed),
                    Some(&unit),
                    None,
                ),
                Err(eqm_engine::MatrixError::ForeignAssessmentContext)
            ));
        }
        let unverified = assess_release(&session, &selection, &path, &UnconfiguredTrust)?;
        assert_eq!(unverified.status, ReleaseGateStatus::Unknown);
        assert!(unverified.runtime.is_empty());
        use crate::cli::{ParseOutcome, parse};
        for kind in ["exposure", "release"] {
            let ParseOutcome::Run(parsed) = parse([
                "--policy",
                "consumer.critical_flow@1",
                "--profile",
                "audience.default@1=region:us",
                "matrix",
                kind,
                "--release-record",
                &path,
                "--target",
                "web",
                "--format",
                "json",
            ])?
            else {
                return Err("matrix release fixture request".into());
            };
            let output = super::super::matrix::execute(parsed, root)?.payload.json;
            assert_eq!(output["context"]["mode"], "release");
            assert_eq!(output["result"]["cells"][0]["status"], "unknown");
            assert!(
                output["result"]["columns"][0]["label"]
                    .as_str()
                    .is_some_and(|label| label.contains(&unverified.record.record_digest))
            );
            assert!(
                output["diagnostics"]
                    .as_array()
                    .ok_or("matrix diagnostics")?
                    .iter()
                    .any(|entry| {
                        entry["code"] == "EQM-E0502"
                            && entry["message"]
                                == "Independent protected release authority is unavailable."
                    })
            );
        }
        let ParseOutcome::Run(filtered) = parse([
            "--policy",
            "consumer.critical_flow@1",
            "--profile",
            "audience.default@1=region:us",
            "matrix",
            "release",
            "--release-record",
            &path,
            "--target",
            "ios",
            "--format",
            "json",
        ])?
        else {
            return Err("unverified matrix fixture with filtered release target".into());
        };
        let output = super::super::matrix::execute(filtered, root)?.payload.json;
        assert!(
            output["diagnostics"]
                .as_array()
                .ok_or("matrix diagnostics")?
                .iter()
                .any(|entry| {
                    entry["code"] == "EQM-E0502"
                        && entry["message"]
                            == "Independent protected release authority is unavailable."
                })
        );
        Ok(())
    }

    #[test]
    fn prepared_evidence_facts_cannot_promote_missing_or_insufficient_counts() {
        for (statuses, count, expected) in [
            (vec![], 1, FacetStatus::Missing),
            (vec![FacetStatus::Satisfied], 2, FacetStatus::Missing),
            (vec![FacetStatus::Missing], 1, FacetStatus::Missing),
            (
                vec![FacetStatus::Satisfied, FacetStatus::Missing],
                1,
                FacetStatus::Missing,
            ),
            (vec![FacetStatus::Satisfied], 1, FacetStatus::Satisfied),
            (
                vec![FacetStatus::Satisfied, FacetStatus::Failed],
                1,
                FacetStatus::Unstable,
            ),
            (
                vec![FacetStatus::Unknown, FacetStatus::Failed],
                1,
                FacetStatus::Unknown,
            ),
            (
                vec![FacetStatus::Satisfied, FacetStatus::Unknown],
                1,
                FacetStatus::Unknown,
            ),
            (
                vec![
                    FacetStatus::Satisfied,
                    FacetStatus::Failed,
                    FacetStatus::Unknown,
                ],
                1,
                FacetStatus::Unknown,
            ),
        ] {
            assert_eq!(
                eqm_engine::evaluate_facet_status(&aggregate_evidence_facts(&statuses, count)),
                expected
            );
        }
    }

    #[test]
    fn authored_claims_and_outcomes_cannot_supply_current_verification()
    -> Result<(), Box<dyn Error>> {
        for (name, failed, claim, expected_status, expected_exit) in [
            ("pass", false, "signed_ci", "unknown", 7),
            ("fail", true, "signed_ci", "unknown", 7),
            ("unknown", false, "trusted_ci", "unknown", 7),
        ] {
            let repository = release_fixture_with(name, failed, claim, each_target_only)?;
            let parsed = release_invocation(name)?;
            let execution = execute_with_authority(
                parsed,
                repository.path(),
                "2026-08-08T12:00:00Z".parse()?,
                &synthetic_release_authority(repository.path())?,
            )?;
            assert_eq!(
                execution.exit_code, expected_exit,
                "{name}: {}",
                execution.payload.json
            );
            assert_eq!(
                execution.payload.json["result"]["status"], expected_status,
                "{name}"
            );

            if name == "pass" {
                let unverified = execute_with_authority(
                    release_invocation(name)?,
                    repository.path(),
                    "2026-08-08T12:00:00Z".parse()?,
                    &UnconfiguredTrust,
                )?;
                assert_eq!(unverified.exit_code, 7);
                assert_eq!(unverified.payload.json["result"]["status"], "unknown");
            }
        }
        Ok(())
    }

    /// RF79 real-ingress control: the authored full-scope signup fixture keeps its
    /// exact end-to-end scenario obligation, so ordinary web target evidence can never
    /// authorize the release and the coordinate stays visible and unresolved.
    #[test]
    fn full_scope_signup_rejects_incomplete_non_target_evidence() -> Result<(), Box<dyn Error>> {
        let repository = release_fixture("pass", false, "signed_ci")?;
        assert_non_authorizing(repository.path(), "pass")?;
        assert!(
            non_target_keys(repository.path())?
                .iter()
                .any(|key| matches!(key.subject, ScopeSubject::Scenario(_))),
            "the exact end-to-end scenario must remain visible"
        );
        Ok(())
    }

    /// RF79 real-ingress control: a single-member end-to-end target set still
    /// cannot be satisfied by ordinary target evidence.
    #[test]
    fn single_member_scenario_rejects_ordinary_target_evidence() -> Result<(), Box<dyn Error>> {
        let repository =
            release_fixture_with("pass", false, "signed_ci", single_member_target_set)?;
        assert_non_authorizing(repository.path(), "pass")?;
        let web = TargetId::new("web")?;
        assert!(
            non_target_keys(repository.path())?
                .iter()
                .any(|key| matches!(
                    &key.subject,
                    ScopeSubject::Scenario(scope) if scope.selected_targets().len() == 1 && scope.selected_targets().contains(&web) && scope.participants().len() == 2
                )),
            "a repeated-actor single-target scenario must remain independently required"
        );
        Ok(())
    }

    /// RF79 real-ingress control: a declared provider requirement cannot be
    /// satisfied by ordinary target evidence for the wrong provider subject.
    #[test]
    fn provider_scope_rejects_ordinary_target_evidence() -> Result<(), Box<dyn Error>> {
        let repository = release_fixture_with("pass", false, "signed_ci", wrong_provider_scope)?;
        assert_non_authorizing(repository.path(), "pass")?;
        assert!(
            non_target_keys(repository.path())?
                .iter()
                .any(|key| matches!(key.subject, ScopeSubject::CheckedProvider(_))),
            "the provider coordinate must remain visible and unresolved"
        );
        Ok(())
    }

    #[test]
    fn exact_each_target_scope_still_requires_receipts() -> Result<(), Box<dyn Error>> {
        let repository = release_fixture_with("pass", false, "signed_ci", each_target_only)?;
        let execution = execute_with_authority(
            release_invocation("pass")?,
            repository.path(),
            "2026-08-08T12:00:00Z".parse()?,
            &synthetic_release_authority(repository.path())?,
        )?;
        assert_eq!(
            execution.payload.json["result"]["status"], "unknown",
            "{}",
            execution.payload.json
        );
        assert_eq!(execution.exit_code, 7);
        assert!(
            non_target_keys(repository.path())?.is_empty(),
            "the each-target-only control must not carry non-target scope"
        );
        Ok(())
    }

    #[test]
    fn missing_graph_authority_precedes_input_acquisition() -> Result<(), Box<dyn Error>> {
        let repository = release_fixture_with("pass", false, "signed_ci", each_target_only)?;
        // If read, this invalid evidence would fail. Missing graph authority must
        // return Unknown before acquisition rather than grade a candidate graph.
        fs::write(
            repository.path().join(".eqm/results/invalid.json"),
            "{\"x\":1,\"x\":2}",
        )?;
        let execution = execute_with_authority(
            release_invocation("pass")?,
            repository.path(),
            "2026-08-08T12:00:00.000000123Z".parse()?,
            &UnconfiguredTrust,
        )?;
        assert_eq!(execution.exit_code, 7);
        assert_eq!(execution.payload.json["result"]["status"], "unknown");
        assert_eq!(execution.payload.json["result"]["conformance"], "unknown");
        assert_eq!(
            execution.payload.json["result"]["exposure"][0],
            "protected_authority:unknown"
        );
        assert_eq!(
            execution.payload.json["context"]["evaluated_at"],
            "2026-08-08T12:00:00.000000123Z"
        );
        Ok(())
    }

    #[test]
    fn actual_release_rejects_foreign_protected_definitions() -> Result<(), Box<dyn Error>> {
        let repository = release_fixture_with("pass", false, "signed_ci", each_target_only)?;
        let foreign = release_fixture_with("pass", false, "signed_ci", each_target_only)?;
        let path = foreign.path().join("eqm/policies/release.toml");
        fs::write(
            &path,
            fs::read_to_string(&path)?.replace("minimum_count = 1", "minimum_count = 2"),
        )?;
        let authority = synthetic_release_authority(foreign.path())?;
        let candidate = synthetic_release_authority(repository.path())?;
        assert_ne!(authority.graph.graph(), candidate.graph.graph());
        let error = execute_with_authority(
            release_invocation("pass")?,
            repository.path(),
            "2026-08-08T12:00:00Z".parse()?,
            &authority,
        )
        .err()
        .ok_or("foreign protected graph admitted")?;
        assert!(
            matches!(
                error.downcast_ref::<eqm_application::ProtectedPreparationError>(),
                Some(eqm_application::ProtectedPreparationError::CandidateMismatch)
            ),
            "{error}"
        );
        Ok(())
    }

    #[test]
    fn operator_baseline_pin_rejects_candidate_matched_provider_before_evidence()
    -> Result<(), Box<dyn Error>> {
        let repository = release_fixture_with("pass", false, "signed_ci", each_target_only)?;
        let pinned = release_fixture_with("pass", false, "signed_ci", each_target_only)?;
        let policy = pinned.path().join("eqm/policies/release.toml");
        let stronger =
            fs::read_to_string(&policy)?.replace("minimum_count = 1", "minimum_count = 2");
        fs::write(policy, stronger)?;
        let mut provider = synthetic_release_authority(repository.path())?;
        provider.configuration = synthetic_release_authority(pinned.path())?.configuration;
        let runtime_directory = repository.path().join(".eqm/runtime-facts");
        fs::create_dir_all(&runtime_directory)?;
        fs::write(runtime_directory.join("bad.json"), b"invalid test input")?;

        let error = execute_with_authority(
            release_invocation("pass")?,
            repository.path(),
            "2026-08-08T12:00:00Z".parse()?,
            &provider,
        )
        .err()
        .ok_or("provider with a different baseline pin was admitted")?;
        assert!(
            matches!(
                error.downcast_ref::<eqm_application::ProtectedPreparationError>(),
                Some(eqm_application::ProtectedPreparationError::Authority(
                    AuthorityError::Invalid
                ))
            ),
            "{error}"
        );
        let failure = crate::failure::execution_failure(
            crate::cli::CommandName::ReleaseCheck,
            error.as_ref(),
        );
        assert_eq!(
            failure.error.code,
            eqm_protocol::CommandFailureCode::InvalidAuthority
        );
        assert_eq!(failure.error.exit_code, 7);
        Ok(())
    }

    #[test]
    fn missing_mandatory_trust_cannot_disappear_from_release_gate() -> Result<(), Box<dyn Error>> {
        let repository = release_fixture_with("pass", false, "signed_ci", each_target_only)?;
        let root = repository.path();
        let now = "2026-08-08T12:00:00Z".parse()?;
        let mut authority = checked_release_authority(root, now)?;
        let evaluate = |authority: &SyntheticReleaseAuthority| {
            execute_with_authority(release_invocation("pass")?, root, now, authority)
        };
        let control = evaluate(&authority)?;
        assert_eq!(control.exit_code, 0, "{}", control.payload.json);
        assert_eq!(control.payload.json["result"]["status"], "pass");
        let families: [fn(Sha256Digest) -> VerificationObject; 3] = [
            VerificationObject::EvidenceV1,
            VerificationObject::Release,
            VerificationObject::Runtime,
        ];
        for family in families {
            let binding = authority
                .reports
                .keys()
                .find(|binding| {
                    std::mem::discriminant(&binding.object)
                        == std::mem::discriminant(&family(Sha256Digest::hash_content(b"unused")))
                })
                .ok_or("fixture has no receipt for the mandatory family")?
                .clone();
            let held = authority
                .reports
                .remove(&binding)
                .ok_or("fixture report disappeared")?;
            let incomplete = evaluate(&authority)?;
            assert_eq!(
                incomplete.exit_code, 7,
                "missing {:?}: {}",
                binding.object, incomplete.payload.json
            );
            authority.reports.insert(binding, held);
        }
        let baseline = authority
            .reports
            .keys()
            .next()
            .ok_or("fixture reports")?
            .clone();
        authority.supporting_inputs.push((
            VerificationBinding {
                object: VerificationObject::Candidate(Sha256Digest::hash_content(
                    b"required candidate manifest",
                )),
                ..baseline
            },
            Sha256Digest::hash_content(b"required candidate original"),
        ));
        assert_eq!(evaluate(&authority)?.exit_code, 7);
        authority.supporting_inputs.clear();
        authority.runtime_expectations[0].value = eqm_protocol::FactValueDto::Boolean(false);
        let mismatch = evaluate(&authority)?;
        assert_eq!(mismatch.exit_code, 1, "{}", mismatch.payload.json);
        assert_eq!(
            mismatch.payload.json["result"]["exposure"][0],
            "runtime_facts:mismatch"
        );
        let expected_runtime = std::mem::take(&mut authority.runtime_expectations);
        assert_eq!(evaluate(&authority)?.exit_code, 7);
        authority.runtime_expectations = expected_runtime;
        authority.runtime_expectations[0].value = eqm_protocol::FactValueDto::Boolean(true);
        let (release_digest, trust_configuration) = authority
            .reports
            .keys()
            .find_map(|binding| match binding.object {
                VerificationObject::Release(digest) => Some((digest, binding.trust_configuration)),
                _ => None,
            })
            .ok_or("fixture release proof")?;
        let mut alternate = configured_baseline::evaluator_identity()?;
        alternate.configuration =
            Sha256Digest::hash_content(b"different authorized evaluator settings");
        authority.configuration = configured_baseline::configuration_with_pins(
            eqm_application::AuthorityRequest::new(eqm_engine::EvaluationMode::Release)
                .with_release_context(Some(release_digest)),
            &eqm_application::authority::BaselineMaterial {
                graph: &authority.graph,
                scope_bindings: &authority.scope_bindings,
                selection: authority.selection.clone(),
                expected_selections: authority.selections.clone(),
            },
            alternate.clone(),
            trust_configuration,
        )?;
        authority.evaluator_override = Some(alternate);
        let foreign = evaluate(&authority)?;
        assert_eq!(foreign.exit_code, 7);
        assert_eq!(
            foreign.payload.json["result"]["exposure"][0],
            "runtime_facts:unknown"
        );
        Ok(())
    }

    #[test]
    fn matching_inventory_assertion_requires_its_own_current_report() -> Result<(), Box<dyn Error>>
    {
        let repository = release_fixture_with("pass", false, "signed_ci", |root| {
            each_target_only(root)?;
            let path = root.join("eqm/bindings/targets.toml");
            let text = fs::read_to_string(&path)?;
            let (prefix, _) = text
                .split_once("[[evidence]]")
                .ok_or("fixture evidence spec")?;
            fs::write(
                path,
                format!(
                    "{prefix}{}",
                    r#"[[evidence]]
id = "identifier_behavior"
kind = "static_inventory"
requirements = ["account.create.signup.identifier#email_default"]
facets = ["behavior"]
[evidence.selector]
kind = "inventory"
record_type = "route"
key = "/signup"
"#
                ),
            )?;
            Ok(())
        })?;
        let root = repository.path();
        let now = "2026-08-08T12:00:00Z".parse()?;
        let authority = checked_release_authority(root, now)?;
        let session = prepare(
            &SessionRequest::at(
                Default::default(),
                crate::cli::CommandName::ReleaseCheck,
                now,
            ),
            root,
        )?;
        let paths = attest::evidence_paths(&session, &BTreeSet::new())?;
        let evidence = attest::read_evidence_set(&session, &paths)?;
        let inventory = evidence
            .iter()
            .find(|value| matches!(value.payload, EvidencePayloadDto::StaticInventory { .. }))
            .ok_or("checked inventory assertion")?;
        let assertion = VerificationObject::EvidenceV1(inventory.result_digest.parse()?);
        let binding = authority
            .reports
            .keys()
            .find(|binding| binding.object == assertion)
            .ok_or("inventory assertion proof")?;
        assert_eq!(
            authority.reports[binding].effective_trust(),
            Some(TrustLevel::SignedCi)
        );
        assert_eq!(
            authority
                .reports
                .values()
                .filter(|report| report.effective_trust() != Some(TrustLevel::SignedCi))
                .count(),
            0
        );
        assert!(authority.supporting_inputs.is_empty());
        let execution = execute_with_authority(release_invocation("pass")?, root, now, &authority)?;
        assert_eq!(execution.exit_code, 7, "{}", execution.payload.json);
        assert_eq!(
            execution.payload.json["result"]["exposure"][0],
            "runtime_facts:match"
        );
        Ok(())
    }

    fn checked_release_authority(
        root: &Path,
        now: UtcInstant,
    ) -> Result<SyntheticReleaseAuthority, Box<dyn Error>> {
        use eqm_application::authority::{AuthorityProgram, BaselineMaterial};
        use eqm_application::trust::{
            MaterialValidity, SignerAuthorization, SignerIdentityKind, SignerPurpose,
            VerificationEligibility, verification_subject_digest,
        };
        use eqm_application::{
            AdapterVerification, VerificationCoordinates, VerificationMaterial,
            VerificationMaterialRole, VerificationOriginals, VerificationPolicy,
            VerificationRequest, verify_protected_input,
        };
        use eqm_domain::{ExpectedSelectionManifest, ExpectedSelectionSource, SelectionCountUnit};
        use eqm_engine::{EvaluationMode, VerificationCheck, VerificationDimension};

        let target = TargetId::new("web")?;
        let invocation = release_invocation("pass")?;
        let session = prepare(
            &SessionRequest::at(invocation.global, invocation.command.name, now),
            root,
        )?;
        let producer: eqm_domain::ProducerRef = "producer://ci/fixture/run-1".parse()?;
        let target_configuration =
            eqm_application::prepare_target_configuration(&session, &target)?
                .digest()
                .as_digest();
        let record_path = root.join(".eqm/releases/pass.generated.json");
        let mut record_value: Value = serde_json::from_slice(&fs::read(&record_path)?)?;
        record_value["producer"] = Value::String(producer.as_str().to_owned());
        record_value
            .as_object_mut()
            .ok_or("fixture release object")?
            .remove("record_digest");
        let release_digest = seal_field(&mut record_value, "record_digest")?;
        let release_bytes = serde_json::to_vec(&record_value)?;
        fs::write(record_path, &release_bytes)?;
        let (record_dto, record) = ReleaseRecordDto::decode(&release_bytes)?;
        let runtime_paths =
            attest::optional_input_paths(&session, Path::new(".eqm/runtime-facts"))?;
        let [runtime_path] = runtime_paths.as_slice() else {
            return Err("fixture runtime snapshot missing".into());
        };
        let mut runtime: Value = serde_json::from_slice(&fs::read(runtime_path)?)?;
        runtime["producer"] = Value::String(producer.as_str().to_owned());
        runtime["subject"]["target_configuration_digest"] =
            Value::String(target_configuration.to_string());
        runtime
            .as_object_mut()
            .ok_or("fixture runtime object")?
            .remove("facts_digest");
        let runtime_digest = seal_field(&mut runtime, "facts_digest")?;
        let runtime_bytes = serde_json::to_vec(&runtime)?;
        fs::write(runtime_path, &runtime_bytes)?;
        let evidence_paths = attest::evidence_paths(&session, &BTreeSet::new())?;
        let evidence = evidence_paths
            .iter()
            .map(|path| {
                let mut value: Value = serde_json::from_slice(&fs::read(path)?)?;
                value["subject"]["target_configuration_digest"] =
                    Value::String(target_configuration.to_string());
                value["runtime_facts_digest"] = Value::String(runtime_digest.clone());
                value["release_record_digest"] = Value::String(release_digest.clone());
                let object = value.as_object_mut().ok_or("fixture evidence object")?;
                object.remove("id");
                object.remove("result_digest");
                seal_evidence(&mut value)?;
                let bytes = serde_json::to_vec(&value)?;
                fs::write(path, &bytes)?;
                Ok::<_, Box<dyn Error>>((EvidenceResultDto::decode(&bytes)?, bytes))
            })
            .collect::<Result<Vec<_>, _>>()?;
        let repository = eqm_application::source::inspect_source_provenance(root)?;
        let subject = EvidenceSubject::new(
            repository.repository().clone(),
            Sha256Digest::hash_content(repository.repository().as_str().as_bytes()),
            EvidenceScopeSubject::Target(target.clone()),
            record.source_commit().clone(),
            Some(SelectorText::new(record.build_number().as_str())?),
            Some(record.artifact_digest()),
            target_configuration,
        );
        let mut authority = synthetic_release_authority(root)?;
        let draft = eqm_application::prepare_obligations_from_request(
            session.finalized(),
            EvaluationMode::Development,
            &authority.selection,
            None,
        )?;
        let graph = session.finalized().graph();
        for key in draft
            .universe()
            .coordinates()
            .iter()
            .filter(|key| key.subject == ScopeSubject::Target(target.clone()))
        {
            let (binding, spec) = graph
                .bindings()
                .values()
                .filter(|binding| binding.target() == &target && binding.unit() == &key.unit)
                .flat_map(|binding| binding.evidence().values().map(move |spec| (binding, spec)))
                .find(|(_, spec)| {
                    spec.requirements().contains(&key.requirement)
                        && spec.facets().contains(&key.facet)
                })
                .ok_or("fixture specification missing")?;
            let selected = ExpectedSelectionManifest::new(
                ExpectedSelectionSource {
                    binding: binding.id().clone(),
                    binding_revision: binding.revision(),
                    binding_digest: eqm_manifest::canonicalize_binding_v2(binding)?.digest(),
                    specification: spec.id().clone(),
                    specification_digest: eqm_manifest::canonicalize_evidence_spec_v2(spec)?
                        .digest(),
                    plan: eqm_domain::PlanId::new("plan.release")?,
                    campaign: eqm_domain::CampaignId::new("campaign.release")?,
                },
                spec.kind(),
                match spec.kind() {
                    eqm_domain::EvidenceKind::Test => SelectionCountUnit::LogicalTestCase,
                    eqm_domain::EvidenceKind::StaticInventory => SelectionCountUnit::InventoryFact,
                    _ => return Err("unexpected release fixture evidence kind".into()),
                },
                vec![eqm_domain::LogicalCaseId::new("case.release")?],
                vec![],
                false,
            )?;
            authority.selections.insert(key.clone(), vec![selected]);
        }
        let evidence_grant = SignerAuthorization {
            signer: SelectorText::new("fixture@example.invalid")?,
            identity_kind: SignerIdentityKind::Email,
            issuer: SelectorText::new("fixture issuer")?,
            repository: subject.repository().clone(),
            repository_id: subject.repository_id_digest(),
            scope: subject.scope().clone(),
            grouped_manifest: None,
            purpose: SignerPurpose::Evidence,
        };
        let release_grant = SignerAuthorization {
            purpose: SignerPurpose::Release,
            ..evidence_grant.clone()
        };
        let runtime_grant = SignerAuthorization {
            purpose: SignerPurpose::Runtime,
            ..evidence_grant.clone()
        };
        let root_bytes = b"synthetic test trust root";
        let root_digest = Sha256Digest::hash_content(root_bytes);
        let signature = b"synthetic signature for fixture verifier";
        let revocation = serde_json::to_vec(&json!({
            "trustRoot": root_digest.to_string(),
            "signer": evidence_grant.credential_digest().to_string(),
            "revoked": false,
        }))?;
        let revocation_digest = Sha256Digest::hash_content(&revocation);
        let validity = MaterialValidity {
            valid_from: "2026-08-01T00:00:00Z".parse()?,
            expires_at: "2026-09-01T00:00:00Z".parse()?,
        };
        let policy = VerificationPolicy {
            verifier: "producer://release/test_baseline/test-verifier".parse()?,
            signer: evidence_grant.signer.clone(),
            issuer: evidence_grant.issuer.clone(),
            signer_authorization: evidence_grant.digest()?,
            additional_signer_authorizations: BTreeSet::from([
                release_grant.digest()?,
                runtime_grant.digest()?,
            ]),
            builder: "producer://ci/fixture/builder".parse()?,
            builder_parameters: Some(BTreeMap::new()),
            subjects: BTreeSet::from([verification_subject_digest(&subject, None)?]),
            eligibility: Some(VerificationEligibility {
                maximum_signature_age: DurationMillis::new(1_000)?,
                material_validity: BTreeMap::from([
                    (root_digest, validity),
                    (revocation_digest, validity),
                ]),
            }),
            producer,
            required_material: BTreeMap::from([
                (root_digest, VerificationMaterialRole::TrustRoots),
                (revocation_digest, VerificationMaterialRole::Revocation),
            ]),
        };
        let trust_configuration = policy.digest()?;
        let authority_request = eqm_application::AuthorityRequest::new(EvaluationMode::Release)
            .with_release_context(Some(record.record_digest()));
        authority.configuration = configured_baseline::configuration_with_pins(
            authority_request,
            &BaselineMaterial {
                graph: session.finalized(),
                scope_bindings: &authority.scope_bindings,
                selection: authority.selection.clone(),
                expected_selections: authority.selections.clone(),
            },
            configured_baseline::evaluator_identity()?,
            trust_configuration,
        )?;
        let verifier = std::rc::Rc::new(FixtureVerifier(
            AuthorityProgram {
                identity: policy.verifier.clone(),
                artifact: Sha256Digest::hash_content(b"test-verifier"),
            },
            std::cell::RefCell::new(None),
        ));
        authority.verifier = Some(verifier.clone());
        let prepared = eqm_application::prepare_protected_obligations(
            session.finalized(),
            EvaluationMode::Release,
            &authority.selection,
            Some(&authority),
            Some(record.record_digest()),
        )?;
        let frozen =
            eqm_application::prepare_expected_selections(session.finalized(), &prepared, None)?;
        let identities =
            eqm_application::prepare_obligation_identities(session.finalized(), &frozen)?;
        let profile_values = local_acquisition_profiles(prepared.selection())?;
        let originals = |payload| VerificationOriginals {
            payload,
            payload_digest: Sha256Digest::hash_content(payload),
            material: BTreeMap::from([
                (
                    root_digest,
                    VerificationMaterial {
                        role: VerificationMaterialRole::TrustRoots,
                        bytes: root_bytes,
                    },
                ),
                (
                    revocation_digest,
                    VerificationMaterial {
                        role: VerificationMaterialRole::Revocation,
                        bytes: revocation.as_slice(),
                    },
                ),
                (
                    Sha256Digest::hash_content(signature),
                    VerificationMaterial {
                        role: VerificationMaterialRole::Signature,
                        bytes: signature,
                    },
                ),
            ]),
        };
        let mut reports = BTreeMap::new();
        for (key, identity) in identities
            .identities()
            .iter()
            .filter(|(key, _)| key.subject == ScopeSubject::Target(target.clone()))
        {
            let selection = frozen
                .digests()
                .get(key)
                .and_then(|digests| digests.first())
                .ok_or("fixture selection missing")?;
            let mut verify = |object,
                              request: VerificationRequest<'_>,
                              grant: &SignerAuthorization|
             -> Result<(), Box<dyn Error>> {
                let request = request.with_signer_authorization(grant)?;
                let material = request
                    .originals()
                    .material
                    .iter()
                    .map(|(digest, value)| (*digest, value.role))
                    .collect();
                verifier.1.replace(Some(AdapterVerification {
                    request: request.identity(),
                    checks: VerificationDimension::ALL
                        .into_iter()
                        .map(|dimension| (dimension, VerificationCheck::Passed))
                        .collect(),
                    authenticated_signing_times: BTreeSet::from([now]),
                    signer: Some(grant.signer.clone()),
                    signer_identity_kind: Some(grant.identity_kind),
                    issuer: Some(grant.issuer.clone()),
                    signer_authorization: Some(grant.digest()?),
                    builder: Some(policy.builder.clone()),
                    builder_parameters: policy.builder_parameters.clone(),
                    producer: Some(policy.producer.clone()),
                    subject: Some(subject.clone()),
                    grouped_subject: None,
                    selection: Some(*selection),
                    material: Some(material),
                    effective_trust: Some(TrustLevel::SignedCi),
                    source_content: None,
                }));
                reports.insert(
                    object,
                    verify_protected_input(&request, verifier.as_ref(), now)?,
                );
                Ok(())
            };
            let binding = |object| VerificationBinding {
                object,
                obligation: identity.digest(),
                subject: subject.clone(),
                grouped_subjects: None,
                trust_configuration,
                evaluated_at: now,
            };
            let release = binding(VerificationObject::Release(record.record_digest()));
            let coordinates = VerificationCoordinates {
                preparation: &prepared,
                identities: &identities,
                coordinate: key,
                target: &target,
                binding: &release,
            };
            verify(
                release.clone(),
                VerificationRequest::for_release_record(
                    originals(&release_bytes),
                    coordinates,
                    &policy,
                    &ReleaseSubject::from(&record),
                )?,
                &release_grant,
            )?;
            let runtime = binding(VerificationObject::Runtime(runtime_digest.parse()?));
            verify(
                runtime.clone(),
                VerificationRequest::for_runtime(
                    originals(&runtime_bytes),
                    VerificationCoordinates {
                        binding: &runtime,
                        ..coordinates
                    },
                    &policy,
                )?,
                &runtime_grant,
            )?;
            for (value, original) in evidence.iter().filter(|(value, _)| {
                evidence_coordinate_matches(&session, key, value, &record_dto, &profile_values)
            }) {
                let evidence =
                    binding(VerificationObject::EvidenceV1(value.result_digest.parse()?));
                verify(
                    evidence.clone(),
                    VerificationRequest::for_v1_evidence(
                        originals(original),
                        VerificationCoordinates {
                            binding: &evidence,
                            ..coordinates
                        },
                        &policy,
                    )?,
                    &evidence_grant,
                )?;
            }
        }
        authority.reports = reports;
        authority.runtime_expectations = vec![RuntimeFactDto {
            surface: "account.create.signup.otp".to_owned(),
            dimension: "availability".to_owned(),
            key: "enabled".to_owned(),
            value: eqm_protocol::FactValueDto::Boolean(true),
        }];
        Ok(authority)
    }

    #[test]
    fn release_refuses_a_substituted_evaluator_before_reading_evidence()
    -> Result<(), Box<dyn Error>> {
        let repository = release_fixture_with("pass", false, "signed_ci", each_target_only)?;
        let mut provider = synthetic_release_authority(repository.path())?;
        let mut alternate = configured_baseline::evaluator_identity()?;
        alternate.program.artifact =
            Sha256Digest::hash_content(b"another test evaluator executable");
        provider.evaluator_override = Some(alternate);
        let runtime_directory = repository.path().join(".eqm/runtime-facts");
        fs::create_dir_all(&runtime_directory)?;
        fs::write(runtime_directory.join("bad.json"), b"invalid test input")?;

        let error = execute_with_authority(
            release_invocation("pass")?,
            repository.path(),
            "2026-08-08T12:00:00Z".parse()?,
            &provider,
        )
        .err()
        .ok_or("provider with a different evaluator was admitted")?;
        assert!(
            matches!(
                error.downcast_ref::<eqm_application::ProtectedPreparationError>(),
                Some(eqm_application::ProtectedPreparationError::Authority(
                    AuthorityError::EvaluatorMismatch
                ))
            ),
            "{error}"
        );
        let failure = crate::failure::execution_failure(
            crate::cli::CommandName::ReleaseCheck,
            error.as_ref(),
        );
        assert_eq!(
            failure.error.code,
            eqm_protocol::CommandFailureCode::InvalidAuthority
        );
        assert_eq!(failure.error.exit_code, 7);
        Ok(())
    }

    #[test]
    fn current_release_count_cannot_substitute_for_checked_runtime() -> Result<(), Box<dyn Error>> {
        for count in [1, 2] {
            // Identical logical observations, with every identity generated
            // against its own exact graph. No stale-digest/scope failure masks
            // the stronger count: each required web coordinate has one result.
            let repository = release_fixture_with("pass", false, "signed_ci", |root| {
                each_target_only(root)?;
                let path = root.join("eqm/policies/release.toml");
                fs::write(
                    &path,
                    fs::read_to_string(&path)?
                        .replace("minimum_count = 1", &format!("minimum_count = {count}")),
                )?;
                Ok(())
            })?;
            let authority = synthetic_release_authority(repository.path())?;
            let execution = execute_with_authority(
                release_invocation("pass")?,
                repository.path(),
                "2026-08-08T12:00:00Z".parse()?,
                &authority,
            )?;
            assert_eq!(
                execution.payload.json["result"]["exposure"][0],
                "runtime_facts:unknown"
            );
            assert_eq!(
                execution.payload.json["result"]["status"], "unknown",
                "count={count}: {}",
                execution.payload.json
            );
            assert_eq!(
                execution.payload.json["result"]["conformance"],
                "nonconformant"
            );
            assert_eq!(execution.exit_code, 7);
        }
        Ok(())
    }

    #[test]
    fn actual_release_omissions_reject_without_development_defaults() -> Result<(), Box<dyn Error>>
    {
        let repository = release_fixture_with("pass", false, "signed_ci", each_target_only)?;
        for (policy, profiles, expected) in [
            (None, vec!["audience.default@1=region:us"], "policy ID"),
            (
                Some("consumer.critical_flow"),
                vec!["audience.default@1=region:us"],
                "explicit exact revision",
            ),
            (
                Some("consumer.critical_flow@1"),
                vec![],
                "explicitly selected",
            ),
            (
                Some("consumer.critical_flow@1"),
                vec!["audience.default=region:us"],
                "explicit exact revision",
            ),
            (
                Some("consumer.critical_flow@1"),
                vec!["audience.default@1"],
                "DimensionSelectionRequired",
            ),
        ] {
            let mut parsed = release_invocation("pass")?;
            parsed.global.policy = policy.map(str::to_owned);
            parsed.global.profiles = profiles.into_iter().map(str::to_owned).collect();
            let error = execute_with_authority(
                parsed,
                repository.path(),
                "2026-08-08T12:00:00Z".parse()?,
                &UnconfiguredTrust,
            )
            .err()
            .ok_or("release omission was admitted")?;
            assert!(
                matches!(
                    error.downcast_ref::<eqm_application::ProtectedPreparationError>(),
                    Some(eqm_application::ProtectedPreparationError::Preparation(_))
                ),
                "{error}"
            );
            assert!(error.to_string().contains(expected), "{expected}: {error}");
        }
        Ok(())
    }

    #[test]
    fn application_release_candidate_requires_the_exact_protected_selection()
    -> Result<(), Box<dyn Error>> {
        use eqm_application::{AuthorityError, ProtectedPreparationError};
        use eqm_engine::{AuthorityOrigin, EvaluationMode};

        let repository = release_fixture_with("pass", false, "signed_ci", |root| {
            each_target_only(root)?;
            let profile = root.join("eqm/profiles/default.toml");
            let authored = fs::read_to_string(&profile)?;
            fs::write(
                profile,
                authored.replace("values = [\"us\"]", "values = [\"us\", \"eu\"]"),
            )?;
            Ok(())
        })?;
        let root = repository.path();
        let now = "2026-08-08T12:00:00Z".parse()?;
        let invocation = release_invocation("pass")?;
        let path =
            RepoPath::new(option(&invocation, "--release-record").ok_or("release fixture")?)?;
        let session = prepare(
            &SessionRequest::at(invocation.global, invocation.command.name, now),
            root,
        )?;
        let candidate = prepare_release_candidate(&session, &path)?;
        let authority = checked_release_authority(root, now)?;
        let crate::cli::ParseOutcome::Run(matrix) =
            crate::cli::parse(["matrix", "release", "--release-record", path.as_str()])?
        else {
            return Err("matrix release fixture invocation".into());
        };
        let matrix_error = super::super::matrix::execute_at(matrix, root, Some(now))
            .err()
            .ok_or("release matrix accepted implicit policy defaults")?;
        assert!(matches!(
            matrix_error.downcast_ref::<ProtectedPreparationError>(),
            Some(ProtectedPreparationError::Preparation(_))
        ));
        let policy = Some("consumer.critical_flow@1");
        let profiles = ["audience.default@1=region:us".to_owned()];
        let development = evaluation::selection_request(policy, &profiles)?;
        assert!(matches!(
            candidate.prepare_authority(&development, authority.graph_provider()),
            Err(ProtectedPreparationError::ProtectedClaimsRequired)
        ));
        let exact = evaluation::release_selection_request(policy, &profiles, &[])?;
        assert!(matches!(
            candidate.prepare_authority(&exact, None),
            Err(ProtectedPreparationError::Authority(
                AuthorityError::MissingProvider
            ))
        ));
        let foreign = evaluation::release_selection_request(
            policy,
            &["audience.default@1=region:eu".to_owned()],
            &[],
        )?;
        let rejected = candidate
            .prepare_authority(&foreign, authority.graph_provider())
            .err()
            .ok_or("different exact profile value was admitted")?;
        assert!(
            matches!(
                rejected,
                ProtectedPreparationError::CandidateSelectionMismatch
            ),
            "{rejected}"
        );
        let prepared = candidate.prepare_authority(&exact, authority.graph_provider())?;
        let configuration = candidate.target_configuration();
        let (source, subject) = candidate.source_subject()?;
        let (_, record, _) = candidate.into_record();
        assert_eq!(prepared.universe().mode(), EvaluationMode::Release);
        assert_eq!(
            prepared.universe().authority_origin(),
            AuthorityOrigin::ProtectedBaseline
        );
        assert_eq!(
            prepared.universe().release_context(),
            Some(record.record_digest())
        );
        assert_eq!(subject.repository(), source.repository());
        assert_eq!(subject.source_commit(), record.source_commit());
        assert_eq!(subject.target_configuration_digest(), configuration);
        assert_eq!(
            subject.scope(),
            &EvidenceScopeSubject::Target(record.target().clone())
        );
        assert_eq!(subject.artifact_digest(), Some(record.artifact_digest()));
        assert_eq!(
            subject.build_id().map(SelectorText::as_str),
            Some(record.build_number().as_str())
        );
        Ok(())
    }

    #[test]
    fn release_command_rejects_a_different_candidate_scenario_map() -> Result<(), Box<dyn Error>> {
        let repository = release_fixture_with("pass", false, "signed_ci", |root| {
            let source =
                fs::read_to_string(root.join("eqm/contracts/scenario.release_fixture.toml"))?;
            fs::write(
                root.join("eqm/contracts/scenario.release_other.toml"),
                source.replace("scenario.release_fixture", "scenario.release_other"),
            )?;
            Ok(())
        })?;
        let root = repository.path();
        let authority = synthetic_release_authority(root)?;
        let mut request = release_invocation("pass")?;
        request.global.scenarios =
            vec!["account.create.signup.otp#valid_code_advances=scenario.release_other@1".into()]
                .into_boxed_slice();
        let error =
            execute_with_authority(request, root, "2026-08-08T12:00:00Z".parse()?, &authority)
                .err()
                .ok_or("candidate scenario substitution was admitted")?;
        assert!(
            matches!(
                error.downcast_ref::<eqm_application::ProtectedPreparationError>(),
                Some(eqm_application::ProtectedPreparationError::CandidateScopeMismatch)
            ),
            "{error}"
        );
        let failure = crate::failure::execution_failure(
            crate::cli::CommandName::ReleaseCheck,
            error.as_ref(),
        );
        assert_eq!(
            failure.error.code,
            eqm_protocol::CommandFailureCode::InvalidAuthority
        );
        assert_eq!(failure.error.exit_code, 7);
        Ok(())
    }

    #[test]
    fn generated_output_tree_preserves_the_unverified_result() -> Result<(), Box<dyn Error>> {
        let repository = release_fixture_with("pass", false, "signed_ci", each_target_only)?;
        // Additional generated output below `.eqm/` is neutral.
        fs::create_dir_all(repository.path().join(".eqm/extra"))?;
        fs::write(repository.path().join(".eqm/extra/more.json"), "{}")?;
        let execution = execute_with_authority(
            release_invocation("pass")?,
            repository.path(),
            "2026-08-08T12:00:00Z".parse()?,
            &synthetic_release_authority(repository.path())?,
        )?;
        assert_eq!(execution.payload.json["result"]["status"], "unknown");
        assert_eq!(execution.exit_code, 7);
        Ok(())
    }

    #[test]
    fn dirty_source_inspection_cannot_produce_pass_or_conditional() -> Result<(), Box<dyn Error>> {
        for mutation in [
            "tracked",
            "staged",
            "deleted",
            "untracked",
            "ignored",
            "tracked_output",
        ] {
            let repository = release_fixture_with("pass", false, "signed_ci", each_target_only)?;
            let root = repository.path();
            let authority = synthetic_release_authority(root)?;
            let clean = execute_with_authority(
                release_invocation("pass")?,
                root,
                "2026-08-08T12:00:00Z".parse()?,
                &authority,
            )?;
            assert_eq!(
                clean.exit_code, 7,
                "{mutation}: clean input still requires verified receipts: {}",
                clean.payload.json
            );
            assert_eq!(
                clean.payload.json["result"]["status"], "unknown",
                "{mutation}"
            );
            match mutation {
                "tracked" => fs::write(root.join("releases/pass.json"), "changed")?,
                "staged" => {
                    fs::write(root.join("releases/pass.json"), "changed")?;
                    git(root, &["add", "releases/pass.json"])?;
                }
                "deleted" => fs::remove_file(root.join("releases/pass.json"))?,
                "untracked" => fs::write(root.join("untracked.txt"), "new\n")?,
                "ignored" => {
                    fs::create_dir_all(root.join("generated"))?;
                    fs::write(root.join("generated/source.txt"), "x")?;
                }
                "tracked_output" => fs::write(root.join(".eqm/tracked.json"), "changed")?,
                _ => return Err("unknown mutation".into()),
            }
            let parsed = release_invocation("pass")?;
            let execution =
                execute_with_authority(parsed, root, "2026-08-08T12:00:00Z".parse()?, &authority)?;
            let status = execution.payload.json["result"]["status"].as_str();
            assert_ne!(status, Some("pass"), "{mutation} must not pass");
            assert_ne!(status, Some("conditional"), "{mutation} must not condition");
            assert_ne!(execution.exit_code, 0, "{mutation}");
        }
        Ok(())
    }

    #[test]
    fn concealed_index_entries_are_non_authorizing() -> Result<(), Box<dyn Error>> {
        for flag in ["--skip-worktree", "--assume-unchanged"] {
            let repository = release_fixture("pass", false, "signed_ci")?;
            let root = repository.path();
            git(root, &["update-index", flag, "releases/pass.json"])?;
            let parsed = release_invocation("pass")?;
            let result = execute_with_authority(
                parsed,
                root,
                "2026-08-08T12:00:00Z".parse()?,
                &synthetic_release_authority(repository.path())?,
            );
            assert!(result.is_err(), "{flag} must not authorize a clean claim");
        }
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn nested_concealed_source_cannot_produce_pass_or_conditional() -> Result<(), Box<dyn Error>> {
        for flag in ["--skip-worktree", "--assume-unchanged"] {
            let repository = release_fixture("pass", false, "signed_ci")?;
            let root = repository.path();
            let child = tempfile::tempdir()?;
            fixture_git(child.path(), &["init", "-q"])?;
            fs::write(child.path().join("child.txt"), "one\n")?;
            fixture_git(child.path(), &["add", "child.txt"])?;
            fixture_git(child.path(), &["commit", "-qm", "child"])?;
            add_fixture_submodule(root, child.path(), "sub")?;
            let child_root = root.join("sub");
            fs::write(child_root.join("child.txt"), "two\n")?;
            fixture_git(&child_root, &["update-index", flag, "child.txt"])?;
            let parsed = release_invocation("pass")?;
            let result = execute_with_authority(
                parsed,
                root,
                "2026-08-08T12:00:00Z".parse()?,
                &synthetic_release_authority(repository.path())?,
            );
            assert!(
                result.is_err(),
                "{flag}: nested concealment must not authorize a release"
            );
        }
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn nested_symlink_escape_cannot_authorize_a_release() -> Result<(), Box<dyn Error>> {
        // The parent is dirty here, so this is deliberately a confinement
        // control, not a claimed clean-release exploit: the escaped nested
        // repository must surface as a typed unavailable inspection (Err),
        // rather than only ordinary dirty content.
        let repository = release_fixture("pass", false, "signed_ci")?;
        let root = repository.path();
        let external = tempfile::tempdir()?;
        let inner = external.path().join("sub");
        fs::create_dir_all(&inner)?;
        fixture_git(&inner, &["init", "-q"])?;
        fs::write(inner.join("inner.txt"), "one\n")?;
        fixture_git(&inner, &["add", "inner.txt"])?;
        fixture_git(&inner, &["commit", "-qm", "inner"])?;
        let head = git_output(&inner, &["rev-parse", "HEAD"])?;
        std::os::unix::fs::symlink(external.path(), root.join("escape"))?;
        fixture_git(
            root,
            &[
                "update-index",
                "--add",
                "--cacheinfo",
                &format!("160000,{head},escape/sub"),
            ],
        )?;
        let parsed = release_invocation("pass")?;
        let result = execute_with_authority(
            parsed,
            root,
            "2026-08-08T12:00:00Z".parse()?,
            &synthetic_release_authority(repository.path())?,
        );
        assert!(
            result.is_err(),
            "a symlinked nested ancestor must not authorize a release"
        );
        Ok(())
    }

    fn release_invocation(name: &str) -> Result<ParsedCli, Box<dyn Error>> {
        let path = format!(".eqm/releases/{name}.generated.json");
        let ParseOutcome::Run(parsed) = parse([
            "release",
            "check",
            "--release-record",
            path.as_str(),
            "--profile",
            "audience.default@1=region:us",
            "--policy",
            "consumer.critical_flow@1",
            "--format",
            "json",
            "--no-progress",
        ])?
        else {
            return Err("unexpected help".into());
        };
        Ok(parsed)
    }

    pub(crate) fn release_fixture(
        name: &str,
        failed: bool,
        claim: &str,
    ) -> Result<tempfile::TempDir, Box<dyn Error>> {
        release_fixture_with(name, failed, claim, |_| Ok(()))
    }

    /// Materializes the signup fixture, applies one explicit authored transform,
    /// then prepares the real release ingress and writes the authored
    /// target-scoped evidence shared by the negative and positive controls. The
    /// authored full-scope fixture on disk is never modified.
    fn release_fixture_with(
        name: &str,
        failed: bool,
        claim: &str,
        transform: impl FnOnce(&Path) -> Result<(), Box<dyn Error>>,
    ) -> Result<tempfile::TempDir, Box<dyn Error>> {
        let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/signup");
        let repository = tempfile::tempdir()?;
        copy_fixture(&source, repository.path())?;
        write_release_scene(repository.path(), &["web", "ios", "android"])?;
        transform(repository.path())?;
        git(repository.path(), &["init", "-q"])?;
        git(
            repository.path(),
            &[
                "remote",
                "add",
                "origin",
                "git@github.com:example/signup-fixture.git",
            ],
        )?;
        // A tracked file inside the reserved output tree exists so tests can prove
        // that a tracked change there is still non-authorizing.
        fs::create_dir_all(repository.path().join(".eqm"))?;
        fs::write(repository.path().join(".eqm/tracked.json"), "fixture")?;
        git(repository.path(), &["add", "."])?;
        git(repository.path(), &["add", "-f", ".eqm/tracked.json"])?;
        git(
            repository.path(),
            &[
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.invalid",
                "commit",
                "-qm",
                "fixture",
            ],
        )?;

        let parsed = release_invocation(name)?;
        let request = SessionRequest::new(parsed.global, parsed.command.name);
        let session = prepare(&request, repository.path())?;
        let (scope, _) =
            evaluation::prepare_scope(&session, None, &["audience.default".to_owned()], &[])?;
        let profile_values = local_acquisition_profiles(scope.selection())?;
        let profiles = serde_json::to_value(&profile_values)?;
        let commit = git_output(repository.path(), &["rev-parse", "HEAD"])?;
        let repository_identity = repository_identity(repository.path())?;
        let repository_digest =
            Sha256Digest::hash_content(repository_identity.as_bytes()).to_string();
        let workspace_digest = session.workspace_digest().to_string();
        let artifact_digest = Sha256Digest::hash_content(b"fixture-artifact").to_string();

        let mut record = json!({
            "schema":eqm_protocol::RELEASE_RECORD_SCHEMA.to_string(),
            "target":"web","app_version":"1.0.0","build_number":"42",
            "source_commit":commit,"artifact_digest":artifact_digest,"channel":"production",
            "released_at":"2026-08-08T00:00:00Z","producer":"producer://release/fixture/build-42",
            "claimed_trust":claim
        });
        let record_digest = seal_field(&mut record, "record_digest")?;
        fs::create_dir_all(repository.path().join(".eqm/releases"))?;
        fs::write(
            repository
                .path()
                .join(format!(".eqm/releases/{name}.generated.json")),
            serde_json::to_vec(&record)?,
        )?;

        let mut runtime = json!({
            "schema":eqm_protocol::RUNTIME_FACTS_SCHEMA.to_string(),
            "provider":"runtime.fixture",
            "subject":{
                "repository":repository_identity,"repository_id_digest":repository_digest,
                "scope":{"kind":"target","target":"web"},"source_commit":commit,
                "build_id":"42","artifact_digest":artifact_digest,
                "target_configuration_digest":workspace_digest
            },
            "target":"web","profile_values":profiles,
            "observed_at":"2026-08-08T00:00:00Z","expires_at":"2099-01-01T00:00:00Z",
            "facts":[{"surface":"account.create.signup.otp","dimension":"availability","key":"enabled","value":{"type":"boolean","value":true}}],
            "producer":"producer://runtime/fixture/snapshot-1","claimed_trust":claim
        });
        let runtime_digest = seal_field(&mut runtime, "facts_digest")?;
        let runtime_root = repository.path().join(".eqm/runtime-facts");
        fs::create_dir_all(&runtime_root)?;
        fs::write(
            runtime_root.join(format!(
                "{}.json",
                runtime_digest.trim_start_matches("sha256:")
            )),
            serde_json::to_vec(&runtime)?,
        )?;

        let (outcome, passed, failed_count) = if failed {
            ("failed", 0, 1)
        } else {
            ("passed", 1, 0)
        };
        let results = repository.path().join(".eqm/results");
        fs::create_dir_all(&results)?;
        let mut evidence_dtos = Vec::new();
        for (coordinate, unit, requirements, facets) in [
            (
                "binding.web.signup:identifier_behavior",
                "account.create.signup.identifier",
                vec!["account.create.signup.identifier#email_default"],
                vec!["behavior"],
            ),
            (
                "binding.web.signup_otp:otp_behavior",
                "account.create.signup.otp",
                vec!["account.create.signup.otp#six_decimal_digits"],
                vec!["accessibility", "behavior"],
            ),
            (
                "binding.web.signup_otp:otp_end_to_end",
                "account.create.signup.otp",
                vec!["account.create.signup.otp#valid_code_advances"],
                vec!["behavior"],
            ),
        ] {
            let (binding, spec) = coordinate.split_once(':').ok_or("fixture coordinate")?;
            let specification = session
                .finalized()
                .graph()
                .bindings()
                .get(&eqm_domain::BindingId::new(binding)?)
                .and_then(|binding| {
                    binding
                        .evidence()
                        .values()
                        .find(|value| value.id().as_str() == spec)
                })
                .ok_or("fixture evidence specification")?;
            let coordinate = Sha256Digest::hash_content(coordinate.as_bytes());
            let mut evidence = json!({
                "schema":eqm_protocol::EVIDENCE_RESULT_SCHEMA.to_string(),
                "subject":{
                    "repository":repository_identity,"repository_id_digest":repository_digest,
                    "scope":{"kind":"target","target":"web"},"source_commit":commit,
                    "build_id":"42","artifact_digest":artifact_digest,
                    "target_configuration_digest":workspace_digest
                },
                "target":"web","unit":unit,"requirements":requirements,"facets":facets,
                "kind":"test","evidence_spec_digest":coordinate.to_string(),
                "contract_digest":workspace_digest,"binding_digest":coordinate.to_string(),
                "policy_digest":workspace_digest,
                "runner_digest":Sha256Digest::hash_content(b"fixture-runner").to_string(),
                "adapter_digest":null,"runtime_facts_digest":runtime_digest,
                "release_record_digest":record_digest,"profile_values":profiles,
                "producer":"producer://ci/fixture/run-1","claimed_trust":claim,
                "observed_at":"2026-08-08T00:00:01Z",
                "payload":{"kind":"test","execution":{"attempts":[{"number":1,"outcome":outcome,"started_at":"2026-08-08T00:00:00Z","finished_at":"2026-08-08T00:00:01Z","message":null}],"counts":{"selected":1,"passed":passed,"failed":failed_count,"skipped":0,"filtered":0,"quarantined":0},"started_at":"2026-08-08T00:00:00Z","finished_at":"2026-08-08T00:00:01Z"}},
                "attachments":[]
            });
            if specification.kind() == eqm_domain::EvidenceKind::StaticInventory {
                evidence["kind"] = Value::String(specification.kind().to_string());
                evidence["runner_digest"] = Value::Null;
                evidence["payload"] = json!({
                    "kind": "static_inventory",
                    "inventory_digest": Sha256Digest::hash_content(b"required fixture inventory").to_string(),
                    "counts": {"selected":1, "passed":1, "failed":0, "skipped":0, "filtered":0, "quarantined":0},
                });
            }
            let evidence_digest = seal_evidence(&mut evidence)?;
            let evidence_bytes = serde_json::to_vec(&evidence)?;
            fs::write(
                results.join(format!(
                    "{}.json",
                    evidence_digest.trim_start_matches("sha256:")
                )),
                &evidence_bytes,
            )?;
            evidence_dtos.push(EvidenceResultDto::from_json(&evidence_bytes)?);
        }
        let record_dto: ReleaseRecordDto = serde_json::from_value(record)?;
        for key in scope.derivation().obligations.keys().filter(
            |key| matches!(&key.subject, ScopeSubject::Target(target) if target.as_str() == "web"),
        ) {
            if !evidence_dtos.iter().any(|evidence| {
                evidence_coordinate_matches(&session, key, evidence, &record_dto, &profile_values)
            }) {
                return Err(format!("generated evidence did not match obligation {key:?}").into());
            }
        }
        Ok(repository)
    }

    /// Explicit synthetic positive control: the copied workspace keeps only
    /// each-target scope, proving the supported per-target release path without
    /// claiming full signup/scenario coverage. The authored full-scope fixture on
    /// disk is never modified.
    fn each_target_only(root: &Path) -> Result<(), Box<dyn Error>> {
        rewrite_contract(
            root,
            "eqm/contracts/otp.toml",
            "scope = \"end_to_end\"",
            "scope = \"each_target\"",
        )
    }

    /// Explicit synthetic control: exactly one target participates in the
    /// end-to-end requirement, so the target set has a single member. Ordinary
    /// target evidence must still not satisfy it.
    fn single_member_target_set(root: &Path) -> Result<(), Box<dyn Error>> {
        let directory = root.join("eqm/contracts");
        fs::write(
            directory.join("participation.signup.otp_advance.toml"),
            r#"schema = "https://raw.githubusercontent.com/triesap/eqm/master/schemas/v2/manifest/participation.schema.json"
id = "participation.signup.otp_advance"
requirement = "account.create.signup.otp#valid_code_advances"
targets = ["web"]

[applicability]
always = true
"#,
        )?;
        for target in ["ios", "android"] {
            fs::write(
                directory.join(format!("participation.signup.otp_advance.{target}.toml")),
                format!(
                    r#"schema = "https://raw.githubusercontent.com/triesap/eqm/master/schemas/v2/manifest/participation.schema.json"
id = "participation.signup.otp_advance.{target}"
requirement = "account.create.signup.otp#valid_code_advances"
targets = ["{target}"]

[applicability]
always = false
"#
                ),
            )?;
        }
        write_release_scene(root, &["web"])?;
        Ok(())
    }

    /// Authors the exact synthetic scenario, including a repeated role-bearing
    /// occurrence. It does not select a scope or fabricate build assignments.
    fn write_release_scene(root: &Path, targets: &[&str]) -> Result<(), Box<dyn Error>> {
        let mut text = String::from(
            "schema = \"https://raw.githubusercontent.com/triesap/eqm/master/schemas/v2/manifest/scenario.schema.json\"\nid = \"scenario.release_fixture\"\nrevision = 1\n",
        );
        for (index, target) in targets.iter().enumerate() {
            text.push_str(&format!("\n[[participants]]\nid = \"actor_{index}\"\nrole = \"edge\"\n[participants.subject]\ntarget = \"{target}\"\n"));
        }
        let target = targets.first().ok_or("fixture actor absent")?;
        text.push_str(&format!("\n[[participants]]\nid = \"repeat_actor\"\nrole = \"observer\"\n[participants.subject]\ntarget = \"{target}\"\n\n[[dependencies]]\nfrom = \"repeat_actor\"\nto = \"actor_0\"\n"));
        fs::write(
            root.join("eqm/contracts/scenario.release_fixture.toml"),
            text,
        )?;
        Ok(())
    }

    /// Explicit synthetic control: a declared provider requirement exists, but
    /// only target-scoped web evidence is available for it. The release must
    /// reject the wrong provider rather than accept ordinary target evidence.
    fn wrong_provider_scope(root: &Path) -> Result<(), Box<dyn Error>> {
        fs::write(
            root.join("eqm/contracts/provider.required.toml"),
            r#"schema = "https://raw.githubusercontent.com/triesap/eqm/master/schemas/v2/manifest/provider.schema.json"
id = "provider.required"
configuration_digest = "sha256:071ca2227754705837aa3ef9748ed59e9f8a015fd765c42f391a4cbc271c6d5e"
owners = ["owner://team/providers"]
"#,
        )?;
        rewrite_contract(
            root,
            "eqm.toml",
            "[targets.web]",
            "[targets.web]\nproviders = [\"provider.required\"]",
        )?;
        rewrite_contract(
            root,
            "eqm/contracts/otp.toml",
            "scope = \"end_to_end\"",
            "scope = \"shared_provider\"\nprovider = \"provider.required\"",
        )
    }

    fn rewrite_contract(
        root: &Path,
        relative: &str,
        from: &str,
        to: &str,
    ) -> Result<(), Box<dyn Error>> {
        let path = root.join(relative);
        let text = fs::read_to_string(&path)?;
        let rewritten = text.replace(from, to);
        if rewritten == text {
            return Err(format!("fixture transform {relative} did not apply").into());
        }
        fs::write(path, rewritten)?;
        Ok(())
    }

    /// Executes the real release ingress and asserts a non-authorizing outcome.
    fn assert_non_authorizing(root: &Path, name: &str) -> Result<(), Box<dyn Error>> {
        let execution = execute_with_authority(
            release_invocation(name)?,
            root,
            "2026-08-08T12:00:00Z".parse()?,
            &synthetic_release_authority(root)?,
        )?;
        let status = execution.payload.json["result"]["status"].as_str();
        assert_ne!(status, Some("pass"), "{}", execution.payload.json);
        assert_ne!(status, Some("conditional"), "{}", execution.payload.json);
        assert_ne!(execution.exit_code, 0, "{}", execution.payload.json);
        Ok(())
    }

    /// Returns the participating non-target (provider/target-set) coordinates of
    /// the prepared fixture, proving the denominator was preserved rather than
    /// silently deleted.
    fn non_target_keys(root: &Path) -> Result<Vec<eqm_engine::ObligationKey>, Box<dyn Error>> {
        let request =
            SessionRequest::new(Default::default(), crate::cli::CommandName::ReleaseCheck);
        let session = prepare(&request, root)?;
        let authority = synthetic_release_authority(root)?;
        let input = evaluation::selection_request(
            Some("consumer.critical_flow@1"),
            &["audience.default@1=region:us".to_owned()],
        )?;
        let prepared = eqm_application::prepare_protected_obligations(
            session.finalized(),
            eqm_engine::EvaluationMode::Release,
            &input,
            Some(&authority),
            None,
        )?;
        let web = TargetId::new("web")?;
        Ok(prepared
            .universe()
            .coordinates()
            .iter()
            .filter(|key| {
                subject_participates(&key.subject, &web)
                    && !matches!(key.subject, ScopeSubject::Target(_))
            })
            .cloned()
            .collect())
    }

    fn seal_field(value: &mut Value, field: &str) -> Result<String, Box<dyn Error>> {
        let digest =
            Sha256Digest::hash_content(&serde_json_canonicalizer::to_vec(&*value)?).to_string();
        value
            .as_object_mut()
            .ok_or("object")?
            .insert(field.to_owned(), Value::String(digest.clone()));
        Ok(digest)
    }

    fn seal_evidence(value: &mut Value) -> Result<String, Box<dyn Error>> {
        let digest =
            Sha256Digest::hash_content(&serde_json_canonicalizer::to_vec(&*value)?).to_string();
        let object = value.as_object_mut().ok_or("object")?;
        object.insert("id".to_owned(), Value::String(digest.clone()));
        object.insert("result_digest".to_owned(), Value::String(digest.clone()));
        Ok(digest)
    }

    fn copy_fixture(source: &Path, destination: &Path) -> Result<(), Box<dyn Error>> {
        fs::create_dir_all(destination)?;
        for entry in fs::read_dir(source)? {
            let entry = entry?;
            if entry.file_name() == "GIT_HEAD.fixture" || entry.file_name() == "goldens" {
                continue;
            }
            let name = if entry.file_name() == "eqm.toml.fixture" {
                "eqm.toml".into()
            } else {
                entry.file_name()
            };
            let target = destination.join(name);
            if entry.file_type()?.is_dir() {
                copy_fixture(&entry.path(), &target)?;
            } else {
                fs::copy(entry.path(), target)?;
            }
        }
        Ok(())
    }

    fn git(root: &Path, arguments: &[&str]) -> Result<(), Box<dyn Error>> {
        if Command::new("git")
            .args(arguments)
            .current_dir(root)
            .env("GIT_AUTHOR_DATE", "2026-08-08T00:00:00Z")
            .env("GIT_COMMITTER_DATE", "2026-08-08T00:00:00Z")
            .status()?
            .success()
        {
            Ok(())
        } else {
            Err("Git fixture command failed".into())
        }
    }

    #[cfg(unix)]
    fn fixture_git(root: &Path, arguments: &[&str]) -> Result<(), Box<dyn Error>> {
        if Command::new("git")
            .args([
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.invalid",
            ])
            .args(arguments)
            .current_dir(root)
            .env("GIT_AUTHOR_DATE", "2026-08-08T00:00:00Z")
            .env("GIT_COMMITTER_DATE", "2026-08-08T00:00:00Z")
            .status()?
            .success()
        {
            Ok(())
        } else {
            Err("Git fixture command failed".into())
        }
    }

    #[cfg(unix)]
    fn add_fixture_submodule(
        parent: &Path,
        source: &Path,
        name: &str,
    ) -> Result<(), Box<dyn Error>> {
        let source = source.to_str().ok_or("submodule source path")?;
        fixture_git(
            parent,
            &[
                "-c",
                "protocol.file.allow=always",
                "submodule",
                "add",
                source,
                name,
            ],
        )?;
        fixture_git(parent, &["commit", "-qm", &format!("add submodule {name}")])?;
        Ok(())
    }
}
