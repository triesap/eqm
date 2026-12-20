//! Exact release-subject gate over immutable records and prepared evidence.

use super::{CommandExecution, attest, evaluation};
use crate::cli::ParsedCli;
use crate::renderer::OutputPayload;
use crate::session::{PreparedSession, SessionRequest, prepare};
use eqm_domain::{
    DurationMillis, ReleaseRecord, RepoPath, Sha256Digest, TargetId, TrustLevel, UtcInstant,
};
use eqm_engine::{
    CoverageStatus, EvidenceOutcome, FacetEvaluationInput, FacetStatus, FreshnessStatus,
    ReleaseCheck, ReleaseContext, ReleaseGateInput, ReleaseGateStatus, ReleaseSubject,
    ScopeSubject, SupportingCheck, TargetConformance, TrustEvaluation, TruthValue,
    WaiverEvaluation, evaluate_release_gate,
};
use eqm_protocol::{
    CommandIdentity, EvaluationModeDto, EvidencePayloadDto, EvidenceResultDto,
    InvocationContextDto, ReleaseCheckResultDto, ReleaseRecordDto, ReportEnvelope, RuntimeFactsDto,
    ScopeSubjectDto,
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
    let (record_dto, record) = read_release_record(&session, &record_path)?;
    if !session
        .finalized()
        .graph()
        .targets()
        .contains_key(record.target())
    {
        return Err("release target is outside the prepared workspace".into());
    }
    let input =
        evaluation::selection_request_with_scopes(policy.as_deref(), &profiles, &scenarios)?;
    let prepared = match eqm_application::prepare_protected_obligations(
        session.finalized(),
        eqm_engine::EvaluationMode::Release,
        &input,
        authority.graph_provider(),
        Some(record.record_digest()),
    ) {
        Ok(prepared) => prepared,
        Err(eqm_application::ProtectedPreparationError::Authority(_)) => {
            return release_execution(
                &session,
                record_dto,
                ReleaseGateStatus::Unknown,
                None,
                "protected_authority:unknown",
                now,
                offline,
            );
        }
        Err(error) => return Err(error.into()),
    };
    let selection = prepared.selection();
    let obligations = prepared.derivation();
    // The protected denominator is fixed before any evidence is read or filtered.
    let evidence = read_evidence_set(&session)?;
    let runtime_facts = read_runtime_facts(&session)?;
    let matching = evidence
        .iter()
        .filter(|value| {
            value.target == record.target().as_str()
                && value.subject.source_commit == record.source_commit().as_str()
                && value.release_record_digest.as_deref() == Some(&record_dto.record_digest)
        })
        .collect::<Vec<_>>();
    let profile_values = super::attest::selected_profile_values(selection)?;
    let profile_digest = Sha256Digest::hash_content(&serde_json_canonicalizer::to_vec(
        &serde_json::to_value(&profile_values)?,
    )?);
    let evidence_set_digest = evidence_set_digest(&matching);
    let referenced_runtime_digest = common_runtime_digest(&matching);
    let runtime = exact_runtime_snapshot(
        &session,
        &record_dto,
        &profile_values,
        referenced_runtime_digest,
        &runtime_facts,
        now,
    )?;
    let runtime_digest = runtime
        .map(|value| value.facts_digest.parse::<Sha256Digest>())
        .transpose()?;
    let expected_context = ReleaseContext {
        contract_digest: session.workspace_digest(),
        policy_digest: session.workspace_digest(),
        profile_values_digest: profile_digest,
        evidence_set_digest,
        runtime_facts_digest: runtime_digest
            .unwrap_or_else(|| Sha256Digest::hash_content(b"missing")),
        trust_config_digest: attest::trust_config_digest(&session),
        release_record_digest: record.record_digest(),
        evaluated_at: now,
    };
    let inputs = obligation_inputs(
        obligations,
        record.target(),
        &matching,
        now,
        &EvidenceEvaluationContext {
            authority,
            session: &session,
            record: &record_dto,
            runtime_digest,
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
    let evidence_trust = matching
        .iter()
        .map(|value| effective_evidence_trust(value, authority))
        .collect::<Option<Vec<_>>>();
    let effective_trust = evidence_trust.and_then(|values| {
        let record_trust = effective_record_trust(&record_dto, authority)?;
        let runtime_trust = effective_runtime_trust(runtime?, authority)?;
        values
            .into_iter()
            .chain([record_trust, runtime_trust])
            .min()
    });
    let provenance = eqm_application::source::inspect_source_provenance(session.repository_root())?;
    let current_repository = provenance.repository().as_str().to_owned();
    let current_commit = provenance.source_commit().as_str().to_owned();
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
                    session.workspace_digest(),
                    runtime_digest,
                )
        });
    let waivers = BTreeSet::new();
    let input = ReleaseGateInput {
        expected_subject: ReleaseSubject::from(&record),
        observed_subject: Some(ReleaseSubject::from(&record)),
        release_record_verified: true,
        expected_context,
        observed_context: context_complete.then_some(expected_context),
        exposure: vec![if runtime_digest.is_some() {
            ReleaseCheck::Match
        } else {
            ReleaseCheck::Unknown
        }],
        conformance: Some(conformance),
        release_facets,
        effective_trust,
        waivers: waivers.clone(),
        empty_scope_authorized: false,
    };
    let status = evaluate_release_gate(&input);
    release_execution(
        &session,
        record_dto,
        status,
        Some(conformance),
        if runtime_digest.is_some() {
            "runtime_facts:match"
        } else {
            "runtime_facts:unknown"
        },
        now,
        offline,
    )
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
            json: serde_json::from_slice(&envelope.to_json()?)?,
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

trait ReleaseTrustAuthority {
    fn graph_provider(&self) -> Option<&dyn eqm_application::AuthorityProvider> {
        None
    }
    fn evidence_trust(&self, evidence: &EvidenceResultDto) -> Option<TrustLevel>;
    fn record_trust(&self, record: &ReleaseRecordDto) -> Option<TrustLevel>;
    fn runtime_trust(&self, runtime: &RuntimeFactsDto) -> Option<TrustLevel>;
}

struct UnconfiguredTrust;

impl ReleaseTrustAuthority for UnconfiguredTrust {
    fn evidence_trust(&self, _evidence: &EvidenceResultDto) -> Option<TrustLevel> {
        Some(TrustLevel::UntrustedLocal)
    }

    fn record_trust(&self, _record: &ReleaseRecordDto) -> Option<TrustLevel> {
        Some(TrustLevel::UntrustedLocal)
    }

    fn runtime_trust(&self, _runtime: &RuntimeFactsDto) -> Option<TrustLevel> {
        Some(TrustLevel::UntrustedLocal)
    }
}

fn effective_evidence_trust(
    evidence: &EvidenceResultDto,
    authority: &impl ReleaseTrustAuthority,
) -> Option<TrustLevel> {
    let claimed = evidence.claimed_trust.parse::<TrustLevel>().ok()?;
    authority
        .evidence_trust(evidence)
        .map(|verified| verified.min(claimed))
}

fn effective_record_trust(
    record: &ReleaseRecordDto,
    authority: &impl ReleaseTrustAuthority,
) -> Option<TrustLevel> {
    let claimed = record.claimed_trust.parse::<TrustLevel>().ok()?;
    authority
        .record_trust(record)
        .map(|verified| verified.min(claimed))
}

fn effective_runtime_trust(
    runtime: &RuntimeFactsDto,
    authority: &impl ReleaseTrustAuthority,
) -> Option<TrustLevel> {
    let claimed = runtime.claimed_trust.parse::<TrustLevel>().ok()?;
    authority
        .runtime_trust(runtime)
        .map(|verified| verified.min(claimed))
}

fn read_release_record(
    session: &PreparedSession,
    path: &str,
) -> Result<(ReleaseRecordDto, ReleaseRecord), Box<dyn Error>> {
    let relative = RepoPath::new(path)?;
    let absolute = session.repository_root().join(relative.as_str());
    let mut remaining = eqm_protocol::MAX_RELEASE_RECORD_BYTES;
    let bytes = confined_bytes(session, &absolute, &mut remaining)?;
    ReleaseRecordDto::decode(&bytes)
}

fn read_evidence_set(session: &PreparedSession) -> Result<Vec<EvidenceResultDto>, Box<dyn Error>> {
    let paths = attest::evidence_paths(session, &BTreeSet::new())?;
    attest::read_evidence_set(session, &paths)
}

fn read_runtime_facts(session: &PreparedSession) -> Result<Vec<RuntimeFactsDto>, Box<dyn Error>> {
    let paths = attest::optional_input_paths(session, Path::new(".eqm/runtime-facts"))?;
    let mut remaining = eqm_manifest::confined::MAX_INGRESS_BATCH_BYTES;
    paths
        .iter()
        .map(|path| {
            RuntimeFactsDto::from_json(&confined_bytes(session, path, &mut remaining)?)
                .map_err(Into::into)
        })
        .collect()
}

struct EvidenceEvaluationContext<'a, A> {
    authority: &'a A,
    session: &'a PreparedSession,
    record: &'a ReleaseRecordDto,
    runtime_digest: Option<Sha256Digest>,
    profile_values: &'a [eqm_protocol::ProfileValueDto],
}

fn obligation_inputs<A: ReleaseTrustAuthority>(
    derived: &eqm_engine::ObligationDerivation,
    target: &TargetId,
    evidence: &[&EvidenceResultDto],
    evaluated_at: UtcInstant,
    context: &EvidenceEvaluationContext<'_, A>,
) -> BTreeMap<eqm_engine::ObligationKey, FacetEvaluationInput> {
    derived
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
                        context.runtime_digest,
                        context.profile_values,
                    )
            });
            let statuses = candidates
                .map(|value| {
                    evidence_status(
                        value,
                        effective_evidence_trust(value, context.authority),
                        obligation.strength.minimum_trust,
                        obligation.strength.maximum_age,
                        evaluated_at,
                    )
                })
                .collect::<Vec<_>>();
            // These are actual subject/context/trust/freshness evaluations of
            // matching evidence, not imported or caller-asserted facet statuses.
            let input = aggregate_evidence_facts(
                &statuses,
                obligation.strength.minimum_count.get() as usize,
            );
            (key.clone(), input)
        })
        .collect()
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
    runtime_digest: Option<Sha256Digest>,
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
        && evidence.runtime_facts_digest.as_deref()
            == runtime_digest.map(|value| value.to_string()).as_deref()
}

fn exact_runtime_snapshot<'a>(
    session: &PreparedSession,
    record: &ReleaseRecordDto,
    profile_values: &[eqm_protocol::ProfileValueDto],
    referenced_digest: Option<Sha256Digest>,
    snapshots: &'a [RuntimeFactsDto],
    evaluated_at: UtcInstant,
) -> Result<Option<&'a RuntimeFactsDto>, Box<dyn Error>> {
    let Some(referenced_digest) = referenced_digest else {
        return Ok(None);
    };
    let repository = repository_identity(session.repository_root())?;
    let repository_digest = Sha256Digest::hash_content(repository.as_bytes()).to_string();
    let matches = snapshots
        .iter()
        .filter(|snapshot| {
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
                && snapshot.subject.target_configuration_digest == session.workspace_digest().to_string()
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
    workspace_digest: Sha256Digest,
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
        && evidence.subject.target_configuration_digest == workspace_digest.to_string()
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
        _ => FacetStatus::Satisfied,
    }
}

#[cfg(test)]
fn aggregate_statuses(statuses: &[FacetStatus]) -> FacetStatus {
    let has = |status| statuses.contains(&status);
    if has(FacetStatus::Satisfied) && has(FacetStatus::Failed) {
        FacetStatus::Unstable
    } else if has(FacetStatus::Unknown) {
        FacetStatus::Unknown
    } else if has(FacetStatus::Failed) {
        FacetStatus::Failed
    } else if has(FacetStatus::Stale) {
        FacetStatus::Stale
    } else if has(FacetStatus::Missing) {
        FacetStatus::Missing
    } else if has(FacetStatus::Waived) {
        FacetStatus::Waived
    } else if has(FacetStatus::Satisfied) {
        FacetStatus::Satisfied
    } else {
        FacetStatus::NotApplicable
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
        .filter_map(|value| value.runtime_facts_digest.as_deref())
        .collect::<BTreeSet<_>>();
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
                read_release_record(&session, relative).is_ok(),
                expected_ok,
                "release record of {size} bytes"
            );
        }
        Ok(())
    }

    struct SyntheticSignedTrust;

    // This explicit test-only provider represents independently approved graph
    // authority. Evidence signing alone (SyntheticSignedTrust) supplies no graph.
    struct SyntheticReleaseAuthority {
        graph: eqm_engine::FinalizedWorkspaceGraph,
        scope_bindings: eqm_domain::RequirementScenarioBindings,
        selection: eqm_application::PolicySelectionRequest,
        configuration: eqm_application::authority::ProtectedAuthorityConfiguration,
        evaluator_override: Option<eqm_application::authority::EvaluatorIdentity>,
        record_verified: bool,
        runtime_verified: bool,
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
            record_verified: true,
            runtime_verified: true,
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
            Ok(eqm_application::ProtectedAuthority::new(
                self.configuration.clone(),
                eqm_application::authority::BaselineMaterial {
                    graph: &self.graph,
                    scope_bindings: &self.scope_bindings,
                    selection: self.selection.clone(),
                    expected_selections: Default::default(),
                },
            )
            .with_evaluator_observation(observation))
        }
    }

    impl ReleaseTrustAuthority for SyntheticReleaseAuthority {
        fn graph_provider(&self) -> Option<&dyn eqm_application::AuthorityProvider> {
            Some(self)
        }
        fn evidence_trust(&self, _: &EvidenceResultDto) -> Option<TrustLevel> {
            Some(TrustLevel::SignedCi)
        }
        fn record_trust(&self, _: &ReleaseRecordDto) -> Option<TrustLevel> {
            self.record_verified.then_some(TrustLevel::SignedCi)
        }
        fn runtime_trust(&self, _: &RuntimeFactsDto) -> Option<TrustLevel> {
            self.runtime_verified.then_some(TrustLevel::SignedCi)
        }
    }

    impl ReleaseTrustAuthority for SyntheticSignedTrust {
        fn evidence_trust(&self, _evidence: &EvidenceResultDto) -> Option<TrustLevel> {
            Some(TrustLevel::SignedCi)
        }

        fn record_trust(&self, _record: &ReleaseRecordDto) -> Option<TrustLevel> {
            Some(TrustLevel::SignedCi)
        }

        fn runtime_trust(&self, _runtime: &RuntimeFactsDto) -> Option<TrustLevel> {
            Some(TrustLevel::SignedCi)
        }
    }

    #[test]
    fn malformed_release_record_fails_before_gate_evaluation() -> Result<(), Box<dyn Error>> {
        let repository = crate::test_support::example_repository()?;
        let root = repository.path();
        let request =
            SessionRequest::new(Default::default(), crate::cli::CommandName::ReleaseCheck);
        let session = prepare(&request, root)?;
        assert!(read_release_record(&session, "eqm.lock").is_err());
        Ok(())
    }

    #[test]
    fn facet_aggregation_preserves_terminal_and_ambiguous_outcomes() {
        assert_eq!(aggregate_statuses(&[]), FacetStatus::NotApplicable);
        assert_eq!(
            aggregate_statuses(&[FacetStatus::Satisfied, FacetStatus::Failed]),
            FacetStatus::Unstable
        );
        assert_eq!(
            aggregate_statuses(&[FacetStatus::Satisfied, FacetStatus::Unknown]),
            FacetStatus::Unknown
        );
        assert_eq!(
            aggregate_statuses(&[FacetStatus::Satisfied, FacetStatus::Missing]),
            FacetStatus::Missing
        );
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
        ] {
            assert_eq!(
                eqm_engine::evaluate_facet_status(&aggregate_evidence_facts(&statuses, count)),
                expected
            );
        }
    }

    #[test]
    fn claims_are_capped_by_independent_authority() -> Result<(), Box<dyn Error>> {
        let evidence: EvidenceResultDto = serde_json::from_value(json!({
            "schema":eqm_protocol::EVIDENCE_RESULT_SCHEMA.to_string(),
            "id":Sha256Digest::hash_content(b"result").to_string(),
            "subject":{"repository":"https://example.com/repo","repository_id_digest":Sha256Digest::hash_content(b"repo").to_string(),"scope":{"kind":"target","target":"web"},"source_commit":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","build_id":null,"artifact_digest":null,"target_configuration_digest":Sha256Digest::hash_content(b"config").to_string()},
            "target":"web","unit":"unit.one","requirements":["unit.one#works"],"facets":["behavior"],"kind":"release_record",
            "evidence_spec_digest":Sha256Digest::hash_content(b"spec").to_string(),"contract_digest":Sha256Digest::hash_content(b"contract").to_string(),"binding_digest":Sha256Digest::hash_content(b"binding").to_string(),"policy_digest":Sha256Digest::hash_content(b"policy").to_string(),
            "runner_digest":null,"adapter_digest":null,"runtime_facts_digest":null,"release_record_digest":null,"profile_values":[],"producer":"producer://fixture/test","claimed_trust":"signed_ci","observed_at":"2026-08-08T00:00:00Z","payload":{"kind":"release_record","release_record_digest":Sha256Digest::hash_content(b"release").to_string()},"attachments":[],"result_digest":Sha256Digest::hash_content(b"result").to_string()
        }))?;
        assert_eq!(
            effective_evidence_trust(&evidence, &UnconfiguredTrust),
            Some(TrustLevel::UntrustedLocal)
        );
        assert_eq!(
            effective_evidence_trust(&evidence, &SyntheticSignedTrust),
            Some(TrustLevel::SignedCi)
        );
        Ok(())
    }

    #[test]
    fn parsed_release_cli_exercises_pass_fail_and_unknown_with_exact_inputs()
    -> Result<(), Box<dyn Error>> {
        for (name, failed, claim, expected_status, expected_exit) in [
            ("pass", false, "signed_ci", "pass", 0),
            ("fail", true, "signed_ci", "fail", 1),
            ("unknown", false, "trusted_ci", "unknown", 7),
        ] {
            // Every outcome has a supported denominator. An already failing
            // full-scope fixture cannot prove payload failure or trust rejection.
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

    /// The separate, explicitly authored each-target-only synthetic control proves
    /// the supported per-target release path passes; it does not claim full
    /// signup/scenario coverage.
    #[test]
    fn each_target_only_synthetic_control_passes_supported_scope() -> Result<(), Box<dyn Error>> {
        let repository = release_fixture_with("pass", false, "signed_ci", each_target_only)?;
        let execution = execute_with_authority(
            release_invocation("pass")?,
            repository.path(),
            "2026-08-08T12:00:00Z".parse()?,
            &synthetic_release_authority(repository.path())?,
        )?;
        assert_eq!(
            execution.payload.json["result"]["status"], "pass",
            "{}",
            execution.payload.json
        );
        assert_eq!(execution.exit_code, 0);
        assert!(
            non_target_keys(repository.path())?.is_empty(),
            "the each-target-only control must not carry non-target scope"
        );
        Ok(())
    }

    #[test]
    fn signing_alone_never_supplies_protected_graph_authority() -> Result<(), Box<dyn Error>> {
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
            &SyntheticSignedTrust,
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

        let execution = execute_with_authority(
            release_invocation("pass")?,
            repository.path(),
            "2026-08-08T12:00:00Z".parse()?,
            &provider,
        )?;
        assert_eq!(execution.exit_code, 7);
        assert_eq!(execution.payload.json["result"]["status"], "unknown");
        assert_eq!(
            execution.payload.json["result"]["exposure"][0],
            "protected_authority:unknown"
        );
        Ok(())
    }

    #[test]
    fn missing_mandatory_trust_cannot_disappear_from_release_gate() -> Result<(), Box<dyn Error>> {
        let repository = release_fixture_with("pass", false, "signed_ci", each_target_only)?;
        let mut authority = synthetic_release_authority(repository.path())?;
        for (record_verified, runtime_verified, expected) in
            [(true, true, 0), (false, true, 7), (true, false, 7)]
        {
            authority.record_verified = record_verified;
            authority.runtime_verified = runtime_verified;
            let execution = execute_with_authority(
                release_invocation("pass")?,
                repository.path(),
                "2026-08-08T12:00:00Z".parse()?,
                &authority,
            )?;
            assert_eq!(
                execution.exit_code, expected,
                "record={record_verified}, runtime={runtime_verified}: {}",
                execution.payload.json
            );
            assert_eq!(
                execution.payload.json["result"]["status"],
                if expected == 0 { "pass" } else { "unknown" }
            );
        }
        Ok(())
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

        let execution = execute_with_authority(
            release_invocation("pass")?,
            repository.path(),
            "2026-08-08T12:00:00Z".parse()?,
            &provider,
        )?;
        assert_eq!(execution.exit_code, 7);
        assert_eq!(execution.payload.json["result"]["status"], "unknown");
        assert_eq!(
            execution.payload.json["result"]["exposure"][0],
            "protected_authority:unknown"
        );
        Ok(())
    }

    #[test]
    fn current_required_count_is_enforced_at_real_release_ingress() -> Result<(), Box<dyn Error>> {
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
                "runtime_facts:match"
            );
            assert_eq!(
                execution.payload.json["result"]["status"],
                if count == 1 { "pass" } else { "fail" },
                "count={count}: {}",
                execution.payload.json
            );
            assert_eq!(
                execution.payload.json["result"]["conformance"],
                if count == 1 {
                    "conformant"
                } else {
                    "nonconformant"
                }
            );
            assert_eq!(execution.exit_code, if count == 1 { 0 } else { 1 });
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
                &SyntheticSignedTrust,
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
    fn generated_output_tree_is_neutral_for_a_clean_pass() -> Result<(), Box<dyn Error>> {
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
        assert_eq!(execution.payload.json["result"]["status"], "pass");
        assert_eq!(execution.exit_code, 0);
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
                clean.exit_code, 0,
                "{mutation}: clean control must pass: {}",
                clean.payload.json
            );
            assert_eq!(clean.payload.json["result"]["status"], "pass", "{mutation}");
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
        let (selection, obligations) =
            evaluation::derive_with_policy(&session, None, &["audience.default".to_owned()], &[])?;
        let profile_values = attest::selected_profile_values(&selection)?;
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
        let runtime_digest: Sha256Digest = runtime_digest.parse()?;
        for key in obligations.obligations.keys().filter(
            |key| matches!(&key.subject, ScopeSubject::Target(target) if target.as_str() == "web"),
        ) {
            if !evidence_dtos.iter().any(|evidence| {
                evidence_coordinate_matches(
                    &session,
                    key,
                    evidence,
                    &record_dto,
                    Some(runtime_digest),
                    &profile_values,
                )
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
